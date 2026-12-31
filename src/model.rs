//! Core semantic types for Telex: attention levels, disposition states, and the
//! row/record structs that flow between the backend and the commands. The thin
//! semantic core lives in the client/library (here and in the commands), not in
//! backend-specific triggers.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// Strip only leading reply markers, preserving subjects without one verbatim.
pub(crate) fn subject_without_reply_prefixes(subject: &str) -> &str {
    let mut rest = subject;
    loop {
        let candidate = rest.trim_start();
        let Some(marker) = candidate.get(..2) else {
            return rest;
        };
        if !marker.eq_ignore_ascii_case("re") {
            return rest;
        }
        let Some(remainder) = candidate[2..].trim_start().strip_prefix(':') else {
            return rest;
        };
        rest = remainder.trim_start();
    }
}

pub fn new_logical_store_id() -> Result<String> {
    let mut bytes = [0u8; 32];
    getrandom::getrandom(&mut bytes).map_err(|error| anyhow::anyhow!(error.to_string()))?;
    let mut value = String::from("store-v1-");
    for byte in bytes {
        use std::fmt::Write as _;
        write!(&mut value, "{byte:02x}").expect("writing to String cannot fail");
    }
    Ok(value)
}

/// How urgently a recipient should be woken. Note: "interrupt" means "deliver at the
/// next turn boundary," not "preempt the running model" — agent-wake latency dominates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum Attention {
    Interrupt,
    NextCheckpoint,
    #[default]
    Background,
    Fyi,
}

impl Attention {
    pub fn as_str(self) -> &'static str {
        match self {
            Attention::Interrupt => "interrupt",
            Attention::NextCheckpoint => "next-checkpoint",
            Attention::Background => "background",
            Attention::Fyi => "fyi",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Attention::Interrupt => 3,
            Attention::NextCheckpoint => 2,
            Attention::Background => 1,
            Attention::Fyi => 0,
        }
    }

    pub fn meets_minimum(self, minimum: Attention) -> bool {
        self.priority() >= minimum.priority()
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "interrupt" => Attention::Interrupt,
            "next-checkpoint" | "next_checkpoint" | "checkpoint" => Attention::NextCheckpoint,
            "background" | "bg" => Attention::Background,
            "fyi" => Attention::Fyi,
            other => bail!(
                "unknown attention '{other}' (expected interrupt|next-checkpoint|background|fyi)"
            ),
        })
    }

    /// Whether a message of this attention is, by default, treated as actionable
    /// (worth waking the agent for via `wait`).
    pub fn is_actionable_default(self) -> bool {
        matches!(self, Attention::Interrupt | Attention::NextCheckpoint)
    }
}

/// What a recipient did with a message after delivery.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Disposition {
    Acknowledged,
    Handled,
    Deferred,
    Rejected,
    Closed,
    Escalated,
}

impl Disposition {
    pub fn as_str(self) -> &'static str {
        match self {
            Disposition::Acknowledged => "acknowledged",
            Disposition::Handled => "handled",
            Disposition::Deferred => "deferred",
            Disposition::Rejected => "rejected",
            Disposition::Closed => "closed",
            Disposition::Escalated => "escalated",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "acknowledged" | "ack" => Disposition::Acknowledged,
            "handled" | "handle" => Disposition::Handled,
            "deferred" | "defer" => Disposition::Deferred,
            "rejected" | "reject" => Disposition::Rejected,
            "closed" | "close" => Disposition::Closed,
            "escalated" | "escalate" => Disposition::Escalated,
            other => bail!("unknown disposition '{other}'"),
        })
    }

    /// Terminal dispositions remove a message from the actionable inbox.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Disposition::Handled | Disposition::Rejected | Disposition::Closed
        )
    }

    pub fn is_terminal_str(s: &str) -> bool {
        TERMINAL_DISPOSITIONS.contains(&s)
    }
}

/// The terminal disposition states: a message whose latest disposition is one of these is done
/// and drops out of the actionable inbox (and out of the holder's restart backlog). Single source
/// of truth so the Rust check (`Disposition::is_terminal_str`) and the SQL backends that test
/// terminality inline cannot drift apart.
pub const TERMINAL_DISPOSITIONS: [&str; 3] = ["handled", "rejected", "closed"];

/// SQL value-list fragment of the terminal disposition states, e.g. `'handled','rejected','closed'`,
/// for inlining into a backend query. The values are fixed internal literals (never user input), so
/// interpolating them is injection-safe; deriving the fragment from `TERMINAL_DISPOSITIONS` keeps the
/// backends in lockstep with the canonical Rust definition.
pub fn terminal_dispositions_sql_list() -> String {
    TERMINAL_DISPOSITIONS
        .iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn cc_recipients(cc: Option<&str>) -> Vec<String> {
    cc.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

pub fn delivery_role(delivered_to: &str, primary_to: &str, cc: Option<&str>) -> &'static str {
    if delivered_to == primary_to {
        "to"
    } else if cc_recipients(cc).iter().any(|addr| addr == delivered_to) {
        "cc"
    } else {
        "unknown"
    }
}

pub fn requires_disposition_for_recipient(
    requires_disposition: bool,
    delivered_to: &str,
    primary_to: &str,
) -> bool {
    requires_disposition && delivered_to == primary_to
}

pub const STATUS_ACTIVE: &str = "active";
pub const STATUS_RETIRED: &str = "retired";

#[derive(Clone, Debug, Serialize)]
pub struct AddressRow {
    pub address: String,
    pub description: Option<String>,
    pub scope: Option<String>,
    pub tags: Option<String>,
    pub status: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct LeaseRow {
    pub address: String,
    pub occupant: Option<String>,
    pub host: Option<String>,
    pub principal: Option<String>,
    pub description: Option<String>,
    pub tags: Option<String>,
    pub scope: Option<String>,
    pub pid: Option<i64>,
    pub since_ms: i64,
    pub heartbeat_at_ms: i64,
    /// Monotonic epoch high-water mark; None for rows not yet migrated to v2 schema.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lease_epoch: Option<i64>,
    /// Owning daemon instance; None when the lease is released/unowned.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub owner_instance_id: Option<String>,
}

/// Inbound attendance published by the daemon that owns an address's epoch lease. It is only
/// meaningful while `owner_instance_id`/`lease_epoch` still match the live lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StationAttendance {
    pub address: String,
    pub owner_instance_id: String,
    pub lease_epoch: i64,
    /// Whether the owner has a non-idle member able to receive inbound messages.
    pub inbound: bool,
    pub updated_at_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DetachTombstone {
    pub session_id: String,
    pub address: String,
    pub reason: String,
    pub at_ms: i64,
}

/// Exact send-only bindings to check together, without renewing any lease.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendOnlyScope {
    pub store_key: String,
    pub logical_store_id: String,
    pub runtime_id: String,
    pub application_responsibility: String,
    pub owner_instance_id: String,
    pub pid: u32,
    pub start_time: u64,
    /// Sorted, unique (address, lease epoch) pairs.
    pub bindings: Vec<(String, i64)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationDetachIntent {
    pub application_responsibility: String,
    pub address: String,
    pub runtime_id: String,
    pub capability: String,
    pub reason: String,
    pub at_ms: i64,
}

/// A request to claim/refresh a lease on an address.
#[derive(Clone, Debug, Default)]
pub struct LeaseClaim {
    pub address: String,
    pub occupant: String,
    pub host: String,
    pub principal: String,
    pub description: Option<String>,
    pub tags: Option<String>,
    pub scope: Option<String>,
    pub pid: i64,
}

#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum LeaseOutcome {
    /// We now hold the lease.
    Claimed,
    /// A different, still-live occupant holds it.
    AlreadyOccupied(LeaseRow),
}

/// Outcome of an explicit agent ack delivered via `mark_consumed_if_current_owner`.
/// Outcome precedence (strictly ordered): NotOwner > AlreadyConsumed / AckNoOp > Marked.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeliveryOutcome {
    /// The message was successfully marked as consumed for this recipient.
    Marked,
    /// The message was already consumed (idempotent success; current owner confirmed first).
    AlreadyConsumed,
    /// A non-terminal Application Client disposition was recorded without
    /// consuming the existing delivery.
    AckNoOp,
    /// No delivery row exists for `(message_id, recipient)`.
    NoDelivery,
    /// A delivery exists for `(message_id, recipient)`, but its durable row identity
    /// does not match the caller's exact-delivery handle.
    DeliveryMismatch,
    PrerequisiteIncomplete,
    /// Caller is not the current epoch owner. Precedence-winning and fatal for the caller:
    /// the daemon must self-demote on this outcome, even if the message is already consumed.
    NotOwner,
}

/// Successful result from `claim_epoch_lease`: the new epoch and the owner's identity.
#[derive(Clone, Debug)]
pub struct EpochClaimed {
    pub lease_epoch: i64,
    pub owner_instance_id: String,
    /// True when a daemon-aware claimant converted a legacy/non-epoch row
    /// (`lease_epoch IS NULL`) through the explicit cutover path.
    pub legacy_cutover: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StationHandoff {
    pub old_instance: String,
    pub new_instance: String,
    pub lease_epoch: i64,
    pub at_ms: i64,
}

/// Outcome of an epoch lease claim attempt.
#[derive(Debug)]
#[allow(clippy::large_enum_variant)]
pub enum EpochClaimResult {
    /// Caller now holds the lease at this epoch.
    Claimed(EpochClaimed),
    /// A different, still-live owner holds the lease.
    AlreadyOwned {
        lease_epoch: i64,
        owner_instance_id: String,
        lease_row: LeaseRow,
    },
}

#[derive(Clone, Debug, Serialize)]
pub struct Occupancy {
    pub occupied: bool,
    pub age_secs: f64,
    pub occupant: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub thread_id: i64,
    pub parent_id: Option<i64>,
    pub from_addr: Option<String>,
    pub to_addr: String,
    pub cc: Option<String>,
    pub kind: String,
    pub attention: String,
    pub requires_disposition: bool,
    pub subject: Option<String>,
    pub body: String,
    pub metadata: Option<String>,
    pub sent_at_ms: i64,
    pub created_at_ms: i64,
}

/// Fields supplied when inserting a new message. `thread_id`/`id` are assigned by
/// the backend; if `parent_id` is set the backend inherits the parent's thread.
#[derive(Clone, Debug, Default)]
pub struct NewMessage {
    pub parent_id: Option<i64>,
    pub from_addr: Option<String>,
    pub to_addr: String,
    pub cc: Option<String>,
    pub kind: String,
    pub attention: Attention,
    pub requires_disposition: bool,
    pub subject: Option<String>,
    pub body: String,
    pub metadata: Option<String>,
    pub sent_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct ApplicationMessageOperation {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub payload_fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct DispositionRow {
    pub id: i64,
    pub message_id: i64,
    pub recipient: String,
    pub state: String,
    pub note: Option<String>,
    pub by_principal: Option<String>,
    pub origin: Option<String>,
    pub at_ms: i64,
}

/// A per-recipient delivery record. In the local-exchange model a message is fanned out to one
/// `deliveries` row per recipient at insert time (`insert_message` fan-out); the row is *pending*
/// until consumed. Distinct from a disposition: consumption is "reached a live `wait` / was
/// auto-consumed", not "acted on". (Schema: `deliveries`, added in DECISIONS 0010.)
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeliveryRow {
    pub id: i64,
    pub message_id: i64,
    pub recipient: String,
    /// Legacy: the holder that performed a handoff. Written only by the old `mark_delivered`
    /// fresh-insert path; the daemon consume path (`mark_consumed_if_current_owner`) does not
    /// set it, and fan-out pre-creates the row, so on live stores this is normally `None`.
    pub occupant: Option<String>,
    pub delivered_at_ms: i64,
    /// When this row was consumed, if it has been. `None` = a *pending* fan-out row (queued,
    /// not yet consumed); `Some` = consumed. A consumed row is not proof of a real waiter
    /// handoff: cc fan-out rows are auto-consumed (NULL `occupant`) and a terminal disposition
    /// also marks an unconsumed row consumed. Because `occupant` is effectively always NULL,
    /// treat `consumed_at_ms.is_some()` as "consumed", not necessarily "delivered to a waiter".
    pub consumed_at_ms: Option<i64>,
}

/// Durable application-operation input. The backend is already scoped to one
/// physical store, but the opaque logical store id remains part of the key so a
/// copied record cannot be reconciled against another store accidentally.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewApplicationOperation {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub operation_kind: String,
    pub sender: String,
    pub recipients_json: String,
    pub payload_fingerprint: String,
    pub retry_budget: i64,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplicationOperationRecord {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub operation_kind: String,
    pub sender: String,
    pub recipients_json: String,
    pub payload_fingerprint: String,
    pub retry_budget: i64,
    pub state: String,
    pub result_json: Option<String>,
    pub recovery_json: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub completed_at_ms: Option<i64>,
}

#[derive(Clone, Debug)]
pub struct ApplicationOperationSnapshot {
    pub operation: Option<ApplicationOperationRecord>,
    pub message: Option<MessageRow>,
    pub retention_generation: i64,
}

#[derive(Clone, Debug)]
pub enum ApplicationOperationBegin {
    Started(ApplicationOperationRecord),
    Replay(ApplicationOperationRecord),
    FingerprintMismatch(ApplicationOperationRecord),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NewCompoundStepRecord {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub step_id: String,
    pub position: i64,
    pub step_kind: String,
    pub prerequisites_json: String,
    pub declaration_json: String,
    pub created_at_ms: i64,
}

#[derive(Clone, Debug)]
pub struct CompoundDispositionStep {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub step_id: String,
    pub outcome_json: Option<String>,
    pub recovery_json: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CompoundStepState {
    Accepted,
    Rejected,
    Partial,
    Indeterminate,
}

impl CompoundStepState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected => "rejected",
            Self::Partial => "partial",
            Self::Indeterminate => "indeterminate",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "accepted" => Some(Self::Accepted),
            "rejected" => Some(Self::Rejected),
            "partial" => Some(Self::Partial),
            "indeterminate" => Some(Self::Indeterminate),
            _ => None,
        }
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Accepted | Self::Rejected)
    }

    pub fn satisfies_prerequisite(self) -> bool {
        self == Self::Accepted
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CompoundStepRecord {
    pub logical_store_id: String,
    pub application_responsibility: String,
    pub operation_id: String,
    pub step_id: String,
    pub position: i64,
    pub step_kind: String,
    pub prerequisites_json: String,
    pub declaration_json: String,
    pub state: String,
    pub outcome_json: Option<String>,
    pub recovery_json: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub completed_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateDeltaRecord {
    pub version: i64,
    pub axis: String,
    pub entity_id: String,
    pub payload_json: String,
    pub at_ms: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryOrder {
    Ascending,
    Descending,
}

#[derive(Clone, Debug)]
pub struct HistoryQuery {
    pub recipient: Option<String>,
    pub unresolved_only: bool,
    pub thread_id: Option<i64>,
    /// Match `thread_id` exactly. Legacy history also matches the message
    /// whose id equals `thread_id`, even when that message is a reply.
    pub exact_thread: bool,
    pub since_ms: Option<i64>,
    pub after_message_id: Option<i64>,
    pub limit: i64,
    pub order: HistoryOrder,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryRecord {
    pub message: MessageRow,
    pub delivery: Option<DeliveryRow>,
    pub latest_disposition: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ApplicationRecordScope {
    pub logical_store_id: String,
    pub application_responsibility: String,
}

#[derive(Clone, Copy, Debug)]
pub struct RetentionPolicy {
    pub completed_before_ms: i64,
    pub max_delete: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CleanupReport {
    pub operations_deleted: i64,
    pub compound_steps_deleted: i64,
}

#[derive(Clone, Copy, Debug)]
pub struct StoreDeltaRetentionPolicy {
    pub before_version: i64,
    pub max_delete: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct StoreDeltaCleanupReport {
    pub deltas_deleted: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ApplicationStorageStats {
    pub operation_rows: i64,
    pub compound_step_rows: i64,
    pub oldest_operation_at_ms: Option<i64>,
    pub oldest_compound_step_at_ms: Option<i64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StateDeltaPageRecord {
    pub current_version: i64,
    pub retained_floor: i64,
    pub deltas: Vec<StateDeltaRecord>,
}

/// A message plus its current disposition status, for inbox listing.
#[derive(Clone, Debug, Serialize)]
pub struct InboxItem {
    #[serde(flatten)]
    pub message: MessageRow,
    pub delivered_to: String,
    pub primary_to: String,
    pub cc_recipients: Vec<String>,
    pub delivery_role: String,
    pub requires_disposition_for_current_recipient: bool,
    pub latest_disposition: Option<String>,
    pub actionable: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reply_subject_prefixes_are_case_insensitive_and_whitespace_tolerant() {
        for (subject, expected) in [
            ("Re: Re: Status update", "Status update"),
            (" \tRE :\n re:\tRe : Status update", "Status update"),
            ("Re:Re:Status update", "Status update"),
            ("Re: Re:", ""),
            ("Re: Review: Re: details", "Review: Re: details"),
            ("Review: details", "Review: details"),
            ("  Status update  ", "  Status update  "),
            ("", ""),
            ("\u{00e9}topic", "\u{00e9}topic"),
            ("Re: \u{1f600} topic", "\u{1f600} topic"),
        ] {
            assert_eq!(subject_without_reply_prefixes(subject), expected);
        }
    }

    #[test]
    fn attention_roundtrip() {
        for a in [
            Attention::Interrupt,
            Attention::NextCheckpoint,
            Attention::Background,
            Attention::Fyi,
        ] {
            assert_eq!(Attention::parse(a.as_str()).unwrap(), a);
        }
        assert!(Attention::parse("nonsense").is_err());
    }

    #[test]
    fn disposition_terminality() {
        assert!(Disposition::Handled.is_terminal());
        assert!(Disposition::Closed.is_terminal());
        assert!(Disposition::Rejected.is_terminal());
        assert!(!Disposition::Acknowledged.is_terminal());
        assert!(!Disposition::Deferred.is_terminal());
        assert!(!Disposition::Escalated.is_terminal());
        assert!(Disposition::is_terminal_str("handled"));
        assert!(!Disposition::is_terminal_str("acknowledged"));
    }
}
