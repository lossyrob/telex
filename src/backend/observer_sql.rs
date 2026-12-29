use crate::application_client::observer::Direction;

pub(super) fn pattern(value: Option<&str>) -> String {
    format!(
        "%{}%",
        value
            .unwrap_or("")
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_")
            .to_lowercase()
    )
}

fn summary_columns(recipient: &str) -> String {
    format!("m.id,COALESCE(m.thread_id,m.id),m.parent_id,m.from_addr,m.to_addr,m.kind,m.attention,m.requires_disposition,
        substr(m.subject,1,200),m.created_at_ms,
        (SELECT state FROM dispositions WHERE message_id=m.id AND recipient={recipient} ORDER BY id DESC LIMIT 1)")
}

/// Exact thread membership: a reply id never selects its own thread.
pub(super) fn messages(direction: Direction) -> String {
    let (cmp, order) = match direction {
        Direction::Older => ("<", "DESC"),
        Direction::Newer => (">", "ASC"),
    };
    let columns = summary_columns("COALESCE(CAST($4 AS TEXT),m.to_addr)");
    format!("SELECT {columns}
        FROM messages m WHERE m.id {cmp} $1
        AND (CAST($2 AS BIGINT) IS NULL OR COALESCE(m.thread_id,m.id)=$2)
        AND (lower(m.to_addr) LIKE $3 ESCAPE '\\' OR lower(m.from_addr) LIKE $3 ESCAPE '\\')
        AND (CAST($4 AS TEXT) IS NULL OR m.to_addr=$4 OR EXISTS (SELECT 1 FROM deliveries d WHERE d.message_id=m.id AND d.recipient=$4))
        ORDER BY m.id {order} LIMIT $5")
}

// Bound the (thread_id, id) range before merging the one possible legacy
// root. Combining both predicates with OR can sort the entire thread.
#[cfg(feature = "history-search")]
pub(super) fn history_thread() -> String {
    let columns = summary_columns("m.to_addr");
    format!(
        "WITH members AS (
            SELECT {columns} FROM messages m
            WHERE m.thread_id=$1 AND m.id<$2 ORDER BY m.id DESC LIMIT $3
         )
         SELECT * FROM members
         UNION ALL
         SELECT {columns} FROM messages m
         WHERE m.id=$1 AND m.thread_id IS NULL AND m.id<$2
         ORDER BY id DESC LIMIT $3"
    )
}

// Keep the match in the projection: a WHERE predicate could walk all history
// to find a single rare subject. Only the preview crosses the connection.
#[cfg(feature = "history-search")]
pub(super) fn subject_window(position: &str) -> String {
    format!(
        "SELECT id,COALESCE(thread_id,id),parent_id,from_addr,to_addr,created_at_ms,
                substr(subject,1,200),CAST(COALESCE({position}(subject,$3),0) AS BIGINT)
         FROM messages WHERE id <= $1 ORDER BY id DESC LIMIT $2"
    )
}

pub(super) fn threads() -> String {
    format!("SELECT t.tid,substr(r.subject,1,200),r.from_addr,r.to_addr,r.attention,t.n,
        (SELECT COUNT(*) FROM messages o WHERE COALESCE(o.thread_id,o.id)=t.tid AND o.requires_disposition
            AND COALESCE((SELECT state FROM dispositions WHERE message_id=o.id AND recipient=o.to_addr ORDER BY id DESC LIMIT 1),'') NOT IN ({})),
        t.first_ms,t.last_id,t.last_ms,l.from_addr
        FROM (SELECT COALESCE(m.thread_id,m.id) AS tid,COUNT(*) AS n,MAX(m.id) AS last_id,
                MIN(m.created_at_ms) AS first_ms,MAX(m.created_at_ms) AS last_ms
              FROM messages m GROUP BY COALESCE(m.thread_id,m.id)
              HAVING MAX(m.id)<$1
                AND MAX(CASE WHEN lower(m.to_addr) LIKE $2 ESCAPE '\\' OR lower(m.from_addr) LIKE $2 ESCAPE '\\' THEN 1 ELSE 0 END)=1) t
        LEFT JOIN messages r ON r.id=t.tid
        LEFT JOIN messages l ON l.id=t.last_id
        ORDER BY t.last_id DESC LIMIT $3",crate::model::terminal_dispositions_sql_list())
}

pub(super) fn directory(now: &str) -> String {
    format!("SELECT a.address,a.description,a.scope,a.tags,
        CASE WHEN l.owner_instance_id IS NOT NULL AND ({now}-l.heartbeat_at_ms)<$3 THEN TRUE ELSE FALSE END,
        (SELECT COUNT(*) FROM messages m WHERE m.to_addr=a.address AND NOT EXISTS
            (SELECT 1 FROM deliveries d WHERE d.message_id=m.id AND d.recipient=a.address AND d.consumed_at_ms IS NOT NULL)
            AND COALESCE((SELECT state FROM dispositions WHERE message_id=m.id AND recipient=a.address ORDER BY id DESC LIMIT 1),'') NOT IN ({}))
        FROM addresses a LEFT JOIN leases l ON a.address=l.address
        WHERE a.status='active' AND (CAST($1 AS TEXT) IS NULL OR a.address>$1)
        AND lower(a.address) LIKE $2 ESCAPE '\\' ORDER BY a.address LIMIT $4",crate::model::terminal_dispositions_sql_list())
}

pub(super) const STORE_IDENTITY: &str =
    "SELECT logical_store_id FROM application_store_identity WHERE singleton=1";

#[cfg(feature = "history-search")]
pub(super) const JOURNAL_VERSION: &str =
    "SELECT version FROM application_state_version WHERE singleton=1";

#[cfg(feature = "history-search")]
pub(super) const JOURNAL_WINDOW: &str =
    "SELECT version, axis,
            CASE WHEN axis IN ('message','acknowledgment','disposition') THEN payload_json ELSE '' END
     FROM application_state_deltas WHERE version > $1 ORDER BY version LIMIT $2";

#[cfg(feature = "history-search")]
pub(super) fn history_change(
    version: i64,
    axis: &str,
    payload: &str,
) -> anyhow::Result<super::ObserverJournalEntry> {
    use super::ObserverJournalEntry;
    use crate::application_client::observer::{
        HistoryChange, HistoryChangeEvidence, HistoryChangeKind,
    };
    use crate::model::Disposition;
    use serde_json::Value;

    #[derive(serde::Deserialize)]
    struct Reference {
        message_id: i64,
    }

    #[derive(serde::Deserialize)]
    struct Fields {
        to_addr: Option<Value>,
        recipient: Option<Value>,
        state: Option<Value>,
        evidence: Option<Value>,
    }

    let kind = match axis {
        "message" => HistoryChangeKind::Message,
        "acknowledgment" => HistoryChangeKind::Consumption,
        "disposition" => HistoryChangeKind::Disposition,
        _ => return Ok(ObserverJournalEntry::Unrelated(version)),
    };
    // Consumption entity IDs identify deliveries, not messages.
    let Reference { message_id } = serde_json::from_str(payload)
        .map_err(|_| anyhow::anyhow!("invalid history journal reference"))?;
    anyhow::ensure!(message_id > 0, "invalid history journal message ID");
    let mut row = HistoryChangeEvidence {
        version,
        change: HistoryChange { kind, message_id },
        recipient: None,
        state: None,
        evidence: None,
    };
    // Optional fields must never invalidate a previously readable reference.
    // Ignore ambiguous (e.g. duplicate) fields rather than claiming provenance.
    if let Ok(fields) = serde_json::from_str::<Fields>(payload) {
        let address = match row.change.kind {
            HistoryChangeKind::Message => fields.to_addr,
            HistoryChangeKind::Consumption | HistoryChangeKind::Disposition => {
                if fields.evidence.as_ref().and_then(Value::as_str) == Some("daemon-quarantine") {
                    row.evidence = Some("daemon-quarantine");
                }
                fields.recipient
            }
        };
        if let Some(Value::String(address)) = address {
            row.recipient = Some(address);
        }
        if let (HistoryChangeKind::Disposition, Some(Value::String(state))) =
            (&row.change.kind, fields.state)
        {
            row.state = Disposition::parse(&state)
                .ok()
                .filter(|s| s.as_str() == state);
        }
    }
    Ok(ObserverJournalEntry::Change(row))
}
