#![cfg(all(
    any(windows, target_os = "macos"),
    feature = "sqlite",
    debug_assertions
))]

#[path = "support/telex_isolation.rs"]
mod isolation;

use isolation::{Isolation, ENV_LOCK};
use serde_json::Value;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const LIMIT: Duration = Duration::from_secs(10);

struct Owner(Child);
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn owner_command(iso: &Isolation) -> Command {
    let mut cmd = iso.command();
    cmd.args(["daemon", "supervise", "--generation", "1"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    cmd
}

fn status(iso: &Isolation) -> Value {
    let reply = iso.run_cli(["--json", "daemon", "status"], LIMIT);
    reply.assert_success("status");
    serde_json::from_str(&reply.stdout).unwrap()
}

fn ready(iso: &Isolation, owner: &mut Owner, previous: Option<u32>) -> u32 {
    let deadline = Instant::now() + LIMIT;
    loop {
        assert!(owner.0.try_wait().unwrap().is_none(), "supervisor exited");
        // Observe only the capability file until the new daemon publishes.
        if let Some(pid) = iso.daemon_pid().filter(|pid| Some(*pid) != previous) {
            let view = status(iso);
            if view["managed"]["supervisor_pid"] == owner.0.id() && view["instance_id"].is_string()
            {
                assert_eq!(view["instance_id"], iso.cap_json().unwrap()["instance_id"]);
                return pid;
            }
        }
        assert!(Instant::now() < deadline, "no authenticated owner");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn refused(iso: &Isolation, args: &[&str]) {
    let out = iso.run_cli(args, LIMIT);
    assert!(
        !out.timed_out && out.code.is_some_and(|code| code != 0),
        "{args:?}: {out:?}"
    );
}

fn managed_refusal(iso: &Isolation, args: &[&str], reason: &str) {
    let result = iso.run_cli(std::iter::once("--json").chain(args.iter().copied()), LIMIT);
    assert!(!result.timed_out && result.code == Some(1), "{result:?}");
    let reply: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(reply["mode"], "managed");
    assert_eq!(reply["reason"], reason);
}

fn enroll(iso: &Isolation) {
    telex::daemon::test_support::enroll_managed_fixture(&iso.trusted_root()).unwrap();
}

#[tokio::test]
#[ignore = "setup child for windows_pull_continuity.py; no native registration"]
async fn enroll_pull_continuity_fixture() {
    if std::env::var_os("TELEX_TEST_PULL_SETUP").is_none() {
        return;
    }
    let root = std::env::current_dir().unwrap();
    for (variable, name) in [
        ("TELEX_HOME", "home"),
        ("TELEX_INSTALL_ROOT", "install"),
        ("TELEX_RUN_DIR", "run"),
        ("TELEX_CONFIG", "config.toml"),
    ] {
        assert_eq!(
            std::path::PathBuf::from(std::env::var_os(variable).unwrap()),
            root.join(name)
        );
    }
    let install = root.join("install").canonicalize().unwrap();
    telex::daemon::test_support::enroll_managed_fixture(&install).unwrap();
}

/// The pull harness owns only this disposable installation. Re-read its
/// publication and authenticate the process before inducing daemon loss.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "fault helper for windows_pull_continuity.py on macOS"]
fn lose_pull_fixture_daemon() {
    let Ok(expected) = std::env::var("TELEX_TEST_PULL_LOSS") else {
        return;
    };
    let root = std::env::current_dir().unwrap();
    assert_eq!(root.parent(), Some(std::path::Path::new("/private/tmp")));
    assert!(root
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("tr-"));
    let run = root.join("run");
    let mut paths = std::fs::read_dir(run)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "cap"));
    let cap = telex::daemon::read_cap_file(&paths.next().unwrap()).unwrap();
    assert!(paths.next().is_none());
    assert_eq!(cap.instance_id, expected);
    let pid = cap.server_pid.unwrap();
    let start = cap.server_start_time.unwrap();
    let watch = telex::session_watch::ProcessExitWatch::open(pid, start).unwrap();
    assert_eq!(
        telex::platform_fs::process_exe_path(pid).unwrap(),
        root.join("install/versions/fixture/telex")
    );
    assert_eq!(
        telex::session_watch::capture_process_start_time(pid),
        Some(start)
    );
    isolation::terminate_process(pid);
    assert!(watch.wait_until(Instant::now() + LIMIT).unwrap());
}

fn wait_at_barrier(process: &mut Owner, marker: &std::path::Path) {
    let deadline = Instant::now() + LIMIT;
    while !marker.is_file() {
        assert!(Instant::now() < deadline && process.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(15));
    }
}

#[tokio::test]
async fn managed_preview_and_unknown_activation_leave_the_install_portable() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-preview");
    let _env = iso.apply_env();
    let result = iso.run_cli(["--json", "service", "preview"], LIMIT);
    result.assert_success("inspect the intended action");
    let preview: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(preview["activation"], "on_demand");
    assert!(preview.get("recovery_seconds").is_none());
    assert_eq!(
        std::fs::canonicalize(preview["executable"].as_str().unwrap()).unwrap(),
        std::fs::canonicalize(iso.current_binary()).unwrap()
    );
    refused(&iso, &["daemon", "activate", "unknown"]);
    refused(&iso, &["--json", "daemon", "activate", "unknown"]);
    refused(&iso, &["service", "remove"]);
    assert!(!iso.trusted_root().join("managed-entry.json").exists());
    assert!(!iso.home.join("managed-runtime").exists());
    assert!(iso.cap_json().is_none());
    iso.run_cli(["--address", "addr:portable-preview", "attach"], LIMIT)
        .assert_success("preview does not inhibit portable launch");
    iso.stop_daemon();
}

fn delayed_publication(iso: &Isolation) -> Owner {
    let marker = iso.root.join("bound");
    let mut owner = Owner(
        owner_command(iso)
            .env("TELEX_TEST_CAP_PUBLICATION_DELAY_MS", "1500")
            .env("TELEX_TEST_CAP_PUBLICATION_DELAY_MARKER", &marker)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + LIMIT;
    while !marker.is_file() {
        assert!(Instant::now() < deadline && owner.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(iso.cap_json().is_none());
    owner
}

#[tokio::test]
async fn managed_busy_publication_keeps_the_supervisor_for_the_next_crash() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-busy");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = delayed_publication(&iso);
    let first = ready(&iso, &mut owner, None);
    isolation::terminate_process(first);
    let second = ready(&iso, &mut owner, Some(first));
    assert_ne!(first, second);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_stale_agent_start_cannot_reverse_stop_or_disable() {
    let _guard = ENV_LOCK.lock().await;
    for disable in [false, true] {
        let iso = Isolation::new("managed-stale-demand");
        let _env = iso.apply_env();
        enroll(&iso);
        if !disable {
            let mut supervisor = Owner(owner_command(&iso).spawn().unwrap());
            ready(&iso, &mut supervisor, None);
            drop(supervisor);
        }
        let (observed, _) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        assert_eq!(observed["reason"], "activation_due");
        let generation = observed["managed"]["generation"].as_u64().unwrap();
        if disable {
            telex::daemon::test_support::set_fixture_intent(generation, false).unwrap();
        } else {
            iso.run_cli(["service", "stop"], LIMIT)
                .assert_success("withdraw before demand");
        }
        let stopped = status(&iso);
        let paths = telex::daemon::DaemonPaths::current().unwrap();
        assert_eq!(stopped["managed"]["desired"], "stopped");
        assert_eq!(stopped["managed"]["enabled"], !disable);
        if !disable {
            assert_eq!(stopped["managed"]["charged_starts"], 1);
        }
        for expected in [generation, generation + 1] {
            managed_refusal(
                &iso,
                &[
                    "service",
                    "start",
                    "--expect-generation",
                    &expected.to_string(),
                ],
                "desired_stopped",
            );
        }
        assert_eq!(status(&iso)["managed"], stopped["managed"]);
        drop(telex::daemon::test_support::bind_listener(&paths).unwrap());
        telex::daemon::test_support::set_fixture_intent(generation + 1, true).unwrap();
        managed_refusal(
            &iso,
            &[
                "service",
                "start",
                "--expect-generation",
                &generation.to_string(),
            ],
            "superseded",
        );
        drop(telex::daemon::test_support::bind_listener(&paths).unwrap());
    }
}

#[tokio::test]
async fn managed_station_cleanup_cannot_withdraw_a_shared_daemon() {
    use telex::daemon_ipc::{Request, Response, ERROR_MANAGED_STOP_REQUIRED, ERROR_UNAUTHORIZED};

    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-sessions");
    let _env = iso.apply_env();
    enroll(&iso);
    managed_refusal(
        &iso,
        &["daemon", "stop", "--drain"],
        "managed_stop_required",
    );
    assert_eq!(status(&iso)["managed"]["generation"], 1);
    let mut owner = Owner(owner_command(&iso).spawn().unwrap());
    let pid = ready(&iso, &mut owner, None);
    let original = status(&iso);
    assert_eq!(original["mode"], "managed");
    let cap_path = iso.cap_path().unwrap();
    let cap = telex::daemon::read_cap_file(&cap_path).unwrap();
    let mut changed = cap.clone();
    changed.instance_id.push_str("-other");
    telex::daemon::write_cap_file(&cap_path, &changed).unwrap();
    let mismatch = iso.run_cli(["--json", "daemon", "status"], LIMIT);
    telex::daemon::write_cap_file(&cap_path, &cap).unwrap();
    assert_eq!(mismatch.code, Some(1));
    let mismatch: Value = serde_json::from_str(&mismatch.stdout).unwrap();
    assert_eq!(mismatch["reason"], "peer_mismatch");
    for (address, session) in [("addr:one", "one"), ("addr:two", "two")] {
        iso.run_cli(
            ["--address", address, "attach", "--session", session],
            LIMIT,
        )
        .assert_success("attach independent station");
    }
    iso.run_cli(
        [
            "--address",
            "addr:one",
            "station",
            "stop",
            "--session",
            "one",
        ],
        LIMIT,
    )
    .assert_success("stop only the first station");
    managed_refusal(
        &iso,
        &["daemon", "stop", "--drain"],
        "managed_stop_required",
    );
    refused(&iso, &["rollback", "--version", &iso.tag]);

    let mut old = telex::daemon::test_support::connect_fixture(&iso.trusted_root())
        .await
        .unwrap();
    let legacy = Request::Drain {
        proof: iso.admin_cap(),
    };
    let response = old.request(&legacy).await.unwrap();
    assert!(
        matches!(response, Response::Error { code, .. } if code == ERROR_MANAGED_STOP_REQUIRED)
    );
    drop(old);
    let response = telex::daemon::test_support::connect_fixture(&iso.trusted_root())
        .await
        .unwrap()
        .request(&Request::ManagedDrain {
            proof: iso.admin_cap().unwrap(),
            generation: 1,
        })
        .await
        .unwrap();
    assert!(matches!(response, Response::Error { code, .. } if code == ERROR_UNAUTHORIZED));
    let after = status(&iso);
    assert_eq!(original["instance_id"], after["instance_id"]);
    for field in ["generation", "desired", "supervisor_pid", "enabled"] {
        assert_eq!(original["managed"][field], after["managed"][field]);
    }
    iso.run_cli(
        [
            "--address",
            "addr:two",
            "send",
            "--session",
            "two",
            "--from",
            "addr:two",
            "--to",
            "addr:one",
            "--subject",
            "still running",
            "--body",
            "after cleanup",
        ],
        LIMIT,
    )
    .assert_success("second station still sends");
    let inbox = iso.run_cli(["--json", "--address", "addr:one", "inbox", "--all"], LIMIT);
    inbox.assert_success("durable delivery to the stopped station");
    let inbox: Value = serde_json::from_str(&inbox.stdout).unwrap();
    assert_eq!(inbox["items"][0]["body"], "after cleanup");

    let other = Isolation::new("portable-drain");
    assert_eq!(status(&other)["mode"], "portable");
    other
        .run_cli(["--address", "addr:private", "attach"], LIMIT)
        .assert_success("start isolated portable daemon");
    other
        .run_cli(["daemon", "stop", "--drain"], LIMIT)
        .assert_success("legacy portable shutdown");
    assert_eq!(iso.daemon_pid(), Some(pid));
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("explicit shared stop");
    let stopped = status(&iso);
    assert_eq!(stopped["managed"]["desired"], "stopped");
    assert_eq!(stopped["managed"]["generation"], 2);
    managed_refusal(
        &iso,
        &["daemon", "stop", "--drain"],
        "managed_stop_required",
    );
    managed_refusal(
        &iso,
        &["--address", "addr:stopped", "attach"],
        "desired_stopped",
    );
    managed_refusal(
        &iso,
        &["--address", "addr:two", "wait", "--timeout-ms", "1000"],
        "desired_stopped",
    );
    managed_refusal(
        &iso,
        &["--address", "addr:two", "ack", "--id", "1"],
        "desired_stopped",
    );
    assert_eq!(status(&iso)["managed"]["generation"], 2);
}

#[tokio::test]
async fn managed_invalid_selection_fences_new_attach_not_existing_wait_or_ack() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-live-peer");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = Owner(owner_command(&iso).spawn().unwrap());
    let pid = ready(&iso, &mut owner, None);
    for (address, session) in [("addr:sender", "sender"), ("addr:reader", "reader")] {
        iso.run_cli(
            ["--address", address, "attach", "--session", session],
            LIMIT,
        )
        .assert_success("attach before selection drift");
    }
    let sent = iso.run_cli(
        [
            "--json",
            "--address",
            "addr:sender",
            "send",
            "--session",
            "sender",
            "--from",
            "addr:sender",
            "--to",
            "addr:reader",
            "--body",
            "already accepted",
        ],
        LIMIT,
    );
    sent.assert_success("send before selection drift");
    let id = serde_json::from_str::<Value>(&sent.stdout).unwrap()["id"].clone();
    let manifest = iso.current_binary().with_file_name("manifest.json");
    let original = std::fs::read(&manifest).unwrap();
    let mut changed = original.clone();
    changed.push(b' ');
    std::fs::write(&manifest, changed).unwrap();
    managed_refusal(
        &iso,
        &["--address", "addr:new", "attach"],
        "selection_unverified",
    );
    let received = iso.run_cli(
        [
            "--json",
            "--address",
            "addr:reader",
            "wait",
            "--session",
            "reader",
            "--timeout-ms",
            "2000",
        ],
        LIMIT,
    );
    received.assert_success("existing member can receive from the same authenticated peer");
    assert_eq!(
        serde_json::from_str::<Value>(&received.stdout).unwrap()["id"],
        id
    );
    let ack = iso.run_cli(
        [
            "--json",
            "--address",
            "addr:reader",
            "ack",
            "--session",
            "reader",
            "--id",
            &id.to_string(),
        ],
        LIMIT,
    );
    ack.assert_success("existing peer can mark its own delivery");
    assert_eq!(
        serde_json::from_str::<Value>(&ack.stdout).unwrap()["delivery_outcome"],
        "marked"
    );
    assert_eq!(iso.daemon_pid(), Some(pid));
    std::fs::write(&manifest, original).unwrap();
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_disable_commits_during_pending_publication_before_native_disable() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-disable");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = delayed_publication(&iso);
    let disabled = telex::daemon::test_support::set_fixture_intent(1, false).unwrap();
    assert_eq!(disabled, 2);
    let out = iso.run_cli(["--json", "service", "stop"], LIMIT);
    out.assert_success("drain after durable disable");
    let stopped: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(stopped["exited"], true);
    assert!(stopped["server_pid"].is_number());
    let deadline = Instant::now() + LIMIT;
    while owner.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let view = status(&iso);
    assert_eq!(view["managed"]["enabled"], false);
    assert_eq!(view["managed"]["desired"], "stopped");
    let current = view["managed"]["generation"].as_u64().unwrap().to_string();
    refused(&iso, &["daemon", "supervise", "--generation", &current]);
    assert_eq!(status(&iso)["running"], false);
}

#[tokio::test]
async fn managed_immediate_restart_retries_ignored_demand_until_new_owner_is_ready() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-rearm");
    let _env = iso.apply_env();
    enroll(&iso);
    let marker = iso.root.join("old-supervisor");
    let mut old = Owner(
        owner_command(&iso)
            .env("TELEX_TEST_BEFORE_EXIT_OBSERVATION", &marker)
            .spawn()
            .unwrap(),
    );
    wait_at_barrier(&mut old, &marker);
    let first = ready(&iso, &mut old, None);
    iso.stop_daemon();
    assert!(old.0.try_wait().unwrap().is_none());
    let generation = telex::daemon::test_support::set_fixture_intent(2, true).unwrap();
    assert!(status(&iso)["managed"]["supervisor_pid"].is_null());
    let mut replacement = None;
    let mut requests = 0;
    telex::daemon::test_support::wait_fixture_ready(generation, || {
        requests += 1;
        if requests == 1 {
            // Model IgnoreNew accepting the request while the old task exits.
            std::fs::remove_file(&marker)?;
        } else if replacement.is_none() && old.0.try_wait()?.is_some() {
            replacement = Some(Owner(
                iso.command()
                    .args([
                        "daemon",
                        "supervise",
                        "--generation",
                        &generation.to_string(),
                    ])
                    .spawn()?,
            ));
        }
        Ok(())
    })
    .await
    .unwrap();
    assert!(requests >= 2);
    let mut replacement = replacement.unwrap();
    assert_ne!(ready(&iso, &mut replacement, Some(first)), first);
    assert_eq!(status(&iso)["managed"]["generation"], generation);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_stop_waits_for_publication_within_drain_budget() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-bound");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = delayed_publication(&iso);
    let out = iso.run_cli(
        ["--json", "service", "stop"],
        LIMIT + Duration::from_secs(3),
    );
    out.assert_success("withdraw during publication");
    let stop: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(stop["exited"], true);
    assert!(stop["server_pid"].is_number(), "expected confirmed drain");
    let deadline = Instant::now() + LIMIT;
    while owner.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    let view = status(&iso);
    assert_eq!(view["running"], false);
    assert_eq!(view["managed"]["desired"], "stopped");
    assert_eq!(view["managed"]["generation"], 2);
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
}

async fn application_cannot_launch(iso: &Isolation, expected: &str) {
    use telex::application_client::{
        AddressLifecycleResult, ApplicationClientError, RejectionRetryability,
    };
    let client = telex::application_client::ApplicationClient::connect_with_daemon(
        telex::application_client::ApplicationClientConfig {
            responsibility: telex::application_client::ApplicationResponsibility(
                "managed-test".into(),
            ),
            backend: None,
            db_override: Some(iso.db_path.to_string_lossy().into_owned()),
        },
        telex::application_client::ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .unwrap();
    let outcome = client
        .attach(&[telex::application_client::AddressSpec {
            address: "addr:no-private-owner".into(),
            capability: telex::application_client::ApplicationCapability::SendOnly,
            description: None,
            scope: None,
            tags: None,
        }])
        .await;
    assert!(!outcome.ready);
    let AddressLifecycleResult::Failed(ApplicationClientError::RejectedBeforeAcceptance {
        code,
        retryability,
        ..
    }) = &outcome.results["addr:no-private-owner"]
    else {
        panic!("unexpected managed outcome: {outcome:?}");
    };
    assert_eq!(code, expected);
    assert_eq!(
        *retryability == RejectionRetryability::Transient,
        expected == "managed_restarting"
    );
    assert!(iso.cap_json().is_none());
}

#[cfg(all(target_os = "macos", feature = "self-update"))]
#[tokio::test]
#[ignore = "downloads official v0.3.2 and runs only the authenticated version probe with a signed gh and online notarization"]
async fn managed_signed_portable_release_cannot_replace_enrollment() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-portable");
    let _env = iso.apply_env();
    telex::daemon::test_support::register_disabled_fixture(&iso.trusted_root()).unwrap();
    let before = status(&iso);
    let selection = std::fs::read(&iso.layout().current_path).unwrap();
    let journal = iso
        .home
        .join("managed-runtime")
        .join(
            telex::daemon::DaemonPaths::current()
                .unwrap()
                .singleton_hash,
        )
        .join("enrollment.json");
    let snapshot = std::fs::read(&journal).unwrap();
    let mut command = iso.command();
    command
        .env_remove("GITHUB_TOKEN")
        .env_remove("GH_TOKEN")
        .env_remove("TELEX_UPGRADE_API_BASE")
        .env_remove("TELEX_UPGRADE_DOWNLOAD_BASE")
        .args(["upgrade", "--version", "v0.3.2", "--no-switch"]);
    let out = isolation::run_with_timeout(command, Duration::from_secs(210));
    assert_eq!(out.code, Some(1), "{out:?}");
    assert!(
        out.stderr
            .contains("no compatible launchd activation support"),
        "{out:?}"
    );
    assert_eq!(std::fs::read(journal).unwrap(), snapshot);
    assert_eq!(std::fs::read(iso.layout().current_path).unwrap(), selection);
    assert_eq!(status(&iso)["managed"], before["managed"]);
    assert!(!iso.layout().versions_dir.join("v0.3.2").exists());
    assert!(iso.cap_path().is_none());
}

#[tokio::test]
async fn managed_staging_rejects_untrusted_sources_before_probe_or_disruption() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-stage");
    let _env = iso.apply_env();
    telex::daemon::test_support::register_disabled_fixture(&iso.trusted_root()).unwrap();
    let before = status(&iso);
    let inert = iso.root.join("not-a-release.exe");
    std::fs::write(&inert, b"never execute").unwrap();
    for args in [
        vec!["upgrade", "--from", inert.to_str().unwrap(), "--no-switch"],
        vec!["upgrade", "--repo", "fixture/other", "--no-switch"],
        vec!["upgrade", "--force", "--no-switch"],
        vec!["upgrade", "--skip-drain", "--no-switch"],
    ] {
        let result = iso.run_cli(&args, LIMIT);
        assert_eq!(result.code, Some(1));
        assert!(
            result.stderr.contains("managed staging requires"),
            "{result:?}"
        );
    }
    #[cfg(feature = "self-update")]
    {
        let mut command = iso.command();
        command
            .env("TELEX_UPGRADE_API_BASE", "https://example.invalid")
            .args(["upgrade", "--no-switch"]);
        let result = isolation::run_with_timeout(command, LIMIT);
        assert_eq!(result.code, Some(1));
        assert!(
            result.stderr.contains("official release source"),
            "{result:?}"
        );
    }
    assert_eq!(status(&iso)["managed"], before["managed"]);
    assert!(iso.cap_path().is_none());
}

#[tokio::test]
async fn managed_rollback_without_receipt_is_a_preflight_refusal() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-unapproved");
    let _env = iso.apply_env();
    iso.install_tag("pre-enrollment", true);
    iso.install_tag("entry", true);
    telex::daemon::test_support::register_disabled_fixture(&iso.trusted_root()).unwrap();
    let hash = telex::daemon::DaemonPaths::current()
        .unwrap()
        .singleton_hash;
    let record = iso
        .home
        .join("managed-runtime")
        .join(hash)
        .join("enrollment.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    state["running"] = true.into();
    state["enabled"] = true.into();
    let before = serde_json::to_vec(&state).unwrap();
    std::fs::write(&record, &before).unwrap();
    let selected = iso.current_binary();
    let launcher = iso.layout().bin_dir.join(telex::install::exe_name());
    let digest = telex::bundle::file_sha256(&launcher).unwrap();
    for args in [
        vec!["rollback"],
        vec!["rollback", "--version", "pre-enrollment"],
    ] {
        let result = iso.run_cli(&args, LIMIT);
        assert_eq!(result.code, Some(1));
        assert!(
            result.stderr.contains("refused before disruption")
                && result.stderr.contains("no trusted managed release receipt")
                && !result.stderr.contains("not confirmed"),
            "{result:?}"
        );
        assert_eq!(std::fs::read(&record).unwrap(), before);
        assert_eq!(iso.current_binary(), selected);
        assert_eq!(telex::bundle::file_sha256(&launcher).unwrap(), digest);
    }
}

#[tokio::test]
async fn managed_index_fences_missing_scope_before_spawn_and_after_bind() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-index");
    let other = Isolation::new("unrelated-scope");
    let mut env = iso.apply_env();
    let marker = iso.root.join("portable-admitted");
    let mut pending = Owner(
        iso.command()
            .args(["daemon", "serve"])
            .env("TELEX_TEST_PORTABLE_BEFORE_BIND", &marker)
            .spawn()
            .unwrap(),
    );
    wait_at_barrier(&mut pending, &marker);
    telex::daemon::test_support::register_disabled_fixture(&iso.trusted_root()).unwrap();
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("confirm empty stopped registration");
    let dir = iso.home.join("managed-runtime");
    std::fs::rename(&dir, iso.root.join("retained-state")).unwrap();
    assert!(iso.trusted_root().join("managed-entry.json").is_file());
    std::fs::remove_file(marker).unwrap();
    let deadline = Instant::now() + LIMIT;
    while pending.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "pre-admitted server escaped the index fence"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
    assert!(!pending.0.wait().unwrap().success());
    refused(&iso, &["daemon", "serve"]);
    managed_refusal(
        &iso,
        &["--address", "addr:missing-scope", "attach"],
        "conflicting_enrollment",
    );
    refused(&iso, &["daemon", "stop", "--drain"]);
    env.set(telex::install::INSTALL_ROOT_ENV, other.trusted_root());
    application_cannot_launch(&iso, "conflicting_enrollment").await;
    assert!(!dir.exists(), "a client must not repair the enrollment");
    assert!(iso.cap_path().is_none());

    let binary = iso.current_binary();
    let mut unrelated = other.command_for(&binary);
    unrelated.args(["--address", "addr:other-home", "attach"]);
    isolation::run_with_timeout(unrelated, LIMIT)
        .assert_success("same installed CLI remains portable for a different home");
    other.stop_daemon_with_executable(&binary);
}

#[tokio::test]
async fn managed_survivor_is_adopted_then_restarted_without_clients_and_stop_is_sticky() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-survivor");
    let _env = iso.apply_env();
    enroll(&iso);
    refused(&iso, &["daemon", "serve"]);
    refused(&iso, &["--address", "addr:no-fallback", "attach"]);
    application_cannot_launch(&iso, "managed_owner_required").await;
    let mut owner = Owner(owner_command(&iso).spawn().unwrap());
    let first = ready(&iso, &mut owner, None);
    let original = status(&iso);
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
    drop(owner);
    let mut replacement = Owner(owner_command(&iso).spawn().unwrap());
    assert_eq!(ready(&iso, &mut replacement, None), first);
    assert_eq!(status(&iso)["instance_id"], original["instance_id"]);
    isolation::terminate_process(first);
    let second = ready(&iso, &mut replacement, Some(first));
    assert_ne!(status(&iso)["instance_id"], original["instance_id"]);
    assert_ne!(first, second);
    iso.run_cli(["--address", "addr:after-loss", "attach"], LIMIT)
        .assert_success("reuse managed successor");
    iso.stop_daemon();
    let stopped = status(&iso);
    assert_eq!(stopped["managed"]["desired"], "stopped");
    assert_eq!(stopped["managed"]["generation"], 2);
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
    refused(&iso, &["daemon", "supervise", "--generation", "2"]);
    refused(&iso, &["--address", "addr:no-resurrection", "attach"]);
    assert_eq!(status(&iso)["running"], false);
}

fn pending_child(iso: &Isolation, delay: &str) -> (Owner, telex::session_watch::ProcessExitWatch) {
    let marker = iso.root.join("pending");
    let mut pending = Owner(
        owner_command(iso)
            .env("TELEX_TEST_CHILD_BEFORE_ADMISSION_DELAY_MS", delay)
            .env("TELEX_TEST_CHILD_BEFORE_ADMISSION_MARKER", &marker)
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + LIMIT;
    let pid = loop {
        if let Some(pid) = std::fs::read_to_string(&marker)
            .ok()
            .and_then(|s| s.parse().ok())
        {
            break pid;
        }
        assert!(Instant::now() < deadline && pending.0.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(20));
    };
    let start = telex::session_watch::capture_process_start_time(pid).unwrap();
    let child = telex::session_watch::ProcessExitWatch::open(pid, start).unwrap();
    (pending, child)
}

#[tokio::test]
async fn managed_attach_waits_for_the_native_launch_but_wait_never_spawns() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-starting");
    let _env = iso.apply_env();
    enroll(&iso);
    let wait = iso.run_cli(
        [
            "--json",
            "--address",
            "addr:starting",
            "wait",
            "--timeout-ms",
            "3000",
        ],
        LIMIT,
    );
    assert_eq!(wait.code, Some(3), "{wait:?}");
    assert!(iso.cap_json().is_none());
    let (mut owner, child) = pending_child(&iso, "1500");
    iso.run_cli(["--address", "addr:starting", "attach"], LIMIT)
        .assert_success("attach waits for rather than competing with the owner");
    assert_eq!(ready(&iso, &mut owner, None), child.pid());
    assert_eq!(status(&iso)["managed"]["charged_starts"], 1);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_withdrawal_revokes_an_unpublished_child() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-withdraw");
    let _env = iso.apply_env();
    enroll(&iso);
    let (mut pending, child) = pending_child(&iso, "1500");
    let deadline = Instant::now() + LIMIT;
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("withdraw pending launch");
    while pending.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(
        child.wait_until(deadline).unwrap(),
        "pending child did not exit"
    );
    assert!(iso.cap_json().is_none(), "withdrawn child published");
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
    assert_eq!(status(&iso)["managed"]["generation"], 2);
}

#[tokio::test]
async fn managed_timeout_fences_late_child_but_allows_new_activation() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-late");
    let _env = iso.apply_env();
    enroll(&iso);
    let (mut pending, child) = pending_child(&iso, "6500");
    let deadline = Instant::now() + LIMIT;
    while pending.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(!pending.0.wait().unwrap().success());
    assert!(child.wait_until(deadline).unwrap());
    assert!(iso.cap_json().is_none(), "expired child published");
    let slow = status(&iso);
    assert_eq!(slow["managed"]["last_failure"], "startup_timeout");
    assert_eq!(slow["managed"]["charged_starts"], 1);
    let mut replacement = Owner(owner_command(&iso).spawn().unwrap());
    ready(&iso, &mut replacement, None);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_timeout_does_not_revoke_published_survivor() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-published");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut command = owner_command(&iso);
    command
        .env("TELEX_TEST_CHILD_BEFORE_ADMISSION_DELAY_MS", "3300")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "2500");
    let failed = isolation::run_with_timeout(command, LIMIT);
    assert!(!failed.timed_out && failed.code.is_some_and(|code| code != 0));
    let survivor = iso
        .daemon_pid()
        .expect("published before the slow HelloAck");
    let (report, exit) = tokio::time::timeout(
        Duration::from_millis(1800),
        telex::daemon::test_support::fixture_service_status(),
    )
    .await
    .expect("service diagnostics must not wait for the delayed HelloAck")
    .unwrap();
    assert_ne!(exit, 0);
    assert_eq!(report["readiness"], "timeout");
    assert_eq!(report["authenticated"], false);
    assert_eq!(report["task"], "Enabled");
    assert_eq!(report["registration"], "registered");
    assert_eq!(report["managed"]["desired"], "running");
    let mut replacement = Owner(owner_command(&iso).spawn().unwrap());
    assert_eq!(ready(&iso, &mut replacement, None), survivor);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_enrollment_and_stop_fence_a_portable_child_already_past_admission() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-prebind");
    let _env = iso.apply_env();
    let marker = iso.root.join("before-bind");
    let mut portable = Owner(
        iso.command()
            .args(["daemon", "serve"])
            .env("TELEX_TEST_PORTABLE_BEFORE_BIND", &marker)
            .spawn()
            .unwrap(),
    );
    wait_at_barrier(&mut portable, &marker);
    enroll(&iso);
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("withdraw before portable bind");
    std::fs::remove_file(marker).unwrap();
    let deadline = Instant::now() + LIMIT;
    let exit = loop {
        if let Some(exit) = portable.0.try_wait().unwrap() {
            break exit;
        }
        assert!(
            Instant::now() < deadline,
            "stale portable child remained alive"
        );
        std::thread::sleep(Duration::from_millis(15));
    };
    assert!(!exit.success());
    let mut diagnostic = String::new();
    std::io::Read::read_to_string(&mut portable.0.stderr.take().unwrap(), &mut diagnostic).unwrap();
    assert!(
        diagnostic.contains("client launch is disabled"),
        "{diagnostic}"
    );
    assert!(iso.cap_path().is_none());
    assert_eq!(status(&iso)["managed"]["desired"], "stopped");
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("endpoint remains free");
}

#[tokio::test]
async fn managed_conflicting_portable_owner_is_neither_adopted_nor_drained() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-conflict");
    let _env = iso.apply_env();
    iso.run_cli(["--address", "addr:portable", "attach"], LIMIT)
        .assert_success("start unrelated portable owner");
    let original = status(&iso);
    assert!(telex::daemon::test_support::enroll_managed_fixture(&iso.trusted_root()).is_err());
    assert!(!iso.home.join("managed-runtime").exists());
    assert_eq!(status(&iso)["instance_id"], original["instance_id"]);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_stop_requires_endpoint_exclusion_even_without_a_child_record() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-unproven");
    let _env = iso.apply_env();
    enroll(&iso);
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let unrelated = telex::daemon::test_support::bind_listener(&paths).unwrap();
    refused(&iso, &["--json", "service", "stop"]);
    drop(unrelated);
    assert_eq!(status(&iso)["managed"]["desired"], "stopped");
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("unbound scope now confirmed");
}

fn last_charged_child(iso: &Isolation) -> (Owner, u32) {
    enroll(iso);
    let mut owner = Owner(owner_command(iso).spawn().unwrap());
    let mut previous = None;
    for launch in 0..telex::daemon::CRASHLOOP_MAX - 1 {
        let pid = ready(iso, &mut owner, previous);
        if launch == 1 {
            drop(owner);
            owner = Owner(owner_command(iso).spawn().unwrap());
            assert_eq!(ready(iso, &mut owner, previous), pid);
        }
        isolation::terminate_process(pid);
        previous = Some(pid);
    }
    let pid = ready(iso, &mut owner, previous);
    assert_eq!(
        status(iso)["managed"]["charged_starts"],
        telex::daemon::CRASHLOOP_MAX
    );
    (owner, pid)
}

fn assert_exhausted(iso: &Isolation, mut owner: Owner) {
    let deadline = Instant::now() + LIMIT;
    while owner.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(30));
    }
    assert_eq!(status(iso)["managed"]["restart_exhausted"], true);
    assert_eq!(status(iso)["managed"]["last_failure"], "observed_exit");
    managed_refusal(
        iso,
        &["--address", "addr:exhausted", "attach"],
        "restart_exhausted",
    );
    refused(iso, &["daemon", "supervise", "--generation", "1"]);
    assert_eq!(status(iso)["running"], false);
}

#[tokio::test]
async fn managed_final_charge_survives_owner_death_until_explicit_recovery() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-charge-cut");
    let _env = iso.apply_env();
    enroll(&iso);
    let marker = iso.root.join("final-charge");
    let mut owner = Owner(
        owner_command(&iso)
            .env("TELEX_TEST_LAST_CHARGE_BEFORE_SPAWN", &marker)
            .spawn()
            .unwrap(),
    );
    let mut previous = None;
    for _ in 1..telex::daemon::CRASHLOOP_MAX {
        let pid = ready(&iso, &mut owner, previous);
        isolation::terminate_process(pid);
        previous = Some(pid);
    }
    wait_at_barrier(&mut owner, &marker);
    drop(owner);
    let spent = status(&iso);
    assert_eq!(
        spent["managed"]["charged_starts"],
        telex::daemon::CRASHLOOP_MAX
    );
    assert_eq!(spent["managed"]["restart_exhausted"], false);
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    for _ in 0..2 {
        let report = status(&iso);
        assert_eq!(report["managed"]["restart_exhausted"], true);
        assert_eq!(report["managed"]["generation"], 1);
        managed_refusal(
            &iso,
            &["--address", "addr:retry", "attach"],
            "restart_exhausted",
        );
        // An abrupt exit can leave its old PID in the capability file.
        // Exclusive bind, not deletion of that file, proves no new listener.
        drop(telex::daemon::test_support::bind_listener(&paths).unwrap());
    }
    telex::daemon::test_support::set_fixture_intent(1, true).unwrap();
    let renewed = status(&iso);
    assert_eq!(renewed["managed"]["charged_starts"], 0);
    assert_eq!(renewed["managed"]["generation"], 2);
    let mut next = Owner(
        iso.command()
            .args(["daemon", "supervise", "--generation", "2"])
            .spawn()
            .unwrap(),
    );
    ready(&iso, &mut next, previous);
    assert_eq!(status(&iso)["managed"]["charged_starts"], 1);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_crash_budget_survives_supervisor_replacement() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-exhausted");
    let _env = iso.apply_env();
    let (owner, pid) = last_charged_child(&iso);
    isolation::terminate_process(pid);
    assert_exhausted(&iso, owner);
    let generation = telex::daemon::test_support::set_fixture_intent(1, true).unwrap();
    let mut resumed = Owner(
        iso.command()
            .args([
                "daemon",
                "supervise",
                "--generation",
                &generation.to_string(),
            ])
            .spawn()
            .unwrap(),
    );
    ready(&iso, &mut resumed, Some(pid));
    let view = status(&iso);
    assert_eq!(view["managed"]["restart_exhausted"], false);
    assert_eq!(view["managed"]["charged_starts"], 1);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_delayed_exit_observer_cannot_credit_a_dead_adopted_child() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-observer");
    let _env = iso.apply_env();
    let (owner, pid) = last_charged_child(&iso);
    drop(owner);
    assert_eq!(
        status(&iso)["managed"]["charged_starts"],
        telex::daemon::CRASHLOOP_MAX
    );
    let marker = iso.root.join("before-observe");
    let mut observer = Owner(
        owner_command(&iso)
            .env("TELEX_TEST_BEFORE_EXIT_OBSERVATION", &marker)
            .spawn()
            .unwrap(),
    );
    wait_at_barrier(&mut observer, &marker);
    assert_eq!(ready(&iso, &mut observer, None), pid);
    let started = telex::session_watch::capture_process_start_time(pid).unwrap();
    let watch = telex::session_watch::ProcessExitWatch::open(pid, started).unwrap();
    isolation::terminate_process(pid);
    assert!(watch
        .wait_until(Instant::now() + Duration::from_secs(3))
        .unwrap());
    std::thread::sleep(telex::daemon::CRASHLOOP_WINDOW);
    std::fs::remove_file(marker).unwrap();
    assert_exhausted(&iso, observer);
}

#[tokio::test]
async fn managed_interrupted_stop_after_stability_releases_owner_for_adoption() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-stable-rearm");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut old = Owner(owner_command(&iso).spawn().unwrap());
    let pid = ready(&iso, &mut old, None);
    let original = status(&iso)["instance_id"].clone();
    let deadline = Instant::now() + telex::daemon::CRASHLOOP_WINDOW + LIMIT;
    std::thread::sleep(telex::daemon::CRASHLOOP_WINDOW);
    while status(&iso)["managed"]["charged_starts"] != 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    // Interrupt after revocation: no client ever asks the daemon to exit.
    let disabled = telex::daemon::test_support::set_fixture_intent(1, false).unwrap();
    let generation = telex::daemon::test_support::set_fixture_intent(disabled, true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    while old.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "old supervisor retained the election"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut next = Owner(
        iso.command()
            .args([
                "daemon",
                "supervise",
                "--generation",
                &generation.to_string(),
            ])
            .spawn()
            .unwrap(),
    );
    assert_eq!(ready(&iso, &mut next, None), pid);
    let view = status(&iso);
    assert_eq!(view["instance_id"], original);
    assert_eq!(view["managed"]["charged_starts"], 0);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_stable_child_replenishes_the_budget_before_supervisor_turnover() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-stable");
    let _env = iso.apply_env();
    let (owner, pid) = last_charged_child(&iso);
    let deadline = Instant::now() + telex::daemon::CRASHLOOP_WINDOW + LIMIT;
    std::thread::sleep(telex::daemon::CRASHLOOP_WINDOW);
    while status(&iso)["managed"]["charged_starts"] != 0 {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(owner);
    let mut replacement = Owner(owner_command(&iso).spawn().unwrap());
    assert_eq!(ready(&iso, &mut replacement, None), pid);
    isolation::terminate_process(pid);
    assert_ne!(ready(&iso, &mut replacement, Some(pid)), pid);
    assert_eq!(status(&iso)["managed"]["charged_starts"], 1);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_status_reports_scope_drift_and_damage_without_trusting_a_peer() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-diagnosis");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = Owner(owner_command(&iso).spawn().unwrap());
    let daemon = ready(&iso, &mut owner, None);
    let check = |mut command: Command, detail: &str, known: bool| {
        command.args(["--json", "daemon", "status"]);
        let output = isolation::run_with_timeout(command, LIMIT);
        assert_eq!(output.code, Some(i32::from(!known)));
        let report: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(report["mode"], if known { "managed" } else { "unknown" });
        assert_eq!(report["reason"], "conflicting_enrollment");
        assert_eq!(report["managed"]["detail"], detail);
        assert_eq!(report["authenticated"], false);
        assert!(report.get("instance_id").is_none());
    };
    for (name, reason) in [
        ("TELEX_CONFIG", "config_mismatch"),
        ("TELEX_RUN_DIR", "run_dir_mismatch"),
    ] {
        let mut command = iso.command();
        command.env(name, iso.root.join(name));
        check(command, reason, true);
    }
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let record = iso
        .home
        .join("managed-runtime")
        .join(&paths.singleton_hash)
        .join("enrollment.json");
    let valid = std::fs::read(&record).unwrap();
    std::fs::write(&record, b"{}").unwrap();
    check(iso.command(), "unverified_record", false);
    refused(&iso, &["service", "stop"]);
    assert_eq!(std::fs::read(&record).unwrap(), b"{}");
    std::fs::write(&record, valid).unwrap();
    assert_eq!(iso.daemon_pid(), Some(daemon));
    assert_eq!(status(&iso)["managed"]["generation"], 1);
    iso.stop_daemon();
}

#[tokio::test]
async fn managed_missing_index_fences_maintenance_and_stops_only_a_proven_child() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-orphan");
    let _env = iso.apply_env();
    enroll(&iso);
    let mut owner = Owner(owner_command(&iso).spawn().unwrap());
    let pid = ready(&iso, &mut owner, None);
    let started = telex::session_watch::capture_process_start_time(pid).unwrap();
    let watch = telex::session_watch::ProcessExitWatch::open(pid, started).unwrap();
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let record = iso
        .home
        .join("managed-runtime")
        .join(&paths.singleton_hash)
        .join("enrollment.json");
    let mut state: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    state["registration"] = "f".repeat(64).into();
    std::fs::write(&record, serde_json::to_vec(&state).unwrap()).unwrap();
    for args in [
        vec!["upgrade", "--from", "missing.exe", "--no-switch"],
        vec!["rollback", "--version", &iso.tag, "--skip-drain"],
        vec!["gc", "--force"],
    ] {
        let output = iso.run_cli(&args, LIMIT);
        assert_eq!(output.code, Some(1));
        assert!(output.stderr.contains("still enrolled"), "{output:?}");
    }
    let out = iso.run_cli(
        ["--json", "service", "stop"],
        LIMIT + Duration::from_secs(3),
    );
    assert_eq!(out.code, Some(1));
    let report: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(report["withdrawn"], true);
    assert_eq!(report["task"], "Unverified");
    assert_eq!(report["exited"], true);
    assert!(watch.wait_until(Instant::now()).unwrap());
    managed_refusal(
        &iso,
        &["--address", "addr:orphan", "attach"],
        "desired_stopped",
    );
}

#[tokio::test]
async fn managed_status_never_confirms_ownership_from_a_damaged_index() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-bad-index");
    let _env = iso.apply_env();
    telex::daemon::test_support::register_disabled_fixture(&iso.trusted_root()).unwrap();
    let path = iso.trusted_root().join("managed-entry.json");
    std::fs::write(&path, b"{}").unwrap();
    for verb in ["daemon", "service"] {
        let result = iso.run_cli(["--json", verb, "status"], LIMIT);
        assert_eq!(result.code, Some(1));
        let report: Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(report["mode"], "unknown");
        assert_eq!(report["managed"]["detail"], "unverified_index");
        assert_eq!(report["authenticated"], false);
    }
    assert_eq!(std::fs::read(&path).unwrap(), b"{}");
    std::fs::remove_file(&path).unwrap();
    for (generation, command) in [(2, "stop"), (3, "disable")] {
        let result = iso.run_cli(["--json", "service", command], LIMIT);
        assert_eq!(result.code, Some(1));
        let report: Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(report["generation"], generation);
        assert_eq!(report["withdrawn"], true);
        assert_eq!(report["task"], "Unverified");
        assert_eq!(report["exited"], Value::Null);
        assert!(!path.exists());
    }
    assert!(iso.cap_path().is_none());
}

#[tokio::test]
async fn managed_rejects_changed_selector_and_missing_enrollment_record() {
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("managed-changed");
    let _env = iso.apply_env();
    enroll(&iso);
    iso.install_tag("replacement", true);
    refused(&iso, &["daemon", "supervise", "--generation", "1"]);
    let hash = telex::daemon::DaemonPaths::current()
        .unwrap()
        .singleton_hash;
    std::fs::remove_file(
        iso.home
            .join("managed-runtime")
            .join(hash)
            .join("enrollment.json"),
    )
    .unwrap();
    refused(&iso, &["--address", "addr:broken", "attach"]);
    refused(&iso, &["daemon", "serve"]);
    assert!(iso.cap_json().is_none());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_home_aliases_preserve_withdrawal_and_insecure_directories_fail_closed() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let _guard = ENV_LOCK.lock().await;
    let iso = Isolation::new("mac-alias");
    let _env = iso.apply_env();
    enroll(&iso);
    iso.run_cli(["service", "stop"], LIMIT)
        .assert_success("withdraw before first launch");
    let alias = iso.root.join("alias");
    symlink(&iso.home, &alias).unwrap();
    let mut homes = vec![alias];
    let folded = iso.root.join("HOME");
    if folded.exists() {
        homes.push(folded);
    }
    for home in homes {
        let mut command = iso.command();
        command
            .env("TELEX_HOME", home)
            .args(["--json", "--address", "addr:alias", "attach"]);
        let out = isolation::run_with_timeout(command, LIMIT);
        assert_eq!(out.code, Some(1), "{out:?}");
        let reply: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(reply["reason"], "desired_stopped");
    }
    let parent = iso.home.join("managed-runtime");
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755)).unwrap();
    refused(&iso, &["--address", "addr:insecure", "attach"]);
    assert_eq!(
        std::fs::metadata(&parent).unwrap().permissions().mode() & 0o777,
        0o755
    );
    std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(iso.cap_json().is_none());
}

/// Uses a fresh development installation and a random per-test GUI label.
/// This is a process smoke test, not a claim of standard-user qualification.
#[cfg(target_os = "macos")]
#[tokio::test]
#[ignore = "creates and removes an isolated demand-only LaunchAgent in the current GUI domain"]
async fn macos_native_demand() {
    let _guard = ENV_LOCK.lock().await;
    use std::os::unix::fs::PermissionsExt;
    let iso = Isolation::new("gui");
    let mut env = iso.apply_env();
    let user_home = iso.root.join("user");
    std::fs::create_dir(&user_home).unwrap();
    env.set("HOME", &user_home);
    env.set(
        "PATH",
        std::env::join_paths([iso.layout().bin_dir, "/usr/bin".into(), "/bin".into()]).unwrap(),
    );
    let timeout = Duration::from_secs(25);
    struct Cleanup<'a>(&'a Isolation);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if self.0.trusted_root().join("managed-entry.json").exists() {
                let _ = self
                    .0
                    .run_cli(["service", "disable"], Duration::from_secs(25));
                let _ = self.0.run_cli(
                    ["service", "remove", "--restore-portable"],
                    Duration::from_secs(25),
                );
            }
        }
    }
    let _cleanup = Cleanup(&iso);
    eprintln!("Isolated development root {}", iso.root.display());
    let run = |args: &[&str]| {
        let out = iso.run_cli(
            std::iter::once("--json").chain(args.iter().copied()),
            timeout,
        );
        out.assert_success(args[0]);
        serde_json::from_str::<Value>(&out.stdout).unwrap_or(Value::Null)
    };
    assert_eq!(status(&iso)["mode"], "portable");
    std::fs::set_permissions(&user_home, std::fs::Permissions::from_mode(0o775)).unwrap();
    let denied = iso.run_cli(["service", "install"], timeout);
    assert_eq!(denied.code, Some(1));
    assert!(denied.stderr.contains("HOME must be"), "{denied:?}");
    assert!(!iso.trusted_root().join("managed-entry.json").exists());
    std::fs::set_permissions(&user_home, std::fs::Permissions::from_mode(0o700)).unwrap();
    run(&["service", "install"]);
    let initial = run(&["service", "status"]);
    assert_eq!(initial["task"], "Disabled");
    assert_eq!(initial["authenticated"], false);
    let plist = iso.trusted_root().join("managed-launchd.plist");
    let original = std::fs::read(&plist).unwrap();
    std::fs::write(&plist, b"foreign").unwrap();
    let rejected = iso.run_cli(["service", "enable"], timeout);
    std::fs::write(&plist, original).unwrap();
    assert_eq!(rejected.code, Some(1));
    assert!(iso.cap_path().is_none());
    run(&["service", "enable"]);
    let first = status(&iso);
    assert!(first["managed"]["supervisor_pid"].is_number());
    assert!(first["instance_id"].is_string());
    let gen = first["managed"]["generation"].to_string();
    run(&["service", "stop"]);
    managed_refusal(
        &iso,
        &["service", "start", "--expect-generation", &gen],
        "desired_stopped",
    );
    run(&["service", "start"]);
    let entry: Value = serde_json::from_slice(
        &std::fs::read(iso.trusted_root().join("managed-entry.json")).unwrap(),
    )
    .unwrap();
    let id = entry["id"].as_str().unwrap();
    assert!(id.len() == 64 && id.bytes().all(|c| c.is_ascii_hexdigit()));
    let target = format!("gui/{}/org.telex.Telex-{id}", unsafe { libc::geteuid() });
    let unload = || {
        // Only this exact, randomly allocated fixture job.
        assert!(Command::new("/bin/launchctl")
            .args(["bootout", &target])
            .status()
            .unwrap()
            .success());
        let deadline = Instant::now() + LIMIT;
        loop {
            if run(&["service", "status"])["activation_due"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "owner did not exit");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let before_crash = status(&iso);
    // Crash only the exact loaded fixture owner, leaving the job registered.
    assert!(Command::new("/bin/launchctl")
        .args(["kill", "SIGKILL", &target])
        .status()
        .unwrap()
        .success());
    let deadline = Instant::now() + LIMIT;
    while run(&["service", "status"])["activation_due"] != true {
        assert!(Instant::now() < deadline, "crashed owner did not exit");
        std::thread::sleep(Duration::from_millis(50));
    }
    let generation = before_crash["managed"]["generation"].to_string();
    run(&["service", "start", "--expect-generation", &generation]);
    let previous = status(&iso);
    assert_eq!(previous["instance_id"], before_crash["instance_id"]);
    assert_ne!(
        previous["managed"]["supervisor_pid"],
        before_crash["managed"]["supervisor_pid"]
    );
    unload();
    run(&["service", "start", "--expect-generation", &generation]);
    let adopted = status(&iso);
    assert_eq!(adopted["instance_id"], previous["instance_id"]);
    assert_ne!(
        adopted["managed"]["supervisor_pid"],
        previous["managed"]["supervisor_pid"]
    );
    unload();
    let cap = iso.cap_json().unwrap();
    let pid = iso.daemon_pid().unwrap();
    let start = cap["server_start_time"].as_u64().unwrap();
    assert_eq!(cap["instance_id"], adopted["instance_id"]);
    assert_eq!(
        telex::platform_fs::process_exe_path(pid).unwrap(),
        iso.current_binary().canonicalize().unwrap()
    );
    let watch = telex::session_watch::ProcessExitWatch::open(pid, start).unwrap();
    isolation::terminate_process(pid);
    assert!(watch.wait_until(Instant::now() + LIMIT).unwrap());
    let requests = ["reader", "writer"].map(|session| {
        let mut cmd = iso.command();
        cmd.args([
            "--json",
            "--address",
            session,
            "attach",
            "--session",
            session,
        ]);
        std::thread::spawn(move || isolation::run_with_timeout(cmd, LIMIT))
    });
    for request in requests {
        request.join().unwrap().assert_success("returning agent");
    }
    let healthy = status(&iso);
    let instance = &healthy["instance_id"];
    assert!(instance.is_string());
    assert_ne!(*instance, adopted["instance_id"]);
    assert!(healthy["managed"]["supervisor_pid"].is_number());
    assert_eq!(healthy["managed"]["generation"].to_string(), generation);
    let sent = run(&[
        "--address",
        "writer",
        "send",
        "--session",
        "writer",
        "--to",
        "reader",
        "--subject",
        "after exit",
        "--body",
        "fresh",
    ]);
    let received = run(&[
        "--address",
        "reader",
        "wait",
        "--session",
        "reader",
        "--timeout-ms",
        "3000",
    ]);
    assert_eq!(received["body"], "fresh");
    assert_eq!(received["id"], sent["id"]);
    run(&[
        "--address",
        "reader",
        "ack",
        "--session",
        "reader",
        "--id",
        &received["id"].to_string(),
    ]);
    assert_eq!(status(&iso)["instance_id"], *instance);
    run(&["service", "disable"]);
    assert_eq!(run(&["service", "status"])["task"], "Disabled");
    refused(
        &iso,
        &["--address", "reader", "attach", "--session", "reader"],
    );
    run(&["service", "remove", "--restore-portable"]);
    assert!(!plist.exists());
    assert_eq!(status(&iso)["mode"], "portable");
    let inbox = run(&["--address", "reader", "inbox", "--all"]);
    assert_eq!(inbox["items"][0]["body"], "fresh");
}
