use crate::{
    config::{spec, Config},
    projection::{Decision, FeedRow, Projection, Row},
};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    sync::Arc,
};
use telex::application_client::*;
use telex::model::{now_ms, Attention, CompoundStepState, Disposition};

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Draft {
    pub id: String,
    pub source: Option<i64>,
    pub sender: String,
    pub to: String,
    pub subject: Option<String>,
    pub body: String,
    pub attention: String,
    pub required: bool,
    pub metadata: Option<String>,
    pub handle: bool,
    pub follow_up: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum Request {
    New(SendRequest),
    Reply(ReplyRequest),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Operation {
    pub draft: Draft,
    pub source: Option<Row>,
    request: Request,
    recovery: RecoveryHandle,
    pub receipt: Option<SendResult>,
    pub state: String,
    pub finished: bool,
    pub at: i64,
}
impl Operation {
    pub fn id(&self) -> &str {
        &self.draft.id
    }
}

#[derive(Default, Serialize)]
pub struct Address {
    pub detached: bool,
    pub compensation: Vec<CompensationHandle>,
    pub member: Option<MembershipHandle>,
    pub health: Option<ApplicationHealth>,
    pub ready: bool,
    pub error: Option<String>,
    pub lifecycle: Option<AddressLifecycleResult>,
    pub last_wait_ms: Option<i64>,
    pub fence: Option<i64>,
    /// When Station will next reattach on its own (never a takeover).
    pub auto_retry_at: Option<i64>,
}

/// First automatic reattach delay; doubles per failed attempt up to the cap.
const REPAIR_FIRST_MS: i64 = 10_000;
const REPAIR_MAX_MS: i64 = 120_000;

/// Losses Station repairs itself by an ordinary attach. Collisions, takeover
/// by another owner and deliberate detaches stay with the operator.
fn repairable(e: &anyhow::Error) -> bool {
    use ApplicationClientError as E;
    e.chain().any(|c| {
        matches!(
            c.downcast_ref::<E>(),
            Some(
                E::MembershipLost {
                    reason: MembershipLossReason::DaemonRestart
                        | MembershipLossReason::PredicateDeath
                        | MembershipLossReason::NeedsAttach
                        | MembershipLossReason::Unknown { .. },
                    ..
                } | E::Unavailable(_)
                    | E::TransportUncertain(_)
                    | E::RejectedBeforeAcceptance {
                        retryability: RejectionRetryability::Transient,
                        ..
                    }
            )
        )
    })
}

#[derive(Serialize)]
pub struct Snapshot<'a> {
    pub store: &'a LogicalStoreId,
    pub backend_label: &'a str,
    /// The Telex core compiled into this Station, for provenance.
    pub station_version: &'static str,
    pub core_version: &'static str,
    pub core_build: &'static str,
    pub addresses: &'a BTreeMap<String, Address>,
    pub history_limit: i64,
    pub feed: Vec<FeedRow>,
    pub operations: Vec<Operation>,
    pub decisions: Vec<Decision>,
    pub agents: Vec<crate::projection::agents::AgentProfile>,
    pub projects: Vec<crate::projection::agents::Project>,
    pub notes: Vec<(String, String)>,
}

/// A background receive must outlast a remote backend's candidate fetch: the
/// daemon answers Timeout, not the delivery, when its fetch ends after the
/// wait deadline. It stays bounded so membership loss surfaces promptly.
pub const RECEIVE_WAIT_MS: u64 = 12_000;
/// Inline readiness probe on the serialized worker; never long enough to
/// delay authoring, and not relied on to hand over deliveries.
const PROBE_WAIT_MS: u64 = 50;

/// Identifies one background receive started by [`Station::start_receive`].
pub struct ReceiveTicket {
    address: String,
    epoch: u64,
}
pub type ReceiveOutcome = Result<Option<ReceivedDelivery>, ApplicationClientError>;

pub struct Station {
    pub client: Arc<ApplicationClient>,
    pub db: Projection,
    pub config: Config,
    pub addresses: BTreeMap<String, Address>,
    pending_ingest: BTreeMap<String, ReceivedDelivery>,
    receiving: BTreeSet<String>,
    receive_epoch: BTreeMap<String, u64>,
    /// Addresses awaiting automatic reattach: (next attempt, current delay).
    lost_at: BTreeMap<String, (i64, i64)>,
    startup_received_through: BTreeMap<String, i64>,
    receipt_reads: Arc<tokio::sync::RwLock<()>>,
}

impl Station {
    pub async fn connect(config: Config, dir: &Path) -> Result<Self> {
        config.validate()?;
        if let Some(db) = &config.database {
            let local = dir.join("station.sqlite3");
            let canonical = |p: &Path| p.canonicalize().unwrap_or_else(|_| p.to_owned());
            ensure!(
                !canonical(db)
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&canonical(&local).to_string_lossy()),
                "Telex database must not be the Station projection"
            );
        }
        let client = ApplicationClient::connect_with_daemon(
            ApplicationClientConfig {
                responsibility: ApplicationResponsibility(config.responsibility.clone()),
                backend: config.backend.clone(),
                db_override: config
                    .database
                    .as_ref()
                    .map(|p| p.to_string_lossy().into_owned()),
            },
            ApplicationDaemonBootstrap::InstalledCurrent {
                trusted_root: config.install_root.clone(),
            },
        )
        .await?;
        let db = Projection::open(dir, &config, client.logical_store_id())?;
        let mut s = Self {
            client: Arc::new(client),
            db,
            config,
            addresses: BTreeMap::new(),
            pending_ingest: BTreeMap::new(),
            receiving: BTreeSet::new(),
            receive_epoch: BTreeMap::new(),
            lost_at: BTreeMap::new(),
            startup_received_through: BTreeMap::new(),
            receipt_reads: Arc::default(),
        };
        for a in s.config.addresses.clone() {
            let detached = s.db.is_detached(&a)?;
            s.addresses.insert(
                a.clone(),
                Address {
                    detached,
                    ..Default::default()
                },
            );
            if detached {
                continue;
            }
            if let Err(e) = s.attach(&a).await {
                s.failed(&a, &e);
            }
        }
        for op in s.db.operations(true, 0)? {
            // On restart reconcile uncertain acceptance; never reissue a send.
            s.resume(op.id(), false).await?;
        }
        Ok(s)
    }

    fn failed(&mut self, a: &str, e: &anyhow::Error) {
        if repairable(e) {
            self.lost_at
                .entry(a.to_owned())
                .or_insert((now_ms() + REPAIR_FIRST_MS, REPAIR_FIRST_MS));
        } else {
            self.lost_at.remove(a);
        }
        let next = self.lost_at.get(a).map(|(at, _)| *at);
        if let Some(state) = self.addresses.get_mut(a) {
            state.ready = false;
            state.error = Some(format!("{e:#}"));
            state.auto_retry_at = next;
        }
    }
    fn recovered(&mut self, a: &str) {
        self.lost_at.remove(a);
        if let Some(state) = self.addresses.get_mut(a) {
            state.auto_retry_at = None;
        }
    }
    /// A receive started for an earlier membership must not report its outcome
    /// as the current address state. It stays marked in flight until it
    /// returns: the daemon refuses a second concurrent wait for the member.
    fn supersede_receive(&mut self, a: &str) {
        *self.receive_epoch.entry(a.to_owned()).or_default() += 1;
    }
    /// Reattach (never take over) addresses lost to a repairable failure such
    /// as a daemon restart, a stopped daemon or a transient backend error,
    /// backing off per address while the failure persists.
    pub async fn repair(&mut self) {
        let now = now_ms();
        let due: Vec<(String, i64)> = self
            .lost_at
            .iter()
            .filter(|(a, (at, _))| {
                now >= *at
                    && self
                        .addresses
                        .get(*a)
                        .is_some_and(|s| !s.ready && !s.detached)
                    && !self.receiving.contains(*a)
            })
            .map(|(a, (_, delay))| (a.clone(), *delay))
            .collect();
        for (a, delay) in due {
            match self.attach(&a).await {
                Ok(()) => self.recovered(&a),
                Err(e) => {
                    self.failed(&a, &e);
                    if let Some(entry) = self.lost_at.get_mut(&a) {
                        let delay = (delay * 2).min(REPAIR_MAX_MS);
                        *entry = (now_ms() + delay, delay);
                        self.addresses.get_mut(&a).unwrap().auto_retry_at = Some(entry.0);
                    }
                }
            }
        }
    }
    pub async fn attach(&mut self, a: &str) -> Result<()> {
        self.supersede_receive(a);
        let state = self
            .addresses
            .get_mut(a)
            .context("not a configured address")?;
        state.ready = false;
        let outcome = self.client.attach(&[spec(a)]).await;
        state.compensation = outcome.compensation;
        let result = outcome
            .results
            .get(a)
            .context("attach result missing")?
            .clone();
        state.lifecycle = Some(result.clone());
        match result {
            AddressLifecycleResult::Attached(h) | AddressLifecycleResult::Reconciled(h) => {
                state.member = Some(h);
                self.db.set_detached(a, false)?;
                state.detached = false;
            }
            AddressLifecycleResult::Failed(e) => {
                state.member = None;
                state.error = Some(e.to_string());
                return Err(e.into());
            }
            other => bail!("unexpected attach result: {other:?}"),
        }
        let result = self.sync(a, true).await;
        match &result {
            Ok(()) => self.recovered(a),
            Err(e) => self.failed(a, e),
        }
        result
    }

    pub async fn detach(&mut self, a: &str) -> Result<()> {
        ensure!(
            self.addresses.get(a).is_some_and(|s| s.member.is_some()),
            "not attended here"
        );
        self.sync(a, true).await?;
        ensure!(
            self.db.open_keys(a)?.is_empty(),
            "resolve the open obligations for {a} before detaching"
        );
        ensure!(
            !self
                .db
                .operations(true, 0)?
                .iter()
                .any(|op| op.draft.sender == a),
            "reconcile the unfinished operations for {a} before detaching"
        );
        self.db.set_detached(a, true)?;
        self.supersede_receive(a);
        let state = self.addresses.get_mut(a).unwrap();
        state.detached = true;
        state.ready = false;
        match self.client.detach(a).await {
            Ok(()) => {
                self.db.confirm_detached(a)?;
                state.member = None;
                state.health = None;
                state.compensation.clear();
                state.error = None;
                Ok(())
            }
            Err(e) => {
                state.error = Some(format!(
                    "Detach requested, membership release unconfirmed: {e}"
                ));
                Err(e.into())
            }
        }
    }

    async fn exact(
        client: &ApplicationClient,
        key: &ExactDeliveryIdentity,
        thread: i64,
    ) -> Result<Row> {
        ensure!(
            key.logical_store_id == *client.logical_store_id(),
            "source store mismatch"
        );
        let item = client
            .history(
                Some(key.recipient.clone()),
                false,
                Some(thread),
                None,
                Some(key.message_id - 1),
                1,
            )
            .await?
            .into_iter()
            .next()
            .context("exact recipient delivery unavailable")?;
        let row = Row::from_history(item)?;
        ensure!(
            row.key == *key && row.thread == thread,
            "exact recipient or thread mismatch"
        );
        Ok(row)
    }
    async fn source(client: &ApplicationClient, captured: &Row) -> Result<Row> {
        let reference = SourceReference {
            logical_store_id: captured.key.logical_store_id.clone(),
            message_id: captured.key.message_id,
        };
        let m = match client
            .resolve_source(&reference)
            .await
            .context("source unavailable; using captured projection for display only")?
        {
            SourceResolution::Authoritative(m) => m,
            SourceResolution::Mismatch => bail!("source mismatch; authoring refused"),
            SourceResolution::CapturedOnly(_) | SourceResolution::Unavailable => {
                bail!("captured-only source; authoring refused")
            }
        };
        ensure!(
            m.id == captured.key.message_id
                && m.thread_id == captured.thread
                && m.parent_id == captured.parent
                && m.from_addr == captured.from
                && m.to_addr == captured.to,
            "source mismatch: captured #{} {:?} -> {} thread {}; resolved #{} {:?} -> {} thread {}",
            captured.key.message_id,
            captured.from,
            captured.to,
            captured.thread,
            m.id,
            m.from_addr,
            m.to_addr,
            m.thread_id
        );
        let row = Self::exact(client, &captured.key, captured.thread).await?;
        ensure!(row.role == captured.role, "source recipient role changed");
        Ok(row)
    }

    pub async fn sync(&mut self, a: &str, startup: bool) -> Result<()> {
        // Take a fence BEFORE the history reads. Changes made during this pass
        // will therefore force another refresh instead of being skipped.
        let old = self.db.cursor(a)?.unwrap_or(0);
        let (fence, gap) = match self.client.delta_page(old, 1).await {
            Ok(p) => (p.current_version, false),
            Err(ApplicationClientError::ResyncRequired {
                expected_version, ..
            }) => (
                self.client
                    .delta_page(expected_version, 1)
                    .await?
                    .current_version,
                true,
            ),
            Err(e) => return Err(e.into()),
        };
        ensure!(fence>=old,"backend fence {fence} precedes durable Station fence {old}; refusing to regress evidence");
        if startup || gap || self.addresses[a].fence != Some(fence) {
            let mut previously_open: BTreeSet<_> = self.db.open_keys(a)?.into_iter().collect();
            let mut after = None;
            loop {
                let page = self
                    .client
                    .history(Some(a.into()), true, None, None, after, 200)
                    .await?;
                let n = page.len();
                for item in page {
                    after = Some(item.message.id);
                    let row = Row::from_history(item)?;
                    previously_open.remove(&row.key.delivery_id);
                    self.db
                        .ingest(&row, None, self.config.notifications, startup)?;
                }
                if n < 200 {
                    break;
                }
            }
            for item in self
                .client
                .recent_history(a.to_owned(), None, self.config.history_limit)
                .await?
            {
                let row = Row::from_history(item)?;
                // A long offline queue can exceed recent_history's page. Its
                // later live drain is still backfill, not a series of new alerts.
                if startup {
                    if let Some(at) = row.received {
                        self.startup_received_through
                            .entry(a.to_owned())
                            .and_modify(|v| *v = (*v).max(at))
                            .or_insert(at);
                    }
                }
                previously_open.remove(&row.key.delivery_id);
                self.db
                    .ingest(&row, None, self.config.notifications, startup)?;
            }
            // Absence from the unresolved page is not evidence of disposition.
            for id in previously_open {
                let row = self.db.row(id)?;
                self.db.put(&Self::source(&self.client, &row).await?)?;
            }
            self.db.set_cursor(a, fence)?;
        }
        let state = self.addresses.get_mut(a).context("unknown address")?;
        state.fence = Some(fence);
        Ok(())
    }

    pub async fn receive_one(&mut self, a: &str) -> Result<Option<Row>> {
        // A waiter need not yield an already handed-off message a second time.
        // Retain its exact ack capability if disk or acknowledgment fails.
        if !self.pending_ingest.contains_key(a) {
            let Some(d) = self.client.receive(a, Some(PROBE_WAIT_MS)).await? else {
                return Ok(None);
            };
            self.pending_ingest.insert(a.to_owned(), d);
        }
        self.finish_ingest(a).await
    }

    /// Start a bounded long receive for an attended, idle address. The future
    /// runs off the serialized owner; pass its outcome to [`Self::complete_receive`].
    /// At most one runs per address, and none while a handed-off delivery is
    /// unacknowledged: the daemon refuses to re-arm past an unacked delivery.
    pub fn start_receive(
        &mut self,
        a: &str,
    ) -> Option<(
        ReceiveTicket,
        impl std::future::Future<Output = ReceiveOutcome> + Send + 'static,
    )> {
        let state = self.addresses.get(a)?;
        if state.member.is_none()
            || state.detached
            || !state.ready
            || self.pending_ingest.contains_key(a)
            || !self.receiving.insert(a.to_owned())
        {
            return None;
        }
        let ticket = ReceiveTicket {
            address: a.to_owned(),
            epoch: self.receive_epoch.get(a).copied().unwrap_or_default(),
        };
        let client = Arc::clone(&self.client);
        let address = a.to_owned();
        Some((ticket, async move {
            client.receive(&address, Some(RECEIVE_WAIT_MS)).await
        }))
    }

    pub async fn complete_receive(
        &mut self,
        ticket: ReceiveTicket,
        outcome: ReceiveOutcome,
    ) -> Result<Option<Row>> {
        let a = ticket.address.as_str();
        let current = self.receive_epoch.get(a).copied().unwrap_or_default() == ticket.epoch;
        // This wait has ended either way; only a current one reports state.
        self.receiving.remove(a);
        match outcome {
            Ok(received) => {
                if current {
                    if let Some(state) = self.addresses.get_mut(a) {
                        state.last_wait_ms = Some(now_ms());
                    }
                }
                let Some(d) = received else {
                    return Ok(None);
                };
                // Even a superseded receive handed this delivery to our
                // runtime; ingest and acknowledge it rather than strand it.
                self.pending_ingest.entry(a.to_owned()).or_insert(d);
                let result = self.finish_ingest(a).await;
                if let Err(e) = &result {
                    self.failed(a, e);
                }
                result
            }
            Err(e) => {
                let e = anyhow::Error::from(e);
                if current {
                    self.failed(a, &e);
                }
                Err(e)
            }
        }
    }

    async fn finish_ingest(&mut self, a: &str) -> Result<Option<Row>> {
        let d = &self.pending_ingest[a];
        let mut row = Self::exact(&self.client, &d.delivery, d.thread_id).await?;
        let backlog = row
            .received
            .zip(self.startup_received_through.get(a).copied())
            .is_some_and(|(received, fence)| received <= fence);
        let notify = self
            .db
            .ingest(&row, Some(d), self.config.notifications, backlog)?;
        match self.client.acknowledge(&d.ack).await {
            Ok(AckResult::Marked | AckResult::AlreadyConsumed) => {
                row.consumed = true;
                self.db.put(&row)?;
                self.pending_ingest.remove(a);
            }
            Ok(AckResult::NoDelivery) => {
                bail!("delivery captured; acknowledgment found no delivery")
            }
            Err(e) => return Err(e).context("delivery captured; acknowledgment pending"),
        }
        Ok(notify.then_some(row))
    }

    pub async fn poll(&mut self, a: &str, refresh: bool) -> Result<Option<Row>> {
        if self.addresses[a].member.is_none() || self.addresses[a].detached {
            return Ok(None);
        }
        let result = async {
            // A background receive already owns this address's wait.
            let row = if self.receiving.contains(a) && !self.pending_ingest.contains_key(a) {
                None
            } else {
                let row = self.receive_one(a).await?;
                self.addresses.get_mut(a).unwrap().last_wait_ms = Some(now_ms());
                row
            };
            let state = self.addresses.get_mut(a).unwrap();
            if refresh || !state.ready {
                self.sync(a, false).await?;
            }
            Ok(row)
        }
        .await;
        match &result {
            Err(e) => self.failed(a, e),
            Ok(_) => {
                self.recovered(a);
                let state = self.addresses.get_mut(a).unwrap();
                state.ready = true;
                state.error = None;
            }
        }
        result
    }
    pub async fn health(&mut self) -> Result<()> {
        for h in self.client.health().await? {
            if let Some(state) = self.addresses.get_mut(&h.address) {
                state.health = Some(h);
            }
        }
        Ok(())
    }
    pub fn snapshot(&self) -> Result<Snapshot<'_>> {
        self.snapshot_with_focus(None)
    }
    pub fn snapshot_with_focus(&self, selected: Option<i64>) -> Result<Snapshot<'_>> {
        Ok(Snapshot {
            store: self.client.logical_store_id(),
            backend_label: self.config.backend.as_deref().unwrap_or("SQLite file"),
            station_version: env!("CARGO_PKG_VERSION"),
            core_version: telex::daemon_ipc::DAEMON_VERSION,
            core_build: telex::install::BUILD_ID,
            addresses: &self.addresses,
            history_limit: self.config.history_limit,
            feed: self.db.feed(self.config.history_limit, selected)?,
            operations: self.db.operations(false, 100)?,
            decisions: self.db.decisions()?,
            agents: self.db.agents()?,
            projects: self.db.projects()?,
            notes: self.db.address_notes()?,
        })
    }

    pub fn thread_query(
        &self,
        id: i64,
    ) -> Result<impl std::future::Future<Output = Result<serde_json::Value>> + Send + 'static> {
        let captured = self.db.row(id)?;
        let mut ops = self
            .db
            .thread_operations(captured.thread, self.config.history_limit)?;
        let client = Arc::clone(&self.client);
        let receipt_reads = Arc::clone(&self.receipt_reads);
        let limit = self.config.history_limit;
        // The serialized owner captures local SQLite state. Slow presentation
        // reads then run independently, never authoring or applying local state.
        Ok(async move {
            let resolution = match Self::source(&client, &captured).await {
                Ok(_) => "authoritative".into(),
                Err(e) => format!("{e:#}"),
            };
            let history = client
                .recent_history(captured.key.recipient.clone(), Some(captured.thread), limit)
                .await;
            let (rows, error) = match history {
                Ok(items) => (
                    items
                        .into_iter()
                        .map(Row::from_history)
                        .collect::<Result<Vec<_>>>()?,
                    None,
                ),
                Err(e) => (vec![captured.clone()], Some(e.to_string())),
            };
            let (dispositions, disposition_error) =
                match client.disposition_history(&captured.key, 100).await {
                    Ok(rows) => (rows, None),
                    Err(e) => (Vec::new(), Some(e.to_string())),
                };
            for op in &mut ops {
                if let Some(receipt) = &mut op.receipt {
                    let _reading = receipt_reads.read().await;
                    match client.refresh_receipt_axes(&op.recovery).await {
                        Ok(axes) => receipt.axes = axes,
                        Err(e) => {
                            op.state = format!("{}; current receipt unavailable: {e}", op.state)
                        }
                    }
                }
            }
            Ok(
                serde_json::json!({"rows":rows,"resolution":resolution,"error":error,"operations":ops,"dispositions":dispositions,"disposition_error":disposition_error}),
            )
        })
    }
    pub async fn thread(&self, id: i64) -> Result<serde_json::Value> {
        self.thread_query(id)?.await
    }
    pub async fn disposition(&mut self, id: i64, state: &str) -> Result<()> {
        ensure!(
            matches!(state, "handled" | "deferred" | "rejected" | "closed"),
            "unsupported Station disposition"
        );
        let row = Self::source(&self.client, &self.db.row(id)?).await?;
        ensure!(
            self.addresses
                .get(&row.key.recipient)
                .is_some_and(|s| s.ready && !s.detached),
            "recipient not ready"
        );
        ensure!(row.open(), "not an open primary obligation");
        self.client
            .disposition(&row.key.recipient, &row.key, state, None)
            .await?;
        self.db
            .put(&Self::exact(&self.client, &row.key, row.thread).await?)
    }
    pub async fn refresh_receipt(&self, id: &str) -> Result<Operation> {
        let mut op = self.db.op(id)?;
        let receipt = op
            .receipt
            .as_mut()
            .context("no accepted receipt to refresh")?;
        receipt.axes = self.client.refresh_receipt_axes(&op.recovery).await?;
        self.db.save(&op)?;
        Ok(op)
    }

    pub async fn author(&mut self, d: Draft) -> Result<Operation> {
        // A thread can contain hundreds of accepted operations. Let a click
        // interrupt that fan-out between receipts, not in a database operation.
        let _priority = self.receipt_reads.clone().write_owned().await;
        ensure!(
            !d.id.is_empty() && d.id.len() <= 128 && !d.body.trim().is_empty(),
            "operation id and message body required"
        );
        Attention::parse(&d.attention)?;
        if let Some(m) = &d.metadata {
            serde_json::from_str::<serde_json::Value>(m).context("metadata must be valid JSON")?;
        }
        ensure!(
            self.addresses
                .get(&d.sender)
                .is_some_and(|s| s.member.is_some() && s.ready),
            "select an attended ready sender"
        );
        if let Some(existing) = self.db.find_op(&d.id)? {
            ensure!(
                existing.draft == d,
                "operation id already used for a different request"
            );
            return self.resume(&d.id, false).await;
        }
        let source = d.source.map(|id| self.db.row(id)).transpose()?;
        let id = OperationId(d.id.clone());
        let (request, recovery) = if let Some(row) = &source {
            self.db.check_idle_source(row.key.delivery_id)?;
            ensure!(
                row.role == "to"
                    && d.sender == row.key.recipient
                    && row.from.as_deref() == Some(&d.to),
                "expected primary recipient as sender and original author as target"
            );
            let request = ReplyRequest {
                operation_id: id,
                sender: d.sender.clone(),
                message_id: row.key.message_id,
                cc: vec![],
                kind: "reply".into(),
                attention: d.attention.clone(),
                requires_disposition: d.required,
                subject: d.subject.clone(),
                body: d.body.clone(),
                metadata: d.metadata.clone(),
                retry_budget: 1,
            };
            let recovery = self.client.prepare_reply(&request).await?;
            (Request::Reply(request), recovery)
        } else {
            ensure!(
                !d.handle && !d.to.trim().is_empty(),
                "compose requires an explicit target and no source handling"
            );
            let request = SendRequest {
                operation_id: id,
                sender: d.sender.clone(),
                to: d.to.clone(),
                cc: vec![],
                kind: "message".into(),
                attention: d.attention.clone(),
                requires_disposition: d.required,
                subject: d.subject.clone(),
                body: d.body.clone(),
                metadata: d.metadata.clone(),
                retry_budget: 1,
            };
            let recovery = self.client.prepare_send(&request).await?;
            (Request::New(request), recovery)
        };
        let mut op = Operation {
            draft: d,
            source,
            request,
            recovery,
            receipt: None,
            state: "Prepared; no acceptance recorded".into(),
            finished: false,
            at: now_ms(),
        };
        self.db.save(&op)?;
        let result = self.send_prepared(&mut op).await;
        self.record(op, result)
    }

    fn record(&self, mut op: Operation, result: Result<()>) -> Result<Operation> {
        if let Err(e) = result {
            op.state = if op.receipt.is_some() {
                format!("Reply/message accepted; completion pending: {e:#}")
            } else {
                format!("Not confirmed: {e:#}")
            };
        }
        self.db.save(&op)?;
        Ok(op)
    }
    async fn send_prepared(&self, op: &mut Operation) -> Result<()> {
        if let Some(captured) = &op.source {
            let row = Self::source(&self.client, captured).await?;
            if row
                .disposition
                .as_deref()
                .is_some_and(Disposition::is_terminal_str)
                && (!op.draft.follow_up || op.draft.handle)
            {
                op.finished = true;
                op.state="Source already terminal; nothing sent. Confirm an ordinary follow-up to reply.".into();
                return Ok(());
            }
            ensure!(
                !op.draft.handle || row.open(),
                "Reply & Handle requires an open primary obligation"
            );
        }
        if op.draft.handle {
            self.client.declare_compound(&op.recovery.operation_id,&[
                CompoundStep{step_id:"reply".into(),position:0,kind:"reply".into(),prerequisites:vec![],declaration:serde_json::json!({"delivery":op.source.as_ref().map(|r|&r.key)})},
                CompoundStep{step_id:"handle".into(),position:1,kind:"disposition".into(),prerequisites:vec!["reply".into()],declaration:serde_json::json!({"state":"handled"})},
            ]).await?;
        }
        let receipt = match &op.request {
            Request::New(r) => self.client.send(r.clone()).await,
            Request::Reply(r) => self.client.reply(r.clone()).await,
        };
        match receipt {
            Ok(r) => {
                op.receipt = Some(r);
                self.db.save(op)?;
                self.finish_accepted(op).await
            }
            Err(
                e @ ApplicationClientError::RejectedBeforeAcceptance {
                    retryability: RejectionRetryability::Permanent,
                    ..
                },
            ) => {
                op.state = format!("Rejected before acceptance: {e}");
                op.finished = true;
                Ok(())
            }
            Err(e) => Err(e.into()),
        }
    }

    async fn finish_accepted(&self, op: &mut Operation) -> Result<()> {
        let receipt = op
            .receipt
            .as_ref()
            .context("no durable acceptance evidence")?;
        let expected_parent = op.source.as_ref().map(|s| s.key.message_id);
        let expected_thread = op.source.as_ref().map_or(receipt.message_id, |s| s.thread);
        ensure!(
            receipt.logical_store_id == *self.client.logical_store_id()
                && receipt.operation_id == op.recovery.operation_id
                && receipt.payload_identity == op.recovery.payload_identity
                && receipt.axes.durable_acceptance == EvidenceState::Accepted
                && receipt.thread_id == expected_thread
                && receipt.sender == op.draft.sender
                && receipt.recipient == op.draft.to,
            "receipt mismatch: expected {} {} -> {} thread {}, actual {} {} -> {} thread {}",
            self.client.logical_store_id().0,
            op.draft.sender,
            op.draft.to,
            expected_thread,
            receipt.logical_store_id.0,
            receipt.sender,
            receipt.recipient,
            receipt.thread_id
        );
        let source = self
            .client
            .resolve_source(&SourceReference {
                logical_store_id: receipt.logical_store_id.clone(),
                message_id: receipt.message_id,
            })
            .await?;
        let SourceResolution::Authoritative(m) = source else {
            bail!("accepted message cannot be authoritatively verified");
        };
        ensure!(
            m.id == receipt.message_id
                && m.parent_id == expected_parent
                && m.thread_id == receipt.thread_id
                && m.from_addr.as_deref() == Some(&receipt.sender)
                && m.to_addr == receipt.recipient,
            "accepted message envelope mismatches expected parent/sender/recipient"
        );
        op.state = "Accepted".into();
        if op.draft.handle {
            let mut row = Self::source(
                &self.client,
                op.source.as_ref().context("compound source missing")?,
            )
            .await?;
            if !row.open() {
                op.state = format!(
                    "Reply sent / source already terminal: {:?}",
                    row.disposition
                );
            } else {
                self.client
                    .complete_compound_step(
                        &op.recovery.operation_id,
                        "reply",
                        CompoundStepState::Accepted,
                        Some(&serde_json::json!({"message_id":receipt.message_id})),
                        None,
                    )
                    .await?;
                let handled = self
                    .client
                    .complete_compound_disposition(&CompoundDispositionRequest {
                        sender: row.key.recipient.clone(),
                        delivery: row.key.clone(),
                        state: "handled".into(),
                        note: None,
                        operation_id: op.recovery.operation_id.clone(),
                        step_id: "handle".into(),
                        outcome: None,
                        recovery: None,
                    })
                    .await
                    .context("reply sent / handle pending")?;
                ensure!(
                    handled.message_id == row.key.message_id
                        && handled.recipient == row.key.recipient
                        && handled.state == "handled",
                    "unexpected exact disposition result; reconciliation required"
                );
                row.disposition = Some(handled.state);
                row.consumed = true;
                op.state = "Reply sent / handled".into();
            }
            self.db.put(&row)?;
        }
        op.finished = true;
        Ok(())
    }

    pub async fn resume(&mut self, id: &str, retry_not_recorded: bool) -> Result<Operation> {
        let mut op = self.db.op(id)?;
        if op.finished {
            return Ok(op);
        }
        let result = async {
            match self.client.reconcile_operation(&op.recovery).await? {
                OperationReconciliation::Recorded(record) => match record.outcome {
                    RecordedOperationOutcome::Accepted(r)
                    | RecordedOperationOutcome::Duplicate(r) => {
                        op.receipt = Some(r);
                        self.db.save(&op)?;
                        self.finish_accepted(&mut op).await
                    }
                    RecordedOperationOutcome::Rejected(
                        e @ ApplicationClientError::RejectedBeforeAcceptance { .. },
                    ) => {
                        op.finished = true;
                        op.state = format!("Rejected before acceptance: {e}");
                        Ok(())
                    }
                    RecordedOperationOutcome::Rejected(e) => {
                        bail!("unclassified rejection; no retry: {e}")
                    }
                    _ => bail!("acceptance partial or unknown; not resending"),
                },
                OperationReconciliation::NotRecorded(_) if op.receipt.is_some() => {
                    bail!("local receipt conflicts with backend absence; no resend")
                }
                OperationReconciliation::NotRecorded(_) if retry_not_recorded => {
                    self.send_prepared(&mut op).await
                }
                OperationReconciliation::NotRecorded(_) => {
                    op.state = "Authoritatively not recorded; explicit retry available".into();
                    Ok(())
                }
                OperationReconciliation::RetentionBoundaryCrossed { .. } => {
                    bail!("retention boundary crossed; acceptance unknown, not resending")
                }
            }
        }
        .await;
        self.record(op, result)
    }
}
