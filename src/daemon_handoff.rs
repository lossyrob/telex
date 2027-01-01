//! A request owns a short selector transaction, never the successor. The
//! elected supervisor recovers the committed side without executing a helper
//! from the candidate to decide which version won.
use super::{active, fs, read, save, service, succession, transition, Child, Enrollment};
use crate::commands::watcher_handoff::switch::{self, Switch};
use crate::daemon::{self, DaemonPaths};
use crate::daemon_bootstrap::{self as bootstrap, SelectionToken, SelectorAdmission};
use crate::daemon_ipc::{Request, Response, StationCapability};
use crate::{bundle, install, profiles, session_watch};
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    bindings: Option<String>,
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
    pub(super) fn verify_scope(&self, state: &Enrollment) -> Result<()> {
        ensure!(
            !self.id.is_empty()
                && self.generation > 0
                && !self.repair_required
                && !self.offline_rescue
                && (self.generation == state.generation
                    || (!state.running && self.generation < state.generation))
                && self.before_digest == state.selected_digest
                && self.target.trusted_root == state.selection.trusted_root
                && self.target.root_identity == state.selection.root_identity
                && self.target.tag != state.selection.tag
                && self.watcher_after.is_some() == state.watcher.is_some(),
            "conflicting pending operation; inspect service status"
        );
        service::require_trial_tag(&self.target.tag)
    }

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

fn verified_manifest(pin: &SelectionToken, digest: &str) -> Result<install::VersionManifest> {
    let layout = install::layout_for_root(&pin.trusted_root);
    let directory = layout.versions_dir.join(&pin.tag);
    ensure!(
        bootstrap::managed_target(&layout, &pin.tag)? == *pin
            && bundle::file_sha256(&directory.join("manifest.json"))? == digest,
        "managed version or manifest changed"
    );
    let manifest = install::read_manifest(&layout, &pin.tag)?;
    install::validate_manifest_for_current(&manifest)?;
    Ok(manifest)
}

fn verify_bundle(pin: &SelectionToken, digest: &str) -> Result<()> {
    let manifest = verified_manifest(pin, digest)?;
    let directory = pin
        .target_exe
        .parent()
        .context("missing bundle directory")?;
    manifest
        .bundle
        .context("managed switch requires a complete bundle")?
        .verify(directory, &pin.build_id, true)
}

fn release_digest(paths: &DaemonPaths, state: &Enrollment, pin: &SelectionToken) -> Result<String> {
    match service::check_handoff_entry(paths, state, pin)? {
        Some(initial) => Ok(initial),
        None => receipt_digest(pin),
    }
}

fn receipt_digest(pin: &SelectionToken) -> Result<String> {
    let directory = pin.trusted_root.join("versions").join(&pin.tag);
    let bytes = fs::read_owner_only_file(&directory.join("managed-release.json"), 4096)
        .context("no trusted managed release receipt for this version")?;
    let receipt: Receipt =
        serde_json::from_slice(&bytes).context("incompatible managed release receipt")?;
    ensure!(
        receipt.version == 2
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

#[cfg(feature = "self-update")]
pub(crate) fn compatible_release(manifest: &install::VersionManifest) -> Result<()> {
    service::require_trial_tag(&manifest.tag)?;
    compatible_contract(manifest)
}

fn compatible_contract(manifest: &install::VersionManifest) -> Result<()> {
    let current = install::current_source_metadata();
    ensure!(
        manifest.tag.strip_prefix('v') == Some(manifest.package_version.as_str())
            && manifest.schema_min == current.schema_min
            && manifest.schema_max == current.schema_max
            && manifest.protocol_major == current.protocol_major
            && manifest.protocol_minor == current.protocol_minor
            && manifest.required_capabilities == current.required_capabilities
            && manifest.application_bootstrap_admission_version
                == current.application_bootstrap_admission_version
            && manifest.copilot_bridge_protocol == current.copilot_bridge_protocol
            && manifest.min_compatible_plugin_version == current.min_compatible_plugin_version,
        "incompatible release, storage, IPC, bootstrap or bridge contract"
    );
    Ok(())
}

// Demand must still work when the independently supervised Watcher is
// damaged. Verify the CLI against the authenticated manifest, not its sibling.
pub(super) fn verify_release_cli(pin: &SelectionToken, digest: &str) -> Result<()> {
    service::require_trial_tag(&pin.tag)?;
    verify_anchor_cli(pin, digest)
}

pub(super) fn verify_anchor_cli(pin: &SelectionToken, digest: &str) -> Result<()> {
    let manifest = verified_manifest(pin, digest)?;
    compatible_contract(&manifest)?;
    let bundle = manifest
        .bundle
        .context("missing authenticated release bundle")?;
    bundle.validate(&pin.build_id)?;
    let cli = bundle
        .members
        .iter()
        .find(|m| m.name == install::exe_name())
        .context("missing approved CLI")?;
    ensure!(
        bundle::file_sha256(&pin.target_exe)? == cli.sha256,
        "approved CLI changed"
    );
    Ok(())
}

pub(super) fn verify_successor(pin: &SelectionToken, digest: &str) -> Result<()> {
    service::require_trial_tag(&pin.tag)?;
    ensure!(
        receipt_digest(pin)? == digest,
        "successor receipt differs from enrollment"
    );
    verify_release_cli(pin, digest)
}

#[cfg(test)]
#[test]
fn managed_pending_settlement_preserves_withdrawal_and_refuses_unrelated_sides() {
    let mut value = super::journal_fixture();
    value["pending"]["target"]["tag"] = json!("v0.4.0-rc.6");
    value["pending"]["repair_required"] = json!(false);
    value["pending"]["offline_rescue"] = json!(false);
    let mut state: Enrollment = serde_json::from_value(value).unwrap();
    let mut pending = state.pending.take().unwrap();
    pending.verify_scope(&state).unwrap();
    for tag in ["v0.4.0", "v0.5.0-rc.1"] {
        pending.target.tag = tag.into();
        assert!(pending.verify_scope(&state).is_err(), "{tag}");
    }
    pending.target.tag = "v0.4.0-rc.6".into();
    state.generation += 1;
    pending.verify_scope(&state).unwrap();
    state.running = true;
    assert!(pending.verify_scope(&state).is_err());
    state.generation -= 1;
    state.selected_digest = "other".into();
    assert!(pending.verify_scope(&state).is_err());
    state.selected_digest = pending.before_digest.clone();
    state.watcher = None;
    assert!(pending.verify_scope(&state).is_err());
}

pub(super) fn verify_approved_bundle(pin: &SelectionToken, digest: &str) -> Result<()> {
    service::require_trial_tag(&pin.tag)?;
    verify_anchor_bundle(pin, digest)
}

pub(super) fn verify_anchor_bundle(pin: &SelectionToken, digest: &str) -> Result<()> {
    verify_bundle(pin, digest)?;
    let layout = install::layout_for_root(&pin.trusted_root);
    compatible_contract(&install::read_manifest(&layout, &pin.tag)?)?;
    let directory = layout.versions_dir.join(&pin.tag);
    for name in bundle::member_names() {
        bundle::verify_signature_offline(&bundle::BundleManifest::member_path(
            &directory, name, true,
        ))?;
    }
    Ok(())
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
    if cfg!(debug_assertions) {
        verify_bundle(pin, &digest)?;
    } else {
        verify_approved_bundle(pin, &digest)?;
    }
    Ok(digest)
}

// Sender-only Watcher stations detach during quiescence. Only active
// recipients have an epoch and guard that must survive the switch.
#[derive(Serialize, PartialEq, Eq)]
struct Binding {
    store: String,
    session: String,
    address: String,
    epoch: i64,
    handler: Vec<String>,
    wake_on_cc: bool,
}

fn bindings<'a>(
    instance: &str,
    members: impl Iterator<Item = &'a daemon::MemberRecord>,
) -> Result<Vec<Binding>> {
    let mut snapshot = Vec::new();
    for member in members {
        ensure!(
            member.waiters == 0,
            "active pull wait prevents managed handoff"
        );
        if member.idle || member.capability == StationCapability::SendOnly {
            continue;
        }
        ensure!(
            member.owner_instance_id == instance && member.lease_epoch > 0,
            "unverified recipient epoch"
        );
        snapshot.push(Binding {
            store: member.store_key.clone(),
            session: member.session_id.clone(),
            address: member.address.clone(),
            epoch: member.lease_epoch,
            handler: member
                .on_deliver
                .clone()
                .filter(|args| !args.is_empty())
                .context("active recipient has no compatible push handler")?,
            wake_on_cc: member.on_deliver_wake_on_cc,
        });
    }
    Ok(snapshot)
}

impl Binding {
    fn guard(&self, instance: &str, operation: Option<&str>) -> Result<String> {
        let verify = crate::handler_kinds::MANAGED_GUARD
            .get()
            .context("no managed guard verifier")?;
        verify(
            instance,
            &self.store,
            &self.session,
            &self.address,
            self.epoch,
            operation,
        )
        .context("recipient lacks a verified unlimited managed guard")
    }

    async fn verify_lease(&self, instance: &str) -> Result<()> {
        let selector = daemon::reconcile::store_selector_for_key(&self.store)
            .map_err(|_| anyhow::anyhow!("cannot identify the recipient store"))?;
        let argv = crate::handler_kinds::build_push_argv(
            &daemon::canonical_current_exe()?,
            &selector,
            &self.session,
            instance,
        )?;
        ensure!(
            self.handler.len() == argv.len()
                && bootstrap::same_path(Path::new(&self.handler[0]), Path::new(&argv[0]))
                && self.handler[1..] == argv[1..],
            "unrecognized push handler"
        );
        let db = selector.db.as_deref();
        let profile = match selector.backend.as_deref() {
            Some(name) => profiles::resolve(Some(name), None)?.1,
            None => profiles::implicit_sqlite(db),
        };
        ensure!(
            profiles::store_key(&profile, db) == self.store
                && profiles::watch_binding_current(
                    &profile,
                    db,
                    &self.session,
                    &self.address,
                    instance,
                    self.epoch,
                    daemon::liveness_window_secs()
                )
                .await?,
            "recipient lease is stale or withdrawn"
        );
        Ok(())
    }
}

fn binding_digest(
    operation: &str,
    instance: &str,
    snapshot: &[Binding],
    guards: &[String],
) -> Result<String> {
    Ok(fs::sha256_hex(&serde_json::to_vec(&(
        operation, instance, snapshot, guards,
    ))?))
}

#[test]
fn managed_client_snapshot_fences_replacement_and_membership_drift() {
    let mut member = Binding {
        store: "store".into(),
        session: "session".into(),
        address: "addr".into(),
        epoch: 1,
        handler: vec!["cli".into()],
        wake_on_cc: false,
    };
    let digest = |m: &Binding, guard: &str| {
        binding_digest("switch", "peer", std::slice::from_ref(m), &[guard.into()]).unwrap()
    };
    let initial = digest(&member, "first");
    assert_ne!(initial, digest(&member, "replacement"));
    assert_ne!(initial, binding_digest("switch", "peer", &[], &[]).unwrap());
    member.epoch += 1;
    assert_ne!(initial, digest(&member, "first"));
}

pub(in crate::daemon) async fn verify_clients(
    state: &daemon::DaemonState,
    operation: &str,
    drain: Option<&str>,
    observe: bool,
) -> Result<String> {
    ensure!(!operation.is_empty(), "missing managed operation");
    let instance = &state.instance_id;
    let snapshot = bindings(instance, state.members.lock().unwrap().values())?;
    let capture = || {
        snapshot
            .iter()
            .map(|b| b.guard(instance, drain.map(|_| operation)))
            .collect::<Result<Vec<_>>>()
    };
    // A poll blocked by staging can temporarily revoke readiness. Observe
    // only before accepting a plan, while readers still have shared admission.
    let deadline = Instant::now() + Duration::from_secs(8);
    let initial = if observe {
        loop {
            match capture() {
                Ok(guards) => break Some(guards),
                Err(_) if Instant::now() < deadline - Duration::from_secs(1) => {
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                Err(error) => return Err(error),
            }
        }
    } else {
        None
    };
    tokio::time::timeout_at(deadline.into(), async {
        for binding in &snapshot {
            binding
                .verify_lease(instance)
                .await
                .context("cannot verify live recipient lease")?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await
    .context("recipient lease verification timed out")??;
    let guards = capture()?;
    ensure!(
        initial.is_none_or(|seen| seen == guards),
        "recipient guard replaced during lease verification"
    );
    let digest = binding_digest(operation, instance, &snapshot, &guards)?;
    let _transition = if let Some(expected) = drain {
        ensure!(
            digest == expected,
            "recipient bindings or guards changed after preflight"
        );
        Some(verify_drain(&state.paths, instance, operation, expected)?)
    } else {
        None
    };
    // Close admission in the same critical section as the final comparison.
    // A register/wait already past its initial draining check either holds a
    // live admission here, or rechecks the flag after obtaining one.
    let admissions = state.delivery_admissions.lock().unwrap();
    ensure!(
        admissions.values().all(|a| a.strong_count() == 0),
        "recipient admission in progress"
    );
    let members = state.members.lock().unwrap();
    ensure!(
        state.waiters.lock().unwrap().is_empty()
            && bindings(instance, members.values())? == snapshot,
        "pull wait or recipient change during handoff"
    );
    ensure!(
        if drain.is_some() {
            state.begin_draining()
        } else {
            !state.is_draining()
        },
        "daemon is already draining"
    );
    Ok(digest)
}

async fn preflight_clients(
    pin: &SelectionToken,
    child: &Child,
    operation: &str,
    observe: bool,
) -> Result<String> {
    tokio::time::timeout(Duration::from_secs(10), async {
        let (mut client, cap) = daemon::connect_selected_peer("managed", pin).await?;
        ensure!(
            client.ack.supports_managed_handoff(),
            "daemon lacks managed handoff v3"
        );
        ensure!(
            daemon::cap_required_peer_identity(&cap)? == (child.pid, child.started)
                && cap.instance_id == child.instance,
            "predecessor changed before client preflight"
        );
        match client
            .request(&Request::ManagedHandoffPreflight {
                proof: cap.admin_cap,
                operation: operation.into(),
                observe,
            })
            .await?
        {
            Response::ManagedHandoffReady { bindings } => Ok(bindings),
            Response::Error { message, .. } => bail!("managed client preflight refused: {message}"),
            _ => bail!("managed client preflight unsupported"),
        }
    })
    .await
    .context("managed client preflight timed out")?
}

fn verify_drain(
    paths: &DaemonPaths,
    instance: &str,
    operation: &str,
    bindings: &str,
) -> Result<fs::OwnerPrivateAdvisoryLock> {
    let guard = transition(paths)?;
    ensure!(
        read(paths)?
            .pending
            .as_ref()
            .is_some_and(|p| p.id == operation && p.bindings.as_deref() == Some(bindings)),
        "client proof differs from accepted operation"
    );
    succession::verify_guard_operation(paths, instance, operation)?;
    Ok(guard)
}

pub(super) enum Drain<'a> {
    Switch(&'a str, &'a Child, String),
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
            Drain::Switch(id, child, bindings) => {
                ensure!(
                    (pid, started) == (child.pid, child.started)
                        && cap.instance_id == child.instance,
                    "maintenance capability differs from the accepted predecessor"
                );
                verify_drain(paths, &cap.instance_id, id, &bindings)?;
                Request::ManagedHandoffV3 {
                    proof: cap.admin_cap.clone(),
                    operation: id.to_owned(),
                    bindings,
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
        if matches!(request, Request::ManagedHandoffV3 { .. }) {
            ensure!(
                client.ack.supports_managed_handoff(),
                "daemon lacks managed handoff v3"
            );
        }
        let response = client.request(&request).await?;
        if let Response::Error { message, .. } = &response {
            bail!("managed drain refused: {message}");
        }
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
    let pending = state
        .pending
        .as_ref()
        .context("missing managed operation")?;
    if !cfg!(debug_assertions) {
        pending.verify_scope(&state)?;
    }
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
    let selected = match verified_side(root, &state.selection, pending).and_then(|selected| {
        if !cfg!(debug_assertions) {
            let digest = if selected == pending.target {
                &pending.after_digest
            } else {
                &pending.before_digest
            };
            service::verify_settled_side(paths, &state, &selected, digest)?;
        }
        Ok(selected)
    }) {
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
        current.pending.as_ref().is_some_and(|p| p == pending)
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
            role.fingerprint = pending
                .watcher_after
                .clone()
                .context("missing Watcher pin")?;
        }
        // A controller may have drained both roles even on the old side.
        // Neither outcome can inherit readiness from the old observation.
        role.ready = false;
        role.permit = None;
    }
    current.last_switch = Some(Outcome {
        id: pending.id.clone(),
        selected: selected.tag.clone(),
        committed,
    });
    if committed {
        current.selected_digest = pending.after_digest.clone();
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
            bindings: None,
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
        // Keep ordinary guard polls live through all expensive pre-plan work.
        drop(selector);
        selector = SelectorAdmission::shared_async(layout.root.clone()).await?;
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
    let _cli = bootstrap::open_windows_witness(&target.target_exe)?;
    let _watcher = bootstrap::open_windows_witness(
        &layout
            .versions_dir
            .join(tag)
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name()),
    )?;
    if state.registration.is_some() {
        verify_bundle(&target, &after_digest)?;
    }
    let before_digest = approved_digest(&paths, &state, from)
        .context("managed switch refused before disruption: predecessor not approved")?;
    ensure!(
        before_digest == state.selected_digest,
        "managed predecessor approval differs from enrollment"
    );
    if state.registration.is_some() {
        service::verify_recovery_task(&paths, &state)
            .context("managed switch refused before disruption: activation cannot be verified")?;
        if !offline && !cfg!(debug_assertions) {
            service::verify_switch_consumers(&paths, &state)?;
        }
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
    let id = daemon::random_token("switch")?;
    let clients = if offline {
        None
    } else {
        let child = state
            .child
            .as_ref()
            .context("missing admitted predecessor")?;
        Some((
            child,
            preflight_clients(from, child, &id, true)
                .await
                .context("initial client observation")?,
        ))
    };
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
            role.installation()
                .map_err(|part| anyhow::anyhow!("unverified enrolled Watcher {part}"))?;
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
            let fingerprint = reserved.bind_enrolled(&role.fingerprint, expected)?;
            if !offline {
                reserved.preflight_enrolled().await?;
            }
            Some(fingerprint)
        }
        _ => bail!("managed switch cannot stop an unenrolled Watcher"),
    };
    if let Some((child, snapshot)) = &clients {
        drop(selector);
        selector = SelectorAdmission::exclusive_async(layout.root.clone()).await?;
        ensure!(
            bootstrap::resolve_installed_current(&layout.root)? == *from
                && bootstrap::managed_target(layout, tag)? == target
                && bundle::file_sha256(&layout.versions_dir.join(&from.tag).join("manifest.json"))?
                    == before_digest
                && bundle::file_sha256(&layout.versions_dir.join(tag).join("manifest.json"))?
                    == after_digest,
            "managed selection changed during preflight"
        );
        Switch::recheck_enrolled(
            layout,
            state
                .watcher
                .as_ref()
                .map(|r| (r.path.as_path(), r.fingerprint.as_str())),
        )?;
        if state.registration.is_some() {
            service::verify_recovery_task(&paths, &state)?;
        }
        ensure!(
            preflight_clients(from, child, &id, false)
                .await
                .context("under selector exclusion")?
                == *snapshot,
            "managed client eligibility changed during preflight"
        );
    }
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
                && now.watcher.as_ref().map(|role| (
                    &role.path,
                    &role.fingerprint,
                    role.desired,
                    &role.child,
                    &role.permit
                )) == state.watcher.as_ref().map(|role| (
                    &role.path,
                    &role.fingerprint,
                    role.desired,
                    &role.child,
                    &role.permit
                ))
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
            bindings: clients.as_ref().map(|(_, digest)| digest.clone()),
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
    if let Some((child, bindings)) = clients {
        drain(
            &paths,
            from,
            Drain::Switch(&id, child, bindings),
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
