//! The same Watcher transactions and public-client assertions on both stores.
//! Internal install helpers are isolated fixture setup, never the assertion seam.
use super::*;
use crate::client::Clients;
use crate::evidence::*;
use crate::registry_v2::{now_ms, Change, Registry};
use serde_json::json;
use std::collections::BTreeMap;
use telex::application_client::*;

fn registration(iso: &isolation::Isolation, id: &str, sender: &str) -> protocol_v2::Registration {
    protocol_v2::parse_registration(
        &serde_json::to_vec(&json!({
            "schemaVersion":2,"id":id,"command":["unused-detector"],
            "intervalSeconds":1,"timeoutSeconds":5,
            "backendProfile":"watcher-test","sender":sender,"target":"agent:watcher-recipient",
            "initialState":{"cursor":1}
        }))
        .unwrap(),
        &iso.root,
    )
    .unwrap()
}

async fn staged(registry: &mut Registry, clients: &Clients, id: &str) -> Operation {
    let client = clients.get("watcher-test").unwrap();
    registry
        .bind_store(id, &client.logical_store_id().0)
        .unwrap();
    let (watch, attempt) = registry
        .begin_attempt(id, "test-runtime", now_ms())
        .unwrap();
    let result = protocol_v2::parse_result(
        br#"{
        "schemaVersion":2,"outcome":"event","nextState":{"cursor":2},
        "event":{"kind":"fixture.changed","subject":"Changed","body":"Same condition"}
    }"#,
    )
    .unwrap();
    let operation = crate::staging::prepare(
        &client,
        &watch,
        &attempt,
        EventProposal {
            event: result.event.unwrap(),
            next_state: result.next_state.unwrap(),
            terminal: false,
        },
        now_ms(),
    )
    .await
    .unwrap();
    registry.stage(&operation, now_ms()).unwrap();
    operation
}

async fn battery(iso: &isolation::Isolation) {
    let registry_path = iso.root.join("watcher.sqlite");
    let legacy = rusqlite::Connection::open(&registry_path).unwrap();
    legacy
        .execute_batch(
            "CREATE TABLE watches(id TEXT PRIMARY KEY,state_json TEXT NOT NULL);
         INSERT INTO watches VALUES('legacy-cli','{\"opaque\":18446744073709551615}');",
        )
        .unwrap();
    drop(legacy);
    let mut registry = Registry::open(&registry_path, 10000, 10_000_000).unwrap();
    for id in [
        "accepted",
        "not-recorded",
        "retained",
        "mismatch",
        "inbound",
    ] {
        registry
            .register(registration(iso, id, "service:watcher-suite"), now_ms())
            .unwrap();
    }
    let mut clients = Clients::new(
        registry.responsibility.clone(),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    );
    clients.reconcile(&registry.list().unwrap()).await;
    let client = clients.get("watcher-test").unwrap();
    assert!(clients.health["watcher-test"].ready, "{:?}", clients.health);
    let membership = &clients.health["watcher-test"].membership[0];
    assert_eq!(membership.capability, ApplicationCapability::SendOnly);
    assert!(!membership.receive_ready);
    assert!(membership
        .liveness
        .iter()
        .any(|proof| proof.pid == std::process::id() && proof.alive && proof.start_time.is_some()));

    // A durable send followed by a failed local commit remains frozen across
    // registry replacement. The only recovery action is exact receipt lookup.
    let operation = staged(&mut registry, &clients, "accepted").await;
    assert!(registry
        .reserve_recovery(&operation.operation_id, true, false, now_ms())
        .unwrap());
    let accepted = client.send(operation.envelope.clone()).await.unwrap();
    assert_eq!(accepted.axes.durable_acceptance, EvidenceState::Accepted);
    registry.fail_next_accept_commit = true;
    assert!(registry
        .evidence(
            &operation.operation_id,
            SendEvidence::send(Ok(accepted.clone())),
            now_ms()
        )
        .is_err());
    drop(registry);
    let mut registry = Registry::open(&registry_path, 10000, 10_000_000).unwrap();
    registry
        .start_runtime("replacement", now_ms(), |_| true)
        .unwrap();
    let pending = registry
        .operation(&operation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(pending.envelope, operation.envelope);
    assert_eq!(pending.recovery, operation.recovery);
    let proof = client.reconcile_operation(&pending.recovery).await.unwrap();
    registry
        .evidence(
            &operation.operation_id,
            SendEvidence::Reconciliation(Ok(proof)),
            now_ms(),
        )
        .unwrap();
    assert_eq!(
        registry.get("accepted").unwrap().unwrap().state,
        json!({"cursor":2})
    );
    assert_eq!(
        registry.events("accepted", 10).unwrap()[0]
            .receipt
            .as_ref()
            .unwrap()
            .message_id,
        accepted.message_id
    );

    // Exact absence proof authorizes only the original staged request.
    let missing = staged(&mut registry, &clients, "not-recorded").await;
    let absence = client.reconcile_operation(&missing.recovery).await.unwrap();
    assert!(matches!(absence, OperationReconciliation::NotRecorded(_)));
    registry
        .evidence(
            &missing.operation_id,
            SendEvidence::Reconciliation(Ok(absence)),
            now_ms(),
        )
        .unwrap();
    assert!(registry
        .reserve_recovery(&missing.operation_id, true, false, now_ms())
        .unwrap());
    let receipt = client.send(missing.envelope.clone()).await.unwrap();
    registry
        .evidence(
            &missing.operation_id,
            SendEvidence::send(Ok(receipt)),
            now_ms(),
        )
        .unwrap();
    assert_eq!(
        registry
            .get("not-recorded")
            .unwrap()
            .unwrap()
            .last_committed_event_sequence,
        1
    );

    // Pruning completed client operations crosses the exact absence boundary.
    let retained = staged(&mut registry, &clients, "retained").await;
    let cleanup = client
        .cleanup(telex::model::RetentionPolicy {
            completed_before_ms: i64::MAX,
            max_delete: 100,
        })
        .await
        .unwrap();
    assert!(cleanup.operations_deleted >= 1);
    let boundary = client
        .reconcile_operation(&retained.recovery)
        .await
        .unwrap();
    assert!(matches!(
        boundary,
        OperationReconciliation::RetentionBoundaryCrossed { .. }
    ));
    registry
        .evidence(
            &retained.operation_id,
            SendEvidence::Reconciliation(Ok(boundary)),
            now_ms(),
        )
        .unwrap();
    assert!(!registry
        .reserve_recovery(&retained.operation_id, true, false, now_ms())
        .unwrap());
    assert_eq!(
        registry.get("retained").unwrap().unwrap().state,
        json!({"cursor":1})
    );

    // Payload mismatch is public typed evidence, not a log or CLI parse.
    let mismatch = staged(&mut registry, &clients, "mismatch").await;
    let receipt = client.send(mismatch.envelope.clone()).await.unwrap();
    let mut wrong = mismatch.recovery.clone();
    wrong.payload_identity.digest = "0".repeat(64);
    let conflict = client.reconcile_operation(&wrong).await.unwrap_err();
    assert!(matches!(
        conflict,
        ApplicationClientError::OperationMismatch { .. }
    ));
    registry
        .evidence(
            &mismatch.operation_id,
            SendEvidence::Reconciliation(Err(conflict)),
            now_ms(),
        )
        .unwrap();
    assert_eq!(
        registry.get("mismatch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::OperationIdentityConflict)
    );
    registry
        .change("mismatch", Change::Remove, now_ms())
        .unwrap();
    registry
        .evidence(
            &mismatch.operation_id,
            SendEvidence::send(Ok(receipt)),
            now_ms(),
        )
        .unwrap();
    assert_eq!(
        registry.get("mismatch").unwrap().unwrap().lifecycle,
        Lifecycle::Removed
    );

    // A different responsibility/store binding cannot authorize a local commit.
    let mut foreign = retained.recovery.clone();
    foreign.logical_store_id = LogicalStoreId("foreign-logical-store".into());
    let mismatch = client.reconcile_operation(&foreign).await.unwrap_err();
    assert!(matches!(
        mismatch,
        ApplicationClientError::StoreBindingMismatch { .. }
    ));

    let sender = ApplicationClient::connect_with_daemon(
        ApplicationClientConfig {
            responsibility: ApplicationResponsibility("fixture-inbound-sender".into()),
            backend: Some("watcher-test".into()),
            db_override: None,
        },
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .unwrap();
    assert!(
        sender
            .attach(&[AddressSpec {
                address: "service:inbound-test".into(),
                capability: ApplicationCapability::SendOnly,
                description: None,
                scope: None,
                tags: None,
            }])
            .await
            .ready
    );
    let inbound = sender
        .send(SendRequest {
            operation_id: OperationId("inbound-operation".into()),
            sender: "service:inbound-test".into(),
            to: "service:watcher-suite".into(),
            cc: Vec::new(),
            kind: "fixture.inbound".into(),
            attention: "interrupt".into(),
            requires_disposition: true,
            subject: Some("Inbound routing mistake".into()),
            body: "Do not consume this".into(),
            metadata: None,
            retry_budget: 0,
        })
        .await
        .unwrap();
    assert_eq!(inbound.axes.occupied_at_acceptance, Some(false));
    clients.reconcile(&registry.list().unwrap()).await;
    assert!(clients.health["watcher-test"].ready);
    let reconciled = &clients.health["watcher-test"].membership[0];
    assert!(reconciled.sender_ready && !reconciled.degraded);
    assert!(reconciled.lifecycle.iter().any(|evidence| matches!(
        evidence,
        ApplicationLifecycleEvidence::Reconciliation {
            state: ReconciliationEvidence::Succeeded,
            ..
        }
    )));
    assert!(clients.health["watcher-test"]
        .membership
        .iter()
        .all(|m| m.inbound_actionable == 0 && !m.receive_ready));
    // If a future/interim client exposes actionable inbound work, the same
    // production readiness reducer must fence it, without consuming anything.
    let mut unexpected = clients.health["watcher-test"].membership[0].clone();
    unexpected.inbound_actionable = 1;
    assert!(!crate::client::membership_ready(&client, &unexpected));

    // A partial attach is non-ready and carries exact compensation evidence.
    let mut other_registry =
        Registry::open(&iso.root.join("colliding.sqlite"), 10000, 10_000_000).unwrap();
    other_registry
        .register(registration(iso, "first", "service:first-free"), now_ms())
        .unwrap();
    other_registry
        .register(
            registration(iso, "second", "service:watcher-suite"),
            now_ms(),
        )
        .unwrap();
    let mut colliding = Clients::new(
        other_registry.responsibility.clone(),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    );
    colliding.reconcile(&other_registry.list().unwrap()).await;
    let health = &colliding.health["watcher-test"];
    assert!(!health.ready);
    assert!(health
        .lifecycle
        .as_ref()
        .unwrap()
        .results
        .values()
        .any(|result| matches!(
            result,
            AddressLifecycleResult::Failed(ApplicationClientError::Collision(_))
        )));
    assert!(!health.compensation.is_empty());
    assert!(health.compensation.iter().all(|outcome| outcome.ready));
    colliding.shutdown().await;
    sender.detach("service:inbound-test").await.unwrap();

    registry
        .block_watch("retained", BlockedReason::ReceiptOutcomeUnresolved)
        .unwrap();
    for id in ["send-grant-cli", "permanent-cli", "removed-cli"] {
        registry
            .register(registration(iso, id, "service:watcher-suite"), now_ms())
            .unwrap();
        let operation = staged(&mut registry, &clients, id).await;
        match id {
            "send-grant-cli" => {
                let absence = client
                    .reconcile_operation(&operation.recovery)
                    .await
                    .unwrap();
                assert!(matches!(absence, OperationReconciliation::NotRecorded(_)));
                registry
                    .evidence(
                        &operation.operation_id,
                        SendEvidence::Reconciliation(Ok(absence)),
                        now_ms(),
                    )
                    .unwrap();
                registry
                    .block_watch(id, BlockedReason::SendRetryExhausted)
                    .unwrap();
            }
            "permanent-cli" => {
                registry
                    .evidence(
                        &operation.operation_id,
                        SendEvidence::send(Err(ApplicationClientError::RejectedBeforeAcceptance {
                            code: "fixture-permanent".into(),
                            detail: "typed fault injection before acceptance".into(),
                            retryability: RejectionRetryability::Permanent,
                        })),
                        now_ms(),
                    )
                    .unwrap();
            }
            "removed-cli" => {
                registry.change(id, Change::Remove, now_ms()).unwrap();
            }
            _ => unreachable!(),
        }
    }
    assert!(clients.shutdown().await.iter().all(|outcome| outcome.ready));
    drop(other_registry);
    drop(registry);

    cli_recovery_battery(iso, &registry_path).await;
    actor_lifecycle(iso).await;
    stderr_excerpt_battery(iso).await;
    backup_restore_battery(iso).await;
    compaction_deadline_battery(iso).await;
}

async fn compaction_deadline_battery(iso: &isolation::Isolation) {
    use crate::management::{Command, Response};
    use std::time::Duration;

    let path = iso.root.join("maintenance-deadline.sqlite");
    let detector = isolation::branch_binary()
        .with_file_name(format!("fake_detector{}", std::env::consts::EXE_SUFFIX));
    let input = iso.root.join("maintenance-detector.json");
    std::fs::write(
        &input,
        json!({
            "stdout":r#"{"schemaVersion":2,"outcome":"idle","nextState":{"cursor":9999}}"#
        })
        .to_string(),
    )
    .unwrap();
    let mut registration = registration(iso, "maintenance", "service:maintenance-suite");
    registration.command = vec![
        detector.to_string_lossy().into(),
        input.to_string_lossy().into(),
    ];
    registration.interval_seconds = 3600;
    let mut registry = Registry::open(&path, 10000, 10_000_000).unwrap();
    registry.register(registration, 1000).unwrap();
    for i in 0..400 {
        let (_, attempt) = registry
            .begin_attempt("maintenance", "seed", 2000 + i * 10)
            .unwrap();
        registry
            .finish_direct(&attempt.id, json!({"cursor":i}), false, 2001 + i * 10)
            .unwrap();
    }
    drop(registry);
    let (runtime, management) =
        Runtime::open(RuntimeConfig::installed(path, iso.trusted_root())).unwrap();
    runtime.interrupt_next_compaction().unwrap();
    let owner = tokio::spawn(runtime.run());
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let prior = loop {
        let response = management.execute(Command::Health).await.unwrap();
        if let Response::Health(health) = response {
            if health
                .diagnostics
                .contains(&RuntimeDiagnostic::MaintenanceDeferred)
            {
                break health;
            }
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "automatic maintenance did not expose its deferred budget"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    loop {
        let response = management
            .execute(Command::Show {
                id: "maintenance".into(),
            })
            .await
            .unwrap();
        if matches!(response, Response::Watch(Some(ref watch)) if watch.state == json!({"cursor":9999}))
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "scheduling stopped after deferred maintenance"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    tokio::time::sleep(Duration::from_millis(1100)).await;
    let Response::Health(health) = management.execute(Command::Health).await.unwrap() else {
        panic!("health")
    };
    assert_eq!(health.runtime_id, prior.runtime_id);
    assert!(health.heartbeat_at > prior.heartbeat_at);
    let Response::Compaction(report) = management.execute(Command::Compact).await.unwrap() else {
        panic!("compact")
    };
    assert_eq!(report.attempts_deleted, 256);
    let Response::Health(health) = management.execute(Command::Health).await.unwrap() else {
        panic!("health")
    };
    assert!(!health
        .diagnostics
        .contains(&RuntimeDiagnostic::MaintenanceDeferred));
    management.execute(Command::Shutdown).await.unwrap();
    owner.await.unwrap().unwrap();
}

async fn backup_restore_battery(iso: &isolation::Isolation) {
    let path = iso.root.join("backup-runtime.sqlite");
    let snapshot = iso.root.join("live-snapshot.sqlite");
    let mut registry = Registry::open(&path, 10000, 10_000_000).unwrap();
    for id in ["backup-recorded", "backup-absent"] {
        registry
            .register(registration(iso, id, "service:backup-suite"), now_ms())
            .unwrap();
    }
    let mut clients = Clients::new(
        registry.responsibility.clone(),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    );
    clients.reconcile(&registry.list().unwrap()).await;
    let client = clients.get("watcher-test").unwrap();
    let recorded = staged(&mut registry, &clients, "backup-recorded").await;
    let absent = staged(&mut registry, &clients, "backup-absent").await;
    assert!(registry
        .reserve_recovery(&recorded.operation_id, true, false, now_ms())
        .unwrap());
    let receipt = client.send(recorded.envelope.clone()).await.unwrap();
    registry.backup(&snapshot).unwrap();
    drop(registry);
    let report = crate::backup::restore(&path, &snapshot).unwrap();
    assert!(
        report.source_matches_snapshot,
        "only an unchanged original proves snapshot currency"
    );
    let mut registry = Registry::open(&path, 10000, 10_000_000).unwrap();
    registry
        .start_runtime("snapshot-replacement", now_ms(), |_| true)
        .unwrap();
    for operation in [&recorded, &absent] {
        let pending = registry
            .operation(&operation.operation_id)
            .unwrap()
            .unwrap();
        assert_eq!(pending.envelope, operation.envelope);
        assert_eq!(pending.recovery, operation.recovery);
        assert_eq!(pending.status, OperationStatus::QueryRequired);
        assert!(!registry
            .reserve_recovery(&pending.operation_id, true, false, now_ms())
            .unwrap());
        assert!(registry
            .reserve_recovery(&pending.operation_id, false, true, now_ms())
            .unwrap());
        let proof = client.reconcile_operation(&pending.recovery).await.unwrap();
        assert!(matches!(
            (&proof, operation.watch_id.as_str()),
            (OperationReconciliation::Recorded(_), "backup-recorded")
                | (OperationReconciliation::NotRecorded(_), "backup-absent")
        ));
        registry
            .evidence(
                &pending.operation_id,
                SendEvidence::Reconciliation(Ok(proof)),
                now_ms(),
            )
            .unwrap();
        assert!(
            registry
                .get(&operation.watch_id)
                .unwrap()
                .unwrap()
                .restore_review_required
        );
    }
    assert_eq!(
        registry.get("backup-recorded").unwrap().unwrap().state,
        recorded.proposed_state
    );
    assert_eq!(
        registry.events("backup-recorded", 10).unwrap()[0]
            .receipt
            .as_ref()
            .unwrap()
            .message_id,
        receipt.message_id
    );
    assert!(registry
        .change(
            "backup-absent",
            Change::GrantSendRetry {
                attempts: 2,
                seconds: 60
            },
            now_ms()
        )
        .unwrap()
        .refusal
        .is_none());
    assert_eq!(
        registry.get("backup-absent").unwrap().unwrap().lifecycle,
        Lifecycle::Paused
    );
    for id in ["backup-recorded", "backup-absent"] {
        assert!(registry
            .change(id, Change::Resume, now_ms())
            .unwrap()
            .refusal
            .is_none());
    }
    assert!(registry
        .reserve_recovery(&absent.operation_id, true, false, now_ms())
        .unwrap());
    let recovered = client.send(absent.envelope.clone()).await.unwrap();
    registry
        .evidence(
            &absent.operation_id,
            SendEvidence::send(Ok(recovered.clone())),
            now_ms(),
        )
        .unwrap();
    for (operation, expected) in [
        (&recorded, receipt.message_id),
        (&absent, recovered.message_id),
    ] {
        let replay = client.send(operation.envelope.clone()).await.unwrap();
        assert_eq!(
            replay.message_id, expected,
            "restored identity must resolve to one durable message"
        );
        let watch = registry.get(&operation.watch_id).unwrap().unwrap();
        assert_eq!(watch.last_allocated_event_sequence, 1);
        assert_eq!(watch.last_committed_event_sequence, 1);
        assert_eq!(watch.state, operation.proposed_state);
    }
    assert!(clients.shutdown().await.iter().all(|outcome| outcome.ready));
}

async fn stderr_excerpt_battery(iso: &isolation::Isolation) {
    use crate::management::{Command, Response};
    use std::time::Duration;

    let mut environment = isolation::EnvRestore::default();
    environment.set("WATCHER_EXCERPT_TOKEN", "configured-sensitive-value");
    let registry = iso.root.join("stderr.sqlite");
    let (runtime, management) = Runtime::open(RuntimeConfig::installed(
        registry.clone(),
        iso.trusted_root(),
    ))
    .unwrap();
    let ownership = runtime.retain_registry_ownership();
    let server = crate::transport::Server::bind(&registry, management.clone()).unwrap();
    let server = tokio::spawn(server.run());
    let owner = tokio::spawn(runtime.run());
    let detector = isolation::branch_binary()
        .with_file_name(format!("fake_detector{}", std::env::consts::EXE_SUFFIX));
    let stderr = format!(
        "{}actual cause: configured-sensitive-value",
        "prefix ".repeat(1000)
    );
    let cases = [
        (
            "degraded",
            r#"{"schemaVersion":2,"outcome":"degraded"}"#,
            0,
            AttemptOutcome::Failed,
        ),
        (
            "stdin-write-failed",
            r#"{"schemaVersion":2,"outcome":"degraded"}"#,
            0,
            AttemptOutcome::Failed,
        ),
        ("malformed", "not-json", 0, AttemptOutcome::Failed),
        ("nonzero", "", 7, AttemptOutcome::Failed),
        (
            "idle",
            r#"{"schemaVersion":2,"outcome":"idle"}"#,
            0,
            AttemptOutcome::Idle,
        ),
        (
            "terminal",
            r#"{"schemaVersion":2,"outcome":"terminal"}"#,
            0,
            AttemptOutcome::Terminal,
        ),
    ];
    for (id, stdout, exit_code, _) in &cases {
        let input = iso.root.join(format!("stderr-{id}.json"));
        std::fs::write(
            &input,
            serde_json::to_vec(&json!({
                "stdout":stdout, "stderr":stderr, "exitCode":exit_code,
                "readStdin":id != &"stdin-write-failed"
            }))
            .unwrap(),
        )
        .unwrap();
        let response = management.execute(Command::Register {
            json: serde_json::to_vec(&json!({
                "schemaVersion":2,"id":id,"command":[detector,input],
                "backendProfile":"watcher-test","sender":"service:stderr-suite","target":"agent:watcher-recipient",
                "intervalSeconds":3600,"timeoutSeconds":10,
                "parameters":if id == &"stdin-write-failed" {
                    json!({"padding":"x".repeat(128 * 1024)})
                } else {
                    json!({})
                },
                "environmentAllowlist":["TELEX_HOME","TELEX_DB","TELEX_INSTALL_ROOT","WATCHER_EXCERPT_TOKEN"]
            })).unwrap(),
            working_directory:iso.root.clone(),
        }).await.unwrap();
        assert!(matches!(response,Response::Mutation(ref result) if result.refusal.is_none()));
    }
    for (id, _, _, outcome) in cases {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let attempt = loop {
            let response = management
                .execute(Command::Attempts {
                    id: id.into(),
                    limit: 1,
                })
                .await
                .unwrap();
            if let Response::Attempts(attempts) = response {
                if let Some(attempt) = attempts
                    .into_iter()
                    .find(|attempt| attempt.finished_at_ms.is_some())
                {
                    break attempt;
                }
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "stderr attempt {id} did not complete"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        assert_eq!(attempt.outcome, outcome);
        let excerpt = attempt.stderr_excerpt.as_deref().unwrap();
        assert_eq!(excerpt.len(), crate::process::MAX_STDERR_EXCERPT_BYTES);
        assert!(excerpt.starts_with("[truncated]"));
        assert!(excerpt.ends_with("actual cause: [REDACTED]"));
        assert!(!excerpt.contains("configured-sensitive-value"));
        let response = cli(iso, &registry, &["attempts", id], true).await;
        assert_eq!(response["result"]["value"][0]["stderrExcerpt"], excerpt);
        for command in ["show", "status"] {
            let response = cli(iso, &registry, &[command, id], true).await;
            if outcome == AttemptOutcome::Failed {
                let failure = &response["result"]["value"]["latestFailure"];
                assert_eq!(failure["attemptId"], attempt.id);
                assert_eq!(
                    failure["diagnosticCategory"],
                    serde_json::to_value(attempt.diagnostic_category).unwrap()
                );
                assert_eq!(failure["stderrExcerpt"], excerpt);
                let envelope: crate::presentation::Envelope =
                    serde_json::from_value(response).unwrap();
                let human = envelope.human();
                assert!(human.contains("actual cause: [REDACTED]"));
                assert!(human.contains(&attempt.id));
            } else {
                assert!(response["result"]["value"]["latestFailure"].is_null());
            }
        }
    }
    cli(iso, &registry, &["shutdown"], true).await;
    tokio::time::timeout(Duration::from_secs(20), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), server)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(ownership);
}

async fn cli(
    iso: &isolation::Isolation,
    registry: &std::path::Path,
    args: &[&str],
    success: bool,
) -> serde_json::Value {
    let binary = isolation::branch_binary()
        .with_file_name(format!("telex-watcher{}", std::env::consts::EXE_SUFFIX));
    assert!(
        binary.is_file(),
        "build the branch Watcher binary before the runtime matrix"
    );
    let mut command = iso.command_for(&binary);
    command
        .arg("--registry")
        .arg(registry)
        .arg("--json")
        .args(args);
    let output = tokio::process::Command::from(command)
        .output()
        .await
        .unwrap();
    assert_eq!(
        output.status.success(),
        success,
        "CLI {args:?}: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schemaVersion"], 1);
    assert_eq!(result["ok"], success);
    result
}

async fn wait_for_cli_readiness(iso: &isolation::Isolation, registry: &std::path::Path) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let health = cli(iso, registry, &["status"], true).await;
        if health["result"]["value"]["productionReady"] == true {
            return;
        }
        assert!(tokio::time::Instant::now() < deadline, "{health}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

async fn cli_recovery_battery(iso: &isolation::Isolation, registry: &std::path::Path) {
    use crate::management::Command;
    let (runtime, management) = Runtime::open(RuntimeConfig::installed(
        registry.to_owned(),
        iso.trusted_root(),
    ))
    .unwrap();
    let ownership = runtime.retain_registry_ownership();
    let server = crate::transport::Server::bind(registry, management.clone()).unwrap();
    let server = tokio::spawn(server.run());
    let owner = tokio::spawn(runtime.run());
    wait_for_cli_readiness(iso, registry).await;
    let pending = cli(iso, registry, &["pending", "retained"], true).await;
    let operation = pending["result"]["value"]["operationId"].clone();
    let registration_file = iso.root.join("retained-registration.json");
    std::fs::write(
        &registration_file,
        serde_json::to_vec(&registration(iso, "retained", "service:watcher-suite")).unwrap(),
    )
    .unwrap();
    let registration_file = registration_file.to_str().unwrap();
    for args in [
        vec!["pause", "retained"],
        vec!["resume", "retained"],
        vec!["update", "retained", registration_file],
    ] {
        let result = cli(iso, registry, &args, false).await;
        assert_eq!(result["result"]["value"]["refusal"], "pending-operation");
    }
    let result = cli(iso, registry, &["close-not-accepted", "retained"], false).await;
    assert_eq!(result["result"]["value"]["refusal"], "wrong-recovery-proof");
    let granted = cli(
        iso,
        registry,
        &[
            "grant-reconciliation",
            "retained",
            "--attempts",
            "2",
            "--seconds",
            "30",
        ],
        true,
    )
    .await;
    assert_eq!(granted["result"]["value"]["watch"]["lifecycle"], "active");
    let pending = cli(iso, registry, &["pending", "retained"], true).await;
    assert_eq!(pending["result"]["value"]["operationId"], operation);
    assert_eq!(pending["result"]["value"]["queryOnly"], true);
    cli(
        iso,
        registry,
        &[
            "grant-send-retry",
            "retained",
            "--attempts",
            "1",
            "--seconds",
            "30",
        ],
        false,
    )
    .await;
    cli(iso, registry, &["remove", "retained"], true).await;
    // The grant can start a query before removal. The removal revision
    // cannot become ready until that admitted recovery has drained.
    wait_for_cli_readiness(iso, registry).await;
    let query = cli(iso, registry, &["reconcile-now", "retained"], true).await;
    assert_eq!(
        query["result"]["value"]["recovery"]["result"]["status"],
        "retention-boundary-crossed"
    );
    let retained = cli(iso, registry, &["show", "retained"], true).await;
    assert_eq!(retained["result"]["value"]["lifecycle"], "removed");
    assert_eq!(retained["result"]["value"]["pendingOperationId"], operation);
    let removed = cli(iso, registry, &["removed-evidence", "retained"], true).await;
    assert_eq!(removed["result"]["value"][0]["operationId"], operation);
    cli(iso, registry, &["list", "--unresolved-tombstones"], true).await;
    cli(iso, registry, &["attempts", "retained"], true).await;
    cli(iso, registry, &["health", "retained"], true).await;
    cli(
        iso,
        registry,
        &["receipt-evidence", operation.as_str().unwrap()],
        true,
    )
    .await;

    let pending = cli(iso, registry, &["pending", "send-grant-cli"], true).await;
    let operation = pending["result"]["value"]["operationId"].clone();
    let granted = cli(
        iso,
        registry,
        &[
            "grant-send-retry",
            "send-grant-cli",
            "--attempts",
            "1",
            "--seconds",
            "30",
        ],
        true,
    )
    .await;
    assert_eq!(granted["result"]["value"]["watch"]["lifecycle"], "active");
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let events = cli(iso, registry, &["events", "send-grant-cli"], true).await;
        let event = &events["result"]["value"][0];
        assert_eq!(event["operationId"], operation);
        if event["status"] == "accepted" {
            assert_eq!(event["receipt"]["axes"]["durableAcceptance"], "accepted");
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "{events}");
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let closed = cli(
        iso,
        registry,
        &["close-not-accepted", "permanent-cli"],
        true,
    )
    .await;
    assert_eq!(
        closed["result"]["value"]["watch"]["lastCommittedEventSequence"],
        0
    );
    assert_eq!(
        closed["result"]["value"]["watch"]["lastAllocatedEventSequence"],
        1
    );
    cli(iso, registry, &["resume", "permanent-cli"], true).await;
    cli(iso, registry, &["pause", "permanent-cli"], true).await;

    cli(iso, registry, &["reconcile-now", "removed-cli"], true).await;
    let removed = cli(iso, registry, &["show", "removed-cli"], true).await;
    assert_eq!(removed["result"]["value"]["lifecycle"], "removed");
    assert_eq!(
        removed["result"]["value"]["pendingOperationId"],
        serde_json::Value::Null
    );
    let events = cli(iso, registry, &["removed-evidence", "removed-cli"], true).await;
    assert_eq!(
        events["result"]["value"][0]["status"],
        "removed-not-recorded"
    );

    let mut immutable = registration(iso, "accepted", "service:watcher-suite");
    immutable.target = "agent:replacement-not-allowed".into();
    let file = iso.root.join("immutable-registration.json");
    std::fs::write(&file, serde_json::to_vec(&immutable).unwrap()).unwrap();
    let refused = cli(
        iso,
        registry,
        &["update", "accepted", file.to_str().unwrap()],
        false,
    )
    .await;
    assert_eq!(
        refused["result"]["value"]["refusal"],
        "immutable-registration"
    );
    let mut tombstone = immutable;
    tombstone.id = "mismatch".into();
    std::fs::write(&file, serde_json::to_vec(&tombstone).unwrap()).unwrap();
    let refused = cli(iso, registry, &["register", file.to_str().unwrap()], false).await;
    assert_eq!(
        refused["result"]["value"]["refusal"],
        "id-already-allocated"
    );

    let refused = cli(iso, registry, &["resume", "legacy-cli"], false).await;
    assert_eq!(
        refused["result"]["value"]["refusal"],
        "unsupported-registration-version"
    );
    let removed = cli(iso, registry, &["remove", "legacy-cli"], true).await;
    assert_eq!(
        removed["result"]["value"]["audit"],
        json!({
            "action":"remove","priorRevision":1,"resultingRevision":1,
            "stateChanged":false,"stateHashStatus":"not-applicable",
            "stateHashReason":"unsupported-registration-version"
        })
    );
    cli(
        iso,
        registry,
        &["list", "--removed", "--unsupported-v1"],
        true,
    )
    .await;
    cli(iso, registry, &["shutdown"], true).await;
    owner.await.unwrap().unwrap();
    server.await.unwrap().unwrap();
    drop(ownership);
    assert!(management.execute(Command::Health).await.is_err());
}

async fn actor_lifecycle(iso: &isolation::Isolation) {
    use crate::management::{Command, Response};
    let config = RuntimeConfig::installed(iso.root.join("actor.sqlite"), iso.trusted_root());
    let (runtime, management) = Runtime::open(config).unwrap();
    let owner = tokio::spawn(runtime.run());
    let detector = isolation::branch_binary()
        .with_file_name(format!("fake_detector{}", std::env::consts::EXE_SUFFIX));
    assert!(
        detector.is_absolute() && detector.is_file(),
        "build Telex, Watcher fixture, and guardian binaries before the library-only matrix: cargo build -p telex -p telex-watcher --all-features --bins"
    );
    let input = iso.root.join("actor-detector.json");
    let captured_request = iso.root.join("actor-request.json");
    std::fs::write(
        &input,
        serde_json::to_vec(&json!({
            "captureV2Request": captured_request,
            "stdout":serde_json::to_string(&json!({
        "schemaVersion":2,"outcome":"terminal","nextState":null,
        "event":{"kind":"fixture.terminal","subject":"Finished","body":"Done"}
    })).unwrap()}))
        .unwrap(),
    )
    .unwrap();
    let registration = json!({
        "schemaVersion":2,"id":"actor-terminal","command":[detector,input],
        "backendProfile":"watcher-test","sender":"service:actor-suite","target":"agent:watcher-recipient",
        "intervalSeconds":1,"timeoutSeconds":5,
        "parameters":{"measurement":1e20},"initialState":{"measurement":1e20},
        "environmentAllowlist":["TELEX_HOME","TELEX_DB","TELEX_INSTALL_ROOT"]
    });
    let response = management
        .execute(Command::Register {
            json: serde_json::to_vec(&registration).unwrap(),
            working_directory: iso.root.clone(),
        })
        .await
        .unwrap();
    assert!(matches!(response,Response::Mutation(ref result) if result.refusal.is_none()));
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        let response = management
            .execute(Command::Show {
                id: "actor-terminal".into(),
            })
            .await
            .unwrap();
        if let Response::Watch(Some(watch)) = response {
            if watch.lifecycle == Lifecycle::Terminal {
                assert_eq!(watch.state, serde_json::Value::Null);
                assert_eq!(watch.last_committed_event_sequence, 1);
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "actor failed to complete: {watch:?}"
            );
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    let wire = std::fs::read(captured_request).unwrap();
    let request = protocol_v2::parse_request(&wire).unwrap();
    assert_eq!(request.state, registration["initialState"]);
    assert_eq!(request.watch.parameters, registration["parameters"]);
    assert_eq!(request.watch.id, "actor-terminal");
    let canonical = protocol_v2::canonical_bytes(&request).unwrap();
    assert_ne!(wire, canonical);
    assert!(protocol_v2::parse_request(&canonical).is_err());
    let slow = iso.root.join("slow-detector.json");
    std::fs::write(
        &slow,
        r#"{"sleepMs":8000,"stdout":"{\"schemaVersion\":2,\"outcome\":\"idle\"}"}"#,
    )
    .unwrap();
    let mut registration = registration;
    registration["id"] = json!("actor-timeout");
    registration["command"][1] = json!(slow);
    registration["timeoutSeconds"] = json!(3);
    management
        .execute(Command::Register {
            json: serde_json::to_vec(&registration).unwrap(),
            working_directory: iso.root.clone(),
        })
        .await
        .unwrap();
    let first = match management.execute(Command::Health).await.unwrap() {
        Response::Health(health) => health,
        other => panic!("expected health, got {other:?}"),
    };
    tokio::time::sleep(std::time::Duration::from_millis(1300)).await;
    let second = match management.execute(Command::Health).await.unwrap() {
        Response::Health(health) => health,
        other => panic!("expected health, got {other:?}"),
    };
    assert!(
        second.heartbeat_at > first.heartbeat_at,
        "heartbeat must not wait for detector exit"
    );
    management.execute(Command::Shutdown).await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(20), owner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_watcher_send_only_readiness_requires_every_live_lease() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let iso = isolation::Isolation::with_live_leases("wr-proof");
    let _restore = iso.apply_env();
    let profile = telex::profiles::implicit_sqlite(Some(iso.db_path.to_str().unwrap()));
    iso.write_config(&telex::profiles::ConfigFile {
        default: None,
        backends: BTreeMap::from([("watcher-test".into(), profile)]),
    });
    let mut registry = Registry::open(&iso.root.join("watcher.sqlite"), 10000, 10_000_000).unwrap();
    let senders = ["service:first", "service:second"];
    for (id, sender) in ["first", "second"].into_iter().zip(senders) {
        registry
            .register(registration(&iso, id, sender), now_ms())
            .unwrap();
    }
    let mut clients = Clients::new(
        registry.responsibility.clone(),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    );
    let watches = registry.list().unwrap();
    clients.reconcile(&watches).await;
    let client = clients.get("watcher-test").unwrap();
    let ready = |clients: &Clients, sender| {
        clients.ready("watcher-test", sender, Some(&client.logical_store_id().0))
    };
    assert!(senders.iter().all(|sender| ready(&clients, sender)));
    let first = [senders[0].to_string()].into_iter().collect();
    let receiver = AddressSpec {
        address: "service:receiver".into(),
        capability: ApplicationCapability::Bidirectional,
        description: None,
        scope: None,
        tags: None,
    };
    assert!(client.attach(std::slice::from_ref(&receiver)).await.ready);
    assert!(client
        .health()
        .await
        .unwrap()
        .iter()
        .any(|m| m.address == receiver.address && m.receive_ready));
    let mixed = [senders[0].to_string(), receiver.address.clone()]
        .into_iter()
        .collect();
    assert!(matches!(
        client.send_only_health(&mixed).await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));
    assert_eq!(client.send_only_health(&first).await.unwrap().len(), 1);
    client.detach(&receiver.address).await.unwrap();

    // Release only the second lease at renewal commit, after the owner check
    // succeeds. Lifecycle still succeeds; a cached or memory-only proof would lie.
    let db = rusqlite::Connection::open(&iso.db_path).unwrap();
    db.execute_batch(
        "CREATE TRIGGER lose_second AFTER UPDATE OF heartbeat_at_ms ON leases
         WHEN NEW.address='service:second' AND NEW.owner_instance_id IS NOT NULL
         BEGIN
            UPDATE leases SET owner_instance_id=NULL, daemon_fence_token=daemon_fence_token+1
            WHERE address=NEW.address AND lease_epoch=NEW.lease_epoch
              AND owner_instance_id=NEW.owner_instance_id;
         END;",
    )
    .unwrap();
    clients.reconcile(&watches).await;
    let health = &clients.health["watcher-test"];
    assert!(health.lifecycle.as_ref().unwrap().ready, "{health:?}");
    assert!(health.error.is_some() && health.membership.is_empty());
    assert!(senders.iter().all(|sender| !ready(&clients, sender)));
    assert!(client.send_only_health(&first).await.unwrap()[0].sender_ready);
    db.execute_batch("DROP TRIGGER lose_second").unwrap();
    clients.reconcile(&watches).await;
    assert!(senders.iter().all(|sender| ready(&clients, sender)));
    assert!(clients.shutdown().await.iter().all(|outcome| outcome.ready));
}

#[cfg(feature = "sqlite")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sqlite_watcher_runtime_matrix() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let iso = isolation::Isolation::with_live_leases("watcher-v2-sqlite");
    let _restore = iso.apply_env();
    let profile = telex::profiles::implicit_sqlite(Some(iso.db_path.to_str().unwrap()));
    iso.write_config(&telex::profiles::ConfigFile {
        default: None,
        backends: BTreeMap::from([("watcher-test".into(), profile)]),
    });
    battery(&iso).await;
}

#[cfg(feature = "postgres")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn postgres_watcher_runtime_matrix() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let Some(url) = isolation::postgres_url_or_fail_closed("watcher-v2") else {
        return;
    };
    let iso = isolation::Isolation::with_live_leases("watcher-v2-postgres");
    let _restore = iso.apply_env();
    let schema = format!("watcher_{}", uuid::Uuid::new_v4().simple());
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
        backends: BTreeMap::from([("watcher-test".into(), profile)]),
    });
    battery(&iso).await;
    iso.stop_daemon();
    let mut config: tokio_postgres::Config = url.parse().expect("valid fixture URL");
    if let Ok(password) = std::env::var("TELEX_PG_PASSWORD") {
        config.password(password);
    }
    let (client, connection) = config
        .connect(telex::backend::postgres::make_tls().unwrap())
        .await
        .unwrap();
    let connection = tokio::spawn(connection);
    client
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    drop(client);
    connection.await.unwrap().unwrap();
}
