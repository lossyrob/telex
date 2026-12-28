//! Evidence for one planned change of daemon. The enrollment is the only
//! journal. Each step is saved with the state it describes under transition.lock.
use super::{active, read, service, transition, Child, Enrollment, Permit, SelectionToken};
use crate::daemon::{self, DaemonClient, DaemonError, DaemonPaths};
use crate::daemon_bootstrap::{DaemonBootstrapFailure, SelectorAdmission};
use crate::daemon_ipc::{Request, Response};
use crate::session_watch::capture_process_start_time;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::PathBuf;

// Boot-relative, never extended by observation, settlement or restart. The
// same live supervisor must span the operation; uptime alone cannot prove that.
const WINDOW_MS: u64 = 90_000;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Peer {
    host: String,
    scope: String,
    run_dir: PathBuf,
    config: PathBuf,
    registration: Option<String>,
    anchor: PathBuf,
    generation: u64,
    supervisor: (u32, u64),
    selection: SelectionToken,
    digest: String,
    child: Child,
}

impl Peer {
    fn current(state: &Enrollment) -> Result<Self> {
        Self::for_child(
            state,
            service::live_supervisor(state).context("no live managed supervisor")?,
        )
    }

    fn for_child(state: &Enrollment, supervisor: (u32, u64)) -> Result<Self> {
        active(state, state.generation)?;
        ensure!(
            state.registration.is_some() || cfg!(all(debug_assertions, feature = "sqlite")),
            "missing managed registration"
        );
        Ok(Self {
            host: state.host.clone(),
            scope: state.scope.clone(),
            run_dir: state.run_dir.clone(),
            config: state.config.clone(),
            registration: state.registration.clone(),
            anchor: state.anchor.clone(),
            generation: state.generation,
            supervisor,
            selection: state.selection.clone(),
            digest: state.selected_digest.clone(),
            child: state.child.clone().context("no admitted daemon")?,
        })
    }

    fn same_owner(&self, state: &Enrollment) -> bool {
        self.same_scope(state)
            && capture_process_start_time(self.supervisor.0) == Some(self.supervisor.1)
    }

    fn same_scope(&self, state: &Enrollment) -> bool {
        state.running
            && state.enabled
            && !state.exhausted
            && state.generation == self.generation
            && state.registration == self.registration
            && state.anchor == self.anchor
            && state.host == self.host
            && state.scope == self.scope
            && state.run_dir == self.run_dir
            && state.config == self.config
    }

    fn matches(&self, state: &Enrollment) -> bool {
        self.same_child(state) && state.supervisor == Some(self.supervisor)
    }

    fn same_child(&self, state: &Enrollment) -> bool {
        self.same_owner(state) && self.same_image_and_child(state)
    }

    fn same_image_and_child(&self, state: &Enrollment) -> bool {
        state.child.as_ref() == Some(&self.child)
            && state.permit.is_none()
            && state.selection == self.selection
            && state.selected_digest == self.digest
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    id: String,
    opened: u64,
    target: SelectionToken,
    digest: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "snake_case", deny_unknown_fields)]
enum Step {
    Planned,
    Drained,
    Committed,
    Launching { permit: Permit },
    Admitted { permit: Permit, child: Child },
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Link {
    from: Peer,
    plan: Plan,
    step: Step,
}

impl Link {
    pub(super) fn plan(
        state: &Enrollment,
        id: &str,
        target: &SelectionToken,
        digest: &str,
    ) -> Result<Self> {
        Ok(Self {
            from: Peer::current(state)?,
            plan: Plan {
                id: id.to_owned(),
                opened: Permit::ticks(),
                target: target.clone(),
                digest: digest.to_owned(),
            },
            step: Step::Planned,
        })
    }

    fn within_window(&self, now: u64) -> bool {
        now.checked_sub(self.plan.opened)
            .is_some_and(|age| age < WINDOW_MS)
    }

    fn valid(&self, state: &Enrollment, now: u64) -> bool {
        self.within_window(now) && self.matches_state(state, now)
    }

    fn matches_state(&self, state: &Enrollment, now: u64) -> bool {
        let plan = &self.plan;
        if now < plan.opened
            || plan.id.is_empty()
            || plan.target.trusted_root != self.from.selection.trusted_root
            || plan.target.root_identity != self.from.selection.root_identity
            || plan.target.tag == self.from.selection.tag
        {
            return false;
        }
        if matches!(self.step, Step::Planned | Step::Drained) {
            return self.from.matches(state)
                && state.pending.as_ref().is_some_and(|p| {
                    p.matches(
                        &plan.id,
                        self.from.generation,
                        &self.from.digest,
                        &plan.target,
                        &plan.digest,
                    )
                });
        }
        if !self.from.same_owner(state)
            || state.pending.is_some()
            || state.selection != plan.target
            || state.selected_digest != plan.digest
            || !state
                .last_switch
                .as_ref()
                .is_some_and(|outcome| outcome.committed_to(&plan.id, &plan.target.tag))
        {
            return false;
        }
        match &self.step {
            Step::Committed => {
                state.permit.is_none() && state.child.is_none() && state.supervisor.is_none()
            }
            Step::Launching { permit } => {
                state.permit.as_ref() == Some(permit)
                    && state.child.is_none()
                    && state.supervisor.is_none()
                    && !permit.nonce.is_empty()
                    && now < permit.expires
            }
            Step::Admitted { permit, child } => {
                state.permit.is_none()
                    && state.child.as_ref() == Some(child)
                    && state
                        .supervisor
                        .is_none_or(|owner| owner == self.from.supervisor)
                    && !permit.nonce.is_empty()
                    && permit.expires > plan.opened
                    && child.instance != self.from.child.instance
                    && (child.pid, child.started) != (self.from.child.pid, self.from.child.started)
                    && capture_process_start_time(child.pid) == Some(child.started)
            }
            _ => false,
        }
    }
}

// Only the requester that received the authenticated ACK and waited on the
// exact process handle may advance this step. Recovery cannot infer it.
pub(super) fn confirm_drain(state: &mut Enrollment, id: &str) -> Result<()> {
    confirm_drain_at(state, id, Permit::ticks())
}

fn confirm_drain_at(state: &mut Enrollment, id: &str, now: u64) -> Result<()> {
    let mut link = state.succession.take().context("missing planned drain")?;
    ensure!(
        link.plan.id == id && matches!(link.step, Step::Planned) && link.matches_state(state, now),
        "stale or superseded managed drain"
    );
    if link.within_window(now) {
        link.step = Step::Drained;
        state.succession = Some(link);
    }
    Ok(())
}

pub(super) fn settled(state: &Enrollment, committed: bool) -> Option<Link> {
    let mut link = state.succession.clone()?;
    if !committed
        || !matches!(link.step, Step::Drained)
        || link.from.supervisor.0 != std::process::id()
        || !link.valid(state, Permit::ticks())
    {
        return None;
    }
    link.step = Step::Committed;
    Some(link)
}

pub(super) fn launching(state: &Enrollment, permit: &Permit) -> Option<Link> {
    let mut link = state.succession.clone()?;
    if !matches!(link.step, Step::Committed)
        || link.from.supervisor.0 != std::process::id()
        || !link.valid(state, Permit::ticks())
    {
        return None;
    }
    link.step = Step::Launching {
        permit: permit.clone(),
    };
    Some(link)
}

pub(super) fn admitted(state: &Enrollment, child: &Child) -> Option<Link> {
    let mut link = state.succession.clone()?;
    if !link.valid(state, Permit::ticks()) {
        return None;
    }
    let Step::Launching { permit } = link.step else {
        return None;
    };
    link.step = Step::Admitted {
        permit,
        child: child.clone(),
    };
    Some(link)
}

/// A recipient's in-memory pin, never reconstructed from a completed switch.
/// Do not expose the enrollment or permit to callers.
pub struct Pin {
    peer: Peer,
    observed: Option<Plan>,
    retry_from: Option<u64>,
    attendance_only: bool,
}

pub(crate) fn verify_guard_supervisor(supervisor: (u32, u64)) -> Result<()> {
    if capture_process_start_time(supervisor.0) != Some(supervisor.1) {
        return Err(
            super::refusal("guard_supervisor_lost", "original supervisor unavailable").into(),
        );
    }
    Ok(())
}

/// Guard admission is observational, including when the installation is absent.
/// `DaemonPaths::current` would create directories and repair their ACLs.
pub(crate) fn guard_paths() -> Result<DaemonPaths> {
    let singleton = daemon::SingletonKey::from_parts(
        daemon::platform::current_user_identity()?,
        std::fs::canonicalize(crate::config::telex_home()?)?,
        crate::daemon_ipc::PROTOCOL_MAJOR,
    );
    let run = crate::platform_fs::open_owner_private_dir(&daemon::resolved_runtime_dir()?)?;
    Ok(DaemonPaths::for_key(singleton, run))
}

/// Supplemental, lock-free check for a caller that independently validates
/// the drain. Neither a completed operation nor a drained child qualifies.
pub(crate) fn verify_guard_operation(
    paths: &DaemonPaths,
    instance: &str,
    operation: &str,
) -> Result<()> {
    let state = read(paths)?;
    let link = state
        .succession
        .as_ref()
        .context("no planned daemon switch")?;
    ensure!(
        matches!(link.step, Step::Planned)
            && link.from.child.instance == instance
            && link.plan.id == operation
            && link.valid(&state, Permit::ticks())
            && capture_process_start_time(link.from.child.pid) == Some(link.from.child.started),
        "not the live predecessor's planned switch"
    );
    Ok(())
}

// Consumed by the separately gated guard integration.
#[allow(dead_code)]
pub enum Probe {
    Current(DaemonClient),
    Pending,
    Successor(Box<Pin>, DaemonClient),
}

#[derive(Debug)]
pub enum VerifyError {
    Retry(anyhow::Error),
    Ended(anyhow::Error),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Retry(error) | Self::Ended(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for VerifyError {}

impl VerifyError {
    pub(crate) fn transport_unanswered(source: &std::io::Error) -> bool {
        matches!(
            source.kind(),
            ErrorKind::WouldBlock
                | ErrorKind::TimedOut
                | ErrorKind::Interrupted
                | ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::NotConnected
                | ErrorKind::ConnectionRefused
                | ErrorKind::UnexpectedEof
        )
    }

    pub(crate) fn unanswered(error: &anyhow::Error) -> bool {
        match error.downcast_ref::<DaemonError>() {
            Some(DaemonError::Io { source, .. }) => Self::transport_unanswered(source),
            Some(
                DaemonError::Timeout(_)
                | DaemonError::PeerCapabilityPending(_)
                | DaemonError::Managed {
                    reason: "activation_unconfirmed",
                    ..
                },
            ) => true,
            Some(_) => false,
            None => {
                matches!(
                    error.downcast_ref::<DaemonBootstrapFailure>(),
                    Some(DaemonBootstrapFailure::SelectionUnstable)
                ) || error.is::<tokio::time::error::Elapsed>()
            }
        }
    }
}

impl From<anyhow::Error> for VerifyError {
    fn from(error: anyhow::Error) -> Self {
        if Self::unanswered(&error) {
            Self::Retry(error)
        } else {
            Self::Ended(error)
        }
    }
}

// The recipient integration is separate from the journal contract.
#[allow(dead_code)]
impl Pin {
    fn new(state: &Enrollment) -> Result<Self> {
        Ok(Self {
            peer: Peer::current(state)?,
            observed: None,
            retry_from: None,
            attendance_only: false,
        })
    }

    pub async fn capture(instance: &str, store_key: &str) -> Result<Self, VerifyError> {
        let paths = DaemonPaths::current().map_err(anyhow::Error::from)?;
        let state = read(&paths).map_err(anyhow::Error::from)?;
        let pin = Self::new(&state)?;
        if pin.instance() != instance {
            return Err(VerifyError::Ended(anyhow::anyhow!(
                "different admitted daemon"
            )));
        }
        if state.registration.is_some() {
            service::verify_recovery_task(&paths, &state)?;
        }
        pin.connect(store_key).await?;
        Ok(pin)
    }

    /// This path may forgo succession, never authentication of the admitted
    /// child. A degraded pin cannot be upgraded or used to follow a link.
    pub(crate) async fn capture_guard(instance: &str, store_key: &str) -> Result<Self> {
        let paths = guard_paths()?;
        let state = read(&paths)?;
        let peer = Peer::for_child(&state, state.supervisor.context("no recorded supervisor")?)?;
        ensure!(peer.child.instance == instance, "different admitted daemon");
        let mut pin = Self {
            peer,
            observed: None,
            retry_from: None,
            attendance_only: false,
        };
        if service::live_supervisor(&state).is_none() {
            pin.attendance_only("supervisor unavailable");
        }
        if let Err(error) = pin.connect_current(store_key).await {
            pin.recover_supervisor_loss(error)?;
            pin.connect_current(store_key).await?;
        }
        Ok(pin)
    }

    pub(crate) fn attendance_only(&mut self, reason: &str) {
        if !self.attendance_only {
            self.attendance_only = true;
            eprintln!("Managed switch ineligible: {reason}; verifying only the original daemon");
        }
    }

    pub(crate) fn eligible(&self) -> bool {
        !self.attendance_only
    }

    pub(crate) fn guard_supervisor(&self) -> (u32, u64) {
        self.peer.supervisor
    }

    /// A guard may lose its supervisor between observing enrollment and
    /// finishing I/O. Re-read only for this typed failure, never for a lost
    /// child, ambiguous identity, or failure during planned succession.
    pub(crate) fn recover_supervisor_loss(&mut self, error: anyhow::Error) -> Result<()> {
        if self.attendance_only
            || self.observed.is_some()
            || !matches!(
                error.downcast_ref::<DaemonError>(),
                Some(DaemonError::Managed {
                    reason: "guard_supervisor_lost",
                    ..
                })
            )
        {
            return Err(error);
        }
        let state = read(&guard_paths()?)?;
        self.degrade_on_same_child(&state)
    }

    fn degrade_on_same_child(&mut self, state: &Enrollment) -> Result<()> {
        ensure!(
            state.pending.is_none()
                && self.peer.same_scope(state)
                && self.peer.same_image_and_child(state)
                && capture_process_start_time(self.peer.child.pid) == Some(self.peer.child.started)
                && service::live_supervisor(state) != Some(self.peer.supervisor),
            "cannot isolate supervisor loss from a change of authority"
        );
        self.attendance_only("supervisor lost or replaced");
        Ok(())
    }

    pub(crate) async fn recheck_guard(&mut self) -> Result<()> {
        let paths = guard_paths()?;
        let state = read(&paths)?;
        if let Err(error) = self.check_current(&state) {
            self.recover_supervisor_loss(error)?;
        }
        if state.registration.is_some() && !service::guard_task_ready(&paths, &state)? {
            self.attendance_only("recovery task disabled or temporarily unavailable");
        }
        if let Err(error) = self.recheck_attendance().await {
            self.recover_supervisor_loss(error)?;
            self.recheck_attendance().await?;
        }
        Ok(())
    }

    pub(crate) async fn recheck_attendance(&self) -> Result<()> {
        self.recheck_with(None, false).await
    }

    pub fn instance(&self) -> &str {
        &self.peer.child.instance
    }

    pub(crate) fn observed_operation(&self) -> Option<&str> {
        self.observed.as_ref().map(|plan| plan.id.as_str())
    }

    /// A selector wait can cross the publication of a plan. Re-sample only
    /// the link on a cancelled or retryable poll; this never confirms a peer.
    pub(crate) fn observe_pending(&mut self) -> Result<bool> {
        if self.attendance_only {
            return Ok(false);
        }
        let state = read(&guard_paths()?)?;
        if state.pending.is_none() {
            return Ok(false);
        }
        self.check_window(Permit::ticks())?;
        self.observed = Some(self.link(&state)?.plan.clone());
        Ok(true)
    }

    /// Authenticate only this pinned image and process, even if the caller
    /// itself is an older image. Use `probe` for each ordinary poll; this
    /// supplemental connection does not advance or reset observation state.
    pub async fn connect(&self, store_key: &str) -> Result<DaemonClient, VerifyError> {
        self.connect_current(store_key).await.map_err(Into::into)
    }

    async fn admit_current(&self, paths: &DaemonPaths) -> Result<SelectorAdmission> {
        let selector =
            SelectorAdmission::shared_async(self.peer.selection.trusted_root.clone()).await?;
        let state = read(paths)?;
        self.check_current(&state)?;
        if state.registration.is_some() {
            service::verify_index(paths, &state)?;
        }
        service::verify_selection(&state)?;
        Ok(selector)
    }

    /// A Current connection does not retain admission. A planned drain can
    /// clear members on another pipe before this caller sends its first RPC.
    pub(crate) async fn admit_member_check(
        &self,
        paths: &DaemonPaths,
    ) -> Result<SelectorAdmission, VerifyError> {
        self.admit_current(paths).await.map_err(Into::into)
    }

    async fn connect_current(&self, store_key: &str) -> Result<DaemonClient> {
        let paths = DaemonPaths::current()?;
        let _selector = self.admit_current(&paths).await?;
        let client = tokio::time::timeout(daemon::READINESS_TIMEOUT, self.authenticate(store_key))
            .await
            .context("pinned daemon handshake timed out")??;
        let _lock = transition(&paths)?;
        self.check_current(&read(&paths)?)?;
        Ok(client)
    }

    async fn authenticate(&self, store_key: &str) -> Result<DaemonClient> {
        let child = &self.peer.child;
        let connect = || async {
            let (client, cap) =
                daemon::connect_selected_peer(store_key, &self.peer.selection).await?;
            ensure!(
                cap.instance_id == child.instance
                    && daemon::cap_required_peer_identity(&cap)? == (child.pid, child.started),
                "pinned capability changed"
            );
            Ok::<_, anyhow::Error>((client, cap.admin_cap))
        };
        let (mut probe, proof) = connect().await?;
        let response = probe
            .request(&Request::Status {
                store_key: None,
                detail: false,
                proof: Some(proof.clone()),
            })
            .await?;
        ensure!(
            matches!(response, Response::StatusReport { status } if status.instance_id == child.instance),
            "pinned daemon did not authenticate"
        );
        // The daemon serves one request per pipe. Bind the unused connection
        // independently to the same OS process, image, instance and proof.
        let (client, current) = connect().await?;
        ensure!(current == proof, "pinned capability changed");
        Ok(client)
    }

    fn check_current(&self, state: &Enrollment) -> Result<()> {
        let child = &self.peer.child;
        if self.attendance_only {
            ensure!(
                state.pending.is_none()
                    && self.peer.same_scope(state)
                    && self.peer.same_image_and_child(state)
                    && capture_process_start_time(child.pid) == Some(child.started),
                "attendance-only daemon withdrawn or superseded"
            );
            return Ok(());
        }
        // Settlement clears pending before the first launch. A poll that
        // waited on selector admission may have missed the entire drain.
        if state
            .succession
            .as_ref()
            .is_some_and(|link| link.from == self.peer)
        {
            self.link(state)?;
            self.check_window(Permit::ticks())?;
            return Err(DaemonError::Timeout("planned switch in progress".into()).into());
        }
        ensure!(
            state.pending.is_none()
                && self.peer.same_scope(state)
                && self.peer.same_image_and_child(state)
                && capture_process_start_time(child.pid) == Some(child.started),
            "managed peer withdrawn or superseded"
        );
        if let Some(plan) = &self.observed {
            ensure!(
                state
                    .last_switch
                    .as_ref()
                    .is_some_and(|s| s.aborted_on(&plan.id, &self.peer.selection.tag)),
                "managed operation superseded"
            );
        }
        verify_guard_supervisor(self.peer.supervisor)?;
        if state.supervisor.is_none() {
            self.check_window(Permit::ticks())?;
            return Err(DaemonError::Timeout("awaiting supervisor confirmation".into()).into());
        }
        if state.supervisor != Some(self.peer.supervisor) {
            return Err(
                super::refusal("guard_supervisor_lost", "managed supervisor replaced").into(),
            );
        }
        Ok(())
    }

    fn link<'a>(&self, state: &'a Enrollment) -> Result<&'a Link> {
        ensure!(
            !self.attendance_only,
            "guard is not eligible for succession"
        );
        let link = state
            .succession
            .as_ref()
            .context("no direct managed succession")?;
        ensure!(
            link.from == self.peer
                && self.observed.as_ref().is_none_or(|plan| plan == &link.plan)
                && link.valid(state, Permit::ticks()),
            "stale or superseded managed succession"
        );
        Ok(link)
    }

    fn check_window(&self, now: u64) -> Result<()> {
        for opened in [self.retry_from, self.observed.as_ref().map(|p| p.opened)]
            .into_iter()
            .flatten()
        {
            ensure!(
                now.checked_sub(opened).is_some_and(|age| age < WINDOW_MS),
                "managed succession window expired"
            );
        }
        Ok(())
    }

    /// Use for every poll, including after Retry or cancellation. Pending and
    /// Retry mean no verified coverage. Only a freshly authenticated Current
    /// clears an earlier retry clock; a switch never extends either window.
    pub async fn probe(&mut self, store_key: &str) -> Result<Probe, VerifyError> {
        self.retry_from.get_or_insert_with(Permit::ticks);
        let result = self.observe(store_key).await;
        if matches!(result, Ok(Probe::Current(_))) {
            self.observed = None;
            self.retry_from = None;
        } else {
            self.check_window(Permit::ticks())?;
        }
        result.map_err(Into::into)
    }

    async fn observe(&mut self, store_key: &str) -> Result<Probe> {
        if self.attendance_only {
            return self.connect_current(store_key).await.map(Probe::Current);
        }
        let paths = DaemonPaths::current()?;
        // A snapshot can suspend, never authorize. Do not compete with drain,
        // settlement or supervisor reconfirmation while recipients are waiting.
        // Both successful paths re-read under transition.lock after I/O.
        let state = read(&paths)?;
        if state.pending.is_none() && self.peer.same_image_and_child(&state) {
            self.check_current(&state)?;
            return self.connect_current(store_key).await.map(Probe::Current);
        }
        self.check_window(Permit::ticks())?;
        let link = self.link(&state)?;
        self.observed = Some(link.plan.clone());
        if !matches!(link.step, Step::Admitted { .. }) || state.supervisor.is_none() {
            return Ok(Probe::Pending);
        }
        let next = Self::new(&state)?;
        let client = next.connect_current(store_key).await?;
        next.recheck_with(Some(self), true).await?;
        Ok(Probe::Successor(Box::new(next), client))
    }

    /// Recheck after asynchronous binding/lease checks, before replacing a
    /// pin. The old operation window never applies to ordinary later polls.
    pub async fn recheck_successor(&self, next: &Self) -> Result<(), VerifyError> {
        self.check_window(Permit::ticks())?;
        let result = next.recheck_with(Some(self), true).await;
        self.check_window(Permit::ticks())?;
        result.map_err(Into::into)
    }

    pub async fn recheck(&self) -> Result<(), VerifyError> {
        self.recheck_with(None, true).await.map_err(Into::into)
    }

    async fn recheck_with(&self, predecessor: Option<&Self>, strict_task: bool) -> Result<()> {
        let paths = DaemonPaths::current()?;
        let _selector =
            SelectorAdmission::shared_async(self.peer.selection.trusted_root.clone()).await?;
        let state = read(&paths)?;
        if let Some(previous) = predecessor {
            previous.link(&state)?;
        }
        self.check_current(&state)?;
        if state.registration.is_some() && strict_task {
            service::verify_recovery_task(&paths, &state)?;
        } else if state.registration.is_some() {
            service::verify_index(&paths, &state)?;
        }
        service::verify_selection(&state)?;
        let _lock = transition(&paths)?;
        let state = read(&paths)?;
        self.check_current(&state)?;
        if let Some(previous) = predecessor {
            previous.check_window(Permit::ticks())?;
            ensure!(
                previous.observed.is_some()
                    && matches!(previous.link(&state)?.step, Step::Admitted { .. }),
                "no confirmed direct successor"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn planned() -> Enrollment {
        let mut record = super::super::journal_fixture();
        let pid = std::process::id();
        record["supervisor"] = json!([pid, capture_process_start_time(pid).unwrap()]);
        record["child"] = json!({"pid":1,"started":2,"instance":"old"});
        record["running"] = json!(true);
        record["enabled"] = json!(true);
        record["exhausted"] = json!(false);
        let mut pending = record["pending"].take();
        pending["repair_required"] = json!(false);
        pending["offline_rescue"] = json!(false);
        let target = serde_json::from_value(pending["target"].clone()).unwrap();
        let mut state: Enrollment = serde_json::from_value(record).unwrap();
        state.succession = Some(Link::plan(&state, "op", &target, "after").unwrap());
        state.pending = Some(serde_json::from_value(pending).unwrap());
        state
    }

    #[test]
    fn guard_supervisor_race_degrades_only_an_unchanged_live_child() {
        let mut state = planned();
        let plan = state.succession.take().unwrap().plan;
        state.pending = None;
        let (pid, started) = state.supervisor.unwrap();
        let child = state.child.as_mut().unwrap();
        child.pid = pid;
        child.started = started;
        let mut pin = Pin::new(&state).unwrap();
        pin.check_current(&state).unwrap();
        // Supervisor changed after the initial read. Stop and identity
        // conflicts in the second snapshot cannot be excused by that race.
        state.supervisor = Some((pid, started + 1));
        let error = pin.check_current(&state).unwrap_err();
        assert!(matches!(
            error.downcast_ref::<DaemonError>(),
            Some(DaemonError::Managed {
                reason: "guard_supervisor_lost",
                ..
            })
        ));
        pin.observed = Some(plan);
        assert!(pin.recover_supervisor_loss(error).is_err());
        pin.observed = None;
        assert!(pin
            .recover_supervisor_loss(DaemonError::Unauthorized("wrong peer".into()).into())
            .is_err());
        for invalidate in [
            (|s: &mut Enrollment| s.running = false) as fn(&mut Enrollment),
            |s| s.enabled = false,
            |s| s.generation += 1,
            |s| s.child.as_mut().unwrap().instance.push_str("-changed"),
            |s| s.child.as_mut().unwrap().started += 1,
            |s| s.selected_digest.push_str("-changed"),
        ] {
            let mut changed =
                serde_json::from_value(serde_json::to_value(&state).unwrap()).unwrap();
            invalidate(&mut changed);
            assert!(pin.degrade_on_same_child(&changed).is_err());
            assert!(pin.eligible());
        }
        pin.degrade_on_same_child(&state).unwrap();
        assert!(!pin.eligible());
        pin.check_current(&state).unwrap();
        state.child.as_mut().unwrap().instance.push_str("-later");
        assert!(pin.check_current(&state).is_err());
    }

    #[test]
    fn reconfirmation_gap_requires_the_same_live_predecessor_and_unexpired_retry() {
        let mut state = planned();
        let link = state.succession.take().unwrap();
        state.pending = None;
        let pid = std::process::id();
        let child = state.child.as_mut().unwrap();
        child.pid = pid;
        child.started = capture_process_start_time(pid).unwrap();
        let mut pin = Pin::new(&state).unwrap();
        pin.observed = Some(link.plan);
        state.last_switch = Some(
            serde_json::from_value(json!({
                "id":"op","selected":"old","committed":false
            }))
            .unwrap(),
        );
        state.supervisor = None;
        let classify = |pin: &Pin, state: &Enrollment| {
            VerifyError::from(pin.check_current(state).unwrap_err())
        };
        assert!(matches!(classify(&pin, &state), VerifyError::Retry(_)));
        state.child.as_mut().unwrap().instance.push_str("-other");
        assert!(matches!(classify(&pin, &state), VerifyError::Ended(_)));
        state.child = Some(pin.peer.child.clone());
        pin.retry_from = Some(Permit::ticks().wrapping_sub(WINDOW_MS));
        assert!(matches!(classify(&pin, &state), VerifyError::Ended(_)));
        state.supervisor = Some(pin.peer.supervisor);
        pin.check_current(&state).unwrap();
    }

    #[test]
    fn retry_never_outlives_the_earlier_of_first_failure_and_plan_acceptance() {
        let link = planned().succession.unwrap();
        let mut pin = Pin {
            peer: link.from,
            observed: Some(link.plan),
            retry_from: Some(100),
            attendance_only: false,
        };
        pin.observed.as_mut().unwrap().opened = 200;
        assert!(pin.check_window(100 + WINDOW_MS - 1).is_ok());
        assert!(pin.check_window(100 + WINDOW_MS).is_err());
        pin.observed.as_mut().unwrap().opened = 50;
        assert!(pin.check_window(50 + WINDOW_MS).is_err());
        assert!(pin.check_window(49).is_err());
    }

    #[test]
    fn drain_expiry_retires_continuity_but_only_for_the_exact_operation() {
        let mut state = planned();
        let deadline = state.succession.as_ref().unwrap().plan.opened + WINDOW_MS;
        confirm_drain_at(&mut state, "op", deadline).unwrap();
        assert!(state.succession.is_none() && state.pending.is_some());
        let mut changed = planned();
        changed.generation += 1;
        let expired = changed.succession.as_ref().unwrap().plan.opened + WINDOW_MS;
        assert!(confirm_drain_at(&mut changed, "op", expired).is_err());
    }

    #[test]
    fn rollback_needs_a_fresh_plan_and_the_exact_admitted_predecessor() {
        let mut state = planned();
        state.child.as_mut().unwrap().instance.push_str("-late");
        assert!(confirm_drain(&mut state, "op").is_err());
        let mut state = planned();
        confirm_drain(&mut state, "op").unwrap();
        let mut rollback = serde_json::to_value(state).unwrap();
        rollback["pending"]["id"] = json!("back");
        let mut rollback = serde_json::from_value(rollback).unwrap();
        assert!(settled(&rollback, true).is_none());
        assert!(confirm_drain(&mut rollback, "back").is_err());
    }

    #[test]
    fn settlement_requires_the_matching_drain_on_the_committed_side() {
        let mut state = planned();
        assert!(settled(&state, true).is_none());
        assert!(confirm_drain(&mut planned(), "another").is_err());
        confirm_drain(&mut state, "op").unwrap();
        assert!(settled(&state, false).is_none());
        let link = settled(&state, true).unwrap();
        let record = serde_json::to_value(&state).unwrap();
        for (path, changed) in [
            ("/generation", json!(8)),
            ("/scope", json!("elsewhere")),
            ("/registration", json!("new-entry")),
            ("/child/instance", json!("another")),
            ("/selected_digest", json!("changed")),
            ("/pending/id", json!("another")),
            ("/pending/target/file_identity/low", json!(42)),
            ("/pending/after_digest", json!("changed")),
            ("/pending/repair_required", json!(true)),
            ("/running", json!(false)),
            ("/enabled", json!(false)),
        ] {
            let mut altered = record.clone();
            *altered.pointer_mut(path).unwrap() = changed;
            let altered = serde_json::from_value(altered).unwrap();
            assert!(settled(&altered, true).is_none(), "{path}");
        }
        let drained = state.succession.as_ref().unwrap();
        assert!(!drained.valid(&state, link.plan.opened + WINDOW_MS));
        assert!(!drained.valid(&state, link.plan.opened.saturating_sub(1)));
    }

    #[test]
    fn failed_or_replaced_first_permit_cannot_authorize_a_retry() {
        let mut state = planned();
        confirm_drain(&mut state, "op").unwrap();
        let link = settled(&state, true).unwrap();
        state.selection = link.plan.target.clone();
        state.selected_digest = link.plan.digest.clone();
        state.succession = Some(link);
        state.pending = None;
        state.supervisor = None;
        state.child = None;
        state.last_switch = Some(
            serde_json::from_value(json!({
                "id":"op","selected":"new","committed":true
            }))
            .unwrap(),
        );
        let permit = Permit {
            nonce: "first".into(),
            expires: Permit::ticks() + 5_000,
        };
        state.succession = Some(launching(&state, &permit).unwrap());
        state.permit = Some(permit.clone());
        let pid = std::process::id();
        let child = Child {
            pid,
            started: capture_process_start_time(pid).unwrap(),
            instance: "new".into(),
        };
        assert!(admitted(&state, &child).is_some());
        let link = state.succession.as_ref().unwrap();
        assert!(!link.valid(&state, permit.expires));
        state.permit = None;
        let retry = Permit {
            nonce: "retry".into(),
            ..permit
        };
        assert!(launching(&state, &retry).is_none());
        state.permit = Some(retry);
        assert!(admitted(&state, &child).is_none());
    }
}
