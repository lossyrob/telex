#![cfg(all(feature = "sqlite", feature = "postgres"))]
//! Backend-wide read-only inspection and newest-first history for Application
//! Client consumers. Postgres legs run only with `TELEX_PG_URL`
//! (`TELEX_PG_REQUIRE=1` refuses to skip) against a per-run schema.

#[path = "support/telex_isolation.rs"]
mod isolation;

use std::sync::Arc;
use telex::application_client::observer::{Direction, MessagePage, StoreObserver};
use telex::application_client::{
    AddressSpec, ApplicationCapability, ApplicationClient, ApplicationClientConfig,
    ApplicationClientError, ApplicationDaemonBootstrap, ApplicationResponsibility,
    ExactDeliveryIdentity, LogicalStoreId, OperationId, RuntimeId, SendRequest,
};
use telex::backend::sqlite::SqliteBackend;
use telex::backend::Backend;
use telex::model::{
    now_ms, Attention, EpochClaimResult, HistoryOrder, HistoryQuery, MessageRow, NewMessage,
};

/// Tests here point `TELEX_CONFIG` at private files; never at a developer's profiles.
static CONFIG_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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

fn page(thread: Option<i64>) -> MessagePage {
    MessagePage {
        direction: Direction::Older,
        cursor: None,
        address_filter: None,
        recipient: None,
        thread_id: thread,
        limit: 10,
    }
}

async fn ids(observer: &StoreObserver, q: MessagePage) -> Vec<i64> {
    observer
        .messages(q)
        .await
        .unwrap()
        .iter()
        .map(|m| m.id)
        .collect()
}

async fn history_ids(backend: &dyn Backend, thread: i64, exact: bool) -> Vec<i64> {
    backend
        .history_page(&HistoryQuery {
            recipient: None,
            unresolved_only: false,
            thread_id: Some(thread),
            exact_thread: exact,
            since_ms: None,
            after_message_id: None,
            limit: 10,
            order: HistoryOrder::Ascending,
        })
        .await
        .unwrap()
        .iter()
        .map(|r| r.message.id)
        .collect()
}

/// Root, a reply in its thread and an unrelated root. Returns their rows.
async fn thread_fixture(backend: &dyn Backend) -> (MessageRow, MessageRow, MessageRow) {
    let root = backend
        .insert_message(&message("agent:a", "desk:one", "First", None))
        .await
        .unwrap();
    let other = backend
        .insert_message(&message("agent:b", "desk:two", "Second", None))
        .await
        .unwrap();
    let reply = backend
        .insert_message(&message("desk:one", "agent:a", "Re: First", Some(root.id)))
        .await
        .unwrap();
    assert_eq!(reply.thread_id, root.id);
    (root, other, reply)
}

/// Exact thread selection on both new surfaces; legacy history keeps matching
/// the message whose id equals the requested thread.
async fn assert_thread_semantics(
    observer: &StoreObserver,
    backend: &dyn Backend,
    root: &MessageRow,
    reply: &MessageRow,
) {
    assert_eq!(
        ids(observer, page(Some(root.id))).await,
        vec![reply.id, root.id]
    );
    assert!(
        ids(observer, page(Some(reply.id))).await.is_empty(),
        "a reply id is not a thread"
    );
    assert_eq!(
        history_ids(backend, root.id, true).await,
        vec![root.id, reply.id]
    );
    assert!(history_ids(backend, reply.id, true).await.is_empty());
    assert_eq!(history_ids(backend, reply.id, false).await, vec![reply.id]);
}

fn write_config(dir: &std::path::Path, body: &str) {
    let config = dir.join("config.toml");
    std::fs::write(&config, body).unwrap();
    std::env::set_var("TELEX_CONFIG", &config);
    std::env::remove_var("TELEX_BACKEND");
}

#[cfg(feature = "history-search")]
async fn assert_subject_search(observer: &StoreObserver, backend: &dyn Backend, root: &MessageRow) {
    let needle = r"50%_\done";
    let subject = format!("{}{needle}", "\u{00e9}".repeat(205));
    let hit = backend
        .insert_message(&message("desk:one", "agent:a", &subject, Some(root.id)))
        .await
        .unwrap();
    backend
        .insert_disposition(hit.id, "agent:a", "deferred", None, None)
        .await
        .unwrap();
    backend
        .insert_disposition(hit.id, "agent:copy", "handled", None, None)
        .await
        .unwrap();
    let mut other = message("agent:a", "desk:one", "50XXdone", None);
    other.body = needle.into();
    let miss = backend.insert_message(&other).await.unwrap();
    other.subject = None;
    backend.insert_message(&other).await.unwrap();

    let state = || async {
        serde_json::json!([
            observer.detail(hit.id).await.unwrap(),
            observer.detail(miss.id).await.unwrap(),
            backend.get_lease("agent:a").await.unwrap(),
            backend.get_lease("desk:one").await.unwrap(),
        ])
    };
    let before = state().await;
    let empty = observer.search_subject(needle, None, 2).await.unwrap();
    assert!(empty.hits.is_empty());
    assert_eq!(empty.next_before, Some(miss.id));
    let found = observer
        .search_subject(needle, empty.next_before, 1)
        .await
        .unwrap();
    assert_eq!(found.hits.len(), 1);
    let row = &found.hits[0];
    assert_eq!(row.id, hit.id);
    assert_eq!(row.match_position, 206);
    assert_eq!(row.subject_preview.as_ref().unwrap().chars().count(), 200);
    let wrong_case = observer
        .search_subject(r"50%_\Done", empty.next_before, 1)
        .await
        .unwrap();
    assert!(wrong_case.hits.is_empty());
    assert_eq!(wrong_case.next_before, found.next_before);
    assert_eq!((row.thread_id, row.parent_id), (root.id, Some(root.id)));
    let first = observer.history_thread(root.id, None, 1).await.unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].id, hit.id);
    assert_eq!(first[0].latest_disposition.as_deref(), Some("deferred"));
    assert_eq!(first[0].subject.as_ref().unwrap().chars().count(), 200);
    let older = observer
        .history_thread(root.id, Some(hit.id), 10)
        .await
        .unwrap();
    let explorer = observer
        .messages(MessagePage {
            cursor: Some(hit.id),
            ..page(Some(root.id))
        })
        .await
        .unwrap();
    assert_eq!(
        serde_json::to_value(older).unwrap(),
        serde_json::to_value(explorer).unwrap()
    );
    assert!(observer
        .history_thread(hit.id, None, 10)
        .await
        .unwrap()
        .is_empty());
    let thread = ids(observer, page(Some(row.thread_id))).await;
    assert_eq!(thread.first(), Some(&hit.id));
    assert_eq!(thread.last(), Some(&root.id));
    assert!(!thread.contains(&miss.id));
    assert_eq!(found.next_before, Some(hit.id));
    let rest = observer
        .search_subject(needle, found.next_before, 100)
        .await
        .unwrap();
    assert!(rest.hits.is_empty() && rest.next_before.is_none());
    assert_eq!(state().await, before);
    for (value, cursor, window) in [
        (" ", None, 1),
        ("x\0y", None, 1),
        ("x", Some(0), 1),
        ("x", None, 101),
    ] {
        assert!(matches!(
            observer.search_subject(value, cursor, window).await,
            Err(ApplicationClientError::InvalidRequest(_))
        ));
    }
}

fn scratch(label: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "telex-observer-{label}-{}-{}",
        std::process::id(),
        now_ms()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn store_observer_pages_threads_and_refuses_mismatches() {
    let _lock = CONFIG_LOCK.lock().await;
    let dir = scratch("sqlite");
    write_config(
        &dir,
        "[backends.pg]\nkind = \"postgres\"\nurl = \"host=127.0.0.1 port=1 user=nobody dbname=none\"\n",
    );
    let path = dir.join("store.db").to_string_lossy().into_owned();
    let backend = SqliteBackend::open(&path).unwrap();
    backend.init_schema().await.unwrap();
    let store = LogicalStoreId(backend.logical_store_id().await.unwrap());
    let (first, second, reply) = thread_fixture(&backend).await;

    let observer = StoreObserver::connect(None, Some(&path), &store)
        .await
        .unwrap();
    let q = MessagePage {
        limit: 2,
        ..page(None)
    };
    assert_eq!(ids(&observer, q.clone()).await, vec![reply.id, second.id]);
    assert_eq!(
        ids(
            &observer,
            MessagePage {
                cursor: Some(second.id),
                ..q.clone()
            }
        )
        .await,
        vec![first.id]
    );
    assert_eq!(
        ids(
            &observer,
            MessagePage {
                address_filter: Some("DESK:TWO".into()),
                ..q.clone()
            }
        )
        .await,
        vec![second.id]
    );
    assert_thread_semantics(&observer, &backend, &first, &reply).await;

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
        observer.messages(MessagePage { limit: 0, ..q }).await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));

    #[cfg(feature = "history-search")]
    assert_subject_search(&observer, &backend, &first).await;

    let admin = rusqlite::Connection::open(&path).unwrap();
    #[cfg(feature = "history-search")]
    {
        admin
            .execute("UPDATE messages SET thread_id=NULL WHERE id=?1", [first.id])
            .unwrap();
        let root = observer
            .history_thread(first.id, Some(reply.id), 1)
            .await
            .unwrap();
        assert_eq!((root[0].id, root[0].thread_id), (first.id, first.id));
        assert!(observer
            .history_thread(first.id, Some(first.id), 1)
            .await
            .unwrap()
            .is_empty());
        admin
            .execute("DELETE FROM messages WHERE id=?1", [first.id])
            .unwrap();
        let orphaned = observer
            .history_thread(first.id, Some(reply.id + 1), 10)
            .await
            .unwrap();
        assert_eq!(orphaned.len(), 1);
        assert_eq!(orphaned[0].id, reply.id);
    }
    // The store behind an open observer changes: every read refuses it.
    admin
        .execute(
            "UPDATE application_store_identity SET logical_store_id='store-v1-swapped'",
            [],
        )
        .unwrap();
    for result in [
        #[cfg(feature = "history-search")]
        observer.search_subject("First", None, 5).await.map(|_| ()),
        #[cfg(feature = "history-search")]
        observer.history_thread(first.id, None, 5).await.map(|_| ()),
        observer.messages(page(None)).await.map(|_| ()),
        observer.threads(None, None, 5).await.map(|_| ()),
        observer.directory(None, None, 5).await.map(|_| ()),
        observer.detail(first.id).await.map(|_| ()),
    ] {
        assert!(
            matches!(&result, Err(ApplicationClientError::StoreBindingMismatch { current, .. }) if current.0 == "store-v1-swapped"),
            "{result:?}"
        );
    }
    drop(admin);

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

#[tokio::test]
async fn postgres_readonly_backend_cannot_release_and_reads_one_store() {
    let Some(url) = isolation::postgres_url_or_fail_closed("postgres readonly observer") else {
        return;
    };
    let _lock = CONFIG_LOCK.lock().await;
    let dir = scratch("pg");
    let schema = format!("obs_{}_{}", std::process::id(), now_ms());
    write_config(
        &dir,
        &format!(
            "[backends.pgobs]\nkind = \"postgres\"\nurl = {}\nschema = \"{schema}\"\n",
            toml::Value::String(url.clone())
        ),
    );
    let (_, profile) = telex::profiles::resolve(Some("pgobs"), None).unwrap();
    let writable = telex::profiles::build(&profile, None).await.unwrap();
    let readonly: Arc<dyn Backend> = telex::profiles::build_readonly(&profile, None)
        .await
        .unwrap();

    // The read-only backend refuses to open its writable release connection.
    let address = "bench:observer-lease";
    let claimed = match writable
        .claim_epoch_lease(address, "owner-a", 15)
        .await
        .unwrap()
    {
        EpochClaimResult::Claimed(c) => c,
        other => panic!("expected a claim, got {other:?}"),
    };
    let refused = readonly
        .release_epoch_lease(address, "owner-a", claimed.lease_epoch)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("read-only"), "{refused:#}");
    match writable
        .claim_epoch_lease(address, "owner-b", 15)
        .await
        .unwrap()
    {
        EpochClaimResult::AlreadyOwned {
            lease_epoch,
            owner_instance_id,
            ..
        } => {
            assert_eq!(
                (lease_epoch, owner_instance_id.as_str()),
                (claimed.lease_epoch, "owner-a")
            );
        }
        other => panic!("the lease must stay with its owner, got {other:?}"),
    }

    let store = LogicalStoreId(writable.logical_store_id().await.unwrap());
    let (root, _other, reply) = thread_fixture(writable.as_ref()).await;
    let observer = StoreObserver::connect(Some("pgobs"), None, &store)
        .await
        .unwrap();
    assert_thread_semantics(&observer, readonly.as_ref(), &root, &reply).await;
    assert_eq!(
        observer.detail(reply.id).await.unwrap().message.thread_id,
        root.id
    );

    #[cfg(feature = "history-search")]
    assert_subject_search(&observer, writable.as_ref(), &root).await;

    let (admin, connection) = tokio_postgres::connect(&url, tokio_postgres::NoTls)
        .await
        .unwrap();
    tokio::spawn(connection);
    admin
        .batch_execute(&format!(
            "UPDATE \"{schema}\".application_store_identity SET logical_store_id='store-v1-swapped'"
        ))
        .await
        .unwrap();
    for result in [
        #[cfg(feature = "history-search")]
        observer.search_subject("First", None, 5).await.map(|_| ()),
        #[cfg(feature = "history-search")]
        observer.history_thread(root.id, None, 5).await.map(|_| ()),
        observer.messages(page(None)).await.map(|_| ()),
        observer.threads(None, None, 5).await.map(|_| ()),
        observer.directory(None, None, 5).await.map(|_| ()),
        observer.detail(root.id).await.map(|_| ()),
    ] {
        assert!(
            matches!(&result, Err(ApplicationClientError::StoreBindingMismatch { current, .. }) if current.0 == "store-v1-swapped"),
            "{result:?}"
        );
    }
    drop((observer, readonly, writable));
    admin
        .batch_execute(&format!("DROP SCHEMA \"{schema}\" CASCADE"))
        .await
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recent_and_disposition_history_bind_exact_recipient_and_thread() {
    let _lock = CONFIG_LOCK.lock().await;
    let _guard = isolation::ENV_LOCK.lock().await;
    let f = isolation::Isolation::new("observer-history");
    let _env = f.apply_env();
    let client = |name: &str| {
        ApplicationClient::connect_with_daemon(
            ApplicationClientConfig {
                responsibility: ApplicationResponsibility(name.into()),
                backend: None,
                db_override: Some(f.db_path.to_string_lossy().into_owned()),
            },
            ApplicationDaemonBootstrap::InstalledCurrent {
                trusted_root: f.trusted_root(),
            },
        )
    };
    let spec = |address: &str| AddressSpec {
        address: address.into(),
        capability: ApplicationCapability::Bidirectional,
        description: None,
        scope: None,
        tags: None,
    };
    let desk = client("history-desk").await.unwrap();
    assert!(
        desk.attach(&[spec("desk:primary"), spec("desk:copy")])
            .await
            .ready
    );
    let agent = client("history-agent").await.unwrap();
    assert!(agent.attach(&[spec("agent:sender")]).await.ready);
    let send = |subject: &str, cc: Vec<String>| SendRequest {
        sender: "agent:sender".into(),
        to: "desk:primary".into(),
        cc,
        subject: Some(subject.into()),
        kind: "question".into(),
        attention: "background".into(),
        body: "Synthetic fixture only.".into(),
        metadata: None,
        requires_disposition: true,
        operation_id: OperationId(RuntimeId::fresh().unwrap().0),
        retry_budget: 1,
    };
    let first = agent
        .send(send("First", vec!["desk:copy".into()]))
        .await
        .unwrap()
        .message_id;
    let second = agent.send(send("Second", vec![])).await.unwrap().message_id;

    let recent: Vec<i64> = desk
        .recent_history("desk:primary".into(), None, 10)
        .await
        .unwrap()
        .iter()
        .map(|i| i.message.id)
        .collect();
    assert_eq!(recent, vec![second, first], "newest first");
    assert_eq!(
        desk.recent_history("desk:primary".into(), None, 1)
            .await
            .unwrap()
            .len(),
        1
    );
    let copy = desk
        .recent_history("desk:copy".into(), None, 10)
        .await
        .unwrap();
    assert_eq!(
        copy.iter().map(|i| i.message.id).collect::<Vec<_>>(),
        vec![first],
        "copies are history"
    );
    assert!(desk
        .recent_history("desk:primary".into(), Some(first), 10)
        .await
        .unwrap()
        .iter()
        .all(|i| i.message.thread_id == first));
    assert!(matches!(
        desk.recent_history("agent:sender".into(), None, 10).await,
        Err(ApplicationClientError::MembershipLost { .. }
            | ApplicationClientError::InvalidRequest(_))
    ));

    let key = |item: &telex::application_client::HistoryItem| ExactDeliveryIdentity {
        logical_store_id: item.logical_store_id.clone(),
        message_id: item.message.id,
        recipient: item.delivery.as_ref().unwrap().recipient.clone(),
        delivery_id: item.delivery.as_ref().unwrap().id,
    };
    let primary = desk
        .recent_history("desk:primary".into(), Some(first), 1)
        .await
        .unwrap();
    let primary_key = key(&primary[0]);
    let copy_key = key(&copy[0]);
    desk.disposition(
        "desk:primary",
        &primary_key,
        "deferred",
        Some("primary note"),
    )
    .await
    .unwrap();
    desk.disposition(
        "desk:primary",
        &primary_key,
        "handled",
        Some("primary done"),
    )
    .await
    .unwrap();
    desk.disposition("desk:copy", &copy_key, "handled", Some("copy note"))
        .await
        .unwrap();
    let own = desk.disposition_history(&primary_key, 10).await.unwrap();
    assert_eq!(
        own.iter()
            .map(|d| (d.recipient.as_str(), d.state.as_str()))
            .collect::<Vec<_>>(),
        vec![("desk:primary", "handled"), ("desk:primary", "deferred")],
        "only this recipient's records, newest first"
    );
    assert_eq!(
        desk.disposition_history(&primary_key, 1)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        desk.disposition_history(&copy_key, 10).await.unwrap()[0]
            .note
            .as_deref(),
        Some("copy note")
    );
    for wrong in [
        ExactDeliveryIdentity {
            delivery_id: copy_key.delivery_id,
            ..primary_key.clone()
        },
        ExactDeliveryIdentity {
            message_id: second,
            ..primary_key.clone()
        },
        ExactDeliveryIdentity {
            logical_store_id: LogicalStoreId("store-v1-other".into()),
            ..primary_key.clone()
        },
    ] {
        assert!(
            matches!(
                desk.disposition_history(&wrong, 10).await,
                Err(ApplicationClientError::DeliveryMismatch { .. })
            ),
            "{wrong:?}"
        );
    }
    assert!(matches!(
        desk.disposition_history(&primary_key, 0).await,
        Err(ApplicationClientError::InvalidRequest(_))
    ));
}
