//! A v2 installation grants on-demand startup, not service supervision. Only
//! explicitly enrolled registries require a ticket from the native owner.
use super::{active, read, save, service, transition, Child, Enrollment, Permit};
use crate::commands::watcher_handoff;
use crate::daemon::{random_token, DaemonPaths, CRASHLOOP_MAX, CRASHLOOP_WINDOW};
use crate::daemon_bootstrap::{self as bootstrap, same_path};
use crate::session_watch::{process_exited_with_start_time, ProcessExitWatch};
use crate::watcher_installation::Installation;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const WATCHER_PERMIT: &str = "TELEX_MANAGED_WATCHER_LAUNCH";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::daemon) struct Role {
    pub(super) path: PathBuf,
    registry: PathBuf,
    pub(super) fingerprint: String,
    pub(super) desired: bool,
    pub(super) starts: usize,
    pub(super) child: Option<Child>,
    pub(super) permit: Option<Permit>,
    pub(super) ready: bool,
}

impl Role {
    pub(in crate::daemon) async fn enroll(path: PathBuf, root: &Path, tag: &str) -> Result<Self> {
        ensure!(path.is_absolute(), "absolute Watcher record path required");
        let installation = Installation::read(Some(&path))?;
        let record = &installation.record;
        ensure!(
            same_path(root, &record.install_root)
                && record.managed.is_some()
                && record.follows_bundle(tag)?,
            "only a bundled managed Watcher for this selection can be enrolled"
        );
        installation.preflight()?;
        let observed = watcher_handoff::state(&installation).await?;
        ensure!(
            observed.runtime_id.is_none() && observed.summary.in_flight == 0,
            "stop the exact Watcher before enrollment"
        );
        Ok(Self {
            path,
            registry: record.watcher_registry.clone(),
            fingerprint: installation.fingerprint,
            desired: true,
            starts: 0,
            child: None,
            permit: None,
            ready: false,
        })
    }

    fn live(&self) -> bool {
        self.child
            .as_ref()
            .is_some_and(|child| !process_exited_with_start_time(child.pid, child.started))
    }

    pub(super) fn confirmed(&self) -> bool {
        self.ready
            && self.child.as_ref().is_some_and(|child| {
                crate::session_watch::capture_process_start_time(child.pid) == Some(child.started)
            })
    }

    pub(super) fn stopped(&self) -> bool {
        self.permit.as_ref().is_none_or(|p| p.check().is_err()) && !self.live()
    }

    pub(super) fn status(&self) -> Value {
        json!({
            "desired": self.desired,
            "charged_starts": self.starts,
            "restart_exhausted": self.starts >= CRASHLOOP_MAX && self.stopped(),
            "runtime_id": self.child.as_ref().filter(|_| self.live()).map(|c| &c.instance),
            "startup_confirmed": self.confirmed(),
        })
    }

    pub(super) fn installation(&self) -> std::result::Result<Installation, &'static str> {
        let installation = Installation::enrolled(&self.path, &self.fingerprint)?;
        if !self.matches(&installation) {
            return Err("record");
        }
        Ok(installation)
    }

    fn verified_program(
        &self,
        pin: &bootstrap::SelectionToken,
    ) -> Result<(Installation, bootstrap::ManagedExecutableWitness)> {
        let program = pin
            .trusted_root
            .join("versions")
            .join(&pin.tag)
            .join(crate::bundle::WATCHER_DIRECTORY)
            .join(crate::bundle::watcher_name());
        // Windows denies replacement. Darwin retains a descriptor to
        // the original inode and checks the selected path under admission.
        let witness = bootstrap::open_managed_witness(&program)?;
        let installation = self
            .installation()
            .map_err(|part| anyhow::anyhow!("unverified Watcher {part}"))?;
        ensure!(
            same_path(&program, &installation.record.watcher_executable),
            "Watcher program is not the selected bundle member"
        );
        #[cfg(target_os = "macos")]
        ensure!(
            bootstrap::file_identity(&program)? == witness.identity,
            "Watcher image changed"
        );
        Ok((installation, witness))
    }

    fn matches(&self, installation: &Installation) -> bool {
        self.fingerprint == installation.fingerprint
            && same_path(&self.path, &installation.path)
            && same_path(&self.registry, &installation.record.watcher_registry)
    }
}

fn role_mut(state: &mut Enrollment) -> Result<&mut Role> {
    state.watcher.as_mut().context("no Watcher enrolled")
}

/// A runtime carries only its own revocable authorization. A replacement
/// cannot inherit it and a stale shutdown cannot withdraw the replacement.
pub struct WatcherGrant {
    paths: DaemonPaths,
    generation: u64,
    runtime: String,
}

impl WatcherGrant {
    fn scope(registry: &Path, root: Option<&Path>) -> Result<Option<DaemonPaths>> {
        let home = crate::config::telex_home()?;
        let dir = home.join("managed-runtime");
        if std::fs::symlink_metadata(dir).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
            if let Some(root) = root {
                ensure!(
                    !service::reserved_home(root, &home, crate::daemon_ipc::PROTOCOL_MAJOR)?,
                    "Watcher service scope is missing"
                );
            }
            return Ok(None);
        }
        let paths = DaemonPaths::current()?;
        if !super::enrolled(&paths)? {
            if let Some(root) = root {
                ensure!(
                    !service::reserved_home(
                        root,
                        &paths.singleton.config_root,
                        paths.singleton.protocol_major
                    )?,
                    "Watcher service scope is missing"
                );
            }
            return Ok(None);
        }
        let Some(role) = super::read_record(&paths)?.watcher else {
            return Ok(None);
        };
        #[cfg(target_os = "macos")]
        if registry.try_exists()? && role.registry.try_exists()? {
            // Hard links have distinct canonical names on APFS.
            if bootstrap::file_identity(registry)? == bootstrap::file_identity(&role.registry)? {
                return Ok(Some(paths));
            }
        }
        if same_path(registry, &role.registry)
            || (registry.try_exists()?
                && role.registry.try_exists()?
                && registry.canonicalize()? == role.registry.canonicalize()?)
        {
            Ok(Some(paths))
        } else {
            Ok(None)
        }
    }

    /// Before process creation, not just before the child opens the registry.
    pub fn check_launch(installation: &Installation) -> Result<()> {
        let token = std::env::var_os(WATCHER_PERMIT);
        let Some(paths) = Self::scope(
            &installation.record.watcher_registry,
            Some(&installation.record.install_root),
        )?
        else {
            ensure!(token.is_none(), "Watcher enrollment disappeared");
            return Ok(());
        };
        let state = read(&paths)?;
        active(&state, state.generation)?;
        let role = state.watcher.context("Watcher enrollment disappeared")?;
        if !role.desired {
            return Err(super::refusal("watcher_stopped", "Watcher permission withdrawn").into());
        }
        if role.starts >= CRASHLOOP_MAX && role.stopped() {
            return Err(
                super::refusal("watcher_exhausted", "Watcher restart budget exhausted").into(),
            );
        }
        let permit = role.permit.as_ref().ok_or_else(|| {
            super::refusal(
                "watcher_owner_required",
                "Watcher startup belongs to the service",
            )
        })?;
        permit.check()?;
        if !role.matches(installation)
            || role.live()
            || token.as_deref() != Some(permit.nonce.as_ref())
        {
            return Err(super::refusal("watcher_owner_required", "Watcher launch denied").into());
        }
        Ok(())
    }

    pub fn admit(
        registry: &Path,
        root: Option<&Path>,
        installation: Option<&Installation>,
        runtime: &str,
    ) -> Result<Option<Self>> {
        let token = std::env::var_os(WATCHER_PERMIT);
        if token.is_some() {
            std::env::remove_var(WATCHER_PERMIT);
        }
        let Some(paths) = Self::scope(registry, root)? else {
            ensure!(token.is_none(), "Watcher enrollment disappeared");
            return Ok(None);
        };
        let _lock = transition(&paths)?;
        let mut state = read(&paths)?;
        let generation = state.generation;
        active(&state, generation)?;
        let role = role_mut(&mut state)?;
        let permit = role
            .permit
            .take()
            .context("Watcher startup belongs to the service")?;
        permit.check()?;
        ensure!(
            token.as_deref() == Some(permit.nonce.as_ref())
                && role.desired
                && !role.live()
                && installation.is_some_and(|i| role.matches(i)),
            "withdrawn or conflicting Watcher startup"
        );
        let pid = std::process::id();
        role.child = Some(Child {
            pid,
            started: crate::session_watch::capture_process_start_time(pid)
                .context("unverified Watcher identity")?,
            instance: runtime.to_owned(),
        });
        save(&paths, &state)?;
        Ok(Some(Self {
            paths,
            generation,
            runtime: runtime.to_owned(),
        }))
    }

    pub fn authorized(&self) -> Result<bool> {
        let state = read(&self.paths)?;
        Ok(state.generation == self.generation
            && state.running
            && state.watcher.as_ref().is_some_and(|r| {
                r.desired && r.child.as_ref().is_some_and(|c| c.instance == self.runtime)
            }))
    }

    pub fn withdraw(&self) -> Result<()> {
        let _lock = transition(&self.paths)?;
        let mut state = read(&self.paths)?;
        if state.generation == self.generation {
            let role = role_mut(&mut state)?;
            if role
                .child
                .as_ref()
                .is_some_and(|c| c.instance == self.runtime)
            {
                role.desired = false;
                role.permit = None;
                save(&self.paths, &state)?;
            }
        }
        Ok(())
    }

    pub fn verify_handoff(&self) -> Result<()> {
        let state = read(&self.paths)?;
        ensure!(
            state.running
                && state.generation == self.generation
                && state
                    .pending
                    .as_ref()
                    .is_some_and(|p| p.permits_drain(self.generation))
                && state
                    .watcher
                    .as_ref()
                    .is_some_and(|r| r.desired
                        && r.child.as_ref().is_some_and(|c| c.instance == self.runtime)),
            "no authorized Watcher handoff in this generation"
        );
        Ok(())
    }
}

pub(super) fn request(paths: &DaemonPaths, generation: u64, desired: bool) -> Result<()> {
    let _lock = transition(paths)?;
    let mut state = read(paths)?;
    ensure!(state.generation == generation, "service request superseded");
    if desired {
        active(&state, generation)?;
    }
    let role = role_mut(&mut state)?;
    if desired {
        ensure!(role.stopped(), "previous Watcher exit unconfirmed");
        role.starts = 0;
    }
    role.desired = desired;
    role.permit = None;
    role.ready = false;
    save(paths, &state)?;
    Ok(())
}

pub(crate) async fn wait(paths: &DaemonPaths, desired: bool, deadline: Instant) -> Result<()> {
    loop {
        let state = read(paths)?;
        let Some(role) = state.watcher else {
            return Ok(());
        };
        if desired {
            ensure!(state.running && role.desired, "Watcher startup withdrawn");
            if role.confirmed() {
                return Ok(());
            }
            ensure!(
                role.starts < CRASHLOOP_MAX || !role.stopped(),
                "Watcher restart budget exhausted"
            );
        } else if role.stopped() {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "Watcher transition unconfirmed; inspect service status"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

async fn reconcile(paths: &DaemonPaths, generation: u64, id: Option<&str>) -> Result<()> {
    let state = read(paths)?;
    active(&state, generation)?;
    let role = state.watcher.context("Watcher enrollment missing")?;
    if !role.desired {
        return Ok(());
    }
    if let Some(child) = role.child.as_ref().filter(|_| role.live()) {
        if role.ready && role.starts == 0 {
            return Ok(());
        }
        let watch = ProcessExitWatch::open(child.pid, child.started).map_err(anyhow::Error::msg)?;
        let (installation, _witness) = role.verified_program(&state.selection)?;
        let observed = watcher_handoff::state(&installation).await?;
        ensure!(
            observed.runtime_id.as_deref() == Some(&child.instance),
            "unexpected Watcher owner"
        );
        confirm(paths, generation, &child.instance)?;
        tokio::time::sleep(CRASHLOOP_WINDOW).await;
        let _lock = transition(paths)?;
        let mut current = read(paths)?;
        active(&current, generation)?;
        let current_role = role_mut(&mut current)?;
        if current_role.desired
            && current_role
                .child
                .as_ref()
                .is_some_and(|c| c.instance == child.instance)
            && !watch
                .wait_until(Instant::now())
                .map_err(anyhow::Error::msg)?
        {
            current_role.starts = 0;
            save(paths, &current)?;
        }
        return Ok(());
    }
    ensure!(
        role.starts < CRASHLOOP_MAX,
        "Watcher restart budget exhausted"
    );
    if let Some(id) = id {
        service::verify_activation(paths, id)?;
    } else {
        ensure!(
            cfg!(all(debug_assertions, feature = "sqlite")),
            "no registered entry"
        );
    }
    let (installation, _witness) = role.verified_program(&state.selection)?;
    installation.preflight()?;
    let nonce = random_token("watcher")?;
    {
        let _lock = transition(paths)?;
        let mut current = read(paths)?;
        active(&current, generation)?;
        let current_role = role_mut(&mut current)?;
        ensure!(
            current_role.desired
                && !current_role.live()
                && current_role.matches(&installation)
                && current_role.starts < CRASHLOOP_MAX,
            "Watcher startup superseded"
        );
        current_role.starts += 1;
        current_role.ready = false;
        current_role.permit = Some(Permit {
            nonce: nonce.clone(),
            expires: Permit::ticks() + 55_000,
        });
        save(paths, &current)?;
    }
    let outcome = watcher_handoff::ensure_enrolled(&installation, &nonce).await;
    {
        let _lock = transition(paths)?;
        let mut current = read(paths)?;
        let role = role_mut(&mut current)?;
        if role.permit.as_ref().is_some_and(|p| p.nonce == nonce) {
            role.permit = None;
            save(paths, &current)?;
        }
    }
    confirm(paths, generation, &outcome?)
}

fn confirm(paths: &DaemonPaths, generation: u64, runtime: &str) -> Result<()> {
    let _lock = transition(paths)?;
    let mut state = read(paths)?;
    active(&state, generation)?;
    let role = role_mut(&mut state)?;
    ensure!(
        role.desired && role.child.as_ref().is_some_and(|c| c.instance == runtime) && role.live(),
        "Watcher did not authenticate the admitted runtime"
    );
    role.ready = true;
    save(paths, &state)?;
    Ok(())
}

pub(super) async fn maintain(
    paths: &DaemonPaths,
    generation: u64,
    id: Option<&str>,
) -> std::convert::Infallible {
    loop {
        if let Err(error) = reconcile(paths, generation, id).await {
            eprintln!("managed Watcher not confirmed: {error}");
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}
