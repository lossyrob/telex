//! Backend abstraction: one `Backend` trait with SQLite and Postgres implementations
//! selected at runtime. The ephemeral `wait` client never touches this — it speaks only
//! to the holder over local IPC. This is the "same semantic core, two backends" promise.

use anyhow::{bail, Result};
use async_trait::async_trait;
use std::fmt;
use std::sync::Mutex;

#[cfg(feature = "history-search")]
use crate::application_client::observer::SubjectHit;
use crate::application_client::observer::{
    DirectoryEntry, MessagePage, MessageSummary, ThreadSummary,
};
use crate::model::*;

#[cfg(any(feature = "sqlite", feature = "postgres"))]
mod observer_sql;

/// A read-only observer found a different logical store than it was bound to.
#[derive(Debug)]
pub struct StoreIdentityMismatch {
    pub current: String,
}

impl fmt::Display for StoreIdentityMismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "logical store changed to {}", self.current)
    }
}

impl std::error::Error for StoreIdentityMismatch {}

/// Message detail read by an observer in one snapshot.
#[derive(Debug)]
pub struct ObserverDetail {
    pub message: MessageRow,
    pub deliveries: Vec<DeliveryRow>,
    pub dispositions: Vec<DispositionRow>,
}

/// One entry per examined version, including non-history versions.
#[cfg(feature = "history-search")]
pub struct ObserverJournal {
    pub current_version: i64,
    pub entries: Vec<ObserverJournalEntry>,
}

#[cfg(feature = "history-search")]
pub enum ObserverJournalEntry {
    Unrelated(i64),
    Change(crate::application_client::observer::HistoryChangeEvidence),
}

#[derive(Debug)]
pub enum HandoffRefusal {
    NotOwnerRole,
    WrongGeneration,
}

impl fmt::Display for HandoffRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotOwnerRole => "handoff requires the PostgreSQL leases table owner role",
            Self::WrongGeneration => {
                "handoff refused: expected a different current owner at the specified epoch"
            }
        })
    }
}

impl std::error::Error for HandoffRefusal {}

#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "sqlite")]
pub mod sqlite;

#[derive(Debug)]
struct RetryableBackendError(String);

impl fmt::Display for RetryableBackendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RetryableBackendError {}

pub(crate) fn retryable_backend_error(error: impl fmt::Display) -> anyhow::Error {
    anyhow::Error::new(RetryableBackendError(error.to_string()))
}

pub(crate) fn is_retryable_backend_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<RetryableBackendError>().is_some()
}

pub(crate) fn application_operation_state_delta(
    logical_store_id: &str,
    application_responsibility: &str,
    operation_id: &str,
    state: &str,
) -> (String, String) {
    (
        format!(
            "operation:{}",
            serde_json::json!([logical_store_id, application_responsibility, operation_id])
        ),
        serde_json::json!({
            "logical_store_id": logical_store_id,
            "application_responsibility": application_responsibility,
            "operation_id": operation_id,
            "state": state,
        })
        .to_string(),
    )
}

pub(crate) fn application_compound_state_delta(
    logical_store_id: &str,
    application_responsibility: &str,
    operation_id: &str,
    step_id: &str,
    state: &str,
) -> (String, String) {
    (
        format!(
            "operation-step:{}",
            serde_json::json!([
                logical_store_id,
                application_responsibility,
                operation_id,
                step_id
            ])
        ),
        serde_json::json!({
            "logical_store_id": logical_store_id,
            "application_responsibility": application_responsibility,
            "operation_id": operation_id,
            "step_id": step_id,
            "state": state,
        })
        .to_string(),
    )
}

#[cfg(any(feature = "sqlite", feature = "postgres"))]
pub(crate) fn message_wake_counts_sql() -> String {
    format!(
        "SELECT COUNT(CASE WHEN \
            NOT EXISTS (SELECT 1 FROM deliveries d \
                        WHERE d.message_id=m.id AND d.recipient=$1 \
                          AND d.consumed_at_ms IS NOT NULL) \
            AND COALESCE((SELECT disp.state FROM dispositions disp \
                          WHERE disp.message_id=m.id AND disp.recipient=$1 \
                          ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({}) \
            THEN 1 END), \
            COUNT(CASE WHEN (SELECT disp.state FROM dispositions disp \
                             WHERE disp.message_id=m.id AND disp.recipient=$1 \
                             ORDER BY disp.id DESC LIMIT 1) = 'deferred' \
                  THEN 1 END) \
         FROM messages m WHERE m.to_addr=$1",
        terminal_dispositions_sql_list()
    )
}

/// What a backend can do, so the core can adapt behavior honestly.
#[derive(Clone, Copy, Debug)]
pub struct Capabilities {
    pub durable: bool,
    /// "native" (LISTEN/NOTIFY) or "poll".
    pub push: &'static str,
    /// "ttl" (heartbeat window) in v0 for both backends.
    pub lease: &'static str,
}

#[derive(Clone, Copy, Debug)]
pub struct WaitFetchOptions {
    pub wake_on_cc: bool,
    pub cc_after_ms: i64,
}

#[derive(Clone, Copy, Debug, Default)]
pub enum WaitFetchPhase {
    #[default]
    Acquisition,
    Credential,
    Connect,
    Materialization,
    PrimaryRead,
    CcRead,
    CandidateRead,
    DurableClock,
    OwnershipProof,
}

impl WaitFetchPhase {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Acquisition => "acquisition",
            Self::Credential => "credential",
            Self::Connect => "connect",
            Self::Materialization => "materialization",
            Self::PrimaryRead => "primary-read",
            Self::CcRead => "cc-read",
            Self::CandidateRead => "candidate-read",
            Self::DurableClock => "durable-clock",
            Self::OwnershipProof => "ownership-proof",
        }
    }
}

/// Outlives a cancelled fetch future so its timeout can identify the unfinished phase.
#[derive(Default)]
pub struct WaitFetchProgress(Mutex<WaitFetchPhase>);

impl WaitFetchProgress {
    pub fn set(&self, phase: WaitFetchPhase) {
        *self.0.lock().unwrap() = phase;
    }

    pub fn phase(&self) -> WaitFetchPhase {
        *self.0.lock().unwrap()
    }
}

#[derive(Clone, Debug)]
pub struct WaitCandidate {
    pub message: MessageRow,
    pub delivery_id: Option<i64>,
    pub snapshot_version: i64,
    pub notification_only: bool,
}

impl WaitCandidate {
    pub fn primary(message: MessageRow, delivery_id: Option<i64>, snapshot_version: i64) -> Self {
        Self {
            message,
            delivery_id,
            snapshot_version,
            notification_only: false,
        }
    }

    pub fn cc_notification(
        message: MessageRow,
        delivery_id: Option<i64>,
        snapshot_version: i64,
    ) -> Self {
        Self {
            message,
            delivery_id,
            snapshot_version,
            notification_only: true,
        }
    }
}

#[async_trait]
pub trait Backend: Send + Sync {
    /// Operator-only compare-and-swap. Never fall back to an ordinary claim on mismatch.
    async fn takeover_epoch(
        &self,
        address: &str,
        old_instance: &str,
        old_epoch: i64,
        new_instance: &str,
        session_id: &str,
    ) -> Result<EpochClaimed>;

    async fn last_handoff(&self, address: &str) -> Result<Option<StationHandoff>>;

    fn kind(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn supports_wake_on_cc(&self) -> bool {
        false
    }

    async fn init_schema(&self) -> Result<()>;
    /// Re-apply schema setup even when the store records it as current, for an explicit
    /// `telex init`. Backends whose `init_schema` always runs the full setup inherit it.
    async fn repair_schema(&self) -> Result<()> {
        self.init_schema().await
    }
    async fn logical_store_id(&self) -> Result<String>;

    // ---- addresses / directory ----
    async fn ensure_address(
        &self,
        address: &str,
        description: Option<&str>,
        scope: Option<&str>,
        tags: Option<&str>,
    ) -> Result<()>;
    async fn get_address(&self, address: &str) -> Result<Option<AddressRow>>;
    async fn set_address_status(&self, address: &str, status: &str) -> Result<bool>;
    async fn list_addresses(
        &self,
        scope: Option<&str>,
        include_retired: bool,
    ) -> Result<Vec<AddressRow>>;

    // ---- leases / liveness (v0 API; kept for backward compat) ----
    async fn claim_lease(&self, claim: &LeaseClaim, window_secs: i64) -> Result<LeaseOutcome>;
    async fn heartbeat(&self, address: &str) -> Result<()>;
    /// Non-deleting release: clears ownership but retains the lease row and its epoch
    /// high-water so the monotonic sequence is preserved for the next claimant.
    async fn release_lease(&self, address: &str, occupant: &str) -> Result<bool>;
    async fn get_lease(&self, address: &str) -> Result<Option<LeaseRow>>;
    async fn occupancy(&self, address: &str, window_secs: i64) -> Result<Occupancy>;

    // ---- epoch-aware lease / delivery fence (P1 — SQLite only in this release) ----

    /// Claim delivery ownership at the next epoch using a compare-and-set.
    /// `liveness_window_secs` is a duration, not a caller-computed timestamp: durable
    /// backends compute the stale cutoff from their own clock inside the claim transaction.
    /// Returns `Claimed` or `AlreadyOwned`.
    /// Default implementation returns an unsupported error so non-SQLite backends
    /// compile without behavioral parity.
    async fn claim_epoch_lease(
        &self,
        address: &str,
        owner_instance_id: &str,
        liveness_window_secs: i64,
    ) -> Result<EpochClaimResult> {
        self.claim_epoch_lease_checked(address, owner_instance_id, liveness_window_secs, None)
            .await
    }

    /// A returning recipient may follow only this logical store, predecessor and epoch.
    /// A release preserves the epoch. Check under the claim transaction, never as a preflight.
    async fn claim_epoch_lease_checked(
        &self,
        _address: &str,
        _owner_instance_id: &str,
        _liveness_window_secs: i64,
        _predecessor: Option<(&str, &str, i64)>,
    ) -> Result<EpochClaimResult> {
        bail!("claim_epoch_lease: not supported by this backend")
    }

    /// Epoch-guarded heartbeat.  Returns `true` if the row was updated (caller still
    /// owns the address at the given epoch), `false` if a higher epoch exists (self-demote).
    async fn heartbeat_epoch(
        &self,
        _address: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
    ) -> Result<bool> {
        bail!("heartbeat_epoch: not supported by this backend")
    }

    /// Non-deleting release of epoch ownership: clears `owner_instance_id` and preserves
    /// `lease_epoch` so the next claimant continues the monotonic sequence.
    /// Returns `true` if the row was updated, `false` if the caller was not the owner.
    async fn release_epoch_lease(
        &self,
        _address: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
    ) -> Result<bool> {
        bail!("release_epoch_lease: not supported by this backend")
    }

    /// Definite-end release path, retained under its legacy detach-oriented name. Durable backends
    /// atomically release the epoch lease and record a terminal session/address marker. Consumers
    /// must classify its `reason`, because `SessionEnd` is recoverable through explicit resume while
    /// `Detach` and `ApplicationDetach` remain deliberate.
    async fn release_epoch_lease_for_detach(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        session_id: &str,
        reason: &str,
    ) -> Result<bool> {
        let released = self
            .release_epoch_lease(address, owner_instance_id, lease_epoch)
            .await?;
        if released {
            self.record_detach_tombstone(session_id, address, reason)
                .await?;
        }
        Ok(released)
    }

    /// Admin reset: clear durable epoch ownership for one address while preserving the
    /// `lease_epoch` high-water. Returns the preserved epoch when a row existed.
    async fn reset_epoch_lease(&self, _address: &str) -> Result<Option<i64>> {
        bail!("reset_epoch_lease: not supported by this backend")
    }

    /// Atomically check ownership and mark `(message_id, recipient)` as consumed.
    /// The ownership check and the mark are one `BEGIN IMMEDIATE` transaction on SQLite
    /// (`SELECT … FOR UPDATE` + mark on Postgres), so a between-check-and-mark ownership
    /// rotation is caught.  `NotOwner` has strict precedence over all other outcomes.
    async fn mark_consumed_if_current_owner(
        &self,
        _recipient: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
        _message_id: i64,
    ) -> Result<DeliveryOutcome> {
        bail!("mark_consumed_if_current_owner: not supported by this backend")
    }

    /// Exact-delivery variant used by the supported Application Client. The
    /// durable delivery row id, message id, recipient, owner, and epoch are
    /// verified in one backend transaction.
    async fn mark_delivery_consumed_if_current_owner(
        &self,
        _recipient: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
        _message_id: i64,
        _delivery_id: i64,
    ) -> Result<DeliveryOutcome> {
        bail!("mark_delivery_consumed_if_current_owner: not supported by this backend")
    }

    /// Read (and advance) the durable backend clock high-water mark.  On SQLite this is
    /// a persisted `clock_hwm` row that never moves backward across restarts or wall-clock
    /// skew.  Primarily useful for tests that need a stable time reference.
    async fn durable_clock_now_ms(&self) -> Result<i64> {
        bail!("durable_clock_now_ms: not supported by this backend")
    }

    /// Count retained per-recipient delivery rows for Status retention reporting.
    async fn delivery_retention_count(&self) -> Result<i64> {
        bail!("delivery_retention_count: not supported by this backend")
    }

    /// Count pending, unconsumed deliveries for one recipient. Used only for health/status
    /// observability; command semantics still use `fetch_undelivered`.
    async fn pending_unconsumed_count(&self, _address: &str) -> Result<i64> {
        bail!("pending_unconsumed_count: not supported by this backend")
    }

    /// Count inbound messages that require THIS recipient's disposition and are still actionable:
    /// the recipient is the primary `to_addr`, `requires_disposition` is set, the delivery is not
    /// consumed, and the latest disposition for the recipient is not terminal. This is the
    /// actionable backlog — distinct from `pending_unconsumed_count`, which also counts
    /// no-disposition notes and, on a shared address, traffic this recipient did not need to act on.
    /// Health/status observability only.
    async fn inbound_actionable_count(&self, _address: &str) -> Result<i64> {
        bail!("inbound_actionable_count: not supported by this backend")
    }

    /// Both observability counts for one recipient in a single pass. The default calls the two
    /// methods separately; durable backends override to materialize pending delivery rows once and
    /// run both counts on one connection, avoiding duplicate materialization on the status/turn-guard
    /// hot path.
    async fn pending_and_actionable_counts(&self, address: &str) -> Result<(i64, i64)> {
        let pending = self.pending_unconsumed_count(address).await?;
        let actionable = self.inbound_actionable_count(address).await?;
        Ok((pending, actionable))
    }

    async fn record_detach_tombstone(
        &self,
        _session_id: &str,
        _address: &str,
        _reason: &str,
    ) -> Result<()> {
        Ok(())
    }

    /// Publish whether the current epoch-lease owner can receive inbound messages. Durable
    /// backends write only while `owner_instance_id` still owns `address` at `lease_epoch`, and
    /// return whether the row was written.
    async fn record_station_attendance(
        &self,
        _address: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
        _inbound: bool,
    ) -> Result<bool> {
        Ok(false)
    }

    async fn station_attendance(&self, _address: &str) -> Result<Option<StationAttendance>> {
        Ok(None)
    }

    async fn clear_detach_tombstone(&self, _session_id: &str, _address: &str) -> Result<()> {
        Ok(())
    }

    async fn detach_tombstone(
        &self,
        _session_id: &str,
        _address: &str,
    ) -> Result<Option<DetachTombstone>> {
        Ok(None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn release_epoch_lease_for_application_detach(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        application_responsibility: &str,
        runtime_id: &str,
        capability: &str,
        reason: &str,
    ) -> Result<bool> {
        let released = self
            .release_epoch_lease(address, owner_instance_id, lease_epoch)
            .await?;
        if released {
            self.record_application_detach_intent(
                application_responsibility,
                address,
                runtime_id,
                capability,
                reason,
            )
            .await?;
        }
        Ok(released)
    }

    async fn record_application_detach_intent(
        &self,
        _application_responsibility: &str,
        _address: &str,
        _runtime_id: &str,
        _capability: &str,
        _reason: &str,
    ) -> Result<()> {
        Ok(())
    }

    async fn clear_application_detach_intent(
        &self,
        _application_responsibility: &str,
        _address: &str,
    ) -> Result<()> {
        Ok(())
    }

    async fn application_detach_intent(
        &self,
        _application_responsibility: &str,
        _address: &str,
    ) -> Result<Option<ApplicationDetachIntent>> {
        Ok(None)
    }

    /// Verify the store, live leases and both detach fences in one read snapshot.
    async fn send_only_bindings_current(
        &self,
        _scope: &SendOnlyScope,
        _window_ms: i64,
    ) -> Result<bool> {
        bail!("backend does not support send-only membership checks")
    }

    async fn application_detach_intents(
        &self,
        _application_responsibility: &str,
    ) -> Result<Vec<ApplicationDetachIntent>> {
        Ok(Vec::new())
    }

    // ---- messages ----
    /// The greatest message id across all addresses (0 if empty). Used by read-only
    /// consumers (e.g. the console) to seed a bounded backfill cursor for the global feed.
    async fn max_message_id(&self) -> Result<i64>;
    /// Read-only inspection. Each observer read checks `expected_store` and
    /// reads its rows in the same read-only transaction on one connection, so
    /// a reconnect can never return another store's rows; a different store
    /// fails with [`StoreIdentityMismatch`].
    async fn observer_messages(
        &self,
        _expected_store: &str,
        _query: &MessagePage,
    ) -> Result<Vec<MessageSummary>> {
        bail!("bounded store inspection unsupported by backend")
    }
    /// Experimental, unfiltered history summaries in the verified snapshot.
    #[cfg(feature = "history-search")]
    async fn observer_history_thread(
        &self,
        _expected_store: &str,
        _thread: i64,
        _before: i64,
        _limit: i64,
    ) -> Result<Vec<MessageSummary>> {
        bail!("history thread lookup unsupported by backend")
    }
    /// Experimental API; may change. Newest first, including nonmatches
    /// (position zero) for bounded progress.
    #[cfg(feature = "history-search")]
    async fn observer_subject_window(
        &self,
        _expected_store: &str,
        _needle: &str,
        _start: i64,
        _limit: i64,
    ) -> Result<Vec<SubjectHit>> {
        bail!("subject search unsupported by backend")
    }
    async fn observer_threads(
        &self,
        _expected_store: &str,
        _before: i64,
        _filter: Option<String>,
        _limit: i64,
    ) -> Result<Vec<ThreadSummary>> {
        bail!("bounded thread inspection unsupported by backend")
    }
    async fn observer_directory(
        &self,
        _expected_store: &str,
        _after: Option<String>,
        _filter: Option<String>,
        _limit: i64,
        _window_ms: i64,
    ) -> Result<Vec<DirectoryEntry>> {
        bail!("bounded directory inspection unsupported by backend")
    }
    /// One message with its recipient deliveries and dispositions, read in a
    /// single snapshot of `expected_store`.
    async fn observer_detail(
        &self,
        _expected_store: &str,
        _id: i64,
    ) -> Result<Option<ObserverDetail>> {
        bail!("bounded message inspection unsupported by backend")
    }
    /// Read the version and optional (exclusive start, limit) window in
    /// the same store-checked snapshot. None captures just the version.
    #[cfg(feature = "history-search")]
    async fn observer_journal(
        &self,
        _expected_store: &str,
        _window: Option<(i64, i64)>,
    ) -> Result<ObserverJournal> {
        bail!("history journal unsupported by backend")
    }
    /// Record that `message_id` was handed to a waiter for `recipient` (the served address), so no
    /// holder redelivers it. Durable: this is the per-recipient delivery fact that makes delivery
    /// state survive holder restarts. `occupant` is optional audit context (which holder).
    async fn mark_delivered(
        &self,
        message_id: i64,
        recipient: &str,
        occupant: Option<&str>,
    ) -> Result<()>;
    /// Every message addressed to `address` that has NOT yet been consumed (agent-acked) AND whose
    /// latest disposition for that recipient is not terminal, ordered by id. This is the holder's
    /// single source of truth for "what still needs delivering": the live drain queues whatever this
    /// returns (deduped in-memory), so delivery never depends on a monotonic id cursor. On Postgres
    /// that is what closes the commit-order gap (issue #18) — a concurrently-committed lower id has
    /// no delivery record, so it is returned and delivered by the *live* holder, no restart required.
    /// The two do-not-deliver signals are a consumed delivery record (primary) and a terminal
    /// disposition (secondary, for messages recovered out-of-band via `telex inbox`); see DECISIONS 0013.
    async fn fetch_undelivered(&self, address: &str) -> Result<Vec<MessageRow>>;
    async fn fetch_wait_candidates(
        &self,
        address: &str,
        options: WaitFetchOptions,
    ) -> Result<Vec<WaitCandidate>> {
        let mut candidates: Vec<WaitCandidate> = self
            .fetch_undelivered(address)
            .await?
            .into_iter()
            .map(|message| WaitCandidate::primary(message, None, 0))
            .collect();
        if options.wake_on_cc {
            bail!("wake-on-cc wait candidates are not supported by this backend")
        }
        candidates.sort_by_key(|candidate| candidate.message.id);
        Ok(candidates)
    }
    async fn fetch_wait_candidates_with_progress(
        &self,
        address: &str,
        options: WaitFetchOptions,
        progress: &WaitFetchProgress,
    ) -> Result<Vec<WaitCandidate>> {
        progress.set(WaitFetchPhase::CandidateRead);
        self.fetch_wait_candidates(address, options).await
    }
    async fn has_delivery_for_recipient(&self, _message_id: i64, _recipient: &str) -> Result<bool> {
        Ok(false)
    }
    async fn insert_message(&self, m: &NewMessage) -> Result<MessageRow>;
    /// Validate the sender lease and insert in one transaction. None means the
    /// sender lost its generation before this write.
    async fn insert_owned_message(
        &self,
        m: &NewMessage,
        operation: Option<&ApplicationMessageOperation>,
        owner: &str,
        epoch: i64,
    ) -> Result<Option<MessageRow>>;
    async fn insert_application_message(
        &self,
        _message: &NewMessage,
        _operation: &ApplicationMessageOperation,
    ) -> Result<MessageRow> {
        bail!("insert_application_message: not supported by this backend")
    }
    async fn get_message(&self, id: i64) -> Result<Option<MessageRow>>;
    async fn thread_messages(&self, thread_id: i64) -> Result<Vec<MessageRow>>;
    async fn inbox(&self, address: &str, include_all: bool, limit: i64) -> Result<Vec<InboxItem>>;
    async fn export(
        &self,
        address: Option<&str>,
        thread: Option<i64>,
        since: i64,
    ) -> Result<Vec<MessageRow>>;

    // ---- dispositions ----
    async fn insert_disposition(
        &self,
        message_id: i64,
        recipient: &str,
        state: &str,
        note: Option<&str>,
        by: Option<&str>,
    ) -> Result<DispositionRow>;
    #[allow(clippy::too_many_arguments)]
    async fn application_disposition_with_ack(
        &self,
        _recipient: &str,
        _owner_instance_id: &str,
        _lease_epoch: i64,
        _message_id: i64,
        _delivery_id: i64,
        _state: &str,
        _note: Option<&str>,
        _by: Option<&str>,
        _origin: Option<&str>,
        _compound_step: Option<&CompoundDispositionStep>,
    ) -> Result<(Option<DispositionRow>, DeliveryOutcome)> {
        bail!("application_disposition_with_ack: not supported by this backend")
    }
    async fn dispositions_for(&self, message_id: i64) -> Result<Vec<DispositionRow>>;
    /// Delivery records for a message (one per recipient that received it). Read side of
    /// `mark_delivered`; the source of truth for "was this delivered, when, to which holder."
    async fn deliveries_for(&self, message_id: i64) -> Result<Vec<DeliveryRow>>;

    /// Return the exact per-recipient delivery row, if it exists.
    async fn delivery_for_recipient(
        &self,
        _message_id: i64,
        _recipient: &str,
    ) -> Result<Option<DeliveryRow>> {
        bail!("delivery_for_recipient: not supported by this backend")
    }

    // ---- supported Application Client durable state (schema v3) ----
    async fn begin_application_operation(
        &self,
        _operation: &NewApplicationOperation,
    ) -> Result<ApplicationOperationBegin> {
        bail!("begin_application_operation: not supported by this backend")
    }

    async fn application_operation(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
    ) -> Result<Option<ApplicationOperationRecord>> {
        bail!("application_operation: not supported by this backend")
    }

    async fn application_operation_retention_generation(
        &self,
        _scope: &ApplicationRecordScope,
    ) -> Result<i64> {
        bail!("application_operation_retention_generation: not supported by this backend")
    }

    async fn application_operation_message(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
    ) -> Result<Option<MessageRow>> {
        bail!("application_operation_message: not supported by this backend")
    }

    async fn application_operation_snapshot(
        &self,
        _scope: &ApplicationRecordScope,
        _operation_id: &str,
    ) -> Result<ApplicationOperationSnapshot> {
        bail!("application_operation_snapshot: not supported by this backend")
    }

    async fn complete_application_operation(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
        _state: &str,
        _result_json: Option<&str>,
        _recovery_json: Option<&str>,
    ) -> Result<ApplicationOperationRecord> {
        bail!("complete_application_operation: not supported by this backend")
    }

    async fn abandon_unmapped_application_operation(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
        _result_json: &str,
    ) -> Result<Option<ApplicationOperationRecord>> {
        bail!("abandon_unmapped_application_operation: not supported by this backend")
    }

    async fn declare_compound_steps(
        &self,
        _steps: &[NewCompoundStepRecord],
    ) -> Result<Vec<CompoundStepRecord>> {
        bail!("declare_compound_steps: not supported by this backend")
    }

    async fn compound_steps(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
    ) -> Result<Vec<CompoundStepRecord>> {
        bail!("compound_steps: not supported by this backend")
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_compound_step(
        &self,
        _logical_store_id: &str,
        _application_responsibility: &str,
        _operation_id: &str,
        _step_id: &str,
        _state: &str,
        _outcome_json: Option<&str>,
        _recovery_json: Option<&str>,
    ) -> Result<CompoundStepRecord> {
        bail!("complete_compound_step: not supported by this backend")
    }

    async fn append_state_delta(
        &self,
        _axis: &str,
        _entity_id: &str,
        _payload_json: &str,
    ) -> Result<StateDeltaRecord> {
        bail!("append_state_delta: not supported by this backend")
    }

    async fn current_state_version(&self) -> Result<i64> {
        bail!("current_state_version: not supported by this backend")
    }

    async fn state_deltas(
        &self,
        _after_version: i64,
        _limit: i64,
    ) -> Result<Vec<StateDeltaRecord>> {
        bail!("state_deltas: not supported by this backend")
    }

    async fn state_delta_page(
        &self,
        _after_version: i64,
        _limit: i64,
    ) -> Result<StateDeltaPageRecord> {
        bail!("state_delta_page: not supported by this backend")
    }

    async fn history_page(&self, _query: &HistoryQuery) -> Result<Vec<HistoryRecord>> {
        bail!("history_page: not supported by this backend")
    }

    async fn cleanup_application_records(
        &self,
        _scope: &ApplicationRecordScope,
        _policy: RetentionPolicy,
    ) -> Result<CleanupReport> {
        bail!("cleanup_application_records: not supported by this backend")
    }

    async fn application_storage_stats(
        &self,
        _scope: &ApplicationRecordScope,
    ) -> Result<ApplicationStorageStats> {
        bail!("application_storage_stats: not supported by this backend")
    }

    async fn cleanup_state_deltas(
        &self,
        _policy: StoreDeltaRetentionPolicy,
    ) -> Result<StoreDeltaCleanupReport> {
        bail!("cleanup_state_deltas: not supported by this backend")
    }

    /// Per-primary-recipient count of undelivered backlog, as `(to_addr, count)` pairs. A message
    /// counts when it has no *consumed* delivery row for its `to_addr` and its latest disposition
    /// for that recipient is not terminal. **Read-only**: a pure `SELECT`/`GROUP BY` that never
    /// materializes delivery rows (unlike `pending_unconsumed_count`), so read-only consumers such
    /// as the console can poll it without mutating the store. Addresses with no backlog are omitted.
    async fn undelivered_counts(&self) -> Result<Vec<(String, i64)>> {
        bail!("undelivered_counts: not supported by this backend")
    }

    /// Read-only `(unacknowledged, deferred)` message counts for one primary recipient.
    /// Unacknowledged uses the same semantics as `undelivered_counts`; deferred counts the
    /// recipient's latest disposition even after transport consumption. Returns two scalars
    /// without reading message bodies or limiting history. Database work may grow with this
    /// recipient's history; implementations must use address-constrained, index-eligible SELECTs.
    async fn message_wake_counts(&self, _address: &str) -> Result<(i64, i64)> {
        bail!("message_wake_counts: not supported by this backend")
    }

    /// A bounded page of the global feed: up to `limit` messages with `id > after_id`, ordered by
    /// id. Read-only paging primitive so consumers can drain a large backlog in chunks instead of
    /// materializing an unbounded `export` result in memory.
    async fn feed_page(&self, _after_id: i64, _limit: i64) -> Result<Vec<MessageRow>> {
        bail!("feed_page: not supported by this backend")
    }

    /// Best-effort push signal (Postgres LISTEN/NOTIFY); a no-op where unsupported.
    async fn notify_new(&self, address: &str, id: i64, sent_at_ms: i64) -> Result<()>;
}

/// The backend kinds compiled into this build (for `telex backend kinds` / diagnostics).
pub fn available_kinds() -> &'static [&'static str] {
    &[
        #[cfg(feature = "sqlite")]
        "sqlite",
        #[cfg(feature = "postgres")]
        "postgres",
    ]
}
