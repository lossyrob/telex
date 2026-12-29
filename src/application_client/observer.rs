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

/// Experimental subject search result. This API may change.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
pub struct SubjectHit {
    pub id: i64,
    pub thread_id: i64,
    pub parent_id: Option<i64>,
    pub from_addr: Option<String>,
    pub to_addr: String,
    pub created_at_ms: i64,
    pub subject_preview: Option<String>,
    /// One-based character position in the full subject, not the preview.
    pub match_position: i64,
}

/// Experimental subject search page. This API may change.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
pub struct SubjectPage {
    pub hits: Vec<SubjectHit>,
    /// Exclusive cursor over examined messages, even when no subject matched.
    pub next_before: Option<i64>,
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

/// Experimental checkpoint for one logical store. Save the whole cursor:
/// `current_version` detects an observed regression even partway through a backlog.
/// After a restore or history replacement, discard saved cursors, take a new
/// checkpoint and rebuild the browse. Reused versions can hide changes even
/// when the logical store ID is unchanged.
#[cfg(feature = "history-search")]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryCursor {
    pub logical_store_id: LogicalStoreId,
    pub after_version: i64,
    pub current_version: i64,
}

/// Experimental journal classification. This API may change.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryChangeKind {
    Message,
    /// Includes automatic CC consumption and terminal closure, not just explicit ACKs.
    Consumption,
    /// May be automated, not proof of human action. See the optional `origin`
    /// on each disposition returned by [`StoreObserver::detail`].
    Disposition,
}

/// Experimental message reference, not a snapshot of the message. This API may change.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
pub struct HistoryChange {
    pub kind: HistoryChangeKind,
    pub message_id: i64,
}

/// Recorded journal fields only. They can outlive current message detail.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
pub struct HistoryChangeEvidence {
    pub version: i64,
    #[serde(flatten)]
    pub change: HistoryChange,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recipient: Option<String>,
    /// Only canonical disposition states. `None` does not rule out a disposition.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub state: Option<crate::model::Disposition>,
    /// Only the structured `daemon-quarantine` marker, never inferred from text.
    /// A missing or unrecognized marker (`None`) does not rule out automation.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub evidence: Option<&'static str>,
}

/// Experimental page in journal order. This API may change.
#[cfg(feature = "history-search")]
#[derive(Debug, Serialize)]
pub struct HistoryChangePage<T = HistoryChange> {
    pub changes: Vec<T>,
    /// Last examined version, including unrelated rows. Keep even when caught up.
    pub next: HistoryCursor,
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

    /// Experimental API; may change. Follow a history hit by exact thread ID,
    /// newest first, excluding `before`. A missing root does not hide replies.
    #[cfg(feature = "history-search")]
    pub async fn history_thread(
        &self,
        thread: i64,
        before: Option<i64>,
        limit: i64,
    ) -> Result<Vec<MessageSummary>> {
        if thread <= 0 || before.is_some_and(|id| id <= 0) || !(1..=100).contains(&limit) {
            return Err(invalid("invalid history thread, cursor or page size"));
        }
        self.backend
            .observer_history_thread(&self.expected.0, thread, before.unwrap_or(i64::MAX), limit)
            .await
            .map_err(|e| self.read_error(e))
    }

    /// Experimental API; may change. Search `window` recent subjects for a
    /// literal, case-sensitive substring, reading one extra row for lookahead.
    /// Continue until `next_before` is absent, not until `hits` is empty.
    #[cfg(feature = "history-search")]
    pub async fn search_subject(
        &self,
        needle: &str,
        before: Option<i64>,
        window: i64,
    ) -> Result<SubjectPage> {
        if needle.trim().is_empty() || needle.contains('\0') {
            return Err(invalid("provide a nonblank subject without NUL"));
        }
        if !(1..=100).contains(&window) || before.is_some_and(|id| id <= 0) {
            return Err(invalid("invalid subject cursor or window size"));
        }
        let start = before.map_or(i64::MAX, |id| id - 1);
        let mut rows = self
            .backend
            .observer_subject_window(&self.expected.0, needle, start, window + 1)
            .await
            .map_err(|e| self.read_error(e))?;
        let next_before = (rows.len() > window as usize).then(|| rows[window as usize - 1].id);
        rows.truncate(window as usize);
        rows.retain(|row| row.match_position > 0);
        Ok(SubjectPage {
            hits: rows,
            next_before,
        })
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

    /// Capture before browsing so changes during the browse are not missed.
    #[cfg(feature = "history-search")]
    pub async fn history_checkpoint(&self) -> Result<HistoryCursor> {
        let journal = self
            .backend
            .observer_journal(&self.expected.0, None)
            .await
            .map_err(|e| self.read_error(e))?;
        if journal.current_version < 0 {
            return Err(ApplicationClientError::ResyncRequired {
                expected_version: 0,
                observed_version: journal.current_version,
            });
        }
        Ok(HistoryCursor {
            logical_store_id: self.expected.clone(),
            after_version: journal.current_version,
            current_version: journal.current_version,
        })
    }

    /// Inspect 1..=100 journal versions, not message IDs. References can repeat
    /// and consumption can precede creation. Continue while `next.after_version`
    /// is below `next.current_version`, even when no changes matched.
    /// On [`ApplicationClientError::ResyncRequired`], take a new checkpoint and
    /// rebuild the browse. See [`HistoryCursor`] for the limits after a restore.
    /// A malformed journal reference returns [`ApplicationClientError::Unavailable`].
    /// If confirmed, rebuild from a fresh checkpoint rather than retrying that row.
    #[cfg(feature = "history-search")]
    pub async fn history_changes(
        &self,
        cursor: &HistoryCursor,
        window: i64,
    ) -> Result<HistoryChangePage> {
        let page = self.history_change_evidence(cursor, window).await?;
        Ok(HistoryChangePage {
            changes: page.changes.into_iter().map(|row| row.change).collect(),
            next: page.next,
        })
    }

    /// Like [`Self::history_changes`], including its cursor and recovery rules,
    /// but include the journal version and any recorded evidence. Consumption
    /// does not identify an explicit ACK, a CC, or who acted.
    #[cfg(feature = "history-search")]
    pub async fn history_change_evidence(
        &self,
        cursor: &HistoryCursor,
        window: i64,
    ) -> Result<HistoryChangePage<HistoryChangeEvidence>> {
        use crate::backend::ObserverJournalEntry;

        if cursor.logical_store_id != self.expected {
            return Err(ApplicationClientError::StoreBindingMismatch {
                staged: cursor.logical_store_id.clone(),
                current: self.expected.clone(),
            });
        }
        if !(1..=100).contains(&window)
            || cursor.after_version < 0
            || cursor.current_version < cursor.after_version
        {
            return Err(invalid("invalid history cursor or window size"));
        }
        let journal = self
            .backend
            .observer_journal(&self.expected.0, Some((cursor.after_version, window)))
            .await
            .map_err(|e| self.read_error(e))?;
        if journal.current_version < cursor.current_version {
            return Err(ApplicationClientError::ResyncRequired {
                expected_version: cursor.current_version,
                observed_version: journal.current_version,
            });
        }
        let end = journal
            .current_version
            .min(cursor.after_version.saturating_add(window));
        let mut after_version = cursor.after_version;
        let mut changes = Vec::new();
        for entry in journal.entries {
            let version = match entry {
                ObserverJournalEntry::Unrelated(version) => version,
                ObserverJournalEntry::Change(change) => {
                    let version = change.version;
                    changes.push(change);
                    version
                }
            };
            if after_version.checked_add(1) != Some(version) || version > end {
                return Err(ApplicationClientError::ResyncRequired {
                    expected_version: after_version.saturating_add(1).min(end),
                    observed_version: version,
                });
            }
            after_version = version;
        }
        // A missing suffix (including a fully pruned journal) has no next row
        // on which to observe a gap.
        if after_version != end {
            return Err(ApplicationClientError::ResyncRequired {
                expected_version: end,
                observed_version: after_version,
            });
        }
        Ok(HistoryChangePage {
            changes,
            next: HistoryCursor {
                logical_store_id: self.expected.clone(),
                after_version,
                current_version: journal.current_version,
            },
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
