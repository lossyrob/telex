#![cfg(all(feature = "sqlite", feature = "postgres"))]
//! Backend-wide read-only inspection for Application Client consumers.

use telex::application_client::observer::{Direction, MessagePage, StoreObserver};
use telex::application_client::{
    ApplicationClient, ApplicationClientConfig, ApplicationClientError, ApplicationResponsibility,
    LogicalStoreId,
};
use telex::backend::sqlite::SqliteBackend;
use telex::backend::Backend;
use telex::model::{now_ms, Attention, NewMessage};

fn message(from: &str, to: &str, subject: &str, parent: Option<i64>) -> NewMessage {
    NewMessage {
        parent_id: parent,
        from_addr: Some(from.into()),
        to_addr: to.into(),
        kind: "question".into(),
        attention: Attention::Background,
        requires_disposition: true,
        subject: Some(subject.into()),
        body: "Synthetic fixture only.".into(),
        sent_at_ms: now_ms(),
        ..Default::default()
    }
}

#[tokio::test]
async fn store_observer_pages_threads_and_refuses_mismatches() {
    let dir = std::env::temp_dir().join(format!(
        "telex-observer-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    // Never resolve the developer's own backend profiles.
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        "[backends.pg]\nkind = \"postgres\"\nurl = \"host=127.0.0.1 port=1 user=nobody dbname=none\"\n",
    )
    .unwrap();
    std::env::set_var("TELEX_CONFIG", &config);
    std::env::remove_var("TELEX_BACKEND");
    let path = dir.join("store.db").to_string_lossy().into_owned();
    let backend = SqliteBackend::open(&path).unwrap();
    backend.init_schema().await.unwrap();
    let store = LogicalStoreId(backend.logical_store_id().await.unwrap());

    let first = backend
        .insert_message(&message("agent:a", "desk:one", "First", None))
        .await
        .unwrap();
    let second = backend
        .insert_message(&message("agent:b", "desk:two", "Second", None))
        .await
        .unwrap();
    let reply = backend
        .insert_message(&message("desk:one", "agent:a", "Re: First", Some(first.id)))
        .await
        .unwrap();

    let observer = StoreObserver::connect(None, Some(&path), &store)
        .await
        .unwrap();
    let page = MessagePage {
        direction: Direction::Older,
        cursor: None,
        address_filter: None,
        recipient: None,
        thread_id: None,
        limit: 2,
    };
    let newest = observer.messages(page.clone()).await.unwrap();
    assert_eq!(
        newest.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![reply.id, second.id]
    );
    let older = observer
        .messages(MessagePage {
            cursor: Some(second.id),
            ..page.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        older.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![first.id]
    );
    let filtered = observer
        .messages(MessagePage {
            address_filter: Some("DESK:TWO".into()),
            ..page.clone()
        })
        .await
        .unwrap();
    assert_eq!(
        filtered.iter().map(|m| m.id).collect::<Vec<_>>(),
        vec![second.id]
    );

    let threads = observer.threads(None, None, 1).await.unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].thread_id, first.id, "newest activity first");
    assert_eq!(threads[0].messages, 2);
    assert_eq!(threads[0].last_id, reply.id);
    let rest = observer
        .threads(Some(threads[0].last_id), None, 10)
        .await
        .unwrap();
    assert_eq!(
        rest.iter().map(|t| t.thread_id).collect::<Vec<_>>(),
        vec![second.id]
    );

    let detail = observer.detail(reply.id).await.unwrap();
    assert_eq!(detail.message.thread_id, first.id);
    assert!(observer.directory(None, None, 10).await.is_ok());

    assert!(matches!(
        observer.messages(MessagePage { limit: 0, ..page }).await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));
    assert!(matches!(
        StoreObserver::connect(None, Some(&path), &LogicalStoreId("store-v1-other".into())).await,
        Err(ApplicationClientError::StoreBindingMismatch { .. })
    ));
    // A SQLite override never silently selects (or overrides) a Postgres profile.
    assert!(matches!(
        StoreObserver::connect(Some("pg"), Some(&path), &store).await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));
    assert!(matches!(
        ApplicationClient::connect(ApplicationClientConfig {
            responsibility: ApplicationResponsibility("observer-test".into()),
            backend: Some("pg".into()),
            db_override: Some(path.clone()),
        })
        .await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));
    drop(observer);
    drop(backend);
    let _ = std::fs::remove_dir_all(&dir);
}
