use super::*;
use serde_json::json;

/// Hang guard, not a latency assertion. Every management command commits a
/// `synchronous=FULL` SQLite transaction, so the elapsed time follows disk
/// flush latency. On hosted Windows runners the five commands plus Shutdown
/// measured p50 0.5 s, p99 3.1 s and max 7.4 s over 3,162 runs, and opening the
/// fresh registry alone reached 14.7 s. CI exceeded the former 10 s bound (#203).
const DURABLE_MANAGEMENT_HANG_GUARD: Duration = Duration::from_secs(60);

struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("watcher-management-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        Self {
            root: std::fs::canonicalize(root).unwrap(),
        }
    }

    fn open(&self) -> (Runtime, LocalManagement) {
        Runtime::open(RuntimeConfig {
            registry: self.root.join("registry.sqlite"),
            daemon: ApplicationDaemonBootstrap::ExactExecutable {
                executable: std::env::current_exe().unwrap(),
            },
            concurrency: 1,
            retention_warning_rows: 10000,
            retention_warning_bytes: 10_000_000,
        })
        .unwrap()
    }

    fn owner(&self) -> (Runtime, LocalManagement) {
        let (runtime, management) = self.open();
        lock(&runtime.registry)
            .unwrap()
            .start_runtime(&runtime.id, now_ms(), |_| true)
            .unwrap();
        (runtime, management)
    }

    fn registration(&self) -> Command {
        Command::Register {
            json: serde_json::to_vec(&json!({
                "schemaVersion":2,"id":"watch","command":["not-executed"],
                "backendProfile":"fixture","sender":"service:required","target":"agent:recipient",
                "intervalSeconds":1,"timeoutSeconds":1
            }))
            .unwrap(),
            working_directory: self.root.clone(),
        }
    }

    async fn register(&self, runtime: &mut Runtime) {
        let result = runtime.manage(self.registration()).await.unwrap();
        assert!(matches!(result, Response::Mutation(result) if result.refusal.is_none()));
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.root);
        // A second panic while unwinding aborts the whole test harness
        // (0xc0000409 on Windows) and discards the original failure.
        if !std::thread::panicking() {
            removed.expect("remove isolated management fixture");
        }
    }
}

async fn health(runtime: &mut Runtime) -> RuntimeHealth {
    match runtime.manage(Command::Health).await.unwrap() {
        Response::Health(health) => health,
        other => panic!("expected runtime health, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn global_health_receiver_can_run_before_the_owner_drains_ready_work() {
    use futures_util::poll;

    let fixture = Fixture::new();
    let (runtime, management) = fixture.open();
    let receiver = async {
        // Queue both requests before the owner runs so it never has to wait for work.
        let status = management.execute(Command::Health);
        let show = management.execute(Command::Show {
            id: "absent".into(),
        });
        tokio::pin!(status, show);
        assert!(poll!(&mut status).is_pending());
        assert!(poll!(&mut show).is_pending());

        assert!(matches!(status.await.unwrap(), Response::Health(_)));
        assert!(
            poll!(&mut show).is_pending(),
            "owner drained the queue before returning control"
        );
        assert!(matches!(show.await.unwrap(), Response::Watch(None)));
        management.execute(Command::Shutdown).await.unwrap();
    };
    // Give the receiver first poll whenever the owner returns control, independent
    // of how Tokio would order separately spawned tasks.
    let ((), result) = tokio::join!(biased; receiver, runtime.run());
    result.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delayed_membership_keeps_management_and_completions_live() {
    use crate::transport;
    let fixture = Fixture::new();
    let (mut runtime, management) = fixture.open();
    let path = fixture.root.join("registry.sqlite");
    let registry = runtime.registry.clone();
    let id = runtime.id.clone();
    let (reached, observed) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    runtime.clients.reconcile_barrier = Some((reached, released));
    let (complete, completed) = oneshot::channel();
    runtime
        .attempts
        .spawn(async move { completed.await.unwrap() });
    let server = tokio::spawn(
        transport::Server::bind(&path, management.clone())
            .unwrap()
            .run(),
    );
    let owner = tokio::spawn(runtime.run());
    observed.await.unwrap();
    tokio::time::timeout(DURABLE_MANAGEMENT_HANG_GUARD, async {
        let result = management.execute(fixture.registration()).await.unwrap();
        assert!(matches!(result, Response::Mutation(result) if result.refusal.is_none()));
        let members = vec![lock(&registry)
            .unwrap()
            .begin_attempt("watch", &id, now_ms())
            .unwrap()];
        assert!(complete
            .send(CompletedObservation {
                members,
                output: Ok(ProcessOutput {
                    stdout: br#"{"schemaVersion":2,"outcome":"terminal","nextState":42}"#.to_vec(),
                    stderr: String::new(),
                    stderr_excerpt: String::new(),
                    exit_code: Some(0),
                    containment: ContainmentIdentity::WindowsJob {
                        name: String::new(),
                        owner_pid: 0,
                        owner_created: 0
                    }
                })
            })
            .is_ok());
        let inspect = transport::execute(&path, Command::Inspect, None)
            .await
            .unwrap();
        assert_eq!(inspect.result.unwrap().value["productionReady"], false);
        let Response::Health(health) = management.execute(Command::Health).await.unwrap() else {
            panic!("expected health");
        };
        assert_eq!(health.registry_revision, 1);
        assert_eq!(health.reconciled_registry_revision, None);
        assert!(!health.production_ready);
        loop {
            let value = management
                .execute(Command::Show { id: "watch".into() })
                .await
                .unwrap();
            if matches!(value, Response::Watch(Some(w)) if w.state == json!(42)) {
                break;
            }
            tokio::task::yield_now().await;
        }
        management
            .execute(Command::Remove { id: "watch".into() })
            .await
            .unwrap();
        resume.send(()).unwrap();
        loop {
            let Response::Health(health) = management.execute(Command::Health).await.unwrap()
            else {
                panic!("expected health");
            };
            if health.production_ready {
                assert_eq!(health.reconciled_registry_revision, Some(2));
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("membership must not stall management or detector completion");
    transport::execute(&path, Command::Shutdown, None)
        .await
        .unwrap();
    server.await.unwrap().unwrap();
    owner.await.unwrap().unwrap();
}

#[tokio::test]
async fn sharing_excludes_divergent_authority_execution_and_cursor() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    fixture.register(&mut runtime).await;
    let mut first = lock(&runtime.registry)
        .unwrap()
        .get("watch")
        .unwrap()
        .unwrap();
    first.logical_store_id = Some("bound".into());
    first.observed_logical_store_id = first.logical_store_id.clone();
    first.registration.as_mut().unwrap().shared_observation = Some(serde_json::from_value(json!({
        "sourceId":"one", "credentialScope":"account", "visibilityScope":"team", "semantics":"v1"
    })).unwrap());
    let mut second = first.clone();
    second.id = "peer".into();
    let registration = second.registration.as_mut().unwrap();
    registration.id = second.id.clone();
    registration.target = "agent:peer".into();
    registration
        .shared_observation
        .as_mut()
        .unwrap()
        .event_kinds = vec!["review".into()];
    assert!(can_share(&first, &second));
    let peer = serde_json::to_value(&second).unwrap();
    for (path, value) in [
        ("/logicalStoreId", json!("other")),
        ("/state", json!({"cursor":1})),
        ("/registration/backendProfile", json!("other")),
        ("/registration/sender", json!("service:other")),
        ("/registration/command", json!(["other"])),
        (
            "/registration/workingDirectory",
            json!(fixture.root.join("other")),
        ),
        ("/registration/environmentAllowlist", json!(["TOKEN"])),
        ("/registration/parameters", json!({"project":1})),
        ("/registration/intervalSeconds", json!(2)),
        ("/registration/timeoutSeconds", json!(2)),
        ("/registration/sharedObservation/sourceId", json!("two")),
        ("/registration/sharedObservation/semantics", json!("v2")),
        (
            "/registration/sharedObservation/credentialScope",
            json!("other"),
        ),
        (
            "/registration/sharedObservation/visibilityScope",
            json!("other"),
        ),
    ] {
        let mut changed = peer.clone();
        *changed.pointer_mut(path).unwrap() = value;
        let changed = serde_json::from_value(changed).unwrap();
        assert!(!can_share(&first, &changed), "{path}");
    }
    for scope in [
        None,
        Some("dynamic"),
        Some("unknown"),
        Some("recipient-dependent"),
    ] {
        let mut ambiguous = first.clone();
        ambiguous
            .registration
            .as_mut()
            .unwrap()
            .shared_observation
            .as_mut()
            .unwrap()
            .credential_scope = scope.map(str::to_owned);
        assert!(!can_share(&ambiguous, &ambiguous));
    }
    first.state = json!(-0.0);
    second.state = json!(0.0);
    assert!(
        !can_share(&first, &second),
        "signed zero changes the wire value"
    );
    first.registration.as_mut().unwrap().shared_observation = None;
    assert!(!can_share(&first, &first));
}

#[tokio::test]
async fn inspection_observes_the_new_revision_without_persisting_a_health_refresh() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    fixture.register(&mut runtime).await;
    let Response::Owner(snapshot) = runtime.manage(Command::Inspect).await.unwrap() else {
        panic!("expected an owner snapshot");
    };
    let snapshot = serde_json::to_value(snapshot).unwrap();
    assert_eq!(snapshot["registryRevision"], 1);
    assert_eq!(snapshot["productionReady"], false);
    assert_eq!(snapshot["activeWatches"], json!(["watch"]));
    let saved = lock(&runtime.registry)
        .unwrap()
        .runtime(&runtime.id)
        .unwrap()
        .unwrap();
    assert_eq!(saved.registry_revision, 0);
    assert!(saved.diagnostics.is_empty());
}

#[tokio::test]
async fn routine_refresh_keeps_inspection_live_and_handoff_drains_until_rechecked() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    runtime.installation = Some("fixture".into());
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    let target = telex::watcher_installation::HandoffTarget {
        installation: "fixture".into(),
        registry_id: lock(&runtime.registry).unwrap().responsibility.clone(),
        registry_revision: 0,
        runtime_id: runtime.id.clone(),
        build_id: telex::install::BUILD_ID.into(),
    };
    let (reached, observed) = oneshot::channel();
    let (resume, released) = oneshot::channel();
    runtime.clients.reconcile_barrier = Some((reached, released));
    runtime.schedule(true).unwrap();
    observed.await.unwrap();
    let Response::Owner(owner) = runtime.manage(Command::Inspect).await.unwrap() else {
        panic!("expected owner")
    };
    assert_eq!(owner.state(now_ms()), "healthy");
    assert!(matches!(
        runtime
            .manage(Command::Handoff(target.clone()))
            .await
            .unwrap(),
        Response::Draining { in_flight: 1 }
    ));
    runtime.refreshing_since = Some(tokio::time::Instant::now() - crate::client::CLIENT_TIMEOUT);
    runtime.schedule(true).unwrap();
    assert!(!health(&mut runtime).await.production_ready);
    assert!(matches!(
        runtime
            .manage(Command::Handoff(target.clone()))
            .await
            .unwrap(),
        Response::Draining { in_flight: 1 }
    ));
    resume.send(()).unwrap();
    let (clients, revision, watches) = runtime.membership.join_next().await.unwrap().unwrap();
    runtime.clients = clients;
    runtime.apply_membership(revision, watches).unwrap();
    assert!(matches!(
        runtime.manage(Command::Handoff(target)).await.unwrap(),
        Response::Stopping
    ));
}

#[cfg(all(
    feature = "sqlite",
    any(windows, target_os = "linux", target_os = "macos")
))]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_watcher_progress_between_superseded_membership_checks() {
    use crate::isolation;
    let _lock = isolation::ENV_LOCK.lock().await;
    let iso = isolation::Isolation::with_live_leases("wr-churn");
    let _restore = iso.apply_env();
    let profile = telex::profiles::implicit_sqlite(Some(iso.db_path.to_str().unwrap()));
    iso.write_config(&telex::profiles::ConfigFile {
        default: None,
        backends: BTreeMap::from([("fixture".into(), profile)]),
    });
    let (mut runtime, _management) = Runtime::open(RuntimeConfig::installed(
        iso.root.join("registry.sqlite"),
        iso.trusted_root(),
    ))
    .unwrap();
    lock(&runtime.registry)
        .unwrap()
        .start_runtime(&runtime.id, now_ms(), |_| true)
        .unwrap();
    let detector = isolation::branch_binary()
        .with_file_name(format!("fake_detector{}", std::env::consts::EXE_SUFFIX));
    let input = iso.root.join("detector.json");
    std::fs::write(
        &input,
        r#"{"stdout":"{\"schemaVersion\":2,\"outcome\":\"terminal\"}"}"#,
    )
    .unwrap();
    for id in ["first", "second", "third"] {
        let result = runtime.manage(Command::Register {
            json: serde_json::to_vec(&json!({
                "schemaVersion":2,"id":id,"command":[detector,input],
                "backendProfile":"fixture","sender":"service:required","target":"agent:recipient",
                "intervalSeconds":1,"timeoutSeconds":30
            })).unwrap(),
            working_directory: iso.root.clone()
        }).await.unwrap();
        assert!(matches!(result, Response::Mutation(m) if m.refusal.is_none()));
        if id != "first" {
            let (clients, revision, watches) =
                runtime.membership.join_next().await.unwrap().unwrap();
            runtime.clients = clients;
            runtime.apply_membership(revision, watches).unwrap();
            assert!(!health(&mut runtime).await.production_ready);
        }
        runtime.schedule(false).unwrap();
        assert_eq!(runtime.membership.len(), 1);
        assert!(lock(&runtime.registry)
            .unwrap()
            .get(id)
            .unwrap()
            .unwrap()
            .logical_store_id
            .is_none());
        if id != "first" {
            assert_eq!(runtime.attempts.len(), 1, "only the covered watch can run");
            let completed = runtime.attempts.join_next().await.unwrap().unwrap();
            assert!(completed.output.is_ok(), "{:?}", completed.output);
            runtime.complete_observation(completed).unwrap();
        }
    }
    let (mut clients, _, _) = runtime.membership.join_next().await.unwrap().unwrap();
    assert!(clients.shutdown().await.iter().all(|outcome| outcome.ready));
}

#[cfg(all(
    feature = "sqlite",
    any(windows, target_os = "linux", target_os = "macos")
))]
mod membership_admission {
    use super::*;
    use crate::isolation;

    async fn hold_check(runtime: &mut Runtime) -> oneshot::Sender<()> {
        let (reached, observed) = oneshot::channel();
        let (resume, released) = oneshot::channel();
        runtime.clients.reconcile_barrier = Some((reached, released));
        runtime.clients.barrier_profile = Some("other".into());
        runtime.schedule(true).unwrap();
        tokio::time::timeout(DURABLE_MANAGEMENT_HANG_GUARD, observed)
            .await
            .unwrap()
            .unwrap();
        resume
    }

    async fn finish_check(runtime: &mut Runtime) {
        let (clients, revision, watches) = runtime.membership.join_next().await.unwrap().unwrap();
        runtime.clients = clients;
        runtime.apply_membership(revision, watches).unwrap();
    }

    async fn prepare(runtime: &Runtime, now: i64) -> (Attempt, Operation) {
        let (watch, attempt) = lock(&runtime.registry)
            .unwrap()
            .begin_attempt("source", &runtime.id, now)
            .unwrap();
        let result = protocol_v2::parse_result(
            br#"{"schemaVersion":2,"outcome":"event","event":{"kind":"fixture.changed","subject":"Change","body":"Observed"}}"#,
        )
        .unwrap();
        let operation = crate::staging::prepare(
            &runtime.clients.get("local").unwrap(),
            &watch,
            &attempt,
            EventProposal {
                event: result.event.unwrap(),
                next_state: json!(watch.last_committed_event_sequence + 1),
                terminal: false,
            },
            now,
        )
        .await
        .unwrap();
        (attempt, operation)
    }

    async fn accepted(runtime: &mut Runtime, op: &Operation) {
        assert_eq!(runtime.recoveries.len(), 1);
        {
            let registry = lock(&runtime.registry).unwrap();
            let intent = registry.operation(&op.operation_id).unwrap().unwrap();
            assert_eq!(intent.status, OperationStatus::QueryRequired);
            assert_eq!(intent.send_budget.used, 1);
            assert_eq!(
                registry.get("source").unwrap().unwrap().state,
                op.prior_state
            );
        }
        let result = runtime.recoveries.join_next().await.unwrap().unwrap();
        runtime.finish_recovery(result).unwrap();
        let registry = lock(&runtime.registry).unwrap();
        let watch = registry.get("source").unwrap().unwrap();
        assert_eq!(watch.state, op.proposed_state);
        assert_eq!(watch.last_committed_event_sequence, op.event_sequence);
        assert!(watch.pending_operation_id.is_none());
        let event = registry.operation(&op.operation_id).unwrap().unwrap();
        assert_eq!(event.status, OperationStatus::Accepted);
        assert_eq!(event.recovery, op.recovery);
        assert_eq!(event.send_budget.deadline_ms, op.send_budget.deadline_ms);
        assert_eq!(event.reconciliation_budget.used, 0);
        assert_eq!(
            registry
                .receipt_evidence(&op.operation_id, 10)
                .unwrap()
                .len(),
            1
        );
    }

    async fn ready(
        iso: &isolation::Isolation,
    ) -> (Runtime, LocalManagement, Arc<dyn telex::backend::Backend>) {
        let local = telex::profiles::implicit_sqlite(Some(iso.db_path.to_str().unwrap()));
        let other =
            telex::profiles::implicit_sqlite(Some(iso.root.join("other.db").to_str().unwrap()));
        iso.write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([("local".into(), local.clone()), ("other".into(), other)]),
        });
        let store = telex::profiles::build(&local, None).await.unwrap();
        store.init_schema().await.unwrap();
        let (mut runtime, management) = Runtime::open(RuntimeConfig::installed(
            iso.root.join("registry.sqlite"),
            iso.trusted_root(),
        ))
        .unwrap();
        {
            let mut registry = lock(&runtime.registry).unwrap();
            registry
                .start_runtime(&runtime.id, now_ms(), |_| true)
                .unwrap();
            for (id, profile) in [("source", "local"), ("unrelated", "other")] {
                let registration = protocol_v2::parse_registration(
                    &serde_json::to_vec(&json!({
                        "schemaVersion":2,"id":id,"command":["unused"],"initialState":0,
                        "backendProfile":profile,"sender":format!("service:{id}"),
                        "target":"agent:recipient","intervalSeconds":30,"timeoutSeconds":5
                    }))
                    .unwrap(),
                    &iso.root,
                )
                .unwrap();
                registry.register(registration, now_ms()).unwrap();
            }
            registry
                .change("unrelated", Change::Pause, now_ms())
                .unwrap();
        }
        runtime.schedule(false).unwrap();
        finish_check(&mut runtime).await;
        assert!(health(&mut runtime).await.production_ready);
        (runtime, management, store)
    }

    fn assert_not_admitted(runtime: &Runtime, iso: &isolation::Isolation, op: &Operation) {
        assert!(runtime.recoveries.is_empty());
        assert!(!runtime.recovering.contains(&op.watch_id));
        let registry = lock(&runtime.registry).unwrap();
        let pending = registry.operation(&op.operation_id).unwrap().unwrap();
        assert_eq!(pending.status, OperationStatus::Staged);
        assert_eq!(
            (pending.send_budget.used, pending.reconciliation_budget.used),
            (0, 0)
        );
        assert_eq!(
            registry.get(&op.watch_id).unwrap().unwrap().state,
            op.prior_state
        );
        let audit = rusqlite::Connection::open_with_flags(
            iso.root.join("registry.sqlite"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let intents: u64 = audit
            .query_row(
                "SELECT COUNT(*) FROM watcher_v2_audits
                 WHERE action IN ('send-intent','query-intent')
                   AND json_extract(data,'$.operationId')=?1",
                [&op.operation_id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(intents, 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_watcher_superseded_check_leaves_admission_to_changed_revision_tick() {
        let _lock = isolation::ENV_LOCK.lock().await;
        let iso = isolation::Isolation::with_live_leases("wr-stale");
        let _restore = iso.apply_env();
        let (mut runtime, _management, _store) = ready(&iso).await;
        let (attempt, op) = prepare(&runtime, now_ms()).await;
        let resume = hold_check(&mut runtime).await;
        runtime
            .finish_preparation(vec![(attempt, Ok(op.clone()))])
            .unwrap();
        let result = runtime.mutate("unrelated", Change::Remove).unwrap();
        assert!(matches!(result, Response::Mutation(m) if m.refusal.is_none()));
        resume.send(()).unwrap();
        finish_check(&mut runtime).await;
        assert!(runtime.clients.health["local"].ready);
        assert_ne!(
            runtime.reconciled_registry_revision,
            Some(lock(&runtime.registry).unwrap().revision().unwrap())
        );
        assert_not_admitted(&runtime, &iso, &op);

        runtime.schedule(true).unwrap();
        assert!(runtime.membership.is_empty());
        accepted(&mut runtime, &op).await;
        assert!(runtime
            .clients
            .shutdown()
            .await
            .iter()
            .all(|outcome| outcome.ready));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_watcher_stopping_owner_cannot_admit_after_current_check() {
        let _lock = isolation::ENV_LOCK.lock().await;
        let iso = isolation::Isolation::with_live_leases("wr-stop");
        let _restore = iso.apply_env();
        let (mut runtime, _management, _store) = ready(&iso).await;
        let (attempt, op) = prepare(&runtime, now_ms()).await;
        let resume = hold_check(&mut runtime).await;
        runtime
            .finish_preparation(vec![(attempt, Ok(op.clone()))])
            .unwrap();
        assert!(matches!(
            runtime.manage(Command::Shutdown).await.unwrap(),
            Response::Stopping
        ));
        resume.send(()).unwrap();
        finish_check(&mut runtime).await;
        assert!(runtime.clients.health["local"].ready);
        assert_eq!(
            runtime.reconciled_registry_revision,
            Some(lock(&runtime.registry).unwrap().revision().unwrap())
        );
        assert_not_admitted(&runtime, &iso, &op);
        assert!(runtime
            .clients
            .shutdown()
            .await
            .iter()
            .all(|outcome| outcome.ready));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn sqlite_watcher_staged_admission_at_membership_boundary() {
        let _lock = isolation::ENV_LOCK.lock().await;
        let iso = isolation::Isolation::with_live_leases("wr-admit");
        let _restore = iso.apply_env();
        let (mut runtime, _management, store) = ready(&iso).await;

        // The source has finished its check, but a different store is still checking.
        let (attempt, op) = prepare(&runtime, now_ms()).await;
        let resume = hold_check(&mut runtime).await;
        runtime
            .finish_preparation(vec![(attempt, Ok(op.clone()))])
            .unwrap();
        runtime.refreshing_since =
            Some(tokio::time::Instant::now() - crate::client::CLIENT_TIMEOUT);
        runtime.schedule(true).unwrap();
        let stale = health(&mut runtime).await;
        assert_eq!(stale.reconciled_registry_revision, None);
        let local = stale
            .senders
            .iter()
            .find(|s| s.backend_profile == "local")
            .unwrap();
        assert!(!local.ready && local.membership[0].sender_ready);
        assert_not_admitted(&runtime, &iso, &op);
        resume.send(()).unwrap();
        finish_check(&mut runtime).await;
        assert!(runtime.clients.health["local"].ready);

        // Even if the next tick is already due for another refresh, the completed
        // check must have given the staged operation a turn before that tick.
        runtime.schedule(true).unwrap();
        assert!(
            runtime.membership.is_empty(),
            "refresh overtook a ready send"
        );
        accepted(&mut runtime, &op).await;
        runtime.schedule(true).unwrap();
        finish_check(&mut runtime).await;
        assert!(runtime.recoveries.is_empty());

        // Lose the actual sender lease at renewal commit, after lifecycle validation.
        let (attempt, second) = prepare(&runtime, now_ms()).await;
        let db = rusqlite::Connection::open(&iso.db_path).unwrap();
        db.execute_batch(
            "CREATE TRIGGER lose_source AFTER UPDATE OF heartbeat_at_ms ON leases
             WHEN NEW.address='service:source' AND NEW.owner_instance_id IS NOT NULL
             BEGIN
                UPDATE leases SET owner_instance_id=NULL, daemon_fence_token=daemon_fence_token+1
                WHERE address=NEW.address AND lease_epoch=NEW.lease_epoch
                  AND owner_instance_id=NEW.owner_instance_id;
             END;",
        )
        .unwrap();
        runtime.schedule(true).unwrap();
        runtime
            .finish_preparation(vec![(attempt, Ok(second.clone()))])
            .unwrap();
        finish_check(&mut runtime).await;
        assert!(!runtime.clients.health["local"].ready);
        assert!(runtime.clients.health["other"].ready);
        runtime.schedule(false).unwrap();
        assert_not_admitted(&runtime, &iso, &second);
        db.execute_batch("DROP TRIGGER lose_source").unwrap();
        runtime.schedule(true).unwrap();
        finish_check(&mut runtime).await;
        accepted(&mut runtime, &second).await;

        // A prepared result can itself be older than both deadlines when the owner
        // next runs. Even a ready profile must not renew or charge those budgets.
        let (attempt, expired) = prepare(&runtime, now_ms() - 300_000).await;
        runtime.schedule(true).unwrap();
        runtime
            .finish_preparation(vec![(attempt, Ok(expired.clone()))])
            .unwrap();
        finish_check(&mut runtime).await;
        assert_not_admitted(&runtime, &iso, &expired);
        {
            let mut registry = lock(&runtime.registry).unwrap();
            let pending = registry.operation(&expired.operation_id).unwrap().unwrap();
            let watch = registry.get("source").unwrap().unwrap();
            assert_eq!(
                watch.blocked_reason,
                Some(BlockedReason::SendRetryExhausted)
            );
            assert!(pending.last_evidence.is_none());
            let grant = registry
                .change(
                    "source",
                    Change::GrantSendRetry {
                        attempts: 1,
                        seconds: 30,
                    },
                    now_ms(),
                )
                .unwrap();
            assert_eq!(grant.refusal, Some(Refusal::WrongRecoveryProof));
        }
        let messages = store
            .export(Some("agent:recipient"), None, 0)
            .await
            .unwrap();
        assert_eq!(messages.len(), 2);
        for event in [op, second] {
            assert_eq!(
                messages
                    .iter()
                    .filter(|message| message.metadata == event.envelope.metadata)
                    .count(),
                1
            );
        }
        assert!(runtime
            .clients
            .shutdown()
            .await
            .iter()
            .all(|outcome| outcome.ready));
    }
}

#[tokio::test]
async fn handoff_does_not_cancel_an_attempt_or_permanently_pause_an_abandoned_owner() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    runtime.installation = Some("fixture".into());
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    let target = telex::watcher_installation::HandoffTarget {
        installation: "fixture".into(),
        registry_id: lock(&runtime.registry).unwrap().responsibility.clone(),
        registry_revision: 0,
        runtime_id: runtime.id.clone(),
        build_id: telex::install::BUILD_ID.into(),
    };
    runtime.attempts.spawn(std::future::pending());
    tokio::time::pause();
    let response = runtime.manage(Command::Handoff(target)).await.unwrap();
    assert!(matches!(response, Response::Draining { in_flight: 1 }));
    assert!(!runtime.stopping);
    runtime.schedule(false).unwrap();
    assert!(runtime.quiesce_until.is_some());
    tokio::time::advance(Duration::from_secs(3)).await;
    runtime.schedule(false).unwrap();
    assert!(runtime.quiesce_until.is_none());
    assert_eq!(runtime.attempts.len(), 1);
}

#[tokio::test]
async fn shutdown_retains_stderr_captured_by_a_drained_attempt() {
    for failed_process in [false, true] {
        let fixture = Fixture::new();
        let (mut runtime, management) = fixture.open();
        fixture.register(&mut runtime).await;
        let registry = runtime.registry.clone();
        let runtime_id = runtime.id.clone();
        let (completion, completed) = oneshot::channel();
        runtime
            .attempts
            .spawn(async move { completed.await.unwrap() });
        let owner = tokio::spawn(runtime.run());
        management.execute(Command::Health).await.unwrap();
        let (watch, attempt) = lock(&registry)
            .unwrap()
            .begin_attempt("watch", &runtime_id, now_ms())
            .unwrap();
        let attempt_id = attempt.id.clone();
        // Shutdown must reach its drain before the captured completion is released.
        management.execute(Command::Shutdown).await.unwrap();
        let excerpt = "captured before shutdown [REDACTED]";
        let output = if failed_process {
            Err(process::ProcessFailure {
                kind: process::ProcessFailureKind::NonzeroExit,
                message: "detector exited".into(),
                stderr_excerpt: Some(excerpt.into()),
                containment: None,
            })
        } else {
            Ok(process::ProcessOutput {
                stdout: Vec::new(),
                stderr: excerpt.into(),
                stderr_excerpt: excerpt.into(),
                exit_code: Some(0),
                containment: process::ContainmentIdentity::WindowsJob {
                    name: "unlaunched-test-identity".into(),
                    owner_pid: 0,
                    owner_created: 0,
                },
            })
        };
        assert!(completion
            .send(CompletedObservation {
                members: vec![(watch, attempt)],
                output
            })
            .is_ok());
        tokio::time::timeout(DURABLE_MANAGEMENT_HANG_GUARD, owner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let registry = lock(&registry).unwrap();
        let attempts = registry.attempts("watch", 10).unwrap();
        assert_eq!(attempts[0].id, attempt_id);
        assert_eq!(attempts[0].outcome, AttemptOutcome::Failed);
        assert_eq!(
            attempts[0].diagnostic_category,
            Some(DiagnosticCategory::RuntimeInterrupted)
        );
        assert_eq!(attempts[0].stderr_excerpt.as_deref(), Some(excerpt));
        let failure = registry
            .get("watch")
            .unwrap()
            .unwrap()
            .latest_failure
            .unwrap();
        assert_eq!(failure.attempt_id, attempt_id);
        assert_eq!(
            failure.diagnostic_category,
            DiagnosticCategory::RuntimeInterrupted
        );
        assert_eq!(failure.stderr_excerpt.as_deref(), Some(excerpt));
    }
}

#[test]
fn fixture_cleanup_failure_while_unwinding_preserves_the_original_panic() {
    let unwound = std::panic::catch_unwind(|| {
        let fixture = Fixture::new();
        std::fs::remove_dir_all(&fixture.root).unwrap();
        panic!("original test failure");
    })
    .unwrap_err();
    assert_eq!(
        unwound.downcast_ref::<&str>(),
        Some(&"original test failure")
    );
}

#[tokio::test]
async fn startup_health_waits_for_the_first_membership_reconciliation() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    let initial = health(&mut runtime).await;
    assert!(!initial.production_ready);
    assert_eq!(initial.reconciled_registry_revision, None);
    assert!(initial
        .diagnostics
        .contains(&RuntimeDiagnostic::MembershipReconciliationPending));
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    assert!(health(&mut runtime).await.production_ready);
}

#[tokio::test]
async fn tick_retention_warning_tracks_audit_only_writes_and_external_deletion() {
    let fixture = Fixture::new();
    let path = fixture.root.join("registry.sqlite");
    let mut config = RuntimeConfig::installed(path.clone(), fixture.root.clone());
    config.retention_warning_rows = 2;
    let (mut runtime, _management) = Runtime::open(config).unwrap();
    lock(&runtime.registry)
        .unwrap()
        .start_runtime(&runtime.id, now_ms(), |_| true)
        .unwrap();
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    let tick = |runtime: &Runtime| {
        let expected = lock(&runtime.registry).unwrap().retention(None).unwrap();
        runtime
            .refresh_health(HealthRefresh::SchedulerTick)
            .unwrap();
        let saved = lock(&runtime.registry)
            .unwrap()
            .runtime(&runtime.id)
            .unwrap()
            .unwrap();
        assert_eq!(
            (saved.retention.rows, saved.retention.bytes),
            (expected.rows, expected.bytes)
        );
        assert_eq!(saved.registry_revision, 0);
        assert_eq!(saved.retention.warning, expected.warning);
        assert!(saved.production_ready);
        assert!(saved.diagnostics.is_empty());
        saved
    };
    assert!(!tick(&runtime).retention.warning);
    lock(&runtime.registry)
        .unwrap()
        .change("missing", Change::Pause, now_ms())
        .unwrap();
    let warned = tick(&runtime);
    assert!(warned.retention.warning);
    assert_eq!(warned.retention.rows, warned.retention.warning_rows);
    assert!(warned.retention.bytes < warned.retention.warning_bytes);
    assert_ne!(tick(&runtime).retention.bytes, warned.retention.bytes);
    rusqlite::Connection::open(path)
        .unwrap()
        .execute("DELETE FROM watcher_v2_audits", [])
        .unwrap();
    assert!(!tick(&runtime).retention.warning);
    assert!(health(&mut runtime).await.production_ready);
}

#[tokio::test]
async fn byte_warning_is_advisory_but_deferred_maintenance_still_degrades_the_owner() {
    let fixture = Fixture::new();
    let mut config =
        RuntimeConfig::installed(fixture.root.join("registry.sqlite"), fixture.root.clone());
    config.retention_warning_bytes = 1;
    let (mut runtime, _management) = Runtime::open(config).unwrap();
    let now = now_ms();
    {
        let mut registry = lock(&runtime.registry).unwrap();
        let mut previous = registry.start_runtime(&runtime.id, now, |_| true).unwrap();
        previous.reconciled_registry_revision = Some(0);
        previous.retention = registry.retention(None).unwrap();
        previous
            .diagnostics
            .push(RuntimeDiagnostic::RetentionWarning);
        registry.save_runtime(&previous).unwrap();
    }
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    for deferred in [false, true] {
        runtime.maintenance_deferred = deferred;
        let observed = health(&mut runtime).await;
        assert!(observed.retention.rows < observed.retention.warning_rows);
        assert!(observed.retention.bytes >= observed.retention.warning_bytes);
        assert!(observed.retention.warning);
        assert_eq!(observed.production_ready, !deferred);
        let Response::Owner(owner) = runtime.manage(Command::Inspect).await.unwrap() else {
            panic!("expected owner snapshot");
        };
        if deferred {
            assert_eq!(
                observed.diagnostics,
                [RuntimeDiagnostic::MaintenanceDeferred]
            );
            assert_eq!(owner.state(now), "degraded");
        } else {
            assert!(observed.diagnostics.is_empty());
            assert_eq!(owner.state(now), "healthy");
        }
    }
}

#[tokio::test]
async fn registration_before_the_next_tick_invalidates_previously_ready_health() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    runtime.reconciled_registry_revision = Some(0);
    runtime.clients.reconciliation_needed = false;
    assert!(health(&mut runtime).await.production_ready);
    fixture.register(&mut runtime).await;
    let registered = health(&mut runtime).await;
    assert!(!registered.production_ready);
    assert_eq!(registered.registry_revision, 1);
    assert_eq!(registered.reconciled_registry_revision, Some(0));
    assert!(registered
        .diagnostics
        .contains(&RuntimeDiagnostic::MembershipReconciliationPending));
    assert!(registered
        .diagnostics
        .contains(&RuntimeDiagnostic::SenderUnready));
    assert_eq!(registered.senders.len(), 1);
    assert_eq!(registered.senders[0].backend_profile, "fixture");
    assert_eq!(registered.senders[0].required_senders, ["service:required"]);
    assert!(!registered.senders[0].ready);
    assert_eq!(registered.senders[0].logical_store_id, None);
}

#[tokio::test]
async fn a_matching_revision_alone_does_not_prove_required_sender_or_store_readiness() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    fixture.register(&mut runtime).await;
    runtime.reconciled_registry_revision = Some(1);
    runtime.clients.reconciliation_needed = false;
    let observed = health(&mut runtime).await;
    assert!(!observed.production_ready);
    assert!(observed
        .diagnostics
        .contains(&RuntimeDiagnostic::SenderUnready));
    assert!(!observed.senders[0].ready);
}

#[tokio::test]
async fn management_resume_recovers_only_after_original_store_verification() {
    let fixture = Fixture::new();
    let (mut runtime, _management) = fixture.owner();
    fixture.register(&mut runtime).await;
    lock(&runtime.registry)
        .unwrap()
        .bind_store("watch", "store-a")
        .unwrap();
    lock(&runtime.registry)
        .unwrap()
        .bind_store("watch", "store-b")
        .unwrap();
    let refused = runtime
        .manage(Command::Resume { id: "watch".into() })
        .await
        .unwrap();
    assert!(matches!(refused, Response::Mutation(result)
        if result.refusal == Some(Refusal::BlockedReasonUncorrected)));
    lock(&runtime.registry)
        .unwrap()
        .bind_store("watch", "store-a")
        .unwrap();
    assert_eq!(
        lock(&runtime.registry)
            .unwrap()
            .get("watch")
            .unwrap()
            .unwrap()
            .lifecycle,
        Lifecycle::Paused
    );
    let resumed = runtime
        .manage(Command::Resume { id: "watch".into() })
        .await
        .unwrap();
    assert!(matches!(resumed, Response::Mutation(result)
        if result.refusal.is_none() && result.watch.as_ref().is_some_and(|watch| watch.lifecycle == Lifecycle::Active)));
}

#[tokio::test]
async fn public_management_removes_opaque_legacy_state_without_v2_admission() {
    for state in [
        json!({"checksum": u64::MAX}),
        json!({"nested": [i64::MIN]}),
        json!({"opaque": "\u{ffff}"}),
    ] {
        let fixture = Fixture::new();
        let connection = rusqlite::Connection::open(fixture.root.join("registry.sqlite")).unwrap();
        connection
            .execute_batch("CREATE TABLE watches(id TEXT PRIMARY KEY,state_json TEXT NOT NULL);")
            .unwrap();
        connection
            .execute(
                "INSERT INTO watches VALUES('old-watch',?1)",
                [serde_json::to_string(&state).unwrap()],
            )
            .unwrap();
        drop(connection);
        let (runtime, management) = fixture.open();
        let owner = tokio::spawn(runtime.run());
        let (rejected, removed, shown, reused, attempts) =
            tokio::time::timeout(DURABLE_MANAGEMENT_HANG_GUARD, async {
                let registration = |id, initial_state| Command::Register {
                    json: serde_json::to_vec(&json!({
                        "schemaVersion": 2, "id": id, "command": ["not-executed"],
                        "backendProfile": "fixture", "sender": "service:watcher",
                        "target": "agent:recipient", "intervalSeconds": 1, "timeoutSeconds": 1,
                        "initialState": initial_state
                    }))
                    .unwrap(),
                    working_directory: fixture.root.clone(),
                };
                let rejected = management
                    .execute(registration("new-watch", state.clone()))
                    .await;
                let removed = management
                    .execute(Command::Remove {
                        id: "old-watch".into(),
                    })
                    .await;
                let shown = management
                    .execute(Command::Show {
                        id: "old-watch".into(),
                    })
                    .await;
                let reused = management
                    .execute(registration("old-watch", serde_json::Value::Null))
                    .await;
                let attempts = management
                    .execute(Command::Attempts {
                        id: "old-watch".into(),
                        limit: 10,
                    })
                    .await;
                management.execute(Command::Shutdown).await.unwrap();
                (rejected, removed, shown, reused, attempts)
            })
            .await
            .unwrap();
        tokio::time::timeout(DURABLE_MANAGEMENT_HANG_GUARD, owner)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert!(matches!(rejected.unwrap(), Response::Mutation(result)
            if result.refusal == Some(Refusal::InvalidRegistration)
                && result.diagnostic.as_deref().is_some_and(|d| d.contains("canonicalization-failed"))));
        assert!(matches!(removed.unwrap(), Response::Mutation(result)
            if result.refusal.is_none()
                && result.watch.as_ref().is_some_and(|w| w.lifecycle == Lifecycle::Removed && w.state == state)));
        assert!(matches!(shown.unwrap(), Response::Watch(Some(watch))
            if watch.schema_version == 1 && watch.lifecycle == Lifecycle::Removed && watch.state == state));
        assert!(matches!(reused.unwrap(), Response::Mutation(result)
            if result.refusal == Some(Refusal::IdAlreadyAllocated)));
        assert!(matches!(attempts.unwrap(), Response::Attempts(attempts) if attempts.is_empty()));
    }
}
