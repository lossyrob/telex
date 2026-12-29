#![cfg(all(feature = "postgres", feature = "sqlite"))]

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use telex::application_client::{
    ApplicationClient, ApplicationClientConfig, ApplicationClientError, ApplicationResponsibility,
    LogicalStoreId, OperationId, PayloadIdentity, RecordedOperationOutcome, RecoveryHandle,
    SendRequest,
};
use telex::backend::postgres::{make_tls, sanitize_ident, PgBackend};
use telex::backend::Backend;
use telex::daemon::test_support::{
    registered_epoch, send_request, OnDeliverObservation, TestDaemon,
};
use telex::daemon_ipc::{self as proto, Request, Response, WatchPidSpec};
use telex::model::{
    now_ms, ApplicationMessageOperation, ApplicationOperationBegin, ApplicationRecordScope,
    Attention, DeliveryOutcome, Disposition, NewApplicationOperation, NewMessage, RetentionPolicy,
};
use telex::profiles::{self, BackendProfile, ConfigFile};

static ENV_LOCK: Mutex<()> = Mutex::new(());

#[path = "fixtures/credential_command_helpers.rs"]
mod credential_helpers;

#[path = "fixtures/pg_latency_proxy.rs"]
mod pg_latency_proxy;

#[path = "fixtures/attendance_receipts.rs"]
mod attendance_receipts;

#[tokio::test]
async fn cross_daemon_receipts_follow_shared_postgres_lease() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip("cross_daemon_receipts_follow_shared_postgres_lease") else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_receipts_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .unwrap();
    let profile = BackendProfile {
        kind: "postgres".into(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".into()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".into()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let mut alias = profile.clone();
    alias.url = Some(pg_url_with_application_name(&url, "receipt-recipient"));
    let sender_store = profiles::store_key(&profile, None);
    let recipient_store = profiles::store_key(&alias, None);
    assert_ne!(sender_store, recipient_store);
    let config = ConfigFile {
        default: None,
        backends: BTreeMap::from([("sender".into(), profile), ("recipient".into(), alias)]),
    };
    let config_path = write_temp_config("receipts", &config);
    let previous_config = std::env::var_os("TELEX_CONFIG");
    std::env::set_var("TELEX_CONFIG", &config_path);
    let result = tokio::spawn(async move {
        let sender = TestDaemon::new("receipt-sender");
        let recipient = TestDaemon::new("receipt-recipient");
        attendance_receipts::attendance_receipts(
            &sender,
            &recipient,
            &sender_store,
            &recipient_store,
        )
        .await;
        let single = TestDaemon::new("receipt-profile-aliases");
        attendance_receipts::attendance_receipts(&single, &single, &sender_store, &recipient_store)
            .await;
    })
    .await;
    restore_env("TELEX_CONFIG", previous_config);
    admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    std::fs::remove_file(config_path).unwrap();
    result.unwrap();
}

#[tokio::test]
async fn application_client_schema_v3_operation_smoke() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip("application_client_schema_v3_operation_smoke") else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_app_client_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .unwrap();
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    let backend = PgBackend::connect_with(cfg.clone(), Some(&schema))
        .await
        .unwrap();
    backend.init_schema().await.unwrap();
    let store_id = backend.logical_store_id().await.unwrap();
    let operation = NewApplicationOperation {
        logical_store_id: store_id,
        application_responsibility: "postgres-smoke".into(),
        operation_id: "operation-1".into(),
        operation_kind: "send".into(),
        sender: "postgres:sender".into(),
        recipients_json: r#"["postgres:target"]"#.into(),
        payload_fingerprint: "fingerprint".into(),
        retry_budget: 1,
        created_at_ms: now_ms(),
    };
    assert!(matches!(
        backend
            .begin_application_operation(&operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::Started(_)
    ));
    assert!(matches!(
        backend
            .begin_application_operation(&operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::Replay(existing)
            if existing.payload_fingerprint == operation.payload_fingerprint
    ));
    let mut mismatched_operation = operation.clone();
    mismatched_operation.payload_fingerprint = "different-fingerprint".into();
    assert!(matches!(
        backend
            .begin_application_operation(&mismatched_operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::FingerprintMismatch(existing)
            if existing.payload_fingerprint == operation.payload_fingerprint
    ));
    assert_eq!(
        backend
            .complete_application_operation(
                &operation.logical_store_id,
                &operation.application_responsibility,
                &operation.operation_id,
                "accepted",
                Some("{}"),
                None,
            )
            .await
            .unwrap()
            .state,
        "accepted"
    );
    let parent = backend
        .insert_message(&NewMessage {
            from_addr: Some("postgres:target".into()),
            to_addr: "postgres:sender".into(),
            kind: "request".into(),
            attention: Attention::Background,
            body: "parent".into(),
            sent_at_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap();
    let reply_operation = NewApplicationOperation {
        logical_store_id: operation.logical_store_id.clone(),
        application_responsibility: "postgres-smoke".into(),
        operation_id: "reply-operation".into(),
        operation_kind: "reply".into(),
        sender: "postgres:sender".into(),
        recipients_json: format!("[{},[]]", parent.id),
        payload_fingerprint: "reply-fingerprint".into(),
        retry_budget: 1,
        created_at_ms: now_ms(),
    };
    assert!(matches!(
        backend
            .begin_application_operation(&reply_operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::Started(_)
    ));
    let metadata = r#"{"urn:test:opaque":{"value":"postgres"}}"#;
    let reply = backend
        .insert_application_message(
            &NewMessage {
                parent_id: Some(parent.id),
                from_addr: Some("postgres:sender".into()),
                to_addr: "postgres:target".into(),
                kind: "reply".into(),
                attention: Attention::Background,
                body: "reply".into(),
                metadata: Some(metadata.into()),
                sent_at_ms: now_ms(),
                ..Default::default()
            },
            &ApplicationMessageOperation {
                logical_store_id: reply_operation.logical_store_id.clone(),
                application_responsibility: reply_operation.application_responsibility.clone(),
                operation_id: reply_operation.operation_id.clone(),
                payload_fingerprint: reply_operation.payload_fingerprint.clone(),
            },
        )
        .await
        .unwrap();
    assert_eq!(reply.metadata.as_deref(), Some(metadata));
    assert!(backend
        .thread_messages(parent.thread_id)
        .await
        .unwrap()
        .iter()
        .any(|message| message.id == reply.id && message.metadata.as_deref() == Some(metadata)));

    let comparable_digest = "c".repeat(64);
    let pending_operation = NewApplicationOperation {
        logical_store_id: operation.logical_store_id.clone(),
        application_responsibility: "postgres-public-client".into(),
        operation_id: "public-reconcile".into(),
        operation_kind: "send".into(),
        sender: "postgres:sender".into(),
        recipients_json: r#"["postgres:target"]"#.into(),
        payload_fingerprint: comparable_digest.clone(),
        retry_budget: 1,
        created_at_ms: now_ms(),
    };
    assert!(matches!(
        backend
            .begin_application_operation(&pending_operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::Started(_)
    ));
    let other_responsibility_operation = NewApplicationOperation {
        application_responsibility: "postgres-other-client".into(),
        ..pending_operation.clone()
    };
    assert!(matches!(
        backend
            .begin_application_operation(&other_responsibility_operation)
            .await
            .unwrap(),
        ApplicationOperationBegin::Started(_)
    ));
    let shared_operation_deltas: Vec<_> = backend
        .state_deltas(0, 10_000)
        .await
        .unwrap()
        .into_iter()
        .filter(|delta| {
            delta.axis == "operation"
                && delta
                    .payload_json
                    .contains("\"operation_id\":\"public-reconcile\"")
        })
        .collect();
    assert_eq!(shared_operation_deltas.len(), 2);
    assert_ne!(
        shared_operation_deltas[0].entity_id,
        shared_operation_deltas[1].entity_id
    );
    assert!(shared_operation_deltas.iter().any(|delta| {
        delta
            .payload_json
            .contains("\"application_responsibility\":\"postgres-public-client\"")
    }));
    assert!(shared_operation_deltas.iter().any(|delta| {
        delta
            .payload_json
            .contains("\"application_responsibility\":\"postgres-other-client\"")
    }));
    backend
        .insert_application_message(
            &NewMessage {
                from_addr: Some("postgres:sender".into()),
                to_addr: "postgres:target".into(),
                kind: "note".into(),
                attention: Attention::Background,
                body: "public reconcile".into(),
                sent_at_ms: now_ms(),
                ..Default::default()
            },
            &ApplicationMessageOperation {
                logical_store_id: pending_operation.logical_store_id.clone(),
                application_responsibility: pending_operation.application_responsibility.clone(),
                operation_id: pending_operation.operation_id.clone(),
                payload_fingerprint: comparable_digest.clone(),
            },
        )
        .await
        .unwrap();
    let config = ConfigFile {
        default: Some("pg-public-client".into()),
        backends: BTreeMap::from([(
            "pg-public-client".into(),
            BackendProfile {
                kind: "postgres".into(),
                path: None,
                url: Some(url.clone()),
                auth: Some("password".into()),
                password_env: std::env::var_os("TELEX_PG_PASSWORD")
                    .filter(|pw| !pw.is_empty())
                    .map(|_| "TELEX_PG_PASSWORD".into()),
                password_command: None,
                schema: Some(schema.clone()),
                entra_cred: None,
                entra_scope: None,
            },
        )]),
    };
    let config_path = write_temp_config("application-client-public", &config);
    let previous_config = std::env::var_os("TELEX_CONFIG");
    std::env::set_var("TELEX_CONFIG", &config_path);
    let client = ApplicationClient::connect(ApplicationClientConfig {
        responsibility: ApplicationResponsibility("postgres-public-client".into()),
        backend: Some("pg-public-client".into()),
        db_override: None,
    })
    .await
    .unwrap();
    let missing_reference = client
        .prepare_send(&SendRequest {
            operation_id: OperationId("postgres-not-recorded".into()),
            sender: "postgres:sender".into(),
            to: "postgres:target".into(),
            cc: Vec::new(),
            kind: "note".into(),
            attention: "background".into(),
            requires_disposition: false,
            subject: None,
            body: "not submitted".into(),
            metadata: None,
            retry_budget: 0,
        })
        .await
        .unwrap();
    assert!(matches!(
        client
            .reconcile_operation(&missing_reference)
            .await
            .unwrap(),
        telex::application_client::OperationReconciliation::NotRecorded(evidence)
            if evidence.operation_id.0 == "postgres-not-recorded"
                && evidence.logical_store_id == *client.logical_store_id()
    ));
    let other_cleanup_operation = NewApplicationOperation {
        logical_store_id: pending_operation.logical_store_id.clone(),
        application_responsibility: "postgres-other-client".into(),
        operation_id: "postgres-other-cleanup-boundary".into(),
        operation_kind: "send".into(),
        sender: "postgres:other".into(),
        recipients_json: r#"["postgres:target"]"#.into(),
        payload_fingerprint: "e".repeat(64),
        retry_budget: 0,
        created_at_ms: 1,
    };
    backend
        .begin_application_operation(&other_cleanup_operation)
        .await
        .unwrap();
    backend
        .complete_application_operation(
            &other_cleanup_operation.logical_store_id,
            &other_cleanup_operation.application_responsibility,
            &other_cleanup_operation.operation_id,
            "rejected",
            Some("{}"),
            None,
        )
        .await
        .unwrap();
    backend
        .cleanup_application_records(
            &ApplicationRecordScope {
                logical_store_id: other_cleanup_operation.logical_store_id.clone(),
                application_responsibility: other_cleanup_operation
                    .application_responsibility
                    .clone(),
            },
            RetentionPolicy {
                completed_before_ms: i64::MAX,
                max_delete: 1,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        client
            .reconcile_operation(&missing_reference)
            .await
            .unwrap(),
        telex::application_client::OperationReconciliation::NotRecorded(_)
    ));
    let cleanup_operation = NewApplicationOperation {
        logical_store_id: pending_operation.logical_store_id.clone(),
        application_responsibility: pending_operation.application_responsibility.clone(),
        operation_id: "postgres-cleanup-boundary".into(),
        operation_kind: "send".into(),
        sender: "postgres:sender".into(),
        recipients_json: r#"["postgres:target"]"#.into(),
        payload_fingerprint: "d".repeat(64),
        retry_budget: 0,
        created_at_ms: 1,
    };
    backend
        .begin_application_operation(&cleanup_operation)
        .await
        .unwrap();
    backend
        .complete_application_operation(
            &cleanup_operation.logical_store_id,
            &cleanup_operation.application_responsibility,
            &cleanup_operation.operation_id,
            "rejected",
            Some("{}"),
            None,
        )
        .await
        .unwrap();
    backend
        .cleanup_application_records(
            &ApplicationRecordScope {
                logical_store_id: cleanup_operation.logical_store_id.clone(),
                application_responsibility: cleanup_operation.application_responsibility.clone(),
            },
            RetentionPolicy {
                completed_before_ms: i64::MAX,
                max_delete: 1,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        client
            .reconcile_operation(&missing_reference)
            .await
            .unwrap(),
        telex::application_client::OperationReconciliation::RetentionBoundaryCrossed {
            staged_generation: Some(0),
            current_generation: 1,
        }
    ));
    let noncomparable = RecoveryHandle {
        logical_store_id: LogicalStoreId(pending_operation.logical_store_id.clone()),
        responsibility: ApplicationResponsibility(
            pending_operation.application_responsibility.clone(),
        ),
        operation_id: OperationId(pending_operation.operation_id.clone()),
        payload_identity: PayloadIdentity {
            algorithm: "sha256".into(),
            digest: comparable_digest.clone(),
            comparable: false,
        },
        retention_generation: None,
    };
    assert!(matches!(
        client.reconcile_operation(&noncomparable).await,
        Err(ApplicationClientError::OperationMismatch { .. })
    ));
    assert_eq!(
        backend
            .application_operation(
                &pending_operation.logical_store_id,
                &pending_operation.application_responsibility,
                &pending_operation.operation_id,
            )
            .await
            .unwrap()
            .unwrap()
            .state,
        "pending"
    );
    let comparable = RecoveryHandle {
        payload_identity: PayloadIdentity {
            algorithm: "sha256".into(),
            digest: comparable_digest,
            comparable: true,
        },
        ..noncomparable
    };
    let telex::application_client::OperationReconciliation::Recorded(reconciled) =
        client.reconcile_operation(&comparable).await.unwrap()
    else {
        panic!("expected recorded operation");
    };
    assert!(matches!(
        reconciled.outcome,
        RecordedOperationOutcome::Accepted(_)
    ));

    let daemon = TestDaemon::new("pg-oversized-delivery-progress");
    let store_key = profiles::store_key(config.backends.get("pg-public-client").unwrap(), None);
    assert!(matches!(
        daemon
            .register(&store_key, "pg-receiver-session", "pg-frame-recipient")
            .await,
        Response::Registered { .. }
    ));
    let oversized_id = backend
        .insert_message(&NewMessage {
            from_addr: Some("pg-frame-sender".into()),
            to_addr: "pg-frame-recipient".into(),
            kind: "note".into(),
            attention: Attention::Background,
            body: "x".repeat(proto::MAX_JSONL_FRAME_BYTES + 1),
            sent_at_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    let following_id = backend
        .insert_message(&NewMessage {
            from_addr: Some("pg-frame-sender".into()),
            to_addr: "pg-frame-recipient".into(),
            kind: "note".into(),
            attention: Attention::Background,
            body: "following".into(),
            sent_at_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap()
        .id;
    assert!(matches!(
        daemon
            .wait(
                &store_key,
                "pg-receiver-session",
                "pg-frame-recipient",
                1_000,
            )
            .await,
        Response::DeliveryQuarantined {
            message_id,
            ref recipient,
            serialized_bytes,
            max_bytes,
            may_continue: true,
        } if message_id == oversized_id
            && recipient == "pg-frame-recipient"
            && serialized_bytes > max_bytes
    ));
    assert!(backend
        .dispositions_for(oversized_id)
        .await
        .unwrap()
        .iter()
        .any(|disposition| {
            disposition.recipient == "pg-frame-recipient"
                && disposition.state == Disposition::Rejected.as_str()
                && disposition.by_principal.as_deref() == Some("daemon")
                && disposition.origin.as_deref() == Some("daemon-quarantine")
                && disposition.note.as_deref().is_some_and(|note| {
                    note.contains("serialized_bytes=") && note.contains("max_bytes=")
                })
        }));
    let quarantine_deltas = backend.state_delta_page(0, 1_000).await.unwrap();
    for kind in ["acknowledgment", "disposition"] {
        assert!(quarantine_deltas.deltas.iter().any(|delta| {
            delta.axis == kind
                && delta
                    .payload_json
                    .contains("\"evidence\":\"daemon-quarantine\"")
                && delta.payload_json.contains("\"by_principal\":\"daemon\"")
        }));
    }
    assert!(matches!(
        daemon
            .request(Request::Detach {
                store_key: store_key.clone(),
                session_id: "pg-receiver-session".into(),
                address: "pg-frame-recipient".into(),
            })
            .await,
        Response::Ack { .. }
    ));
    let original_instance_id = daemon.instance_id().to_string();
    drop(daemon);
    let restarted = TestDaemon::new("pg-oversized-delivery-progress-restart");
    assert_ne!(restarted.instance_id(), original_instance_id);
    assert!(matches!(
        restarted
            .register(&store_key, "pg-receiver-session", "pg-frame-recipient")
            .await,
        Response::Registered { .. }
    ));
    let restarted_backend = restarted.backend(&store_key).await.unwrap();
    assert!(restarted_backend
        .dispositions_for(oversized_id)
        .await
        .unwrap()
        .iter()
        .any(|disposition| {
            disposition.recipient == "pg-frame-recipient"
                && disposition.state == Disposition::Rejected.as_str()
                && disposition.by_principal.as_deref() == Some("daemon")
                && disposition.origin.as_deref() == Some("daemon-quarantine")
        }));
    assert!(matches!(
        restarted
            .wait(
                &store_key,
                "pg-receiver-session",
                "pg-frame-recipient",
                1_000,
            )
            .await,
        Response::Message { id, .. } if id == following_id
    ));

    for (suffix, version) in [("v3_no_origin", 3), ("v2_upgrade", 2)] {
        let repair_schema = sanitize_ident(&format!(
            "tx_or_{}_{}_{}",
            suffix,
            std::process::id(),
            now_ms()
        ))
        .unwrap();
        admin_exec(
            &cfg,
            &format!(
                "CREATE SCHEMA {repair_schema};
                 CREATE TABLE {repair_schema}.dispositions (
                    id bigserial PRIMARY KEY,
                    message_id bigint NOT NULL,
                    recipient text NOT NULL,
                    state text NOT NULL,
                    note text,
                    by_principal text,
                    at_ms bigint NOT NULL
                 );
                 CREATE TABLE {repair_schema}.telex_schema_version (
                    singleton integer NOT NULL DEFAULT 1 UNIQUE,
                    version bigint NOT NULL
                 );
                 INSERT INTO {repair_schema}.telex_schema_version(singleton, version)
                 VALUES (1, {version});"
            ),
        )
        .await
        .unwrap();
        let repaired = PgBackend::connect_with(cfg.clone(), Some(&repair_schema))
            .await
            .unwrap();
        repaired.init_schema().await.unwrap();
        repaired
            .insert_disposition(99, "recipient", "handled", None, Some("application"))
            .await
            .unwrap();
        assert_eq!(repaired.dispositions_for(99).await.unwrap()[0].origin, None);
        drop(repaired);
        admin_exec(
            &cfg,
            &format!("DROP SCHEMA IF EXISTS {repair_schema} CASCADE"),
        )
        .await
        .unwrap();
    }
    restore_env("TELEX_CONFIG", previous_config);
    drop(client);
    drop(backend);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
}

fn pg_url_or_skip(test_name: &str) -> Option<String> {
    let require = std::env::var("TELEX_PG_REQUIRE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    match std::env::var("TELEX_PG_URL") {
        Ok(url) if !url.trim().is_empty() => Some(url),
        _ => {
            assert!(
                !require,
                "TELEX_PG_REQUIRE is set but TELEX_PG_URL is unset/empty; refusing to skip {test_name}"
            );
            eprintln!("[daemon-postgres] TELEX_PG_URL not set; skipping {test_name}");
            None
        }
    }
}

fn restore_env(key: &str, value: Option<std::ffi::OsString>) {
    match value {
        Some(value) => std::env::set_var(key, value),
        None => std::env::remove_var(key),
    }
}

async fn admin_exec(cfg: &tokio_postgres::Config, sql: &str) -> anyhow::Result<()> {
    let (client, connection) = cfg.connect(make_tls()?).await?;
    let handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    let res = client.batch_execute(sql).await;
    drop(client);
    let _ = handle.await;
    res?;
    Ok(())
}

fn pg_config(url: &str) -> tokio_postgres::Config {
    let mut cfg: tokio_postgres::Config = url
        .parse()
        .expect("TELEX_PG_URL must be a libpq URI or key=value DSN");
    if let Ok(pw) = std::env::var("TELEX_PG_PASSWORD") {
        if !pw.is_empty() {
            cfg.password(pw);
        }
    }
    cfg
}

fn pg_url_with_application_name(url: &str, application_name: &str) -> String {
    if url.starts_with("postgres://") || url.starts_with("postgresql://") {
        let separator = if url.contains('?') { '&' } else { '?' };
        format!("{url}{separator}application_name={application_name}")
    } else {
        format!("{url} application_name={application_name}")
    }
}

fn write_temp_config(name: &str, config: &ConfigFile) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "telex-daemon-pg-{name}-config-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&root).expect("create temp config dir");
    let config_path = root.join("config.toml");
    std::fs::write(
        &config_path,
        toml::to_string_pretty(config).expect("serialize config"),
    )
    .expect("write temp config");
    config_path
}

async fn insert_message(backend: &Arc<dyn Backend>, to: &str) -> i64 {
    backend
        .insert_message(&NewMessage {
            parent_id: None,
            from_addr: Some("sender".to_string()),
            to_addr: to.to_string(),
            cc: None,
            kind: "note".to_string(),
            attention: Attention::Background,
            requires_disposition: false,
            subject: None,
            body: "hello from postgres daemon test".to_string(),
            metadata: None,
            sent_at_ms: now_ms(),
        })
        .await
        .expect("insert message")
        .id
}

async fn insert_cc_message(backend: &Arc<dyn Backend>, to: &str, cc: &str) -> i64 {
    backend
        .insert_message(&NewMessage {
            parent_id: None,
            from_addr: Some("sender".to_string()),
            to_addr: to.to_string(),
            cc: Some(cc.to_string()),
            kind: "note".to_string(),
            attention: Attention::Background,
            requires_disposition: false,
            subject: None,
            body: "hello cc from postgres daemon test".to_string(),
            metadata: None,
            sent_at_ms: now_ms(),
        })
        .await
        .expect("insert cc message")
        .id
}

fn record_stdin_argv(path: &std::path::Path) -> Vec<String> {
    let path = path.to_string_lossy().to_string();
    #[cfg(windows)]
    {
        let escaped = path.replace('\'', "''");
        vec![
            "powershell".into(),
            "-NoProfile".into(),
            "-Command".into(),
            format!(
                "[IO.File]::WriteAllText('{escaped}', [Console]::In.ReadToEnd(), [Text.UTF8Encoding]::new($false))"
            ),
        ]
    }
    #[cfg(unix)]
    {
        vec!["tee".into(), path]
    }
}

#[cfg(windows)]
#[test]
#[ignore = "native CC handler invoked by the daemon with a descriptor on stdin"]
fn postgres_cc_retry_handler() {
    let root = PathBuf::from(std::env::var_os("TELEX_CONFIG").expect("isolated config"))
        .with_file_name("cc-retry");
    // Claim an invocation before reading stdin, independently of the descriptor's contents.
    let stage = ["first-1", "second", "first-retry"]
        .into_iter()
        .find(
            |name| match std::fs::File::create_new(root.join(format!("{name}.entered"))) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => false,
                Err(_) => panic!("cannot record handler entry"),
            },
        )
        .expect("unexpected extra CC invocation");
    let descriptor: serde_json::Value =
        serde_json::from_reader(std::io::stdin().lock()).expect("parse CC descriptor");
    let parsed = root.join(format!("{stage}.parsed"));
    let projection = serde_json::json!({
        "message_id": descriptor["message_id"].as_i64(),
        "delivery_role": descriptor["delivery_role"].as_str().filter(|role| *role == "cc"),
    });
    std::fs::write(&parsed, projection.to_string()).unwrap();
    let body = if stage == "second" {
        "second cc"
    } else {
        "first cc"
    };
    assert!(descriptor["body"] == body, "unexpected CC order or body");
    if stage != "second" {
        let count = root.join("first.count");
        let previous = match std::fs::read_to_string(&count) {
            Ok(text) => text.parse::<u32>().unwrap(),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(_) => panic!("cannot read CC count"),
        };
        let temp = root.join("first.count.tmp");
        std::fs::write(&temp, (previous + 1).to_string()).unwrap();
        std::fs::rename(temp, count).unwrap();
    }
    std::fs::rename(parsed, root.join(format!("{stage}.json"))).unwrap();
    if stage == "first-1" {
        std::process::exit(1);
    }
}

fn fail_first_then_record_argv(root: &std::path::Path) -> Vec<String> {
    std::fs::create_dir_all(root).expect("create handler root");
    #[cfg(windows)]
    {
        vec![
            std::env::current_exe()
                .unwrap()
                .into_os_string()
                .into_string()
                .unwrap(),
            "--ignored".into(),
            "--exact".into(),
            "postgres_cc_retry_handler".into(),
            "--test-threads=1".into(),
        ]
    }
    #[cfg(unix)]
    {
        let script = root.join("handler.sh");
        std::fs::write(
            &script,
            r#"
root="$1"
mkdir -p "$root"
input="$(cat)"
if printf '%s' "$input" | grep -q '"body":"first cc"'; then
  count_file="$root/first.count"
  count=0
  if [ -f "$count_file" ]; then
    count="$(cat "$count_file")"
  fi
  count=$((count + 1))
  printf '%s\n' "$count" > "$count_file"
  attempt_path="$root/first-$count.json"
  printf '%s\n' "$input" > "$attempt_path"
  if [ "$count" -eq 1 ]; then
    exit 1
  fi
  cp "$attempt_path" "$root/first-retry.json"
  exit 0
fi
if printf '%s' "$input" | grep -q '"body":"second cc"'; then
  printf '%s\n' "$input" > "$root/second.json"
  exit 0
fi
printf '%s\n' "$input" > "$root/unexpected.json"
exit 0
"#,
        )
        .expect("write handler script");
        vec![
            "sh".into(),
            script.to_string_lossy().to_string(),
            root.to_string_lossy().to_string(),
        ]
    }
}

#[tokio::test]
async fn postgres_application_detach_intent_round_trip() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip("postgres_application_detach_intent_round_trip") else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_app_detach_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .unwrap();
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    let backend = PgBackend::connect_with(cfg.clone(), Some(&schema))
        .await
        .unwrap();
    backend.init_schema().await.unwrap();
    let claimed = match backend
        .claim_epoch_lease("postgres:detach", "owner", 15)
        .await
        .unwrap()
    {
        telex::model::EpochClaimResult::Claimed(claimed) => claimed,
        other => panic!("expected claim, got {other:?}"),
    };
    assert!(backend
        .release_epoch_lease_for_application_detach(
            "postgres:detach",
            "owner",
            claimed.lease_epoch,
            "postgres-application",
            "runtime",
            "bidirectional",
            "ApplicationDetach",
        )
        .await
        .unwrap());
    let intent = backend
        .application_detach_intent("postgres-application", "postgres:detach")
        .await
        .unwrap()
        .expect("application detach intent");
    assert_eq!(intent.runtime_id, "runtime");
    assert_eq!(
        backend
            .application_detach_intents("postgres-application")
            .await
            .unwrap(),
        vec![intent]
    );
    backend
        .clear_application_detach_intent("postgres-application", "postgres:detach")
        .await
        .unwrap();
    assert!(backend
        .application_detach_intent("postgres-application", "postgres:detach")
        .await
        .unwrap()
        .is_none());

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn postgres_concurrent_operation_duplicates_return_replay() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip("postgres_concurrent_operation_duplicates_return_replay") else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_app_operation_race_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .unwrap();
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    let first = Arc::new(
        PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .unwrap(),
    );
    first.init_schema().await.unwrap();
    let second = Arc::new(
        PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .unwrap(),
    );
    let operation = Arc::new(NewApplicationOperation {
        logical_store_id: first.logical_store_id().await.unwrap(),
        application_responsibility: "postgres-race".into(),
        operation_id: "same-operation".into(),
        operation_kind: "send".into(),
        sender: "postgres:sender".into(),
        recipients_json: r#"["postgres:target"]"#.into(),
        payload_fingerprint: "a".repeat(64),
        retry_budget: 1,
        created_at_ms: now_ms(),
    });
    let barrier = Arc::new(tokio::sync::Barrier::new(3));
    let first_task = {
        let backend = first.clone();
        let operation = operation.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            backend.begin_application_operation(&operation).await
        })
    };
    let second_task = {
        let backend = second.clone();
        let operation = operation.clone();
        let barrier = barrier.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            backend.begin_application_operation(&operation).await
        })
    };
    barrier.wait().await;
    let results = [first_task.await.unwrap(), second_task.await.unwrap()];
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Ok(ApplicationOperationBegin::Started(_))))
            .count(),
        1
    );
    assert_eq!(
        results
            .iter()
            .filter(|result| matches!(result, Ok(ApplicationOperationBegin::Replay(_))))
            .count(),
        1
    );

    let snapshot_operation = NewApplicationOperation {
        operation_id: "snapshot-operation".into(),
        ..operation.as_ref().clone()
    };
    let scope = ApplicationRecordScope {
        logical_store_id: snapshot_operation.logical_store_id.clone(),
        application_responsibility: snapshot_operation.application_responsibility.clone(),
    };
    let snapshot_barrier = Arc::new(tokio::sync::Barrier::new(2));
    let creator = {
        let backend = first.clone();
        let barrier = snapshot_barrier.clone();
        let operation = snapshot_operation.clone();
        tokio::spawn(async move {
            barrier.wait().await;
            backend.begin_application_operation(&operation).await
        })
    };
    snapshot_barrier.wait().await;
    let snapshot = second
        .application_operation_snapshot(&scope, &snapshot_operation.operation_id)
        .await
        .unwrap();
    assert!(creator.await.unwrap().is_ok());
    assert_eq!(snapshot.retention_generation, 0);
    if let Some(record) = snapshot.operation {
        assert_eq!(record.operation_id, snapshot_operation.operation_id);
    }
    assert!(second
        .application_operation_snapshot(&scope, &snapshot_operation.operation_id)
        .await
        .unwrap()
        .operation
        .is_some());

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn postgres_operation_replay_racing_cleanup_stays_typed() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip("postgres_operation_replay_racing_cleanup_stays_typed") else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_app_replay_cleanup_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .unwrap();
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
    let replay_backend = Arc::new(
        PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .unwrap(),
    );
    replay_backend.init_schema().await.unwrap();
    let cleanup_backend = Arc::new(
        PgBackend::connect_with(cfg.clone(), Some(&schema))
            .await
            .unwrap(),
    );
    let logical_store_id = replay_backend.logical_store_id().await.unwrap();
    let scope = ApplicationRecordScope {
        logical_store_id: logical_store_id.clone(),
        application_responsibility: "postgres-race".into(),
    };

    for index in 0..32 {
        let operation = NewApplicationOperation {
            logical_store_id: logical_store_id.clone(),
            application_responsibility: scope.application_responsibility.clone(),
            operation_id: format!("cleanup-race-{index}"),
            operation_kind: "send".into(),
            sender: "postgres:sender".into(),
            recipients_json: r#"["postgres:target"]"#.into(),
            payload_fingerprint: "a".repeat(64),
            retry_budget: 1,
            created_at_ms: 1,
        };
        assert!(matches!(
            replay_backend
                .begin_application_operation(&operation)
                .await
                .unwrap(),
            ApplicationOperationBegin::Started(_)
        ));
        replay_backend
            .complete_application_operation(
                &operation.logical_store_id,
                &operation.application_responsibility,
                &operation.operation_id,
                "rejected",
                Some("{}"),
                None,
            )
            .await
            .unwrap();

        let barrier = Arc::new(tokio::sync::Barrier::new(3));
        let replay = {
            let backend = replay_backend.clone();
            let operation = operation.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                backend.begin_application_operation(&operation).await
            })
        };
        let cleanup = {
            let backend = cleanup_backend.clone();
            let scope = scope.clone();
            let barrier = barrier.clone();
            tokio::spawn(async move {
                barrier.wait().await;
                backend
                    .cleanup_application_records(
                        &scope,
                        RetentionPolicy {
                            completed_before_ms: i64::MAX,
                            max_delete: 1,
                        },
                    )
                    .await
            })
        };
        barrier.wait().await;
        let replay = replay
            .await
            .unwrap()
            .expect("replay/cleanup race must remain typed");
        cleanup.await.unwrap().unwrap();
        assert!(matches!(
            replay,
            ApplicationOperationBegin::Replay(_) | ApplicationOperationBegin::Started(_)
        ));
    }

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .unwrap();
}

async fn wait_for_file(path: &std::path::Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}

#[tokio::test]
async fn postgres_future_schema_version_fails_closed_before_mutation() {
    let Some(url) = pg_url_or_skip("postgres_future_schema_version_fails_closed_before_mutation")
    else {
        return;
    };
    let cfg = pg_config(&url);
    let schema = sanitize_ident(&format!(
        "telex_future_schema_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");
    admin_exec(
        &cfg,
        &format!(
            "CREATE SCHEMA {schema};
             CREATE TABLE {schema}.telex_schema_version(
                singleton integer NOT NULL DEFAULT 1 UNIQUE,
                version bigint NOT NULL
             );
             INSERT INTO {schema}.telex_schema_version(singleton, version) VALUES (1, 999);"
        ),
    )
    .await
    .expect("seed future schema version");

    let backend = PgBackend::connect_with(cfg.clone(), Some(&schema))
        .await
        .expect("connect future schema backend");
    let err = backend.init_schema().await.unwrap_err();
    assert!(
        err.to_string().contains("newer than supported"),
        "unexpected error: {err:#}"
    );

    let (client, connection) = cfg
        .connect(make_tls().expect("tls"))
        .await
        .expect("connect");
    let handle = tokio::spawn(async move {
        let _ = connection.await;
    });
    let addresses_exists: bool = client
        .query_one(
            &format!("SELECT to_regclass('{schema}.addresses') IS NOT NULL"),
            &[],
        )
        .await
        .expect("query addresses table")
        .get(0);
    assert!(
        !addresses_exists,
        "future schema gate must fail before creating ordinary telex tables"
    );
    drop(client);
    let _ = handle.await;

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
}

#[tokio::test]
async fn postgres_profile_resolution_ambiguous_fails_closed() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let prior_config = std::env::var_os("TELEX_CONFIG");
    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some("postgres://postgres:one@example.invalid/postgres".to_string()),
        auth: Some("password".to_string()),
        password_env: None,
        password_command: None,
        schema: Some("telex_ambiguous".to_string()),
        entra_cred: None,
        entra_scope: None,
    };
    let mut profile_two = profile.clone();
    profile_two.url = Some("postgres://postgres:two@example.invalid/postgres".to_string());
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-one".to_string(), profile);
    backends.insert("pg-two".to_string(), profile_two);
    let config_path = write_temp_config(
        "ambiguous",
        &ConfigFile {
            default: Some("pg-one".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-ambiguous");
    let response = daemon.register(&store_key, "s1", "addr:a").await;
    assert!(
        matches!(response, Response::Error { ref code, ref message, .. }
            if code == proto::ERROR_UNSUPPORTED && message.contains("ambiguous Postgres backend profiles")),
        "ambiguous profile resolution must fail closed before connecting, got {response:?}"
    );

    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

#[tokio::test]
async fn postgres_wake_on_cc_delivers_live_cc_without_replay() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_wake_on_cc_delivers_live_cc_without_replay") else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_wake_cc_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-wake-cc-test".to_string(), profile);
    let config_path = write_temp_config(
        "wake-cc",
        &ConfigFile {
            default: Some("pg-wake-cc-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-wake-cc");
    registered_epoch(&daemon, &store_key, "primary", "addr:primary").await;
    registered_epoch(&daemon, &store_key, "observer", "addr:observer").await;
    let backend = daemon.backend(&store_key).await.expect("backend");
    let historical = insert_cc_message(&backend, "addr:primary", "addr:observer").await;

    let default_wait = daemon
        .wait(&store_key, "observer", "addr:observer", 1)
        .await;
    assert!(
        matches!(default_wait, Response::Timeout),
        "historical/default CC must remain pull-only, got {default_wait:?}"
    );

    let waiter = {
        let daemon = daemon.clone();
        let store_key = store_key.clone();
        tokio::spawn(async move {
            daemon
                .request(Request::Wait {
                    store_key,
                    session_id: "observer".to_string(),
                    address: "addr:observer".to_string(),
                    attention: None,
                    min_attention: None,
                    wake_on_cc: true,
                    timeout_ms: Some(1_000),
                    waiter_pid: Some(std::process::id()),
                    waiter_start_time: telex::session_watch::capture_process_start_time(
                        std::process::id(),
                    ),
                })
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(25)).await;
    let live = insert_cc_message(&backend, "addr:primary", "addr:observer").await;

    let delivered = waiter.await.expect("waiter");
    assert!(
        matches!(
            delivered,
            Response::Message {
                id,
                ref delivery_role,
                requires_disposition_for_current_recipient,
                ..
            } if id == live && delivery_role == "cc" && !requires_disposition_for_current_recipient
        ),
        "wake-on-cc should deliver live CC {live} and not historical {historical}, got {delivered:?}"
    );
    let rearm = daemon
        .request(Request::Wait {
            store_key: store_key.clone(),
            session_id: "observer".to_string(),
            address: "addr:observer".to_string(),
            attention: None,
            min_attention: None,
            wake_on_cc: true,
            timeout_ms: Some(1),
            waiter_pid: Some(std::process::id()),
            waiter_start_time: telex::session_watch::capture_process_start_time(std::process::id()),
        })
        .await;
    assert!(
        matches!(rearm, Response::Timeout),
        "wake-on-cc should not replay the delivered CC row, got {rearm:?}"
    );

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

#[tokio::test]
async fn postgres_on_deliver_wake_on_cc_pushes_live_cc_without_replay() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_on_deliver_wake_on_cc_pushes_live_cc_without_replay")
    else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_push_cc_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-push-cc-test".to_string(), profile);
    let config_path = write_temp_config(
        "push-cc",
        &ConfigFile {
            default: Some("pg-push-cc-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-push-cc");
    registered_epoch(&daemon, &store_key, "sender", "addr:sender").await;
    let output = std::env::temp_dir().join(format!(
        "telex-pg-push-cc-{}-{}.json",
        std::process::id(),
        now_ms()
    ));
    let _ = std::fs::remove_file(&output);

    let historical = daemon
        .request(send_request(
            &store_key,
            "sender",
            Some("addr:sender"),
            "addr:primary",
            Some("addr:observer"),
            "historical cc",
        ))
        .await;
    assert!(
        matches!(historical, Response::Sent { .. }),
        "historical send failed: {historical:?}"
    );

    let register = Request::Register {
        store_key: store_key.clone(),
        address: "addr:observer".to_string(),
        session_id: "observer".to_string(),
        occupant: "observer".to_string(),
        description: Some("observer push cc".to_string()),
        scope: None,
        tags: None,
        watch_pids: vec![WatchPidSpec::anchor(std::process::id())],
        replace_watch_pids: false,
        recovery: false,
        on_deliver: Some(record_stdin_argv(&output)),
        replace_on_deliver: false,
        on_deliver_wake_on_cc: true,
    };
    assert!(matches!(
        daemon.request(register).await,
        Response::Registered { .. }
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(
        !output.exists(),
        "historical CC must not replay after push wake registration"
    );

    let live = daemon
        .request(send_request(
            &store_key,
            "sender",
            Some("addr:sender"),
            "addr:primary",
            Some("addr:observer"),
            "live cc",
        ))
        .await;
    let live_id = match live {
        Response::Sent { receipt } => receipt.id,
        other => panic!("live send failed: {other:?}"),
    };
    assert!(
        wait_for_file(&output, Duration::from_secs(10)).await,
        "live CC should be pushed through on-deliver"
    );
    let descriptor: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&output).unwrap()).unwrap();
    assert_eq!(descriptor["message_id"], live_id);
    assert_eq!(descriptor["address"], "addr:observer");
    assert_eq!(descriptor["delivery_role"], "cc");
    assert_eq!(descriptor["primary_to"], "addr:primary");
    assert_eq!(
        descriptor["requires_disposition_for_current_recipient"],
        false
    );

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    let _ = std::fs::remove_file(&output);
    restore_env("TELEX_CONFIG", prior_config);
}

async fn expect_cc_attempt(
    daemon: &TestDaemon,
    store_key: &str,
    root: &std::path::Path,
    stage: &str,
    id: i64,
    expected: OnDeliverObservation,
) {
    let deadline = Instant::now() + Duration::from_secs(10);
    let observe = || daemon.on_deliver_observation(store_key, "observer", "addr:observer", id);
    let mut observed = observe();
    while observed != expected && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
        observed = observe();
    }
    let timed_out = Instant::now() >= deadline;
    let published = root.join(format!("{stage}.json"));
    let entered = if cfg!(windows) {
        root.join(format!("{stage}.entered")).exists()
    } else {
        published.exists() || root.join("unexpected.json").exists()
    };
    let (published, bytes) = match std::fs::read(published) {
        Ok(bytes) => (true, Some(bytes)),
        Err(_) => {
            // Only diagnose the staging file. It must never satisfy publication.
            (
                false,
                std::fs::read(root.join(format!("{stage}.parsed"))).ok(),
            )
        }
    };
    let descriptor = bytes.and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok());
    let id_matches = descriptor.as_ref().is_some_and(|d| d["message_id"] == id);
    let cc = descriptor
        .as_ref()
        .is_some_and(|d| d["delivery_role"] == "cc");
    let count = std::fs::read_to_string(root.join("first.count"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    let expected_count = if stage == "first-retry" { 2 } else { 1 };
    assert!(
        !timed_out && observed == expected && entered && published && id_matches && cc && count == Some(expected_count),
        "{stage}: expected {expected:?}, observed {observed:?}; timed_out={timed_out}, entered={entered}, parsed={}, id_matches={id_matches}, cc={cc}, published={published}, first_count={count:?}",
        descriptor.is_some(),
    );
}

#[tokio::test]
async fn postgres_on_deliver_failed_cc_retry_survives_later_accepted_cc() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) =
        pg_url_or_skip("postgres_on_deliver_failed_cc_retry_survives_later_accepted_cc")
    else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_push_cc_retry_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-push-cc-retry-test".to_string(), profile);
    let config_path = write_temp_config(
        "push-cc-retry",
        &ConfigFile {
            default: Some("pg-push-cc-retry-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-push-cc-retry");
    registered_epoch(&daemon, &store_key, "sender", "addr:sender").await;
    let output_root = config_path.with_file_name("cc-retry");

    let register = Request::Register {
        store_key: store_key.clone(),
        address: "addr:observer".to_string(),
        session_id: "observer".to_string(),
        occupant: "observer".to_string(),
        description: Some("observer push cc retry".to_string()),
        scope: None,
        tags: None,
        watch_pids: vec![WatchPidSpec::anchor(std::process::id())],
        replace_watch_pids: false,
        recovery: false,
        on_deliver: Some(fail_first_then_record_argv(&output_root)),
        replace_on_deliver: false,
        on_deliver_wake_on_cc: true,
    };
    assert!(matches!(
        daemon.request(register).await,
        Response::Registered { .. }
    ));

    let first = daemon
        .request(send_request(
            &store_key,
            "sender",
            Some("addr:sender"),
            "addr:primary",
            Some("addr:observer"),
            "first cc",
        ))
        .await;
    let first_id = match first {
        Response::Sent { receipt } => receipt.id,
        _ => panic!("first live CC send failed"),
    };
    expect_cc_attempt(
        &daemon,
        &store_key,
        &output_root,
        "first-1",
        first_id,
        OnDeliverObservation::Failed(1),
    )
    .await;
    assert!(
        daemon.rewind_on_deliver_attempt(
            &store_key,
            "observer",
            "addr:observer",
            first_id,
            Duration::from_secs(60),
        ),
        "failed first CC attempt should be recorded in push bookkeeping"
    );

    let second = daemon
        .request(send_request(
            &store_key,
            "sender",
            Some("addr:sender"),
            "addr:primary",
            Some("addr:observer"),
            "second cc",
        ))
        .await;
    let second_id = match second {
        Response::Sent { receipt } => receipt.id,
        _ => panic!("second live CC send failed"),
    };
    assert_ne!(second_id, first_id);
    expect_cc_attempt(
        &daemon,
        &store_key,
        &output_root,
        "second",
        second_id,
        OnDeliverObservation::Accepted(1),
    )
    .await;
    assert_eq!(
        daemon.on_deliver_observation(&store_key, "observer", "addr:observer", first_id),
        OnDeliverObservation::Failed(1),
        "first CC must still be pending when the second is accepted"
    );

    daemon.heartbeat_once().await;
    expect_cc_attempt(
        &daemon,
        &store_key,
        &output_root,
        "first-retry",
        first_id,
        OnDeliverObservation::Accepted(2),
    )
    .await;
    assert_eq!(
        daemon.on_deliver_observation(&store_key, "observer", "addr:observer", second_id),
        OnDeliverObservation::Accepted(1),
        "heartbeat must not replay the accepted CC"
    );

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

#[tokio::test]
async fn postgres_competing_daemon_epoch_self_demotes_without_double_delivery() {
    competing_daemon_epoch(false).await
}

#[tokio::test]
async fn station_takeover_postgres_transfers_live_generation_without_double_delivery() {
    competing_daemon_epoch(true).await
}

async fn competing_daemon_epoch(takeover: bool) {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) =
        pg_url_or_skip("postgres_competing_daemon_epoch_self_demotes_without_double_delivery")
    else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let prior_liveness = std::env::var_os("TELEX_LIVENESS_WINDOW_SECS");
    std::env::set_var(
        "TELEX_LIVENESS_WINDOW_SECS",
        if takeover { "600" } else { "0" },
    );

    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let mut profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    if profile.password_env.is_none() {
        profile.auth = Some("password".to_string());
    }
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-daemon-test".to_string(), profile);
    let config = ConfigFile {
        default: Some("pg-daemon-test".to_string()),
        backends,
    };
    let root = std::env::temp_dir().join(format!(
        "telex-daemon-pg-config-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&root).expect("create temp config dir");
    let config_path = root.join("config.toml");
    std::fs::write(
        &config_path,
        toml::to_string_pretty(&config).expect("serialize config"),
    )
    .expect("write temp config");
    std::env::set_var("TELEX_CONFIG", &config_path);

    let first = TestDaemon::new("pg-compete-first");
    let second = TestDaemon::new("pg-compete-second");
    let (epoch1, _) = registered_epoch(&first, &store_key, "s1", "addr:a").await;
    let backend = first.backend(&store_key).await.expect("backend");
    let message_id = insert_message(&backend, "addr:a").await;

    let third = TestDaemon::new("pg-compete-third");
    let (successor, session, epoch2) = if takeover {
        assert!(matches!(
            second.register(&store_key, "s1", "addr:a").await,
            Response::Error { .. }
        ));
        // The isolated integration database runs as postgres. Even a role with
        // unrestricted table writes is not a telex handoff operator.
        let mut restricted_config = cfg.clone();
        restricted_config.options(format!("-c role=pg_write_all_data -c search_path={schema}"));
        let restricted = PgBackend::connect_with(restricted_config, None)
            .await
            .unwrap();
        let denied = restricted
            .takeover_epoch("addr:a", first.instance_id(), epoch1, "denied", "s1")
            .await
            .unwrap_err();
        assert!(
            denied.to_string().contains("leases table owner role"),
            "{denied}"
        );
        let request = |destination: &TestDaemon| Request::StationTakeover {
            store_key: store_key.clone(),
            session_id: "s1".into(),
            address: "addr:a".into(),
            occupant: "moved".into(),
            watch_pids: vec![WatchPidSpec::anchor(std::process::id())],
            from_instance: first.instance_id().into(),
            from_epoch: epoch1,
            proof: destination.admin_cap().into(),
        };
        // Force independent connections before racing their conditional updates.
        third.open_backend(&store_key).await;
        let (b, c) = tokio::join!(
            second.request(request(&second)),
            third.request(request(&third))
        );
        let (winner, loser, epoch) = match (b, c) {
            (Response::Registered { lease_epoch, .. }, Response::Error { .. }) => {
                (&second, &third, lease_epoch)
            }
            (Response::Error { .. }, Response::Registered { lease_epoch, .. }) => {
                (&third, &second, lease_epoch)
            }
            other => panic!("expected exactly one takeover, got {other:?}"),
        };
        assert_eq!(epoch, epoch1 + 1);
        assert!(!loser.has_member(&store_key, "s1", "addr:a"));
        let record = backend.last_handoff("addr:a").await.unwrap().unwrap();
        assert_eq!(
            (
                record.old_instance.as_str(),
                record.new_instance.as_str(),
                record.lease_epoch
            ),
            (first.instance_id(), winner.instance_id(), epoch)
        );
        assert!(winner
            .status()
            .await
            .members
            .iter()
            .any(|m| m.session_binding() == "bound"));
        assert!(
            matches!(first.request(send_request(&store_key, "s1", None, "addr:a", None, "stale")).await,
            Response::Error { code, .. } if code == proto::ERROR_NOT_OWNER)
        );
        assert!(!backend
            .release_epoch_lease("addr:a", first.instance_id(), epoch1)
            .await
            .unwrap());
        (winner, "s1", epoch)
    } else {
        tokio::time::sleep(Duration::from_millis(20)).await;
        (
            &second,
            "s2",
            registered_epoch(&second, &store_key, "s2", "addr:a")
                .await
                .0,
        )
    };
    assert!(epoch2 > epoch1, "successor must claim a higher epoch");

    let stale_wait = first.wait(&store_key, "s1", "addr:a", 1_000).await;
    assert!(
        matches!(stale_wait, Response::Error { ref code, .. } if code == proto::ERROR_NEEDS_ATTACH || code == proto::ERROR_NOT_OWNER),
        "stale owner must self-demote before emitting, got {stale_wait:?}"
    );
    assert!(first.status().await.members.is_empty());

    let successor_wait = successor.wait(&store_key, session, "addr:a", 1_000).await;
    assert!(
        matches!(successor_wait, Response::Message { id, .. } if id == message_id),
        "successor should deliver the pending message once, got {successor_wait:?}"
    );
    match successor
        .ack(&store_key, session, "addr:a", message_id)
        .await
    {
        Response::Ack {
            delivery_outcome, ..
        } => assert_eq!(delivery_outcome, Some(DeliveryOutcome::Marked)),
        other => panic!("expected successor Ack, got {other:?}"),
    }

    let after_ack = successor.wait(&store_key, session, "addr:a", 1).await;
    assert!(
        matches!(after_ack, Response::Timeout),
        "Ack must consume the delivery for the current owner, got {after_ack:?}"
    );
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(&root);
    restore_env("TELEX_CONFIG", prior_config);
    restore_env("TELEX_LIVENESS_WINDOW_SECS", prior_liveness);
}

#[tokio::test]
async fn postgres_listen_notify_wakes_blocked_waiter() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_listen_notify_wakes_blocked_waiter") else {
        return;
    };

    struct RestoreConfig(Option<std::ffi::OsString>);
    impl Drop for RestoreConfig {
        fn drop(&mut self) {
            restore_env("TELEX_CONFIG", self.0.take());
        }
    }
    let _restore_config = RestoreConfig(std::env::var_os("TELEX_CONFIG"));
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_notify_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let application_name = format!("telex_notify_{}_{}", std::process::id(), now_ms());
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(pg_url_with_application_name(&url, &application_name)),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-notify-test".to_string(), profile);
    let config = ConfigFile {
        default: Some("pg-notify-test".to_string()),
        backends,
    };
    let root = std::env::temp_dir().join(format!(
        "telex-daemon-pg-notify-config-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&root).expect("create temp config dir");
    let config_path = root.join("config.toml");
    std::fs::write(
        &config_path,
        toml::to_string_pretty(&config).expect("serialize config"),
    )
    .expect("write temp config");
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-notify");
    registered_epoch(&daemon, &store_key, "receiver", "addr:receiver").await;
    registered_epoch(&daemon, &store_key, "without-notify", "addr:without-notify").await;
    let (control, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    tokio::spawn(async move {
        connection
            .await
            .expect("notification test control connection")
    });
    let listener_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let listeners = control
            .query(
                "SELECT pid FROM pg_stat_activity WHERE application_name=$1 \
             AND query LIKE 'LISTEN telex_messages_%' AND state='idle'",
                &[&application_name],
            )
            .await
            .unwrap();
        if !listeners.is_empty() {
            assert_eq!(listeners.len(), 1, "one subscribed daemon listener");
            break;
        }
        assert!(
            Instant::now() < listener_deadline,
            "LISTEN did not finish subscribing"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let publisher = PgBackend::connect_with(cfg.clone(), Some(&schema))
        .await
        .unwrap();

    let (negative_ready, negative_armed) = tokio::sync::oneshot::channel();
    let no_notification = {
        let daemon = daemon.clone();
        let store_key = store_key.clone();
        tokio::spawn(async move {
            daemon
                .wait_without_polling(
                    &store_key,
                    "without-notify",
                    "addr:without-notify",
                    1_000,
                    negative_ready,
                )
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), negative_armed)
        .await
        .unwrap()
        .unwrap();
    publisher
        .insert_message(&NewMessage {
            from_addr: Some("sender".into()),
            to_addr: "addr:without-notify".into(),
            kind: "note".into(),
            attention: Attention::Background,
            body: "durable row without notification".into(),
            sent_at_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(
        matches!(
            tokio::time::timeout(Duration::from_secs(5), no_notification)
                .await
                .unwrap()
                .unwrap(),
            Response::Timeout
        ),
        "durable insertion alone must not wake a notification-only waiter"
    );

    let (ready, armed) = tokio::sync::oneshot::channel();
    let waiter = {
        let daemon = daemon.clone();
        let store_key = store_key.clone();
        tokio::spawn(async move {
            let start = Instant::now();
            let response = daemon
                .wait_without_polling(&store_key, "receiver", "addr:receiver", 5_000, ready)
                .await;
            (start.elapsed(), response)
        })
    };
    tokio::time::timeout(Duration::from_secs(5), armed)
        .await
        .unwrap()
        .unwrap();
    let sent = publisher
        .insert_message(&NewMessage {
            from_addr: Some("sender".into()),
            to_addr: "addr:receiver".into(),
            kind: "note".into(),
            attention: Attention::Background,
            body: "notify wake".into(),
            sent_at_ms: now_ms(),
            ..Default::default()
        })
        .await
        .unwrap();
    control
        .batch_execute(&format!("BEGIN; LOCK TABLE {schema}.leases IN SHARE MODE"))
        .await
        .unwrap();
    publisher
        .notify_new("addr:receiver", sent.id, sent.sent_at_ms)
        .await
        .unwrap();
    let proof_deadline = Instant::now() + Duration::from_secs(2);
    loop {
        control
            .batch_execute("SELECT pg_stat_clear_snapshot()")
            .await
            .unwrap();
        let blocked = control
            .query(
                "SELECT pid FROM pg_stat_activity WHERE application_name=$1 \
             AND wait_event_type='Lock' AND query LIKE 'UPDATE leases%'",
                &[&application_name],
            )
            .await
            .unwrap();
        if !blocked.is_empty() {
            break;
        }
        assert!(
            Instant::now() < proof_deadline,
            "notification did not reach the epoch proof"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    tokio::time::sleep(Duration::from_millis(150)).await;
    control.batch_execute("ROLLBACK").await.unwrap();
    let (elapsed, response) = waiter.await.expect("waiter task");
    let delivery_latency_ms = match &response {
        Response::Message {
            id,
            body,
            sent_at_ms,
            buffered_at_ms,
            ..
        } if *id == sent.id && body == "notify wake" => {
            (*buffered_at_ms).saturating_sub(*sent_at_ms)
        }
        _ => panic!("waiter should receive message, got {response:?}"),
    };
    drop(publisher);
    drop(control);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(&root);
    eprintln!(
        "notification-only delivery after controlled epoch-proof delay: \
         waiter_elapsed={elapsed:?}, delivery_latency_ms={delivery_latency_ms}"
    );
}

#[tokio::test]
async fn postgres_listener_degradation_surfaces_recent_error() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_listener_degradation_surfaces_recent_error") else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_degraded_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-degraded-test".to_string(), profile);
    let config_path = write_temp_config(
        "degraded",
        &ConfigFile {
            default: Some("pg-degraded-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-degraded");
    registered_epoch(&daemon, &store_key, "receiver", "addr:receiver").await;
    tokio::time::sleep(Duration::from_millis(250)).await;

    admin_exec(
        &cfg,
        "SELECT pg_terminate_backend(pid)
         FROM pg_stat_activity
         WHERE pid <> pg_backend_pid()
           AND query LIKE 'LISTEN telex_messages_%'",
    )
    .await
    .expect("terminate listener backend");

    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let status = daemon.status().await;
        if status
            .recent_errors
            .iter()
            .any(|err| err.kind == "NotifyDegraded" && err.message.contains("LISTEN loop"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "expected NotifyDegraded recent error after listener termination, got {:?}",
            status.recent_errors
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

#[tokio::test]
async fn postgres_reset_does_not_abort_pull_or_unregister_push_station() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_reset_does_not_abort_pull_or_unregister_push_station")
    else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let unique = format!("{}_{}", std::process::id(), now_ms());
    let schema =
        sanitize_ident(&format!("telex_daemon_pg_reset_{unique}")).expect("derived schema");
    let application_name =
        sanitize_ident(&format!("telex_wait_reset_{unique}")).expect("application name");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(pg_url_with_application_name(&url, &application_name)),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-reset-test".to_string(), profile);
    let config_path = write_temp_config(
        "reset",
        &ConfigFile {
            default: Some("pg-reset-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    let daemon = TestDaemon::new("pg-reset");
    registered_epoch(&daemon, &store_key, "pull", "addr:pull").await;
    registered_epoch(&daemon, &store_key, "sender", "addr:sender").await;
    let push_output = config_path.parent().unwrap().join("push.json");
    let push_register = Request::Register {
        store_key: store_key.clone(),
        address: "addr:push".to_string(),
        session_id: "push".to_string(),
        occupant: "push".to_string(),
        description: None,
        scope: None,
        tags: None,
        watch_pids: vec![WatchPidSpec::anchor(std::process::id())],
        replace_watch_pids: false,
        recovery: false,
        on_deliver: Some(record_stdin_argv(&push_output)),
        replace_on_deliver: false,
        on_deliver_wake_on_cc: false,
    };
    assert!(matches!(
        daemon.request(push_register).await,
        Response::Registered { .. }
    ));
    tokio::time::sleep(Duration::from_millis(250)).await;

    let original_members = daemon.status().await.members;
    let (control, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    tokio::spawn(async move { connection.await.expect("reset control connection") });
    let (blocker, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    tokio::spawn(async move { connection.await.expect("reset lock connection") });

    for reset in ["query", "listen"] {
        let reset_application = if reset == "query" {
            format!("{application_name}-wait")
        } else {
            application_name.clone()
        };
        if reset == "query" {
            blocker
                .batch_execute(&format!(
                    "BEGIN; LOCK TABLE {schema}.deliveries IN ACCESS EXCLUSIVE MODE"
                ))
                .await
                .unwrap();
        }
        let waiter = {
            let daemon = daemon.clone();
            let store_key = store_key.clone();
            tokio::spawn(async move { daemon.wait(&store_key, "pull", "addr:pull", 5_000).await })
        };
        let pid_deadline = Instant::now() + Duration::from_secs(2);
        let reset_pid = loop {
            let rows = control
                .query(
                    "SELECT pid FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = $1
                       AND (($2 = 'query' AND wait_event_type = 'Lock'
                             AND query LIKE '%deliveries%')
                         OR ($2 = 'listen' AND query LIKE 'LISTEN telex_messages_%'))",
                    &[&reset_application, &reset],
                )
                .await
                .unwrap();
            if let Some(row) = rows.first() {
                assert_eq!(rows.len(), 1, "reset must target exactly one connection");
                break row.get::<_, i32>(0);
            }
            assert!(
                Instant::now() < pid_deadline,
                "{reset} connection never ready"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        assert!(control
            .query_one("SELECT pg_terminate_backend($1)", &[&reset_pid])
            .await
            .unwrap()
            .get::<_, bool>(0));
        if reset == "query" {
            blocker.batch_execute("ROLLBACK").await.unwrap();
        }

        let expected_error = if reset == "query" {
            "BackendDegraded"
        } else {
            "NotifyDegraded"
        };
        let recovery_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let status = daemon.status().await;
            let listener_ready = !control
                .query(
                    "SELECT pid FROM pg_stat_activity
                     WHERE datname = current_database() AND application_name = $1
                       AND query LIKE 'LISTEN telex_messages_%' AND pid <> $2",
                    &[&application_name, &reset_pid],
                )
                .await
                .unwrap()
                .is_empty();
            if listener_ready
                && status
                    .recent_errors
                    .iter()
                    .any(|error| error.kind == expected_error)
                && status
                    .members
                    .iter()
                    .any(|member| member.session_id == "pull" && member.live_waiters_count == 1)
            {
                break;
            }
            assert!(
                Instant::now() < recovery_deadline,
                "{reset} did not recover"
            );
            assert!(
                !waiter.is_finished(),
                "pull waiter aborted during {reset} reset"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!waiter.is_finished(), "waiter must survive {reset} reset");

        let pull_body = format!("pull after {reset} reset");
        let sent = daemon
            .request(send_request(
                &store_key,
                "sender",
                Some("addr:sender"),
                "addr:pull",
                None,
                &pull_body,
            ))
            .await;
        let pull_id = match sent {
            Response::Sent { receipt } => receipt.id,
            other => panic!("send failed: {other:?}"),
        };
        assert!(matches!(
            waiter.await.expect("waiter task"),
            Response::Message { id, ref body, .. } if id == pull_id && body == &pull_body
        ));
        assert!(matches!(
            daemon.ack(&store_key, "pull", "addr:pull", pull_id).await,
            Response::Ack {
                delivery_outcome: Some(DeliveryOutcome::Marked),
                ..
            }
        ));

        if push_output.exists() {
            std::fs::remove_file(&push_output).unwrap();
        }
        let push_body = format!("push after {reset} reset");
        let pushed = daemon
            .request(send_request(
                &store_key,
                "sender",
                Some("addr:sender"),
                "addr:push",
                None,
                &push_body,
            ))
            .await;
        let push_id = match pushed {
            Response::Sent { receipt } => receipt.id,
            other => panic!("send failed: {other:?}"),
        };
        let push_deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(bytes) = std::fs::read(&push_output) {
                if let Ok(payload) = serde_json::from_slice::<serde_json::Value>(&bytes) {
                    assert_eq!(payload["body"], push_body);
                    assert_eq!(payload["delivered_to"], "addr:push");
                    assert_eq!(payload["message_id"], push_id);
                    break;
                }
            }
            assert!(
                Instant::now() < push_deadline,
                "push did not deliver after {reset}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let status = daemon.status().await;
        assert_eq!(status.members.len(), original_members.len());
        for original in &original_members {
            let member = status
                .members
                .iter()
                .find(|member| member.session_id == original.session_id)
                .unwrap();
            assert_eq!(member.lease_epoch, original.lease_epoch);
            assert_eq!(member.owner_instance_id, original.owner_instance_id);
            assert_eq!(member.push_registered, original.push_registered);
            assert!(!member.idle);
        }
    }
    drop(blocker);
    drop(control);

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

#[tokio::test]
async fn postgres_wait_does_not_retry_permanent_reconnect_configuration() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) =
        pg_url_or_skip("postgres_wait_does_not_retry_permanent_reconnect_configuration")
    else {
        return;
    };
    let cfg = pg_config(&url);
    let unique = format!("{}_{}", std::process::id(), now_ms());
    let schema = sanitize_ident(&format!("telex_pg_permanent_{unique}")).unwrap();
    let application_name = format!("telex_pg_permanent_{unique}");
    let password_env = format!("TELEX_TEST_PASSWORD_{unique}");
    std::env::set_var(
        &password_env,
        std::str::from_utf8(cfg.get_password().expect("test database password")).unwrap(),
    );
    let prior_config = std::env::var_os("TELEX_CONFIG");
    let profile = BackendProfile {
        kind: "postgres".into(),
        path: None,
        url: Some(pg_url_with_application_name(&url, &application_name)),
        auth: Some("password".into()),
        password_env: Some(password_env.clone()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let config_path = write_temp_config(
        "permanent-reconnect",
        &ConfigFile {
            default: Some("test".into()),
            backends: BTreeMap::from([("test".into(), profile)]),
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);
    let daemon = TestDaemon::new("pg-permanent-reconnect");
    let (epoch, owner) = registered_epoch(&daemon, &store_key, "pull", "addr:pull").await;
    let (control, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    tokio::spawn(async move { connection.await.expect("permanent fault control") });
    let listener_deadline = Instant::now() + Duration::from_secs(2);
    while control
        .query(
            "SELECT pid FROM pg_stat_activity WHERE application_name=$1
         AND query LIKE 'LISTEN telex_messages_%'",
            &[&application_name],
        )
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            Instant::now() < listener_deadline,
            "LISTEN connection did not subscribe"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pids = control
        .query(
            "SELECT pid FROM pg_stat_activity WHERE application_name=$1
         AND query NOT LIKE 'LISTEN telex_messages_%'",
            &[&format!("{application_name}-wait")],
        )
        .await
        .unwrap();
    assert_eq!(pids.len(), 1, "exact query connection must exist");
    let pid: i32 = pids[0].get(0);
    std::env::remove_var(&password_env);
    assert!(control
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .unwrap()
        .get::<_, bool>(0));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !control
        .query("SELECT pid FROM pg_stat_activity WHERE pid=$1", &[&pid])
        .await
        .unwrap()
        .is_empty()
    {
        assert!(Instant::now() < deadline, "query connection did not close");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let started = Instant::now();
    let response = daemon.wait(&store_key, "pull", "addr:pull", 5_000).await;
    assert!(
        matches!(
            response,
            Response::Error { ref code, ref message, .. }
                if code == proto::ERROR_INTERNAL && message.contains(&password_env)
        ),
        "permanent configuration failure must remain actionable: {response:?}"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    std::env::set_var(
        &password_env,
        std::str::from_utf8(cfg.get_password().unwrap()).unwrap(),
    );
    let status = daemon.status().await;
    assert_eq!(status.members.len(), 1);
    assert_eq!(status.members[0].lease_epoch, epoch);
    assert_eq!(status.members[0].owner_instance_id, owner);
    assert!(!status
        .recent_errors
        .iter()
        .any(|error| error.kind == "BackendDegraded"));
    std::env::remove_var(&password_env);
    drop(control);
    admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    std::fs::remove_dir_all(config_path.parent().unwrap()).unwrap();
    restore_env("TELEX_CONFIG", prior_config);
}

struct CredentialReconnectFixture {
    previous_config: Option<std::ffi::OsString>,
    secret_name: String,
    previous_secret: Option<std::ffi::OsString>,
    delay: PathBuf,
}

impl Drop for CredentialReconnectFixture {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_file(&self.delay) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("credential fixture rescue marker cleanup failed: {error}");
            }
        }
        restore_env("TELEX_CONFIG", self.previous_config.take());
        restore_env(&self.secret_name, self.previous_secret.take());
    }
}

#[tokio::test]
async fn postgres_reconnect_credential_cancellation_preserves_wait_budget_and_membership() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) = pg_url_or_skip(
        "postgres_reconnect_credential_cancellation_preserves_wait_budget_and_membership",
    ) else {
        return;
    };
    let cfg = pg_config(&url);
    let unique = format!("{}_{}", std::process::id(), now_ms());
    let schema = sanitize_ident(&format!("telex_pg_credential_{unique}")).unwrap();
    let application_name = format!("telex_credential_{unique}");
    let secret_name = format!("TELEX_TEST_CREDENTIAL_{unique}");
    let config_path = write_temp_config("credential-reconnect", &ConfigFile::default());
    let root = config_path.parent().unwrap();
    let delay = root.join("delay");
    let ready = root.join("ready");
    let fixture = CredentialReconnectFixture {
        previous_config: std::env::var_os("TELEX_CONFIG"),
        previous_secret: std::env::var_os(&secret_name),
        secret_name: secret_name.clone(),
        delay: delay.clone(),
    };
    std::env::set_var(
        &secret_name,
        std::str::from_utf8(cfg.get_password().unwrap_or(b"isolated-test-placeholder")).unwrap(),
    );
    #[cfg(windows)]
    let command = {
        let delay = delay.to_string_lossy().replace('\'', "''");
        let ready = ready.to_string_lossy().replace('\'', "''");
        credential_helpers::encoded_powershell(&format!(
            "if (Test-Path -LiteralPath '{delay}') {{ \
             [IO.File]::WriteAllText('{ready}', 'ready'); \
             while (Test-Path -LiteralPath '{delay}') {{ Start-Sleep -Milliseconds 10 }} \
             }}; [Console]::Out.Write([Environment]::GetEnvironmentVariable('{secret_name}'))"
        ))
    };
    #[cfg(unix)]
    let command = {
        let quote =
            |path: &std::path::Path| format!("'{}'", path.to_string_lossy().replace('\'', "'\\''"));
        format!(
            "if test -f {}; then printf ready > {}; \
             while test -f {}; do sleep 0.01; done; fi; printf '%s' \"${secret_name}\"",
            quote(&delay),
            quote(&ready),
            quote(&delay),
        )
    };
    let profile = BackendProfile {
        kind: "postgres".into(),
        path: None,
        url: Some(pg_url_with_application_name(&url, &application_name)),
        auth: Some("password".into()),
        password_env: None,
        password_command: Some(command),
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    std::fs::write(
        &config_path,
        toml::to_string(&ConfigFile {
            default: Some("test".into()),
            backends: BTreeMap::from([("test".into(), profile)]),
        })
        .unwrap(),
    )
    .unwrap();
    std::env::set_var("TELEX_CONFIG", &config_path);
    let daemon = TestDaemon::new("pg-credential-reconnect");
    let (epoch, owner) = registered_epoch(&daemon, &store_key, "pull", "addr:pull").await;
    let healthy_store = daemon.store_key("credential-healthy-store");
    registered_epoch(&daemon, &healthy_store, "healthy", "addr:healthy").await;
    let (control, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    tokio::spawn(async move {
        connection
            .await
            .expect("credential test control connection")
    });
    let listener_deadline = Instant::now() + Duration::from_secs(5);
    while control
        .query(
            "SELECT pid FROM pg_stat_activity WHERE application_name=$1 \
         AND query LIKE 'LISTEN telex_messages_%'",
            &[&application_name],
        )
        .await
        .unwrap()
        .is_empty()
    {
        assert!(
            Instant::now() < listener_deadline,
            "credential-backed LISTEN never subscribed"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    for (wait_ms, expected_code) in [(1_500, 2), (8_000, 7)] {
        std::fs::write(&delay, "delay").unwrap();
        if ready.exists() {
            std::fs::remove_file(&ready).unwrap();
        }
        let queries = control
            .query(
                "SELECT pid FROM pg_stat_activity WHERE application_name=$1 \
             AND query NOT LIKE 'LISTEN telex_messages_%'",
                &[&format!("{application_name}-wait")],
            )
            .await
            .unwrap();
        assert_eq!(queries.len(), 1, "exact query connection must exist");
        let pid: i32 = queries[0].get(0);
        assert!(control
            .query_one("SELECT pg_terminate_backend($1)", &[&pid])
            .await
            .unwrap()
            .get::<_, bool>(0));
        let started = Instant::now();
        let wait = {
            let daemon = daemon.clone();
            let store = store_key.clone();
            tokio::spawn(async move { daemon.wait(&store, "pull", "addr:pull", wait_ms).await })
        };
        let ready_deadline = Instant::now() + Duration::from_secs(2);
        while !ready.exists() {
            assert!(
                !wait.is_finished(),
                "wait finished before credential helper readiness"
            );
            assert!(
                Instant::now() < ready_deadline,
                "delayed helper did not start"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let healthy = daemon
            .request(send_request(
                &healthy_store,
                "healthy",
                Some("addr:healthy"),
                "addr:healthy",
                None,
                "healthy while another store resolves credentials",
            ))
            .await;
        let healthy_id = match healthy {
            Response::Sent { receipt } => receipt.id,
            other => panic!("unrelated established store stalled: {other:?}"),
        };
        assert!(matches!(
            daemon.wait(&healthy_store, "healthy", "addr:healthy", 500).await,
            Response::Message { id, .. } if id == healthy_id
        ));
        assert!(matches!(
            daemon
                .ack(&healthy_store, "healthy", "addr:healthy", healthy_id)
                .await,
            Response::Ack {
                delivery_outcome: Some(DeliveryOutcome::Marked),
                ..
            }
        ));
        let response = wait.await.unwrap();
        if expected_code == 2 {
            assert!(matches!(response, Response::Timeout), "{response:?}");
            assert!(started.elapsed() < Duration::from_millis(2_000));
        } else {
            assert!(
                matches!(
                    response, Response::Error { ref code, ref message, .. }
                        if code == proto::ERROR_BACKEND_UNAVAILABLE
                            && message.contains("phase=credential")
                            && message.contains("recovery_grace_ms=3000")
                ),
                "{response:?}"
            );
            assert!(started.elapsed() < Duration::from_millis(3_500));
        }
        let cleanup_deadline = Instant::now() + Duration::from_millis(3_500);
        while !profiles::credential_command_obligations().is_empty() {
            assert!(
                Instant::now() < cleanup_deadline,
                "credential ownership receipt missing"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // The rescue condition remains set until production scope cleanup and join complete.
        std::fs::remove_file(&delay).unwrap();
        let status = daemon.status().await;
        assert_eq!(status.members.len(), 2);
        let pull = status
            .members
            .iter()
            .find(|member| member.session_id == "pull")
            .unwrap();
        assert_eq!(pull.lease_epoch, epoch);
        assert_eq!(pull.owner_instance_id, owner);
        assert_eq!(pull.last_waiter_exit_code, Some(expected_code));
        assert_eq!(pull.live_waiters_count, 0);
        assert!(!pull.idle);
        if expected_code == 7 {
            assert!(pull
                .last_waiter_detail
                .as_deref()
                .unwrap()
                .contains("phase=credential"));
        }
        daemon
            .open_backend(&store_key)
            .await
            .fetch_wait_candidates(
                "addr:pull",
                telex::backend::WaitFetchOptions {
                    wake_on_cc: false,
                    cc_after_ms: 0,
                },
            )
            .await
            .expect("restore the candidate connection after credential cleanup");
    }
    assert!(matches!(
        daemon
            .request(send_request(
                &store_key,
                "pull",
                Some("addr:pull"),
                "addr:pull",
                None,
                "after credential cleanup",
            ))
            .await,
        Response::Sent { .. },
    ));
    assert!(matches!(
        daemon.wait(&store_key, "pull", "addr:pull", 1_000).await,
        Response::Message { ref body, .. } if body == "after credential cleanup",
    ));
    drop(control);
    admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    drop(fixture);
    std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn postgres_candidate_waits_do_not_queue_behind_status_and_report_sql_phases() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) =
        pg_url_or_skip("postgres_candidate_waits_do_not_queue_behind_status_and_report_sql_phases")
    else {
        return;
    };
    let cfg = pg_config(&url);
    let host = match cfg.get_hosts().first().expect("PostgreSQL test host") {
        tokio_postgres::config::Host::Tcp(host) => host.clone(),
        #[cfg(unix)]
        tokio_postgres::config::Host::Unix(_) => panic!("latency fixture requires loopback TCP"),
    };
    let proxy =
        pg_latency_proxy::PgLatencyProxy::start(host, *cfg.get_ports().first().unwrap_or(&5432))
            .await;
    let unique = format!("{}_{}", std::process::id(), now_ms());
    let schema = sanitize_ident(&format!("telex_candidate_latency_{unique}")).unwrap();
    let secret_name = format!("TELEX_TEST_CANDIDATE_{unique}");
    let config_path = write_temp_config("candidate-latency", &ConfigFile::default());
    let fixture = CredentialReconnectFixture {
        previous_config: std::env::var_os("TELEX_CONFIG"),
        previous_secret: std::env::var_os(&secret_name),
        secret_name: secret_name.clone(),
        delay: config_path.parent().unwrap().join("unused-delay"),
    };
    std::env::set_var(
        &secret_name,
        std::str::from_utf8(cfg.get_password().unwrap_or(b"local-test-placeholder")).unwrap(),
    );
    let quote = |value: &str| value.replace('\\', "\\\\").replace('\'', "\\'");
    let profile = BackendProfile {
        kind: "postgres".into(),
        path: None,
        url: Some(format!(
            "host=127.0.0.1 port={} user='{}' dbname='{}' sslmode=disable application_name=candidate-{unique}",
            proxy.port,
            quote(cfg.get_user().unwrap()),
            quote(cfg.get_dbname().unwrap_or("postgres")),
        )),
        auth: Some("password".into()),
        password_env: Some(secret_name),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store = profiles::store_key(&profile, None);
    std::fs::write(
        &config_path,
        toml::to_string(&ConfigFile {
            default: Some("candidate-latency".into()),
            backends: BTreeMap::from([("candidate-latency".into(), profile)]),
        })
        .unwrap(),
    )
    .unwrap();
    std::env::set_var("TELEX_CONFIG", &config_path);
    let daemon = TestDaemon::new("candidate-latency");
    for i in 0..6 {
        registered_epoch(&daemon, &store, &format!("s{i}"), &format!("addr:case{i}")).await;
    }
    admin_exec(
        &cfg,
        &format!(
            "SET search_path TO {schema}, public;
             INSERT INTO messages(id,to_addr,cc,body,sent_at_ms,created_at_ms)
             SELECT i,'history:'||i,CASE WHEN i<=1199 THEN 'history:cc' ELSE NULL END,
                    repeat('x',1100),i,i FROM generate_series(1,4190) AS i;
             INSERT INTO deliveries(message_id,recipient,delivered_at_ms,consumed_at_ms)
             SELECT id,to_addr,created_at_ms,created_at_ms FROM messages;
             INSERT INTO deliveries(message_id,recipient,delivered_at_ms,consumed_at_ms)
             SELECT id,'history:cc',created_at_ms,created_at_ms FROM messages WHERE id<=1199;
             INSERT INTO dispositions(message_id,recipient,state,at_ms)
             SELECT id,to_addr,'handled',created_at_ms FROM messages WHERE id<=2002;
             ANALYZE;"
        ),
    )
    .await
    .unwrap();

    // Reproduce the isolated three-waiter/status regression without changing production grace.
    proxy.set_delay(70);
    let status = {
        let daemon = daemon.clone();
        tokio::spawn(async move { daemon.status().await })
    };
    let mut waits = tokio::task::JoinSet::new();
    for i in 0..3 {
        let daemon = daemon.clone();
        let store = store.clone();
        waits.spawn(async move {
            let started = Instant::now();
            let response = daemon
                .wait(&store, &format!("s{i}"), &format!("addr:case{i}"), 6_000)
                .await;
            assert!(matches!(response, Response::Timeout), "{response:?}");
            assert!(started.elapsed() >= Duration::from_secs(6));
        });
    }
    while let Some(wait) = waits.join_next().await {
        wait.unwrap();
    }
    assert_eq!(status.await.unwrap().members.len(), 6);
    proxy.assert_running();
    proxy.set_delay(0);
    let status = daemon.status().await;
    for member in status
        .members
        .iter()
        .filter(|member| ["s0", "s1", "s2"].contains(&member.session_id.as_str()))
    {
        assert_eq!(member.last_waiter_exit_code, Some(2));
        assert_eq!(member.live_waiters_count, 0);
    }

    let (blocker, connection) = cfg.connect(make_tls().unwrap()).await.unwrap();
    let driver = tokio::spawn(connection);
    for (table, phase) in [
        ("deliveries", "materialization"),
        ("application_state_version", "primary-read"),
    ] {
        blocker
            .batch_execute(&format!(
                "BEGIN; LOCK TABLE {schema}.{table} IN ACCESS EXCLUSIVE MODE"
            ))
            .await
            .unwrap();
        let response = daemon.wait(&store, "s0", "addr:case0", 10_000).await;
        blocker.batch_execute("ROLLBACK").await.unwrap();
        let detail = match response {
            Response::Error { code, message, .. } => {
                assert_eq!(code, proto::ERROR_BACKEND_UNAVAILABLE);
                assert!(message.contains(&format!("phase={phase}")), "{message}");
                assert!(message.contains("recovery_grace_ms=3000"), "{message}");
                message
            }
            other => panic!("expected bounded {phase} exhaustion: {other:?}"),
        };
        let status = daemon.status().await;
        let member = status
            .members
            .iter()
            .find(|m| m.session_id == "s0")
            .unwrap();
        assert_eq!(member.last_waiter_detail.as_deref(), Some(detail.as_str()));
        assert_eq!(member.last_waiter_exit_code, Some(7));
        assert_eq!(member.live_waiters_count, 0);
        assert_eq!(
            serde_json::to_value(member.station_health).unwrap(),
            serde_json::json!("unattended")
        );
    }
    proxy.set_connect_delay(5_700);
    let pids = blocker
        .query(
            "SELECT pid FROM pg_stat_activity WHERE application_name=$1",
            &[&format!("candidate-{unique}-wait")],
        )
        .await
        .unwrap();
    assert_eq!(
        pids.len(),
        1,
        "target exactly the owned candidate connection"
    );
    let pid: i32 = pids[0].get(0);
    assert!(blocker
        .query_one("SELECT pg_terminate_backend($1)", &[&pid])
        .await
        .unwrap()
        .get::<_, bool>(0));
    let response = daemon.wait(&store, "s0", "addr:case0", 10_000).await;
    assert!(
        matches!(response, Response::Error { ref code, ref message, .. }
            if code == proto::ERROR_BACKEND_UNAVAILABLE && message.contains("phase=connect")),
        "{response:?}"
    );
    assert!(daemon
        .status()
        .await
        .members
        .iter()
        .find(|member| member.session_id == "s0")
        .unwrap()
        .last_waiter_detail
        .as_deref()
        .unwrap()
        .contains("phase=connect"));
    proxy.assert_running();
    drop(blocker);
    driver.abort();
    admin_exec(&cfg, &format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
    drop(fixture);
    std::fs::remove_dir_all(config_path.parent().unwrap()).unwrap();
}

// ---------------------------------------------------------------------------------------------
// T17: station-intent reconciliation against Postgres, asserting the single-writer property.
// ---------------------------------------------------------------------------------------------

/// A reconciled restore on a shared Postgres store must go through the same epoch lease as an
/// ordinary register: exactly one instance may own the address, and a second daemon must not be
/// able to reconcile the same intent into a competing owner.
///
/// This is the cross-host guarantee stated concretely: intents are host-local files, so a second
/// host cannot even see this intent — but a second *daemon on this host* can, and the epoch lease
/// is what stops it.
#[tokio::test]
async fn postgres_station_intent_restore_is_single_writer() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) = pg_url_or_skip("postgres_station_intent_restore_is_single_writer") else {
        return;
    };

    let prior_config = std::env::var_os("TELEX_CONFIG");
    let schema = sanitize_ident(&format!(
        "telex_daemon_pg_intent_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let store_key = profiles::store_key(&profile, None);
    let mut backends = BTreeMap::new();
    backends.insert("pg-intent-test".to_string(), profile);
    let config_path = write_temp_config(
        "intent",
        &ConfigFile {
            default: Some("pg-intent-test".to_string()),
            backends,
        },
    );
    std::env::set_var("TELEX_CONFIG", &config_path);

    telex::intent_test_support::register_test_handler_kind();
    let session = "pg-intent-session";
    let address = "addr:pg-intent";

    let first = TestDaemon::new("pg-intent-one");
    let _ = first.open_backend(&store_key).await;
    let producer_dir = first.root().join("producer");
    let root_id = format!("pg_intent_root_{}", std::process::id());
    let root = telex::intent_test_support::register_test_producer_root(&root_id, &producer_dir);
    let secret = "g".repeat(64);
    let producer = telex::intent_test_support::FakeProducer::start(
        &root,
        session,
        &secret,
        telex::intent_test_support::ProducerBehavior::Healthy,
    )
    .await;
    let credential = root.join(format!("{session}.json"));
    telex::intent_test_support::write_credential_file(&credential, &secret);

    let intent = telex::intent_test_support::live_intent(
        &store_key,
        session,
        address,
        first.singleton_hash(),
        &producer,
        &root_id,
        &credential,
    );
    first
        .intent_store()
        .write_atomic(&intent)
        .expect("seed the intent for the first daemon");

    let report = first.reconcile_once().await;
    assert_eq!(report.restored, 1, "the first daemon restores push");

    // A second daemon with its own scope sees the same store and the same intent content, but must
    // not become a competing owner while the first daemon's lease is fresh.
    let second = TestDaemon::new("pg-intent-two");
    let _ = second.open_backend(&store_key).await;
    let mut rival = intent.clone();
    rival.singleton_hash = second.singleton_hash().to_string();
    second
        .intent_store()
        .write_atomic(&rival)
        .expect("seed the intent for the second daemon");
    let rival_report = second.reconcile_once().await;
    assert_eq!(
        rival_report.restored, 0,
        "a second daemon must not steal a fresh owner's address"
    );
    assert_eq!(
        rival_report.deferred_lease, 1,
        "an incumbent whose lease is merely not stale yet is a *waiting* outcome on a fixed \
         cadence, never a failure: classifying it `epoch_claim_lost` sends the intent into the \
         exponential ladder and eventually quarantine, which breaks the published crash-recovery \
         bound. The old `deferred_lease + failed == 1` form passed for exactly that regression. \
         {rival_report:?}"
    );
    assert_eq!(
        rival_report.failed, 0,
        "and it must not be counted as a failure at all: {rival_report:?}"
    );
    let rival_entry = second
        .intent_index()
        .entries
        .values()
        .next()
        .cloned()
        .expect("an index entry for the rival intent");
    assert_eq!(
        rival_entry.consecutive_failures, 0,
        "a DeferredLease must not advance the failure counter"
    );
    let next = rival_entry
        .next_attempt_ms
        .expect("a deferred lease must schedule a next attempt");
    let delay = next - rival_entry.last_attempt_ms.expect("a last attempt");
    assert!(
        delay <= telex::daemon_reconcile::RECONCILE_DEFERRED_LEASE_RETRY.as_millis() as i64 + 250,
        "the fixed 5 s cadence is what makes the crash bound derivable, got {delay} ms"
    );

    let backend = first.open_backend(&store_key).await;
    let lease = backend
        .get_lease(address)
        .await
        .expect("lease query")
        .expect("a lease row");
    assert_eq!(
        lease.owner_instance_id.as_deref(),
        Some(first.instance_id()),
        "exactly one instance may own the address"
    );

    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("post-test schema cleanup");
    let _ = std::fs::remove_dir_all(config_path.parent().unwrap());
    restore_env("TELEX_CONFIG", prior_config);
}

// ---------------------------------------------------------------------------------------------
// Process-boundary fencing over a live Postgres store (issue #106 / ADR 0052).
//
// The in-process fencing tests above prove the daemon's own logic. This one proves the property
// that actually protects a shared Postgres deployment: two *separate telex daemon processes*, each
// with its own home, run dir, and IPC socket, that can only see each other through the database.
// Neither can inspect the other's memory, so the fence has to hold on the durable lease epoch
// alone.
//
// The ordering is the evidence. A consumer that only starts waiting *after* the fence proves
// nothing: the CLI's documented self-heal would re-register it as a fresh, legitimate owner, and a
// delivery to it would be correct. So the predecessor's delivery consumer is armed and *observed
// armed by the daemon* before the successor attaches, and the message is sent only after the
// successor has taken the epoch. What must never happen is that already-active stale consumer
// receiving a delivery under an epoch it no longer owns.
// ---------------------------------------------------------------------------------------------

static PG_PROCESS_CAPTURE: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(1);

const PG_FENCE_ADDRESS: &str = "addr:pg-fence";
const PG_FENCE_SENDER_ADDRESS: &str = "addr:pg-fence-sender";
const PG_FENCE_PREDECESSOR: &str = "pg-fence-first";
const PG_FENCE_SUCCESSOR: &str = "pg-fence-second";
const PG_FENCE_SENDER: &str = "pg-fence-sender";

/// Drops a test schema when the scope ends -- on success *and* on an assertion panic.
///
/// Cleanup that only runs on the happy path is not cleanup: a single failing assertion would
/// otherwise leak a schema into a shared Postgres server for every later run to trip over.
struct PgSchemaGuard {
    cfg: tokio_postgres::Config,
    schema: String,
}

impl PgSchemaGuard {
    fn new(cfg: tokio_postgres::Config, schema: String) -> Self {
        Self { cfg, schema }
    }
}

impl Drop for PgSchemaGuard {
    fn drop(&mut self) {
        let cfg = self.cfg.clone();
        let schema = self.schema.clone();
        let sql = format!("DROP SCHEMA IF EXISTS {schema} CASCADE");
        // Drop runs on the test thread, which is inside the `#[tokio::test]` runtime, and a nested
        // `block_on` there panics. The cleanup therefore gets its own thread and its own runtime.
        let joined = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(|e| format!("building the schema cleanup runtime: {e}"))?;
            runtime
                .block_on(admin_exec(&cfg, &sql))
                .map_err(|e| format!("{e:#}"))
        })
        .join();
        let failure = match joined {
            Ok(Ok(())) => None,
            Ok(Err(detail)) => Some(detail),
            Err(_) => Some("the schema cleanup thread panicked".to_string()),
        };
        let Some(detail) = failure else {
            return;
        };
        // Never panic while already panicking: that aborts the process and buries the assertion
        // that actually failed.
        if std::thread::panicking() {
            eprintln!("[daemon-postgres] leaked schema {}: {detail}", self.schema);
        } else {
            panic!("dropping schema {}: {detail}", self.schema);
        }
    }
}

/// Removes a directory tree when the scope ends, on success or on panic.
struct PgTempTreeGuard {
    root: PathBuf,
}

impl PgTempTreeGuard {
    fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl Drop for PgTempTreeGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// One isolated telex installation: its own home, run dir, state dir, and daemon.
struct PgProcessEnv {
    bin: PathBuf,
    root: PathBuf,
    home: PathBuf,
    run_dir: PathBuf,
    state_dir: PathBuf,
    config: PathBuf,
}

struct PgCmdOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

impl PgCmdOutput {
    fn succeeded(&self) -> bool {
        !self.timed_out && self.code == Some(0)
    }

    fn json(&self, context: &str) -> serde_json::Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "{context}: stdout is not JSON ({e}): code={:?} timed_out={} stdout={} stderr={}",
                self.code, self.timed_out, self.stdout, self.stderr
            )
        })
    }
}

impl PgProcessEnv {
    fn new(label: &str, config: &std::path::Path) -> Self {
        #[cfg(target_os = "macos")]
        let root = {
            use std::os::unix::fs::DirBuilderExt;

            // Darwin's long TMPDIR can push the daemon socket past sockaddr_un.sun_path.
            let base = std::env::var_os("TELEX_TEST_BASE_DIR")
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/private/tmp"));
            let root = base.join(format!("pg-{label}-{}-{}", std::process::id(), now_ms()));
            // Only tear down a fresh, private child, even under the shared fallback.
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(&root)
                .expect("create private PostgreSQL process fixture");
            root
        };
        #[cfg(not(target_os = "macos"))]
        let root = std::env::temp_dir().join(format!(
            "telex-pg-process-{label}-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let home = root.join("h");
        let run_dir = root.join("r");
        let state_dir = root.join("state");
        // Owner-private via the product's own helper: the daemon refuses a home or run dir that
        // anyone else could write, and these tests must not weaken that trust check to run.
        telex::platform_fs::ensure_owner_private_dir(&home).expect("owner-private home");
        telex::platform_fs::ensure_owner_private_dir(&run_dir).expect("owner-private run dir");
        std::fs::create_dir_all(&state_dir).expect("create state dir");
        let bin = option_env!("CARGO_BIN_EXE_telex")
            .map(PathBuf::from)
            .expect("the telex binary is built for integration tests");
        Self {
            bin,
            root,
            home,
            run_dir,
            state_dir,
            config: config.to_path_buf(),
        }
    }

    fn command(&self, session: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new(&self.bin);
        cmd.env("TELEX_HOME", &self.home)
            .env("TELEX_RUN_DIR", &self.run_dir)
            .env("TELEX_CONFIG", &self.config)
            .env("TELEX_SESSION_ID", session)
            .env("TELEX_LIVENESS_WINDOW_SECS", "0")
            .env_remove("TELEX_DB")
            .env_remove("TELEX_BACKEND")
            .env_remove("TELEX_ADDRESS")
            .env_remove("TELEX_SESSION_PID")
            .env_remove("TELEX_RECONNECT_GRACE_MS");
        #[cfg(windows)]
        cmd.env("LOCALAPPDATA", &self.state_dir);
        #[cfg(not(windows))]
        cmd.env("XDG_STATE_HOME", &self.state_dir);
        cmd
    }

    /// Per-invocation capture paths. A background waiter runs concurrently with foreground
    /// commands, so a single shared `last.stdout` would let one command's output overwrite
    /// another's mid-test.
    fn capture_paths(&self, label: &str) -> Option<(PathBuf, PathBuf)> {
        let dir = self.root.join("cmd");
        std::fs::create_dir_all(&dir).ok()?;
        let id = PG_PROCESS_CAPTURE.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Some((
            dir.join(format!("{label}-{id}.out")),
            dir.join(format!("{label}-{id}.err")),
        ))
    }

    /// Run a command without ever panicking, so teardown paths (which can run while a panic is
    /// already unwinding) stay safe. `None` means the command could not be started at all.
    fn try_run(&self, session: &str, args: &[&str], timeout: Duration) -> Option<PgCmdOutput> {
        let (stdout_path, stderr_path) = self.capture_paths("cmd")?;
        let mut cmd = self.command(session);
        cmd.args(args)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(
                std::fs::File::create(&stdout_path).ok()?,
            ))
            .stderr(std::process::Stdio::from(
                std::fs::File::create(&stderr_path).ok()?,
            ));
        let mut child = cmd.spawn().ok()?;
        let deadline = Instant::now() + timeout;
        let mut timed_out = false;
        let code = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    timed_out = true;
                    break None;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(_) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        Some(PgCmdOutput {
            code,
            stdout: read_capture_file(&stdout_path),
            stderr: read_capture_file(&stderr_path),
            timed_out,
        })
    }

    fn run(&self, session: &str, args: &[&str], timeout: Duration) -> PgCmdOutput {
        self.try_run(session, args, timeout)
            .unwrap_or_else(|| panic!("could not run telex {args:?}"))
    }

    fn run_ok(&self, session: &str, args: &[&str], timeout: Duration) -> PgCmdOutput {
        let out = self.run(session, args, timeout);
        assert!(
            out.succeeded(),
            "telex {args:?} failed: code={:?} timed_out={} stdout={} stderr={}",
            out.code,
            out.timed_out,
            out.stdout,
            out.stderr
        );
        out
    }

    /// Attach `session` to `address` and return the lease epoch the daemon claimed for it. The
    /// epoch comes from the registration response itself, so it is what this process was told it
    /// owns rather than whatever the store happens to say later.
    fn attach(&self, session: &str, address: &str) -> i64 {
        let out = self.run_ok(
            session,
            &[
                "--json",
                "--address",
                address,
                "attach",
                "--session",
                session,
                "--description",
                "postgres process fencing",
            ],
            Duration::from_secs(30),
        );
        out.json("attach")
            .get("lease_epoch")
            .and_then(serde_json::Value::as_i64)
            .expect("a successful attach reports the claimed lease epoch")
    }

    fn status(&self, session: &str, address: &str) -> serde_json::Value {
        self.run_ok(
            session,
            &["--json", "--address", address, "status"],
            Duration::from_secs(30),
        )
        .json("status")
    }

    fn try_status(&self, session: &str, address: &str) -> Option<serde_json::Value> {
        let out = self.try_run(
            session,
            &["--json", "--address", address, "status"],
            Duration::from_secs(30),
        )?;
        if !out.succeeded() {
            return None;
        }
        serde_json::from_str(&out.stdout).ok()
    }

    fn durable_lease_epoch(&self, session: &str, address: &str) -> i64 {
        self.status(session, address)
            .pointer("/lease/lease_epoch")
            .and_then(serde_json::Value::as_i64)
            .expect("the durable lease carries an epoch")
    }

    /// Arm a `telex wait` in its own process and return while it is still blocked.
    ///
    /// `--reconnect-grace-ms 0` turns off the CLI's re-register self-heal *for this waiter only*.
    /// That self-heal is legitimate behaviour -- it is exercised explicitly at the end of the test
    /// -- but a fenced waiter that silently re-registers would climb back to the current epoch and
    /// deliver, which makes "the stale consumer never got it" unfalsifiable.
    fn spawn_wait(&self, session: &str, address: &str, timeout_ms: u64) -> PgBackgroundWait {
        let out_dir = self.root.join(format!("wait-{session}"));
        std::fs::create_dir_all(&out_dir).expect("create the waiter out-dir");
        let (stdout_path, stderr_path) = self
            .capture_paths(&format!("wait-{session}"))
            .expect("waiter capture paths");
        let timeout_arg = timeout_ms.to_string();
        let out_dir_arg = out_dir
            .to_str()
            .expect("the waiter out-dir is valid UTF-8")
            .to_string();
        let mut cmd = self.command(session);
        cmd.args([
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            &timeout_arg,
            "--reconnect-grace-ms",
            "0",
            "--out-dir",
            &out_dir_arg,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::from(
            std::fs::File::create(&stdout_path).expect("waiter stdout capture"),
        ))
        .stderr(std::process::Stdio::from(
            std::fs::File::create(&stderr_path).expect("waiter stderr capture"),
        ));
        let child = cmd.spawn().expect("spawn the background waiter");
        let pid = child.id();
        PgBackgroundWait {
            child,
            pid,
            out_dir,
            stdout_path,
            stderr_path,
            finished: false,
        }
    }

    /// Block until this daemon reports an armed, alive waiter for `session`/`address` owned by
    /// `pid`, and return that waiter row.
    ///
    /// This is the readiness barrier that makes the ordering real rather than hopeful: the signal
    /// is the daemon's own status, so nothing downstream depends on a sleep being long enough, and
    /// the successor cannot attach before the predecessor's consumer is genuinely registered.
    fn wait_until_live_waiter(
        &self,
        session: &str,
        address: &str,
        pid: u32,
        timeout: Duration,
    ) -> serde_json::Value {
        let deadline = Instant::now() + timeout;
        let mut last = serde_json::Value::Null;
        loop {
            if let Some(status) = self.try_status(session, address) {
                let armed = status
                    .get("live_waiters")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|waiters| {
                        waiters
                            .iter()
                            .find(|waiter| {
                                waiter.get("pid").and_then(serde_json::Value::as_u64)
                                    == Some(u64::from(pid))
                                    && waiter.get("session_id").and_then(serde_json::Value::as_str)
                                        == Some(session)
                                    && waiter.get("alive").and_then(serde_json::Value::as_bool)
                                        == Some(true)
                            })
                            .cloned()
                    });
                if let Some(waiter) = armed {
                    return waiter;
                }
                last = status;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon never armed a live waiter for session={session} address={address} \
                 pid={pid}; last status: {last}"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Poll this daemon's recent-error ring until it records a self-demotion for `address`.
    ///
    /// The stale waiter's exit code says it did not get the message; this says *why*: the daemon
    /// itself found it no longer owned the epoch. Returns `None` if nothing was recorded in time.
    fn wait_until_self_demoted(
        &self,
        address: &str,
        timeout: Duration,
    ) -> Option<serde_json::Value> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(out) = self.try_run(
                "cleanup",
                &["--json", "daemon", "status"],
                Duration::from_secs(30),
            ) {
                if out.succeeded() {
                    if let Ok(status) = serde_json::from_str::<serde_json::Value>(&out.stdout) {
                        let demotion = status
                            .get("recent_errors")
                            .and_then(serde_json::Value::as_array)
                            .and_then(|errors| {
                                errors
                                    .iter()
                                    .find(|error| {
                                        error.get("kind").and_then(serde_json::Value::as_str)
                                            == Some("NotOwner")
                                            && error
                                                .get("message")
                                                .and_then(serde_json::Value::as_str)
                                                .is_some_and(|message| {
                                                    message.contains("self-demoted")
                                                        && message.contains(address)
                                                })
                                    })
                                    .cloned()
                            });
                        if demotion.is_some() {
                            return demotion;
                        }
                    }
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// The pid the daemon published in its capability file, so cleanup can fall back to killing the
    /// process this env started -- by recorded pid, never by process name.
    fn daemon_pid(&self) -> Option<u32> {
        let cap = std::fs::read_dir(&self.run_dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with("daemon-") && name.ends_with(".cap"))
            })?;
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(cap).ok()?).ok()?;
        json.get("server_pid")
            .and_then(serde_json::Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
    }

    /// Whether this env's daemon is still serving. A *running* daemon answers `daemon status` with
    /// its full status report, which has no `running` field at all; only the not-running fallback
    /// carries `running: false`. Treating a missing field as "not running" would make teardown
    /// give up before the daemon was actually gone.
    fn daemon_is_running(&self) -> bool {
        let Some(out) = self.try_run(
            "cleanup",
            &["--json", "daemon", "status"],
            Duration::from_secs(30),
        ) else {
            return false;
        };
        if !out.succeeded() {
            return false;
        }
        let Ok(status) = serde_json::from_str::<serde_json::Value>(&out.stdout) else {
            return false;
        };
        status.get("running").and_then(serde_json::Value::as_bool) != Some(false)
            && status.get("instance_id").is_some()
    }

    fn shutdown(&self) {
        if !self.root.exists() {
            return;
        }
        let pid = self.daemon_pid();
        let _ = self.try_run(
            "cleanup",
            &["--json", "daemon", "stop", "--drain"],
            Duration::from_secs(30),
        );
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.daemon_is_running() {
            if Instant::now() >= deadline {
                // A test must never leave a daemon behind for the next one to find; the pid comes
                // from this env's own cap file.
                if let Some(pid) = pid {
                    kill_pid(pid);
                }
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

impl Drop for PgProcessEnv {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A `telex wait` running in its own process, observable while it is still blocked.
struct PgBackgroundWait {
    child: std::process::Child,
    pid: u32,
    out_dir: PathBuf,
    stdout_path: PathBuf,
    stderr_path: PathBuf,
    finished: bool,
}

impl PgBackgroundWait {
    fn still_blocked(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Block until the waiter exits and collect everything it observed: exit code, stdout, stderr,
    /// and its `--out-dir` artifacts. `exit.code` is written last by the product, so its presence
    /// means the artifact set is complete rather than half-written.
    fn finish(&mut self, timeout: Duration) -> PgWaitObservation {
        let deadline = Instant::now() + timeout;
        let code = loop {
            match self.child.try_wait() {
                Ok(Some(status)) => break status.code(),
                Ok(None) if Instant::now() >= deadline => {
                    let _ = self.child.kill();
                    let _ = self.child.wait();
                    self.finished = true;
                    panic!(
                        "the fenced waiter (pid {}) never exited within {timeout:?}; it is still \
                         blocked on a station it no longer owns",
                        self.pid
                    );
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                Err(e) => {
                    self.finished = true;
                    panic!("polling the fenced waiter (pid {}): {e}", self.pid);
                }
            }
        };
        self.finished = true;
        PgWaitObservation {
            code,
            stdout: read_capture_file(&self.stdout_path),
            stderr: read_capture_file(&self.stderr_path),
            status: read_json_file(&self.out_dir.join("status.json")),
            message_artifact: self.out_dir.join("message.json"),
            message: read_json_file(&self.out_dir.join("message.json")),
            exit_code_artifact: std::fs::read_to_string(self.out_dir.join("exit.code"))
                .ok()
                .and_then(|text| text.trim().parse::<i32>().ok()),
        }
    }
}

impl Drop for PgBackgroundWait {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// Everything a finished background waiter left behind.
struct PgWaitObservation {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    status: Option<serde_json::Value>,
    message_artifact: PathBuf,
    message: Option<serde_json::Value>,
    exit_code_artifact: Option<i32>,
}

impl PgWaitObservation {
    fn outcome(&self) -> Option<String> {
        self.status
            .as_ref()
            .and_then(|status| status.get("outcome"))
            .and_then(serde_json::Value::as_str)
            .map(str::to_string)
    }

    fn mentions(&self, needle: &str) -> bool {
        self.stdout.contains(needle)
            || self.stderr.contains(needle)
            || self
                .status
                .as_ref()
                .is_some_and(|status| status.to_string().contains(needle))
            || self
                .message
                .as_ref()
                .is_some_and(|message| message.to_string().contains(needle))
    }

    fn describe(&self) -> String {
        format!(
            "code={:?} outcome={:?} exit_code_artifact={:?} stdout={} stderr={}",
            self.code,
            self.outcome(),
            self.exit_code_artifact,
            self.stdout,
            self.stderr
        )
    }
}

fn read_capture_file(path: &std::path::Path) -> String {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .trim()
        .to_string()
}

fn read_json_file(path: &std::path::Path) -> Option<serde_json::Value> {
    serde_json::from_str(&std::fs::read_to_string(path).ok()?).ok()
}

#[cfg(unix)]
fn kill_pid(pid: u32) {
    if pid == std::process::id() {
        eprintln!("[daemon-postgres] refusing to signal this process");
        return;
    }
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGKILL);
    }
}

#[cfg(windows)]
fn kill_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};
    if pid == std::process::id() {
        eprintln!("[daemon-postgres] refusing to signal this process");
        return;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_TERMINATE, 0, pid);
        if handle != 0 {
            TerminateProcess(handle, 1);
            CloseHandle(handle);
        }
    }
}

#[tokio::test]
async fn sqlite_push_receipts_leave_colliding_postgres_default_untouched() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let Some(url) =
        pg_url_or_skip("sqlite_push_receipts_leave_colliding_postgres_default_untouched")
    else {
        return;
    };
    let schema = format!("telex_push_{}_{}", std::process::id(), now_ms());
    let _schema = PgSchemaGuard::new(pg_config(&url), schema.clone());
    let pg = BackendProfile {
        kind: "postgres".into(),
        url: Some(url),
        auth: Some("password".into()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|p| !p.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".into()),
        schema: Some(schema),
        ..profiles::implicit_sqlite(None)
    };
    let config = write_temp_config("push", &ConfigFile::default());
    let _tree = PgTempTreeGuard::new(config.parent().unwrap().to_owned());
    let env = PgProcessEnv::new("push", &config);
    let path = env.home.join("one's $store.db");
    let local = profiles::implicit_sqlite(Some(path.to_str().unwrap()));
    let selector =
        telex::daemon_reconcile::store_selector_for_key(&profiles::store_key(&local, None))
            .unwrap();
    let (flag, value) = selector.push_flag().unwrap();
    let sqlite = profiles::build(&local, None).await.unwrap();
    let postgres = profiles::build(&pg, None).await.unwrap();
    std::fs::write(
        &config,
        toml::to_string(&ConfigFile {
            default: Some("pg".into()),
            backends: BTreeMap::from([("pg".into(), pg), ("local".into(), local)]),
        })
        .unwrap(),
    )
    .unwrap();

    // Same address and live session in both stores: a wrong-store write cannot
    // pass this test merely because the other store refuses the operation.
    let address = "role:push";
    let session = "push-session";
    let timeout = Duration::from_secs(30);
    env.attach(session, address);
    env.run_ok(
        session,
        &[
            "--backend",
            "local",
            "--address",
            address,
            "attach",
            "--description",
            "SQLite push",
        ],
        timeout,
    );
    let id = insert_message(&sqlite, address).await;
    assert_eq!(insert_message(&postgres, address).await, id);
    let receipt = |verb| {
        env.run_ok(
            session,
            &[
                "--json",
                verb,
                flag,
                value,
                "--address",
                address,
                "--id",
                &id.to_string(),
                "--session",
                session,
            ],
            timeout,
        )
        .json(verb)
    };
    assert_eq!(receipt("ack")["delivery_outcome"], "marked");
    assert_eq!(receipt("handle")["state"], "handled");
    for (backend, consumed) in [(&sqlite, true), (&postgres, false)] {
        let row = backend
            .delivery_for_recipient(id, address)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.consumed_at_ms.is_some(), consumed);
        let dispositions = backend.dispositions_for(id).await.unwrap();
        assert_eq!(dispositions.len(), usize::from(consumed));
        if consumed {
            assert_eq!(dispositions[0].state, "handled");
        }
    }
}

#[tokio::test]
async fn postgres_process_boundary_fences_an_already_active_predecessor_consumer() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let Some(url) =
        pg_url_or_skip("postgres_process_boundary_fences_an_already_active_predecessor_consumer")
    else {
        return;
    };

    let schema = sanitize_ident(&format!(
        "telex_pg_fence_{}_{}",
        std::process::id(),
        now_ms()
    ))
    .expect("derived schema");
    let cfg = pg_config(&url);
    admin_exec(&cfg, &format!("DROP SCHEMA IF EXISTS {schema} CASCADE"))
        .await
        .expect("pre-test schema cleanup");
    // From here on every exit path -- clean return, failed assertion, or panic inside a helper --
    // drops the schema, removes the config tree, and stops both daemons, in reverse declaration
    // order.
    let _schema_guard = PgSchemaGuard::new(cfg.clone(), schema.clone());

    let profile = BackendProfile {
        kind: "postgres".to_string(),
        path: None,
        url: Some(url.clone()),
        auth: Some("password".to_string()),
        password_env: std::env::var("TELEX_PG_PASSWORD")
            .ok()
            .filter(|pw| !pw.is_empty())
            .map(|_| "TELEX_PG_PASSWORD".to_string()),
        password_command: None,
        schema: Some(schema.clone()),
        entra_cred: None,
        entra_scope: None,
    };
    let mut backends = BTreeMap::new();
    backends.insert("pg-fence".to_string(), profile);
    let config_path = write_temp_config(
        "fence",
        &ConfigFile {
            default: Some("pg-fence".to_string()),
            backends,
        },
    );
    let _config_guard = PgTempTreeGuard::new(
        config_path
            .parent()
            .expect("the temp config lives in its own directory")
            .to_path_buf(),
    );

    // Two independent installations: separate homes, separate run dirs, separate daemons. The only
    // thing they share is the Postgres schema.
    let predecessor = PgProcessEnv::new("predecessor", &config_path);
    let successor = PgProcessEnv::new("successor", &config_path);
    let body = "postgres fencing evidence";

    let first_epoch = predecessor.attach(PG_FENCE_PREDECESSOR, PG_FENCE_ADDRESS);
    predecessor.attach(PG_FENCE_SENDER, PG_FENCE_SENDER_ADDRESS);

    // 1. Arm the predecessor's delivery consumer while it is still the undisputed owner, and do not
    //    proceed until its own daemon reports the waiter armed and alive.
    let mut stale = predecessor.spawn_wait(PG_FENCE_PREDECESSOR, PG_FENCE_ADDRESS, 120_000);
    let armed = predecessor.wait_until_live_waiter(
        PG_FENCE_PREDECESSOR,
        PG_FENCE_ADDRESS,
        stale.pid,
        Duration::from_secs(60),
    );
    assert_eq!(
        armed.get("address").and_then(serde_json::Value::as_str),
        Some(PG_FENCE_ADDRESS),
        "the armed waiter must belong to the fenced address: {armed}"
    );

    // 2. Only now does a second machine attach to the same address in the same Postgres store. The
    //    consumer that is about to be fenced is already a live, registered delivery path.
    let second_epoch = successor.attach(PG_FENCE_SUCCESSOR, PG_FENCE_ADDRESS);
    assert!(
        second_epoch > first_epoch,
        "the successor must claim a strictly higher epoch across the process boundary: \
         {first_epoch} -> {second_epoch}"
    );
    assert_eq!(
        successor.durable_lease_epoch(PG_FENCE_SUCCESSOR, PG_FENCE_ADDRESS),
        second_epoch,
        "the durable lease must agree with the epoch the successor was handed"
    );

    // Recorded for the failure messages below. Either state is legitimate evidence: the
    // predecessor's own 5s heartbeat may already have demoted the member. Neither may end in a
    // delivery, so this is context, not an assertion.
    let blocked_at_send = stale.still_blocked();

    // 3. The message is sent after the fence, with the stale consumer already attached to it. The
    //    send runs through the fenced daemon on purpose: it can still write to the store, it just
    //    may not consume from an address it no longer owns.
    predecessor.run_ok(
        PG_FENCE_SENDER,
        &[
            "--json",
            "--address",
            PG_FENCE_SENDER_ADDRESS,
            "send",
            "--session",
            PG_FENCE_SENDER,
            "--from",
            PG_FENCE_SENDER_ADDRESS,
            "--to",
            PG_FENCE_ADDRESS,
            "--body",
            body,
        ],
        Duration::from_secs(30),
    );

    // 4. The current epoch owner -- and only it -- delivers, under the epoch it actually holds.
    let delivered = successor
        .run_ok(
            PG_FENCE_SUCCESSOR,
            &[
                "--json",
                "--address",
                PG_FENCE_ADDRESS,
                "wait",
                "--session",
                PG_FENCE_SUCCESSOR,
                "--timeout-ms",
                "30000",
            ],
            Duration::from_secs(60),
        )
        .json("successor wait");
    assert!(
        delivered
            .get("body")
            .and_then(serde_json::Value::as_str)
            .is_some_and(|got| got.contains(body)),
        "the owning process delivered the wrong message: {delivered}"
    );
    assert_eq!(
        delivered
            .get("lease_epoch")
            .and_then(serde_json::Value::as_i64),
        Some(second_epoch),
        "delivery must be stamped with the epoch the delivering process owns: {delivered}"
    );
    let message_id = delivered
        .get("id")
        .and_then(serde_json::Value::as_i64)
        .expect("delivered message id");

    let acked = successor
        .run_ok(
            PG_FENCE_SUCCESSOR,
            &[
                "--json",
                "--address",
                PG_FENCE_ADDRESS,
                "ack",
                "--session",
                PG_FENCE_SUCCESSOR,
                "--id",
                &message_id.to_string(),
            ],
            Duration::from_secs(30),
        )
        .json("ack");
    assert_eq!(
        acked
            .get("delivery_outcome")
            .and_then(serde_json::Value::as_str),
        Some("marked"),
        "the owning process must be the one that consumes the delivery: {acked}"
    );

    let after_ack = successor.run(
        PG_FENCE_SUCCESSOR,
        &[
            "--json",
            "--address",
            PG_FENCE_ADDRESS,
            "wait",
            "--session",
            PG_FENCE_SUCCESSOR,
            "--timeout-ms",
            "1000",
        ],
        Duration::from_secs(30),
    );
    assert_eq!(
        after_ack.code,
        Some(2),
        "the acked message must not be delivered twice: stdout={} stderr={}",
        after_ack.stdout,
        after_ack.stderr
    );

    // 5. The whole point: the consumer that was already active when the fence landed must have
    //    ended without ever receiving the message, under any epoch.
    let observed = stale.finish(Duration::from_secs(60));
    assert_ne!(
        observed.code,
        Some(0),
        "the fenced consumer (blocked_at_send={blocked_at_send}) reported a delivery: {}",
        observed.describe()
    );
    assert_ne!(
        observed.outcome().as_deref(),
        Some("message"),
        "the fenced consumer recorded a delivery outcome: {}",
        observed.describe()
    );
    assert_ne!(
        observed.outcome().as_deref(),
        Some("idle-timeout"),
        "the fence, not the wait timeout, must be what ends a stale consumer: {}",
        observed.describe()
    );
    assert!(
        observed.message.is_none() && !observed.message_artifact.exists(),
        "the fenced consumer wrote a delivery artifact at {}: {}",
        observed.message_artifact.display(),
        observed.describe()
    );
    assert!(
        !observed.mentions(body),
        "the fenced consumer leaked the message body: {}",
        observed.describe()
    );
    assert_eq!(
        observed.exit_code_artifact,
        observed.code,
        "the waiter's own artifacts must agree with the exit code it returned: {}",
        observed.describe()
    );
    if let Some(demotion) =
        predecessor.wait_until_self_demoted(PG_FENCE_ADDRESS, Duration::from_secs(30))
    {
        assert!(
            demotion
                .get("message")
                .and_then(serde_json::Value::as_str)
                .is_some_and(|message| message.contains(&format!("epoch={first_epoch}"))),
            "the demotion must name the epoch the predecessor was fenced at: {demotion}"
        );
    } else {
        // The recent-error ring is process-local observation. If that
        // diagnostic cannot be read back, the waiter's own durable completion
        // artifact must carry the same direct fence evidence rather than a
        // generic daemon-gone message.
        let detail = observed
            .status
            .as_ref()
            .and_then(|status| status.get("detail"))
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        assert!(
            detail.contains("wait delivery proof lost ownership")
                && detail.contains(&format!("epoch={first_epoch}")),
            "neither daemon status nor the wait artifact proves the ownership fence: \
             detail={detail:?} observation={}",
            observed.describe()
        );
    }

    // 6. Re-registering *is* the documented self-heal, and it legitimately takes the address back.
    //    Even then the acked message stays consumed: the fence protects the delivery, not the
    //    address.
    let third_epoch = predecessor.attach(PG_FENCE_PREDECESSOR, PG_FENCE_ADDRESS);
    assert!(
        third_epoch > second_epoch,
        "a re-registering predecessor must claim a fresh epoch: {second_epoch} -> {third_epoch}"
    );
    let after_reclaim = predecessor.run(
        PG_FENCE_PREDECESSOR,
        &[
            "--json",
            "--address",
            PG_FENCE_ADDRESS,
            "wait",
            "--session",
            PG_FENCE_PREDECESSOR,
            "--timeout-ms",
            "1500",
        ],
        Duration::from_secs(30),
    );
    assert_eq!(
        after_reclaim.code,
        Some(2),
        "a message acked by one daemon process must never be delivered by the other, even after a \
         legitimate re-register: stdout={} stderr={}",
        after_reclaim.stdout,
        after_reclaim.stderr
    );
    assert!(
        !after_reclaim.stdout.contains(body),
        "the reclaimed station leaked the acked message body: {}",
        after_reclaim.stdout
    );

    successor.shutdown();
    predecessor.shutdown();
}
