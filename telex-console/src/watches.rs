//! Read-only Watcher visibility for the Watches view.
//!
//! Watch state stays local to each machine: this module discovers the Telex Watcher
//! installations on this host and asks each registry's **running owner** for its safe,
//! allowlisted projection through the Watcher's same-user local management transport
//! (`telex_watcher::transport::execute`). Only the inspection commands `Health`, `List`
//! and `Attempts` are ever sent. That transport derives its endpoint from the registry's
//! file metadata alone, so the console never opens registry SQLite, never acquires the
//! registry ownership lock, never starts a runtime and never executes a binary named in
//! an installation record. A registry without a live owner is reported as not running.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use telex_watcher::management::Command;
use telex_watcher::transport::{self, TransportErrorCode};

/// File name of a Watcher installation record (see the Watcher installation guide).
pub const RECORD_FILE: &str = "installation.json";
/// Directory holding the default installation record under the Telex config root.
pub const DEFAULT_RECORD_DIR: &str = "watcher";
/// Recent attempts loaded for the selected watch.
pub const ATTEMPT_LIMIT: u32 = 5;

/// Where to look for Watcher registries.
#[derive(Clone, Debug, Default)]
pub struct Discovery {
    /// Telex config root (`TELEX_HOME` or `~/.telex`) to scan, when scanning is enabled.
    pub config_root: Option<PathBuf>,
    /// Scan `<root>/watcher/installation.json` and `<root>/*/installation.json`.
    pub scan: bool,
    /// Explicit installation record paths (`--watcher-record`).
    pub records: Vec<PathBuf>,
    /// Explicit registry paths without a record (`--watcher-registry`).
    pub registries: Vec<PathBuf>,
}

/// The fields of an installation record the console displays. The record's executable
/// paths are deliberately not read: the console never runs them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallationRecord {
    pub registry: PathBuf,
    pub backend_profile: Option<String>,
    pub sender: Option<String>,
}

/// One registry to inspect, with the installation labels that point at it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatcherSource {
    /// Installation names (record directory names) or the registry's directory name.
    pub labels: Vec<String>,
    pub registry: Option<PathBuf>,
    pub records: Vec<PathBuf>,
    pub backend_profile: Option<String>,
    pub sender: Option<String>,
    /// Set when the record could not be used; such a source is never probed.
    pub record_error: Option<String>,
}

impl WatcherSource {
    pub fn label(&self) -> String {
        self.labels.join(" + ")
    }

    /// Stable identity for selection tracking across refreshes.
    pub fn key(&self) -> String {
        match &self.registry {
            Some(path) => registry_key(path),
            None => format!(
                "record:{}",
                self.records
                    .first()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            ),
        }
    }
}

/// Parse an installation record. Unknown schema versions, a missing or relative
/// registry path are refused rather than guessed.
pub fn parse_record(bytes: &[u8]) -> Result<InstallationRecord, String> {
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|e| format!("invalid installation record JSON: {e}"))?;
    let version = value.get("schemaVersion").and_then(Value::as_u64);
    if version != Some(1) {
        return Err(match version {
            Some(v) => format!("unsupported installation record schemaVersion {v}"),
            None => "installation record has no schemaVersion".into(),
        });
    }
    let registry = value
        .get("watcherRegistry")
        .and_then(Value::as_str)
        .ok_or("installation record has no watcherRegistry")?;
    let registry = PathBuf::from(registry);
    if !registry.is_absolute() {
        return Err("installation record watcherRegistry is not absolute".into());
    }
    if is_remote_or_device(&registry) {
        return Err("installation record watcherRegistry is not a local file path".into());
    }
    let text = |name: &str| value.get(name).and_then(Value::as_str).map(str::to_owned);
    Ok(InstallationRecord {
        registry,
        backend_profile: text("backendProfile"),
        sender: text("sender"),
    })
}

/// Installation records are small; a larger file is not one.
const MAX_RECORD_BYTES: u64 = 64 * 1024;

fn read_record(path: &Path) -> Result<Vec<u8>, String> {
    use std::io::Read;
    // An explicit `--watcher-record` may name anything; opening a FIFO would block.
    let meta =
        std::fs::metadata(path).map_err(|e| format!("cannot read installation record: {e}"))?;
    if !meta.is_file() {
        return Err("installation record is not a regular file".to_owned());
    }
    let file =
        std::fs::File::open(path).map_err(|e| format!("cannot read installation record: {e}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_RECORD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read installation record: {e}"))?;
    if bytes.len() as u64 > MAX_RECORD_BYTES {
        return Err(format!(
            "installation record is larger than {} KiB",
            MAX_RECORD_BYTES / 1024
        ));
    }
    Ok(bytes)
}

/// Only drive-letter and volume-GUID paths are local Watcher registries. Everything else
/// a Windows prefix can name (UNC shares, `\\?\GLOBALROOT\...`, pipes, other device
/// namespaces) is refused, so a record cannot steer endpoint resolution onto the network.
/// The check is lexical: a mapped drive or a link to a share is not detected.
fn is_remote_or_device(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    match path.components().next() {
        Some(Component::Prefix(prefix)) => match prefix.kind() {
            Prefix::Disk(_) | Prefix::VerbatimDisk(_) => false,
            Prefix::Verbatim(volume) => !volume.to_string_lossy().starts_with("Volume{"),
            _ => true,
        },
        _ => false,
    }
}

/// Normalized registry identity for de-duplicating records that share one registry.
fn registry_key(path: &Path) -> String {
    let text = path.to_string_lossy();
    let text = text.strip_prefix(r"\\?\").unwrap_or(&text);
    if cfg!(windows) {
        text.replace('/', "\\").to_lowercase()
    } else {
        text.to_string()
    }
}

fn dir_label(path: &Path) -> String {
    path.parent()
        .and_then(Path::file_name)
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string())
}

/// Installation records under a config root: the default record first, then any
/// sibling `<root>/<name>/installation.json` (additional, explicitly-pathed installs).
fn scan_records(root: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let default = root.join(DEFAULT_RECORD_DIR).join(RECORD_FILE);
    if default.is_file() {
        found.push(default.clone());
    }
    let mut others: Vec<PathBuf> = std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        // `Path::is_dir` follows symlinks, so linked installation directories count too.
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.path().join(RECORD_FILE))
        .filter(|path| *path != default && path.is_file())
        .collect();
    others.sort();
    found.extend(others);
    found
}

/// Discover the registries to inspect. Records sharing one registry merge into a single
/// source; an unusable record becomes an error source rather than failing discovery.
pub fn discover(cfg: &Discovery) -> Vec<WatcherSource> {
    let mut records: Vec<PathBuf> = cfg.records.clone();
    if cfg.scan {
        if let Some(root) = &cfg.config_root {
            records.extend(scan_records(root));
        }
    }

    let mut sources: Vec<WatcherSource> = Vec::new();
    let mut by_registry: BTreeMap<String, usize> = BTreeMap::new();
    let mut seen_records: BTreeMap<String, ()> = BTreeMap::new();
    let mut add = |sources: &mut Vec<WatcherSource>, source: WatcherSource| {
        if let Some(registry) = &source.registry {
            let key = registry_key(registry);
            if let Some(&index) = by_registry.get(&key) {
                let existing: &mut WatcherSource = &mut sources[index];
                for label in source.labels {
                    if !existing.labels.contains(&label) {
                        existing.labels.push(label);
                    }
                }
                existing.records.extend(source.records);
                existing.backend_profile =
                    existing.backend_profile.take().or(source.backend_profile);
                existing.sender = existing.sender.take().or(source.sender);
                return;
            }
            by_registry.insert(key, sources.len());
        }
        sources.push(source);
    };

    for path in records {
        if seen_records.insert(registry_key(&path), ()).is_some() {
            continue;
        }
        let label = dir_label(&path);
        let source = match read_record(&path).and_then(|bytes| parse_record(&bytes)) {
            Ok(record) => WatcherSource {
                labels: vec![label],
                registry: Some(record.registry),
                records: vec![path],
                backend_profile: record.backend_profile,
                sender: record.sender,
                record_error: None,
            },
            Err(error) => WatcherSource {
                labels: vec![label],
                registry: None,
                records: vec![path],
                backend_profile: None,
                sender: None,
                record_error: Some(error),
            },
        };
        add(&mut sources, source);
    }
    for registry in &cfg.registries {
        add(
            &mut sources,
            WatcherSource {
                labels: vec![dir_label(registry)],
                registry: Some(registry.clone()),
                records: Vec::new(),
                backend_profile: None,
                sender: None,
                record_error: None,
            },
        );
    }
    sources
}

// ---- projections parsed from the Watcher's safe JSON output ----

/// A sender profile's readiness as reported by runtime health.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SenderInfo {
    pub backend_profile: String,
    pub ready: bool,
    pub required_senders: Vec<String>,
    pub error: Option<String>,
}

/// Runtime liveness and readiness (health schema v2 projection).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub runtime_id: Option<String>,
    pub pid: Option<u64>,
    pub status: Option<String>,
    pub started_at: Option<String>,
    pub heartbeat_at: Option<String>,
    pub heartbeat_age_ms: Option<i64>,
    pub heartbeat_stale: bool,
    pub production_ready: bool,
    pub registry_revision: Option<u64>,
    pub diagnostics: Vec<String>,
    pub senders: Vec<SenderInfo>,
}

/// Latest recorded failure for a watch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FailureInfo {
    pub attempt_id: Option<String>,
    pub diagnostic_category: Option<String>,
    pub stderr_excerpt: Option<String>,
}

/// One watch: what it runs, whom it notifies, and its lifecycle/health evidence.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchInfo {
    pub id: String,
    pub lifecycle: String,
    pub health: String,
    pub eligibility: Option<String>,
    pub blocked_reason: Option<String>,
    pub diagnostic_category: Option<String>,
    pub consecutive_failures: u64,
    pub target: Option<String>,
    pub sender: Option<String>,
    pub backend_profile: Option<String>,
    pub executable: Option<String>,
    pub argv_length: Option<u64>,
    pub working_directory: Option<String>,
    pub interval_seconds: Option<u64>,
    pub timeout_seconds: Option<u64>,
    pub attention: Option<String>,
    pub requires_disposition: Option<bool>,
    pub activated_at: Option<String>,
    pub last_success_at: Option<String>,
    pub last_event_at: Option<String>,
    pub last_attempt_id: Option<String>,
    pub running_attempt_id: Option<String>,
    pub latest_attempt_duration_ms: Option<u64>,
    pub next_due_ms: Option<i64>,
    pub last_committed_event_sequence: Option<u64>,
    pub pending_operation_id: Option<String>,
    pub restore_review_required: bool,
    pub latest_failure: Option<FailureInfo>,
}

impl WatchInfo {
    pub fn is_removed(&self) -> bool {
        self.lifecycle == "removed"
    }

    /// Removed watches are hidden by default, except unresolved tombstones (removed with
    /// a retained pending operation), which still need attention.
    pub fn hidden_when_removed_filtered(&self) -> bool {
        self.is_removed() && self.pending_operation_id.is_none()
    }
}

/// One recent detector attempt.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AttemptInfo {
    pub id: String,
    pub outcome: Option<String>,
    pub started_at_ms: Option<i64>,
    pub finished_at_ms: Option<i64>,
    pub diagnostic_category: Option<String>,
    pub stderr_excerpt: Option<String>,
    pub state_committed: Option<bool>,
}

fn s(value: &Value, key: &str) -> Option<String> {
    value.get(key).and_then(Value::as_str).map(str::to_owned)
}

fn u(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn i(value: &Value, key: &str) -> Option<i64> {
    value.get(key).and_then(Value::as_i64)
}

fn b(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

/// A short, displayable form of a typed client error (its `code`/`type` when present).
fn error_summary(value: &Value) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(text) => Some(text.clone()),
        Value::Object(_) => ["code", "type", "kind", "message"]
            .iter()
            .find_map(|key| s(value, key))
            .or_else(|| Some(value.to_string())),
        other => Some(other.to_string()),
    }
}

pub fn parse_health(value: &Value) -> RuntimeInfo {
    RuntimeInfo {
        runtime_id: s(value, "runtimeId"),
        pid: u(value, "pid"),
        status: s(value, "status"),
        started_at: s(value, "startedAt"),
        heartbeat_at: s(value, "heartbeatAt"),
        heartbeat_age_ms: i(value, "heartbeatAgeMs"),
        // The projection marks an unparseable heartbeat stale; mirror that when absent.
        heartbeat_stale: b(value, "heartbeatStale").unwrap_or(true),
        production_ready: b(value, "productionReady").unwrap_or(false),
        registry_revision: u(value, "registryRevision"),
        diagnostics: value
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|d| {
                        d.as_str()
                            .map(str::to_owned)
                            .unwrap_or_else(|| d.to_string())
                    })
                    .collect()
            })
            .unwrap_or_default(),
        senders: value
            .get("senders")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .map(|sender| SenderInfo {
                        backend_profile: s(sender, "backendProfile").unwrap_or_default(),
                        ready: b(sender, "ready").unwrap_or(false),
                        required_senders: sender
                            .get("requiredSenders")
                            .and_then(Value::as_array)
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(str::to_owned))
                                    .collect()
                            })
                            .unwrap_or_default(),
                        error: sender.get("error").and_then(error_summary),
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub fn parse_watch(value: &Value) -> WatchInfo {
    let null = Value::Null;
    let registration = value.get("registration").unwrap_or(&null);
    WatchInfo {
        id: s(value, "id").unwrap_or_else(|| "?".into()),
        lifecycle: s(value, "lifecycle").unwrap_or_else(|| "unknown".into()),
        health: s(value, "health").unwrap_or_else(|| "unknown".into()),
        eligibility: s(value, "eligibility"),
        blocked_reason: s(value, "blockedReason"),
        diagnostic_category: s(value, "diagnosticCategory"),
        consecutive_failures: u(value, "consecutiveFailures").unwrap_or(0),
        target: s(registration, "target"),
        sender: s(registration, "sender"),
        backend_profile: s(registration, "backendProfile"),
        executable: s(registration, "executable"),
        argv_length: u(registration, "argvLength"),
        working_directory: s(registration, "workingDirectory"),
        interval_seconds: u(registration, "intervalSeconds"),
        timeout_seconds: u(registration, "timeoutSeconds"),
        attention: s(registration, "attention"),
        requires_disposition: b(registration, "requiresDisposition"),
        activated_at: s(value, "activatedAt"),
        last_success_at: s(value, "lastSuccessAt"),
        last_event_at: s(value, "lastEventAt"),
        last_attempt_id: s(value, "lastAttemptId"),
        running_attempt_id: s(value, "runningAttemptId"),
        latest_attempt_duration_ms: u(value, "latestAttemptDurationMs"),
        next_due_ms: i(value, "nextDueMs"),
        last_committed_event_sequence: u(value, "lastCommittedEventSequence"),
        pending_operation_id: s(value, "pendingOperationId"),
        restore_review_required: b(value, "restoreReviewRequired").unwrap_or(false),
        latest_failure: value
            .get("latestFailure")
            .filter(|f| f.is_object())
            .map(|f| FailureInfo {
                attempt_id: s(f, "attemptId"),
                diagnostic_category: s(f, "diagnosticCategory"),
                stderr_excerpt: s(f, "stderrExcerpt"),
            }),
    }
}

pub fn parse_attempt(value: &Value) -> AttemptInfo {
    AttemptInfo {
        id: s(value, "id").unwrap_or_else(|| "?".into()),
        outcome: s(value, "outcome"),
        started_at_ms: i(value, "startedAtMs"),
        finished_at_ms: i(value, "finishedAtMs"),
        diagnostic_category: s(value, "diagnosticCategory"),
        stderr_excerpt: s(value, "stderrExcerpt"),
        state_committed: b(value, "stateCommitted"),
    }
}

/// Parse an RFC 3339 timestamp (as emitted by Watcher) to epoch milliseconds.
pub fn parse_ts_ms(text: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|t| t.timestamp_millis())
}

// ---- probing ----

/// Runtime availability for one source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeState {
    Running(RuntimeInfo),
    /// No owning runtime is listening (absent registry, stopped owner or stale endpoint).
    NotRunning,
    /// The record could not be used, or management answered with an error.
    Unavailable {
        code: String,
        message: String,
    },
}

/// The latest view of one source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WatcherSnapshot {
    pub source: WatcherSource,
    pub runtime: RuntimeState,
    pub watches: Vec<WatchInfo>,
    /// Set when health succeeded but the watch list could not be read.
    pub list_error: Option<String>,
}

/// Classify a management result: `Ok(Some(value))` for a typed result,
/// `Err((code, message))` for a transport or envelope error.
fn envelope_value(
    result: Result<telex_watcher::presentation::Envelope, transport::TransportError>,
) -> Result<Value, (String, String)> {
    let envelope = result.map_err(|e| (e.code().to_owned(), e.message.clone()))?;
    if let Some(error) = envelope.error {
        return Err((error.code, error.message));
    }
    envelope.result.map(|r| r.value).ok_or_else(|| {
        (
            "empty-result".into(),
            "management returned no result".into(),
        )
    })
}

/// Client-side bound on each management round-trip. The transport's own response
/// timeout is generous (it serves mutations too); a healthy owner answers these
/// read-only queries in milliseconds, so a slow answer is reported rather than allowed
/// to hold up the whole refresh.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(4);

type QueryResult = Result<Value, (String, String)>;

/// Registries with a timed-out query still outstanding at the owner.
///
/// Giving up on the client side does not free the owner: it keeps running an admitted
/// command (and holding one of its bounded client slots) until its own execute and write
/// deadlines pass. So a timed-out call keeps running in the background, and no new query
/// is sent to that registry until it resolves. The check is not atomic with the call, so
/// concurrent refresh paths (the snapshot and an Attempts load) can each abandon one: a
/// small fixed number of slots per registry, well below the owner's client limit.
#[derive(Clone, Default)]
struct Abandoned(std::sync::Arc<std::sync::Mutex<std::collections::HashSet<String>>>);

impl Abandoned {
    fn contains(&self, key: &str) -> bool {
        self.0.lock().is_ok_and(|set| set.contains(key))
    }

    fn set(&self, key: &str, outstanding: bool) {
        if let Ok(mut set) = self.0.lock() {
            if outstanding {
                set.insert(key.to_owned());
            } else {
                set.remove(key);
            }
        }
    }
}

fn abandoned() -> &'static Abandoned {
    static ABANDONED: std::sync::OnceLock<Abandoned> = std::sync::OnceLock::new();
    ABANDONED.get_or_init(Abandoned::default)
}

/// Execute one read-only management query, bounded by [`CALL_TIMEOUT`].
async fn query(registry: PathBuf, command: Command) -> QueryResult {
    let key = registry_key(&registry);
    guarded(abandoned(), key, CALL_TIMEOUT, move || async move {
        envelope_value(transport::execute(&registry, command, None).await)
    })
    .await
}

/// Run `call` (only if no earlier call to `key` is still outstanding) and wait up to
/// `limit` for it. On timeout the call keeps running in a task that clears `key` once
/// it resolves.
async fn guarded<F, Fut>(
    abandoned: &Abandoned,
    key: String,
    limit: Duration,
    call: F,
) -> QueryResult
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = QueryResult> + Send + 'static,
{
    if abandoned.contains(&key) {
        return Err((
            "client-timeout".into(),
            "An earlier query to this runtime timed out and is still running at the owner; \
             the console will ask again once it resolves."
                .into(),
        ));
    }
    let mut task = tokio::spawn(call());
    match tokio::time::timeout(limit, &mut task).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err((
            "client-error".into(),
            "the management query task failed".into(),
        )),
        Err(_) => {
            abandoned.set(&key, true);
            let abandoned = abandoned.clone();
            tokio::spawn(async move {
                let _ = task.await;
                abandoned.set(&key, false);
            });
            Err((
                "client-timeout".into(),
                format!(
                    "The owning runtime did not answer within {}s; the query may still be \
                     running there.",
                    limit.as_secs_f32()
                ),
            ))
        }
    }
}

/// Ask one source's running owner for its health and watch list. Never fails: an
/// unreachable owner becomes [`RuntimeState::NotRunning`].
pub async fn probe(source: WatcherSource) -> WatcherSnapshot {
    probe_with(source, query).await
}

async fn probe_with<F, Fut>(source: WatcherSource, query: F) -> WatcherSnapshot
where
    F: Fn(PathBuf, Command) -> Fut,
    Fut: std::future::Future<Output = Result<Value, (String, String)>>,
{
    let mut snapshot = WatcherSnapshot {
        runtime: RuntimeState::NotRunning,
        watches: Vec::new(),
        list_error: None,
        source,
    };
    let Some(registry) = snapshot.source.registry.clone() else {
        snapshot.runtime = RuntimeState::Unavailable {
            code: "invalid-record".into(),
            message: snapshot
                .source
                .record_error
                .clone()
                .unwrap_or_else(|| "no registry".into()),
        };
        return snapshot;
    };
    match query(registry.clone(), Command::Health).await {
        Ok(value) => snapshot.runtime = RuntimeState::Running(parse_health(&value)),
        Err((code, _)) if code == TransportErrorCode::RuntimeNotRunning.as_str() => {
            return snapshot;
        }
        Err((code, message)) => {
            snapshot.runtime = RuntimeState::Unavailable { code, message };
            return snapshot;
        }
    }
    let list = Command::List {
        include_removed: true,
        include_unsupported: true,
    };
    match query(registry, list).await {
        Ok(Value::Array(items)) => snapshot.watches = items.iter().map(parse_watch).collect(),
        Ok(_) => snapshot.list_error = Some("unexpected list result".into()),
        Err((code, message)) => snapshot.list_error = Some(format!("{code}: {message}")),
    }
    snapshot
}

/// Discover sources and probe each one concurrently.
pub async fn refresh(cfg: Discovery) -> Vec<WatcherSnapshot> {
    let sources = tokio::task::spawn_blocking(move || discover(&cfg))
        .await
        .unwrap_or_default();
    let tasks: Vec<_> = sources
        .into_iter()
        .map(|source| tokio::spawn(probe(source)))
        .collect();
    let mut snapshots = Vec::with_capacity(tasks.len());
    for task in tasks {
        if let Ok(snapshot) = task.await {
            snapshots.push(snapshot);
        }
    }
    snapshots
}

/// Recent attempts for one watch, newest first as returned by the owner.
pub async fn recent_attempts(registry: PathBuf, id: String) -> Result<Vec<AttemptInfo>, String> {
    let command = Command::Attempts {
        id,
        limit: ATTEMPT_LIMIT,
    };
    match query(registry, command).await {
        Ok(Value::Array(items)) => Ok(items.iter().map(parse_attempt).collect()),
        Ok(_) => Err("unexpected attempts result".into()),
        Err((code, message)) => Err(format!("{code}: {message}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn record_json(registry: &Path, sender: &str) -> String {
        json!({
            "schemaVersion": 1,
            "configRoot": "/unused",
            "telexExecutable": "/unused/telex",
            "watcherExecutable": "/unused/telex-watcher",
            "watcherRegistry": registry,
            "installRoot": "/unused",
            "backendProfile": "local",
            "sender": sender,
            "pollIntervalSeconds": 30,
            "environmentNames": ["TELEX_HOME"],
            "telexBuildId": "x",
            "watcherSha256": "x",
            "verificationToolSha256": "x",
            "processGuardSha256": null
        })
        .to_string()
    }

    fn write_record(root: &Path, dir: &str, body: &str) -> PathBuf {
        let path = root.join(dir).join(RECORD_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn parse_record_reads_registry_and_route() {
        let registry = std::env::temp_dir().join("reg.sqlite");
        let record = parse_record(record_json(&registry, "watcher:a").as_bytes()).unwrap();
        assert_eq!(record.registry, registry);
        assert_eq!(record.sender.as_deref(), Some("watcher:a"));
        assert_eq!(record.backend_profile.as_deref(), Some("local"));
    }

    #[test]
    fn parse_record_refuses_unsupported_or_relative() {
        let err = parse_record(br#"{"schemaVersion":2,"watcherRegistry":"/x"}"#).unwrap_err();
        assert!(err.contains("unsupported"), "{err}");
        let err =
            parse_record(br#"{"schemaVersion":1,"watcherRegistry":"rel/reg.sqlite"}"#).unwrap_err();
        assert!(err.contains("not absolute"), "{err}");
        assert!(parse_record(b"{").unwrap_err().contains("invalid"));
        assert!(parse_record(br#"{"schemaVersion":1}"#)
            .unwrap_err()
            .contains("watcherRegistry"));
    }

    #[cfg(windows)]
    #[test]
    fn parse_record_refuses_network_and_device_registries() {
        for registry in [
            r"\\server\share\registry.sqlite",
            r"\\?\UNC\server\share\registry.sqlite",
            r"\\.\pipe\registry.sqlite",
            r"\\?\GLOBALROOT\Device\Mup\server\share\registry.sqlite",
            r"\\?\pipe\registry.sqlite",
        ] {
            let body = json!({"schemaVersion": 1, "watcherRegistry": registry}).to_string();
            let err = parse_record(body.as_bytes()).unwrap_err();
            assert!(err.contains("not a local file path"), "{registry}: {err}");
        }
        for registry in [
            r"C:\w\registry.sqlite",
            r"\\?\C:\w\registry.sqlite",
            r"\\?\Volume{0b6c4a4e-0000-0000-0000-100000000000}\w\registry.sqlite",
        ] {
            let body = json!({"schemaVersion": 1, "watcherRegistry": registry}).to_string();
            assert!(parse_record(body.as_bytes()).is_ok(), "{registry}");
        }
    }

    #[test]
    fn discover_scans_default_and_sibling_records_and_merges_shared_registry() {
        let root = tempfile::tempdir().unwrap();
        let shared = root.path().join("rc8").join("registry.sqlite");
        let own = root.path().join("solo").join("registry.sqlite");
        write_record(
            root.path(),
            "watcher",
            &record_json(&own, "watcher:default"),
        );
        write_record(root.path(), "rc8", &record_json(&shared, "watcher:review"));
        write_record(root.path(), "rc9", &record_json(&shared, "watcher:review"));
        write_record(root.path(), "broken", "{not json");
        std::fs::create_dir_all(root.path().join("no-record")).unwrap();

        let sources = discover(&Discovery {
            config_root: Some(root.path().to_path_buf()),
            scan: true,
            ..Discovery::default()
        });
        let labels: Vec<String> = sources.iter().map(WatcherSource::label).collect();
        // Default record first, then siblings in name order; rc8/rc9 share one registry.
        assert_eq!(labels, vec!["watcher", "broken", "rc8 + rc9"]);
        assert_eq!(sources[0].sender.as_deref(), Some("watcher:default"));
        assert!(sources[1].record_error.is_some());
        assert!(sources[1].registry.is_none());
        assert_eq!(sources[2].records.len(), 2);
    }

    #[test]
    fn discover_without_scan_uses_only_explicit_inputs() {
        let root = tempfile::tempdir().unwrap();
        let registry = root.path().join("watch").join("registry.sqlite");
        let record = write_record(root.path(), "explicit", &record_json(&registry, "w:x"));
        let sources = discover(&Discovery {
            config_root: Some(root.path().to_path_buf()),
            scan: false,
            records: vec![record.clone(), record],
            registries: vec![registry.clone(), root.path().join("other").join("r.sqlite")],
        });
        // The duplicate record is ignored and the explicit registry merges into it.
        assert_eq!(sources.len(), 2);
        assert_eq!(sources[0].label(), "explicit + watch");
        assert_eq!(sources[1].label(), "other");
        assert!(sources[1].records.is_empty());
    }

    #[test]
    fn parse_watch_projects_route_lifecycle_and_failure() {
        let value = json!({
            "id": "pr-292",
            "lifecycle": "active",
            "health": "degraded",
            "eligibility": "eligible",
            "blockedReason": null,
            "diagnosticCategory": "detector-degraded",
            "consecutiveFailures": 3,
            "lastSuccessAt": "2026-12-10T19:31:03.714Z",
            "lastAttemptId": "attempt-2",
            "latestAttemptDurationMs": 3175,
            "nextDueMs": 1796931126615i64,
            "pendingOperationId": null,
            "restoreReviewRequired": false,
            "latestFailure": {
                "attemptId": "attempt-2",
                "diagnosticCategory": "detector-degraded",
                "stderrExcerpt": "gh: rate limited"
            },
            "registration": {
                "executable": "C:\\node.exe",
                "argvLength": 3,
                "target": "agent:impl",
                "sender": "watcher:impl",
                "intervalSeconds": 60,
                "attention": "next-checkpoint",
                "requiresDisposition": true
            }
        });
        let watch = parse_watch(&value);
        assert_eq!(watch.id, "pr-292");
        assert_eq!(watch.health, "degraded");
        assert_eq!(watch.target.as_deref(), Some("agent:impl"));
        assert_eq!(watch.consecutive_failures, 3);
        assert_eq!(watch.interval_seconds, Some(60));
        let failure = watch.latest_failure.unwrap();
        assert_eq!(failure.stderr_excerpt.as_deref(), Some("gh: rate limited"));
    }

    #[test]
    fn parse_watch_tolerates_unsupported_v1_without_registration() {
        let watch = parse_watch(&json!({
            "id": "legacy",
            "registration": null,
            "lifecycle": "removed",
            "health": "blocked",
            "blockedReason": "unsupported-registration-version",
            "latestFailure": null
        }));
        assert_eq!(watch.target, None);
        assert!(watch.latest_failure.is_none());
        assert!(watch.hidden_when_removed_filtered());
        let tombstone =
            parse_watch(&json!({"id":"t","lifecycle":"removed","pendingOperationId":"op"}));
        assert!(!tombstone.hidden_when_removed_filtered());
    }

    #[test]
    fn parse_health_reads_liveness_and_sender_errors() {
        let health = parse_health(&json!({
            "runtimeId": "watcher-runtime-1",
            "pid": 58220,
            "status": "running",
            "heartbeatAgeMs": 9000,
            "heartbeatStale": true,
            "productionReady": false,
            "registryRevision": 3,
            "diagnostics": ["sender-unready"],
            "senders": [{
                "backendProfile": "local",
                "ready": false,
                "requiredSenders": ["watcher:a"],
                "error": {"code": "daemon-unavailable", "message": "detail"}
            }]
        }));
        assert_eq!(health.pid, Some(58220));
        assert!(health.heartbeat_stale);
        assert_eq!(health.diagnostics, vec!["sender-unready"]);
        assert_eq!(
            health.senders[0].error.as_deref(),
            Some("daemon-unavailable")
        );
        // Missing heartbeat evidence is treated as stale, matching the projection.
        assert!(parse_health(&json!({})).heartbeat_stale);
    }

    #[test]
    fn parse_attempt_and_timestamps() {
        let attempt = parse_attempt(&json!({
            "id": "a1", "outcome": "failed", "startedAtMs": 10, "finishedAtMs": 25,
            "diagnosticCategory": "timeout", "stderrExcerpt": "", "stateCommitted": false
        }));
        assert_eq!(attempt.outcome.as_deref(), Some("failed"));
        assert_eq!(attempt.finished_at_ms, Some(25));
        assert_eq!(parse_ts_ms("1970-01-01T00:00:01.5Z"), Some(1500));
        assert_eq!(parse_ts_ms("not a time"), None);
    }

    #[tokio::test]
    async fn probe_reports_absent_owner_as_not_running() {
        let root = tempfile::tempdir().unwrap();
        let source = WatcherSource {
            labels: vec!["missing".into()],
            registry: Some(root.path().join("registry.sqlite")),
            records: Vec::new(),
            backend_profile: None,
            sender: None,
            record_error: None,
        };
        let snapshot = probe(source).await;
        assert_eq!(snapshot.runtime, RuntimeState::NotRunning);
        assert!(snapshot.watches.is_empty());
        // Probing must not create the registry.
        assert!(!root.path().join("registry.sqlite").exists());
    }

    #[tokio::test]
    async fn probe_reports_invalid_record_without_connecting() {
        let source = WatcherSource {
            labels: vec!["broken".into()],
            registry: None,
            records: vec![PathBuf::from("x")],
            backend_profile: None,
            sender: None,
            record_error: Some("unsupported installation record schemaVersion 9".into()),
        };
        match probe(source).await.runtime {
            RuntimeState::Unavailable { code, message } => {
                assert_eq!(code, "invalid-record");
                assert!(message.contains("schemaVersion 9"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[tokio::test]
    async fn timed_out_query_blocks_further_queries_until_it_resolves() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let abandoned = Abandoned::default();
        let calls = Arc::new(AtomicUsize::new(0));
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let limit = Duration::from_millis(50);

        // A wedged owner: the call does not finish within the limit.
        let counter = calls.clone();
        let started = std::time::Instant::now();
        let (code, message) = guarded(&abandoned, "reg".into(), limit, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async move {
                let _ = released.await;
                Ok(Value::Null)
            }
        })
        .await
        .unwrap_err();
        assert_eq!(code, "client-timeout");
        assert!(message.contains("did not answer"), "{message}");
        assert!(started.elapsed() < Duration::from_secs(5));

        // While it is still outstanding, no second query is issued to that registry...
        let counter = calls.clone();
        let (code, message) = guarded(&abandoned, "reg".into(), limit, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(Value::Null) }
        })
        .await
        .unwrap_err();
        assert_eq!(code, "client-timeout");
        assert!(message.contains("still running"), "{message}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // ...but other registries are unaffected.
        assert!(guarded(&abandoned, "other".into(), limit, || async {
            Ok(Value::Null)
        })
        .await
        .is_ok());

        // Once the abandoned call resolves, the registry is queried again.
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while abandoned.contains("reg") {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        let counter = calls.clone();
        let result = guarded(&abandoned, "reg".into(), limit, move || {
            counter.fetch_add(1, Ordering::SeqCst);
            async { Ok(json!("ok")) }
        })
        .await;
        assert_eq!(result.unwrap(), json!("ok"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn oversized_record_is_refused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("installation.json");
        std::fs::write(&path, vec![b' '; MAX_RECORD_BYTES as usize + 1]).unwrap();
        assert!(read_record(&path).unwrap_err().contains("larger than"));
        std::fs::write(&path, b"{}").unwrap();
        assert_eq!(read_record(&path).unwrap(), b"{}");
        assert!(read_record(root.path())
            .unwrap_err()
            .contains("not a regular file"));
    }

    // Contract with the Watcher: real evidence types projected by
    // `presentation::Envelope::from_response` (exactly what `--json` and the management
    // transport return) must parse into the fields the console renders.
    mod contract {
        use super::super::*;
        use serde_json::json;
        use telex_watcher::evidence::*;
        use telex_watcher::management::Response;
        use telex_watcher::presentation::Envelope;
        use telex_watcher::protocol_v2::Registration;

        const NOW_MS: i64 = 1_767_225_660_000; // 2026-01-01T00:01:00Z

        fn project(command: &str, response: Response) -> Result<Value, (String, String)> {
            envelope_value(Ok(Envelope::from_response(
                command, &response, None, NOW_MS,
            )))
        }

        fn runtime_health() -> RuntimeHealth {
            let corpus: Value = serde_json::from_str(include_str!(
                "../../telex-watcher/tests/fixtures/evidence-v2.json"
            ))
            .unwrap();
            let mut health: RuntimeHealth =
                serde_json::from_value(corpus["runtime"].clone()).unwrap();
            health.pid = 4242;
            health.heartbeat_at = "2026-01-01T00:00:59.000Z".into();
            health
        }

        fn watch() -> Watch {
            Watch {
                schema_version: 2,
                id: "pr-296".into(),
                registration: Some(Registration {
                    schema_version: 2,
                    id: "pr-296".into(),
                    command: vec!["pwsh".into(), "-File".into(), "secret-arg".into()],
                    interval_seconds: 60,
                    timeout_seconds: 90,
                    backend_profile: "local".into(),
                    sender: "watcher:fixture".into(),
                    target: "agent:impl".into(),
                    attention: "next-checkpoint".into(),
                    requires_disposition: true,
                    working_directory: std::env::current_dir().unwrap(),
                    environment_allowlist: vec!["GH_TOKEN".into()],
                    parameters: json!({"token": "secret-parameter"}),
                    initial_state: json!({}),
                }),
                registration_revision: 3,
                lifecycle: Lifecycle::Active,
                eligibility: Eligibility::Eligible,
                health: Health::Degraded,
                blocked_reason: None,
                activated_at: "2026-01-01T00:00:00.000Z".into(),
                last_success_at: Some("2026-01-01T00:00:30.000Z".into()),
                last_event_at: None,
                last_attempt_id: Some("attempt-2".into()),
                running_attempt_id: None,
                running_cancelled: false,
                state: json!({"cursor": "secret-state"}),
                logical_store_id: Some("store".into()),
                observed_logical_store_id: Some("store".into()),
                last_allocated_event_sequence: 4,
                last_committed_event_sequence: 4,
                pending_operation_id: None,
                next_due_ms: NOW_MS + 30_000,
                next_attempt_ms: NOW_MS + 30_000,
                suppressed_due_count: 0,
                coalesced_due: false,
                consecutive_failures: 2,
                latest_attempt_duration_ms: Some(1_250),
                diagnostic_category: Some(DiagnosticCategory::DetectorDegraded),
                latest_failure: Some(AttemptFailure {
                    attempt_id: "attempt-2".into(),
                    diagnostic_category: DiagnosticCategory::DetectorDegraded,
                    stderr_excerpt: Some("gh: rate limited".into()),
                }),
                restore_review_required: false,
                recurrence: Recurrence::default(),
            }
        }

        #[tokio::test]
        async fn running_owner_health_and_watches_parse_from_the_projection() {
            let source = WatcherSource {
                labels: vec!["fixture".into()],
                registry: Some(PathBuf::from("/reg/fixture.sqlite")),
                records: Vec::new(),
                backend_profile: None,
                sender: None,
                record_error: None,
            };
            let snapshot = probe_with(source, |registry, command| async move {
                assert_eq!(registry, PathBuf::from("/reg/fixture.sqlite"));
                match command {
                    Command::Health => project("health", Response::Health(runtime_health())),
                    Command::List {
                        include_removed: true,
                        include_unsupported: true,
                    } => project("list", Response::Watches(vec![watch()])),
                    other => panic!("unexpected command {}", other.name()),
                }
            })
            .await;

            let RuntimeState::Running(runtime) = &snapshot.runtime else {
                panic!("expected running, got {:?}", snapshot.runtime);
            };
            assert_eq!(runtime.pid, Some(4242));
            assert_eq!(runtime.heartbeat_age_ms, Some(1_000));
            assert!(!runtime.heartbeat_stale);
            assert!(runtime.status.is_some());
            assert!(runtime.registry_revision.is_some());
            assert_eq!(snapshot.list_error, None);

            let [w] = snapshot.watches.as_slice() else {
                panic!("expected one watch, got {:?}", snapshot.watches);
            };
            assert_eq!(w.id, "pr-296");
            assert_eq!(w.lifecycle, "active");
            assert_eq!(w.health, "degraded");
            assert_eq!(w.eligibility.as_deref(), Some("eligible"));
            assert_eq!(w.target.as_deref(), Some("agent:impl"));
            assert_eq!(w.sender.as_deref(), Some("watcher:fixture"));
            assert_eq!(w.backend_profile.as_deref(), Some("local"));
            assert_eq!(w.executable.as_deref(), Some("pwsh"));
            assert_eq!(w.argv_length, Some(3));
            assert_eq!(w.interval_seconds, Some(60));
            assert_eq!(w.timeout_seconds, Some(90));
            assert_eq!(w.attention.as_deref(), Some("next-checkpoint"));
            assert_eq!(w.requires_disposition, Some(true));
            assert_eq!(w.consecutive_failures, 2);
            assert_eq!(w.diagnostic_category.as_deref(), Some("detector-degraded"));
            assert_eq!(
                w.last_success_at.as_deref(),
                Some("2026-01-01T00:00:30.000Z")
            );
            assert_eq!(w.last_attempt_id.as_deref(), Some("attempt-2"));
            assert_eq!(w.latest_attempt_duration_ms, Some(1_250));
            assert_eq!(w.next_due_ms, Some(NOW_MS + 30_000));
            assert_eq!(w.last_committed_event_sequence, Some(4));
            let failure = w.latest_failure.as_ref().unwrap();
            assert_eq!(failure.attempt_id.as_deref(), Some("attempt-2"));
            assert_eq!(failure.stderr_excerpt.as_deref(), Some("gh: rate limited"));
            // The projection never carries detector secrets, so neither can the console.
            let debug = format!("{snapshot:?}");
            for secret in ["secret-arg", "secret-parameter", "secret-state", "GH_TOKEN"] {
                assert!(!debug.contains(secret), "{secret} leaked");
            }
        }

        #[test]
        fn attempts_parse_from_the_projection() {
            let attempt = Attempt {
                schema_version: 2,
                id: "attempt-2".into(),
                watch_id: "pr-296".into(),
                runtime_id: "runtime".into(),
                registration_revision: 3,
                started_at: "2026-01-01T00:00:58.000Z".into(),
                started_at_ms: NOW_MS - 2_000,
                finished_at_ms: Some(NOW_MS - 750),
                command: vec!["pwsh".into()],
                working_directory: std::env::current_dir().unwrap(),
                prior_state_hash: "hash".into(),
                outcome: AttemptOutcome::Failed,
                diagnostic_category: Some(DiagnosticCategory::Timeout),
                diagnostic: Some("raw diagnostic".into()),
                stderr_excerpt: Some("tail".into()),
                containment: None,
                state_committed: false,
            };
            let Value::Array(items) =
                project("attempts", Response::Attempts(vec![attempt])).unwrap()
            else {
                panic!("attempts must project to an array");
            };
            assert_eq!(
                parse_attempt(&items[0]),
                AttemptInfo {
                    id: "attempt-2".into(),
                    outcome: Some("failed".into()),
                    started_at_ms: Some(NOW_MS - 2_000),
                    finished_at_ms: Some(NOW_MS - 750),
                    diagnostic_category: Some("timeout".into()),
                    stderr_excerpt: Some("tail".into()),
                    state_committed: Some(false),
                }
            );
        }
    }
}
