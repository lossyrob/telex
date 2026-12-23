//! Managed ownership is separate from attendance. Only an enrolled supervisor
//! may issue a launch permit; the child consumes it at endpoint publication.
use super::*;
use crate::daemon_bootstrap::{self, SelectionToken};
use crate::platform_fs::{self as fs, OwnerPrivateAdvisoryLock};
use crate::session_watch::{self, ProcessExitWatch};

#[path = "daemon_handoff.rs"]
pub(crate) mod handoff;
#[path = "daemon_registration.rs"]
mod registration;
#[cfg_attr(windows, path = "daemon_scheduler.rs")]
#[cfg_attr(target_os = "macos", path = "daemon_launchd.rs")]
mod scheduler;
#[cfg(target_os = "macos")]
pub(super) fn require_gui() -> anyhow::Result<()> {
    scheduler::require_gui()
}
#[path = "daemon_service.rs"]
pub(crate) mod service;
#[path = "daemon_watcher.rs"]
pub(crate) mod watcher;

const PERMIT: &str = "TELEX_MANAGED_LAUNCH";
const RECORD: &str = "enrollment.json";
// Bump for incompatible enrollment, launcher, Watcher grant or drain changes.
pub(crate) const CONTRACT_VERSION: u32 = 2;
#[cfg(target_os = "macos")]
pub(crate) const ACTIVATION_ID: &str = "launchd-gui-v1";
pub(crate) const JOURNAL: &str = "offline-rescue-v2";

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Permit {
    nonce: String,
    expires: u64,
}

impl Permit {
    // SAFETY: GetTickCount64 takes no arguments. Both processes use the
    // same boot-relative clock, independent of wall-clock corrections.
    #[cfg(windows)]
    fn ticks() -> u64 {
        unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount64() }
    }

    #[cfg(target_os = "macos")]
    fn ticks() -> u64 {
        // Includes sleep. A wall-clock adjustment cannot extend a permit.
        unsafe extern "C" {
            fn clock_gettime_nsec_np(clock: libc::clockid_t) -> u64;
        }
        // SAFETY: Darwin accepts CLOCK_MONOTONIC and takes no pointers.
        unsafe { clock_gettime_nsec_np(libc::CLOCK_MONOTONIC) / 1_000_000 }
    }

    fn check(&self) -> Result<()> {
        if Self::ticks() >= self.expires {
            return Err(refuse("launch permit expired"));
        }
        Ok(())
    }

    fn revoke(&self, paths: &DaemonPaths, generation: u64, failure: Failure) -> Result<()> {
        let _lock = transition(paths)?;
        let mut state = read(paths)?;
        if state.generation != generation || !state.running || state.exhausted {
            return Ok(());
        }
        // An admitted child already consumed this permit. It must remain
        // available for adoption even if its first HelloAck was too slow.
        if state.permit.as_ref() == Some(self) {
            state.permit = None;
            state.latch_if_spent();
        } else if state.child.is_none() {
            return Ok(());
        }
        state.last_failure = Some(failure);
        save(paths, &state)
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct Child {
    pid: u32,
    started: u64,
    instance: String,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Failure {
    StartupTimeout,
    StartupUnconfirmed,
    ObservedExit,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Enrollment {
    version: u32,
    journal: String,
    host: String,
    scope: String,
    run_dir: PathBuf,
    config: PathBuf,
    selection: SelectionToken,
    selected_digest: String,
    generation: u64,
    running: bool,
    // Charge before launching, including launches that never publish. A
    // replacement supervisor must not reset the failure budget.
    starts: usize,
    exhausted: bool,
    agent_reset_used: bool,
    last_failure: Option<Failure>,
    permit: Option<Permit>,
    child: Option<Child>,
    supervisor: Option<(u32, u64)>,
    registration: Option<String>,
    enabled: bool,
    watcher: Option<watcher::Role>,
    anchor: PathBuf,
    pending: Option<handoff::Pending>,
    last_switch: Option<handoff::Outcome>,
}

impl Enrollment {
    fn latch_if_spent(&mut self) {
        if self.starts >= CRASHLOOP_MAX {
            self.exhausted = true;
        }
    }
}

fn refuse(reason: impl std::fmt::Display) -> DaemonError {
    DaemonError::Incompatible(format!("managed daemon: {reason}"))
}

fn refusal(reason: &'static str, message: impl std::fmt::Display) -> DaemonError {
    DaemonError::Managed {
        reason,
        message: message.to_string(),
    }
}

pub(crate) fn retryable(reason: &str) -> bool {
    matches!(
        reason,
        "managed_restarting" | "switch_pending" | "activation_unconfirmed"
    )
}

#[cfg(debug_assertions)]
pub(super) fn test_barrier(variable: &str) -> Result<()> {
    let Some(marker) = std::env::var_os(variable).map(PathBuf::from) else {
        return Ok(());
    };
    std::fs::File::create_new(&marker).map_err(|e| io_err("creating test barrier", e))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    while marker
        .try_exists()
        .map_err(|e| io_err("checking test barrier", e))?
    {
        if Instant::now() >= deadline {
            return Err(refuse("test barrier timed out"));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn directory(paths: &DaemonPaths) -> PathBuf {
    // An alternate run directory must not hide enrollment for the same pipe.
    paths
        .singleton
        .config_root
        .join("managed-runtime")
        .join(&paths.singleton_hash)
}

fn create_directory(paths: &DaemonPaths) -> Result<PathBuf> {
    fs::open_or_create_owner_private_dir(&paths.singleton.config_root.join("managed-runtime"))?;
    fs::open_or_create_owner_private_dir(&directory(paths)).map_err(Into::into)
}

fn enrolled(paths: &DaemonPaths) -> Result<bool> {
    // A dangling junction is not evidence that a client is portable.
    let parent = paths.singleton.config_root.join("managed-runtime");
    match std::fs::symlink_metadata(&parent) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(io_err("checking managed scopes", error)),
        Ok(_) => fs::open_owner_private_dir(&parent)?,
    };
    match std::fs::symlink_metadata(directory(paths)) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(io_err("checking managed enrollment", error)),
    }
}

fn read(paths: &DaemonPaths) -> Result<Enrollment> {
    let state = read_record(paths).map_err(|error| refusal("conflicting_enrollment", error))?;
    if let Some(reason) = scope_mismatch(paths, &state)? {
        return Err(refusal("conflicting_enrollment", reason));
    }
    Ok(state)
}

fn scope_mismatch(paths: &DaemonPaths, state: &Enrollment) -> Result<Option<&'static str>> {
    Ok(if state.run_dir != paths.run_dir {
        Some("run_dir_mismatch")
    } else if state.config != crate::profiles::config_path().map_err(refuse)? {
        Some("config_mismatch")
    } else {
        None
    })
}

fn read_record(paths: &DaemonPaths) -> Result<Enrollment> {
    if !enrolled(paths)? {
        return Err(refuse("not enrolled"));
    }
    let dir = fs::open_owner_private_dir(&directory(paths))?;
    let bytes = fs::read_owner_only_file(&dir.join(RECORD), 64 * 1024)?;
    let state: Enrollment = serde_json::from_slice(&bytes)?;
    if state.version != CONTRACT_VERSION
        || state.journal != JOURNAL
        || state.generation == 0
        || state.host != fs::host_id()?
        || state.scope != paths.singleton.material()
        || state.selection.protocol_major != paths.singleton.protocol_major
        || state.starts > CRASHLOOP_MAX
        || (state.running && !state.enabled)
        || (state.child.is_some() && state.permit.is_some())
    {
        return Err(refuse("unknown or conflicting enrollment"));
    }
    Ok(state)
}

fn save(paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
    fs::replace_owner_only_file_atomic(
        &directory(paths).join(RECORD),
        &serde_json::to_vec(state)?,
    )?;
    Ok(())
}

fn lock(paths: &DaemonPaths, name: &str) -> Result<OwnerPrivateAdvisoryLock> {
    if !enrolled(paths)? {
        return Err(refuse("not enrolled"));
    }
    let dir = fs::open_owner_private_dir(&directory(paths))?;
    fs::try_acquire_owner_private_advisory_lock(&dir.join(name)).map_err(Into::into)
}

fn transition(paths: &DaemonPaths) -> Result<OwnerPrivateAdvisoryLock> {
    transition_until(paths, Instant::now() + CONNECT_ATTEMPT_TIMEOUT)
}

fn transition_until(paths: &DaemonPaths, deadline: Instant) -> Result<OwnerPrivateAdvisoryLock> {
    loop {
        match lock(paths, "transition.lock") {
            Err(DaemonError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            other => return other,
        }
    }
}

fn requires_owner(paths: &DaemonPaths, executable: &Path) -> Result<bool> {
    Ok(enrolled(paths)?
        || service::reserved(paths, executable)
            .map_err(|error| refusal("unverified_index", error))?)
}

/// Only launch-capable connectors reach here. A missing peer permits a
/// demand request, never a private launch or a change of service intent.
pub(super) fn awaiting_owner(
    deadline: Instant,
    next_demand: &mut Instant,
    last_error: Option<&DaemonError>,
) -> Result<bool> {
    let paths = DaemonPaths::current()?;
    if !enrolled(&paths)? {
        return Ok(false);
    }
    let state = read(&paths)?;
    active(&state, state.generation)?;
    service::verify_selection(&state)?;
    if Instant::now() >= deadline {
        let starting = state.permit.as_ref().is_some_and(|p| p.check().is_ok())
            || service::live_supervisor(&state).is_some();
        if !starting {
            return Err(refusal(
                "managed_owner_required",
                "no verified activation in progress; inspect service status",
            ));
        }
        return Err(refusal(
            "managed_restarting",
            "managed owner not yet ready; retry later",
        ));
    }
    if state.registration.is_some()
        && matches!(last_error, Some(DaemonError::NotRunning(_)))
        && service::live_supervisor(&state).is_none()
        && Instant::now() >= *next_demand
        && service::demand(&paths, &state, service::run_task)?
    {
        *next_demand = Instant::now() + Duration::from_secs(1);
    }
    Ok(true)
}

pub(super) fn check_attendance(paths: &DaemonPaths) -> Result<()> {
    if requires_owner(paths, &canonical_current_exe()?)? {
        let state = read(paths)?;
        if let Some(reason) = launch_blocker(&state) {
            return Err(refusal(
                reason,
                "managed daemon unavailable; inspect service status",
            ));
        }
    }
    Ok(())
}

/// Launch-capable clients must also check a surviving peer's selected
/// version. Withdrawal and diagnostic probes use their own admission.
pub(super) fn check_registration() -> Result<()> {
    let paths = DaemonPaths::current()?;
    if enrolled(&paths)? {
        let state = read(&paths)?;
        active(&state, state.generation)?;
        service::verify_selection(&state)?;
    }
    Ok(())
}

pub(super) fn require_portable(paths: &DaemonPaths, executable: &Path) -> Result<()> {
    if requires_owner(paths, executable)? {
        let state = read(paths)?;
        return Err(refusal(
            launch_blocker(&state).unwrap_or("managed_owner_required"),
            "client launch is disabled; inspect service status",
        ));
    }
    Ok(())
}

fn launch_blocker(state: &Enrollment) -> Option<&'static str> {
    if !state.running {
        Some("desired_stopped")
    } else if state.pending.as_ref().is_some_and(|p| p.repair_required) {
        Some("repair_required")
    } else if state.exhausted {
        Some("restart_exhausted")
    } else {
        None
    }
}

pub(crate) fn status(paths: &DaemonPaths) -> Result<Option<serde_json::Value>> {
    let conflict = |detail: &str| {
        serde_json::json!({
            "reason": "conflicting_enrollment", "detail": detail,
            "action": "verify the original scope and registration; do not launch or drain",
        })
    };
    match requires_owner(paths, &canonical_current_exe()?) {
        Ok(false) => return Ok(None),
        Err(_) => return Ok(Some(conflict("unverified_index"))),
        Ok(true) => {}
    }
    let state = match read_record(paths) {
        Ok(state) => state,
        Err(_) => return Ok(Some(conflict("unverified_record"))),
    };
    if state.registration.is_some() && service::verify_index(paths, &state).is_err() {
        return Ok(Some(conflict("unverified_index")));
    }
    if let Some(reason) = scope_mismatch(paths, &state)? {
        return Ok(Some(conflict(reason)));
    }
    Ok(Some(describe(&state)))
}

pub(crate) fn report_conflict(
    fmt: crate::output::Format,
    managed: &serde_json::Value,
) -> Option<i32> {
    if managed["reason"] != "conflicting_enrollment" {
        return None;
    }
    let known = matches!(
        managed["detail"].as_str(),
        Some("run_dir_mismatch" | "config_mismatch")
    );
    let mode = if known { "managed" } else { "unknown" };
    let out = serde_json::json!({
        "mode":mode, "authenticated":false, "readiness":"unverified",
        "reason":managed["reason"], "managed":managed,
    });
    crate::output::emit(fmt, &out, || {
        println!(
            "Daemon mode {mode}, readiness unverified ({}): {}",
            managed["detail"], managed["action"]
        );
    });
    Some(i32::from(!known))
}

fn describe(state: &Enrollment) -> serde_json::Value {
    let supervisor = service::live_supervisor(state).map(|(pid, _)| pid);
    let action = if state.pending.as_ref().is_some_and(|p| p.offline_rescue) {
        Some("retry explicit rollback to pending_switch.target from the pinned entry while stopped")
    } else if state.pending.as_ref().is_some_and(|p| p.repair_required) {
        Some("use the pinned entry to roll back explicitly to enrolled_version; do not delete the journal")
    } else if !state.running {
        None
    } else if state.pending.is_some() && supervisor.is_none() {
        Some("inspect the handoff; if interrupted, use service start --expect-generation N with this generation")
    } else if state.exhausted && state.agent_reset_used {
        Some("agent recovery exhausted; stop retrying and request operator intervention")
    } else {
        state.exhausted.then_some("inspect the failure, then run service start --expect-generation N with this generation once")
    };
    serde_json::json!({
        "reason": launch_blocker(state),
        "generation": state.generation,
        "desired": if state.running { "running" } else { "stopped" },
        "restart_exhausted": state.exhausted,
        "agent_reset_used": state.agent_reset_used,
        "last_failure": state.last_failure,
        "action": action,
        "charged_starts": state.starts,
        "enabled": state.enabled,
        "watcher": state.watcher.as_ref().map(watcher::Role::status),
        "pending_switch": state.pending.as_ref().map(handoff::Pending::status),
        "last_switch": state.last_switch,
        "enrolled_version": state.selection.tag,
        "supervisor_pid": supervisor,
    })
}

pub(crate) fn check_peer(paths: &DaemonPaths, cap: &CapFile, executable: &Path) -> Result<()> {
    if requires_owner(paths, executable)? {
        let state = read(paths)?;
        let child = state
            .child
            .ok_or_else(|| refusal("peer_mismatch", "no admitted daemon"))?;
        if cap.server_pid != Some(child.pid)
            || cap.server_start_time != Some(child.started)
            || cap.instance_id != child.instance
        {
            return Err(refusal(
                "peer_mismatch",
                "peer differs from enrolled instance",
            ));
        }
    }
    Ok(())
}

pub(crate) fn require_legacy_drain(paths: &DaemonPaths) -> Result<()> {
    if requires_owner(paths, &canonical_current_exe()?)? {
        return Err(refusal(
            "managed_stop_required",
            "legacy drain cannot stop a managed daemon; use station stop for session cleanup",
        ));
    }
    Ok(())
}

pub(super) fn verify_withdrawal(
    paths: &DaemonPaths,
    instance: &str,
    generation: u64,
) -> Result<()> {
    let _lock = transition(paths)?;
    let state = read(paths)?;
    if state.running
        || state.generation != generation
        || state.child.as_ref().map(|child| child.instance.as_str()) != Some(instance)
    {
        return Err(refuse("no matching service withdrawal for this daemon"));
    }
    Ok(())
}

fn revoke_launch(paths: &DaemonPaths, state: &mut Enrollment) -> Result<()> {
    state.generation = state
        .generation
        .checked_add(1)
        .ok_or_else(|| refuse("generation overflow"))?;
    state.running = false;
    state.permit = None;
    state.supervisor = None;
    if let Some(role) = &mut state.watcher {
        role.permit = None;
    }
    save(paths, state)
}

/// Only service lifecycle commands call this. None means withdrawal is
/// durable and endpoint exclusion proves there is no child left to drain.
pub(crate) fn withdraw(
    paths: &DaemonPaths,
    deadline: Instant,
) -> Result<Option<(u64, SelectionToken)>> {
    // Publication holds this lock through the capability write. Use the
    // caller's remaining drain budget, not the short peer-connect timeout.
    let _lock = transition_until(paths, deadline)?;
    let mut state = read(paths)?;
    revoke_launch(paths, &mut state)?;
    if state
        .child
        .as_ref()
        .is_some_and(|c| !session_watch::process_exited_with_start_time(c.pid, c.started))
    {
        return Ok(Some((state.generation, state.selection)));
    }
    // Missing metadata does not establish absence. Require the same OS
    // exclusion a new daemon would need, without sending a drain to a stranger.
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    Ok(None)
}

pub(super) struct Publication {
    state: Enrollment,
    _lock: OwnerPrivateAdvisoryLock,
}

impl Publication {
    pub(super) fn admit(
        paths: &DaemonPaths,
        evidence: Option<daemon_bootstrap::ChildBootstrapEvidence>,
    ) -> Result<Option<Self>> {
        let permit = std::env::var_os(PERMIT);
        std::env::remove_var(PERMIT);
        if permit.is_none() {
            require_portable(paths, &canonical_current_exe()?)?;
            return Ok(None);
        }
        let permit = permit
            .and_then(|p| p.into_string().ok())
            .ok_or_else(|| refuse("no launch permit"))?;
        let _lock = transition(paths)?;
        let state = read(paths)?;
        let evidence = evidence.ok_or_else(|| refuse("missing installed-current admission"))?;
        if !state.running
            || state.exhausted
            || state.permit.as_ref().map(|p| &p.nonce) != Some(&permit)
            || evidence.admission_version.is_none()
            || evidence.startup_executable_file_identity != state.selection.file_identity
            || daemon_bootstrap::resolve_installed_current(&state.selection.trusted_root)
                .map_err(DaemonError::Bootstrap)?
                != state.selection
        {
            return Err(refuse("withdrawn or stale launch"));
        }
        state
            .permit
            .as_ref()
            .ok_or_else(|| refuse("missing permit"))?
            .check()?;
        Ok(Some(Self { state, _lock }))
    }

    pub(super) fn publish(
        mut self,
        paths: &DaemonPaths,
        cap: &CapFile,
    ) -> Result<OwnerPrivateAdvisoryLock> {
        // A child can be suspended after bind while holding the transition
        // lock. The deadline must also be enforced here, not just by its owner.
        self.state
            .permit
            .take()
            .ok_or_else(|| refuse("missing permit"))?
            .check()?;
        let (pid, started) = cap_required_peer_identity(cap)?;
        self.state.child = Some(Child {
            pid,
            started,
            instance: cap.instance_id.clone(),
        });
        save(paths, &self.state)?;
        Ok(self._lock)
    }
}

fn active(state: &Enrollment, generation: u64) -> Result<()> {
    if !state.running {
        return Err(refusal("desired_stopped", "activation withdrawn"));
    }
    if state.generation != generation {
        return Err(refusal("superseded", "activation generation superseded"));
    }
    if let Some(pending) = &state.pending {
        return Err(refusal(
            pending.reason(),
            if pending.repair_required {
                "cannot verify the selected bundle; inspect service status for repair"
            } else {
                "inspect service status; if the owner was lost, use service start --expect-generation N with the observed generation"
            },
        ));
    }
    if state.exhausted {
        return Err(refusal("restart_exhausted", "restart budget exhausted"));
    }
    Ok(())
}

fn launch(
    paths: &DaemonPaths,
    generation: u64,
    resolved: &ResolvedBootstrap,
    result: &Path,
    permit: &Permit,
) -> Result<()> {
    let _lock = transition(paths)?;
    let mut state = read(paths)?;
    active(&state, generation)?;
    if Some(&state.selection) != resolved.selection.as_ref() {
        return Err(refuse("selected image changed"));
    }
    if let Some(child) = &state.child {
        if !session_watch::process_exited_with_start_time(child.pid, child.started) {
            return Err(refuse("prior daemon exit not proven"));
        }
    }
    if state.starts >= CRASHLOOP_MAX {
        state.latch_if_spent();
        state.permit = None;
        save(paths, &state)?;
        return Err(refusal("restart_exhausted", "restart budget exhausted"));
    }
    permit.check()?;
    state.starts += 1;
    state.child = None;
    state.supervisor = None;
    state.permit = Some(permit.clone());
    save(paths, &state)?;
    #[cfg(debug_assertions)]
    if state.starts == CRASHLOOP_MAX && state.registration.is_none() {
        test_barrier("TELEX_TEST_LAST_CHARGE_BEFORE_SPAWN")?;
    }
    let mut env = daemon_bootstrap::spawn_env(&state.selection, result);
    env.push((PERMIT.into(), permit.nonce.clone().into()));
    spawn_daemon_process_bootstrap(
        resolved.spawn_executable(),
        &env,
        #[cfg(windows)]
        Some(&resolved.exe_witness),
    )
}

async fn ensure(
    paths: &DaemonPaths,
    generation: u64,
    store: &str,
    permit: &Permit,
) -> Result<ProcessExitWatch> {
    let state = read(paths)?;
    active(&state, generation)?;
    service::verify_selection(&state)?;
    let resolved = resolve_managed_selection(state.selection, &state.anchor).await?;
    let result = paths
        .run_dir
        .join(format!("{}.json", random_token("managed-start")?));
    let mut may_launch = true;
    loop {
        if let Some(error) = daemon_bootstrap::take_child_bootstrap_failure(&result) {
            return Err(DaemonError::Bootstrap(error));
        }
        match connect_existing_against_resolved(store, &resolved).await {
            Ok(mut client) => {
                let cap = read_cap_file(&paths.cap_path)?;
                let response = client
                    .request(&Request::Status {
                        store_key: None,
                        detail: false,
                        proof: Some(cap.admin_cap.clone()),
                    })
                    .await?;
                if !matches!(response, Response::StatusReport { status } if status.instance_id == cap.instance_id)
                {
                    return Err(refuse("instance did not authenticate readiness"));
                }
                let (pid, started) = cap_required_peer_identity(&cap)?;
                let watch = ProcessExitWatch::open(pid, started).map_err(refuse)?;
                let _lock = transition(paths)?;
                let mut current = read(paths)?;
                active(&current, generation)?;
                check_peer(paths, &cap, &resolved.expected_exe)?;
                current.supervisor = Some((
                    std::process::id(),
                    current_process_start_time_for_cap()?
                        .ok_or_else(|| refuse("unknown supervisor identity"))?,
                ));
                save(paths, &current)?;
                drop(client);
                return Ok(watch);
            }
            Err(DaemonError::NotRunning(_)) if may_launch => {
                launch(paths, generation, &resolved, &result, permit)?;
                may_launch = false;
            }
            // The first pre-publication probe can occupy the only pipe
            // instance until accept starts. Neither this nor a pending cap
            // authorizes another launch, even if the endpoint then vanishes.
            Err(DaemonError::Timeout(_) | DaemonError::PeerCapabilityPending(_)) => {
                may_launch = false;
            }
            Err(DaemonError::NotRunning(_)) => {}
            Err(error) => return Err(error),
        }
        active(&read(paths)?, generation)?;
        tokio::time::sleep(BACKOFF_INITIAL).await;
    }
}

fn monitor_child(
    paths: &DaemonPaths,
    generation: u64,
    watch: ProcessExitWatch,
    stable_at: Instant,
) -> Result<()> {
    #[cfg(debug_assertions)]
    test_barrier("TELEX_TEST_BEFORE_EXIT_OBSERVATION")?;
    let mut credited = false;
    loop {
        let poll = Instant::now() + Duration::from_millis(500);
        let deadline = if credited { poll } else { poll.min(stable_at) };
        if watch.wait_until(deadline).map_err(refuse)? {
            return Ok(());
        }
        // A stop can be interrupted after revocation but before drain. The
        // surviving child must not keep the old election alive indefinitely.
        let current = read(paths)?;
        if !current.running || current.generation != generation || current.pending.is_some() {
            return Ok(());
        }
        if credited || Instant::now() < stable_at {
            continue;
        }
        let _lock = transition(paths)?;
        let mut state = read(paths)?;
        if !state.running || state.generation != generation {
            return Ok(());
        }
        // A delayed observer can wake well after an early death. Only an
        // unsignaled, identity-bound handle *now* proves survival. Persist
        // that evidence even if this supervisor dies before the child does.
        if watch.wait_until(Instant::now()).map_err(refuse)? {
            return Ok(());
        }
        // A Darwin exit probe treats an unreadable identity as possibly
        // alive. That is enough to forbid replacement, never to earn credit.
        #[cfg(target_os = "macos")]
        if !state.child.as_ref().is_some_and(|child| {
            child.pid == watch.pid()
                && session_watch::capture_process_start_time(child.pid) == Some(child.started)
                && !session_watch::process_exited_with_start_time(child.pid, child.started)
        }) {
            return Err(refuse("cannot verify stable daemon identity"));
        }
        if state.starts != 0 || state.agent_reset_used {
            state.starts = 0;
            state.agent_reset_used = false;
            state.last_failure = None;
            save(paths, &state)?;
        }
        credited = true;
    }
}

fn elect(
    paths: &DaemonPaths,
    generation: u64,
    registration: Option<&str>,
) -> Result<(OwnerPrivateAdvisoryLock, bool)> {
    let owner = lock(paths, "owner.lock")?;
    let state = read(paths)?;
    if state.registration.as_deref() != registration
        || (registration.is_none() && !cfg!(all(debug_assertions, feature = "sqlite")))
    {
        return Err(refuse("activation must come through the registered entry"));
    }
    // A pending handoff is settled by the elected owner, not by demand.
    if !state.running || state.generation != generation || state.exhausted {
        active(&state, generation)?;
    }
    Ok((owner, state.watcher.is_some()))
}

pub(crate) async fn supervise(
    generation: u64,
    store: &str,
    registration: Option<&str>,
) -> Result<()> {
    let paths = DaemonPaths::current()?;
    let (_owner, enrolled_watcher) = elect(&paths, generation, registration)?;
    loop {
        if let Some(id) = registration {
            service::verify_activation(&paths, id).map_err(refuse)?;
        }
        if read(&paths)?.pending.is_some() {
            handoff::recover(&paths).await.map_err(refuse)?;
        }
        let permit = Permit {
            nonce: random_token("launch")?,
            expires: Permit::ticks().saturating_add(READINESS_TIMEOUT.as_millis() as u64),
        };
        let outcome = tokio::time::timeout(
            READINESS_TIMEOUT,
            ensure(&paths, generation, store, &permit),
        )
        .await;
        let watch = match outcome {
            Ok(Ok(watch)) => watch,
            Ok(Err(error)) => {
                permit.revoke(&paths, generation, Failure::StartupUnconfirmed)?;
                return Err(error);
            }
            Err(_) => {
                permit.revoke(&paths, generation, Failure::StartupTimeout)?;
                return Err(refuse("authenticated readiness deadline expired"));
            }
        };
        // Do not retain selector admission while waiting for a drain or exit.
        let stable_at = Instant::now() + CRASHLOOP_WINDOW;
        let scope = paths.clone();
        let monitor = tokio::task::spawn_blocking(move || {
            monitor_child(&scope, generation, watch, stable_at)
        });
        if enrolled_watcher {
            tokio::select! {
                result = monitor => result.map_err(refuse)??,
                never = watcher::maintain(&paths, generation, registration) => match never {},
            }
        } else {
            monitor.await.map_err(refuse)??;
        }
        {
            let _lock = transition(&paths)?;
            let mut state = read(&paths)?;
            if !state.running || state.generation != generation {
                return Ok(());
            }
            if state.pending.is_some() {
                continue;
            }
            state.last_failure = Some(Failure::ObservedExit);
            state.latch_if_spent();
            save(&paths, &state)?;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub(super) fn enroll_fixture(root: &Path, watcher: Option<watcher::Role>) -> Result<()> {
    let paths = DaemonPaths::current()?;
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    let selection =
        daemon_bootstrap::resolve_installed_current(root).map_err(DaemonError::Bootstrap)?;
    let dir = create_directory(&paths)?;
    let state = Enrollment {
        version: CONTRACT_VERSION,
        journal: JOURNAL.to_owned(),
        host: fs::host_id()?,
        scope: paths.singleton.material(),
        run_dir: paths.run_dir,
        config: crate::profiles::config_path().map_err(refuse)?,
        anchor: selection.target_exe.clone(),
        selected_digest: crate::bundle::file_sha256(
            &root
                .join("versions")
                .join(&selection.tag)
                .join("manifest.json"),
        )
        .map_err(refuse)?,
        selection,
        pending: None,
        last_switch: None,
        generation: 1,
        running: true,
        starts: 0,
        exhausted: false,
        agent_reset_used: false,
        last_failure: None,
        permit: None,
        child: None,
        supervisor: None,
        registration: None,
        enabled: true,
        watcher,
    };
    fs::write_owner_only_file_exact(&dir.join(RECORD), &serde_json::to_vec(&state)?)?;
    Ok(())
}

#[test]
fn managed_v2_journal_round_trips_and_rejects_earlier_preview_shapes() {
    use serde_json::json;
    let pin = |tag: &str| {
        json!({
            "trusted_root":"C:\\fixture","root_identity":{"kind":"windows-volume-file-id","high":1,"low":2},
            "tag":tag,"package_version":"0.3.2","build_id":tag,"schema_min":2,"schema_max":3,
            "protocol_major":1,"protocol_minor":6,"required_capabilities":[],
            "application_bootstrap_admission_version":1,
            "target_exe":format!("C:\\fixture\\versions\\{tag}\\telex.exe"),
            "file_identity":{"kind":"windows-volume-file-id","high":1,"low":3}
        })
    };
    let mut fixture = json!({
        "version":2,"journal":"offline-rescue-v2","host":"test","scope":"fixture",
        "run_dir":"C:\\run","config":"C:\\config.toml","selection":pin("old"),
        "selected_digest":"before","generation":7,"running":false,"starts":3,"exhausted":true,
        "agent_reset_used":true,"last_failure":"observed_exit","permit":null,"child":null,
        "supervisor":null,"registration":"fixture","enabled":false,
        "watcher":{"path":"C:\\record","registry":"C:\\registry","fingerprint":"old",
            "desired":false,"starts":1,"child":null,"permit":null,"ready":false},
        "anchor":"C:\\fixture\\versions\\old\\telex.exe",
        "pending":{"id":"op","generation":7,"target":pin("new"),"before_digest":"before",
            "after_digest":"after","watcher_after":"new","repair_required":true,"offline_rescue":true},
        "last_switch":{"id":"prior","selected":"old","committed":true}
    });
    let record: Enrollment = serde_json::from_value(fixture.clone()).unwrap();
    assert_eq!(record.version, CONTRACT_VERSION);
    assert_eq!(record.journal, JOURNAL);
    assert_eq!(serde_json::to_value(record).unwrap(), fixture);
    fixture["pending"]
        .as_object_mut()
        .unwrap()
        .remove("offline_rescue");
    assert!(serde_json::from_value::<Enrollment>(fixture.clone()).is_err());
    fixture["pending"] = serde_json::Value::Null;
    fixture.as_object_mut().unwrap().remove("journal");
    assert!(serde_json::from_value::<Enrollment>(fixture).is_err());
}
