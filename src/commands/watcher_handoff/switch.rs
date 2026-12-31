//! A handoff never copies the database. Only the selector and installation
//! record change; the selector decides which side an interrupted switch uses.

use super::{capture, preflight, state, Reply};
use crate::watcher_installation::{HandoffState, HandoffTarget, Installation};
use crate::{daemon_bootstrap, install, platform_fs};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::process::Command;
use tokio::time::{sleep, timeout};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Pending {
    version: u32,
    from: String,
    to: String,
    before: String,
    after: String,
    manifest_hash: String,
    registry_id: String,
    revision: u64,
    runtime_id: Option<String>,
}

impl Pending {
    fn check_revision(&self, observed: &HandoffState, require_quiet: bool) -> Result<()> {
        // Staging a send does not advance the registry revision.
        if require_quiet {
            check_quiet_registry(observed)?;
        }
        ensure!(
            observed.summary.registry_id == self.registry_id
                && observed.summary.registry_revision == self.revision,
            "registry identity or revision changed during Watcher handoff"
        );
        Ok(())
    }
}

pub(crate) struct Switch {
    installation: Installation,
    pending: Pending,
    _guard: platform_fs::OwnerPrivateAdvisoryLock,
    require_quiet: bool,
}

pub(crate) struct Reservation {
    installation: Installation,
    plan: Option<super::Plan>,
    from: String,
    to: String,
    guard: platform_fs::OwnerPrivateAdvisoryLock,
    // Portable handoffs can drain work. Offline and enrolled switches bind
    // an exact owner (including no owner) and require a quiet registry.
    expected_owner: Option<Option<String>>,
}

impl Reservation {
    #[cfg(windows)]
    pub(crate) fn require_idle(&mut self) {
        self.expected_owner = Some(None);
    }

    #[cfg(windows)]
    pub(crate) fn bind_enrolled(
        &mut self,
        fingerprint: &str,
        owner: Option<String>,
    ) -> Result<String> {
        ensure!(
            self.installation.fingerprint == fingerprint,
            "enrolled Watcher record changed"
        );
        self.expected_owner = Some(owner);
        Ok(platform_fs::sha256_hex(&replacement(
            &self.installation,
            &self.to,
        )?))
    }

    /// Check compatibility and unresolved sends before a live plan suspends
    /// guards. Stop rechecks this exact owner, revision, manifest and record.
    #[cfg(windows)]
    pub(crate) async fn preflight_enrolled(&mut self) -> Result<()> {
        let plan = preflight(&self.installation, &self.to).await?;
        check_quiet_registry(&plan.state)?;
        ensure!(
            self.expected_owner.as_ref() == Some(&plan.state.runtime_id),
            "Watcher is not the admitted owner"
        );
        self.plan = Some(plan);
        Ok(())
    }

    /// Sender reconciliation, completion of in-flight sends and detach all
    /// need shared InstalledCurrent admission. Do not hold their writer lock
    /// while waiting for those operations. The per-record writer stays held.
    pub(crate) async fn quiesce(
        self,
        layout: &install::InstallLayout,
        exclusive: daemon_bootstrap::SelectorAdmission,
        predecessor: Option<&daemon_bootstrap::SelectionToken>,
        timeout_ms: u64,
    ) -> Result<(daemon_bootstrap::SelectorAdmission, Switch)> {
        let predecessor = predecessor.context("managed handoff needs a selected predecessor")?;
        let manifest = install::read_manifest(layout, &self.to)?;
        let expected_hash = platform_fs::sha256_hex(&serde_json::to_vec(&manifest)?);
        let target = layout.versions_dir.join(&self.to).join(install::exe_name());
        let identity = daemon_bootstrap::file_identity(&target)
            .map_err(|_| anyhow::anyhow!("cannot bind candidate executable"))?;
        let verify = || -> Result<()> {
            let selected = daemon_bootstrap::resolve_installed_current(&layout.root)
                .map_err(|_| anyhow::anyhow!("cannot revalidate selected predecessor"))?;
            let current = daemon_bootstrap::file_identity(&target)
                .map_err(|_| anyhow::anyhow!("cannot revalidate candidate executable"))?;
            ensure!(
                &selected == predecessor && current == identity,
                "selector or candidate changed across Watcher admission"
            );
            Ok(())
        };
        drop(exclusive);
        let shared = daemon_bootstrap::SelectorAdmission::shared_async(layout.root.clone())
            .await
            .map_err(|_| anyhow::anyhow!("cannot acquire shared Watcher preflight admission"))?;
        verify()?;
        let plan = match self.plan {
            Some(plan) => plan,
            None => preflight(&self.installation, &self.to).await?,
        };
        if let Some(owner) = &self.expected_owner {
            ensure!(
                &plan.state.runtime_id == owner,
                "Watcher is not the admitted owner; offline switches require a stopped Watcher"
            );
            check_quiet_registry(&plan.state)?;
        }
        ensure!(
            expected_hash == plan.manifest_hash,
            "candidate changed before Watcher preflight"
        );
        let candidate = replacement(&self.installation, &self.to)?;
        let pending = Pending {
            version: 1,
            from: self.from,
            to: self.to,
            before: self.installation.fingerprint.clone(),
            after: platform_fs::sha256_hex(&candidate),
            manifest_hash: plan.manifest_hash,
            registry_id: plan.state.summary.registry_id,
            revision: plan.state.summary.registry_revision,
            runtime_id: plan.state.runtime_id,
        };
        let switch = Switch {
            installation: self.installation,
            pending,
            _guard: self.guard,
            require_quiet: self.expected_owner.is_some(),
        };
        switch.stop(timeout_ms).await?;
        drop(shared);
        let exclusive = daemon_bootstrap::SelectorAdmission::exclusive_async(layout.root.clone())
            .await
            .map_err(|_| anyhow::anyhow!("cannot reacquire selector writer after Watcher stop"))?;
        verify()?;
        daemon_bootstrap::validate_installed_target_for_switch(layout, &switch.pending.to)
            .map_err(|_| anyhow::anyhow!("candidate failed exclusive switch admission"))?;
        switch
            .confirm_selection_target(layout, &switch.pending.to)
            .await?;
        Ok((exclusive, switch))
    }
}

fn check_quiet_registry(state: &HandoffState) -> Result<()> {
    ensure!(
        state.summary.pending == 0 && state.summary.in_flight == 0,
        "Watcher switch requires no pending sends (including removed watches) or in-flight attempts"
    );
    Ok(())
}

#[test]
fn recheck_rejects_new_work_even_at_the_admitted_revision() {
    let mut state = HandoffState {
        installation: "before".into(),
        runtime_id: None,
        summary: crate::watcher_installation::RegistrySummary {
            registry_id: "original".into(),
            registry_revision: 1,
            active: 0,
            paused: 0,
            pending: 0,
            in_flight: 0,
            profiles: Default::default(),
            requires_shared_observations: false,
        },
    };
    let pending = Pending {
        version: 1,
        from: "old".into(),
        to: "new".into(),
        before: state.installation.clone(),
        after: "after".into(),
        manifest_hash: "manifest".into(),
        registry_id: state.summary.registry_id.clone(),
        revision: state.summary.registry_revision,
        runtime_id: None,
    };
    pending.check_revision(&state, true).unwrap();
    state.summary.pending = 1;
    assert!(pending.check_revision(&state, true).is_err());
    pending.check_revision(&state, false).unwrap();
    state.summary.pending = 0;
    state.summary.in_flight = 1;
    assert!(pending.check_revision(&state, true).is_err());
}

fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}

fn selected_tag(layout: &install::InstallLayout) -> Result<String> {
    install::current_binary(layout)?
        .and_then(|binary| install::active_tag_from_exe(&binary))
        .context("missing current Telex selection")
}

fn bound_record(path: &Path, layout: &install::InstallLayout) -> Result<bool> {
    if !platform_fs::path_present(path)? {
        return Ok(false);
    }
    let (record, _) = Installation::record_at(path).map_err(|_| {
        anyhow::anyhow!("cannot determine whether this Watcher record belongs to the target root; verify its ownership and contents before switching Telex")
    })?;
    if record.managed.is_none() {
        return Ok(false);
    }
    if daemon_bootstrap::same_path(&record.install_root, &layout.root) {
        return Ok(true);
    }
    match record.install_root.canonicalize() {
        Ok(root) => Ok(root == layout.root.canonicalize()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => {
            Err(e).context("cannot determine whether the Watcher install root aliases the target")
        }
    }
}

fn replacement(installation: &Installation, tag: &str) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec_pretty(&installation.record.for_bundle(tag)?)?;
    ensure!(
        bytes.len() <= 65536,
        "successor record exceeds the installation limit"
    );
    Ok(bytes)
}

fn client(installation: &Installation) -> Command {
    let mut command = Command::new(&installation.record.watcher_executable);
    command
        .arg("--json")
        .arg("--registry")
        .arg(&installation.record.watcher_registry)
        .arg("--install-root")
        .arg(&installation.record.install_root);
    command
}

impl Switch {
    pub(crate) fn check_pending(
        layout: &install::InstallLayout,
        explicit: Option<&Path>,
    ) -> Result<()> {
        let path = Installation::path(explicit)?;
        if explicit.is_some() {
            ensure!(path.is_absolute(), "absolute Watcher record path required");
        }
        ensure!(
            !platform_fs::path_present(&sibling(&path, ".handoff"))?
                || (explicit.is_none()
                    && platform_fs::path_present(&path)?
                    && !bound_record(&path, layout)?),
            "interrupted Watcher switch; run telex watcher recover with the same record"
        );
        Ok(())
    }

    fn bound_path(
        layout: &install::InstallLayout,
        explicit: Option<&Path>,
    ) -> Result<Option<PathBuf>> {
        Self::check_pending(layout, explicit)?;
        let path = Installation::path(explicit)?;
        let default = Installation::path(None)?;
        if explicit.is_some() && !daemon_bootstrap::same_path(&path, &default) {
            ensure!(!bound_record(&default, layout)?, "two managed records share this install root; reconfigure separate roots before switching");
        }
        if !bound_record(&path, layout)? {
            ensure!(
                explicit.is_none(),
                "--watcher-record must name a managed installation for this root"
            );
            return Ok(None);
        }
        Ok(Some(path))
    }

    #[cfg(windows)]
    pub(crate) fn recheck_enrolled(
        layout: &install::InstallLayout,
        expected: Option<(&Path, &str)>,
    ) -> Result<()> {
        let path = Self::bound_path(layout, expected.map(|(p, _)| p))?;
        match (expected, path) {
            (None, None) => Ok(()),
            (Some((_, digest)), Some(path)) if Installation::record_at(&path)?.1 == digest => {
                Ok(())
            }
            _ => bail!("enrolled Watcher changed during preflight"),
        }
    }

    /// Portable callers hold exclusive selector admission. A managed writer
    /// reserves under shared admission and rechecks the binding under exclusion.
    pub(crate) fn reserve(
        layout: &install::InstallLayout,
        tag: &str,
        explicit: Option<&Path>,
        skip_drain: bool,
    ) -> Result<Option<Reservation>> {
        let Some(path) = Self::bound_path(layout, explicit)? else {
            return Ok(None);
        };
        let from = selected_tag(layout)?;
        if from == tag {
            return Ok(None);
        }
        ensure!(
            !skip_drain,
            "cannot skip drain for a managed Watcher switch; use --no-switch to stage only"
        );
        let installation = Installation::read(Some(&path))
            .context("verify the managed installation before switching")?;
        ensure!(installation.record.follows_bundle(&from)?,
            "Watcher is pinned or retained separately; stage with --no-switch or explicitly reconfigure before switching");
        let guard =
            platform_fs::try_acquire_owner_private_advisory_lock(&sibling(&path, ".switch.lock"))
                .context("another Watcher switch is in progress or its lock is unavailable")?;
        Ok(Some(Reservation {
            installation,
            plan: None,
            from,
            to: tag.into(),
            guard,
            expected_owner: None,
        }))
    }

    fn marker(&self) -> PathBuf {
        sibling(&self.installation.path, ".handoff")
    }

    fn verify_target(&self, layout: &install::InstallLayout) -> Result<()> {
        let manifest = install::read_manifest(layout, &self.pending.to)?;
        ensure!(
            platform_fs::sha256_hex(&serde_json::to_vec(&manifest)?) == self.pending.manifest_hash,
            "candidate manifest changed after preflight"
        );
        Ok(())
    }

    pub(crate) async fn confirm_selection_target(
        &self,
        layout: &install::InstallLayout,
        tag: &str,
    ) -> Result<()> {
        self.verify_target(layout)?;
        ensure!(
            selected_tag(layout)? == self.pending.from
                && tag == self.pending.to
                && Installation::read(Some(&self.installation.path))?.fingerprint
                    == self.pending.before
                && platform_fs::sha256_hex(&replacement(&self.installation, tag)?)
                    == self.pending.after,
            "Watcher selector, record or target changed during drain"
        );
        let observed = state(&self.installation).await?;
        self.check_revision(&observed)?;
        ensure!(
            observed.runtime_id.is_none() && observed.summary.in_flight == 0,
            "Watcher resumed before selector switch"
        );
        Ok(())
    }

    fn check_revision(&self, observed: &HandoffState) -> Result<()> {
        self.pending.check_revision(observed, self.require_quiet)
    }

    async fn stop(&self, timeout_ms: u64) -> Result<()> {
        let observed = state(&self.installation).await?;
        self.check_revision(&observed)?;
        ensure!(
            observed.runtime_id == self.pending.runtime_id,
            "Watcher owner changed after preflight"
        );
        self.verify_target(&install::layout_for_root(
            &self.installation.record.install_root,
        ))?;
        ensure!(
            Installation::read(Some(&self.installation.path))?.fingerprint == self.pending.before
                && platform_fs::sha256_hex(&replacement(&self.installation, &self.pending.to)?)
                    == self.pending.after,
            "Watcher record or candidate changed after preflight"
        );
        ensure!(
            !platform_fs::path_present(&self.marker())?,
            "pending Watcher handoff"
        );
        platform_fs::replace_owner_only_file_atomic(
            &self.marker(),
            &serde_json::to_vec(&self.pending)?,
        )?;
        timeout(Duration::from_secs(60), self.stop_and_confirm(timeout_ms))
            .await
            .context("Watcher drain and release deadline expired; stop unconfirmed")?
    }

    async fn stop_and_confirm(&self, timeout_ms: u64) -> Result<()> {
        if let Some(runtime_id) = &self.pending.runtime_id {
            let target = HandoffTarget {
                installation: self.pending.before.clone(),
                registry_id: self.pending.registry_id.clone(),
                runtime_id: runtime_id.clone(),
                registry_revision: self.pending.revision,
                build_id: self.installation.record.telex_build_id.clone(),
            };
            let budget = Duration::from_millis(timeout_ms.clamp(1, 60_000));
            timeout(budget, self.drain(&target))
                .await
                .context("Watcher drain deadline expired; stop unconfirmed")??;
        }
        self.confirm_stopped().await
    }

    async fn drain(&self, target: &HandoffTarget) -> Result<()> {
        let argument = serde_json::to_string(target)?;
        loop {
            let reply: Reply<Value> = capture(
                client(&self.installation).arg("handoff").arg(&argument),
                Duration::from_secs(55),
            )
            .await
            .context("Watcher stop unconfirmed")?;
            ensure!(
                reply.schema_version == 1 && reply.command == "handoff" && reply.ok,
                "unexpected handoff response"
            );
            match reply.result.r#type.as_str() {
                "stopping" if reply.result.value["stopping"] == true => return Ok(()),
                "draining"
                    if reply.result.value["inFlight"]
                        .as_u64()
                        .is_some_and(|n| n > 0) =>
                {
                    sleep(Duration::from_millis(150)).await
                }
                _ => bail!("Watcher stop unconfirmed"),
            }
        }
    }

    async fn confirm_stopped(&self) -> Result<()> {
        // An acknowledged stop precedes final detach and release of the OS
        // lock. Only a successful offline read proves these have completed.
        timeout(Duration::from_secs(55), async {
            loop {
                if let Ok(observed) = state(&self.installation).await {
                    self.check_revision(&observed)?;
                    ensure!(
                        observed.runtime_id.is_none() && observed.summary.in_flight == 0,
                        "unexpected owner or unfinished attempts after Watcher drain"
                    );
                    return Ok(());
                }
                sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .context("could not verify the stopped Watcher registry")?
    }

    /// Under the selector lock, publish the new pins only if the selected
    /// target and both record fingerprints still agree with preflight.
    pub(in crate::commands) fn publish(&self) -> Result<()> {
        let layout = install::layout_for_root(&self.installation.record.install_root);
        self.verify_target(&layout)?;
        ensure!(
            selected_tag(&layout)? == self.pending.to,
            "unexpected Telex selection"
        );
        let current = Installation::for_inspection(Some(&self.installation.path))?;
        ensure!(
            current.fingerprint == self.pending.before,
            "installation record changed"
        );
        let bytes = replacement(&current, &self.pending.to)?;
        ensure!(
            platform_fs::sha256_hex(&bytes) == self.pending.after,
            "successor bundle changed"
        );
        platform_fs::replace_owner_only_file_atomic(&current.path, &bytes)?;
        Ok(())
    }

    /// Called only after releasing selector admission: `ensure` and its
    /// detached child each acquire their own shared selector guards.
    pub(in crate::commands) async fn finish(self) -> Result<Value> {
        let current = Installation::read(Some(&self.installation.path))?;
        let layout = install::layout_for_root(&current.record.install_root);
        let selected = selected_tag(&layout)?;
        if selected == self.pending.to {
            self.verify_target(&layout)?;
        }
        ensure!(
            (selected == self.pending.to && current.fingerprint == self.pending.after)
                || (selected == self.pending.from && current.fingerprint == self.pending.before),
            "selected installation no longer matches handoff evidence"
        );
        if self.pending.runtime_id.is_some() {
            let reply: Reply<Value> = capture(
                client(&current)
                    .arg("ensure")
                    .arg("--record")
                    .arg(&current.path),
                Duration::from_secs(90),
            )
            .await
            .context("Watcher startup unconfirmed")?;
            ensure!(
                reply.schema_version == 1
                    && reply.command == "ensure"
                    && reply.ok
                    && reply.result.r#type == "ensure",
                "unexpected Watcher startup reply"
            );
        }
        let observed = state(&current).await?;
        ensure!(
            observed.summary.registry_id == self.pending.registry_id
                && observed.summary.registry_revision >= self.pending.revision,
            "Watcher successor did not verify on the original registry"
        );
        // An idle installation needs no restart, but another client can
        // legitimately ensure/register after selector admission is released.
        // state() has verified that owner's build and installation binding.
        if let Some(previous) = &self.pending.runtime_id {
            let owner = observed
                .runtime_id
                .as_ref()
                .context("Watcher did not restart")?;
            ensure!(
                selected != self.pending.to || owner != previous,
                "old Watcher still owns the registry"
            );
        }
        std::fs::remove_file(self.marker())
            .context("verified Watcher but could not clear handoff evidence")?;
        Ok(
            json!({"version":1,"selected":selected,"previousRuntimeId":self.pending.runtime_id,
            "runtimeId":observed.runtime_id,"registryId":observed.summary.registry_id,
            "registryRevision":observed.summary.registry_revision,"verified":true}),
        )
    }
}

/// Explicit recovery follows the existing selector. It never changes the
/// selector, sends another stop, or rolls data back to an older snapshot.
pub(in crate::commands) async fn recover(path: &Path) -> Result<Value> {
    let installation = Installation::for_inspection(Some(path))?;
    let root = installation.record.install_root.clone();
    #[cfg(windows)]
    crate::daemon::managed::service::reject_managed_switch(&root)?;
    let admission = daemon_bootstrap::SelectorAdmission::exclusive_async(root.clone())
        .await
        .map_err(|_| anyhow::anyhow!("selector admission unavailable"))?;
    let guard =
        platform_fs::try_acquire_owner_private_advisory_lock(&sibling(path, ".switch.lock"))?;
    let pending: Pending = serde_json::from_slice(&platform_fs::read_owner_only_file(
        &sibling(path, ".handoff"),
        16384,
    )?)?;
    ensure!(
        pending.version == 1
            && installation
                .record
                .managed
                .as_ref()
                .is_some_and(|b| b.registry_id == pending.registry_id),
        "unrecognized Watcher handoff evidence"
    );
    let switch = Switch {
        installation,
        pending,
        _guard: guard,
        require_quiet: false,
    };
    let selected = selected_tag(&install::layout_for_root(root))?;
    if selected == switch.pending.to && switch.installation.fingerprint == switch.pending.before {
        switch.publish()?;
    }
    drop(admission);
    switch.finish().await
}

/// The old program cannot even be probed during offline rescue. Exclude any
/// other opener of the bound registry and derive new pins from the approved
/// bundle without executing either side.
#[cfg(windows)]
pub(crate) struct OfflinePins {
    _guard: platform_fs::OwnerPrivateAdvisoryLock,
    _registry: std::fs::File,
    path: PathBuf,
    original: String,
    bytes: Vec<u8>,
}

#[cfg(windows)]
impl OfflinePins {
    pub(crate) fn reserve(
        layout: &install::InstallLayout,
        path: &Path,
        expected: &str,
        target: &str,
        resumed: Option<&str>,
    ) -> Result<Self> {
        use std::os::windows::fs::OpenOptionsExt;
        let guard =
            platform_fs::try_acquire_owner_private_advisory_lock(&sibling(path, ".switch.lock"))?;
        Switch::check_pending(layout, Some(path))?;
        let default = Installation::path(None)?;
        ensure!(
            daemon_bootstrap::same_path(path, &default) || !bound_record(&default, layout)?,
            "another Watcher record shares this installation"
        );
        let (record, original) = Installation::record_and_tool(path)?;
        ensure!(
            original == expected || resumed == Some(original.as_str()),
            "Watcher record changed"
        );
        ensure!(
            daemon_bootstrap::same_path(&record.install_root, &layout.root),
            "unexpected Watcher installation"
        );
        let binding = record.managed.as_ref().context("not a managed registry")?;
        ensure!(
            binding.pin_watcher != Some(true),
            "separately pinned Watcher"
        );
        daemon_bootstrap::validate_exact_executable_authority(&record.watcher_registry)?;
        let registry = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&record.watcher_registry)
            .context("Watcher registry not exclusively available")?;
        ensure!(
            crate::watcher_installation::registry_file_identity(&registry)?
                == binding.file_identity,
            "Watcher registry identity changed"
        );
        let bytes = serde_json::to_vec_pretty(&record.for_bundle(target)?)?;
        ensure!(
            bytes.len() <= 65536,
            "successor record exceeds the installation limit"
        );
        Ok(Self {
            _guard: guard,
            _registry: registry,
            path: path.to_owned(),
            original,
            bytes,
        })
    }

    pub(crate) fn digest(&self) -> String {
        platform_fs::sha256_hex(&self.bytes)
    }

    pub(crate) fn publish(&self) -> Result<()> {
        ensure!(
            Installation::record_and_tool(&self.path)?.1 == self.original,
            "Watcher record changed"
        );
        platform_fs::replace_owner_only_file_atomic(&self.path, &self.bytes)?;
        Ok(())
    }
}

/// Under exclusive selector admission, settle pins only. The elected owner,
/// not the switching client, is responsible for proving runtime readiness.
#[cfg(windows)]
pub(crate) fn settle_enrolled(
    path: &Path,
    from: &str,
    to: &str,
    before: &str,
    after: &str,
    selected: &str,
) -> Result<()> {
    let guard =
        platform_fs::try_acquire_owner_private_advisory_lock(&sibling(path, ".switch.lock"))?;
    let marker = sibling(path, ".handoff");
    let installation = Installation::for_inspection(Some(path))?;
    let expected = if selected == to { after } else { before };
    if !platform_fs::path_present(&marker)? {
        ensure!(
            installation.fingerprint == expected,
            "missing Watcher handoff evidence"
        );
        installation.record.check_selection()?;
        return Ok(());
    }
    let pending: Pending =
        serde_json::from_slice(&platform_fs::read_owner_only_file(&marker, 16384)?)?;
    ensure!(
        pending.version == 1
            && pending.from == from
            && pending.to == to
            && pending.before == before
            && pending.after == after
            && installation
                .record
                .managed
                .as_ref()
                .is_some_and(|r| r.registry_id == pending.registry_id),
        "Watcher evidence differs from accepted handoff"
    );
    let switch = Switch {
        installation,
        pending,
        _guard: guard,
        require_quiet: true,
    };
    if selected == to && switch.installation.fingerprint == before {
        switch.publish()?;
    }
    ensure!(
        Installation::read(Some(path))?.fingerprint == expected,
        "Watcher record did not converge"
    );
    std::fs::remove_file(marker)?;
    Ok(())
}
