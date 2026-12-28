//! A request owns a short selector transaction, never the successor. The
//! elected supervisor recovers the committed side without executing a helper
//! from the candidate to decide which version won.
use super::{active, fs, read, save, service, succession, transition, Child, Enrollment};
use crate::commands::watcher_handoff::switch::{self, Switch};
use crate::daemon::{self, DaemonPaths};
use crate::daemon_bootstrap::{self as bootstrap, SelectionToken, SelectorAdmission};
use crate::daemon_ipc::{Request, Response};
use crate::{bundle, install, session_watch};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::Path;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Intent {
    Upgrade,
    Previous,
    ExplicitRollback,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Pending {
    id: String,
    generation: u64,
    target: SelectionToken,
    before_digest: String,
    after_digest: String,
    watcher_after: Option<String>,
    pub(super) repair_required: bool,
    pub(super) offline_rescue: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Outcome {
    id: String,
    selected: String,
    committed: bool,
}

impl Pending {
    pub(super) fn matches(
        &self,
        id: &str,
        generation: u64,
        before_digest: &str,
        target: &SelectionToken,
        after_digest: &str,
    ) -> bool {
        self.permits_drain(generation)
            && !self.offline_rescue
            && self.id == id
            && self.before_digest == before_digest
            && self.target == *target
            && self.after_digest == after_digest
    }

    pub(super) fn permits_drain(&self, generation: u64) -> bool {
        !self.repair_required && self.generation == generation
    }

    pub(super) fn reason(&self) -> &'static str {
        if self.repair_required {
            "repair_required"
        } else {
            "switch_pending"
        }
    }

    pub(super) fn status(&self) -> Value {
        json!({"id":self.id,"target":self.target.tag,"generation":self.generation,
            "reason":self.reason(), "offline_rescue":self.offline_rescue})
    }
}

impl Outcome {
    pub(super) fn committed_to(&self, id: &str, tag: &str) -> bool {
        self.committed && self.id == id && self.selected == tag
    }

    pub(super) fn aborted_on(&self, id: &str, tag: &str) -> bool {
        !self.committed && self.id == id && self.selected == tag
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    version: u32,
    managed_runtime: u32,
    journal: String,
    tag: String,
    archive_sha256: String,
    manifest_sha256: String,
}

fn verify_bundle(pin: &SelectionToken, digest: &str) -> Result<()> {
    let layout = install::layout_for_root(&pin.trusted_root);
    let directory = layout.versions_dir.join(&pin.tag);
    ensure!(
        bootstrap::managed_target(&layout, &pin.tag)? == *pin
            && bundle::file_sha256(&directory.join("manifest.json"))? == digest,
        "managed version or manifest changed"
    );
    let manifest = install::read_manifest(&layout, &pin.tag)?;
    install::validate_manifest_for_current(&manifest)?;
    manifest
        .bundle
        .context("managed switch requires a complete bundle")?
        .verify(&directory, &pin.build_id, true)
}

fn release_digest(paths: &DaemonPaths, state: &Enrollment, pin: &SelectionToken) -> Result<String> {
    if let Some(initial) = service::check_handoff_entry(paths, state, pin)? {
        return Ok(initial);
    }
    let directory = pin.trusted_root.join("versions").join(&pin.tag);
    let bytes = fs::read_owner_only_file(&directory.join("managed-release.json"), 4096)
        .context("no trusted managed release receipt for this version")?;
    let receipt: Receipt =
        serde_json::from_slice(&bytes).context("incompatible managed release receipt")?;
    ensure!(
        receipt.version == 1
            && receipt.managed_runtime == super::CONTRACT_VERSION
            && receipt.journal == super::JOURNAL
            && receipt.tag == pin.tag
            && receipt.archive_sha256.len() == 64
            && receipt
                .archive_sha256
                .bytes()
                .all(|b| b.is_ascii_hexdigit()),
        "invalid managed release receipt"
    );
    Ok(receipt.manifest_sha256)
}

fn approved_digest(
    paths: &DaemonPaths,
    state: &Enrollment,
    pin: &SelectionToken,
) -> Result<String> {
    #[cfg(all(debug_assertions, feature = "sqlite"))]
    if state.registration.is_none() {
        let directory = pin.trusted_root.join("versions").join(&pin.tag);
        // Test fixtures can only move between copies of the running build.
        let digest = bundle::file_sha256(&directory.join("manifest.json"))?;
        verify_bundle(pin, &digest)?;
        ensure!(
            bundle::file_sha256(&state.anchor)? == bundle::file_sha256(&pin.target_exe)?,
            "fixture requires identical CLI bytes"
        );
        let old = state.anchor.parent().context("missing fixture anchor")?;
        let watcher = Path::new(bundle::WATCHER_DIRECTORY).join(bundle::watcher_name());
        ensure!(
            bundle::file_sha256(&old.join(&watcher))?
                == bundle::file_sha256(&directory.join(watcher))?,
            "fixture requires identical Watcher bytes"
        );
        return Ok(digest);
    }
    let digest = release_digest(paths, state, pin)?;
    verify_bundle(pin, &digest)?;
    Ok(digest)
}

pub(in crate::daemon) fn verify_drain(
    paths: &DaemonPaths,
    instance: &str,
    operation: &str,
) -> Result<()> {
    let _transition = transition(paths)?;
    let state = read(paths)?;
    let pending = state.pending.context("no accepted switch")?;
    ensure!(
        state.running
            && pending.id == operation
            && pending.permits_drain(state.generation)
            && state.child.as_ref().is_some_and(|c| c.instance == instance),
        "stale managed handoff request"
    );
    Ok(())
}

pub(super) enum Drain<'a> {
    Switch(&'a str, &'a Child),
    Withdrawn(u64),
}

pub(super) async fn drain(
    paths: &DaemonPaths,
    pin: &SelectionToken,
    intent: Drain<'_>,
    timeout: Duration,
) -> Result<()> {
    let deadline = Instant::now() + timeout;
    tokio::time::timeout(timeout, async {
        let cap = daemon::read_cap_file(&paths.cap_path)?;
        let (pid, started) = daemon::cap_required_peer_identity(&cap)?;
        let request = match intent {
            Drain::Switch(id, child) => {
                ensure!(
                    (pid, started) == (child.pid, child.started)
                        && cap.instance_id == child.instance,
                    "maintenance capability differs from the accepted predecessor"
                );
                verify_drain(paths, &cap.instance_id, id)?;
                Request::ManagedHandoff {
                    proof: cap.admin_cap.clone(),
                    operation: id.to_owned(),
                }
            }
            Drain::Withdrawn(generation) => {
                super::verify_withdrawal(paths, &cap.instance_id, generation)?;
                Request::ManagedDrain {
                    proof: cap.admin_cap.clone(),
                    generation,
                }
            }
        };
        let watch =
            session_watch::ProcessExitWatch::open(pid, started).map_err(anyhow::Error::msg)?;
        let mut client = daemon::connect_existing_with_selection("managed", pin).await?;
        let response = client.request(&request).await?;
        ensure!(
            matches!(response, Response::Ack { .. }),
            "managed drain refused"
        );
        let exited = tokio::task::spawn_blocking(move || watch.wait_until(deadline))
            .await?
            .map_err(anyhow::Error::msg)?;
        ensure!(exited, "predecessor exit not confirmed");
        Ok(())
    })
    .await
    .context("managed handoff drain deadline expired")?
}

/// A live writer keeps priority. Recovery follows the last committed selector
/// and never runs an unapproved helper or changes the selector itself.
pub(super) async fn recover(paths: &DaemonPaths) -> Result<()> {
    let state = read(paths)?;
    let root = &state.selection.trusted_root;
    let pending = state.pending.context("missing managed operation")?;
    ensure!(
        !pending.repair_required,
        "operator repair required; use the verified pinned entry"
    );
    let deadline = Instant::now() + Duration::from_secs(180);
    let _writer = loop {
        match fs::try_acquire_owner_private_advisory_lock(&root.join("managed-switch.lock")) {
            Ok(guard) => break guard,
            Err(fs::FsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(error) => return Err(error.into()),
        }
    };
    let _selector = SelectorAdmission::exclusive_async(root.clone()).await?;
    ensure!(
        read(paths)?
            .pending
            .as_ref()
            .is_some_and(|p| p.id == pending.id && !p.repair_required),
        "handoff already settled or superseded"
    );
    let selected = match verified_side(root, &state.selection, &pending) {
        Ok(selected) => selected,
        Err(error) => {
            let _transition = transition(paths)?;
            let mut current = read(paths)?;
            if let Some(operation) = current.pending.as_mut().filter(|p| p.id == pending.id) {
                operation.repair_required = true;
                current.succession = None;
                save(paths, &current)?;
            }
            return Err(error.context("cannot prove selected bundle; operator repair required"));
        }
    };
    let committed = selected == pending.target;
    if let Some(role) = &state.watcher {
        switch::settle_enrolled(
            &role.path,
            &state.selection.tag,
            &pending.target.tag,
            &role.fingerprint,
            pending
                .watcher_after
                .as_deref()
                .context("missing Watcher successor")?,
            &selected.tag,
        )?;
    }
    let _transition = transition(paths)?;
    let mut current = read(paths)?;
    ensure!(
        current.pending.as_ref().is_some_and(|p| p == &pending)
            && current.selection == state.selection
            && current.selected_digest == pending.before_digest,
        "managed operation superseded"
    );
    current.succession = succession::settled(&current, committed);
    if committed {
        ensure!(
            current
                .child
                .as_ref()
                .is_none_or(|c| session_watch::process_exited_with_start_time(c.pid, c.started)),
            "predecessor still owns the scope"
        );
        current.child = None;
    }
    if let Some(role) = &mut current.watcher {
        if committed {
            role.fingerprint = pending.watcher_after.context("missing Watcher pin")?;
        }
        // A controller may have drained both roles even on the old side.
        // Neither outcome can inherit readiness from the old observation.
        role.ready = false;
        role.permit = None;
    }
    current.last_switch = Some(Outcome {
        id: pending.id,
        selected: selected.tag.clone(),
        committed,
    });
    if committed {
        current.selected_digest = pending.after_digest;
    }
    current.pending = None;
    current.selection = selected;
    current.supervisor = None;
    save(paths, &current)?;
    Ok(())
}

fn require_quiet(state: &Enrollment) -> Result<()> {
    ensure!(
        state.permit.is_none()
            && state
                .child
                .as_ref()
                .is_none_or(|c| session_watch::process_exited_with_start_time(c.pid, c.started))
            && state.watcher.as_ref().is_none_or(|role| role.stopped()),
        "offline maintenance requires proven daemon and Watcher exit"
    );
    Ok(())
}

/// Settle only the journal's committed side. Never change intent or dispatch
/// the task, even if the registration is enabled.
pub(super) async fn settle_offline(paths: &DaemonPaths, root: &Path) -> Result<Value> {
    let _owner = super::lock(paths, "owner.lock")?;
    let _endpoint = daemon::platform::Listener::bind(&paths.endpoint)?;
    let state = read(paths)?;
    ensure!(
        state.selection.trusted_root == root,
        "different installation"
    );
    require_quiet(&state)?;
    if state.registration.is_some() {
        service::verify_recovery_task(paths, &state)?;
    } else {
        ensure!(
            cfg!(all(debug_assertions, feature = "sqlite")),
            "missing registration"
        );
    }

    let pending = state.pending.context("no pending handoff")?;
    recover(paths).await?;
    let current = read(paths)?;
    ensure!(
        current.generation == state.generation
            && current.pending.is_none()
            && current
                .last_switch
                .as_ref()
                .is_some_and(|last| last.id == pending.id),
        "offline settlement superseded; inspect service status"
    );
    Ok(json!({"settled":true, "authenticated":false, "managed":super::describe(&current)}))
}

/// Restore only the exact originally approved manifest, never executables,
/// the selector, ownership metadata or service intent.
pub(super) async fn repair_manifest(paths: &DaemonPaths, root: &Path, source: &Path) -> Result<()> {
    let _owner = super::lock(paths, "owner.lock")?;
    let _endpoint = daemon::platform::Listener::bind(&paths.endpoint)?;
    let _writer = fs::try_acquire_owner_private_advisory_lock(&root.join("managed-switch.lock"))?;
    let _selector = SelectorAdmission::exclusive_async(root.to_owned()).await?;
    let state = read(paths)?;
    let pin = &state.selection;
    ensure!(
        state.pending.is_none() && !state.running && pin.trusted_root == root,
        "manifest repair requires a stopped, settled installation"
    );
    require_quiet(&state)?;
    let layout = install::layout_for_root(root);
    ensure!(
        bootstrap::read_current_tag(&layout)? == pin.tag,
        "selector changed"
    );
    if state.registration.is_some() {
        service::verify_recovery_task(paths, &state)?;
        ensure!(
            release_digest(paths, &state, pin)? == state.selected_digest,
            "manifest approval changed"
        );
    } else {
        ensure!(
            cfg!(all(debug_assertions, feature = "sqlite")),
            "missing registration"
        );
    }
    let directory = layout.versions_dir.join(&pin.tag);
    let exe = directory.join(install::exe_name());
    ensure!(exe == pin.target_exe, "unexpected executable");
    bootstrap::validate_exact_executable_authority(&exe)?;
    let _cli = bootstrap::open_windows_witness(&exe)?;
    ensure!(
        bootstrap::file_identity(&exe)? == pin.file_identity,
        "selected image changed"
    );
    let _watcher = bootstrap::open_windows_witness(
        &directory
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name()),
    )?;
    let bytes = fs::read_owner_only_file(source, 64 * 1024)?;
    ensure!(
        fs::sha256_hex(&bytes) == state.selected_digest,
        "backup differs from the approved manifest"
    );
    let manifest: install::VersionManifest = serde_json::from_slice(&bytes)?;
    install::validate_manifest_for_current(&manifest)?;
    ensure!(
        manifest.tag == pin.tag && manifest.build_id == pin.build_id,
        "backup selection mismatch"
    );
    manifest
        .bundle
        .context("complete original bundle required")?
        .verify(&directory, &pin.build_id, true)?;
    let _transition = transition(paths)?;
    let now = read(paths)?;
    ensure!(
        now.generation == state.generation
            && !now.running
            && now.pending.is_none()
            && now.selection == *pin
            && now.selected_digest == state.selected_digest,
        "manifest repair superseded"
    );
    fs::replace_owner_only_file_atomic(&directory.join("manifest.json"), &bytes)?;
    verify_bundle(pin, &state.selected_digest)
}
fn verified_side(root: &Path, from: &SelectionToken, pending: &Pending) -> Result<SelectionToken> {
    let selected = bootstrap::resolve_installed_current(root)?;
    let digest = if selected == pending.target {
        &pending.after_digest
    } else {
        ensure!(
            selected == *from,
            "unrecognized selector during managed recovery"
        );
        &pending.before_digest
    };
    verify_bundle(&selected, digest)?;
    Ok(selected)
}

/// Explicit rescue is narrower than normal rollback: only the exact prior
/// approved bundle, and only with both roles proven quiescent. The failed
/// target is never used as an executable or as an authority for its own undo.
fn repair(
    paths: &DaemonPaths,
    layout: &install::InstallLayout,
    state: &Enrollment,
    pending: &Pending,
    tag: &str,
    explicit: Option<&Path>,
) -> Result<Value> {
    let prior = &state.selection;
    ensure!(
        pending.repair_required && prior.tag == tag && prior.trusted_root == layout.root,
        "repair requires the exact recorded predecessor"
    );
    require_quiet(state)?;
    let _owner = super::lock(paths, "owner.lock")?;
    let _endpoint = daemon::platform::Listener::bind(&paths.endpoint)?;
    let selected = bootstrap::read_current_tag(layout)?;
    ensure!(
        selected == pending.target.tag || selected == prior.tag,
        "unexpected selector; no repair attempted"
    );
    ensure!(
        approved_digest(paths, state, prior)? == pending.before_digest,
        "unapproved predecessor"
    );
    let _witness = bootstrap::open_windows_witness(&prior.target_exe)?;
    let _watcher = bootstrap::open_windows_witness(
        &layout
            .versions_dir
            .join(tag)
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name()),
    )?;
    if state.registration.is_some() {
        service::verify_recovery_task(paths, state)?;
    }
    if let Some(path) = explicit {
        ensure!(
            state
                .watcher
                .as_ref()
                .is_some_and(|r| bootstrap::same_path(path, &r.path)),
            "not the enrolled Watcher"
        );
    }
    if let Some(role) = &state.watcher {
        let record = crate::watcher_installation::Installation::for_inspection(Some(&role.path))?;
        ensure!(
            record.fingerprint == role.fingerprint,
            "original Watcher authority cannot be proven"
        );
    }
    let _transition = transition(paths)?;
    let mut current = read(paths)?;
    ensure!(
        current.generation == state.generation
            && current.selection == *prior
            && current
                .pending
                .as_ref()
                .is_some_and(|p| p.id == pending.id && p.repair_required),
        "repair superseded"
    );
    verify_bundle(prior, &pending.before_digest)?;
    if selected != prior.tag {
        install::switch_to(layout, tag)?;
    }
    ensure!(
        bootstrap::resolve_installed_current(&layout.root)? == *prior,
        "repair selector unconfirmed"
    );
    if let Some(role) = &mut current.watcher {
        switch::settle_enrolled(
            &role.path,
            tag,
            &pending.target.tag,
            &role.fingerprint,
            pending
                .watcher_after
                .as_deref()
                .context("missing accepted Watcher evidence")?,
            tag,
        )?;
        role.ready = false;
    }
    current.pending = None;
    current.succession = None;
    current.last_switch = Some(Outcome {
        id: pending.id.clone(),
        selected: tag.to_owned(),
        committed: false,
    });
    current.supervisor = None;
    current.child = None;
    save(paths, &current)?;
    Ok(
        json!({"operation": pending.id, "selected":tag, "authenticated":false,
        "repaired":true, "activation_required":current.running, "desired_running":current.running,
        "watcher":current.watcher.as_ref().map(|r| r.status())}),
    )
}

/// An already settled selection can later lose its manifest or Watcher.
/// Never invoke that predecessor. Persist the only authorized replacement
/// before touching either pin; interruption requires the same explicit retry.
fn rescue_settled(
    paths: &DaemonPaths,
    layout: &install::InstallLayout,
    mut state: Enrollment,
    tag: &str,
    explicit: Option<&Path>,
) -> Result<Value> {
    let _owner = super::lock(paths, "owner.lock")?;
    let _endpoint = daemon::platform::Listener::bind(&paths.endpoint)?;
    require_quiet(&state)?;
    let from = &state.selection;
    let selected = bootstrap::read_current_tag(layout)?;
    ensure!(
        !state.running
            && from.trusted_root == layout.root
            && from.tag != tag
            && (selected == from.tag || (state.pending.is_some() && selected == tag)),
        "offline rescue requires the stopped original selection or its recorded replacement"
    );
    if state.registration.is_some() {
        service::verify_recovery_task(paths, &state)?;
        ensure!(
            daemon::canonical_current_exe()? == state.anchor,
            "use the pinned entry for rescue"
        );
    }
    let target = bootstrap::managed_target(layout, tag)?;
    ensure!(
        target.schema_min == from.schema_min && target.schema_max == from.schema_max,
        "incompatible offline rescue schema range"
    );
    let _cli = bootstrap::open_windows_witness(&target.target_exe)?;
    let _watcher = bootstrap::open_windows_witness(
        &layout
            .versions_dir
            .join(tag)
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name()),
    )?;
    let digest = approved_digest(paths, &state, &target)?;
    let pins = if let Some(role) = &state.watcher {
        ensure!(
            explicit.is_none_or(|path| bootstrap::same_path(path, &role.path)),
            "not the enrolled Watcher"
        );
        Some(switch::OfflinePins::reserve(
            layout,
            &role.path,
            &role.fingerprint,
            tag,
            state
                .pending
                .as_ref()
                .and_then(|p| p.watcher_after.as_deref()),
        )?)
    } else {
        ensure!(
            explicit.is_none() && Switch::reserve(layout, tag, None, false)?.is_none(),
            "cannot replace an unenrolled Watcher"
        );
        None
    };
    let after = pins.as_ref().map(switch::OfflinePins::digest);
    let _transition = transition(paths)?;
    let mut current = read(paths)?;
    ensure!(
        current.generation == state.generation
            && current.selection == *from
            && !current.running
            && current.pending.as_ref().map(|p| &p.id) == state.pending.as_ref().map(|p| &p.id),
        "rescue superseded"
    );
    require_quiet(&current)?;
    current.succession = None;
    let id = if let Some(pending) = state.pending.take() {
        ensure!(
            pending.offline_rescue
                && pending.target == target
                && pending.after_digest == digest
                && pending.watcher_after == after,
            "retry only the originally approved rescue"
        );
        pending.id
    } else {
        let id = daemon::random_token("rescue")?;
        current.pending = Some(Pending {
            id: id.clone(),
            generation: current.generation,
            target: target.clone(),
            before_digest: state.selected_digest,
            after_digest: digest.clone(),
            watcher_after: after.clone(),
            repair_required: true,
            offline_rescue: true,
        });
        save(paths, &current)?;
        id
    };
    if selected != tag {
        install::switch_to(layout, tag)?;
    }
    #[cfg(all(debug_assertions, feature = "sqlite"))]
    if state.registration.is_none() {
        super::test_barrier("TELEX_TEST_RESCUE_AFTER_COMMIT")?;
    }
    ensure!(
        bootstrap::resolve_installed_current(&layout.root)? == target,
        "rescue selector unconfirmed"
    );
    if let Some(pins) = &pins {
        pins.publish()?;
    }
    if let Some(role) = &mut current.watcher {
        role.fingerprint = after.context("missing rescue pins")?;
        role.ready = false;
    }
    current.pending = None;
    current.selection = target;
    current.selected_digest = digest;
    current.child = None;
    current.supervisor = None;
    current.last_switch = Some(Outcome {
        id: id.clone(),
        selected: tag.into(),
        committed: true,
    });
    save(paths, &current)?;
    Ok(
        json!({"operation":id,"selected":tag,"authenticated":false,"repaired":true,
        "activation_required":false,"desired_running":false,"watcher":current.watcher.as_ref().map(|r| r.status())}),
    )
}

pub(crate) async fn execute(
    layout: &install::InstallLayout,
    mut selector: SelectorAdmission,
    tag: &str,
    explicit: Option<&Path>,
    timeout_ms: u64,
    intent: Intent,
) -> Result<Value> {
    let paths = DaemonPaths::current()?;
    let writer =
        fs::try_acquire_owner_private_advisory_lock(&layout.root.join("managed-switch.lock"))?;
    let state = read(&paths)?;
    if intent == Intent::ExplicitRollback
        && !state.running
        && (state.pending.as_ref().is_some_and(|p| p.offline_rescue)
            || (state.pending.is_none()
                && verify_bundle(&state.selection, &state.selected_digest).is_err()))
    {
        return rescue_settled(&paths, layout, state, tag, explicit);
    }
    if let Some(pending) = &state.pending {
        ensure!(
            intent == Intent::ExplicitRollback && pending.repair_required,
            "a managed handoff is pending; inspect service status"
        );
        return repair(&paths, layout, &state, pending, tag, explicit);
    }
    let offline = intent == Intent::ExplicitRollback
        && (!state.running || state.exhausted || service::live_supervisor(&state).is_none());
    if !offline {
        active(&state, state.generation)?;
    }
    let from = &state.selection;
    ensure!(
        from.trusted_root == layout.root
            && from.tag != tag
            && bootstrap::resolve_installed_current(&layout.root)? == *from,
        "managed predecessor differs from the selected installation"
    );
    let target = bootstrap::managed_target(layout, tag)
        .context("managed switch refused before disruption: incompatible target")?;
    ensure!(
        target.schema_min == from.schema_min && target.schema_max == from.schema_max,
        "managed switch refused before disruption: incompatible storage schema range"
    );
    let after_digest = approved_digest(&paths, &state, &target)
        .context("managed switch refused before disruption: target not approved")?;
    let before_digest = approved_digest(&paths, &state, from)
        .context("managed switch refused before disruption: predecessor not approved")?;
    ensure!(
        before_digest == state.selected_digest,
        "managed predecessor approval differs from enrollment"
    );
    if state.registration.is_some() {
        service::verify_recovery_task(&paths, &state)
            .context("managed switch refused before disruption: activation cannot be verified")?;
    }
    // Only an explicitly named rollback can proceed with no service owner.
    // Keep both exclusions until reconciliation; do not touch a live peer.
    let _offline_guards = if offline {
        require_quiet(&state)?;
        Some((
            super::lock(&paths, "owner.lock")?,
            daemon::platform::Listener::bind(&paths.endpoint)?,
        ))
    } else {
        ensure!(
            state.child.is_some(),
            "no admitted daemon for managed handoff"
        );
        let (pid, started) = state.supervisor.context("no active service supervisor")?;
        ensure!(
            session_watch::capture_process_start_time(pid) == Some(started),
            "supervisor unavailable"
        );
        None
    };
    let _cli = bootstrap::open_windows_witness(&target.target_exe)?;
    let _watcher = bootstrap::open_windows_witness(
        &layout
            .versions_dir
            .join(tag)
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name()),
    )?;
    let path = state.watcher.as_ref().map(|r| r.path.as_path());
    if let Some(explicit) = explicit {
        ensure!(
            path.is_some_and(|p| bootstrap::same_path(explicit, p)),
            "not the enrolled Watcher"
        );
    }
    let mut reservation = Switch::reserve(layout, tag, path, false)?;
    let watcher_after = match (&mut reservation, &state.watcher) {
        (None, None) => None,
        (Some(reserved), Some(role)) => {
            ensure!(
                if role.desired && !offline {
                    role.confirmed()
                } else {
                    role.stopped()
                },
                "Watcher ownership unverified"
            );
            let expected = role
                .child
                .as_ref()
                .filter(|_| role.desired && !offline)
                .map(|c| c.instance.clone());
            Some(reserved.bind_enrolled(&role.fingerprint, expected)?)
        }
        _ => bail!("managed switch cannot stop an unenrolled Watcher"),
    };
    let id = daemon::random_token("switch")?;
    {
        let _transition = transition(&paths)?;
        let mut now = read(&paths)?;
        ensure!(
            now.selection == *from
                && now.selected_digest == before_digest
                && now.registration == state.registration
                && now.anchor == state.anchor
                && now.supervisor == state.supervisor
                && now.child == state.child
                && now
                    .watcher
                    .as_ref()
                    .map(|role| (role.desired, &role.child, &role.permit))
                    == state
                        .watcher
                        .as_ref()
                        .map(|role| (role.desired, &role.child, &role.permit))
                && now.permit.is_none()
                && now.running == state.running
                && now.enabled == state.enabled
                && now.exhausted == state.exhausted
                && now.generation == state.generation
                && now.pending.is_none(),
            "owner changed before managed handoff"
        );
        now.succession = if offline {
            None
        } else {
            Some(succession::Link::plan(&now, &id, &target, &after_digest)?)
        };
        now.pending = Some(Pending {
            id: id.clone(),
            generation: now.generation,
            target: target.clone(),
            before_digest,
            after_digest: after_digest.clone(),
            watcher_after,
            repair_required: false,
            offline_rescue: false,
        });
        save(&paths, &now)?;
    }
    #[cfg(all(debug_assertions, feature = "sqlite"))]
    if state.registration.is_none() {
        super::test_barrier("TELEX_TEST_HANDOFF_BEFORE_DRAIN")?;
    }
    let watcher = if let Some(reservation) = reservation {
        let (exclusive, switch) = reservation
            .quiesce(layout, selector, Some(from), timeout_ms)
            .await?;
        selector = exclusive;
        Some(switch)
    } else {
        None
    };
    if !offline {
        drain(
            &paths,
            from,
            Drain::Switch(&id, state.child.as_ref().context("missing predecessor")?),
            Duration::from_millis(timeout_ms.clamp(1, 60_000)),
        )
        .await?;
    }
    if let Some(switch) = &watcher {
        switch.confirm_selection_target(layout, tag).await?;
    }
    if !offline {
        // These exact owners acknowledged maintenance and released their
        // resources. Undo only their current charges, not prior failures.
        let _transition = transition(&paths)?;
        let mut now = read(&paths)?;
        ensure!(
            now.generation == state.generation
                && now.pending.as_ref().is_some_and(|p| p.id == id)
                && now.child == state.child
                && now.child.as_ref().is_some_and(|child| {
                    session_watch::process_exited_with_start_time(child.pid, child.started)
                }),
            "cannot confirm the exact maintenance exit"
        );
        succession::confirm_drain(&mut now, &id)?;
        now.starts = now.starts.saturating_sub(1);
        if let Some((role, previous)) = now.watcher.as_mut().zip(state.watcher.as_ref()) {
            if previous.desired && previous.ready && role.stopped() && previous.child == role.child
            {
                role.starts = role.starts.saturating_sub(1);
            }
        }
        save(&paths, &now)?;
    }
    #[cfg(all(debug_assertions, feature = "sqlite"))]
    if state.registration.is_none() {
        super::test_barrier("TELEX_TEST_HANDOFF_BEFORE_COMMIT")?;
    }
    verify_bundle(&target, &after_digest)?;
    {
        let _transition = transition(&paths)?;
        let now = read(&paths)?;
        ensure!(
            now.running == state.running
                && now.enabled == state.enabled
                && now.generation == state.generation
                && now.pending.as_ref().is_some_and(|p| p.id == id)
                && bootstrap::resolve_installed_current(&layout.root)? == *from,
            "withdrawn or superseded managed handoff"
        );
        install::switch_to(layout, tag)?;
    }
    #[cfg(all(debug_assertions, feature = "sqlite"))]
    if state.registration.is_none() {
        super::test_barrier("TELEX_TEST_HANDOFF_AFTER_COMMIT")?;
    }
    drop(watcher);
    drop(selector);
    drop(writer);
    if offline {
        recover(&paths)
            .await
            .context("selector committed; offline pin recovery unconfirmed")?;
        let current = read(&paths)?;
        if current.pending.as_ref().is_some_and(|p| p.repair_required) {
            bail!("selector committed but bundle verification failed; operator repair required");
        }
        ensure!(
            current.selection == target
                && current.exhausted == state.exhausted
                && current.starts == state.starts
                && current.running == state.running
                && current.enabled == state.enabled
                && current.generation == state.generation,
            "offline rollback superseded; inspect service status"
        );
        return Ok(json!({"operation":id,"selected":tag,"authenticated":false,
            "reason":super::launch_blocker(&current).unwrap_or("activation_due"),
            "activation_required":current.running,"desired_running":current.running,
            "watcher":current.watcher.as_ref().map(|r| r.status())}));
    }
    let deadline = Instant::now() + Duration::from_secs(100);
    loop {
        let current = read(&paths)?;
        if current.pending.as_ref().is_some_and(|p| p.repair_required) {
            bail!("selector committed but bundle verification failed; operator repair required");
        }
        ensure!(
            current.running && current.generation == state.generation,
            "managed startup withdrawn"
        );
        if current.pending.is_none() {
            ensure!(
                current.selection == target
                    && current
                        .last_switch
                        .as_ref()
                        .is_some_and(|o| o.id == id && o.committed),
                "managed handoff interrupted or superseded"
            );
            if current.supervisor.is_some_and(|(pid, start)| {
                session_watch::capture_process_start_time(pid) == Some(start)
            }) && current
                .watcher
                .as_ref()
                .is_none_or(|r| !r.desired || r.confirmed())
                && service::probe(&current).await.is_ok()
            {
                return Ok(json!({"operation":id,"selected":tag,"authenticated":true,
                    "watcher":current.watcher.as_ref().map(|r| r.status())}));
            }
        }
        ensure!(
            !current.exhausted && Instant::now() < deadline,
            "selector committed; readiness unconfirmed, inspect service status"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}
