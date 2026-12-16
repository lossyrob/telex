use crate::{config::Config, station::Operation};
use anyhow::{bail, ensure, Context, Result};
use fs2::FileExt;
use rusqlite::{params, Connection, OptionalExtension};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    path::Path,
};
use telex::application_client::{
    ExactDeliveryIdentity, HistoryItem, LogicalStoreId, ReceivedDelivery,
};
use telex::model::{delivery_role, now_ms, Disposition};
pub mod agents;
pub mod alerts;
use alerts::Notice;

pub fn json<T: Serialize>(v: &T) -> Result<String> {
    Ok(serde_json::to_string(v)?)
}
fn parse<T: DeserializeOwned>(v: String) -> Result<T> {
    Ok(serde_json::from_str(&v)?)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Row {
    pub key: ExactDeliveryIdentity,
    pub thread: i64,
    pub parent: Option<i64>,
    pub from: Option<String>,
    pub to: String,
    pub cc: Option<String>,
    pub role: String,
    pub subject: Option<String>,
    pub body: String,
    pub metadata: Option<String>,
    pub kind: String,
    pub attention: String,
    pub required: bool,
    pub sent: i64,
    #[serde(default)]
    pub received: Option<i64>,
    pub consumed: bool,
    pub disposition: Option<String>,
}

impl Row {
    pub fn from_history(item: HistoryItem) -> Result<Self> {
        let d = item
            .delivery
            .context("history lacks exact delivery identity")?;
        let m = item.message;
        ensure!(m.id == d.message_id, "history delivery mismatch");
        let role = delivery_role(&d.recipient, &m.to_addr, m.cc.as_deref()).to_string();
        Ok(Self {
            key: ExactDeliveryIdentity {
                logical_store_id: item.logical_store_id,
                message_id: m.id,
                recipient: d.recipient,
                delivery_id: d.id,
            },
            required: role == "to" && m.requires_disposition,
            role,
            thread: m.thread_id,
            parent: m.parent_id,
            from: m.from_addr,
            to: m.to_addr,
            cc: m.cc,
            subject: m.subject,
            body: m.body,
            metadata: m.metadata,
            attention: m.attention,
            kind: m.kind,
            sent: m.sent_at_ms,
            received: Some(d.delivered_at_ms),
            consumed: d.consumed_at_ms.is_some(),
            disposition: item.latest_disposition,
        })
    }
    pub fn open(&self) -> bool {
        self.role == "to"
            && self.required
            && !self
                .disposition
                .as_deref()
                .is_some_and(Disposition::is_terminal_str)
    }
}

#[derive(Serialize)]
pub struct FeedRow {
    #[serde(flatten)]
    pub row: Row,
    pub open: bool,
    pub unread: bool,
    pub muted: bool,
    pub note: String,
}

#[derive(Serialize)]
pub struct Decision {
    pub delivery: i64,
    pub at: i64,
    pub reason: String,
}

// Each database is bound once to a logical store and responsibility. Delivery
// ids below are local indexes, never accepted as cross-store Telex authority.
pub struct Projection {
    db: Connection,
    _lock: File,
}

impl Projection {
    pub fn open(dir: &Path, config: &Config, store: &LogicalStoreId) -> Result<Self> {
        std::fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(dir.join("station.lock"))?;
        lock.try_lock_exclusive()
            .context("another Station owns this projection")?;
        let mut db = Connection::open(dir.join("station.sqlite3"))?;
        let unrelated:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table') AND NOT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='binding')",[],|r|r.get(0))?;
        ensure!(
            !unrelated,
            "station.sqlite3 is not a Station projection; refusing to modify it"
        );
        db.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=FULL;
          CREATE TABLE IF NOT EXISTS binding(id INTEGER PRIMARY KEY CHECK(id=1),store TEXT NOT NULL, responsibility TEXT NOT NULL, addresses TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS feed(id INTEGER PRIMARY KEY,address TEXT NOT NULL,thread INTEGER NOT NULL,message INTEGER NOT NULL,row_json TEXT NOT NULL,open INTEGER NOT NULL,unread INTEGER NOT NULL DEFAULT 1,version INTEGER, UNIQUE(address,message));
          CREATE INDEX IF NOT EXISTS feed_open ON feed(open,address);
          CREATE TABLE IF NOT EXISTS decisions(id INTEGER PRIMARY KEY,at INTEGER NOT NULL,reason TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS pending_alerts ON decisions(at,id) WHERE reason='Pending submission';
          CREATE TABLE IF NOT EXISTS alert_rules(key TEXT PRIMARY KEY,popup INTEGER NOT NULL,sound TEXT NOT NULL,wave_name TEXT,wave BLOB);
          CREATE TABLE IF NOT EXISTS alert_master(id INTEGER PRIMARY KEY CHECK(id=1),enabled INTEGER NOT NULL);
          INSERT OR IGNORE INTO alert_master VALUES(1,1);
          CREATE TABLE IF NOT EXISTS muted(thread INTEGER PRIMARY KEY);
          CREATE TABLE IF NOT EXISTS notes(source TEXT PRIMARY KEY,note TEXT NOT NULL);
          CREATE TABLE IF NOT EXISTS operations(id TEXT PRIMARY KEY,source INTEGER,finished INTEGER NOT NULL,data TEXT NOT NULL);
          CREATE INDEX IF NOT EXISTS operations_pending ON operations(finished,source);
          CREATE TABLE IF NOT EXISTS cursors(address TEXT PRIMARY KEY,version INTEGER NOT NULL);
          CREATE TABLE IF NOT EXISTS detached(address TEXT PRIMARY KEY,at INTEGER NOT NULL,confirmed INTEGER NOT NULL);")?;
        Self::create_agent_tables(&db)?;
        let tx = db.transaction()?;
        let old: Option<(String, String, String)> = tx
            .query_row(
                "SELECT store,responsibility,addresses FROM binding",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((s, r, addresses)) = old {
            ensure!(s == store.0 && r == config.responsibility, "projection belongs to a different store or responsibility; select its original config or a new Station directory");
            let old: Vec<String> = parse(addresses)?;
            for a in old.iter().filter(|a| !config.addresses.contains(a)) {
                let paused: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM detached WHERE address=?1 AND confirmed)",
                    [a],
                    |r| r.get(0),
                )?;
                ensure!(
                    paused,
                    "restore {a} to the configuration and detach it in Health before removing it"
                );
            }
        }
        tx.execute(
            "INSERT OR REPLACE INTO binding VALUES(1,?1,?2,?3)",
            params![store.0, config.responsibility, json(&config.addresses)?],
        )?;
        tx.execute("UPDATE decisions SET reason='Recovered in feed; startup toast suppressed' WHERE reason='Pending submission'",[])?;
        tx.commit()?;
        Ok(Self { db, _lock: lock })
    }

    pub fn row(&self, id: i64) -> Result<Row> {
        parse(
            self.db
                .query_row("SELECT row_json FROM feed WHERE id=?1", [id], |r| r.get(0))?,
        )
    }

    pub fn put(&self, row: &Row) -> Result<()> {
        let n = self.db.execute("INSERT INTO feed(id,address,thread,message,row_json,open) VALUES(?1,?2,?3,?4,?5,?6)
            ON CONFLICT(id) DO UPDATE SET row_json=excluded.row_json,open=excluded.open
            WHERE feed.address=excluded.address AND feed.message=excluded.message AND feed.thread=excluded.thread",
            params![row.key.delivery_id,row.key.recipient,row.thread,row.key.message_id,json(row)?,row.open()])?;
        ensure!(
            n == 1,
            "captured delivery identity mismatch; refusing replacement"
        );
        Ok(())
    }

    pub fn ingest(
        &mut self,
        row: &Row,
        live: Option<&ReceivedDelivery>,
        alerts: bool,
        startup: bool,
    ) -> Result<bool> {
        // A crash cannot leave an acknowledged message without its projection,
        // or a submitted toast without its at-most-once reservation.
        let tx = self.db.unchecked_transaction()?;
        self.put(row)?;
        let id = row.key.delivery_id;
        if let Some(delivery) = live {
            ensure!(
                delivery.delivery == row.key && delivery.delivery_role == row.role,
                "live delivery differs from exact history"
            );
            tx.execute(
                "UPDATE feed SET version=?1 WHERE id=?2",
                params![delivery.snapshot_version, id],
            )?;
        }
        if tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM decisions WHERE id=?1)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            tx.commit()?;
            return Ok(false);
        }
        let muted: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM muted WHERE thread=?1)",
            [row.thread],
            |r| r.get(0),
        )?;
        let rule = self.delivery_alert(row)?;
        let reason = if !alerts || !self.alerts_enabled()? {
            "Notifications disabled"
        } else if muted {
            "Thread muted"
        } else if rule.is_none() {
            "Feed only: copy, terminal obligation, or unsupported attention"
        } else if !rule.is_some_and(|r| r.enabled()) {
            "Feed only: sound and popup off for matching rule"
        } else if startup {
            "Recovered in feed; startup toast suppressed"
        } else if live.is_some() {
            "Pending submission"
        } else {
            tx.commit()?;
            return Ok(false);
        };
        let fresh = tx.execute(
            "INSERT OR IGNORE INTO decisions VALUES(?1,?2,?3)",
            params![id, now_ms(), reason],
        )?;
        tx.commit()?;
        Ok(fresh == 1 && reason == "Pending submission")
    }

    pub fn claim_notice(&self, configured: bool) -> Result<Option<Notice>> {
        let tx = self.db.unchecked_transaction()?;
        let id: Option<i64> = tx
            .query_row(
                "SELECT id FROM decisions WHERE reason='Pending submission' ORDER BY at,id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = id else {
            return Ok(None);
        };
        let row = self.row(id)?;
        let mute: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM muted WHERE thread=?1)",
            [row.thread],
            |r| r.get(0),
        )?;
        let rule = self.delivery_alert(&row)?.filter(|r| r.enabled());
        let reason = if !configured || !self.alerts_enabled()? {
            "Notifications disabled before submission"
        } else if mute {
            "Thread muted"
        } else if rule.is_none() {
            "No longer eligible under current rule"
        } else {
            "Submission reserved; OS result unknown"
        };
        tx.execute(
            "UPDATE decisions SET reason=?2,at=?3 WHERE id=?1",
            params![id, reason, now_ms()],
        )?;
        tx.commit()?;
        Ok(if reason.starts_with("Submission reserved") {
            rule.map(|rule| Notice { row, rule })
        } else {
            None
        })
    }

    pub fn notification_result(&self, id: i64, reason: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE decisions SET reason=?2 WHERE id=?1 AND reason LIKE 'Submission reserved%'",
                params![id, reason]
            )? == 1,
            "notification reservation not found"
        );
        Ok(())
    }
    pub fn decisions(&self) -> Result<Vec<Decision>> {
        let mut q = self
            .db
            .prepare("SELECT id,at,reason FROM decisions ORDER BY at DESC LIMIT 100")?;
        let v = q
            .query_map([], |r| {
                Ok(Decision {
                    delivery: r.get(0)?,
                    at: r.get(1)?,
                    reason: r.get(2)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn cursor(&self, address: &str) -> Result<Option<i64>> {
        Ok(self
            .db
            .query_row(
                "SELECT version FROM cursors WHERE address=?1",
                [address],
                |r| r.get(0),
            )
            .optional()?)
    }
    pub fn set_cursor(&self, address: &str, v: i64) -> Result<()> {
        self.db.execute(
            "INSERT OR REPLACE INTO cursors VALUES(?1,?2)",
            params![address, v],
        )?;
        Ok(())
    }
    pub fn open_keys(&self, address: &str) -> Result<Vec<i64>> {
        let mut q = self
            .db
            .prepare("SELECT id FROM feed WHERE open AND address=?1")?;
        let v = q
            .query_map([address], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(v)
    }
    pub fn feed(&self, limit: i64, selected: Option<i64>) -> Result<Vec<FeedRow>> {
        let mut q=self.db.prepare("SELECT row_json,unread,EXISTS(SELECT 1 FROM muted m WHERE m.thread=f.thread),
            COALESCE((SELECT note FROM notes WHERE source=json_extract(f.row_json,'$.from')),'')
            FROM feed f WHERE id IN (SELECT id FROM feed WHERE open=1 UNION SELECT ?2 UNION
              SELECT r.id FROM binding,json_each(binding.addresses) a JOIN feed r ON r.id IN
              (SELECT id FROM feed WHERE address=a.value ORDER BY message DESC LIMIT ?1)) ORDER BY message DESC")?;
        let mut r = q.query(params![limit, selected])?;
        let mut out = vec![];
        while let Some(r) = r.next()? {
            let row: Row = parse(r.get(0)?)?;
            out.push(FeedRow {
                open: row.open(),
                row,
                unread: r.get(1)?,
                muted: r.get(2)?,
                note: r.get(3)?,
            });
        }
        Ok(out)
    }
    pub fn backlog(&self) -> Result<i64> {
        Ok(self
            .db
            .query_row("SELECT COUNT(*) FROM feed WHERE open", [], |r| r.get(0))?)
    }
    pub fn is_detached(&self, address: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM detached WHERE address=?1)",
            [address],
            |r| r.get(0),
        )?)
    }
    pub fn set_detached(&self, address: &str, detached: bool) -> Result<()> {
        if detached {
            self.db.execute(
                "INSERT OR REPLACE INTO detached VALUES(?1,?2,0)",
                params![address, now_ms()],
            )?;
        } else {
            self.db
                .execute("DELETE FROM detached WHERE address=?1", [address])?;
        }
        Ok(())
    }
    pub fn confirm_detached(&self, address: &str) -> Result<()> {
        ensure!(
            self.db.execute(
                "UPDATE detached SET confirmed=1 WHERE address=?1",
                [address]
            )? == 1,
            "missing detach intent"
        );
        Ok(())
    }
    pub fn read(&self, id: i64, unread: bool) -> Result<()> {
        ensure!(
            self.db
                .execute("UPDATE feed SET unread=?2 WHERE id=?1", params![id, unread])?
                == 1,
            "unknown delivery"
        );
        Ok(())
    }
    pub fn mute(&self, id: i64, mute: bool) -> Result<()> {
        let thread = self.row(id)?.thread;
        if mute {
            self.db
                .execute("INSERT OR IGNORE INTO muted VALUES(?1)", [thread])?;
        } else {
            self.db
                .execute("DELETE FROM muted WHERE thread=?1", [thread])?;
        }
        Ok(())
    }
    pub fn note(&self, id: i64, note: &str) -> Result<()> {
        let source = self.row(id)?.from.context("source address unavailable")?;
        ensure!(note.len() <= 2048, "note too long");
        self.db.execute(
            "INSERT OR REPLACE INTO notes VALUES(?1,?2)",
            params![source, note],
        )?;
        Ok(())
    }
    pub fn save(&self, op: &Operation) -> Result<()> {
        self.db.execute("INSERT INTO operations VALUES(?1,?2,?3,?4) ON CONFLICT(id) DO UPDATE SET finished=excluded.finished,data=excluded.data",
            params![op.id(),op.source.as_ref().map(|s|s.key.delivery_id),op.finished,json(op)?])?;
        Ok(())
    }
    pub fn operations(&self, only_pending: bool, limit: i64) -> Result<Vec<Operation>> {
        let mut q=self.db.prepare("SELECT data FROM operations WHERE NOT finished OR (?1=0 AND rowid IN (SELECT rowid FROM operations ORDER BY rowid DESC LIMIT ?2)) ORDER BY rowid DESC")?;
        let mut rows = q.query(params![only_pending, limit])?;
        let mut out = vec![];
        while let Some(r) = rows.next()? {
            out.push(parse(r.get(0)?)?);
        }
        Ok(out)
    }
    pub fn op(&self, id: &str) -> Result<Operation> {
        parse(
            self.db
                .query_row("SELECT data FROM operations WHERE id=?1", [id], |r| {
                    r.get(0)
                })?,
        )
    }
    pub fn find_op(&self, id: &str) -> Result<Option<Operation>> {
        self.db
            .query_row("SELECT data FROM operations WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()?
            .map(parse)
            .transpose()
    }
    pub fn thread_operations(&self, thread: i64, limit: i64) -> Result<Vec<Operation>> {
        let mut q=self.db.prepare("SELECT data FROM operations WHERE json_extract(data,'$.receipt.thread_id')=?1 OR json_extract(data,'$.source.thread')=?1 ORDER BY rowid DESC LIMIT ?2")?;
        let mut rows = q.query(params![thread, limit])?;
        let mut out = vec![];
        while let Some(r) = rows.next()? {
            out.push(parse(r.get(0)?)?);
        }
        Ok(out)
    }
    pub fn check_idle_source(&self, id: i64) -> Result<()> {
        if self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM operations WHERE source=?1 AND NOT finished)",
            [id],
            |r| r.get::<_, bool>(0),
        )? {
            bail!("This delivery already has an unfinished operation. Reconcile it in Sent & operations.");
        }
        Ok(())
    }
}
