//! Real installed CLI guards and Node bridge pipes, with a local SDK callback
//! instead of a Copilot session. No native turns or Desktop retention claimed.
use super::*;
use std::fs;
use telex::backend::{sqlite::SqliteBackend, Backend};
use telex::commands::copilot::{
    fixture_guard_identity, fixture_ordinary_member_check, verify_fixture_guard,
};
use telex::model::{now_ms, Attention, NewMessage};

fn until(seconds: u64, reason: &str, mut ready: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    while !ready() {
        assert!(Instant::now() < deadline, "{reason}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Recipient<'a> {
    fixture: &'a Fixture,
    session: String,
    address: String,
    bridge: Host,
    guard: Host,
    log: PathBuf,
    callbacks: PathBuf,
}

fn command(f: &Fixture, session: &str, address: &str) -> Command {
    let mut cli = f.process(&f.isolation.current_binary());
    cli.env("COPILOT_AGENT_SESSION_ID", session)
        .env("TELEX_LIVENESS_WINDOW_SECS", "15")
        .args(["--json", "--backend", "fixture", "--address", address]);
    cli
}

impl<'a> Recipient<'a> {
    fn identity(&self, instance: &str, operation: Option<&str>) -> anyhow::Result<String> {
        let key = format!("sqlite:{}", self.fixture.isolation.db_path.display());
        fixture_guard_identity(instance, &key, &self.session, &self.address, 1, operation)
    }

    fn eligible(&self, instance: &str, epoch: i64) -> bool {
        let key = format!("sqlite:{}", self.fixture.isolation.db_path.display());
        verify_fixture_guard(instance, &key, &self.session, &self.address, epoch).is_ok()
    }

    fn load_bridge(f: &Fixture, session: &str, callbacks: &Path) -> Host {
        let home = f.user_home.join(".copilot");
        let extension = home
            .join("session-state")
            .join(session)
            .join("extensions")
            .join("telex-bridge");
        let sdk = extension
            .join("node_modules")
            .join("@github")
            .join("copilot-sdk");
        fs::create_dir_all(&sdk).unwrap();
        fs::write(
            sdk.join("package.json"),
            r#"{"exports":{"./extension":"./fixture.mjs"}}"#,
        )
        .unwrap();
        fs::write(
            sdk.join("fixture.mjs"),
            r#"
            import {appendFileSync} from "node:fs";
            export async function joinSession() {
                return {
                    sessionId: process.env.COPILOT_AGENT_SESSION_ID, on() {}, log() {},
                    async send({prompt}) {
                        appendFileSync(process.env.TEST_CALLBACKS, JSON.stringify(prompt) + "\n");
                    }
                };
            }
        "#,
        )
        .unwrap();
        // The registry is written before the extension's startup notification
        // finishes. Wait for module initialization, not that intermediate file.
        let loaded = callbacks.with_extension(uuid::Uuid::new_v4().to_string());
        let mut bridge = Host(
            f.process(Path::new("node"))
                .args([
                    "--input-type=module",
                    "--eval",
                    r#"
                    import {pathToFileURL} from "node:url";
                    import {writeFileSync} from "node:fs";
                    await import(pathToFileURL(process.argv[1]));
                    writeFileSync(process.argv[2], "loaded");
                "#,
                ])
                .arg(extension.join("extension.mjs"))
                .arg(&loaded)
                .env("COPILOT_AGENT_SESSION_ID", session)
                .env("TEST_CALLBACKS", callbacks)
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        until(20, "bridge did not load", || {
            assert!(bridge.0.try_wait().unwrap().is_none());
            loaded.is_file()
        });
        bridge
    }

    fn start(f: &'a Fixture, address: &str) -> Self {
        Self::start_with(f, address, |_| {})
    }

    fn start_with(f: &'a Fixture, address: &str, before_watch: impl FnOnce(&str)) -> Self {
        let session = uuid::Uuid::new_v4().to_string();
        let log = f.isolation.root.join(format!("{session}.log"));
        let callbacks = log.with_extension("callbacks");
        let mut attach = command(f, &session, address);
        attach.args([
            "copilot",
            "attach",
            "--session",
            &session,
            "--copilot-bridge",
        ]);
        run_with_timeout(attach, Duration::from_secs(30)).assert_success("attach test push");
        let bridge = Self::load_bridge(f, &session, &callbacks);
        before_watch(&session);
        let guard = Host(
            command(f, &session, address)
                .args(["copilot", "watch-bridge"])
                .stderr(fs::File::create(&log).unwrap())
                .spawn()
                .unwrap(),
        );
        let mut recipient = Self {
            fixture: f,
            session,
            address: address.into(),
            bridge,
            guard,
            log,
            callbacks,
        };
        recipient.expect("Watching authenticated push bridge");
        recipient
    }
}

#[tokio::test]
async fn eligibility_loss_preserves_only_the_original_verified_daemon() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (f, bundle) = Fixture::bundled();
    let iso = &f.isolation;
    let mut env = iso.apply_env();
    env.set("USERPROFILE", &f.user_home);
    stage_after(&f, &bundle);
    telex::daemon::test_support::enroll_managed_fixture(&iso.trusted_root()).unwrap();
    let activate = || {
        Host(
            supervisor_command(&f)
                .env("TELEX_LIVENESS_WINDOW_SECS", "15")
                .spawn()
                .unwrap(),
        )
    };
    let host = activate();
    telex::daemon::test_support::wait_fixture_ready(1, || Ok(()))
        .await
        .unwrap();
    let pin = pin_daemon().await;
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let obstruct = |session: &str, address: &str| {
        let key = format!("sqlite:{}", iso.db_path.display());
        let id = telex::station_intent::IntentId::derive(&key, session, address);
        let path = iso
            .run_dir
            .join(format!("guard-v3-{}-{id}.ready", paths.singleton_hash));
        until(10, "old locator not retired", || !path.exists());
        fs::create_dir(&path).unwrap();
    };
    let mut startup = Recipient::start_with(&f, "test:startup", |s| obstruct(s, "test:startup"));
    startup.expect("Managed switch ineligible");
    assert!(!startup.eligible(pin.instance(), 1));

    let mut rotating = Recipient::start(&f, "test:runtime");
    assert!(rotating.eligible(pin.instance(), 1));
    rotating.bridge.0.kill().unwrap();
    rotating.bridge.0.wait().unwrap();
    obstruct(&rotating.session, &rotating.address);
    rotating.bridge = Recipient::load_bridge(&f, &rotating.session, &rotating.callbacks);
    rotating.expect("Continuing authenticated push bridge watch from PID");
    rotating.expect("Managed switch ineligible");
    assert!(!rotating.eligible(pin.instance(), 1));

    let mut stable = Recipient::start(&f, "test:supervisor");
    assert!(stable.eligible(pin.instance(), 1));
    drop(host);
    let _replacement = activate();
    stable.expect("supervisor lost or replaced");
    assert_eq!(pin_daemon().await.instance(), pin.instance());
    let mut guards = [startup, rotating, stable];
    std::thread::sleep(Duration::from_secs(9));
    for recipient in &mut guards {
        recipient.assert_exclusive();
        assert!(recipient.guard.0.try_wait().unwrap().is_none());
        assert!(!recipient.eligible(pin.instance(), 1));
    }
    isolation::terminate_process(iso.daemon_pid().unwrap());
    until(30, "daemon not replaced", || {
        iso.cap_json()
            .is_some_and(|c| c["instance_id"] != pin.instance())
    });
    for recipient in &mut guards {
        recipient.expect_exit(0);
    }
    iso.stop_daemon();
}

#[tokio::test]
async fn guard_witness_is_read_only_and_requires_live_unlimited_host_and_producer() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (f, bundle) = Fixture::bundled();
    let iso = &f.isolation;
    let mut env = iso.apply_env();
    env.set("USERPROFILE", &f.user_home);
    let absent = iso.root.join("uncreated");
    env.set("TELEX_RUN_DIR", &absent);
    assert!(verify_fixture_guard("absent", "test", "session", "test:missing", 1).is_err());
    assert!(!absent.exists());
    env.set("TELEX_RUN_DIR", &iso.run_dir);
    stage_after(&f, &bundle);
    telex::daemon::test_support::enroll_managed_fixture(&iso.trusted_root()).unwrap();
    let mut supervisor = supervisor_command(&f);
    supervisor.env("TELEX_LIVENESS_WINDOW_SECS", "15");
    let _host = Host(supervisor.spawn().unwrap());
    telex::daemon::test_support::wait_fixture_ready(1, || Ok(()))
        .await
        .unwrap();
    let pin = pin_daemon().await;
    let mut recipient = Recipient::start(&f, "test:rotate");
    assert!(recipient.eligible(pin.instance(), 1));
    let original = recipient.identity(pin.instance(), None).unwrap();
    recipient.bridge.0.kill().unwrap();
    recipient.bridge.0.wait().unwrap();
    assert!(!recipient.eligible(pin.instance(), 1));
    recipient.bridge = Recipient::load_bridge(&f, &recipient.session, &recipient.callbacks);
    recipient.expect("Continuing authenticated push bridge watch from PID");
    until(5, "rotation did not republish readiness", || {
        recipient.eligible(pin.instance(), 1)
    });
    assert_ne!(recipient.identity(pin.instance(), None).unwrap(), original);

    // No Drop on forced exit. A leftover locator cannot qualify this or a
    // later timed watch, even though the timed watch holds the generic lock.
    recipient.guard.0.kill().unwrap();
    recipient.guard.0.wait().unwrap();
    assert!(!recipient.eligible(pin.instance(), 1));
    recipient.guard = Host(
        command(&f, &recipient.session, &recipient.address)
            .args(["copilot", "watch-bridge", "--for-secs", "10"])
            .stderr(fs::File::create(&recipient.log).unwrap())
            .spawn()
            .unwrap(),
    );
    recipient.expect("10 seconds");
    recipient.assert_exclusive();
    assert!(!recipient.eligible(pin.instance(), 1));
    iso.stop_daemon();
}

impl Recipient<'_> {
    fn member(&self) -> telex::daemon_ipc::MemberStatus {
        let mut status = command(self.fixture, &self.session, &self.address);
        status.arg("status");
        let result = run_with_timeout(status, Duration::from_secs(20));
        result.assert_success("inspect current member");
        let mut report: Value = serde_json::from_str(&result.stdout).unwrap();
        let member: telex::daemon_ipc::MemberStatus =
            serde_json::from_value(report["daemon_members"][0].take()).unwrap();
        assert_eq!(member.session_id, self.session);
        member
    }

    fn expect(&mut self, message: &str) {
        self.expect_count(message, 1);
    }

    fn expect_count(&mut self, message: &str, count: usize) {
        until(65, message, || {
            let text = fs::read_to_string(&self.log).unwrap();
            assert!(self.bridge.0.try_wait().unwrap().is_none());
            assert!(self.guard.0.try_wait().unwrap().is_none(), "{text}");
            text.matches(message).count() >= count
        });
    }

    fn assert_exclusive(&self) {
        let mut other = command(self.fixture, &self.session, &self.address);
        other.args(["copilot", "watch-bridge"]);
        let result = run_with_timeout(other, Duration::from_secs(5));
        assert!(
            result
                .stderr
                .contains("cannot acquire exclusive bridge watch"),
            "{result:?}"
        );
    }

    async fn enqueue(&self, db: &SqliteBackend, nonce: &str) -> i64 {
        db.insert_message(&NewMessage {
            parent_id: None,
            from_addr: Some("test:peer".into()),
            to_addr: self.address.clone(),
            cc: None,
            kind: "note".into(),
            attention: Attention::Interrupt,
            requires_disposition: true,
            subject: Some("guard fixture".into()),
            body: nonce.into(),
            metadata: None,
            sent_at_ms: now_ms(),
        })
        .await
        .unwrap()
        .id
    }

    fn acknowledge(&self, id: i64, nonce: &str) {
        until(45, "no SDK callback", || {
            self.callbacks.exists() && fs::read_to_string(&self.callbacks).unwrap().contains(nonce)
        });
        let mut ack = command(self.fixture, &self.session, &self.address);
        ack.args([
            "ack",
            "--session",
            &self.session,
            "--id",
            &id.to_string(),
            "--recipient",
            &self.address,
        ]);
        let result = run_with_timeout(ack, Duration::from_secs(20));
        result.assert_success("acknowledge callback");
        let receipt: Value = serde_json::from_str(&result.stdout).unwrap();
        assert_eq!(receipt["message_id"], id);
        assert_eq!(receipt["recipient"], self.address);
        assert_eq!(receipt["state"], "acknowledged");
        let db = rusqlite::Connection::open_with_flags(
            &self.fixture.isolation.db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let consumed: bool = db.query_row(
            "SELECT consumed_at_ms IS NOT NULL FROM deliveries WHERE message_id=?1 AND recipient=?2",
            rusqlite::params![id, self.address],
            |row| row.get(0),
        ).unwrap();
        assert!(consumed);
    }

    fn expect_exit(&mut self, adoptions: usize) {
        until(40, "original guard remained running", || {
            self.guard.0.try_wait().unwrap().is_some()
        });
        assert!(self.bridge.0.try_wait().unwrap().is_none());
        let text = fs::read_to_string(&self.log).unwrap();
        assert_eq!(
            text.matches("on successor daemon").count(),
            adoptions,
            "{text}"
        );
        assert!(text.contains("Do not automatically relaunch"), "{text}");
    }
}

#[tokio::test]
async fn original_guards_follow_switch_and_rollback_but_not_a_later_restart() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let mut env = iso.apply_env();
    env.set("USERPROFILE", &f.user_home);
    let mut supervisor = supervisor_command(f);
    supervisor.env("TELEX_LIVENESS_WINDOW_SECS", "15");
    let (_host, _) = start_enrolled_with(f, &bundle, supervisor).await;
    let db = SqliteBackend::open(iso.db_path.to_str().unwrap()).unwrap();
    let mut recipients = [
        Recipient::start(f, "test:left"),
        Recipient::start(f, "test:right"),
    ];
    let mut peer = pin_daemon().await;
    let key = format!("sqlite:{}", iso.db_path.display());
    for recipient in &recipients {
        assert!(recipient.eligible(peer.instance(), 1));
        assert!(!recipient.eligible("other", 1));
        assert!(!recipient.eligible(peer.instance(), 2));
        assert!(
            verify_fixture_guard(peer.instance(), &key, &recipient.session, "test:wrong", 1)
                .is_err()
        );
        assert!(verify_fixture_guard(
            peer.instance(),
            "other",
            &recipient.session,
            &recipient.address,
            1
        )
        .is_err());
        assert!(
            verify_fixture_guard(peer.instance(), &key, "other", &recipient.address, 1).is_err()
        );
    }
    // Exercise ordinary managed polls before any plan exists. Keep the
    // default Windows process stack, including while sharing the selector.
    let selector = fs::File::open(iso.trusted_root().join(".telex-selector.lock")).unwrap();
    fs2::FileExt::try_lock_shared(&selector).unwrap();
    for _ in 0..3 {
        std::thread::sleep(Duration::from_secs(6));
        for recipient in &mut recipients {
            assert!(
                recipient.guard.0.try_wait().unwrap().is_none(),
                "{}",
                fs::read_to_string(&recipient.log).unwrap()
            );
            assert!(recipient.eligible(peer.instance(), 1));
        }
    }
    drop(selector);
    // Park authenticated Current pipes just before CheckPushMember. Compare
    // the bounded check with an unfenced read on the same drained predecessor.
    let member = recipients[0].member();
    let mut delayed = pin_daemon().await;
    let ManagedProbe::Current(pipe) = delayed.probe(&key).await.unwrap() else {
        panic!("expected predecessor before the switch");
    };
    let mut control = delayed.connect(&key).await.unwrap();
    let missed = peer.connect(&key).await.unwrap();
    let cap = telex::daemon::read_cap_file(&pipe.paths.cap_path).unwrap();
    let exit = telex::session_watch::ProcessExitWatch::open(
        cap.server_pid.unwrap(),
        cap.server_start_time.unwrap(),
    )
    .unwrap();
    let selected = iso.current_binary();
    let (mut controller, marker) = switch_barrier(f, "TELEX_TEST_HANDOFF_BEFORE_COMMIT");
    assert!(exit.wait_until(Instant::now()).unwrap());
    assert_eq!(iso.current_binary(), selected);
    let prior = telex::daemon::read_cap_file(&pipe.paths.cap_path).unwrap();
    assert_eq!(prior.instance_id, member.owner_instance_id);
    assert_eq!(prior.server_pid, cap.server_pid);
    assert_eq!(prior.server_start_time, cap.server_start_time);
    assert!(prior.admin_cap == cap.admin_cap);
    let plan: Value = serde_json::from_slice(&fs::read(enrollment_path(iso)).unwrap()).unwrap();
    let operation = plan["pending"]["id"].as_str().unwrap();
    assert_eq!(plan["succession"]["step"]["phase"], "drained");

    // The old instance check alone would send here and finish before the
    // poll deadline. The fenced path must instead wait on selector admission.
    let request = telex::daemon_ipc::Request::CheckPushMember {
        store_key: member.store_key.clone(),
        session_id: member.session_id.clone(),
        address: member.address.clone(),
        owner_instance_id: member.owner_instance_id.clone(),
        lease_epoch: member.lease_epoch,
        proof: prior.admin_cap,
    };
    let poll = Duration::from_secs(3);
    let (unfenced, fenced) = tokio::join!(
        tokio::time::timeout(poll, control.request(&request)),
        tokio::time::timeout(poll, fixture_ordinary_member_check(&delayed, &member, pipe)),
    );
    assert!(unfenced
        .expect("unfenced control did not discriminate")
        .is_err());
    assert!(
        fenced.is_err(),
        "member check did not wait for selector admission"
    );
    assert!(marker.is_file());
    assert!(matches!(
        delayed.probe(&key).await,
        Ok(ManagedProbe::Pending)
    ));
    let mut pending = vec![];
    for recipient in &mut recipients {
        recipient.expect("Bridge watch suspended");
        assert!(!recipient.eligible(peer.instance(), 1));
        recipient.assert_exclusive();
        let nonce = uuid::Uuid::new_v4().to_string();
        pending.push((recipient.enqueue(&db, &nonce).await, nonce));
    }
    fs::remove_file(marker).unwrap();
    until(105, "switch did not settle", || {
        controller.0.try_wait().unwrap().is_some()
    });
    assert!(controller.0.wait().unwrap().success());
    assert!(matches!(
        fixture_ordinary_member_check(&peer, &member, missed).await,
        Err(VerifyError::Retry(_))
    ));
    let settled: Value = serde_json::from_slice(&fs::read(enrollment_path(iso)).unwrap()).unwrap();
    assert_eq!(settled["last_switch"]["id"], operation);
    assert_eq!(settled["last_switch"]["committed"], true);
    let next = verified_successor(delayed.probe(&key).await.unwrap()).await;
    delayed.recheck_successor(&next).await.unwrap();
    for (recipient, (id, nonce)) in recipients.iter_mut().zip(pending) {
        recipient.expect("on successor daemon at lease epoch 2");
        recipient.acknowledge(id, &nonce);
    }
    for epoch in [2, 3] {
        if epoch == 3 {
            telex::daemon::test_support::switch_managed_fixture(&iso.trusted_root(), "before")
                .await
                .unwrap();
        }
        let next = pin_daemon().await;
        for recipient in &mut recipients {
            recipient.expect(&format!("on successor daemon at lease epoch {epoch}"));
            until(5, "no witness after re-pin", || {
                recipient.eligible(next.instance(), epoch)
            });
            assert!(!recipient.eligible(peer.instance(), epoch - 1));
            assert!(!recipient.eligible(next.instance(), epoch - 1));
            let nonce = uuid::Uuid::new_v4().to_string();
            recipient.acknowledge(recipient.enqueue(&db, &nonce).await, &nonce);
        }
        peer = next;
        // Outlast the 30s unanswered grace plus a full poll/timeout cycle.
        // A spent pipe or repeated old-image probes cannot pass just by retrying.
        std::thread::sleep(Duration::from_secs(40));
        for recipient in &mut recipients {
            recipient.assert_exclusive();
            assert!(recipient.guard.0.try_wait().unwrap().is_none());
        }
    }
    let record = enrollment_path(iso);
    let read = || serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap();
    let first = read();
    let member = recipients[0].member();
    let ManagedProbe::Current(pipe) = peer.probe(&key).await.unwrap() else {
        panic!("expected the rollback child");
    };
    isolation::terminate_process(iso.daemon_pid().unwrap());
    until(45, "unrelated restart did not publish", || {
        let state = read();
        state["supervisor"].is_array()
            && state["child"].is_object()
            && state["child"] != first["child"]
    });
    let later = read();
    assert!(matches!(
        fixture_ordinary_member_check(&peer, &member, pipe).await,
        Err(VerifyError::Ended(_))
    ));
    assert_eq!(first["generation"], later["generation"]);
    assert_eq!(first["last_switch"], later["last_switch"]);
    assert_eq!(pin_daemon().await.instance(), later["child"]["instance"]);
    for recipient in &mut recipients {
        recipient.expect_exit(2);
        assert!(!recipient.eligible(peer.instance(), 3));
        assert_eq!(
            fs::read_to_string(&recipient.callbacks)
                .unwrap()
                .lines()
                .count(),
            3
        );
    }
    fixture.stop();
    iso.stop_daemon();
}

#[tokio::test]
async fn dead_guard_refuses_before_planning_or_stopping_the_watcher() {
    use telex::daemon_ipc::{Request, Response};

    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let mut env = iso.apply_env();
    env.set("USERPROFILE", &f.user_home);
    let mut supervisor = supervisor_command(f);
    supervisor.env("TELEX_LIVENESS_WINDOW_SECS", "15");
    let (_host, original) = start_enrolled_with(f, &bundle, supervisor).await;
    let survivor = Recipient::start(f, "test:survivor");
    let mut exiting = Recipient::start(f, "test:exiting");
    let pin = pin_daemon().await;
    let fingerprint = survivor.identity(pin.instance(), None).unwrap();
    assert!(exiting.eligible(pin.instance(), 1));
    let selector = fs::read(iso.layout().current_path).unwrap();
    let record = fs::read(f.record_path()).unwrap();

    exiting.guard.0.kill().unwrap();
    exiting.guard.0.wait().unwrap();
    assert!(!exiting.eligible(pin.instance(), 1));
    let error = telex::daemon::test_support::switch_managed_fixture(&iso.trusted_root(), "after")
        .await
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("recipient lacks a verified unlimited managed guard"),
        "{error:#}"
    );
    let state: Value = serde_json::from_slice(&fs::read(enrollment_path(iso)).unwrap()).unwrap();
    assert!(state["pending"].is_null() && state["last_switch"].is_null());
    assert!(state["succession"].is_null());
    assert_eq!(fs::read(iso.layout().current_path).unwrap(), selector);
    assert_eq!(fs::read(f.record_path()).unwrap(), record);
    let observed = f.management(&["inspect"]);
    let owner = &observed["result"]["value"]["owner"];
    assert_eq!(owner["productionReady"], true);
    for field in ["runtimeId", "registryId", "registryRevision"] {
        assert!(!original[field].is_null());
        assert_eq!(owner[field], original[field]);
    }

    // The guard died, not the binding. Query the same daemon without launching.
    let mut client = pin.connect("managed").await.unwrap();
    let cap = telex::daemon::read_cap_file(&client.paths.cap_path).unwrap();
    let response = client
        .request(&Request::CheckPushMember {
            proof: cap.admin_cap,
            store_key: format!("sqlite:{}", iso.db_path.display()),
            session_id: exiting.session.clone(),
            address: exiting.address.clone(),
            owner_instance_id: pin.instance().into(),
            lease_epoch: 1,
        })
        .await
        .unwrap();
    assert!(matches!(
        response,
        Response::PushMemberChecked { current: true }
    ));
    assert_eq!(
        survivor.identity(pin.instance(), None).unwrap(),
        fingerprint
    );
    fixture.stop();
    iso.stop_daemon();
}

#[tokio::test]
async fn guard_rechecks_aborted_switch_and_ends_on_stop_during_suspension() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let mut env = f.isolation.apply_env();
    env.set("USERPROFILE", &f.user_home);
    let mut supervisor = supervisor_command(f);
    supervisor.env("TELEX_LIVENESS_WINDOW_SECS", "15");
    let (host, _) = start_enrolled_with(f, &bundle, supervisor).await;
    let mut recipient = Recipient::start(f, "test:stop");
    let predecessor = pin_daemon().await;
    let original_guard = recipient.identity(predecessor.instance(), None).unwrap();
    // Do not starve the supervisor's one-time startup credit write.
    let record = enrollment_path(&f.isolation);
    until(30, "startup credit did not settle", || {
        let state: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
        state["starts"] == 0 && state["watcher"]["starts"] == 0
    });
    let transition = telex::platform_fs::try_acquire_owner_private_advisory_lock(
        &record.with_file_name("transition.lock"),
    )
    .unwrap();
    recipient.expect("push member check unanswered");
    let unavailable = recipient
        .identity(predecessor.instance(), None)
        .unwrap_err();
    assert!(
        unavailable.to_string().contains("ready=Reset"),
        "{unavailable}"
    );
    drop(transition);
    assert!(!fs::read_to_string(&recipient.log)
        .unwrap()
        .contains("Bridge watch suspended"));
    until(15, "retry never confirmed the original guard", || {
        recipient.eligible(predecessor.instance(), 1)
    });
    let mut exiting = Recipient::start(f, "test:exit");
    let exiting_id = exiting.identity(predecessor.instance(), None).unwrap();
    let captured = recipient.identity(predecessor.instance(), None).unwrap();
    assert_eq!(captured, original_guard);
    let aborted = pause_switch_at(f, "TELEX_TEST_HANDOFF_BEFORE_DRAIN");
    let planned: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let op = planned["pending"]["id"].as_str().unwrap();
    // Bundle validation may already have blocked ordinary polls before
    // publication. A retry alone is not proof; wait for the exact plan.
    if recipient.eligible(predecessor.instance(), 1) {
        assert_eq!(
            recipient
                .identity(predecessor.instance(), Some(op))
                .unwrap(),
            captured
        );
    }
    recipient.expect("Bridge watch suspended");
    assert!(!recipient.eligible(predecessor.instance(), 1));
    assert_eq!(
        recipient
            .identity(predecessor.instance(), Some(op))
            .unwrap(),
        captured
    );
    assert!(recipient
        .identity(predecessor.instance(), Some("unrelated"))
        .is_err());
    exiting.expect("Bridge watch suspended");
    assert_eq!(
        exiting.identity(predecessor.instance(), Some(op)).unwrap(),
        exiting_id
    );
    exiting.guard.0.kill().unwrap();
    exiting.guard.0.wait().unwrap();
    assert!(exiting.identity(predecessor.instance(), Some(op)).is_err());
    recipient.assert_exclusive();
    drop(aborted);
    await_recovery(f, false);
    recipient.expect("on original daemon at lease epoch 1");
    until(
        5,
        "aborted switch did not restore the guard witness",
        || recipient.eligible(predecessor.instance(), 1),
    );
    assert!(recipient
        .identity(predecessor.instance(), Some(op))
        .is_err());
    assert_eq!(
        recipient.identity(predecessor.instance(), None).unwrap(),
        captured
    );
    let resumed: Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(resumed["supervisor"][0], host.0.id());
    assert_eq!(resumed["child"]["instance"], predecessor.instance());
    request_pinned(
        predecessor.connect("managed").await.unwrap(),
        predecessor.instance(),
    )
    .await;
    // The exit control deliberately left a live member without its guard.
    // Withdraw only that recipient before testing a second planned switch.
    let mut retire = command(f, &exiting.session, &exiting.address);
    retire.args(["station", "stop", "--session", &exiting.session]);
    let stopped = run_with_timeout(retire, Duration::from_secs(20));
    stopped.assert_success("retire the guard-exit control");
    let stopped: Value = serde_json::from_str(&stopped.stdout).unwrap();
    assert_eq!(stopped["detached"], true);
    assert_eq!(stopped["session_id"], exiting.session);
    assert_eq!(stopped["address"], exiting.address);
    let mut status = command(f, &exiting.session, &exiting.address);
    status.arg("status");
    let status = run_with_timeout(status, Duration::from_secs(20));
    status.assert_success("inspect retired guard-exit control");
    let status: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(status["daemon_member_present"], false);
    assert_eq!(
        recipient.identity(predecessor.instance(), None).unwrap(),
        original_guard
    );
    let controller = paused_controller(f, false);
    recipient.expect_count("Bridge watch suspended", 2);
    let mut stop = f.process(&f.isolation.current_binary());
    stop.args(["--json", "service", "stop"]);
    run_with_timeout(stop, Duration::from_secs(20)).assert_success("stop while suspended");
    drop(controller);
    recipient.expect_exit(0);
    assert!(!f.isolation.daemon_running());
}

#[tokio::test]
async fn admitted_but_unconfirmed_child_cannot_pass_the_guard_to_a_replacement() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let marker = iso.root.join("hello");
    let mut supervisor = supervisor_command(f);
    supervisor
        .env("TELEX_LIVENESS_WINDOW_SECS", "15")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "300")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &marker);
    let (mut host, _) = start_enrolled_with(f, &bundle, supervisor).await;
    let mut recipient = Recipient::start(f, "test:unconfirmed");
    let controller = paused_controller(f, true);
    recipient.expect("Bridge watch suspended");
    fs::remove_file(&marker).unwrap();
    drop(controller);
    // The marker only identifies a delay in the first handshake. Use the
    // actual publication, not the marker, to identify the child we interrupt.
    until(45, "no successor handshake", || marker.is_file());
    let record = enrollment_path(iso);
    let read = || serde_json::from_slice::<Value>(&fs::read(&record).unwrap()).unwrap();
    let admitted = read();
    assert_eq!(admitted["succession"]["step"]["phase"], "admitted");
    assert!(admitted["supervisor"].is_null());
    assert!(recipient.guard.0.try_wait().unwrap().is_none());
    let pid = iso.daemon_pid().unwrap();
    assert_eq!(admitted["child"]["pid"], pid);
    isolation::terminate_process(pid);
    until(15, "startup did not fail", || {
        host.0.try_wait().unwrap().is_some()
    });
    assert!(!host.0.wait().unwrap().success());
    let failed = read();
    assert!(failed["succession"].is_null());
    assert!(matches!(
        failed["last_failure"].as_str(),
        Some("startup_timeout" | "startup_unconfirmed")
    ));
    let _replacement = activate_fixture(f);
    await_recovery(f, true);
    let later = read();
    assert_eq!(later["generation"], admitted["generation"]);
    assert_eq!(later["last_switch"], admitted["last_switch"]);
    assert_ne!(later["child"], admitted["child"]);
    assert_eq!(pin_daemon().await.instance(), later["child"]["instance"]);
    recipient.expect_exit(0);
    fixture.stop();
    iso.stop_daemon();
}
