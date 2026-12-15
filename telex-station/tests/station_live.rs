//! Private Telex installation, daemon namespace, store, state and addresses.
//! No workstation profiles, personal addresses or externally selected PG URL.
#[path = "../../tests/support/telex_isolation.rs"]
mod isolation;
#[cfg(windows)]
#[allow(dead_code)]
#[path = "../../tests/fixtures/pg_latency_proxy.rs"]
mod pg_latency_proxy;

use isolation::Isolation;
use std::{path::Path, time::Duration};
use telex::application_client::*;
use telex_station::{
    config::{spec, Config},
    station::{Draft, Station},
};

fn config(f: &Isolation) -> Config {
    Config {
        install_root: f.trusted_root(),
        responsibility: "human-desk".into(),
        addresses: vec!["desk:primary".into(), "desk:copy".into()],
        backend: None,
        database: Some(f.db_path.clone()),
        history_limit: 2,
        notifications: true,
    }
}
async fn agent(config: &Config, address: &str) -> ApplicationClient {
    let c = ApplicationClient::connect_with_daemon(
        ApplicationClientConfig {
            responsibility: ApplicationResponsibility(address.into()),
            backend: config.backend.clone(),
            db_override: config
                .database
                .as_ref()
                .map(|p| p.to_string_lossy().to_string()),
        },
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: config.install_root.clone(),
        },
    )
    .await
    .unwrap();
    assert!(c.attach(&[spec(address)]).await.ready);
    c
}
async fn send(
    c: &ApplicationClient,
    from: &str,
    to: &str,
    cc: Vec<String>,
    subject: &str,
    attention: &str,
    required: bool,
) -> SendResult {
    c.send(SendRequest {
        sender: from.into(),
        to: to.into(),
        cc,
        subject: Some(subject.into()),
        kind: "question".into(),
        attention: attention.into(),
        body: "Synthetic fixture only.".into(),
        metadata: Some(r#"{"opaque":"<b>inert</b>"}"#.into()),
        requires_disposition: required,
        operation_id: OperationId(RuntimeId::fresh().unwrap().0),
        retry_budget: 1,
    })
    .await
    .unwrap()
}
fn draft(s: &Station, id: i64, body: &str, handle: bool) -> Draft {
    let row = s.db.row(id).unwrap();
    Draft {
        id: RuntimeId::fresh().unwrap().0,
        source: Some(id),
        sender: row.key.recipient,
        to: row.from.unwrap(),
        subject: None,
        body: body.into(),
        attention: "next-checkpoint".into(),
        required: true,
        metadata: Some(r#"{"ordinary":true}"#.into()),
        handle,
        follow_up: false,
    }
}

async fn battery(f: &Isolation, config: Config) {
    let dir = f.root.join("projection");
    let a = "desk:primary";
    let b = "desk:copy";
    let pa = "session:impl";
    let pb = "session:review";
    let agent_a = agent(&config, pa).await;
    let agent_b = agent(&config, pb).await;
    let mut s = Station::connect(config.clone(), &dir).await.unwrap();
    assert!(
        s.addresses.values().all(|v| v.member.is_some()),
        "{}",
        serde_json::to_string(&s.addresses).unwrap()
    );
    s.poll(a, true).await.unwrap();
    s.poll(b, true).await.unwrap();
    observer_browsing(&s, &config, &agent_a, pa).await;
    let critical = send(
        &agent_a,
        pa,
        a,
        vec![b.into()],
        "CI is red: Postgres credentials expired",
        "interrupt",
        true,
    )
    .await;
    let admin = rusqlite::Connection::open(dir.join("station.sqlite3")).unwrap();
    admin.execute_batch("CREATE TRIGGER lose_ingest BEFORE INSERT ON feed BEGIN SELECT RAISE(FAIL,'projection unavailable'); END;").unwrap();
    assert!(s.poll(a, false).await.is_err());
    let pending = s
        .client
        .recent_history(a.into(), None, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        pending.delivery.unwrap().consumed_at_ms.is_none(),
        "failed local write must not acknowledge"
    );
    assert!(s.db.decisions().unwrap().is_empty());
    admin.execute_batch("DROP TRIGGER lose_ingest").unwrap();
    let alert = s
        .poll(a, false)
        .await
        .unwrap()
        .expect("eligible after durable ingest");
    assert_eq!(alert.key.message_id, critical.message_id);
    assert_eq!(s.db.claim_notice(true).unwrap().unwrap().row.key, alert.key);
    s.db.notification_result(
        alert.key.delivery_id,
        "Test sink submitted; human visibility unknown",
    )
    .unwrap();
    s.sync(b, false).await.unwrap();
    let cc = s
        .snapshot()
        .unwrap()
        .feed
        .into_iter()
        .find(|r| r.row.key.recipient == b)
        .unwrap();
    assert!(!cc.open && cc.row.role == "cc");
    assert!(
        s.db.claim_notice(true).unwrap().is_none(),
        "history and CC must not create another alert"
    );
    assert!(s
        .disposition(cc.row.key.delivery_id, "handled")
        .await
        .is_err());
    assert!(s.db.row(alert.key.delivery_id).unwrap().open());
    // Informational primary messages must be audible by default even though
    // they are not in Needs me. Resolve redirects only from local preferences.
    use telex_station::projection::alerts::{RuleKey, Sound};
    send(
        &agent_a,
        pa,
        a,
        vec![],
        "Informational arrival",
        "background",
        false,
    )
    .await;
    let info = s
        .poll(a, false)
        .await
        .unwrap()
        .expect("new non-obligation alert");
    let notice = s.db.claim_notice(true).unwrap().unwrap();
    assert_eq!(notice.row.key, info.key);
    assert!(!info.open());
    assert!(notice.rule.popup);
    assert_eq!(notice.rule.sound, Sound::Default);
    s.db.notification_result(info.key.delivery_id, "Synthetic preset submitted")
        .unwrap();
    s.db.save_alert(RuleKey::Kind("question".into()), false, Sound::Sms)
        .unwrap();
    send(&agent_a, pa, a, vec![], "Kind override", "fyi", false).await;
    s.poll(a, false).await.unwrap().expect("live fyi");
    let by_kind = s.db.claim_notice(true).unwrap().unwrap();
    assert_eq!(by_kind.rule.sound, Sound::Sms);
    assert!(!by_kind.rule.popup);
    s.db.remove_alert_override("question".into()).unwrap();
    s.db.set_alerts_enabled(false).unwrap();
    send(&agent_a, pa, a, vec![], "Paused", "interrupt", false).await;
    assert!(s.poll(a, false).await.unwrap().is_none());
    assert!(s.db.claim_notice(true).unwrap().is_none());
    s.db.set_alerts_enabled(true).unwrap();
    assert!(
        s.detach(a).await.is_err(),
        "unresolved work blocks deliberate detach"
    );

    let plain = draft(&s, alert.key.delivery_id, "Investigating", false);
    let plain_op = s.author(plain.clone()).await.unwrap();
    assert!(plain_op.finished, "{}", plain_op.state);
    let answer = agent_a.receive(pa, Some(3000)).await.unwrap().unwrap();
    assert_eq!(answer.parent_id, Some(critical.message_id));
    assert!(answer.requires_disposition);
    agent_a.acknowledge(&answer.ack).await.unwrap();
    assert!(
        s.db.row(alert.key.delivery_id).unwrap().open(),
        "reply and pickup must not handle source"
    );
    s.db.mute(alert.key.delivery_id, true).unwrap();
    let follow = agent_a
        .reply(ReplyRequest {
            operation_id: OperationId("agent-follow-up".into()),
            sender: pa.into(),
            message_id: answer.delivery.message_id,
            cc: vec![],
            kind: "reply".into(),
            subject: None,
            attention: "interrupt".into(),
            requires_disposition: true,
            body: "Still blocked".into(),
            metadata: None,
            retry_budget: 1,
        })
        .await
        .unwrap();
    assert!(
        s.poll(a, false).await.unwrap().is_none(),
        "muted follow-up must not notify"
    );
    assert!(s
        .snapshot()
        .unwrap()
        .feed
        .iter()
        .any(|r| r.row.key.message_id == follow.message_id && r.open && r.muted));

    let other = send(
        &agent_b,
        pb,
        b,
        vec![],
        "Approve the Station receive-loop plan?",
        "next-checkpoint",
        true,
    )
    .await;
    s.poll(b, false).await.unwrap();
    let other_row = s
        .snapshot()
        .unwrap()
        .feed
        .into_iter()
        .find(|r| r.row.key.message_id == other.message_id)
        .unwrap()
        .row;
    let mut new = draft(&s, other_row.key.delivery_id, "New conversation", false);
    new.source = None;
    new.required = false;
    let compose = s.author(new).await.unwrap();
    assert_eq!(compose.receipt.unwrap().sender, b);

    // Fail exactly between durable backend acceptance and locally saving its
    // receipt. Restart has only the staged recovery handle; no fake transport.
    admin.execute_batch("CREATE TRIGGER lose_receipt BEFORE UPDATE ON operations WHEN json_extract(NEW.data,'$.receipt.message_id') IS NOT NULL BEGIN SELECT RAISE(FAIL,'injected receipt persistence failure'); END;").unwrap();
    let ordered = draft(&s, alert.key.delivery_id, "Credential rotated; retry", true);
    assert!(s.author(ordered.clone()).await.is_err());
    assert!(s.db.op(&ordered.id).unwrap().receipt.is_none());
    assert!(s.db.row(alert.key.delivery_id).unwrap().open());
    let received = agent_a.receive(pa, Some(3000)).await.unwrap().unwrap();
    assert_eq!(received.body, ordered.body);
    agent_a.acknowledge(&received.ack).await.unwrap();
    admin.execute_batch("DROP TRIGGER lose_receipt").unwrap();

    let mut collision_config = config.clone();
    collision_config.addresses = vec![a.into(), "desk:elsewhere".into()];
    let contender = Station::connect(collision_config, &f.root.join("collision"))
        .await
        .unwrap();
    assert!(matches!(
        contender.addresses[a].lifecycle,
        Some(AddressLifecycleResult::Failed(
            ApplicationClientError::Collision(_)
        ))
    ));
    assert!(contender.addresses["desk:elsewhere"].member.is_some());
    assert!(
        Station::connect(config.clone(), &dir).await.is_err(),
        "projection lock"
    );
    let old_runtime = s.client.runtime_id().clone();
    for addr in [a, b] {
        s.client.detach(addr).await.unwrap();
    }

    drop(s);
    for _ in 0..4 {
        send(
            &agent_b,
            pb,
            b,
            vec![],
            "Nightly build is green",
            "fyi",
            false,
        )
        .await;
    }
    let mut s = Station::connect(config.clone(), &dir).await.unwrap();
    assert_ne!(s.client.runtime_id(), &old_runtime);
    let completed = s.db.op(&ordered.id).unwrap();
    assert!(
        completed.finished
            && completed.receipt.as_ref().unwrap().message_id == received.delivery.message_id,
        "{}",
        completed.state
    );
    assert_eq!(
        s.db.row(alert.key.delivery_id)
            .unwrap()
            .disposition
            .as_deref(),
        Some("handled")
    );
    assert!(
        agent_a.receive(pa, Some(100)).await.unwrap().is_none(),
        "no duplicate reply"
    );
    assert!(s
        .db
        .row(cc.row.key.delivery_id)
        .unwrap()
        .disposition
        .is_none());
    assert_eq!(
        s.db.decisions()
            .unwrap()
            .iter()
            .filter(|d| d.delivery == alert.key.delivery_id)
            .count(),
        1
    );
    assert!(
        s.snapshot()
            .unwrap()
            .feed
            .iter()
            .any(|r| r.row.key == other_row.key && r.open),
        "unresolved older than recent bound"
    );

    assert!(
        s.poll(b, false).await.unwrap().is_none(),
        "oldest offline arrival, outside recent history, must not pop on restart"
    );
    assert!(s.db.claim_notice(true).unwrap().is_none());
    agent_b.detach(pb).await.unwrap();
    let offline = s
        .author(draft(&s, other_row.key.delivery_id, "Queued answer", false))
        .await
        .unwrap();
    assert_eq!(
        offline.receipt.unwrap().axes.occupied_at_acceptance,
        Some(false)
    );
    assert!(s.db.row(other_row.key.delivery_id).unwrap().open());
    s.disposition(other_row.key.delivery_id, "deferred")
        .await
        .unwrap();
    assert!(s.db.row(other_row.key.delivery_id).unwrap().open());
    s.disposition(other_row.key.delivery_id, "handled")
        .await
        .unwrap();
    let late = s
        .author(draft(&s, other_row.key.delivery_id, "Do not send", true))
        .await
        .unwrap();
    assert!(late.finished && late.receipt.is_none() && late.state.contains("already terminal"));
    let c = agent(&config, pb).await;
    let history = c
        .recent_history(pb.into(), Some(other.thread_id), 5)
        .await
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].message.body, "Queued answer");
    let dispositions = s
        .client
        .disposition_history(&other_row.key, 5)
        .await
        .unwrap();
    assert_eq!(
        dispositions
            .iter()
            .map(|d| d.state.as_str())
            .collect::<Vec<_>>(),
        ["handled", "deferred"]
    );
    assert!(s
        .client
        .disposition_history(&cc.row.key, 5)
        .await
        .unwrap()
        .is_empty());
    s.detach(b).await.unwrap();
    assert!(s.db.is_detached(b).unwrap());
    assert!(
        !s.thread(alert.key.delivery_id).await.unwrap()["operations"]
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn station_live_sqlite() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let f = Isolation::new("station-live");
    let _env = f.apply_env();
    battery(&f, config(&f)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn station_retry_during_background_receive() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let f = Isolation::new("station-retry");
    let _env = f.apply_env();
    let cfg = config(&f);
    let a = "desk:primary";
    let mut s = Station::connect(cfg, &f.root.join("projection"))
        .await
        .unwrap();
    s.poll(a, true).await.unwrap();
    let (ticket, wait) = s.start_receive(a).expect("attended, idle address");
    let live = tokio::spawn(wait);
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Retry attendance while the daemon holds that wait. Station must not
    // issue a second wait for the member: the daemon would end its presence.
    s.attach(a).await.unwrap();
    s.poll(a, true).await.unwrap();
    s.poll(a, false).await.unwrap();
    assert!(s.addresses[a].ready, "{:?}", s.addresses[a].error);
    assert!(s.start_receive(a).is_none(), "old wait still in flight");
    // The superseded wait ends quietly, and receiving resumes.
    assert!(s
        .complete_receive(ticket, live.await.unwrap())
        .await
        .unwrap()
        .is_none());
    assert!(s.addresses[a].ready);
    let (ticket, wait) = s.start_receive(a).expect("re-armed");
    drop((ticket, wait));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn station_reattends_after_daemon_stops() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let f = Isolation::new("station-reattend");
    let _env = f.apply_env();
    let cfg = config(&f);
    let a = "desk:primary";
    let mut s = Station::connect(cfg.clone(), &f.root.join("projection"))
        .await
        .unwrap();
    s.poll(a, true).await.unwrap();
    f.stop_daemon();
    assert!(s.poll(a, true).await.is_err());
    assert!(
        s.addresses[a].auto_retry_at.is_some(),
        "a stopped daemon must schedule an automatic reattach: {:?}",
        s.addresses[a].error
    );
    // No manual Retry: the worker's periodic poll and repair alone restore it.
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while !s.addresses[a].ready {
        assert!(
            std::time::Instant::now() < deadline,
            "{:?}",
            s.addresses[a].error
        );
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = s.poll(a, true).await;
        s.repair().await;
    }
    s.poll(a, true).await.unwrap();
    assert!(s.addresses[a].auto_retry_at.is_none());
    let sender = agent(&cfg, "session:impl").await;
    send(
        &sender,
        "session:impl",
        a,
        vec![],
        "After the daemon came back",
        "interrupt",
        true,
    )
    .await;
    let mut got = None;
    for _ in 0..100 {
        if let Some(row) = s.poll(a, false).await.unwrap() {
            got = Some(row);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        got.expect("delivery after reattach").subject.as_deref(),
        Some("After the daemon came back")
    );
}

async fn observer_browsing(s: &Station, cfg: &Config, sender: &ApplicationClient, from: &str) {
    use telex::application_client::observer::*;
    let dest = "bench:observer_%";
    let copy = "bench:observer_copy";
    let other = agent(cfg, dest).await;
    let cc = agent(cfg, copy).await;
    cc.detach(copy).await.unwrap();
    let mut ids = Vec::new();
    for i in 0..3 {
        ids.push(
            send(
                sender,
                from,
                dest,
                vec![copy.into()],
                &format!("Explorer fixture {i}"),
                "background",
                true,
            )
            .await
            .message_id,
        );
    }
    let personal = serde_json::to_value(s.snapshot().unwrap().feed).unwrap();
    let args = (
        cfg.backend.as_deref(),
        cfg.database.as_ref().and_then(|p| p.to_str()),
    );
    assert!(matches!(
        StoreObserver::connect(args.0, args.1, &LogicalStoreId("wrong-store".into())).await,
        Err(ApplicationClientError::StoreBindingMismatch { .. })
    ));
    let observer = StoreObserver::connect(args.0, args.1, s.client.logical_store_id())
        .await
        .unwrap();
    let q = MessagePage {
        direction: Direction::Older,
        cursor: None,
        address_filter: Some("OBSERVER_%".into()),
        recipient: None,
        thread_id: None,
        limit: 2,
    };
    let newest = observer.messages(q.clone()).await.unwrap();
    assert_eq!(
        newest.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![ids[2], ids[1]]
    );
    let older = observer
        .messages(MessagePage {
            cursor: Some(ids[1]),
            ..q.clone()
        })
        .await
        .unwrap();
    assert_eq!(older.len(), 1);
    assert_eq!(older[0].id, ids[0]);
    let newer = observer
        .messages(MessagePage {
            direction: Direction::Newer,
            cursor: Some(ids[0]),
            recipient: Some(copy.into()),
            address_filter: None,
            ..q
        })
        .await
        .unwrap();
    assert_eq!(
        newer.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![ids[1], ids[2]]
    );
    let directory = observer
        .directory(None, Some("bench:observer_".into()), 1)
        .await
        .unwrap();
    let threads = observer
        .threads(None, Some("OBSERVER_%".into()), 2)
        .await
        .unwrap();
    assert_eq!(
        threads.iter().map(|t| t.thread_id).collect::<Vec<_>>(),
        vec![ids[2], ids[1]],
        "newest activity first"
    );
    assert!(threads
        .iter()
        .all(|t| t.messages == 1 && t.open == 1 && t.root_to.as_deref() == Some(dest)));
    let rest = observer
        .threads(Some(threads[1].last_id), Some("OBSERVER_%".into()), 2)
        .await
        .unwrap();
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].thread_id, ids[0]);
    assert_eq!(rest[0].subject.as_deref(), Some("Explorer fixture 0"));
    assert_eq!(directory[0].address, dest);
    assert_eq!(directory[0].queued, 3);
    let next = observer
        .directory(Some(dest.into()), Some("bench:observer_".into()), 1)
        .await
        .unwrap();
    assert_eq!(next[0].address, copy);
    assert!(!next[0].occupied);
    let detail = observer.detail(ids[1]).await.unwrap();
    assert_eq!(detail.message.thread_id, ids[1]);
    assert!(detail.dispositions.is_empty());
    assert!(detail
        .deliveries
        .iter()
        .any(|d| d.recipient == dest && d.consumed_at_ms.is_none()));
    assert_eq!(
        other
            .recent_history(dest.into(), Some(ids[1]), 1)
            .await
            .unwrap()[0]
            .delivery
            .as_ref()
            .unwrap()
            .consumed_at_ms,
        None
    );
    assert_eq!(
        personal,
        serde_json::to_value(s.snapshot().unwrap().feed).unwrap()
    );
    assert!(!s.addresses.contains_key(dest));
    other.detach(dest).await.unwrap();
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "set STATION_TEST_PG_BIN to a PostgreSQL bin directory; creates a new password-only loopback cluster"]
async fn station_live_disposable_postgres() {
    disposable_pg(Pg::Battery).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "set STATION_TEST_PG_BIN; remote-latency receive on a new loopback-only PG cluster"]
async fn station_remote_postgres_receive() {
    disposable_pg(Pg::RemoteReceive).await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "native GUI latency measurement on a new loopback-only PG cluster"]
async fn station_reply_latency() {
    disposable_pg(Pg::Latency).await;
}

#[cfg(windows)]
#[derive(PartialEq)]
enum Pg {
    Battery,
    Latency,
    RemoteReceive,
}

#[cfg(windows)]
async fn disposable_pg(mode: Pg) {
    use std::{net::TcpListener, path::PathBuf, process::Command};
    use telex::profiles::{BackendProfile, ConfigFile};
    let _guard = isolation::ENV_LOCK.lock().await;
    let bin = PathBuf::from(
        std::env::var_os("STATION_TEST_PG_BIN")
            .expect("explicit disposable PostgreSQL toolchain required"),
    );
    let f = Isolation::new("station-pg");
    let _env = f.apply_env();
    let mut scoped = isolation::EnvRestore::default();
    scoped.unset("TELEX_DB");
    let password = RuntimeId::fresh().unwrap().0;
    scoped.set("STATION_PRIVATE_PG_PASSWORD", &password);
    let pw = f.root.join("init-password");
    std::fs::write(&pw, &password).unwrap();
    let data = f.root.join("pgdata");
    let init = Command::new(bin.join("initdb.exe"))
        .args([
            "-A",
            "scram-sha-256",
            "-U",
            "station_test",
            "--no-locale",
            "-E",
            "UTF8",
            "--pwfile",
        ])
        .arg(&pw)
        .arg("-D")
        .arg(&data)
        .output()
        .unwrap();
    std::fs::remove_file(pw).unwrap();
    assert!(
        init.status.success(),
        "initdb: {}",
        String::from_utf8_lossy(&init.stderr)
    );
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let ctl = bin.join("pg_ctl.exe");
    struct Server(PathBuf, PathBuf);
    impl Drop for Server {
        fn drop(&mut self) {
            let result = Command::new(&self.0)
                .arg("-D")
                .arg(&self.1)
                .args(["stop", "-m", "fast", "-w"])
                .output();
            if !result.is_ok_and(|o| o.status.success()) {
                eprintln!(
                    "Private Postgres did not confirm shutdown: {}",
                    self.1.display()
                );
            }
        }
    }
    let log = f.root.join("postgres.log");
    // On Windows a launched server can inherit a capture pipe from pg_ctl.
    // Wait for pg_ctl itself, not for EOF from every PostgreSQL descendant.
    let status = Command::new(&ctl)
        .arg("-D")
        .arg(&data)
        .args([
            "start",
            "-w",
            "-o",
            &format!("-h 127.0.0.1 -p {port}"),
            "-l",
        ])
        .arg(&log)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(
        status.success(),
        "pg_ctl: {}",
        std::fs::read_to_string(&log).unwrap_or_default()
    );
    let _server = Server(ctl, data);
    let proxy = if mode != Pg::Battery {
        Some(pg_latency_proxy::PgLatencyProxy::start("127.0.0.1".into(), port).await)
    } else {
        None
    };
    let port = proxy.as_ref().map_or(port, |p| p.port);
    let profile = BackendProfile {
        kind: "postgres".into(),
        path: None,
        url: Some(format!(
            "host=127.0.0.1 port={port} user=station_test dbname=postgres sslmode=disable"
        )),
        auth: Some("password".into()),
        password_env: Some("STATION_PRIVATE_PG_PASSWORD".into()),
        password_command: None,
        schema: Some("private_station_test".into()),
        entra_cred: None,
        entra_scope: None,
    };
    f.write_config(&ConfigFile {
        default: None,
        backends: [("fixture".to_string(), profile.clone())]
            .into_iter()
            .collect(),
    });
    let mut cfg = config(&f);
    cfg.database = None;
    cfg.backend = Some("fixture".into());
    if let (Pg::RemoteReceive, Some(proxy)) = (&mode, &proxy) {
        remote_receive(&f, cfg, proxy).await;
    } else if let Some(proxy) = &proxy {
        latency_trial(&f, cfg, proxy).await;
        proxy.set_delay(0);
    } else {
        battery(&f, cfg).await;
        observer_pg_grants(&f, profile, &password).await;
    }
    f.stop_daemon();
}

#[cfg(windows)]
async fn observer_pg_grants(
    f: &Isolation,
    profile: telex::profiles::BackendProfile,
    password: &str,
) {
    use telex::{application_client::observer::*, profiles::*};
    let (config, _) = pg_connect_config(&profile).await.unwrap();
    let (admin, connection) = config.connect(tokio_postgres::NoTls).await.unwrap();
    let driver = tokio::spawn(connection);
    // Both values come from the disposable fixture, never from a live profile.
    assert!(password
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    admin
        .batch_execute(&format!(
            "CREATE USER fixture_reader PASSWORD '{password}';
        GRANT USAGE ON SCHEMA private_station_test TO fixture_reader;
        GRANT SELECT ON ALL TABLES IN SCHEMA private_station_test TO fixture_reader"
        ))
        .await
        .unwrap();
    let store=LogicalStoreId(admin.query_one("SELECT logical_store_id FROM private_station_test.application_store_identity WHERE singleton=1",&[]).await.unwrap().get(0));
    let mut reader = profile.clone();
    reader.url = Some(
        reader
            .url
            .as_ref()
            .unwrap()
            .replace("user=station_test", "user=fixture_reader"),
    );
    f.write_config(&ConfigFile {
        default: None,
        backends: [("fixture".into(), profile), ("reader".into(), reader)]
            .into_iter()
            .collect(),
    });
    let observer = StoreObserver::connect(Some("reader"), None, &store)
        .await
        .unwrap();
    let page = MessagePage {
        direction: Direction::Older,
        cursor: None,
        address_filter: None,
        recipient: None,
        thread_id: None,
        limit: 1,
    };
    assert_eq!(observer.messages(page.clone()).await.unwrap().len(), 1);
    admin
        .batch_execute("REVOKE SELECT ON private_station_test.messages FROM fixture_reader")
        .await
        .unwrap();
    assert!(
        observer.messages(page).await.is_err(),
        "a denied read is not an empty page"
    );
    drop(admin);
    driver.await.unwrap().unwrap();
}

#[cfg(windows)]
async fn remote_receive(f: &Isolation, cfg: Config, proxy: &pg_latency_proxy::PgLatencyProxy) {
    let a = "desk:primary";
    let from = "session:remote";
    let sender = agent(&cfg, from).await;
    let mut s = Station::connect(cfg, &f.root.join("projection"))
        .await
        .unwrap();
    s.poll(a, true).await.unwrap();
    assert!(s.addresses[a].ready);
    // About 30 ms round trip, like a hosted Postgres server.
    proxy.set_delay(15);
    let note = send(
        &sender,
        from,
        a,
        vec![],
        "Background note over a remote link",
        "background",
        false,
    )
    .await;
    // Root cause: the inline probe ends before the daemon finishes its remote
    // candidate fetch, so it never hands over the delivery.
    for _ in 0..3 {
        assert!(s.poll(a, false).await.unwrap().is_none());
    }
    let (ticket, wait) = s.start_receive(a).expect("attended, idle address");
    assert!(s.start_receive(a).is_none(), "one receive per address");
    let row = s
        .complete_receive(ticket, wait.await)
        .await
        .unwrap()
        .expect("default Routine rule alerts on a live arrival");
    assert_eq!(row.key.message_id, note.message_id);
    assert!(s.db.row(row.key.delivery_id).unwrap().consumed);
    assert_eq!(s.db.claim_notice(true).unwrap().unwrap().row.key, row.key);
    let recorded = s
        .client
        .recent_history(a.into(), None, 1)
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(recorded.delivery.unwrap().consumed_at_ms.is_some());
    // The next receive re-arms only after acknowledgment and simply times out.
    let (ticket, wait) = s.start_receive(a).expect("re-armed after ack");
    assert!(s
        .complete_receive(ticket, wait.await)
        .await
        .unwrap()
        .is_none());
    proxy.set_delay(0);
    proxy.assert_running();
}

#[cfg(windows)]
async fn latency_trial(f: &Isolation, mut cfg: Config, proxy: &pg_latency_proxy::PgLatencyProxy) {
    // Same conversations, history cap, auth and RTT for both builds. Set delay
    // only after seeding. No GUI observation reads or changes a live profile.
    cfg.history_limit = 40;
    cfg.notifications = false;
    let pa = "session:bench";
    let c = agent(&cfg, pa).await;
    let dir = f.root.join("projection");
    let mut s = Station::connect(cfg.clone(), &dir).await.unwrap();
    s.poll("desk:primary", true).await.unwrap();
    let mut cases = Vec::new();
    for i in 1..=3 {
        let subject = format!("Latency fixture {i}");
        let m = send(&c, pa, "desk:primary", vec![], &subject, "interrupt", true).await;
        s.poll("desk:primary", false).await.unwrap();
        let id = s
            .snapshot()
            .unwrap()
            .feed
            .into_iter()
            .find(|r| r.row.key.message_id == m.message_id)
            .unwrap()
            .row
            .key
            .delivery_id;
        for _ in 0..6 {
            let op = s.author(draft(&s, id, "Prior reply", false)).await.unwrap();
            assert!(op.finished);
        }
        cases.push(serde_json::json!({"subject":subject,"delivery":id,"message":m.message_id}));
    }
    let started: Vec<_> = cases
        .iter()
        .map(|c| c["message"].as_i64().unwrap())
        .collect();
    for a in &cfg.addresses {
        s.client.detach(a).await.unwrap();
    }
    drop(s);
    let file = dir.join("station.toml");
    std::fs::write(&file,format!("install_root = '{}'\nbackend = 'fixture'\nresponsibility = 'human-desk'\naddresses = ['desk:primary','desk:copy']\nnotifications = false\nhistory_limit = 40\n",cfg.install_root.display())).unwrap();
    let mut cmd = f.command_for(Path::new("node"));
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["tests/desktop.mjs"])
        .env_remove("TELEX_DB")
        .env("TELEX_STATION_CONFIG", file)
        .env(
            "STATION_BENCH_CASES",
            cases
                .iter()
                .map(serde_json::Value::to_string)
                .collect::<Vec<_>>()
                .join("\n"),
        )
        .env("TELEX_STATION_TIMINGS", "1")
        .env("WEBVIEW2_USER_DATA_FOLDER", f.root.join("webview"))
        .env(
            "STATION_TEST_EXE",
            std::env::var_os("STATION_TEST_DESKTOP_EXE")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_telex-station").into()),
        )
        .env("STATION_TEST_TELEX", f.current_binary());
    proxy.set_delay(15);
    let result = tokio::task::spawn_blocking(move || {
        isolation::run_with_timeout(cmd, Duration::from_secs(360))
    })
    .await
    .unwrap();
    println!("{}\n{}", result.stdout, result.stderr);
    result.assert_success("high latency desktop trial");
    proxy.set_delay(0);
    proxy.assert_running();
    for message in started {
        let h = c
            .recent_history(pa.into(), Some(message), 20)
            .await
            .unwrap();
        assert_eq!(
            h.len(),
            7,
            "six prior replies plus exactly one measured reply"
        );
        let m = &h[0].message;
        assert_eq!(m.parent_id, Some(message));
        assert_eq!(m.body, "Measured reply");
        let mut read = f.command();
        read.env_remove("TELEX_DB").args([
            "--backend",
            "fixture",
            "--json",
            "read",
            "--id",
            &message.to_string(),
        ]);
        let result = isolation::run_with_timeout(read, Duration::from_secs(30));
        result.assert_success("read fixture disposition timing");
        let source: serde_json::Value = serde_json::from_str(&result.stdout).unwrap();
        let handled: Vec<_> = source["dispositions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["recipient"] == "desk:primary" && d["state"] == "handled")
            .collect();
        assert_eq!(handled.len(), 1);
        println!(
            "BENCH_RECORD parent={message} reply_created_ms={} handled_ms={}",
            m.created_at_ms, handled[0]["at_ms"]
        );
    }
}

#[test]
#[ignore = "requires a Windows desktop and the built app; launches synthetic private fixture only"]
fn station_desktop_roundtrip() {
    let f = Isolation::new("station-ui");
    let file = f.root.join("station.toml");
    let mut setup = f.command_for(Path::new("pwsh"));
    setup.current_dir(env!("CARGO_MANIFEST_DIR")).env("TELEX_STATION_CONFIG",&file)
        .args(["-NoProfile","-NonInteractive","-Command",r"& .\Initialize-Station.ps1 -Address 'desk:primary','desk:copy' -Database $env:TELEX_DB -NoNotifications"]);
    isolation::run_with_timeout(setup, Duration::from_secs(30))
        .assert_success("first-run configuration");
    let cfg: Config = toml::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
    cfg.validate().unwrap();
    assert!(!cfg.notifications && cfg.addresses.len() == 2);
    let mut cmd = f.command_for(Path::new("node"));
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["tests/desktop.mjs"])
        .env("TELEX_STATION_CONFIG", file)
        .env("WEBVIEW2_USER_DATA_FOLDER", f.root.join("webview"))
        .env(
            "STATION_TEST_EXE",
            std::env::var_os("STATION_TEST_DESKTOP_EXE")
                .unwrap_or_else(|| env!("CARGO_BIN_EXE_telex-station").into()),
        )
        .env("STATION_TEST_TELEX", f.current_binary());
    let result = isolation::run_with_timeout(cmd, Duration::from_secs(180));
    result.assert_success("automated Windows desktop round trip");
    println!("{}", result.stdout);
}
