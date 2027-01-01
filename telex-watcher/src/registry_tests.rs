use super::*;
use crate::protocol_v2::parse_registration;
use telex::application_client::*;

#[test]
fn stderr_excerpts_migrate_reopen_and_stay_associated_with_the_latest_failure() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let (_, first) = registry.begin_attempt("watch", "runtime", 1000).unwrap();
    registry
        .fail_attempt(
            &first.id,
            DiagnosticCategory::DetectorDegraded,
            "degraded",
            1100,
        )
        .unwrap();
    drop(registry);

    let connection = Connection::open(fixture.path()).unwrap();
    connection
        .execute_batch(
            "UPDATE watcher_v2_attempts SET data=json_remove(data,'$.stderrExcerpt');
         UPDATE watcher_v2_watches SET data=json_remove(data,'$.latestFailure');",
        )
        .unwrap();
    drop(connection);
    let mut registry = fixture.open();
    assert!(registry.attempts("watch", 10).unwrap()[0]
        .stderr_excerpt
        .is_none());
    assert!(registry
        .get("watch")
        .unwrap()
        .unwrap()
        .latest_failure
        .is_none());
    let stored: String = registry
        .connection
        .query_row(
            "SELECT data FROM watcher_v2_attempts WHERE id=?1",
            [&first.id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&stored).unwrap()["stderrExcerpt"],
        Value::Null
    );
    assert!(serde_json::from_str::<Value>(&stored)
        .unwrap()
        .get("stderrExcerpt")
        .is_some());

    let (_, second) = registry.begin_attempt("watch", "runtime", 2000).unwrap();
    assert!(registry
        .record_stderr(&second.id, &"x".repeat(4097))
        .is_err());
    registry
        .record_stderr(&second.id, "actual cause [REDACTED]")
        .unwrap();
    registry
        .fail_attempt(
            &second.id,
            DiagnosticCategory::DetectorDegraded,
            "degraded",
            2100,
        )
        .unwrap();
    let (_, third) = registry.begin_attempt("watch", "runtime", 3000).unwrap();
    registry.record_stderr(&third.id, "").unwrap();
    registry
        .finish_direct(&third.id, json!({"cursor":2}), false, 3100)
        .unwrap();
    drop(registry);
    let registry = fixture.open();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.health, Health::Ready);
    assert!(watch.diagnostic_category.is_none());
    let failure = watch.latest_failure.unwrap();
    assert_eq!(failure.attempt_id, second.id);
    assert_eq!(
        failure.diagnostic_category,
        DiagnosticCategory::DetectorDegraded
    );
    assert_eq!(
        failure.stderr_excerpt.as_deref(),
        Some("actual cause [REDACTED]")
    );
    let health = registry.health("watch", true).unwrap();
    assert_eq!(health.latest_failure.unwrap().attempt_id, second.id);
    let attempts = registry.attempts("watch", 10).unwrap();
    assert_eq!(attempts[0].stderr_excerpt.as_deref(), Some(""));
    assert_eq!(
        attempts[1].stderr_excerpt.as_deref(),
        Some("actual cause [REDACTED]")
    );
    assert!(attempts[2].stderr_excerpt.is_none());
}

#[test]
fn maintenance_compaction_is_bounded_counted_and_keeps_proof_and_failure_references() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let event = fixture.staged(&mut registry, "history", false);
    registry
        .evidence(
            &event.operation_id,
            SendEvidence::send(Ok(accepted(&event))),
            2200,
        )
        .unwrap();
    let (_, failure) = registry
        .begin_attempt("history", "runtime-original", 3000)
        .unwrap();
    registry
        .fail_attempt(
            &failure.id,
            DiagnosticCategory::ProcessFailure,
            "historical failure",
            3100,
        )
        .unwrap();
    for i in 0..380 {
        let now = 4000 + i * 1000;
        let (_, attempt) = registry
            .begin_attempt("history", "runtime-original", now)
            .unwrap();
        registry
            .finish_direct(&attempt.id, json!({"cursor":i}), false, now + 1)
            .unwrap();
    }
    let pending = fixture.staged(&mut registry, "pending", false);
    registry
        .register(fixture.registration("running"), 1000)
        .unwrap();
    let (_, running) = registry
        .begin_attempt("running", "runtime-original", 1000)
        .unwrap();
    let before = serde_json::to_value(registry.list().unwrap()).unwrap();
    let revision = registry.revision().unwrap();
    registry.tick_retention().unwrap();
    let first = registry.compact().unwrap();
    assert_eq!(first.attempts_deleted, 256);
    let retained = registry.tick_retention().unwrap();
    let fresh = registry.retention(None).unwrap();
    assert_eq!((retained.rows, retained.bytes), (fresh.rows, fresh.bytes));
    assert_eq!(retained.compaction.unwrap().attempts, 256);
    let second = registry.compact().unwrap();
    assert_eq!(second.attempts_deleted, 25);
    assert_eq!(second.totals.attempts, 281);
    assert_eq!(second.totals.outcomes["accepted"], 1);
    assert_eq!(second.totals.outcomes["idle"], 280);
    assert_eq!(
        before,
        serde_json::to_value(registry.list().unwrap()).unwrap()
    );
    assert_eq!(revision, registry.revision().unwrap());
    let attempts = registry.attempts("history", 1000).unwrap();
    assert_eq!(attempts.len(), 101);
    assert!(attempts.iter().any(|a| a.id == failure.id));
    assert!(registry
        .attempts("pending", 1000)
        .unwrap()
        .iter()
        .any(|a| a.id == pending.attempt_id));
    assert!(registry
        .attempts("running", 1000)
        .unwrap()
        .iter()
        .any(|a| a.id == running.id));
    let operation = registry.operation(&event.operation_id).unwrap().unwrap();
    assert!(operation.attempt_compacted);
    assert_eq!(operation.envelope, event.envelope);
    assert_eq!(operation.recovery, event.recovery);
    assert_eq!(operation.receipt.unwrap().message_id, 7);
    let audits = || {
        registry
            .connection
            .query_row(
                "SELECT count(*) FROM watcher_v2_audits WHERE action='compact'",
                [],
                |r| r.get::<_, u64>(0),
            )
            .unwrap()
    };
    assert_eq!(audits(), 2);
    assert_eq!(registry.compact_automatic().unwrap().attempts_deleted, 0);
    assert_eq!(registry.compact().unwrap().totals.attempts, 281);
    let audits: u64 = registry
        .connection
        .query_row(
            "SELECT count(*) FROM watcher_v2_audits WHERE action='compact'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(audits, 3);
    drop(registry);
    assert_eq!(
        fixture
            .open()
            .compaction_stats(Some("history"))
            .unwrap()
            .attempts,
        281
    );
}

#[test]
fn maintenance_marked_backup_stale_restore_preserves_original_and_requires_individual_resume() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    registry.bind_store("watch", "store-1").unwrap();
    registry
        .register(fixture.registration("second"), 1000)
        .unwrap();
    let backup = fixture.root.join("snapshot.sqlite");
    registry.backup(&backup).unwrap();
    telex::platform_fs::stat_owner_only_file(&backup, u64::MAX).unwrap();
    assert_eq!(
        crate::maintenance::failure_code(&registry.backup(&backup).unwrap_err()),
        Some("backup-destination-exists")
    );
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(!std::path::PathBuf::from(format!("{}{suffix}", backup.display())).exists());
    }
    assert_eq!(
        Registry::open(&backup, 1, 1).err().unwrap().to_string(),
        "backup-restore-required"
    );
    assert_eq!(
        crate::maintenance::failure_code(
            &crate::backup::restore(&fixture.path(), &backup).unwrap_err()
        ),
        Some("registry-already-owned")
    );
    let later = fixture.staged(&mut registry, "watch", false);
    registry
        .evidence(
            &later.operation_id,
            SendEvidence::send(Ok(accepted(&later))),
            2300,
        )
        .unwrap();
    let physical = crate::ownership::physical_identity(&fixture.path()).unwrap();
    drop(registry);
    let report = crate::backup::restore(&fixture.path(), &backup).unwrap();
    assert!(!report.source_matches_snapshot);
    assert_eq!(report.fenced_watches, 2);
    assert_eq!(
        crate::ownership::physical_identity(&fixture.path()).unwrap(),
        physical
    );
    assert_eq!(
        Registry::open(&report.original_evidence, 1, 1)
            .err()
            .unwrap()
            .to_string(),
        "backup-restore-required"
    );
    let evidence = Connection::open(&report.original_evidence).unwrap();
    let metadata: String = evidence
        .query_row(
            "SELECT data FROM watcher_v2_backup_meta WHERE singleton=1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&metadata).unwrap()["highWater"]["watch"]["allocated"],
        1
    );
    drop(evidence);
    let mut registry = fixture.open();
    for watch in registry.list().unwrap() {
        assert!(watch.restore_review_required);
        assert_eq!(watch.lifecycle, Lifecycle::Paused);
        assert_eq!(
            watch.blocked_reason,
            Some(BlockedReason::RestoredBackupReview)
        );
    }
    registry.start_runtime("restored", 3000, |_| true).unwrap();
    assert!(registry.begin_attempt("watch", "restored", 3000).is_err());
    assert!(registry
        .change("watch", Change::Resume, 3000)
        .unwrap()
        .refusal
        .is_none());
    assert!(
        !registry
            .get("watch")
            .unwrap()
            .unwrap()
            .restore_review_required
    );
    assert!(
        registry
            .get("second")
            .unwrap()
            .unwrap()
            .restore_review_required
    );
    assert_eq!(
        registry
            .get("watch")
            .unwrap()
            .unwrap()
            .last_allocated_event_sequence,
        0
    );
}

#[test]
fn maintenance_current_staged_snapshot_reconciles_exact_operation_without_clearing_fence() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let operation = fixture.staged(&mut registry, "watch", false);
    let backup = fixture.root.join("current.sqlite");
    registry.backup(&backup).unwrap();
    drop(registry);
    let report = crate::backup::restore(&fixture.path(), &backup).unwrap();
    assert!(report.source_matches_snapshot);
    let mut registry = fixture.open();
    let restored = registry
        .operation(&operation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(restored.status, OperationStatus::QueryRequired);
    assert_eq!(restored.envelope, operation.envelope);
    assert_eq!(restored.recovery, operation.recovery);
    assert!(!registry
        .reserve_recovery(&operation.operation_id, true, true, 2500)
        .unwrap());
    assert!(registry
        .reserve_recovery(&operation.operation_id, false, true, 2500)
        .unwrap());
    registry
        .evidence(
            &operation.operation_id,
            SendEvidence::send(Ok(accepted(&operation))),
            2600,
        )
        .unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.state, operation.proposed_state);
    assert_eq!(watch.last_committed_event_sequence, 1);
    assert!(watch.restore_review_required);
    assert_eq!(watch.lifecycle, Lifecycle::Paused);
    assert!(registry
        .change("watch", Change::Resume, 2700)
        .unwrap()
        .refusal
        .is_none());
    assert!(
        !registry
            .get("watch")
            .unwrap()
            .unwrap()
            .restore_review_required
    );
}

#[test]
fn maintenance_restore_crash_child() {
    let Some(root) = std::env::var_os("TELEX_TEST_RESTORE_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let phase = std::env::var("TELEX_TEST_RESTORE_PHASE").unwrap();
    crate::backup::restore_with_progress(
        &root.join("registry.sqlite"),
        &root.join("snapshot.sqlite"),
        |stage| {
            if stage == phase {
                std::fs::write(root.join("reached"), stage).unwrap();
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
        },
    )
    .unwrap();
    panic!("requested restore crash boundary was not reached");
}

#[test]
fn maintenance_restore_refuses_mismatches_before_publishing_or_changing_original() {
    for (field, replacement, expected) in [
        ("hostId", json!("other-host"), "restore-host-mismatch"),
        (
            "sourcePhysicalIdentity",
            json!("other-file"),
            "restore-source-identity-mismatch",
        ),
        (
            "sourceResponsibility",
            json!("other-owner"),
            "restore-responsibility-mismatch",
        ),
        ("registrySchema", json!(99), "restore-schema-mismatch"),
        (
            "contentHash",
            json!("sha256:incorrect"),
            "restore-content-mismatch",
        ),
    ] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        registry
            .register(fixture.registration("watch"), 1000)
            .unwrap();
        let snapshot = fixture.root.join("snapshot.sqlite");
        registry.backup(&snapshot).unwrap();
        drop(registry);
        let source = Connection::open(&snapshot).unwrap();
        let data: String = source
            .query_row("SELECT data FROM watcher_v2_backup_meta", [], |r| r.get(0))
            .unwrap();
        let mut metadata: Value = serde_json::from_str(&data).unwrap();
        metadata[field] = replacement;
        source
            .execute(
                "UPDATE watcher_v2_backup_meta SET data=?1",
                [metadata.to_string()],
            )
            .unwrap();
        drop(source);
        let before = std::fs::read(fixture.path()).unwrap();
        let error = crate::backup::restore(&fixture.path(), &snapshot).unwrap_err();
        assert_eq!(
            crate::maintenance::failure_code(&error),
            Some(expected),
            "{field}: {error:#}"
        );
        assert_eq!(std::fs::read(fixture.path()).unwrap(), before);
        assert!(!std::fs::read_dir(&fixture.root).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .contains(".pre-restore-")));
    }
}

#[test]
fn maintenance_snapshot_rejects_stale_sidecars_and_never_replaces_destination() {
    let fixture = Fixture::new();
    let registry = fixture.open();
    let destination = fixture.root.join("snapshot.sqlite");
    let sidecar = fixture.root.join("snapshot.sqlite-wal");
    std::fs::write(&sidecar, "stale").unwrap();
    assert_eq!(
        crate::maintenance::failure_code(&registry.backup(&destination).unwrap_err()),
        Some("backup-sidecar-present")
    );
    assert!(!destination.exists());
    std::fs::remove_file(sidecar).unwrap();
    std::fs::write(&destination, "original evidence").unwrap();
    assert_eq!(
        crate::maintenance::failure_code(&registry.backup(&destination).unwrap_err()),
        Some("backup-destination-exists")
    );
    assert_eq!(
        std::fs::read_to_string(destination).unwrap(),
        "original evidence"
    );
}

#[test]
fn maintenance_restore_refuses_backend_page_size_and_original_schema_mismatch() {
    for (mutation, expected) in [
        ("UPDATE watcher_v2_watches SET data=json_set(data,'$.registration.backendProfile','another-profile')",
            "restore-backend-route-mismatch"),
        ("PRAGMA page_size=8192; VACUUM", "restore-page-size-mismatch"),
        ("UPDATE watcher_v2_meta SET version=4", "restore-schema-mismatch"),
    ] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        registry.register(fixture.registration("watch"), 1000).unwrap();
        let snapshot = fixture.root.join("snapshot.sqlite");
        registry.backup(&snapshot).unwrap();
        drop(registry);
        let original = Connection::open(fixture.path()).unwrap();
        original.execute_batch(mutation).unwrap();
        drop(original);
        let before = std::fs::read(fixture.path()).unwrap();
        let error = crate::backup::restore(&fixture.path(), &snapshot).unwrap_err();
        assert_eq!(crate::maintenance::failure_code(&error), Some(expected), "{error:#}");
        assert_eq!(std::fs::read(fixture.path()).unwrap(), before);
    }
}

#[test]
fn maintenance_restore_kill_at_each_boundary_is_atomic_and_rerunnable() {
    use std::time::{Duration, Instant};
    for phase in [
        "before-evidence",
        "evidence-published",
        "image-prepared",
        "copying",
        "committed",
    ] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        registry
            .register(fixture.registration("watch"), 1000)
            .unwrap();
        for i in 0..140 {
            let (_, attempt) = registry
                .begin_attempt("watch", "runtime", 2000 + i * 10)
                .unwrap();
            registry
                .record_stderr(&attempt.id, &"x".repeat(4096))
                .unwrap();
            registry
                .finish_direct(&attempt.id, json!({"cursor":1}), false, 2001 + i * 10)
                .unwrap();
        }
        registry
            .backup(&fixture.root.join("snapshot.sqlite"))
            .unwrap();
        let (_, attempt) = registry.begin_attempt("watch", "runtime", 4000).unwrap();
        registry
            .finish_direct(&attempt.id, json!({"cursor":9999}), false, 4001)
            .unwrap();
        drop(registry);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "registry_v2::tests::maintenance_restore_crash_child",
                "--nocapture",
            ])
            .env("TELEX_TEST_RESTORE_ROOT", &fixture.root)
            .env("TELEX_TEST_RESTORE_PHASE", phase)
            .env("TELEX_HOME", fixture.root.join("home"))
            .env("TELEX_DB", fixture.root.join("telex.sqlite"))
            .env("TELEX_INSTALL_ROOT", fixture.root.join("install"))
            .env("LOCALAPPDATA", fixture.root.join("localappdata"))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while !fixture.root.join("reached").exists() && Instant::now() < deadline {
            if child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let reached = fixture.root.join("reached").exists();
        let _ = child.kill();
        child.wait().unwrap();
        assert!(reached, "restore did not reach {phase}");
        let registry = fixture.open();
        let watch = registry.get("watch").unwrap().unwrap();
        assert_eq!(
            watch.state["cursor"],
            if phase == "committed" { 1 } else { 9999 },
            "{phase}"
        );
        assert_eq!(
            watch.restore_review_required,
            phase == "committed",
            "{phase}"
        );
        let integrity: String = registry
            .connection
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok", "{phase}");
        drop(registry);
        let report =
            crate::backup::restore(&fixture.path(), &fixture.root.join("snapshot.sqlite")).unwrap();
        assert!(report.original_evidence.exists());
        assert_eq!(
            fixture.open().get("watch").unwrap().unwrap().state["cursor"],
            1
        );
    }
}

#[test]
#[cfg(windows)]
fn maintenance_backup_refuses_windows_case_aliases_of_reserved_source_sidecars() {
    let fixture = Fixture::new();
    let path = fixture.root.join("caf\u{e9}.sqlite");
    let registry = Registry::open(&path, 10000, 10_000_000).unwrap();
    for suffix in ["-wal", "-shm", "-journal"] {
        let destination = fixture.root.join(format!("CAF\u{c9}.SQLITE{suffix}"));
        let error = registry.backup(&destination).unwrap_err();
        assert_eq!(
            crate::maintenance::failure_code(&error),
            Some("backup-path-is-registry-sidecar")
        );
        assert!(!destination.exists());
        assert!(!fixture
            .root
            .join(format!("caf\u{e9}.sqlite{suffix}"))
            .exists());
    }
    registry
        .backup(&fixture.root.join("ordinary.sqlite"))
        .unwrap();
}

#[test]
fn maintenance_large_history_makes_bounded_progress_and_deadline_rolls_back() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let operation = fixture.staged(&mut registry, "history", false);
    registry
        .evidence(
            &operation.operation_id,
            SendEvidence::send(Ok(accepted(&operation))),
            2200,
        )
        .unwrap();
    let (_, prototype) = registry.begin_attempt("history", "seed", 3000).unwrap();
    registry
        .finish_direct(&prototype.id, json!({"cursor":2}), false, 3001)
        .unwrap();
    // A watch-only lookup would scan these operations for every candidate.
    registry
        .connection
        .execute_batch(
            "WITH RECURSIVE n(k) AS (SELECT 2 UNION ALL SELECT k+1 FROM n WHERE k<512)
             INSERT INTO watcher_v2_operations
             SELECT 'op-'||k,'history',k,'event-'||k,
                    json_object('attemptId','other-'||k,'status','accepted') FROM n;
             INSERT INTO watcher_v2_operations VALUES('pending','history',513,'pending-event',
                 json_object('attemptId','bulk-000001','status','query-required'));",
        )
        .unwrap();
    registry.connection.execute(
        "WITH RECURSIVE n(value) AS (SELECT 1 UNION ALL SELECT value+1 FROM n WHERE value<50000)
         INSERT INTO watcher_v2_attempts(id,watch_id,started,data)
         SELECT printf('bulk-%06d',value),watch_id,value+10000,
                json_set(data,'$.id',printf('bulk-%06d',value),'$.startedAtMs',value+10000,
                              '$.finishedAtMs',value+10001)
         FROM watcher_v2_attempts,n WHERE id=?1", [&prototype.id],
    ).unwrap();
    let before = serde_json::to_value(registry.list().unwrap()).unwrap();
    let count = registry.retention(None).unwrap().rows;
    registry.fail_next_compaction_deadline = true;
    let error = registry.compact().unwrap_err();
    assert_eq!(
        crate::maintenance::failure_code(&error),
        Some("compaction-budget-exceeded")
    );
    assert_eq!(count, registry.retention(None).unwrap().rows);
    assert_eq!(registry.compaction_stats(None).unwrap().attempts, 0);
    assert_eq!(
        before,
        serde_json::to_value(registry.list().unwrap()).unwrap()
    );
    let report = registry.compact().unwrap();
    assert_eq!(report.attempts_deleted, 256);
    require_attempt(&registry.connection, "bulk-000001")
        .expect("unresolved operation pins attempt");
    assert!(
        registry.last_compaction_vm_checks < 200,
        "selection scanned historical rows: {}",
        registry.last_compaction_vm_checks
    );
    assert_eq!(
        before,
        serde_json::to_value(registry.list().unwrap()).unwrap()
    );
    let retained = registry
        .operation(&operation.operation_id)
        .unwrap()
        .unwrap();
    assert_eq!(retained.envelope, operation.envelope);
    assert_eq!(retained.receipt.unwrap().message_id, 7);
    assert_eq!(registry.compact().unwrap().attempts_deleted, 256);
}

#[test]
fn maintenance_correcting_stronger_blocks_reveals_restore_review_reason() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    registry.bind_store("watch", "store-1").unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "runtime", 2000).unwrap();
    registry
        .containment(&attempt.id, json!({"fixture":"ended"}))
        .unwrap();
    registry
        .start_runtime("replacement", 2100, |_| false)
        .unwrap();
    let snapshot = fixture.root.join("snapshot.sqlite");
    registry.backup(&snapshot).unwrap();
    drop(registry);
    crate::backup::restore(&fixture.path(), &snapshot).unwrap();
    let mut registry = fixture.open();
    registry.recheck_containment("watch", |_| true).unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(
        watch.blocked_reason,
        Some(BlockedReason::RestoredBackupReview)
    );
    assert_eq!(watch.health, Health::Blocked);
    registry
        .block_watch("watch", BlockedReason::LogicalStoreMismatch)
        .unwrap();
    registry.bind_store("watch", "store-1").unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert!(watch.restore_review_required);
    assert_eq!(
        watch.blocked_reason,
        Some(BlockedReason::RestoredBackupReview)
    );
    assert_eq!(watch.health, Health::Blocked);
}

struct Fixture {
    root: std::path::PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!("watcher-v2-registry-{}", Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        Self {
            root: std::fs::canonicalize(root).unwrap(),
        }
    }
    fn path(&self) -> std::path::PathBuf {
        self.root.join("registry.sqlite")
    }
    #[track_caller]
    fn open(&self) -> Registry {
        let path = self.path();
        match Registry::open(&path, 10_000, 10_000_000) {
            Ok(registry) => registry,
            Err(error) => panic!(
                "open fixture registry {} (identity {:?}, pid {}): {error:#}",
                path.display(),
                crate::ownership::physical_identity(&path),
                std::process::id()
            ),
        }
    }
    fn registration(&self, id: &str) -> Registration {
        parse_registration(
            &serde_json::to_vec(&json!({
                "schemaVersion":2, "id":id, "command":["detector"],
                "backendProfile":"fixture", "sender":"service:watcher", "target":"agent:recipient",
                "intervalSeconds":1, "timeoutSeconds":10, "initialState":{"cursor":1}
            }))
            .unwrap(),
            &self.root,
        )
        .unwrap()
    }
    fn staged(&self, registry: &mut Registry, id: &str, terminal: bool) -> Operation {
        if registry.get(id).unwrap().is_none() {
            registry.register(self.registration(id), 1000).unwrap();
            registry.bind_store(id, "store-1").unwrap();
        }
        let (watch, attempt) = registry
            .begin_attempt(id, "runtime-original", 2000)
            .unwrap();
        let operation_id = format!("operation-{}", Uuid::new_v4());
        let event_id = format!("event-{}", Uuid::new_v4());
        let sequence = watch.last_allocated_event_sequence + 1;
        let metadata = EventMetadata {
            schema_version: 2,
            watcher: WatcherProvenance {
                watch_id: id.to_owned(),
                event_sequence: sequence,
                event_id: event_id.clone(),
                operation_id: operation_id.clone(),
                attempt_id: attempt.id.clone(),
                runtime_id: attempt.runtime_id.clone(),
                logical_store_id: "store-1".into(),
                registration_revision: 1,
                detector_schema_version: 2,
            },
            detector: Default::default(),
        };
        let request = SendRequest {
            operation_id: OperationId(operation_id.clone()),
            sender: "service:watcher".into(),
            to: "agent:recipient".into(),
            cc: Vec::new(),
            kind: "fixture.condition".into(),
            attention: "next-checkpoint".into(),
            requires_disposition: true,
            subject: Some("condition".into()),
            body: "same content".into(),
            metadata: Some(serde_json::to_string(&metadata).unwrap()),
            retry_budget: 3,
        };
        let recovery = RecoveryHandle {
            logical_store_id: LogicalStoreId("store-1".into()),
            responsibility: ApplicationResponsibility(registry.responsibility.clone()),
            operation_id: request.operation_id.clone(),
            payload_identity: PayloadIdentity {
                algorithm: "sha256".into(),
                digest: "a".repeat(64),
                comparable: true,
            },
            retention_generation: Some(0),
        };
        let op = Operation {
            attempt_compacted: false,
            schema_version: 2,
            watch_id: id.into(),
            event_sequence: sequence,
            event_id,
            operation_id,
            attempt_id: attempt.id,
            attempt_now: attempt.started_at,
            runtime_id: attempt.runtime_id,
            registration_revision: 1,
            registration: watch.registration.unwrap(),
            prior_state_hash: hash_value(&watch.state).unwrap(),
            prior_state: watch.state,
            proposed_state_hash: hash_value(&json!({"cursor":2})).unwrap(),
            proposed_state: json!({"cursor":2}),
            terminal,
            envelope_hash: hash_value(&request).unwrap(),
            envelope: request,
            recovery,
            recurrence_hash: hash_value(&json!({"fixture":"same"})).unwrap(),
            hash_algorithm: "sha256".into(),
            hash_preimage_version: 1,
            status: OperationStatus::Staged,
            query_only: false,
            reconciliation_budget: Budget {
                remaining: 2,
                used: 0,
                deadline_ms: 10_000,
            },
            send_budget: Budget {
                remaining: 2,
                used: 0,
                deadline_ms: 10_000,
            },
            next_recovery_ms: 2000,
            last_evidence_at: None,
            last_evidence: None,
            receipt: None,
        };
        registry.stage(&op, 2100).unwrap();
        op
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir_all(&self.root);
        // A second panic while unwinding aborts the whole test harness
        // (0xc0000409 on Windows) and discards the original failure.
        if !std::thread::panicking() {
            removed.expect("remove isolated registry fixture");
        }
    }
}

fn accepted(op: &Operation) -> SendResult {
    SendResult {
        logical_store_id: op.recovery.logical_store_id.clone(),
        operation_id: op.recovery.operation_id.clone(),
        message_id: 7,
        thread_id: 7,
        sender: op.envelope.sender.clone(),
        recipient: op.envelope.to.clone(),
        axes: ReceiptAxes {
            durable_acceptance: EvidenceState::Accepted,
            occupied_at_acceptance: Some(false),
            push_acceptance: EvidenceState::NotAttempted,
            recipient_consumption: EvidenceState::Unknown,
            workflow_disposition: EvidenceState::Unknown,
        },
        payload_identity: op.recovery.payload_identity.clone(),
        replayed: false,
    }
}

fn not_recorded(op: &Operation) -> SendEvidence {
    SendEvidence::Reconciliation(Ok(OperationReconciliation::NotRecorded(
        NotRecordedEvidence {
            logical_store_id: op.recovery.logical_store_id.clone(),
            responsibility: op.recovery.responsibility.clone(),
            operation_id: op.recovery.operation_id.clone(),
            payload_identity: op.recovery.payload_identity.clone(),
            retention_generation: 0,
        },
    )))
}

fn rejected(permanent: bool) -> SendEvidence {
    SendEvidence::send(Err(ApplicationClientError::RejectedBeforeAcceptance {
        code: "fixture-rejection".into(),
        detail: "fixture".into(),
        retryability: if permanent {
            RejectionRetryability::Permanent
        } else {
            RejectionRetryability::Transient
        },
    }))
}

#[test]
#[cfg(target_os = "macos")]
fn macos_whole_file_flock_blocks_sqlite_until_owner_descriptor_closes() {
    use std::os::fd::AsRawFd;

    let fixture = Fixture::new();
    let owner = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(fixture.path())
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&owner).unwrap();
    let connection = rusqlite::Connection::open(fixture.path()).unwrap();
    connection.busy_timeout(std::time::Duration::ZERO).unwrap();
    let mut query = libc::flock {
        l_start: 0x4000_0000,
        l_len: 512,
        l_pid: 0,
        l_type: libc::F_RDLCK,
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    assert_eq!(
        unsafe { libc::fcntl(owner.as_raw_fd(), libc::F_GETLK, &mut query) },
        0
    );
    assert_eq!(query.l_type, libc::F_WRLCK);
    assert_eq!((query.l_start, query.l_len, query.l_pid), (0, 0, -1));
    let error = connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| {
            row.get::<_, u64>(0)
        })
        .unwrap_err();
    assert_eq!(
        error.sqlite_error().unwrap().extended_code,
        rusqlite::ffi::SQLITE_BUSY
    );
    eprintln!(
        "whole-file flock overlaps SQLite bytes: start={}, len={}, pid={}; SQLite code={}",
        query.l_start,
        query.l_len,
        query.l_pid,
        error.sqlite_error().unwrap().extended_code
    );
    drop(owner);
    let tables: u64 = connection
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .unwrap();
    assert_eq!(tables, 0);
    eprintln!("closing only the flock descriptor restores the same SQLite connection");
}

#[test]
fn shared_attempts_start_atomically_and_restart_with_the_same_containment_proof() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    for id in ["first", "second"] {
        let mut registration = fixture.registration(id);
        registration.shared_observation = Some(serde_json::from_value(json!({
            "sourceId":"feed","semantics":"v1","visibilityScope":"team","credentialScope":"account"
        })).unwrap());
        registry.register(registration, 1000).unwrap();
        registry.bind_store(id, "store").unwrap();
    }
    assert!(registry
        .begin_observation(&["first", "missing"], "old", 1000, Some("failed"))
        .is_err());
    assert!(registry.attempts("first", 10).unwrap().is_empty());
    let members = registry
        .begin_observation(&["first", "second"], "old", 1000, Some("read"))
        .unwrap();
    assert_eq!(members[0].0.next_due_ms, members[1].0.next_due_ms);
    let slot = members[0].0.next_due_ms;
    assert_eq!(
        next_poll_ms(&members[0].0, slot),
        next_poll_ms(&members[1].0, slot + crate::runtime::SCHEDULER_TICK_MS),
        "siblings starting one scheduler tick apart must realign at the next source slot"
    );
    let late = slot + 900;
    assert!(next_poll_ms(&members[0].0, late) >= late + 1000);
    let ids: Vec<_> = members.iter().map(|(_, a)| a.id.clone()).collect();
    let proof = json!({"fixture":"shared-child"});
    registry.bind_containment(&ids, proof.clone()).unwrap();
    drop(registry);
    let mut registry = fixture.open();
    registry
        .start_runtime("new", 2000, |evidence| {
            assert_eq!(evidence, Some(&proof));
            false
        })
        .unwrap();
    for (original, _) in members {
        let watch = registry.get(&original.id).unwrap().unwrap();
        assert_eq!(watch.state, original.state);
        assert_eq!(
            watch.blocked_reason,
            Some(BlockedReason::OrphanContainmentUnproven)
        );
        assert_eq!(
            registry.attempts(&watch.id, 1).unwrap()[0].outcome,
            AttemptOutcome::Interrupted
        );
    }
}

#[test]
fn shared_registration_history_survives_update_and_retirement_for_rollback_checks() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let ordinary = fixture.registration("subscriber");
    let mut shared = ordinary.clone();
    shared.shared_observation = Some(
        serde_json::from_value(json!({
            "sourceId":"shared","semantics":"v1","visibilityScope":"same","credentialScope":"none"
        }))
        .unwrap(),
    );
    assert!(!registry.requires_shared_observations().unwrap());
    registry.register(shared, 1000).unwrap();
    registry
        .change(
            "subscriber",
            Change::Update {
                registration: Box::new(ordinary),
                state: None,
            },
            1100,
        )
        .unwrap();
    registry.change("subscriber", Change::Remove, 1200).unwrap();
    assert!(registry.requires_shared_observations().unwrap());
    let binding = ManagedRegistry::new(
        registry.responsibility.clone(),
        crate::ownership::physical_identity(&fixture.path()).unwrap(),
    )
    .unwrap();
    drop(registry);
    assert!(
        Registry::handoff_summary(&fixture.path(), &binding)
            .unwrap()
            .requires_shared_observations
    );
}

#[test]
fn handoff_summary_preserves_pending_evidence_and_refuses_incompatible_storage() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let staged = fixture.staged(&mut registry, "active", false);
    registry
        .register(fixture.registration("paused"), 1000)
        .unwrap();
    registry.change("paused", Change::Pause, 1001).unwrap();
    let binding = ManagedRegistry::new(
        registry.responsibility.clone(),
        crate::ownership::physical_identity(&fixture.path()).unwrap(),
    )
    .unwrap();
    drop(registry);
    let original = std::fs::read(fixture.path()).unwrap();
    let state = Registry::handoff_summary(&fixture.path(), &binding).unwrap();
    assert_eq!((state.active, state.paused, state.pending), (1, 1, 1));
    assert_eq!(std::fs::read(fixture.path()).unwrap(), original);
    let registry = fixture.open();
    let op = registry.operation(&staged.operation_id).unwrap().unwrap();
    assert_eq!(op.envelope_hash, staged.envelope_hash);
    registry
        .connection
        .execute("UPDATE watcher_v2_meta SET version=4", [])
        .unwrap();
    drop(registry);
    let newer = std::fs::read(fixture.path()).unwrap();
    assert!(Registry::handoff_summary(&fixture.path(), &binding).is_err());
    assert_eq!(std::fs::read(fixture.path()).unwrap(), newer);
}

#[test]
fn physical_registry_lock_rejects_same_path_and_hard_link_without_mutation() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let connection = rusqlite::Connection::open(fixture.path()).unwrap();
    let count: u64 = connection
        .query_row("SELECT count(*) FROM watcher_v2_watches", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(count, 1);
    drop(connection);
    drop(std::fs::File::open(fixture.path()).unwrap());
    crate::ownership::physical_identity(&fixture.path()).unwrap();
    let before = std::fs::read(fixture.path()).unwrap();
    let hard_link = fixture.root.join("hard-link.sqlite");
    std::fs::hard_link(fixture.path(), &hard_link).unwrap();
    let mut paths = vec![
        fixture.path(),
        fixture.root.join(".").join("registry.sqlite"),
        hard_link,
    ];
    #[cfg(unix)]
    {
        let symlink = fixture.root.join("symlink.sqlite");
        std::os::unix::fs::symlink(fixture.path(), &symlink).unwrap();
        paths.push(symlink);
    }
    for path in paths.drain(..) {
        assert!(
            Registry::open(&path, 1, 1)
                .err()
                .unwrap()
                .to_string()
                .contains("registry-already-owned"),
            "{}",
            path.display()
        );
    }
    assert_eq!(before, std::fs::read(fixture.path()).unwrap());
    drop(registry);
    let reopened = fixture.open();
    assert_eq!(reopened.list().unwrap().len(), 1);
}

#[test]
#[cfg(target_os = "macos")]
fn macos_ownership_conflicts_with_legacy_flock_in_both_directions() {
    let fixture = Fixture::new();
    let owner = Ownership::acquire(&fixture.path()).unwrap();
    let legacy = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(fixture.path())
        .unwrap();
    let error = fs2::FileExt::try_lock_exclusive(&legacy).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    drop(owner);
    fs2::FileExt::try_lock_exclusive(&legacy).unwrap();
    let error = Ownership::acquire(&fixture.path()).err().unwrap();
    assert_eq!(error.to_string(), "registry-already-owned");
    drop(legacy);
    Ownership::acquire(&fixture.path()).unwrap();
}

#[test]
#[cfg(target_os = "macos")]
fn registry_ownership_child() {
    use std::io::Read;

    let Some(root) = std::env::var_os("TELEX_TEST_REGISTRY_OWNER_ROOT") else {
        return;
    };
    let root = std::path::PathBuf::from(root);
    let _registry = Registry::open(&root.join("registry.sqlite"), 10_000, 10_000_000).unwrap();
    std::fs::write(root.join("owner-ready"), b"owned").unwrap();
    let mut release = [0];
    std::io::stdin().read_exact(&mut release).unwrap();
}

#[test]
#[cfg(target_os = "macos")]
fn macos_physical_registry_owner_excludes_other_processes_and_releases_on_kill() {
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    struct OwnerProcess(std::process::Child);
    impl Drop for OwnerProcess {
        fn drop(&mut self) {
            let cleanup = self.0.try_wait().and_then(|status| {
                if status.is_none() {
                    self.0.kill()?;
                    self.0.wait()?;
                }
                Ok(())
            });
            if !std::thread::panicking() {
                cleanup.expect("reap isolated registry owner");
            }
        }
    }

    let fixture = Fixture::new();
    fixture
        .open()
        .register(fixture.registration("persisted"), 1000)
        .unwrap();
    let binary = std::env::current_exe().unwrap();
    assert!(binary.is_absolute());
    let mut owner = OwnerProcess(
        Command::new(binary)
            .args(["--exact", "registry_v2::tests::registry_ownership_child"])
            .env("TELEX_TEST_REGISTRY_OWNER_ROOT", &fixture.root)
            .env("TELEX_HOME", fixture.root.join("home"))
            .env("TELEX_DB", fixture.root.join("telex.sqlite"))
            .env("TELEX_INSTALL_ROOT", fixture.root.join("install"))
            .env("LOCALAPPDATA", fixture.root.join("local"))
            .current_dir(&fixture.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while !fixture.root.join("owner-ready").exists() {
        assert!(
            owner.0.try_wait().unwrap().is_none(),
            "owner exited before ready"
        );
        assert!(Instant::now() < deadline, "owner did not become ready");
        std::thread::sleep(Duration::from_millis(10));
    }
    let hard_link = fixture.root.join("hard-link.sqlite");
    std::fs::hard_link(fixture.path(), &hard_link).unwrap();
    let symlink = fixture.root.join("symlink.sqlite");
    std::os::unix::fs::symlink(fixture.path(), &symlink).unwrap();
    let before = std::fs::read(fixture.path()).unwrap();
    for path in [fixture.path(), symlink, hard_link] {
        let error = Registry::open(&path, 1, 1).err().unwrap();
        assert_eq!(error.to_string(), "registry-already-owned");
    }
    assert_eq!(before, std::fs::read(fixture.path()).unwrap());
    owner.0.kill().unwrap();
    let status = owner.0.wait().unwrap();
    assert!(!status.success());
    let reopened = fixture.open();
    assert!(reopened.get("persisted").unwrap().is_some());
}

#[test]
fn staging_is_durable_and_fences_detector_and_all_unsafe_mutations() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    crate::staging::verify(&op).unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.state, json!({"cursor":1}));
    assert_eq!(watch.last_allocated_event_sequence, 1);
    assert_eq!(watch.last_committed_event_sequence, 0);
    assert_eq!(watch.eligibility, Eligibility::ReconciliationPending);
    assert!(registry.begin_attempt("watch", "runtime", 3000).is_err());
    for change in [
        Change::Pause,
        Change::Resume,
        Change::Update {
            registration: Box::new(fixture.registration("watch")),
            state: Some(Value::Null),
        },
    ] {
        assert_eq!(
            registry.change("watch", change, 3000).unwrap().refusal,
            Some(Refusal::PendingOperation)
        );
    }
    drop(registry);
    let mut registry = fixture.open();
    registry.start_runtime("restarted", 3000, |_| true).unwrap();
    let restored = registry.operation(&op.operation_id).unwrap().unwrap();
    assert_eq!(restored.envelope, op.envelope);
    assert_eq!(restored.recovery, op.recovery);
    assert_eq!(restored.proposed_state, op.proposed_state);
    assert_eq!(restored.status, OperationStatus::QueryRequired);
    assert!(!registry
        .reserve_recovery(&op.operation_id, true, false, 3000)
        .unwrap());
}

#[test]
fn durable_acceptance_alone_commits_even_without_attendance_push_or_consumption() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    registry
        .evidence(
            &op.operation_id,
            SendEvidence::send(Ok(accepted(&op))),
            3000,
        )
        .unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.state, json!({"cursor":2}));
    assert_eq!(watch.last_committed_event_sequence, 1);
    assert_eq!(watch.last_success_at, Some(op.attempt_now.clone()));
    assert_eq!(watch.health, Health::Ready);
    let repeat = fixture.staged(&mut registry, "watch", false);
    assert_eq!(repeat.event_sequence, 2);
    assert_ne!(repeat.event_id, op.event_id);
    registry
        .evidence(
            &repeat.operation_id,
            SendEvidence::send(Ok(accepted(&repeat))),
            4000,
        )
        .unwrap();
    assert_eq!(
        registry
            .get("watch")
            .unwrap()
            .unwrap()
            .recurrence
            .consecutive_identical_recurrences,
        2
    );
}

#[test]
fn acceptance_commit_failure_preserves_original_operation_for_restart_reconciliation() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", true);
    registry.fail_next_accept_commit = true;
    assert!(registry
        .evidence(
            &op.operation_id,
            SendEvidence::send(Ok(accepted(&op))),
            3000
        )
        .is_err());
    assert_eq!(
        registry.get("watch").unwrap().unwrap().state,
        json!({"cursor":1})
    );
    drop(registry);
    let mut registry = fixture.open();
    registry.start_runtime("next", 4000, |_| true).unwrap();
    let record = RecordedOperation {
        logical_store_id: op.recovery.logical_store_id.clone(),
        responsibility: op.recovery.responsibility.clone(),
        operation_id: op.recovery.operation_id.clone(),
        sender: op.envelope.sender.clone(),
        target: OperationTarget::Send {
            to: op.envelope.to.clone(),
            cc: Vec::new(),
        },
        payload_identity: op.recovery.payload_identity.clone(),
        retry_budget: op.envelope.retry_budget,
        outcome: RecordedOperationOutcome::Duplicate(accepted(&op)),
    };
    registry
        .evidence(
            &op.operation_id,
            SendEvidence::Reconciliation(Ok(OperationReconciliation::Recorded(Box::new(record)))),
            5000,
        )
        .unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.lifecycle, Lifecycle::Terminal);
    assert_eq!(watch.state, json!({"cursor":2}));
}

#[test]
fn unknown_and_retention_boundary_never_permit_resend_or_state_commit() {
    for evidence in [
        SendEvidence::ObservationCancelled,
        SendEvidence::send(Err(ApplicationClientError::Unavailable(
            "history unavailable".into(),
        ))),
        SendEvidence::Reconciliation(Ok(OperationReconciliation::RetentionBoundaryCrossed {
            staged_generation: Some(0),
            current_generation: 1,
        })),
    ] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        let op = fixture.staged(&mut registry, "watch", false);
        registry.evidence(&op.operation_id, evidence, 3000).unwrap();
        assert!(!registry
            .reserve_recovery(&op.operation_id, true, false, 4000)
            .unwrap());
        assert!(registry
            .reserve_recovery(&op.operation_id, false, false, 4000)
            .unwrap());
        registry
            .evidence(&op.operation_id, SendEvidence::ObservationCancelled, 5000)
            .unwrap();
        assert!(registry
            .reserve_recovery(&op.operation_id, false, false, 7000)
            .unwrap());
        registry
            .evidence(&op.operation_id, SendEvidence::ObservationCancelled, 8000)
            .unwrap();
        let watch = registry.get("watch").unwrap().unwrap();
        assert_eq!(
            watch.blocked_reason,
            Some(BlockedReason::ReceiptOutcomeUnresolved)
        );
        assert_eq!(watch.state, json!({"cursor":1}));
    }
}

#[test]
fn late_proof_requires_separate_finite_send_grant_and_preserves_activation() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    registry
        .evidence(&op.operation_id, SendEvidence::ObservationCancelled, 11_000)
        .unwrap();
    let before = registry.get("watch").unwrap().unwrap();
    assert_eq!(
        registry
            .change(
                "watch",
                Change::GrantSendRetry {
                    attempts: 1,
                    seconds: 10
                },
                12_000
            )
            .unwrap()
            .refusal,
        Some(Refusal::WrongRecoveryProof)
    );
    assert!(registry
        .change(
            "watch",
            Change::GrantReconciliation {
                attempts: 1,
                seconds: 10
            },
            12_000
        )
        .unwrap()
        .refusal
        .is_none());
    registry
        .evidence(&op.operation_id, not_recorded(&op), 13_000)
        .unwrap();
    let proved = registry.get("watch").unwrap().unwrap();
    assert_eq!(proved.lifecycle, Lifecycle::Paused);
    assert_eq!(
        proved.blocked_reason,
        Some(BlockedReason::SendRetryExhausted)
    );
    assert!(!registry
        .reserve_recovery(&op.operation_id, true, false, 13_000)
        .unwrap());
    assert!(registry
        .change(
            "watch",
            Change::GrantSendRetry {
                attempts: 1,
                seconds: 10
            },
            14_000
        )
        .unwrap()
        .refusal
        .is_none());
    assert!(registry
        .reserve_recovery(&op.operation_id, true, false, 14_000)
        .unwrap());
    let retry = registry.operation(&op.operation_id).unwrap().unwrap();
    assert_eq!(retry.envelope, op.envelope);
    assert_eq!(retry.recovery, op.recovery);
    assert_eq!(
        registry.get("watch").unwrap().unwrap().activated_at,
        before.activated_at
    );
    registry
        .evidence(&op.operation_id, rejected(false), 15_000)
        .unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::SendRetryExhausted)
    );
}

#[test]
fn permanent_rejection_requires_audited_close_and_never_reuses_sequence() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    registry
        .evidence(&op.operation_id, rejected(true), 3000)
        .unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::SendPermanentlyRejected)
    );
    assert_eq!(
        registry
            .change(
                "watch",
                Change::GrantSendRetry {
                    attempts: 1,
                    seconds: 1
                },
                4000
            )
            .unwrap()
            .refusal,
        Some(Refusal::WrongRecoveryProof)
    );
    assert!(registry
        .change("watch", Change::CloseNotAccepted, 4000)
        .unwrap()
        .refusal
        .is_none());
    assert!(registry
        .change("watch", Change::Resume, 5000)
        .unwrap()
        .refusal
        .is_none());
    let next = fixture.staged(&mut registry, "watch", false);
    assert_eq!(next.event_sequence, 2);
    assert_eq!(registry.events("watch", 100).unwrap().len(), 2);
    assert_eq!(
        registry.get("watch").unwrap().unwrap().state,
        json!({"cursor":1})
    );
}

#[test]
fn mismatched_store_operation_payload_and_nonaccepted_receipts_fail_closed() {
    for field in [
        "store",
        "operation",
        "payload",
        "sender",
        "recipient",
        "acceptance",
    ] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        let op = fixture.staged(&mut registry, "watch", false);
        let mut receipt = accepted(&op);
        match field {
            "store" => receipt.logical_store_id = LogicalStoreId("another".into()),
            "operation" => receipt.operation_id = OperationId("another".into()),
            "payload" => receipt.payload_identity.digest = "b".repeat(64),
            "sender" => receipt.sender = "another".into(),
            "recipient" => receipt.recipient = "another".into(),
            "acceptance" => receipt.axes.durable_acceptance = EvidenceState::Unknown,
            _ => unreachable!(),
        }
        registry
            .evidence(&op.operation_id, SendEvidence::send(Ok(receipt)), 3000)
            .unwrap();
        let watch = registry.get("watch").unwrap().unwrap();
        assert_eq!(watch.state, json!({"cursor":1}));
        assert_eq!(watch.last_committed_event_sequence, 0);
        assert_eq!(
            watch.blocked_reason,
            match field {
                "store" => Some(BlockedReason::LogicalStoreMismatch),
                "acceptance" => None,
                _ => Some(BlockedReason::OperationIdentityConflict),
            }
        );
    }
}

#[test]
fn removed_pending_operations_retain_identity_close_without_resurrection_and_never_reuse_ids() {
    for accept in [false, true] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        let op = fixture.staged(&mut registry, "watch", true);
        registry.change("watch", Change::Remove, 3000).unwrap();
        assert!(!registry
            .reserve_recovery(&op.operation_id, true, false, 4000)
            .unwrap());
        assert!(registry
            .reserve_recovery(&op.operation_id, false, true, 4000)
            .unwrap());
        registry
            .evidence(
                &op.operation_id,
                if accept {
                    SendEvidence::send(Ok(accepted(&op)))
                } else {
                    not_recorded(&op)
                },
                5000,
            )
            .unwrap();
        let watch = registry.get("watch").unwrap().unwrap();
        assert_eq!(watch.lifecycle, Lifecycle::Removed);
        assert!(watch.pending_operation_id.is_none());
        assert_eq!(
            registry
                .register(fixture.registration("watch"), 6000)
                .unwrap()
                .refusal,
            Some(Refusal::IdAlreadyAllocated)
        );
        assert_eq!(
            registry.events("watch", 10).unwrap()[0].envelope,
            op.envelope
        );
    }
}

#[test]
fn interrupted_attempts_require_containment_proof_and_do_not_allocate_events() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "old", 2000).unwrap();
    registry
        .containment(&attempt.id, json!({"fixture":"unproven"}))
        .unwrap();
    registry.start_runtime("new", 3000, |_| false).unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(
        watch.blocked_reason,
        Some(BlockedReason::OrphanContainmentUnproven)
    );
    assert_eq!(watch.last_allocated_event_sequence, 0);
    assert_eq!(watch.state, json!({"cursor":1}));
    assert_eq!(
        registry
            .change("watch", Change::Resume, 4000)
            .unwrap()
            .refusal,
        Some(Refusal::BlockedReasonUncorrected)
    );
    registry.recheck_containment("watch", |_| true).unwrap();
    assert!(registry
        .change("watch", Change::Resume, 5000)
        .unwrap()
        .refusal
        .is_none());
    assert_eq!(
        registry.attempts("watch", 10).unwrap()[0].outcome,
        AttemptOutcome::Interrupted
    );
}

#[test]
fn explicit_null_state_update_is_distinct_and_inflight_old_revision_cannot_commit() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "old", 2000).unwrap();
    let changed = registry
        .change(
            "watch",
            Change::Update {
                registration: Box::new(fixture.registration("watch")),
                state: Some(Value::Null),
            },
            3000,
        )
        .unwrap();
    assert_eq!(changed.watch.unwrap().registration_revision, 2);
    assert!(!registry.attempt_is_current(&attempt).unwrap());
    assert!(registry
        .finish_direct(&attempt.id, json!({"cursor":9}), false, 4000)
        .is_err());
    assert_eq!(registry.get("watch").unwrap().unwrap().state, Value::Null);
    registry
        .fail_attempt(
            &attempt.id,
            DiagnosticCategory::RuntimeInterrupted,
            "changed",
            4000,
        )
        .unwrap();
    registry
        .change(
            "watch",
            Change::Update {
                registration: Box::new(fixture.registration("watch")),
                state: None,
            },
            5000,
        )
        .unwrap();
    assert_eq!(registry.get("watch").unwrap().unwrap().state, Value::Null);
}

#[test]
fn v1_rows_are_preserved_but_never_eligible_or_reusable() {
    let fixture = Fixture::new();
    {
        let connection = Connection::open(fixture.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE watches(id TEXT PRIMARY KEY,state_json TEXT NOT NULL);
            INSERT INTO watches VALUES('old-watch','{\"cursor\":5}');",
            )
            .unwrap();
    }
    let mut registry = fixture.open();
    let old = registry.get("old-watch").unwrap().unwrap();
    assert_eq!(old.schema_version, 1);
    assert_eq!(
        old.blocked_reason,
        Some(BlockedReason::UnsupportedRegistrationVersion)
    );
    assert!(registry
        .begin_attempt("old-watch", "runtime", 1000)
        .is_err());
    assert_eq!(
        registry
            .register(fixture.registration("old-watch"), 1000)
            .unwrap()
            .refusal,
        Some(Refusal::IdAlreadyAllocated)
    );
    registry
        .register(fixture.registration("new-watch"), 1000)
        .unwrap();
    assert_eq!(registry.list().unwrap().len(), 2);
}

#[test]
fn legacy_removal_retains_opaque_state_tombstones_and_explicit_audit() {
    for raw in [
        r#"{"cursor":5}"#,
        r#"{"checksum":18446744073709551615}"#,
        r#"{"nested":[-9223372036854775808]}"#,
        r#"{"opaque":"\uffff"}"#,
    ] {
        let fixture = Fixture::new();
        let connection = Connection::open(fixture.path()).unwrap();
        connection
            .execute_batch("CREATE TABLE watches(id TEXT PRIMARY KEY,state_json TEXT NOT NULL);")
            .unwrap();
        connection
            .execute("INSERT INTO watches VALUES('old-watch',?1)", [raw])
            .unwrap();
        drop(connection);

        let mut registry = fixture.open();
        let mut expected = registry.get("old-watch").unwrap().unwrap();
        assert_eq!(expected.state, serde_json::from_str::<Value>(raw).unwrap());
        for change in [
            Change::Pause,
            Change::Resume,
            Change::Update {
                registration: Box::new(fixture.registration("old-watch")),
                state: None,
            },
            Change::GrantReconciliation {
                attempts: 1,
                seconds: 1,
            },
            Change::GrantSendRetry {
                attempts: 1,
                seconds: 1,
            },
            Change::CloseNotAccepted,
        ] {
            assert_eq!(
                registry.change("old-watch", change, 1000).unwrap().refusal,
                Some(Refusal::UnsupportedRegistrationVersion)
            );
        }
        let before_revision = registry.revision().unwrap();
        let removed = registry.change("old-watch", Change::Remove, 2000).unwrap();
        assert!(removed.refusal.is_none());
        let projected_audit = serde_json::to_value(removed.audit.as_ref().unwrap()).unwrap();
        assert_eq!(
            projected_audit,
            json!({
                "action": "remove",
                "priorRevision": 1,
                "resultingRevision": 1,
                "stateChanged": false,
                "stateHashStatus": "not-applicable",
                "stateHashReason": "unsupported-registration-version"
            })
        );
        assert!(projected_audit.get("oldStateHash").is_none());
        assert!(projected_audit.get("newStateHash").is_none());
        expected.lifecycle = Lifecycle::Removed;
        expected.eligibility = Eligibility::Inactive;
        expected.health = Health::Inactive;
        expected.blocked_reason = None;
        assert_eq!(
            serde_json::to_value(removed.watch.unwrap()).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(registry.revision().unwrap(), before_revision + 1);
        drop(registry);

        let mut registry = fixture.open();
        assert_eq!(
            serde_json::to_value(registry.get("old-watch").unwrap().unwrap()).unwrap(),
            serde_json::to_value(&expected).unwrap()
        );
        assert_eq!(
            registry
                .register(fixture.registration("old-watch"), 3000)
                .unwrap()
                .refusal,
            Some(Refusal::IdAlreadyAllocated)
        );
        assert!(registry
            .begin_attempt("old-watch", "runtime", 3000)
            .is_err());
        assert_eq!(
            registry
                .change("old-watch", Change::Remove, 3000)
                .unwrap()
                .refusal,
            Some(Refusal::InvalidLifecycle)
        );
        let retained: String = registry
            .connection
            .query_row(
                "SELECT state_json FROM watches WHERE id='old-watch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, raw);
        let audits: Vec<Value> = read_many(
            &registry.connection,
            "SELECT data FROM watcher_v2_audits WHERE watch_id='old-watch' AND action='remove' ORDER BY id",
            [],
        )
        .unwrap();
        assert_eq!(
            audits,
            vec![
                json!({
                    "revision": 1,
                    "priorRevision": 1,
                    "resultingRevision": 1,
                    "stateChanged": false,
                    "stateHashStatus": "not-applicable",
                    "stateHashReason": "unsupported-registration-version"
                }),
                json!({
                    "refusal": "invalid-lifecycle",
                    "priorRevision": 1,
                    "resultingRevision": 1
                })
            ]
        );
        let isolation: Vec<Value> = read_many(
            &registry.connection,
            "SELECT data FROM watcher_v2_audits WHERE watch_id='old-watch' AND action='isolate-v1'",
            [],
        )
        .unwrap();
        assert_eq!(isolation, vec![json!({"version": 1})]);
    }
}

#[test]
fn legacy_removal_rolls_back_when_audit_or_registry_revision_fails() {
    // A concurrent sibling spawn can retain an inherited registry descriptor
    // across drop/reopen. Exercise the real restart in its own test process.
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "registry_v2::tests::isolated_legacy_removal_rollback",
            "--ignored",
            "--nocapture",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(ROLLBACK_VERIFIED),
        "rollback child {}:\n{stdout}\n{}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
}

const ROLLBACK_VERIFIED: &str = "verified both durable legacy removal rollback cases";

#[test]
#[ignore = "invoked by the legacy removal rollback test in a separate process"]
fn isolated_legacy_removal_rollback() {
    for failure in [
        "CREATE TRIGGER fail_removal BEFORE INSERT ON watcher_v2_audits
         WHEN NEW.action='remove' BEGIN SELECT RAISE(ABORT,'audit-failed'); END;",
        "CREATE TRIGGER fail_removal BEFORE UPDATE OF revision ON watcher_v2_meta
         BEGIN SELECT RAISE(ABORT,'revision-failed'); END;",
    ] {
        let fixture = Fixture::new();
        let raw = r#"{"checksum":18446744073709551615}"#;
        let connection = Connection::open(fixture.path()).unwrap();
        connection
            .execute_batch("CREATE TABLE watches(id TEXT PRIMARY KEY,state_json TEXT NOT NULL);")
            .unwrap();
        connection
            .execute("INSERT INTO watches VALUES('old-watch',?1)", [raw])
            .unwrap();
        drop(connection);
        let mut registry = fixture.open();
        let mut original = registry.get("old-watch").unwrap().unwrap();
        original.registration_revision = 7;
        save_watch(&registry.connection, &original).unwrap();
        let before_revision = registry.revision().unwrap();
        let before_audits: Vec<Value> = read_many(
            &registry.connection,
            "SELECT data FROM watcher_v2_audits ORDER BY id",
            [],
        )
        .unwrap();
        registry.connection.execute_batch(failure).unwrap();
        let error = registry
            .change("old-watch", Change::Remove, 2000)
            .unwrap_err()
            .to_string();
        assert!(error.contains(if failure.contains("audit-failed") {
            "audit-failed"
        } else {
            "revision-failed"
        }));
        drop(registry);

        let mut registry = fixture.open();
        assert_eq!(
            serde_json::to_value(registry.get("old-watch").unwrap().unwrap()).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        assert_eq!(registry.revision().unwrap(), before_revision);
        let audits: Vec<Value> = read_many(
            &registry.connection,
            "SELECT data FROM watcher_v2_audits ORDER BY id",
            [],
        )
        .unwrap();
        assert_eq!(audits, before_audits);
        let retained: String = registry
            .connection
            .query_row(
                "SELECT state_json FROM watches WHERE id='old-watch'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(retained, raw);
        registry
            .connection
            .execute_batch("DROP TRIGGER fail_removal")
            .unwrap();
        let removed = registry.change("old-watch", Change::Remove, 3000).unwrap();
        assert!(removed.refusal.is_none());
        assert_eq!(removed.watch.unwrap().lifecycle, Lifecycle::Removed);
        assert_eq!(registry.revision().unwrap(), before_revision + 1);
        let audits: Vec<Value> = read_many(
            &registry.connection,
            "SELECT data FROM watcher_v2_audits WHERE action='remove'",
            [],
        )
        .unwrap();
        assert_eq!(
            audits,
            vec![json!({
                "revision": 7,
                "priorRevision": 7,
                "resultingRevision": 7,
                "stateChanged": false,
                "stateHashStatus": "not-applicable",
                "stateHashReason": "unsupported-registration-version"
            })]
        );
    }
    println!("{ROLLBACK_VERIFIED}");
}

#[test]
fn v2_mutations_require_valid_hashes_and_keep_existing_audit_shape() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let original = registry.get("watch").unwrap().unwrap();
    for state in [
        json!(u64::MAX),
        json!({"nested": [i64::MIN]}),
        json!("\u{ffff}"),
    ] {
        assert!(registry
            .change(
                "watch",
                Change::Update {
                    registration: Box::new(fixture.registration("watch")),
                    state: Some(state.clone()),
                },
                2000
            )
            .unwrap_err()
            .to_string()
            .contains("canonicalization-failed"));
        assert_eq!(
            serde_json::to_value(registry.get("watch").unwrap().unwrap()).unwrap(),
            serde_json::to_value(&original).unwrap()
        );
        let mut invalid = original.clone();
        invalid.state = state;
        save_watch(&registry.connection, &invalid).unwrap();
        assert!(registry
            .change("watch", Change::Remove, 2000)
            .unwrap_err()
            .to_string()
            .contains("canonicalization-failed"));
        assert_eq!(
            serde_json::to_value(registry.get("watch").unwrap().unwrap()).unwrap(),
            serde_json::to_value(&invalid).unwrap()
        );
        save_watch(&registry.connection, &original).unwrap();
        assert_eq!(registry.revision().unwrap(), 1);
    }
    registry
        .change(
            "watch",
            Change::Update {
                registration: Box::new(fixture.registration("watch")),
                state: Some(Value::Null),
            },
            3000,
        )
        .unwrap();
    registry.change("watch", Change::Remove, 4000).unwrap();
    let audits: Vec<Value> = read_many(
        &registry.connection,
        "SELECT data FROM watcher_v2_audits WHERE watch_id='watch' AND action IN ('update','remove') ORDER BY id",
        [],
    ).unwrap();
    assert_eq!(
        audits,
        vec![
            json!({
                "revision": 2,
                "priorRevision": 1,
                "resultingRevision": 2,
                "oldStateHash": hash_value(&original.state).unwrap(),
                "newStateHash": hash_value(&Value::Null).unwrap()
            }),
            json!({
                "revision": 2,
                "priorRevision": 2,
                "resultingRevision": 2,
                "oldStateHash": hash_value(&Value::Null).unwrap(),
                "newStateHash": hash_value(&Value::Null).unwrap()
            }),
        ]
    );
}

#[test]
fn management_mutations_return_durable_revision_and_state_evidence() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let registered = registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let registered = registered.audit.unwrap();
    assert_eq!(registered.action, "register");
    assert_eq!(registered.prior_revision, None);
    assert_eq!(registered.resulting_revision, Some(1));

    let updated = registry
        .change(
            "watch",
            Change::Update {
                registration: Box::new(fixture.registration("watch")),
                state: Some(Value::Null),
            },
            2000,
        )
        .unwrap();
    let audit = updated.audit.unwrap();
    assert_eq!(audit.action, "update");
    assert_eq!(audit.prior_revision, Some(1));
    assert_eq!(audit.resulting_revision, Some(2));
    assert_eq!(audit.state_changed, Some(true));
    assert_eq!(
        audit.old_state_hash,
        Some(hash_value(&json!({"cursor": 1})).unwrap())
    );
    assert_eq!(
        audit.new_state_hash,
        Some(hash_value(&Value::Null).unwrap())
    );
    let stored: Value = registry
        .connection
        .query_row(
            "SELECT data FROM watcher_v2_audits WHERE action='update'",
            [],
            |row| Ok(serde_json::from_str(&row.get::<_, String>(0)?).unwrap()),
        )
        .unwrap();
    assert_eq!(stored["priorRevision"], 1);
    assert_eq!(stored["resultingRevision"], 2);
    assert_eq!(stored["oldStateHash"], audit.old_state_hash.unwrap());
    assert_eq!(stored["newStateHash"], audit.new_state_hash.unwrap());

    let refused = registry.change("missing", Change::Pause, 3000).unwrap();
    let audit = refused.audit.unwrap();
    assert_eq!(audit.action, "pause");
    assert_eq!(audit.refusal, Some(Refusal::NotFound));
    assert_eq!(audit.prior_revision, None);
    assert_eq!(audit.resulting_revision, None);

    let before = registry.get("watch").unwrap().unwrap();
    let result = registry.recovery_result(&before).unwrap();
    let audit = result.audit.unwrap();
    assert_eq!(audit.action, "reconcile-now");
    assert_eq!(audit.state_changed, Some(false));
    assert_eq!(audit.prior_revision, Some(2));
    assert_eq!(audit.resulting_revision, Some(2));
}

#[test]
fn reconciliation_audit_persists_changed_and_unchanged_state_hashes() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let operation = fixture.staged(&mut registry, "watch", false);
    let before = registry.get("watch").unwrap().unwrap();
    let recorded = RecordedOperation {
        logical_store_id: operation.recovery.logical_store_id.clone(),
        responsibility: operation.recovery.responsibility.clone(),
        operation_id: operation.recovery.operation_id.clone(),
        sender: operation.envelope.sender.clone(),
        target: OperationTarget::Send {
            to: operation.envelope.to.clone(),
            cc: operation.envelope.cc.clone(),
        },
        payload_identity: operation.recovery.payload_identity.clone(),
        retry_budget: operation.envelope.retry_budget,
        outcome: RecordedOperationOutcome::Accepted(accepted(&operation)),
    };
    registry
        .evidence(
            &operation.operation_id,
            SendEvidence::Reconciliation(Ok(OperationReconciliation::Recorded(Box::new(recorded)))),
            3000,
        )
        .unwrap();
    let result = registry.recovery_result(&before).unwrap();
    assert_eq!(result.audit.unwrap().state_changed, Some(true));
    let after = registry.get("watch").unwrap().unwrap();
    assert_eq!(after.state, json!({"cursor": 2}));
    let result = registry.recovery_result(&after).unwrap();
    assert_eq!(result.audit.unwrap().state_changed, Some(false));
    let audits: Vec<Value> = read_many(
        &registry.connection,
        "SELECT data FROM watcher_v2_audits WHERE action='reconcile-now' ORDER BY id",
        [],
    )
    .unwrap();
    assert_eq!(
        audits,
        vec![
            json!({
                "priorRevision": 1,
                "resultingRevision": 1,
                "stateChanged": true,
                "oldStateHash": hash_value(&before.state).unwrap(),
                "newStateHash": hash_value(&after.state).unwrap()
            }),
            json!({
                "priorRevision": 1,
                "resultingRevision": 1,
                "stateChanged": false,
                "oldStateHash": hash_value(&after.state).unwrap(),
                "newStateHash": hash_value(&after.state).unwrap()
            }),
        ]
    );
}

#[test]
fn host_ownership_guard_outlives_the_runtime_until_endpoint_teardown() {
    let fixture = Fixture::new();
    let config =
        crate::RuntimeConfig::installed(fixture.path(), fixture.root.join("unused-install"));
    let (runtime, management) = crate::Runtime::open(config).unwrap();
    let ownership = runtime.retain_registry_ownership();
    drop(runtime);
    drop(management);
    assert!(Registry::open(&fixture.path(), 10_000, 10_000_000)
        .err()
        .unwrap()
        .to_string()
        .contains("registry-already-owned"));
    drop(ownership);
    fixture.open();
}

#[test]
fn retention_counts_scoped_bytes_and_global_history() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let empty = registry.retention(None).unwrap();
    assert_eq!((empty.rows, empty.bytes, empty.warning), (0, 0, false));
    assert_eq!(empty.compaction.unwrap().attempts, 0);

    let data = "\"\u{2603}\"";
    registry
        .connection
        .execute("INSERT INTO watcher_v2_watches VALUES('a',?1)", [data])
        .unwrap();
    registry
        .connection
        .execute_batch(
            "INSERT INTO watcher_v2_watches VALUES('b','{}');
             INSERT INTO watcher_v2_revisions VALUES('a',1,'{}');
             INSERT INTO watcher_v2_attempts VALUES('attempt','a',1,'{}');
             INSERT INTO watcher_v2_operations VALUES('op','a',1,'event','{}');
             INSERT INTO watcher_v2_operation_evidence VALUES(1,'op','a',1,'{}');
             INSERT INTO watcher_v2_audits VALUES(1,'a',1,'register','{}'),(2,NULL,2,'compact','{}');
             INSERT INTO watcher_v2_runtimes VALUES('runtime','{}');",
        )
        .unwrap();
    let mut total_bytes = data.len() as u64 + 8 * 2;
    for (id, attempts, runtimes) in [("a", 2, 0), ("b", 3, 0), ("", 0, 4)] {
        let stats = serde_json::to_string(&maintenance::CompactionStats {
            attempts,
            runtimes,
            ..Default::default()
        })
        .unwrap();
        registry
            .connection
            .execute(
                "INSERT INTO watcher_v2_compaction VALUES(?1,1,?2)",
                params![id, stats],
            )
            .unwrap();
        total_bytes += stats.len() as u64;
        if id == "a" {
            registry.warning_bytes = (data.len() + 5 * 2 + stats.len()) as u64;
        }
    }

    let a = registry.retention(Some("a")).unwrap();
    assert_eq!(
        (a.rows, a.bytes, a.warning),
        (7, registry.warning_bytes, true)
    );
    let stats = a.compaction.unwrap();
    assert_eq!((stats.attempts, stats.runtimes), (2, 0));
    let b = registry.retention(Some("b")).unwrap();
    assert_eq!((b.rows, b.warning), (2, false));
    assert_eq!(b.compaction.unwrap().attempts, 3);
    let missing = registry.retention(Some("missing")).unwrap();
    assert_eq!(
        (missing.rows, missing.bytes, missing.warning),
        (0, 0, false)
    );
    assert_eq!(missing.compaction.unwrap().attempts, 0);

    registry.warning_rows = 12;
    registry.warning_bytes = total_bytes + 1;
    let all = registry.retention(None).unwrap();
    assert_eq!((all.rows, all.bytes, all.warning), (12, total_bytes, true));
    let stats = all.compaction.unwrap();
    assert_eq!((stats.attempts, stats.runtimes), (5, 4));
}

#[test]
fn retention_counts_large_operation_bytes_without_reading_overflow_pages() {
    fn take_cache_misses(connection: &Connection) -> i32 {
        let (mut misses, mut high) = (0, 0);
        // SAFETY: the connection remains open and both outputs live for this call.
        let result = unsafe {
            rusqlite::ffi::sqlite3_db_status(
                connection.handle(),
                rusqlite::ffi::SQLITE_DBSTATUS_CACHE_MISS,
                &mut misses,
                &mut high,
                1,
            )
        };
        assert_eq!(result, rusqlite::ffi::SQLITE_OK);
        misses
    }

    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let data = serde_json::to_string(&"\u{2603}".repeat(120_000)).unwrap();
    // Keep overflow pages in the WAL so direct file reads can't bypass the pager.
    registry
        .connection
        .execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0; PRAGMA cache_size=8;")
        .unwrap();
    registry
        .connection
        .execute(
            "INSERT INTO watcher_v2_operations VALUES('op','watch',1,'event',?1)",
            [&data],
        )
        .unwrap();
    let first = registry.tick_retention().unwrap();
    assert_eq!((first.rows, first.bytes), (1, data.len() as u64));
    registry
        .connection
        .execute(
            "UPDATE watcher_v2_operations SET data=?1",
            [format!("  {data}")],
        )
        .unwrap();
    take_cache_misses(&registry.connection);
    for retained in [
        registry.tick_retention().unwrap(),
        registry.retention(None).unwrap(),
        registry.retention(Some("watch")).unwrap(),
    ] {
        assert_eq!((retained.rows, retained.bytes), (1, data.len() as u64 + 2));
    }
    // One payload read alone would need more than 80 default 4 KiB pages.
    let misses = take_cache_misses(&registry.connection);
    assert!(misses < 64, "retention loaded {misses} pages");
}

#[test]
fn tick_retention_skips_only_unchanged_history_and_recounts_runtime_bytes() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let mut health = registry.start_runtime("runtime", 1000, |_| true).unwrap();
    registry
        .connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4096)
             INSERT INTO watcher_v2_audits SELECT n,NULL,n,'test','{}' FROM seq;",
        )
        .unwrap();
    let before = registry.tick_retention().unwrap();
    health.diagnostics.push(RuntimeDiagnostic::RetentionWarning);
    registry.save_runtime(&health).unwrap();
    let bytes = 4096 * 2 + serde_json::to_vec(&health).unwrap().len() as u64;
    assert!(before.bytes < bytes);
    registry.warning_bytes = bytes;

    // A full history scan exceeds this VM budget; a tick hit must not.
    registry.connection.progress_handler(4096, Some(|| true));
    let hit = registry.tick_retention().unwrap();
    assert_eq!((hit.rows, hit.bytes, hit.warning), (4097, bytes, true));
    assert!(registry.retention(None).is_err());

    // A same-size edit still invalidates, even across a successful runtime save.
    registry
        .connection
        .execute("UPDATE watcher_v2_audits SET data='[]' WHERE id=1", [])
        .unwrap();
    registry.save_runtime(&health).unwrap();
    assert!(registry.tick_retention().is_err());
    registry
        .connection
        .progress_handler(0, None::<fn() -> bool>);
    assert_eq!(registry.tick_retention().unwrap().bytes, bytes);
    let other = Connection::open(fixture.path()).unwrap();
    other
        .execute("UPDATE watcher_v2_audits SET data='{}' WHERE id=1", [])
        .unwrap();
    registry.connection.progress_handler(4096, Some(|| true));
    assert!(registry.tick_retention().is_err());
}

#[test]
fn tick_retention_never_publishes_uncommitted_or_replaced_history() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    assert_eq!(registry.tick_retention().unwrap().rows, 0);
    registry.connection.execute_batch("BEGIN").unwrap();
    audit(&registry.connection, None, "test", &json!({})).unwrap();
    assert_eq!(registry.tick_retention().unwrap().rows, 1);
    registry.connection.execute_batch("ROLLBACK").unwrap();
    assert_eq!(registry.tick_retention().unwrap().rows, 0);

    registry
        .connection
        .execute_batch("BEGIN; INSERT INTO watcher_v2_audits VALUES(1,NULL,1,'test','{}'); COMMIT;")
        .unwrap();
    assert_eq!(registry.tick_retention().unwrap().rows, 1);
    drop(registry);
    std::fs::rename(fixture.path(), fixture.root.join("old.sqlite")).unwrap();
    assert_eq!(fixture.open().tick_retention().unwrap().rows, 0);
}

#[test]
fn tick_retention_pins_one_snapshot_during_an_external_commit() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .connection
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             INSERT INTO watcher_v2_watches VALUES('old','{}');
             WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4096)
             INSERT INTO watcher_v2_attempts SELECT n,'old',n,'{}' FROM seq;",
        )
        .unwrap();
    let mut writer = Some(Connection::open(fixture.path()).unwrap());
    // Commit between the watches and audits scans. A mixed snapshot would
    // count both the removed watch and its replacement audit.
    registry.connection.progress_handler(
        4096,
        Some(move || {
            if let Some(writer) = writer.take() {
                writer
                    .execute_batch(
                        "BEGIN; DELETE FROM watcher_v2_watches;
                         INSERT INTO watcher_v2_audits VALUES(1,NULL,1,'test','[1]'); COMMIT;",
                    )
                    .unwrap();
            }
            false
        }),
    );
    let first = registry.tick_retention().unwrap();
    registry
        .connection
        .progress_handler(0, None::<fn() -> bool>);
    let next = registry.tick_retention().unwrap();
    assert_eq!((first.rows, first.bytes), (4097, 8194));
    assert_eq!((next.rows, next.bytes), (4097, 8195));
}

#[test]
fn tick_retention_does_not_wait_twice_for_an_exclusive_writer() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static WAITS: AtomicUsize = AtomicUsize::new(0);
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry.tick_retention().unwrap();
    registry
        .connection
        .busy_handler(Some(|_| {
            WAITS.fetch_add(1, Ordering::Relaxed);
            false
        }))
        .unwrap();
    let writer = Connection::open(fixture.path()).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE").unwrap();
    let error = registry.tick_retention().unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<rusqlite::Error>()
            .unwrap()
            .sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy)
    );
    assert_eq!(WAITS.load(Ordering::Relaxed), 1);
}

#[test]
fn tick_retention_rescans_when_the_external_version_is_unavailable() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    assert_eq!(registry.tick_retention().unwrap().rows, 0);
    registry.connection.authorizer(Some(|ctx: AuthContext<'_>| {
        if matches!(ctx.action, AuthAction::Pragma { .. }) {
            Authorization::Deny
        } else {
            Authorization::Allow
        }
    }));
    let writer = Connection::open(fixture.path()).unwrap();
    for rows in 1..=2 {
        audit(&writer, None, "test", &json!({})).unwrap();
        assert_eq!(registry.tick_retention().unwrap().rows, rows);
    }
}

#[test]
fn tick_retention_does_not_exempt_trigger_writes_from_runtime_saves() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let health = registry.start_runtime("runtime", 1000, |_| true).unwrap();
    registry
        .connection
        .execute_batch(
            "CREATE TRIGGER runtime_audit AFTER UPDATE ON watcher_v2_runtimes BEGIN
               INSERT INTO watcher_v2_audits VALUES(NULL,NULL,1,'test','{}');
             END;",
        )
        .unwrap();
    assert_eq!(registry.tick_retention().unwrap().rows, 1);
    registry.save_runtime(&health).unwrap();
    assert_eq!(registry.tick_retention().unwrap().rows, 2);
}

#[test]
fn scoped_retention_skips_unrelated_attempts_and_compaction() {
    let fixture = Fixture::new();
    let registry = fixture.open();
    registry
        .connection
        .execute_batch(
            "WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<4096)
             INSERT INTO watcher_v2_attempts SELECT n,'other-'||n,n,'{}' FROM seq;",
        )
        .unwrap();
    registry
        .connection
        .execute(
            "INSERT INTO watcher_v2_compaction SELECT watch_id,1,?1 FROM watcher_v2_attempts",
            [serde_json::to_string(&maintenance::CompactionStats::default()).unwrap()],
        )
        .unwrap();
    // Interrupt any statement that does enough VM work to scan unrelated history.
    registry.connection.progress_handler(4096, Some(|| true));
    let retention = registry
        .retention(Some("missing"))
        .expect("scoped retention should not scan unrelated history");
    assert_eq!(retention.rows, 0);
    assert_eq!(retention.compaction.unwrap().attempts, 0);
}

#[test]
fn cadence_coalesces_missed_ticks_and_retention_has_positive_warning_thresholds() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "runtime", 2000).unwrap();
    registry.coalesce(9000).unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert!(watch.suppressed_due_count >= 5);
    assert!(watch.coalesced_due);
    registry
        .finish_direct(&attempt.id, watch.state, false, 9000)
        .unwrap();
    assert!(registry.get("watch").unwrap().unwrap().coalesced_due);
    let retention = registry.retention(Some("watch")).unwrap();
    assert!(retention.rows > 0 && retention.bytes > 0);
    assert!(retention.warning_rows > 0 && retention.warning_bytes > 0);
}

#[test]
fn pause_then_resume_cannot_accept_a_cancelled_attempt_even_at_the_same_wall_clock() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "runtime", 1000).unwrap();
    registry.change("watch", Change::Pause, 1000).unwrap();
    registry.change("watch", Change::Resume, 1000).unwrap();
    assert!(!registry.attempt_is_current(&attempt).unwrap());
    assert!(registry
        .finish_direct(&attempt.id, Value::Null, false, 1000)
        .is_err());
    assert!(registry.begin_attempt("watch", "runtime", 1000).is_err());
}

#[test]
fn clock_adjustment_preserves_attempt_time_and_resume_preserves_last_success() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 3000)
        .unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "runtime", 2000).unwrap();
    registry
        .finish_direct(&attempt.id, Value::Null, false, 1000)
        .unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.last_success_at, Some(timestamp(2000)));
    assert_eq!(watch.activated_at, timestamp(3000));
    registry.change("watch", Change::Pause, 1000).unwrap();
    registry.change("watch", Change::Resume, 500).unwrap();
    let watch = registry.get("watch").unwrap().unwrap();
    assert_eq!(watch.activated_at, timestamp(500));
    assert_eq!(watch.last_success_at, Some(timestamp(2000)));
}

#[test]
fn removed_transient_rejection_is_retained_as_rejection_not_absence() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    registry.change("watch", Change::Remove, 3000).unwrap();
    registry
        .evidence(&op.operation_id, rejected(false), 4000)
        .unwrap();
    assert_eq!(
        registry
            .operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .status,
        OperationStatus::RemovedRejected
    );
    assert_eq!(
        registry
            .receipt_evidence(&op.operation_id, 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn recovery_deadline_expires_even_when_sender_is_unavailable() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let op = fixture.staged(&mut registry, "watch", false);
    assert!(!registry.expire_recovery(&op.operation_id, 11000).unwrap());
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::SendRetryExhausted)
    );
    assert_eq!(
        registry
            .operation(&op.operation_id)
            .unwrap()
            .unwrap()
            .send_budget
            .used,
        0
    );
}

#[test]
fn a_future_registry_version_is_refused_before_schema_mutation() {
    let fixture = Fixture::new();
    let connection = Connection::open(fixture.path()).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE watcher_v2_meta(singleton INTEGER PRIMARY KEY, version INTEGER);
        INSERT INTO watcher_v2_meta VALUES(1,4);",
        )
        .unwrap();
    drop(connection);
    let before = std::fs::read(fixture.path()).unwrap();
    assert!(Registry::open(&fixture.path(), 1, 1)
        .err()
        .unwrap()
        .to_string()
        .contains("unsupported-registry-version"));
    assert_eq!(before, std::fs::read(fixture.path()).unwrap());
}

#[test]
fn restoring_the_original_store_allows_only_explicit_audited_resume() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    assert!(registry.bind_store("watch", "store-a").unwrap());
    assert!(!registry.bind_store("watch", "store-b").unwrap());
    assert_eq!(
        registry
            .change("watch", Change::Resume, 2000)
            .unwrap()
            .refusal,
        Some(Refusal::BlockedReasonUncorrected)
    );
    assert!(registry.bind_store("watch", "store-a").unwrap());
    let restored = registry.get("watch").unwrap().unwrap();
    assert_eq!(restored.lifecycle, Lifecycle::Paused);
    assert_eq!(restored.health, Health::Inactive);
    assert_eq!(restored.blocked_reason, None);
    assert_eq!(restored.activated_at, timestamp(1000));
    assert_eq!(restored.logical_store_id.as_deref(), Some("store-a"));
    assert_eq!(
        restored.observed_logical_store_id.as_deref(),
        Some("store-a")
    );
    let observations: u64 = registry
        .connection
        .query_row(
            "SELECT count(*) FROM watcher_v2_audits WHERE action='store-binding-observed'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(observations, 3);
    let resumed = registry.change("watch", Change::Resume, 3000).unwrap();
    assert_eq!(resumed.refusal, None);
    assert_eq!(resumed.watch.unwrap().lifecycle, Lifecycle::Active);
}

#[test]
fn store_observations_cannot_demote_terminal_or_removed_watches() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    registry
        .register(fixture.registration("watch"), 1000)
        .unwrap();
    registry.bind_store("watch", "store-a").unwrap();
    let (_, attempt) = registry.begin_attempt("watch", "runtime", 2000).unwrap();
    registry
        .finish_direct(&attempt.id, Value::Null, true, 3000)
        .unwrap();
    assert!(!registry.bind_store("watch", "store-b").unwrap());
    let terminal = registry.get("watch").unwrap().unwrap();
    assert_eq!(terminal.lifecycle, Lifecycle::Terminal);
    assert_eq!(terminal.eligibility, Eligibility::Inactive);
    assert_eq!(terminal.health, Health::Inactive);
    assert_eq!(terminal.blocked_reason, None);
    registry.change("watch", Change::Remove, 4000).unwrap();
    registry.bind_store("watch", "store-b").unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().lifecycle,
        Lifecycle::Removed
    );
}

#[test]
fn containment_and_store_fences_must_both_clear_before_resume() {
    for restore_store_first in [true, false] {
        let fixture = Fixture::new();
        let mut registry = fixture.open();
        registry
            .register(fixture.registration("watch"), 1000)
            .unwrap();
        registry.bind_store("watch", "store-a").unwrap();
        let (_, attempt) = registry.begin_attempt("watch", "old", 2000).unwrap();
        registry
            .containment(&attempt.id, json!({"fixture":"unproven"}))
            .unwrap();
        registry.start_runtime("new", 3000, |_| false).unwrap();
        registry.bind_store("watch", "store-b").unwrap();
        assert_eq!(
            registry.get("watch").unwrap().unwrap().blocked_reason,
            Some(BlockedReason::OrphanContainmentUnproven)
        );
        assert_eq!(
            registry
                .change("watch", Change::Resume, 4000)
                .unwrap()
                .refusal,
            Some(Refusal::BlockedReasonUncorrected)
        );
        if restore_store_first {
            registry.bind_store("watch", "store-a").unwrap();
            assert_eq!(
                registry.get("watch").unwrap().unwrap().blocked_reason,
                Some(BlockedReason::OrphanContainmentUnproven)
            );
        }
        registry.recheck_containment("watch", |_| true).unwrap();
        if !restore_store_first {
            assert_eq!(
                registry.get("watch").unwrap().unwrap().blocked_reason,
                Some(BlockedReason::LogicalStoreMismatch)
            );
            assert_eq!(
                registry
                    .change("watch", Change::Resume, 4000)
                    .unwrap()
                    .refusal,
                Some(Refusal::BlockedReasonUncorrected)
            );
            registry.bind_store("watch", "store-a").unwrap();
        }
        assert_eq!(
            registry.get("watch").unwrap().unwrap().lifecycle,
            Lifecycle::Paused
        );
        assert_eq!(
            registry
                .change("watch", Change::Resume, 5000)
                .unwrap()
                .refusal,
            None
        );
    }
}

#[test]
fn store_observations_preserve_pending_recovery_and_rejection_fences() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let operation = fixture.staged(&mut registry, "watch", false);
    registry
        .evidence(
            &operation.operation_id,
            SendEvidence::ObservationCancelled,
            11000,
        )
        .unwrap();
    registry.bind_store("watch", "wrong-store").unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::ReceiptOutcomeUnresolved)
    );
    registry.bind_store("watch", "store-1").unwrap();
    let restored = registry.get("watch").unwrap().unwrap();
    assert_eq!(
        restored.blocked_reason,
        Some(BlockedReason::ReceiptOutcomeUnresolved)
    );
    assert_eq!(
        restored.pending_operation_id.as_deref(),
        Some(operation.operation_id.as_str())
    );
    assert_eq!(
        registry
            .change("watch", Change::Resume, 12000)
            .unwrap()
            .refusal,
        Some(Refusal::PendingOperation)
    );
    assert_eq!(
        registry
            .change(
                "watch",
                Change::GrantReconciliation {
                    attempts: 1,
                    seconds: 10
                },
                12000
            )
            .unwrap()
            .refusal,
        None
    );
}

#[test]
fn restoring_a_pending_store_mismatch_does_not_bypass_receipt_recovery() {
    let fixture = Fixture::new();
    let mut registry = fixture.open();
    let operation = fixture.staged(&mut registry, "watch", false);
    registry.bind_store("watch", "wrong-store").unwrap();
    registry.bind_store("watch", "store-1").unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::LogicalStoreMismatch)
    );
    registry
        .evidence(&operation.operation_id, not_recorded(&operation), 3000)
        .unwrap();
    assert_eq!(
        registry.get("watch").unwrap().unwrap().blocked_reason,
        Some(BlockedReason::SendRetryExhausted)
    );
}
