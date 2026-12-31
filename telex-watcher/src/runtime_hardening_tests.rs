//! Independent #245 evidence, retaining the #234/#239 outage battery unchanged.
//!
//! Idle and mid-attempt deaths use the ordinary CLI. The test host gates
//! detector admission for capacity and shared rounds. Its send barrier holds
//! after durable send intent, before polling send, not after acceptance.
//! All transport acceptance, exact reconciliation and recipient multiplicity
//! assertions use the public Application Client, on both live backend routes.

use crate::evidence::*;
use crate::isolation::{self, Isolation};
use crate::management::Command;
use crate::registry_v2::{now_ms, Registry};
use crate::{protocol_v2, transport, Runtime, RuntimeConfig};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::time::Duration;
use telex::application_client::*;
use tokio::time::{sleep, timeout, Instant};

const PROFILE: &str = "hardening-test";
const TARGET: &str = "agent:hardening-recipient";
const DEADLINE: Duration = Duration::from_secs(100);

struct RuntimeProcess {
    child: Child,
    log: PathBuf,
}

impl RuntimeProcess {
    fn spawn(iso: &Isolation, registry: &Path, mode: Option<&str>) -> Self {
        let label = registry.file_stem().unwrap().to_string_lossy();
        let log = iso.root.join(format!("{label}-host.log"));
        let binary = if mode.is_some() {
            std::env::current_exe().unwrap()
        } else {
            isolation::branch_binary()
                .with_file_name(format!("telex-watcher{}", std::env::consts::EXE_SUFFIX))
        };
        assert!(binary.is_absolute() && binary.is_file(), "{binary:?}");
        let mut command = iso.command_for(&binary);
        if let Some(mode) = mode {
            command
                .args([
                    "--exact",
                    subprocess_test_name(),
                    "--ignored",
                    "--nocapture",
                ])
                .env("TELEX_HARDENING_HOST_REGISTRY", registry)
                .env("TELEX_HARDENING_HOST_MODE", mode)
                .env("TELEX_HARDENING_HOST_ROOT", &iso.root);
        } else {
            command
                .arg("--registry")
                .arg(registry)
                .args(["--json", "run"]);
        }
        let output = std::fs::File::create(&log).unwrap();
        command
            .stdout(Stdio::from(output.try_clone().unwrap()))
            .stderr(Stdio::from(output));
        Self {
            child: command.spawn().unwrap(),
            log,
        }
    }

    fn assert_alive(&mut self) {
        assert!(
            self.child.try_wait().unwrap().is_none(),
            "runtime exited: {}",
            std::fs::read_to_string(&self.log).unwrap_or_default()
        );
    }

    fn kill(&mut self) {
        self.assert_alive();
        self.child.kill().unwrap();
        assert!(!self.child.wait().unwrap().success());
    }

    async fn stop(&mut self, registry: &Path) {
        request(registry, Command::Shutdown).await;
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(
                    status.success(),
                    "runtime shutdown failed: {}",
                    std::fs::read_to_string(&self.log).unwrap_or_default()
                );
                return;
            }
            assert!(Instant::now() < deadline, "runtime shutdown deadline");
            sleep(Duration::from_millis(20)).await;
        }
    }
}

impl Drop for RuntimeProcess {
    fn drop(&mut self) {
        // The owned Child handle, never a PID/name search, is the kill authority.
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn subprocess_test_name() -> &'static str {
    #[cfg(feature = "sqlite")]
    {
        "runtime_hardening_tests::sqlite_watcher_hardening_process_host"
    }
    #[cfg(not(feature = "sqlite"))]
    {
        "runtime_hardening_tests::postgres_watcher_hardening_process_host"
    }
}

// Gate admission after eligibility selection, without choosing observation groups.
// SplitLastRound also defers periodic refresh until its held send is released.
pub(crate) enum DetectorGate {
    Capacity(PathBuf),
    CoDue,
    SplitLastRound(PathBuf),
}

impl DetectorGate {
    pub(crate) fn allows(&self, due: &[&Watch]) -> bool {
        match self {
            Self::Capacity(start) => start.is_file(),
            Self::SplitLastRound(_) if due.iter().any(|watch| watch.state == 2) => true,
            Self::CoDue | Self::SplitLastRound(_) => due.len() == 2 && due[0].state == due[1].state,
        }
    }
}

async fn subprocess_host() {
    let registry = PathBuf::from(std::env::var_os("TELEX_HARDENING_HOST_REGISTRY").unwrap());
    let root = PathBuf::from(std::env::var_os("TELEX_HARDENING_HOST_ROOT").unwrap());
    let mode = std::env::var("TELEX_HARDENING_HOST_MODE").unwrap();
    let install = PathBuf::from(std::env::var_os("TELEX_INSTALL_ROOT").unwrap());
    let mut config = RuntimeConfig::installed(registry.clone(), install);
    assert_eq!(config.concurrency, 4);
    if mode == "capacity" {
        config.retention_warning_rows = 200;
    }
    let (mut runtime, management) = Runtime::open(config).unwrap();
    let ownership = runtime.retain_registry_ownership();
    runtime.detector_gate = match mode.as_str() {
        "capacity" => Some(DetectorGate::Capacity(root.join("capacity-start"))),
        "separate" | "shared" | "shared-retry" => Some(DetectorGate::CoDue),
        "shared-held" => Some(DetectorGate::SplitLastRound(
            root.join("shared-held-release"),
        )),
        _ => None,
    };
    if matches!(mode.as_str(), "staged" | "shared-retry" | "shared-held") {
        let (reached, reached_rx) = tokio::sync::oneshot::channel();
        let (mut resume, resume_rx) = tokio::sync::oneshot::channel();
        runtime.send_barrier = Some(crate::runtime_resilience_tests::SendBarrier {
            event_sequence: if mode == "staged" { 1 } else { 2 },
            reached,
            resume: resume_rx,
        });
        tokio::spawn(async move {
            reached_rx.await.unwrap();
            std::fs::write(
                root.join(format!("{mode}-send-intent")),
                b"before-send-poll",
            )
            .unwrap();
            if mode == "shared-held" {
                wait_for_marker(&root.join("shared-held-release"), || {}).await;
                resume.send(()).expect("held send still waiting");
            } else {
                resume.closed().await;
            }
        });
    }
    let mut server = tokio::spawn(
        transport::Server::bind(&registry, management)
            .unwrap()
            .run(),
    );
    runtime.run().await.unwrap();
    if timeout(Duration::from_secs(6), &mut server).await.is_err() {
        server.abort();
        let _ = server.await;
    }
    drop(ownership);
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "subprocess fixture; invoked only by the hardening battery"]
async fn sqlite_watcher_hardening_process_host() {
    subprocess_host().await;
}

#[cfg(all(feature = "postgres", not(feature = "sqlite")))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "subprocess fixture; invoked only by the hardening battery"]
async fn postgres_watcher_hardening_process_host() {
    subprocess_host().await;
}

async fn request(registry: &Path, command: Command) -> Value {
    let response = timeout(
        Duration::from_secs(45),
        transport::execute(registry, command, None),
    )
    .await
    .expect("management deadline")
    .expect("running owner must serve management");
    assert!(response.ok, "{response:?}");
    response.result.unwrap().value
}

async fn wait_for(
    registry: &Path,
    command: impl Fn() -> Command,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let deadline = Instant::now() + DEADLINE;
    loop {
        let response = request(registry, command()).await;
        if predicate(&response) {
            return response;
        }
        assert!(
            Instant::now() < deadline,
            "condition not reached: {response}"
        );
        sleep(Duration::from_millis(30)).await;
    }
}

async fn ready(process: &mut RuntimeProcess, registry: &Path) -> Value {
    let deadline = Instant::now() + DEADLINE;
    let mut last_response = Value::Null;
    loop {
        process.assert_alive();
        if let Ok(Ok(response)) = timeout(
            Duration::from_secs(3),
            transport::execute(registry, Command::Health, None),
        )
        .await
        {
            last_response = serde_json::to_value(&response).unwrap();
            if let Some(result) = response.result {
                if result.value["productionReady"] == true {
                    assert_eq!(result.value["pid"], process.child.id());
                    assert_eq!(result.value["restartReconciled"], true);
                    return result.value;
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "runtime not ready: {last_response}; host log: {}",
            std::fs::read_to_string(&process.log).unwrap_or_default()
        );
        sleep(Duration::from_millis(30)).await;
    }
}

fn registration(iso: &Isolation, id: &str, group: &str, mode: &str) -> Value {
    let detector = isolation::branch_binary().with_file_name(format!(
        "watcher_hardening_detector{}",
        std::env::consts::EXE_SUFFIX
    ));
    assert!(
        detector.is_absolute() && detector.is_file(),
        "build branch binaries first: cargo build -p telex -p telex-watcher --all-features --bins"
    );
    json!({
        "schemaVersion":2, "id":id, "command":[detector, iso.root.join(group), mode],
        "intervalSeconds":1, "timeoutSeconds":if mode == "hang" { 2 } else { 60 },
        "backendProfile":PROFILE, "sender":format!("service:hardening-{group}"), "target":TARGET,
        "initialState":0
    })
}

fn seed(iso: &Isolation, name: &str, registrations: Vec<Value>) -> PathBuf {
    let registry_path = iso.root.join(format!("{name}.sqlite"));
    let mut registry = Registry::open(&registry_path, 100_000, 256 * 1024 * 1024).unwrap();
    for registration in registrations {
        std::fs::create_dir_all(Path::new(registration["command"][1].as_str().unwrap())).unwrap();
        let parsed =
            protocol_v2::parse_registration(&serde_json::to_vec(&registration).unwrap(), &iso.root)
                .unwrap();
        assert!(registry
            .register(parsed, now_ms())
            .unwrap()
            .refusal
            .is_none());
    }
    registry_path
}

fn started(root: &Path) -> Vec<Value> {
    std::fs::read_dir(root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().starts_with("started-"))
        .map(|entry| serde_json::from_slice(&std::fs::read(entry.path()).unwrap()).unwrap())
        .collect()
}

async fn wait_for_file(process: &mut RuntimeProcess, file: &Path) {
    wait_for_marker(file, || process.assert_alive()).await;
}

async fn wait_for_marker(file: &Path, mut check: impl FnMut()) {
    let deadline = Instant::now() + DEADLINE;
    while !file.is_file() {
        check();
        assert!(Instant::now() < deadline, "barrier not reached: {file:?}");
        sleep(Duration::from_millis(20)).await;
    }
}

async fn recipient_history(receiver: &ApplicationClient) -> Vec<HistoryItem> {
    receiver
        .history(Some(TARGET.into()), false, None, None, None, 1000)
        .await
        .unwrap()
}

fn report_retention(
    case: &str,
    before: &Value,
    after: &Value,
    watches: (u64, u64),
    events: (u64, u64),
) {
    let rows = (
        before["retention"]["rows"].as_u64().unwrap(),
        after["retention"]["rows"].as_u64().unwrap(),
    );
    let bytes = (
        before["retention"]["bytes"].as_u64().unwrap(),
        after["retention"]["bytes"].as_u64().unwrap(),
    );
    let row_delta = rows.1.checked_sub(rows.0).unwrap();
    let byte_delta = bytes.1.checked_sub(bytes.0).unwrap();
    println!(
        "{case}: logical retained rows {} -> {} (delta {row_delta}); bytes {} -> {} \
         (delta {byte_delta}); registrations {} -> {}; committed events {} -> {}",
        rows.0, rows.1, bytes.0, bytes.1, watches.0, watches.1, events.0, events.1,
    );
    if watches.1 > watches.0 {
        println!(
            "{case}: measured logical bytes/new watch = {byte_delta}/{} = {:.2} \
             (includes this workload's completed detector history)",
            watches.1 - watches.0,
            byte_delta as f64 / (watches.1 - watches.0) as f64,
        );
    }
    if events.1 > events.0 {
        println!(
            "{case}: measured logical bytes/committed event = {byte_delta}/{} = {:.2} \
             (includes this crash/replacement's runtime and receipt evidence)",
            events.1 - events.0,
            byte_delta as f64 / (events.1 - events.0) as f64,
        );
    }
}

async fn idle_crash(iso: &Isolation) {
    let path = seed(iso, "idle", vec![]);
    let mut first = RuntimeProcess::spawn(iso, &path, None);
    let first_health = ready(&mut first, &path).await;
    assert_eq!(
        request(
            &path,
            Command::List {
                include_removed: true,
                include_unsupported: true
            }
        )
        .await,
        json!([])
    );
    first.kill();
    let mut replacement = RuntimeProcess::spawn(iso, &path, None);
    let second_health = ready(&mut replacement, &path).await;
    assert_ne!(first_health["runtimeId"], second_health["runtimeId"]);
    replacement.stop(&path).await;
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    assert_eq!(
        registry
            .runtime(first_health["runtimeId"].as_str().unwrap())
            .unwrap()
            .unwrap()
            .status,
        RuntimeStatus::Interrupted
    );
    assert!(registry.list().unwrap().is_empty());
}

async fn mid_attempt_crash(iso: &Isolation, receiver: &ApplicationClient) {
    let path = seed(
        iso,
        "mid",
        vec![registration(iso, "mid", "mid", "terminal")],
    );
    let mut first = RuntimeProcess::spawn(iso, &path, None);
    let first_health = ready(&mut first, &path).await;
    let watch = wait_for(
        &path,
        || Command::Show { id: "mid".into() },
        |watch| watch["runningAttemptId"].is_string(),
    )
    .await;
    let attempt_id = watch["runningAttemptId"].as_str().unwrap().to_owned();
    let capture = iso.root.join("mid").join(format!("started-{attempt_id}"));
    wait_for_file(&mut first, &capture).await;
    let captured: Value = serde_json::from_slice(&std::fs::read(capture).unwrap()).unwrap();
    assert_eq!(captured["request"]["state"], 0);
    first.kill();
    let pid = captured["pid"].as_u64().unwrap() as u32;
    let start_time = captured["startTime"].as_u64().expect("detector identity");
    let deadline = Instant::now() + Duration::from_secs(10);
    while telex::session_watch::process_alive_with_start_time(pid, Some(start_time)) {
        assert!(
            Instant::now() < deadline,
            "killed owner left its detector alive"
        );
        sleep(Duration::from_millis(20)).await;
    }

    let mut replacement = RuntimeProcess::spawn(iso, &path, None);
    let health = ready(&mut replacement, &path).await;
    assert_ne!(first_health["runtimeId"], health["runtimeId"]);
    let watch = wait_for(
        &path,
        || Command::Show { id: "mid".into() },
        |watch| watch["runningAttemptId"].is_string() && watch["runningAttemptId"] != attempt_id,
    )
    .await;
    assert_eq!(
        watch["stateHash"],
        protocol_v2::hash_value(&json!(0)).unwrap()
    );
    assert_eq!(watch["lastCommittedEventSequence"], 0);
    let attempts = request(
        &path,
        Command::Attempts {
            id: "mid".into(),
            limit: 100,
        },
    )
    .await;
    let interrupted = attempts
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == attempt_id)
        .unwrap();
    assert_eq!(interrupted["outcome"], "interrupted");
    assert_eq!(interrupted["diagnosticCategory"], "runtime-interrupted");
    assert_eq!(interrupted["stateCommitted"], false);
    assert_eq!(interrupted["containmentEvidencePresent"], true);
    assert!(interrupted["finishedAtMs"].is_i64());
    assert_eq!(watch["latestFailure"]["attemptId"], attempt_id);
    std::fs::write(iso.root.join("mid").join("release-all"), b"terminal").unwrap();
    wait_for(
        &path,
        || Command::Show { id: "mid".into() },
        |watch| watch["lifecycle"] == "terminal",
    )
    .await;
    replacement.stop(&path).await;
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    assert_eq!(registry.get("mid").unwrap().unwrap().state, json!(1));
    assert!(registry.events("mid", 100).unwrap().is_empty());
    let records = started(&iso.root.join("mid"));
    assert_eq!(records.len(), 2);
    assert!(records.iter().all(|record| record["request"]["state"] == 0));
    assert!(recipient_history(receiver).await.is_empty());
}

async fn staged_send_crash(iso: &Isolation, receiver: &ApplicationClient) {
    let path = seed(
        iso,
        "staged",
        vec![registration(iso, "staged", "staged", "event")],
    );
    let mut first = RuntimeProcess::spawn(iso, &path, Some("staged"));
    let before = ready(&mut first, &path).await;
    wait_for(
        &path,
        || Command::Show {
            id: "staged".into(),
        },
        |watch| watch["runningAttemptId"].is_string(),
    )
    .await;
    assert_eq!(
        request(
            &path,
            Command::Events {
                id: "staged".into(),
                limit: 100,
            }
        )
        .await,
        json!([])
    );
    std::fs::write(iso.root.join("staged").join("release-all"), b"event").unwrap();
    wait_for_file(&mut first, &iso.root.join("staged-send-intent")).await;
    first.kill();
    let frozen = {
        let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
        let watch = registry.get("staged").unwrap().unwrap();
        assert_eq!(watch.state, json!(0));
        assert_eq!(watch.last_committed_event_sequence, 0);
        assert_eq!(watch.last_allocated_event_sequence, 1);
        let operation = registry
            .operation(watch.pending_operation_id.as_ref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(operation.status, OperationStatus::QueryRequired);
        assert_eq!(operation.send_budget.used, 1);
        assert_eq!(operation.reconciliation_budget.used, 0);
        assert_eq!(
            registry.attempts("staged", 100).unwrap()[0].outcome,
            AttemptOutcome::Pending
        );
        assert_eq!(
            registry
                .runtime(&operation.runtime_id)
                .unwrap()
                .unwrap()
                .pid,
            first.child.id()
        );
        operation
    };
    let reconciler = ApplicationClient::connect_with_daemon(
        ApplicationClientConfig {
            responsibility: frozen.recovery.responsibility.clone(),
            backend: Some(PROFILE.into()),
            db_override: None,
        },
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .unwrap();
    assert!(matches!(
        reconciler
            .reconcile_operation(&frozen.recovery)
            .await
            .unwrap(),
        OperationReconciliation::NotRecorded(_)
    ));
    assert!(recipient_history(receiver).await.is_empty());

    let mut replacement = RuntimeProcess::spawn(iso, &path, None);
    ready(&mut replacement, &path).await;
    wait_for(
        &path,
        || Command::Show {
            id: "staged".into(),
        },
        |watch| watch["lifecycle"] == "terminal" && watch["lastCommittedEventSequence"] == 1,
    )
    .await;
    let evidence = request(
        &path,
        Command::ReceiptEvidence {
            operation_id: frozen.operation_id.clone(),
            limit: 100,
        },
    )
    .await;
    assert!(
        evidence.as_array().unwrap().iter().any(|row| {
            row["evidence"]["source"] == "reconciliation"
                && row["evidence"]["result"]["status"] == "not-recorded"
        }),
        "{evidence}"
    );
    let after = request(&path, Command::Health).await;
    report_retention("staged-recovery", &before, &after, (1, 1), (0, 1));
    // Kill again after the receipt commit; another owner must not regenerate it.
    replacement.kill();
    let mut last = RuntimeProcess::spawn(iso, &path, None);
    ready(&mut last, &path).await;
    last.stop(&path).await;
    let recovered = {
        let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
        let watch = registry.get("staged").unwrap().unwrap();
        assert_eq!(watch.state, frozen.proposed_state);
        assert_eq!(watch.last_allocated_event_sequence, 1);
        assert_eq!(watch.last_committed_event_sequence, 1);
        assert!(watch.pending_operation_id.is_none());
        let operations = registry.events("staged", 100).unwrap();
        assert_eq!(operations.len(), 1);
        assert_eq!(registry.attempts("staged", 100).unwrap().len(), 1);
        operations.into_iter().next().unwrap()
    };
    assert_eq!(recovered.status, OperationStatus::Accepted);
    assert_eq!(recovered.operation_id, frozen.operation_id);
    assert_eq!(recovered.event_id, frozen.event_id);
    assert_eq!(recovered.attempt_id, frozen.attempt_id);
    assert_eq!(recovered.runtime_id, frozen.runtime_id);
    assert_eq!(
        recovered.registration_revision,
        frozen.registration_revision
    );
    assert_eq!(recovered.envelope, frozen.envelope);
    assert_eq!(recovered.recovery, frozen.recovery);
    assert_eq!(recovered.envelope_hash, frozen.envelope_hash);
    assert_eq!(recovered.prior_state_hash, frozen.prior_state_hash);
    assert_eq!(recovered.proposed_state_hash, frozen.proposed_state_hash);
    crate::staging::verify(&recovered).unwrap();
    let receipt = recovered.receipt.as_ref().unwrap();
    assert_eq!(receipt.axes.durable_acceptance, EvidenceState::Accepted);
    let OperationReconciliation::Recorded(record) = reconciler
        .reconcile_operation(&frozen.recovery)
        .await
        .unwrap()
    else {
        panic!("accepted exact operation missing from public reconciliation");
    };
    let recorded_receipt = match record.outcome {
        RecordedOperationOutcome::Accepted(receipt)
        | RecordedOperationOutcome::Duplicate(receipt) => receipt,
        other => panic!("exact operation did not remain accepted: {other:?}"),
    };
    assert_eq!(recorded_receipt.message_id, receipt.message_id);
    assert_eq!(
        recorded_receipt.payload_identity,
        frozen.recovery.payload_identity
    );
    let history = recipient_history(receiver).await;
    assert_eq!(history.len(), 1, "duplicate or missing durable send");
    assert_eq!(history[0].message.id, receipt.message_id);
    let metadata: EventMetadata =
        serde_json::from_str(history[0].message.metadata.as_deref().unwrap()).unwrap();
    assert_eq!(metadata.watcher.operation_id, frozen.operation_id);
    assert_eq!(metadata.watcher.event_id, frozen.event_id);
    assert_eq!(metadata.watcher.event_sequence, 1);
    assert_eq!(started(&iso.root.join("staged")).len(), 1);
}

async fn bad_detectors(iso: &Isolation, receiver: &ApplicationClient) {
    let cases = [
        ("malformed", DiagnosticCategory::MalformedOutput),
        ("nonzero", DiagnosticCategory::ProcessFailure),
        ("hang", DiagnosticCategory::Timeout),
        ("stdout-cap", DiagnosticCategory::OutputLimit),
        ("stderr-cap", DiagnosticCategory::OutputLimit),
    ];
    let registrations: Vec<_> = cases
        .iter()
        .map(|(id, _)| registration(iso, id, "bad", id))
        .collect();
    let path = seed(iso, "bad", vec![]);
    std::fs::create_dir_all(iso.root.join("bad")).unwrap();
    let before = recipient_history(receiver).await.len();
    let mut process = RuntimeProcess::spawn(iso, &path, None);
    ready(&mut process, &path).await;
    for registration in registrations {
        request(
            &path,
            Command::Register {
                json: serde_json::to_vec(&registration).unwrap(),
                working_directory: iso.root.clone(),
            },
        )
        .await;
    }
    for (id, category) in cases {
        let category = serde_json::to_value(category).unwrap();
        let attempts = wait_for(
            &path,
            || Command::Attempts {
                id: id.into(),
                limit: 100,
            },
            |rows| {
                rows.as_array()
                    .unwrap()
                    .iter()
                    .any(|row| row["outcome"] == "failed" && row["diagnosticCategory"] == category)
            },
        )
        .await;
        let failed = attempts
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["diagnosticCategory"] == category)
            .unwrap();
        assert_eq!(failed["stateCommitted"], false);
        assert_eq!(failed["containmentEvidencePresent"], true);
        let watch = request(&path, Command::Show { id: id.into() }).await;
        assert_eq!(
            watch["stateHash"],
            protocol_v2::hash_value(&json!(0)).unwrap()
        );
        assert_eq!(watch["lastAllocatedEventSequence"], 0);
        assert_eq!(watch["lastCommittedEventSequence"], 0);
        assert!(watch["pendingOperationId"].is_null());
        assert_eq!(watch["latestFailure"]["diagnosticCategory"], category);
        assert_eq!(
            request(
                &path,
                Command::Events {
                    id: id.into(),
                    limit: 100
                }
            )
            .await,
            json!([])
        );
        request(&path, Command::Pause { id: id.into() }).await;
    }
    process.stop(&path).await;
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    for (id, _) in cases {
        assert_eq!(registry.get(id).unwrap().unwrap().state, json!(0));
        assert!(registry.events(id, 100).unwrap().is_empty());
    }
    let records = started(&iso.root.join("bad"));
    let ran: BTreeSet<_> = records
        .iter()
        .map(|record| record["request"]["watch"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        ran,
        cases.iter().map(|(id, _)| *id).collect(),
        "every bad-detector case must actually launch"
    );
    assert_eq!(
        recipient_history(receiver).await.len(),
        before,
        "bad detector sent an event"
    );
}

async fn capacity(iso: &Isolation, receiver: &ApplicationClient) {
    use clap::Parser;
    assert_eq!(
        crate::cli::Cli::try_parse_from(["watcher", "run"])
            .unwrap()
            .concurrency,
        4
    );
    assert_eq!(
        crate::cli::Cli::try_parse_from(["watcher", "--concurrency", "16", "run"])
            .unwrap()
            .concurrency,
        16
    );
    assert!(crate::cli::Cli::try_parse_from(["watcher", "--concurrency", "17", "run"]).is_err());
    let registrations: Vec<_> = (0..100)
        .map(|index| {
            registration(
                iso,
                &format!("capacity-{index:03}"),
                "capacity",
                if index == 0 { "coalescing" } else { "terminal" },
            )
        })
        .collect();
    let path = seed(iso, "capacity", vec![]);
    std::fs::create_dir_all(iso.root.join("capacity")).unwrap();
    let before = recipient_history(receiver).await.len();
    let mut process = RuntimeProcess::spawn(iso, &path, Some("capacity"));
    let before_health = ready(&mut process, &path).await;
    for registration in registrations {
        request(
            &path,
            Command::Register {
                json: serde_json::to_vec(&registration).unwrap(),
                working_directory: iso.root.clone(),
            },
        )
        .await;
    }
    let list_command = || Command::List {
        include_removed: false,
        include_unsupported: false,
    };
    let registered = request(&path, list_command()).await;
    let registered = registered.as_array().unwrap();
    assert_eq!(
        registered.len(),
        100,
        "operating target is not a registry cap"
    );
    assert!(registered.iter().all(|row| row["lastAttemptId"].is_null()));
    let root = iso.root.join("capacity");
    assert!(started(&root).is_empty());
    std::fs::write(iso.root.join("capacity-start"), b"admit").unwrap();

    let running = |rows: &Value| -> BTreeSet<String> {
        rows.as_array()
            .unwrap()
            .iter()
            .filter_map(|row| row["runningAttemptId"].as_str().map(str::to_owned))
            .collect()
    };
    let first = wait_for(&path, list_command, |rows| running(rows).len() >= 4).await;
    let initial = running(&first);
    assert_eq!(initial.len(), 4, "first active attempts: {initial:?}");
    assert!(
        first
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["id"] == "capacity-000" && row["runningAttemptId"].is_string()),
        "coalescing watch was not in the first wave"
    );
    for attempt in &initial {
        wait_for_file(&mut process, &root.join(format!("started-{attempt}"))).await;
    }
    let coalesced = wait_for(&path, list_command, |rows| {
        running(rows) != initial
            || rows
                .as_array()
                .unwrap()
                .iter()
                .filter(|row| row["runningAttemptId"].is_string())
                .all(|row| {
                    row["coalescedDue"] == true && row["suppressedDueCount"].as_u64().unwrap() >= 2
                })
    })
    .await;
    let held = running(&coalesced);
    let starts = started(&root);
    let launched: BTreeSet<_> = starts
        .iter()
        .map(|call| &call["request"]["attempt"])
        .map(|attempt| attempt["id"].as_str().unwrap().to_owned())
        .collect();
    println!("capacity: first={initial:?} held={held:?} starts={launched:?}");
    for watch in coalesced
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["runningAttemptId"].is_string() || row["latestFailure"].is_object())
    {
        println!(
            "capacity: {} last={} running={} suppressed={} failure={}",
            watch["id"],
            watch["lastAttemptId"],
            watch["runningAttemptId"],
            watch["suppressedDueCount"],
            watch["latestFailure"]
        );
        assert!(
            watch["latestFailure"].is_null(),
            "first wave failed: {}",
            watch["latestFailure"]
        );
        let attempts = request(
            &path,
            Command::Attempts {
                id: watch["id"].as_str().unwrap().into(),
                limit: 100,
            },
        )
        .await;
        assert_eq!(
            attempts.as_array().unwrap().len(),
            1,
            "overlap created a second attempt"
        );
        assert_eq!(attempts[0]["id"], watch["runningAttemptId"]);
        assert_eq!(attempts[0]["outcome"], "running", "{attempts}");
    }
    assert_eq!(
        held, initial,
        "single-flight attempt IDs changed while held"
    );
    assert_eq!(launched, initial, "lost the original detector wave");
    assert_eq!(starts.len(), 4);

    std::fs::write(root.join("release-all"), b"finish-all").unwrap();
    let followup = wait_for(
        &path,
        || Command::Show {
            id: "capacity-000".into(),
        },
        |watch| {
            watch["stateHash"] == protocol_v2::hash_value(&json!(1)).unwrap()
                && watch["runningAttemptId"].is_string()
        },
    )
    .await;
    let followup_id = followup["runningAttemptId"].as_str().unwrap();
    assert!(!initial.contains(followup_id));
    wait_for_file(&mut process, &root.join(format!("started-{followup_id}"))).await;
    let attempts = request(
        &path,
        Command::Attempts {
            id: "capacity-000".into(),
            limit: 100,
        },
    )
    .await;
    assert_eq!(
        attempts.as_array().unwrap().len(),
        2,
        "multiple missed ticks must produce one single-flight follow-up"
    );
    std::fs::write(root.join("release-followup"), b"finish-followup").unwrap();
    let deadline = Instant::now() + DEADLINE;
    loop {
        let watches = request(&path, list_command()).await;
        let watches = watches.as_array().unwrap();
        assert_eq!(watches.len(), 100);
        assert!(
            watches
                .iter()
                .filter(|row| row["runningAttemptId"].is_string())
                .count()
                <= 4
        );
        if watches.iter().all(|row| row["lifecycle"] == "terminal") {
            break;
        }
        assert!(Instant::now() < deadline, "an eligible watch was starved");
        sleep(Duration::from_millis(30)).await;
    }
    let health = request(&path, Command::Health).await;
    report_retention("capacity-100", &before_health, &health, (0, 100), (0, 0));
    let retained = &health["retention"];
    assert!(retained["rows"].as_u64().unwrap() >= 200);
    assert!(retained["rows"].as_u64().unwrap() < 5_000);
    assert!(retained["bytes"].as_u64().unwrap() > 0);
    assert!(retained["bytes"].as_u64().unwrap() < 16 * 1024 * 1024);
    assert_eq!(retained["warningRows"], 200);
    assert_eq!(retained["warningBytes"], 256 * 1024 * 1024);
    assert_eq!(retained["warning"], true);
    assert!(!health["diagnostics"]
        .as_array()
        .unwrap()
        .contains(&json!("retention-warning")));
    process.stop(&path).await;
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    let records = started(&root);
    let mut changes = BTreeMap::<i64, i32>::new();
    for watch in registry.list().unwrap() {
        let expected = if watch.id == "capacity-000" { 2 } else { 1 };
        let attempts = registry.attempts(&watch.id, 100).unwrap();
        for attempt in &attempts {
            let end = attempt
                .finished_at_ms
                .expect("terminal watch has unfinished attempt");
            assert!(
                end >= attempt.started_at_ms && attempt.state_committed,
                "{}: {} {:?} {:?} {}..{end}",
                watch.id,
                attempt.id,
                attempt.outcome,
                attempt.diagnostic_category,
                attempt.started_at_ms
            );
            *changes.entry(attempt.started_at_ms).or_default() += 1;
            *changes.entry(end).or_default() -= 1;
        }
        assert_eq!(watch.state, json!(expected), "{}", watch.id);
        assert_eq!(attempts.len(), expected, "{}", watch.id);
        assert!(registry.events(&watch.id, 100).unwrap().is_empty());
    }
    // Sum simultaneous finishes and starts together: intervals are [start, end).
    let mut active = 0;
    let mut peak = 0;
    for delta in changes.values() {
        active += delta;
        peak = peak.max(active);
    }
    println!("capacity: {} starts, peak overlap {peak}", records.len());
    assert_eq!(peak, 4, "global detector concurrency");
    assert_eq!(records.len(), 101, "more than one coalesced follow-up ran");
    let watches: BTreeSet<_> = records
        .iter()
        .map(|record| record["request"]["watch"]["id"].as_str().unwrap())
        .collect();
    assert_eq!(
        watches.len(),
        100,
        "not every registered watch actually executed"
    );
    assert_eq!(recipient_history(receiver).await.len(), before);
}

fn subscription(iso: &Isolation, id: &str, group: &str, mode: &str) -> Value {
    let mut value = registration(iso, id, group, mode);
    value["target"] = json!(format!("agent:{group}-{id}"));
    value["sharedObservation"] = json!({
        "sourceId":"source", "semantics":"rounds-v1",
        "credentialScope":"account", "visibilityScope":"team"
    });
    value
}

async fn shared_rounds(iso: &Isolation, receiver: &ApplicationClient, group: &str) {
    let root = iso.root.join(group);
    let mut reviews = subscription(iso, "reviews", group, "rounds");
    let mut all = subscription(iso, "updates", group, "rounds");
    reviews["sharedObservation"]["eventKinds"] = json!(["review"]);
    if group == "separate" {
        all["sharedObservation"]["credentialScope"] = json!("other");
    }
    let path = seed(iso, group, vec![reviews, all]);
    let retry = group == "shared-retry";
    let held = group == "shared-held";
    let expected_reads: &[usize] = match group {
        "separate" => &[2, 2, 2],
        "shared" => &[1, 1, 1],
        "shared-retry" => &[1, 1],
        "shared-held" => &[1, 1, 2],
        _ => panic!("unknown round fixture: {group}"),
    };
    let kinds = &["check", "review", "check"][..expected_reads.len()];
    for (cursor, kind) in kinds.iter().enumerate() {
        let outcome = if cursor + 1 == kinds.len() {
            "terminal"
        } else {
            "event"
        };
        std::fs::write(
            root.join(format!("round-{cursor}.json")),
            json!({
                "schemaVersion":2, "outcome":outcome, "nextState": cursor + 1,
                "event":{"kind":kind,"subject":"Round","body":cursor.to_string()}
            })
            .to_string(),
        )
        .unwrap();
    }
    let mut owner = RuntimeProcess::spawn(iso, &path, Some(group));
    let mut held_operation = None;
    if retry || held {
        // Only updates sends twice. Hold its review at durable intent while
        // reviews commits that round and, in shared-held, reads the next one.
        wait_for_file(&mut owner, &iso.root.join(format!("{group}-send-intent"))).await;
        let reviews = wait_for(
            &path,
            || Command::Show {
                id: "reviews".into(),
            },
            |watch| watch["lifecycle"] == "terminal",
        )
        .await;
        let updates = request(
            &path,
            Command::Show {
                id: "updates".into(),
            },
        )
        .await;
        println!("{group}: reviews committed={} updates committed={} pending={} nextDueMs={} eligibility={}",
            reviews["lastCommittedEventSequence"], updates["lastCommittedEventSequence"],
            updates["pendingOperationId"], updates["nextDueMs"], updates["eligibility"]);
        assert_eq!(reviews["lastCommittedEventSequence"], 1);
        assert_eq!(
            reviews["stateHash"],
            protocol_v2::hash_value(&json!(kinds.len())).unwrap()
        );
        assert_eq!(updates["lastCommittedEventSequence"], 1);
        assert_eq!(updates["lastAllocatedEventSequence"], 2);
        assert!(updates["runningAttemptId"].is_null());
        assert_eq!(updates["eligibility"], "reconciliation-pending");
        assert_eq!(
            updates["stateHash"],
            protocol_v2::hash_value(&json!(1)).unwrap()
        );
        held_operation = Some(updates["pendingOperationId"].as_str().unwrap().to_owned());
    }
    if retry {
        owner.kill();
        let frozen = {
            let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
            let accepted = registry.get("reviews").unwrap().unwrap();
            assert_eq!(accepted.lifecycle, Lifecycle::Terminal);
            assert_eq!(accepted.last_committed_event_sequence, 1);
            let pending = registry.get("updates").unwrap().unwrap();
            assert_eq!(pending.state, 1);
            let op = registry
                .operation(pending.pending_operation_id.as_ref().unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(op.send_budget.used, 1);
            assert_eq!(op.status, OperationStatus::QueryRequired);
            op
        };
        owner = RuntimeProcess::spawn(iso, &path, None);
        ready(&mut owner, &path).await;
        wait_for(
            &path,
            || Command::Show {
                id: "updates".into(),
            },
            |watch| watch["lifecycle"] == "terminal",
        )
        .await;
        let evidence = request(
            &path,
            Command::ReceiptEvidence {
                operation_id: frozen.operation_id,
                limit: 10,
            },
        )
        .await;
        assert!(evidence
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["evidence"]["result"]["status"] == "not-recorded"));
    } else if held {
        std::fs::write(iso.root.join("shared-held-release"), b"send").unwrap();
    } else {
        ready(&mut owner, &path).await;
    }
    for id in ["reviews", "updates"] {
        wait_for(
            &path,
            || Command::Show { id: id.into() },
            |watch| watch["lifecycle"] == "terminal",
        )
        .await;
    }
    owner.stop(&path).await;
    let calls = started(&root);
    let mut observations = BTreeMap::new();
    let mut starts = vec![0usize; kinds.len()];
    for call in &calls {
        let request = &call["request"];
        let observation = request["attempt"]["id"].as_str().unwrap();
        let cursor = request["state"].as_u64().unwrap() as usize;
        println!(
            "{group}: cursor={cursor} observation={observation} at={}",
            request["attempt"]["now"]
        );
        assert_eq!(request["watch"]["id"], "source");
        assert_eq!(request["watch"]["activatedAt"], request["attempt"]["now"]);
        assert!(request["watch"]["lastSuccessAt"].is_null());
        starts[cursor] += 1;
        assert!(observations.insert(observation, cursor).is_none());
    }
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    let mut attempts = BTreeSet::new();
    let mut receipts = BTreeSet::new();
    let mut observations_by_cursor = vec![BTreeSet::new(); kinds.len()];
    for id in ["reviews", "updates"] {
        let watch = registry.get(id).unwrap().unwrap();
        let records = registry.attempts(id, 10).unwrap();
        let target = format!("agent:{group}-{id}");
        let history = receiver
            .history(Some(target.clone()), false, None, None, None, 10)
            .await
            .unwrap();
        let events = registry.events(id, 10).unwrap();
        println!(
            "{group}/{id}: state={} pending={:?} attempts={} sends={} receipts={} history={}",
            watch.state,
            watch.pending_operation_id,
            records.len(),
            events
                .iter()
                .map(|event| event.send_budget.used)
                .sum::<u32>(),
            events
                .iter()
                .filter(|event| event.receipt.is_some())
                .count(),
            history.len()
        );
        for attempt in &records {
            println!(
                "{group}/{id}: {} observation={:?} outcome={:?} diagnostic={:?} committed={}",
                attempt.id,
                attempt.observation_id,
                attempt.outcome,
                attempt.diagnostic_category,
                attempt.state_committed
            );
        }
        assert_eq!(watch.state, kinds.len());
        assert!(watch.pending_operation_id.is_none());
        assert_eq!(records.len(), kinds.len());
        let mut by_cursor = BTreeMap::new();
        for attempt in records {
            let observation = attempt.observation_id.as_deref().unwrap();
            let cursor = observations[observation];
            assert_eq!(
                attempt.prior_state_hash,
                protocol_v2::hash_value(&json!(cursor)).unwrap()
            );
            assert!(attempt.containment.is_some() && attempt.state_committed);
            assert!(attempts.insert(attempt.id.clone()));
            assert!(by_cursor.insert(cursor, attempt.id).is_none());
            observations_by_cursor[cursor].insert(observation.to_owned());
        }
        let count = if id == "reviews" { 1 } else { kinds.len() };
        assert_eq!(history.len(), count);
        assert_eq!(events.len(), count);
        assert_eq!(watch.last_committed_event_sequence, count as u64);
        for event in events {
            assert_eq!(event.status, OperationStatus::Accepted);
            let receipt = event.receipt.unwrap();
            assert!(receipts.insert(receipt.message_id));
            assert_eq!(receipt.recipient, target);
            let record = history
                .iter()
                .find(|item| item.message.id == receipt.message_id)
                .unwrap();
            let cursor = if id == "reviews" {
                1
            } else {
                event.event_sequence as usize - 1
            };
            assert_eq!(event.attempt_id, by_cursor[&cursor]);
            if (retry || held) && id == "updates" && cursor == 1 {
                assert_eq!(held_operation.as_ref(), Some(&event.operation_id));
            }
            let metadata: EventMetadata =
                serde_json::from_str(record.message.metadata.as_deref().unwrap()).unwrap();
            assert_eq!(metadata.watcher.operation_id, event.operation_id);
            assert_eq!(record.message.kind, kinds[cursor]);
            assert_eq!(record.message.body, cursor.to_string());
            assert_eq!(
                event.send_budget.used,
                if retry && id == "updates" && cursor == 1 {
                    2
                } else {
                    1
                }
            );
        }
    }
    println!("{group}: {} source reads, {} distinct attempts, {} distinct receipts (reviews: 1, updates: {})",
        calls.len(), attempts.len(), receipts.len(), kinds.len());
    assert_eq!(starts, expected_reads, "{group}: detector starts by cursor");
    let distinct: Vec<_> = observations_by_cursor.iter().map(BTreeSet::len).collect();
    assert_eq!(
        distinct, expected_reads,
        "{group}: member observations by cursor"
    );
}

async fn shared_cancellation(iso: &Isolation, receiver: &ApplicationClient) {
    let path = seed(
        iso,
        "cancel",
        vec![
            subscription(iso, "alice", "cancel", "event"),
            subscription(iso, "bob", "cancel", "event"),
        ],
    );
    let mut owner = RuntimeProcess::spawn(iso, &path, None);
    ready(&mut owner, &path).await;
    let root = iso.root.join("cancel");
    let attempts = wait_for(
        &path,
        || Command::Attempts {
            id: "alice".into(),
            limit: 1,
        },
        |attempts| attempts[0]["observationId"].is_string(),
    )
    .await;
    let observation = attempts[0]["observationId"].as_str().unwrap();
    wait_for_file(&mut owner, &root.join(format!("started-{observation}"))).await;
    request(&path, Command::Remove { id: "alice".into() }).await;
    std::fs::write(root.join("release-all"), b"event").unwrap();
    wait_for(
        &path,
        || Command::Show { id: "bob".into() },
        |watch| watch["lifecycle"] == "terminal",
    )
    .await;
    owner.stop(&path).await;
    assert_eq!(started(&root).len(), 1);
    let registry = Registry::open(&path, 100_000, 256 * 1024 * 1024).unwrap();
    for (id, count) in [("alice", 0), ("bob", 1)] {
        let watch = registry.get(id).unwrap().unwrap();
        assert_eq!(watch.state, count);
        let history = receiver
            .history(
                Some(format!("agent:cancel-{id}")),
                false,
                None,
                None,
                None,
                10,
            )
            .await
            .unwrap();
        assert_eq!(history.len(), count);
        assert_eq!(registry.events(id, 10).unwrap().len(), count);
    }
}

async fn receiver(iso: &Isolation, targets: &[&str]) -> ApplicationClient {
    let receiver = ApplicationClient::connect_with_daemon(
        ApplicationClientConfig {
            responsibility: ApplicationResponsibility(format!(
                "hardening-receiver-{}",
                uuid::Uuid::new_v4()
            )),
            backend: Some(PROFILE.into()),
            db_override: None,
        },
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .unwrap();
    let specs: Vec<_> = targets
        .iter()
        .map(|address| AddressSpec {
            address: (*address).into(),
            capability: ApplicationCapability::Bidirectional,
            description: None,
            scope: None,
            tags: None,
        })
        .collect();
    let attached = receiver.attach(&specs).await;
    assert!(attached.ready, "{attached:?}");
    receiver
}

async fn battery(iso: &Isolation) {
    let receiver = receiver(iso, &[TARGET]).await;
    idle_crash(iso).await;
    mid_attempt_crash(iso, &receiver).await;
    staged_send_crash(iso, &receiver).await;
    bad_detectors(iso, &receiver).await;
    capacity(iso, &receiver).await;
    receiver.detach(TARGET).await.unwrap();
}

async fn shared_battery(iso: &Isolation) {
    let targets = [
        "agent:separate-reviews",
        "agent:separate-updates",
        "agent:shared-reviews",
        "agent:shared-updates",
        "agent:shared-retry-reviews",
        "agent:shared-retry-updates",
        "agent:shared-held-reviews",
        "agent:shared-held-updates",
        "agent:cancel-alice",
        "agent:cancel-bob",
    ];
    let receiver = receiver(iso, &targets).await;
    for group in ["separate", "shared", "shared-retry", "shared-held"] {
        shared_rounds(iso, &receiver, group).await;
    }
    shared_cancellation(iso, &receiver).await;
    for address in targets {
        receiver.detach(address).await.unwrap();
    }
}

struct Fixture {
    iso: Isolation,
    #[cfg(feature = "postgres")]
    schema: Option<PostgresSchema>,
}

impl Fixture {
    #[cfg(feature = "sqlite")]
    fn sqlite() -> Self {
        let iso = Isolation::with_live_leases("hardening-sqlite");
        iso.write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([(
                PROFILE.into(),
                telex::profiles::implicit_sqlite(Some(iso.db_path.to_str().unwrap())),
            )]),
        });
        Self {
            iso,
            #[cfg(feature = "postgres")]
            schema: None,
        }
    }

    #[cfg(feature = "postgres")]
    fn postgres(url: String) -> Self {
        let iso = Isolation::with_live_leases("hardening-postgres");
        let schema = format!("hardening_{}", uuid::Uuid::new_v4().simple());
        let mut profile = telex::profiles::implicit_sqlite(None);
        profile.kind = "postgres".into();
        profile.path = None;
        profile.url = Some(url.clone());
        profile.schema = Some(schema.clone());
        profile.auth = Some("password".into());
        if std::env::var("TELEX_PG_PASSWORD").is_ok() {
            profile.password_env = Some("TELEX_PG_PASSWORD".into());
        }
        iso.write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([(PROFILE.into(), profile)]),
        });
        Self {
            iso,
            schema: Some(PostgresSchema { url, schema }),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Isolation verifies the daemon PID/start identity before confirming stop.
        // Preserve the root if that proof is unavailable; never widen cleanup.
        if self.iso.stop_daemon_best_effort() {
            let _ = std::fs::remove_dir_all(&self.iso.root);
        }
        #[cfg(feature = "postgres")]
        drop(self.schema.take());
    }
}

#[cfg(feature = "postgres")]
struct PostgresSchema {
    url: String,
    schema: String,
}

#[cfg(feature = "postgres")]
impl Drop for PostgresSchema {
    fn drop(&mut self) {
        let url = self.url.clone();
        let schema = self.schema.clone();
        // A separate thread avoids nesting or dropping a Tokio runtime inside
        // the test runtime. Teardown must also be safe while unwinding.
        let thread = std::thread::Builder::new().spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(async move {
                let _ = timeout(Duration::from_secs(10), async move {
                    let Ok(mut config) = url.parse::<tokio_postgres::Config>() else {
                        return;
                    };
                    if let Ok(password) = std::env::var("TELEX_PG_PASSWORD") {
                        config.password(password);
                    }
                    let Ok(tls) = telex::backend::postgres::make_tls() else {
                        return;
                    };
                    let Ok((client, connection)) = config.connect(tls).await else {
                        return;
                    };
                    let connection = tokio::spawn(connection);
                    let _ = client
                        .batch_execute(&format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
                        .await;
                    drop(client);
                    connection.abort();
                    let _ = connection.await;
                })
                .await;
            });
        });
        if let Ok(thread) = thread {
            let _ = thread.join();
        }
    }
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_watcher_runtime_hardening_shared_observations() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let fixture = Fixture::sqlite();
    let _restore = fixture.iso.apply_env();
    shared_battery(&fixture.iso).await;
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_watcher_runtime_hardening() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let fixture = Fixture::sqlite();
    let _restore = fixture.iso.apply_env();
    battery(&fixture.iso).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_watcher_runtime_hardening() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let Some(url) = isolation::postgres_url_or_fail_closed("watcher-hardening") else {
        return;
    };
    let fixture = Fixture::postgres(url);
    let _restore = fixture.iso.apply_env();
    battery(&fixture.iso).await;
    shared_battery(&fixture.iso).await;
}
