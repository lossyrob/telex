//! Store-wide inspection, separate from recipient-scoped attendance. This
//! capability has no authoring, acknowledgment, membership or maintenance API.
use super::{unavailable, ApplicationClientError, LogicalStoreId};
use crate::{
    backend::Backend,
    model::{DeliveryRow, DispositionRow, MessageRow},
};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Older,
    Newer,
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MessagePage {
    pub direction: Direction,
    pub cursor: Option<i64>,
    pub address_filter: Option<String>,
    pub recipient: Option<String>,
    pub thread_id: Option<i64>,
    pub limit: i64,
}

#[derive(Debug, Serialize)]
pub struct MessageSummary {
    pub id: i64,
    pub thread_id: i64,
    pub parent_id: Option<i64>,
    pub from_addr: Option<String>,
    pub to_addr: String,
    pub kind: String,
    pub attention: String,
    pub requires_disposition: bool,
    pub subject: Option<String>,
    pub created_at_ms: i64,
    pub latest_disposition: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct ThreadSummary {
    pub thread_id: i64,
    pub subject: Option<String>,
    pub root_from: Option<String>,
    pub root_to: Option<String>,
    pub root_attention: Option<String>,
    pub messages: i64,
    /// Messages in the thread that require a primary disposition and have no
    /// terminal disposition from their primary recipient.
    pub open: i64,
    pub first_ms: i64,
    pub last_id: i64,
    pub last_ms: i64,
    pub last_from: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct DirectoryEntry {
    pub address: String,
    pub description: Option<String>,
    pub scope: Option<String>,
    pub tags: Option<String>,
    pub occupied: bool,
    pub queued: i64,
}

#[derive(Serialize)]
pub struct MessageDetail {
    pub message: MessageRow,
    pub deliveries: Vec<DeliveryRow>,
    pub dispositions: Vec<DispositionRow>,
}

pub struct StoreObserver {
    backend: Arc<dyn Backend>,
    expected: LogicalStoreId,
}

type Result<T> = std::result::Result<T, ApplicationClientError>;
fn invalid(message: &str) -> ApplicationClientError {
    ApplicationClientError::InvalidRequest(message.into())
}

impl StoreObserver {
    pub async fn connect(
        profile: Option<&str>,
        database: Option<&str>,
        expected: &LogicalStoreId,
    ) -> Result<Self> {
        let (_, profile) = crate::profiles::resolve(profile, database).map_err(unavailable)?;
        if database.is_some() && profile.kind != "sqlite" {
            return Err(invalid(
                "SQLite override does not match the selected backend",
            ));
        }
        let backend = crate::profiles::build_readonly(&profile, database)
            .await
            .map_err(unavailable)?;
        let observer = Self {
            backend,
            expected: expected.clone(),
        };
        observer.check_store().await?;
        Ok(observer)
    }

    async fn check_store(&self) -> Result<()> {
        let current = LogicalStoreId(self.backend.logical_store_id().await.map_err(unavailable)?);
        if current != self.expected {
            return Err(ApplicationClientError::StoreBindingMismatch {
                staged: self.expected.clone(),
                current,
            });
        }
        Ok(())
    }

    /// Strict ID keysets, newest first for `Older`, oldest first for `Newer`.
    /// The optional substring filter matches sender/primary destination; the
    /// exact recipient filter includes copies without making them obligations.
    pub async fn messages(&self, q: MessagePage) -> Result<Vec<MessageSummary>> {
        if !(1..=100).contains(&q.limit)
            || q.cursor.is_some_and(|id| id < 0)
            || q.thread_id.is_some_and(|id| id <= 0)
        {
            return Err(invalid("invalid explorer cursor, thread or page size"));
        }
        self.backend
            .observer_messages(&self.expected.0, &q)
            .await
            .map_err(|e| self.read_error(e))
    }
    /// Threads newest activity first. `before` is the previous page's last
    /// `last_id`; the filter keeps threads with any matching sender or primary
    /// destination, while counts cover the whole thread.
    pub async fn threads(
        &self,
        before: Option<i64>,
        filter: Option<String>,
        limit: i64,
    ) -> Result<Vec<ThreadSummary>> {
        if !(1..=100).contains(&limit) || before.is_some_and(|id| id < 0) {
            return Err(invalid("invalid thread cursor or page size"));
        }
        self.backend
            .observer_threads(&self.expected.0, before.unwrap_or(i64::MAX), filter, limit)
            .await
            .map_err(|e| self.read_error(e))
    }
    pub async fn directory(
        &self,
        after: Option<String>,
        filter: Option<String>,
        limit: i64,
    ) -> Result<Vec<DirectoryEntry>> {
        if !(1..=100).contains(&limit) {
            return Err(invalid("invalid directory page size"));
        }
        let secs = match std::env::var("TELEX_LIVENESS_WINDOW_SECS") {
            Ok(s) => s
                .parse::<i64>()
                .map_err(|_| invalid("invalid liveness window"))?,
            Err(std::env::VarError::NotPresent) => 15,
            Err(_) => return Err(invalid("invalid liveness window")),
        };
        if secs < 0 {
            return Err(invalid("negative liveness window"));
        }
        self.backend
            .observer_directory(
                &self.expected.0,
                after,
                filter,
                limit,
                secs.saturating_mul(1000),
            )
            .await
            .map_err(|e| self.read_error(e))
    }
    pub async fn detail(&self, id: i64) -> Result<MessageDetail> {
        let detail = self
            .backend
            .observer_detail(&self.expected.0, id)
            .await
            .map_err(|e| self.read_error(e))?
            .ok_or_else(|| invalid("message not available on selected backend"))?;
        Ok(MessageDetail {
            message: detail.message,
            deliveries: detail.deliveries,
            dispositions: detail.dispositions,
        })
    }

    /// A read that found another store reports the binding mismatch, not an
    /// outage; anything else is unavailable.
    fn read_error(&self, e: anyhow::Error) -> ApplicationClientError {
        match e.downcast_ref::<crate::backend::StoreIdentityMismatch>() {
            Some(m) => ApplicationClientError::StoreBindingMismatch {
                staged: self.expected.clone(),
                current: LogicalStoreId(m.current.clone()),
            },
            None => unavailable(e),
        }
    }
}
