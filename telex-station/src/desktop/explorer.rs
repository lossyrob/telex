use serde::Deserialize;
use serde_json::Value;
use std::sync::{Arc, OnceLock};
use telex::application_client::{
    observer::{MessagePage, StoreObserver},
    LogicalStoreId,
};
use telex_station::station::Station;
use tokio::sync::{OnceCell, Semaphore};

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Query {
    Messages {
        page: MessagePage,
    },
    Directory {
        after: Option<String>,
        filter: Option<String>,
        limit: i64,
    },
    Detail {
        id: i64,
    },
    Threads {
        before: Option<i64>,
        filter: Option<String>,
        limit: i64,
    },
}

pub(super) struct Access {
    backend: Option<String>,
    database: Option<String>,
    scope: LogicalStoreId,
    connection: OnceCell<StoreObserver>,
    reads: Semaphore,
}
pub(super) type Slot = Arc<OnceLock<Access>>;

impl Access {
    pub fn from_station(s: &Station) -> Self {
        Self {
            backend: s.config.backend.clone(),
            database: s
                .config
                .database
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned()),
            scope: s.client.logical_store_id().clone(),
            connection: OnceCell::new(),
            reads: Semaphore::new(3),
        }
    }
}

#[tauri::command]
pub(super) async fn explore(
    slot: tauri::State<'_, Slot>,
    store: String,
    query: Query,
) -> Result<Value, String> {
    let access = slot
        .get()
        .ok_or("Explorer is waiting for Station's configured store")?;
    if store != access.scope.0 {
        return Err("Explorer store changed; reopen the view".into());
    }
    let _permit = access
        .reads
        .try_acquire()
        .map_err(|_| "Explorer is busy; retry this read")?;
    let db = access
        .connection
        .get_or_try_init(|| {
            StoreObserver::connect(
                access.backend.as_deref(),
                access.database.as_deref(),
                &access.scope,
            )
        })
        .await
        .map_err(|e| format!("Cannot open the selected backend read-only: {e}"))?;
    match query {
        Query::Messages { page } => {
            serde_json::to_value(db.messages(page).await.map_err(|e| e.to_string())?)
        }
        Query::Directory {
            after,
            filter,
            limit,
        } => serde_json::to_value(
            db.directory(after, filter, limit)
                .await
                .map_err(|e| e.to_string())?,
        ),
        Query::Detail { id } => {
            serde_json::to_value(db.detail(id).await.map_err(|e| e.to_string())?)
        }
        Query::Threads {
            before,
            filter,
            limit,
        } => serde_json::to_value(
            db.threads(before, filter, limit)
                .await
                .map_err(|e| e.to_string())?,
        ),
    }
    .map_err(|e| e.to_string())
}
