#![cfg(all(
    feature = "history-search",
    any(feature = "sqlite", feature = "postgres")
))]
//! Journaled backend writes only; raw message fixtures do not create deltas.

#[path = "support/telex_isolation.rs"]
mod isolation;

use serde_json::json;
use telex::application_client::observer::{HistoryCursor, StoreObserver};
use telex::application_client::{ApplicationClientError, LogicalStoreId};
use telex::backend::Backend;
use telex::model::{now_ms, NewMessage, StoreDeltaRetentionPolicy};

async fn exercise(writer: &dyn Backend, observer: &StoreObserver) -> HistoryCursor {
    let message = NewMessage {
        from_addr: Some("test:sender".into()),
        to_addr: "test:primary".into(),
        subject: Some("private subject".into()),
        body: "private body".into(),
        requires_disposition: true,
        sent_at_ms: now_ms(),
        ..Default::default()
    };
    let old = writer.insert_message(&message).await.unwrap();
    let start = observer.history_checkpoint().await.unwrap();
    let saved = serde_json::to_string(&start).unwrap();
    writer
        .append_state_delta("operation", "private operation", "{}")
        .await
        .unwrap();
    let new = writer
        .insert_message(&NewMessage {
            cc: Some("test:copy".into()),
            ..message
        })
        .await
        .unwrap();
    writer
        .insert_disposition(
            old.id,
            "test:primary",
            "handled",
            Some("private note"),
            None,
        )
        .await
        .unwrap();
    let version = writer.current_state_version().await.unwrap();
    let before = json!([
        observer.detail(old.id).await.unwrap(),
        observer.detail(new.id).await.unwrap()
    ]);

    let resumed = serde_json::from_str(&saved).unwrap();
    let empty = observer.history_changes(&resumed, 1).await.unwrap();
    assert!(empty.changes.is_empty());
    assert_eq!(empty.next.after_version, start.after_version + 1);
    assert_eq!(empty.next.current_version, version);
    let cc = observer.history_changes(&empty.next, 1).await.unwrap();
    assert_eq!(
        json!(cc.changes),
        json!([{"kind":"consumption","message_id":new.id}])
    );
    let page = observer.history_changes(&cc.next, 100).await.unwrap();
    assert_eq!(
        json!(page),
        json!({
            "changes": [
                {"kind":"message","message_id":new.id},
                {"kind":"consumption","message_id":old.id},
                {"kind":"disposition","message_id":old.id}
            ],
            "next":{"logical_store_id":start.logical_store_id,"after_version":version,"current_version":version}
        })
    );
    let caught_up = observer.history_changes(&page.next, 1).await.unwrap();
    assert!(caught_up.changes.is_empty());
    assert_eq!(caught_up.next, page.next);
    assert_eq!(writer.current_state_version().await.unwrap(), version);
    assert_eq!(
        before,
        json!([
            observer.detail(old.id).await.unwrap(),
            observer.detail(new.id).await.unwrap()
        ])
    );

    let foreign = HistoryCursor {
        logical_store_id: LogicalStoreId("other-store".into()),
        ..start.clone()
    };
    assert!(matches!(
        observer.history_changes(&foreign, 1).await,
        Err(ApplicationClientError::StoreBindingMismatch { .. })
    ));
    for limit in [0, 101] {
        assert!(matches!(
            observer.history_changes(&start, limit).await,
            Err(ApplicationClientError::InvalidRequest(_))
        ));
    }
    writer
        .cleanup_state_deltas(StoreDeltaRetentionPolicy {
            before_version: version + 1,
            max_delete: 100,
        })
        .await
        .unwrap();
    assert!(matches!(
        observer.history_changes(&start, 100).await,
        Err(ApplicationClientError::ResyncRequired { .. })
    ));
    assert_eq!(observer.history_checkpoint().await.unwrap(), page.next);
    writer
        .append_state_delta("disposition", "private", r#"{"message_id":"private"}"#)
        .await
        .unwrap();
    let err = observer.history_changes(&page.next, 1).await.unwrap_err();
    assert!(!format!("{err:?}").contains("private"));
    observer.history_checkpoint().await.unwrap()
}

async fn verify_swapped(observer: &StoreObserver, cursor: &HistoryCursor) {
    assert!(matches!(
        observer.history_checkpoint().await,
        Err(ApplicationClientError::StoreBindingMismatch { .. })
    ));
    assert!(matches!(
        observer.history_changes(cursor, 1).await,
        Err(ApplicationClientError::StoreBindingMismatch { .. })
    ));
}

#[cfg(feature = "sqlite")]
#[tokio::test]
async fn sqlite_journal_rejects_gaps_and_regression_mid_page() {
    let _lock = isolation::ENV_LOCK.lock().await;
    let f = isolation::Isolation::new_empty("journal");
    let _env = f.apply_env();
    let path = f.db_path.to_str().unwrap();
    let writer = telex::backend::sqlite::SqliteBackend::open(path).unwrap();
    writer.init_schema().await.unwrap();
    let store = LogicalStoreId(writer.logical_store_id().await.unwrap());
    let observer = StoreObserver::connect(None, Some(path), &store)
        .await
        .unwrap();
    let start = exercise(&writer, &observer).await;
    for _ in 0..3 {
        writer
            .append_state_delta("compound", "step", "{}")
            .await
            .unwrap();
    }
    let partial = observer.history_changes(&start, 1).await.unwrap().next;
    let admin = rusqlite::Connection::open(path).unwrap();
    admin
        .execute(
            "DELETE FROM application_state_deltas WHERE version=?1",
            [start.after_version + 2],
        )
        .unwrap();
    assert!(matches!(
        observer.history_changes(&start, 3).await,
        Err(ApplicationClientError::ResyncRequired { .. })
    ));
    admin
        .execute(
            "UPDATE application_state_version SET version=?1",
            [partial.after_version],
        )
        .unwrap();
    assert!(matches!(observer.history_changes(&partial, 1).await,
        Err(ApplicationClientError::ResyncRequired { expected_version, observed_version })
            if expected_version == partial.current_version && observed_version == partial.after_version));
    admin
        .execute(
            "UPDATE application_store_identity SET logical_store_id='swapped'",
            [],
        )
        .unwrap();
    verify_swapped(&observer, &start).await;
}

#[cfg(feature = "postgres")]
#[tokio::test]
async fn postgres_journal_checks_store_and_continuity() {
    let Some(url) = isolation::postgres_url_or_fail_closed("history changes") else {
        return;
    };
    let _lock = isolation::ENV_LOCK.lock().await;
    let f = isolation::Isolation::new_empty("journal-pg");
    let mut env = f.apply_env();
    env.unset("TELEX_DB");
    let schema = format!("journal_{}_{}", std::process::id(), now_ms());
    std::fs::write(
        &f.config_path,
        format!(
            "[backends.journal]\nkind = \"postgres\"\nurl = {}\nschema = \"{schema}\"\n",
            toml::Value::String(url.clone())
        ),
    )
    .unwrap();
    let (_, profile) = telex::profiles::resolve(Some("journal"), None).unwrap();
    let writer = telex::profiles::build(&profile, None).await.unwrap();
    let store = LogicalStoreId(writer.logical_store_id().await.unwrap());
    let observer = StoreObserver::connect(Some("journal"), None, &store)
        .await
        .unwrap();
    std::fs::remove_file(&f.config_path).unwrap();
    let cursor = exercise(writer.as_ref(), &observer).await;
    let (admin, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "UPDATE \"{schema}\".application_store_identity SET logical_store_id='swapped'"
        ))
        .await
        .unwrap();
    verify_swapped(&observer, &cursor).await;
    drop((observer, writer));
    admin
        .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
        .await
        .unwrap();
}
