//! Evidence for one planned change of daemon. The enrollment is the only
//! journal. Each step is saved with the state it describes under transition.lock.
use super::{active, read, service, transition, Child, Enrollment, Permit, SelectionToken};
use crate::daemon::{self, DaemonClient, DaemonPaths};
use crate::daemon_bootstrap::SelectorAdmission;
use crate::daemon_ipc::{Request, Response};
use crate::session_watch::capture_process_start_time;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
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
            supervisor: service::live_supervisor(state).context("no live managed supervisor")?,
            selection: state.selection.clone(),
            digest: state.selected_digest.clone(),
            child: state.child.clone().context("no admitted daemon")?,
        })
    }

    fn same_owner(&self, state: &Enrollment) -> bool {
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
            && capture_process_start_time(self.supervisor.0) == Some(self.supervisor.1)
    }

    fn matches(&self, state: &Enrollment) -> bool {
        self.same_owner(state)
            && state.supervisor == Some(self.supervisor)
            && state.child.as_ref() == Some(&self.child)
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

    fn valid(&self, state: &Enrollment, now: u64) -> bool {
        let plan = &self.plan;
        if !now
            .checked_sub(plan.opened)
            .is_some_and(|age| age < WINDOW_MS)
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
    let mut link = state.succession.take().context("missing planned drain")?;
    ensure!(
        link.plan.id == id
            && matches!(link.step, Step::Planned)
            && link.valid(state, Permit::ticks()),
        "stale or superseded managed drain"
    );
    link.step = Step::Drained;
    state.succession = Some(link);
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
}

// The recipient integration is separate from the journal contract.
#[allow(dead_code)]
impl Pin {
    pub async fn capture(instance: &str, store_key: &str) -> Result<Self> {
        let paths = DaemonPaths::current()?;
        let state = read(&paths)?;
        let peer = Peer::current(&state)?;
        ensure!(peer.child.instance == instance, "different admitted daemon");
        if state.registration.is_some() {
            service::verify_recovery_task(&paths, &state)?;
        }
        let pin = Self {
            peer,
            observed: None,
        };
        pin.connect(store_key).await?;
        Ok(pin)
    }

    pub fn instance(&self) -> &str {
        &self.peer.child.instance
    }

    /// Authenticate only this pinned image and process, even if the caller
    /// itself is an older image. Never request demand or acquire a lease.
    pub async fn connect(&self, store_key: &str) -> Result<DaemonClient> {
        let paths = DaemonPaths::current()?;
        let _selector =
            SelectorAdmission::shared_async(self.peer.selection.trusted_root.clone()).await?;
        let state = read(&paths)?;
        self.check_current(&state)?;
        if state.registration.is_some() {
            service::verify_index(&paths, &state)?;
        }
        service::verify_selection(&state)?;
        let client = tokio::time::timeout(daemon::READINESS_TIMEOUT, async {
            let mut client = daemon::connect_existing_with_selection(store_key, &self.peer.selection).await?;
            let cap = daemon::read_cap_file(&paths.cap_path)?;
            let child = &self.peer.child;
            ensure!(
                cap.instance_id == child.instance
                    && daemon::cap_required_peer_identity(&cap)? == (child.pid, child.started),
                "pinned capability changed"
            );
            let response = client.request(&Request::Status {
                store_key: None, detail: false, proof: Some(cap.admin_cap),
            }).await?;
            ensure!(matches!(response, Response::StatusReport { status } if status.instance_id == child.instance),
                "pinned daemon did not authenticate");
            Ok::<_, anyhow::Error>(client)
        }).await.context("pinned daemon handshake timed out")??;
        let _lock = transition(&paths)?;
        self.check_current(&read(&paths)?)?;
        Ok(client)
    }

    fn check_current(&self, state: &Enrollment) -> Result<()> {
        let child = &self.peer.child;
        ensure!(
            state.pending.is_none()
                && self.peer.matches(state)
                && capture_process_start_time(child.pid) == Some(child.started),
            "managed peer withdrawn or superseded"
        );
        Ok(())
    }

    fn link<'a>(&self, state: &'a Enrollment) -> Result<&'a Link> {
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

    /// None means suspended, not covered. An error ends this attempt. Each
    /// recipient may independently see the same operation, even after launch.
    pub async fn successor(&mut self, store_key: &str) -> Result<Option<(Self, DaemonClient)>> {
        let paths = DaemonPaths::current()?;
        let state = {
            let _lock = transition(&paths)?;
            read(&paths)?
        };
        let link = self.link(&state)?;
        self.observed = Some(link.plan.clone());
        if !matches!(link.step, Step::Admitted { .. }) || state.supervisor.is_none() {
            return Ok(None);
        }
        let next = Self {
            peer: Peer::current(&state)?,
            observed: None,
        };
        let client = next.connect(store_key).await?;
        self.recheck_successor(&next).await?;
        Ok(Some((next, client)))
    }

    /// Recheck after asynchronous binding/lease checks, before replacing a
    /// pin. The old operation window never applies to ordinary later polls.
    pub async fn recheck_successor(&self, next: &Self) -> Result<()> {
        next.recheck_with(Some(self)).await
    }

    pub async fn recheck(&self) -> Result<()> {
        self.recheck_with(None).await
    }

    async fn recheck_with(&self, predecessor: Option<&Self>) -> Result<()> {
        let paths = DaemonPaths::current()?;
        let _selector =
            SelectorAdmission::shared_async(self.peer.selection.trusted_root.clone()).await?;
        let state = read(&paths)?;
        self.check_current(&state)?;
        if state.registration.is_some() {
            service::verify_recovery_task(&paths, &state)?;
        }
        service::verify_selection(&state)?;
        let _lock = transition(&paths)?;
        let state = read(&paths)?;
        self.check_current(&state)?;
        if let Some(previous) = predecessor {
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
