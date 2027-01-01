//! Windows enrollment and operator commands. The install-root index lets the
//! scheduler recover the exact client scope without inheriting a shell profile.
use super::scheduler::{Operation, State, Task};
use super::watcher;
use super::{active, directory, enrolled, fs, lock, read, save, supervise, transition, Enrollment};
use crate::cli::{Ctx, ServiceCmd};
use crate::daemon::{canonical_current_exe, platform, random_token, DaemonPaths};
use crate::daemon_bootstrap::{self as bootstrap, SelectionToken, SelectorAdmission};
use crate::output::emit;
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const INDEX: &str = "managed-entry.json";
const ANCHOR_CACHE: &str = "verified-anchors";
pub(crate) const STABLE_ANCHOR: &str = "v0.4.0";
const BUILD_TAG: &str = concat!("v", env!("CARGO_PKG_VERSION"));

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AnchorApproval {
    tag: String,
    version: u32,
    journal: String,
    host: String,
    sid: String,
    root: PathBuf,
    home: PathBuf,
    run_dir: PathBuf,
    config: PathBuf,
    verified_ms: i64,
    archive_sha256: String,
    bundle: crate::bundle::BundleManifest,
}

impl AnchorApproval {
    fn check(&self, entry: &Entry, now: i64) -> Result<()> {
        let pin = &entry.entry;
        ensure!(
            self.tag == pin.tag
                && self.version == super::CONTRACT_VERSION
                && self.journal == super::JOURNAL
                && self.host == fs::host_id()?
                && self.sid == entry.sid
                && bootstrap::same_path(&self.root, &pin.trusted_root)
                && bootstrap::same_path(&self.home, &entry.home)
                && bootstrap::same_path(&self.run_dir, &entry.run_dir)
                && bootstrap::same_path(&self.config, &entry.config)
                && (0..86_400_000).contains(&now.saturating_sub(self.verified_ms))
                && self.archive_sha256.len() == 64
                && self.archive_sha256.bytes().all(|b| b.is_ascii_hexdigit())
                && self.bundle.build_id == pin.build_id,
            "stale or mismatched release evidence; repeat service verify-anchor before enrollment"
        );
        Ok(())
    }

    fn check_manifest_binding(&self, entry: &Entry, now: i64) -> Result<()> {
        self.check(entry, now)?;
        let pin = &entry.entry;
        let layout = crate::install::layout_for_root(&pin.trusted_root);
        let manifest = crate::install::read_manifest(&layout, &pin.tag)?;
        ensure!(
            manifest.bundle.as_ref() == Some(&self.bundle),
            "installed bundle differs from attested anchor"
        );
        Ok(())
    }
}

// ADR 0025: the home identifies the scope; only the local runtime directory
// holds authority. Check the ancestor chain as well as both private DACLs.
fn anchor_cache(run: &Path, create: bool) -> Result<PathBuf> {
    let open = if create {
        fs::open_or_create_owner_private_dir
    } else {
        fs::open_owner_private_dir
    };
    let canonical = open(run)?;
    ensure!(
        bootstrap::same_path(run, &canonical)
            && bootstrap::validate_install_root_for_switch(run)? == canonical,
        "redirected trial runtime directory"
    );
    let cache = canonical.join(ANCHOR_CACHE);
    let verified = open(&cache)?;
    ensure!(verified == cache, "redirected anchor evidence directory");
    Ok(verified)
}

#[cfg(any(feature = "self-update", test))]
fn prepare_anchor_storage(home: &Path, run: &Path) -> Result<(PathBuf, PathBuf)> {
    std::fs::create_dir_all(home)?;
    let canonical = home.canonicalize()?;
    ensure!(
        bootstrap::same_path(home, &canonical),
        "redirected trial home"
    );
    Ok((canonical, anchor_cache(run, true)?))
}

#[cfg(feature = "self-update")]
async fn verify_anchor(existing: bool) -> Result<String> {
    anchor_build()?;
    platform::require_interactive_user()?;
    let root = crate::install::default_install_root()?;
    let home = crate::config::telex_home()?;
    let run_dir = crate::daemon::resolved_runtime_dir()?;
    let config = crate::profiles::config_path()?;
    trial_scope(existing, &root, &home, &run_dir, &config)?;
    // No service lookup, selector admission or task dispatch: the old v2
    // installation may still be serving this home throughout preflight.
    let (home, cache) = prepare_anchor_storage(&home, &run_dir)?;
    let (archive_sha256, bundle) = crate::commands::upgrade::authenticate_anchor(&cache).await?;
    let approval = AnchorApproval {
        tag: concat!("v", env!("CARGO_PKG_VERSION")).into(),
        version: super::CONTRACT_VERSION,
        journal: super::JOURNAL.into(),
        host: fs::host_id()?,
        sid: platform::current_user_identity()?,
        root,
        home,
        run_dir,
        config,
        verified_ms: crate::model::now_ms(),
        archive_sha256,
        bundle,
    };
    fs::replace_owner_only_file_atomic(
        &cache.join(format!("{}.json", approval.tag)),
        &serde_json::to_vec(&approval)?,
    )?;
    Ok(approval.archive_sha256)
}

fn approve_anchor(entry: &Entry) -> Result<String> {
    anchor_build()?;
    verify_trial_entry(entry)?;
    let pin = &entry.entry;
    let cache = anchor_cache(&entry.run_dir, false)
        .context("run service verify-anchor from the extracted release before enrollment")?;
    let proof: AnchorApproval = serde_json::from_slice(&fs::read_owner_only_file(
        &cache.join(format!("{}.json", pin.tag)),
        65536,
    )?)?;
    proof.check_manifest_binding(entry, crate::model::now_ms())?;
    super::handoff::verify_anchor_bundle(pin, &entry.manifest_digest)?;
    Ok(proof.archive_sha256)
}

// The original archive_sha256 field is an RC handoff grant. Keep proof of a
// fixed release separate so neither old nor new readers can infer that grant.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FixedAnchor {
    archive_sha256: String,
    recover_on_login: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Preparing,
    Registered,
    Removing,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    id: String,
    home: PathBuf,
    config: PathBuf,
    run_dir: PathBuf,
    sid: String,
    entry: SelectionToken,
    manifest_digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    archive_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fixed_anchor: Option<FixedAnchor>,
    phase: Phase,
}

fn action_path(path: &Path) -> Result<String> {
    let text = path.to_str().context("invalid task path")?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    ensure!(
        Path::new(text).is_absolute()
            && !text.starts_with(r"\\")
            && !text.contains(['%', '"', '\0'])
            && !text.contains("$(")
            && text.encode_utf16().count() < 260,
        "scheduled action requires an absolute local path without substitutions"
    );
    Ok(text.to_owned())
}

impl Entry {
    fn recover_on_login(&self) -> bool {
        self.fixed_anchor
            .as_ref()
            .is_some_and(|anchor| anchor.recover_on_login)
    }

    fn approve(&mut self, allow_upgrades: bool, recover_on_login: bool) -> Result<()> {
        if fixed_build() {
            ensure!(
                !allow_upgrades,
                "fixed service anchors cannot opt into managed upgrades"
            );
            self.fixed_anchor = Some(FixedAnchor {
                archive_sha256: approve_anchor(self)?,
                recover_on_login,
            });
        } else {
            ensure!(
                !recover_on_login,
                "login recovery requires a verified fixed service release"
            );
            if allow_upgrades {
                self.archive_sha256 = Some(approve_anchor(self)?);
            }
        }
        Ok(())
    }

    fn save(&self) -> Result<()> {
        fs::replace_owner_only_file_atomic(
            &self.entry.trusted_root.join(INDEX),
            &serde_json::to_vec(self)?,
        )?;
        Ok(())
    }

    fn task(&self) -> Result<Task> {
        ensure!(
            self.id.len() == 64 && self.id.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid enrollment ID"
        );
        Ok(Task {
            name: format!("Telex-{}", self.id),
            sid: self.sid.clone(),
            executable: action_path(&self.entry.target_exe)?,
            directory: action_path(&self.entry.trusted_root)?,
            arguments: format!("daemon activate {}", self.id),
            recover_on_login: self.recover_on_login(),
        })
    }

    fn load(root: &Path) -> Result<Self> {
        let policy = bootstrap::BootstrapPolicy::installed_current(root.to_owned())?;
        let bootstrap::BootstrapPolicy::InstalledCurrent {
            trusted_root: root,
            root_identity,
        } = policy.as_ref()
        else {
            unreachable!()
        };
        let entry: Self =
            serde_json::from_slice(&fs::read_owner_only_file(&root.join(INDEX), 64 * 1024)?)?;
        let tag = Path::new(&entry.entry.tag);
        ensure!(
            entry.entry.trusted_root == *root
                && entry.entry.root_identity == *root_identity
                && tag.file_name() == Some(tag.as_os_str())
                && entry.entry.target_exe
                    == root
                        .join("versions")
                        .join(tag)
                        .join(crate::install::exe_name())
                && entry.sid == platform::current_user_identity()?
                && entry.config.is_absolute()
                && entry.home.is_absolute()
                && entry.run_dir.is_absolute(),
            "conflicting managed installation"
        );
        Ok(entry)
    }

    // A lost image must prevent activation, not withdrawal. Offline cleanup
    // still verifies the root, private scope and exact native task definition.
    fn verify_image(&self) -> Result<()> {
        bootstrap::validate_exact_executable_authority(&self.entry.target_exe)?;
        ensure!(
            bootstrap::file_identity(&self.entry.target_exe)? == self.entry.file_identity,
            "registered image changed"
        );
        Ok(())
    }

    fn verify_paths(&self, paths: &DaemonPaths) -> Result<()> {
        ensure!(
            self.home == paths.singleton.config_root
                && self.config == crate::profiles::config_path()?
                && self.run_dir == paths.run_dir,
            "registration belongs to a different scope"
        );
        Ok(())
    }

    fn verify_scope(&self, paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
        self.verify_paths(paths)?;
        ensure!(
            state.registration.as_ref() == Some(&self.id)
                && state.anchor == self.entry.target_exe
                && self.entry.trusted_root == state.selection.trusted_root,
            "registration does not own this scope"
        );
        Ok(())
    }
}

pub(super) fn verify_index(paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    ensure!(
        state.registration.as_ref() == Some(&entry.id)
            && state.anchor == entry.entry.target_exe
            && paths.singleton.config_root == entry.home
            && entry.entry.protocol_major == paths.singleton.protocol_major
            && state.config == entry.config
            && state.run_dir == entry.run_dir,
        "conflicting registration index"
    );
    Ok(())
}

pub(crate) fn prepare_entry() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 3 || args[0] != "daemon" || args[1] != "activate" {
        return Ok(());
    }
    let exe = canonical_current_exe()?;
    let root =
        crate::install::infer_install_root_from_exe(&exe).context("not an installed entry")?;
    let entry = Entry::load(&root)?;
    entry.verify_image()?;
    ensure!(
        args[2].to_str() == Some(entry.id.as_str()) && exe == entry.entry.target_exe,
        "wrong scheduled entry"
    );
    platform::require_interactive_user()?;
    for (name, _) in std::env::vars_os() {
        let key = name.to_string_lossy().to_ascii_uppercase();
        if key.starts_with("TELEX_") || key.starts_with("COPILOT_") {
            std::env::remove_var(name);
        }
    }
    std::env::set_var("TELEX_HOME", entry.home);
    std::env::set_var("TELEX_CONFIG", entry.config);
    std::env::set_var("TELEX_RUN_DIR", entry.run_dir);
    std::env::set_var(crate::install::INSTALL_ROOT_ENV, root);
    Ok(())
}

pub(super) fn verify_activation(paths: &DaemonPaths, id: &str) -> Result<()> {
    let state = read(paths)?;
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, &state)?;
    verify_demand_scope(&entry, &state)?;
    entry.verify_image()?;
    ensure!(
        entry.phase == Phase::Registered
            && entry.id == id
            && canonical_current_exe()? == entry.entry.target_exe,
        "entry no longer matches registration"
    );
    ensure!(
        entry.task()?.apply(Operation::Inspect)? == State::Enabled,
        "task is missing or disabled"
    );
    Ok(())
}

pub(crate) async fn activate(id: &str) -> Result<()> {
    demand_build()?;
    ensure!(
        std::env::args_os().skip(1).eq(["daemon", "activate", id]),
        "activation requires the exact scheduled arguments"
    );
    let paths = DaemonPaths::current()?;
    let state = read(&paths)?;
    let Some(generation) = activation_generation(&state, id)? else {
        return Ok(());
    };
    require_activation_environment()?;
    supervise(generation, "managed", Some(id)).await?;
    Ok(())
}

// Demand and sign-in run the same task. Neither is an operator start:
// never issue a generation, renew a budget or change either role's intent.
fn activation_generation(state: &Enrollment, id: &str) -> Result<Option<u64>> {
    ensure!(
        state.registration.as_deref() == Some(id),
        "unknown activation"
    );
    Ok((state.running && state.enabled && !state.exhausted).then_some(state.generation))
}

fn indexed(root: &Path) -> Result<bool> {
    match std::fs::symlink_metadata(root.join(INDEX)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(true),
    }
}

pub(crate) fn managed_root(root: &Path) -> Result<bool> {
    if !indexed(root)? {
        reject_orphan(root)?;
        return Ok(false);
    }
    let paths = DaemonPaths::current()?;
    let entry = Entry::load(root)?;
    let state = read(&paths)?;
    entry.verify_scope(&paths, &state)?;
    entry.verify_image()?;
    ensure!(
        entry.phase == Phase::Registered,
        "incomplete service registration"
    );
    if !cfg!(debug_assertions) || entry.archive_sha256.is_some() {
        verify_recovery_task(&paths, &state)?;
        check_handoff_entry(&paths, &state, &state.selection)?;
    }
    Ok(true)
}

pub(super) fn check_handoff_entry(
    paths: &DaemonPaths,
    state: &Enrollment,
    target: &SelectionToken,
) -> Result<Option<String>> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    entry.verify_image()?;
    if !cfg!(debug_assertions) || entry.archive_sha256.is_some() {
        verify_handoff_anchor(&entry)?;
    }
    let caller = canonical_current_exe()?;
    ensure!(
        caller == state.selection.target_exe || caller == entry.entry.target_exe,
        "use the selected CLI or the pinned service entry for managed handoff"
    );
    ensure!(
        target.tag != entry.entry.tag || *target == entry.entry,
        "the pinned anchor cannot be replaced"
    );
    Ok((entry.entry == *target).then_some(entry.manifest_digest))
}

pub(super) fn verify_recovery_task(paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    entry.verify_image()?;
    let expected = if state.enabled {
        State::Enabled
    } else {
        State::Disabled
    };
    ensure!(
        entry.phase == Phase::Registered && entry.task()?.apply(Operation::Inspect)? == expected,
        "the independent recovery task is not ready"
    );
    Ok(())
}

/// An existing child can provide ordinary attendance even when the task
/// cannot activate a replacement. Never use this for switch authorization.
pub(super) fn guard_task_ready(paths: &DaemonPaths, state: &Enrollment) -> Result<bool> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    entry.verify_image()?;
    ensure!(
        state.enabled && state.running && entry.phase == Phase::Registered,
        "managed registration withdrawn"
    );
    guard_inspection(entry.task()?.apply(Operation::Inspect))
}

fn guard_inspection(inspection: Result<State>) -> Result<bool> {
    match inspection {
        Ok(State::Enabled) => Ok(true),
        Ok(State::Disabled) => Ok(false),
        Ok(State::Missing) => anyhow::bail!("managed task missing"),
        Err(error)
            if matches!(
                error.downcast_ref::<crate::daemon::DaemonError>(),
                Some(crate::daemon::DaemonError::Managed {
                    reason: "activation_unconfirmed",
                    ..
                })
            ) =>
        {
            Ok(false)
        }
        Err(error) => Err(error),
    }
}

#[test]
fn guard_inspection_only_tolerates_disabled_or_transient_inspection() {
    assert!(guard_inspection(Ok(State::Enabled)).unwrap());
    assert!(!guard_inspection(Ok(State::Disabled)).unwrap());
    assert!(guard_inspection(Ok(State::Missing)).is_err());
    let failure = |reason| Err(super::refusal(reason, "inspection").into());
    assert!(!guard_inspection(failure("activation_unconfirmed")).unwrap());
    assert!(guard_inspection(failure("task_inspection_failed")).is_err());
    assert!(guard_inspection(anyhow::Result::Err(anyhow::anyhow!("different image"))).is_err());
}

pub(super) fn reserved(paths: &DaemonPaths, executable: &Path) -> Result<bool> {
    // InstalledCurrent callers can be a different executable (e.g. Station).
    // Use the daemon image, not the application or a caller-supplied override.
    let root = match crate::install::infer_install_root_from_exe(executable) {
        Some(root) => root,
        None => crate::install::default_install_root()?,
    };
    reserved_home(
        &root,
        &paths.singleton.config_root,
        paths.singleton.protocol_major,
    )
}

pub(super) fn reserved_home(root: &Path, home: &Path, major: u16) -> Result<bool> {
    if !indexed(root)? {
        return Ok(false);
    }
    let entry = Entry::load(root)?;
    // The singleton is scoped by canonical home, not by its mutable run dir.
    // Preparing and Removing also fence launch until explicit cleanup finishes.
    Ok(entry.entry.protocol_major == major && bootstrap::same_path(&entry.home, home))
}

fn reject_orphan(root: &Path) -> Result<()> {
    let parent = crate::config::telex_home()?.join("managed-runtime");
    if std::fs::symlink_metadata(parent).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    let paths = DaemonPaths::current()?;
    if enrolled(&paths)? {
        let state = super::read_record(&paths)?;
        ensure!(!bootstrap::same_path(root, &state.selection.trusted_root)
            && root.canonicalize()? != state.selection.trusted_root,
            "installation is still enrolled but its index is unavailable; do not switch or collect versions");
    }
    Ok(())
}

pub(crate) fn reject_managed_switch(root: &Path) -> Result<()> {
    ensure!(
        !indexed(root)?,
        "managed runtime: selector changes and cleanup require coordinated handoff"
    );
    reject_orphan(root)
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub fn register_disabled_fixture(root: &Path) -> Result<()> {
    let paths = DaemonPaths::current()?;
    let pin = bootstrap::resolve_installed_current(root)?;
    let _selector = SelectorAdmission::exclusive(&pin.trusted_root)?;
    reject_managed_switch(&pin.trusted_root)?;
    register(&paths, new_entry(&paths, pin)?, None, |_| {
        Ok(State::Disabled)
    })
}

fn proposed(paths: &DaemonPaths, root: &Path) -> Result<Entry> {
    let pin = bootstrap::resolve_installed_current(root)?;
    ensure!(
        canonical_current_exe()? == pin.target_exe,
        "run the installed selected CLI"
    );
    bootstrap::validate_exact_executable_authority(&pin.target_exe)?;
    new_entry(paths, pin)
}

fn new_entry(paths: &DaemonPaths, pin: SelectionToken) -> Result<Entry> {
    let config = crate::profiles::config_path()?;
    ensure!(
        config.is_absolute(),
        "managed configuration must be absolute"
    );
    Ok(Entry {
        id: random_token("task")?[5..].to_owned(),
        home: paths.singleton.config_root.clone(),
        run_dir: paths.run_dir.clone(),
        config,
        manifest_digest: crate::bundle::file_sha256(
            &pin.trusted_root
                .join("versions")
                .join(&pin.tag)
                .join("manifest.json"),
        )?,
        archive_sha256: None,
        fixed_anchor: None,
        entry: pin,
        sid: paths.singleton.user_identity.clone(),
        phase: Phase::Preparing,
    })
}

fn preview_only() -> Result<()> {
    ensure!(
        cfg!(debug_assertions),
        "managed handoff and repair require a validation build"
    );
    Ok(())
}

fn demand_build() -> Result<()> {
    ensure!(
        cfg!(debug_assertions)
            || (cfg!(all(
                target_os = "windows",
                target_arch = "x86_64",
                feature = "sqlite"
            )) && (fixed_anchor_tag(BUILD_TAG) || legacy_trial_build())),
        "demand activation requires a Windows x64 release candidate or qualified 0.4.0"
    );
    Ok(())
}

fn trial_number(tag: &str) -> Option<u64> {
    let n = tag.strip_prefix("v0.4.0-rc.")?;
    if n.starts_with('0') || !n.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    n.parse().ok()
}

fn fixed_anchor_tag(tag: &str) -> bool {
    tag == STABLE_ANCHOR || trial_number(tag).is_some_and(|n| n >= 10)
}

fn fixed_build() -> bool {
    !cfg!(debug_assertions) && fixed_anchor_tag(BUILD_TAG)
}

fn legacy_trial_build() -> bool {
    let tag = if local_trial_build() {
        BUILD_TAG.split_once('+').map_or(BUILD_TAG, |(tag, _)| tag)
    } else {
        BUILD_TAG
    };
    matches!(trial_number(tag), Some(1..=9))
}

fn anchor_build() -> Result<()> {
    if !fixed_build() {
        return handoff_build();
    }
    demand_build()?;
    ensure!(
        cfg!(all(not(debug_assertions), feature = "self-update")),
        "verified enrollment requires a release build with self-update"
    );
    Ok(())
}

pub(crate) fn require_trial_tag(tag: &str) -> Result<()> {
    ensure!(
        trial_number(tag).is_some_and(|rc| rc >= 5),
        "managed handoff requires a numeric v0.4.0-rc.5 or later trial"
    );
    Ok(())
}

pub(crate) fn handoff_build() -> Result<()> {
    ensure!(
        cfg!(feature = "self-update"),
        "managed handoff requires release updates"
    );
    trial_build()
}

fn trial_build() -> Result<()> {
    ensure!(
        cfg!(all(
            not(debug_assertions),
            target_arch = "x86_64",
            feature = "sqlite"
        )),
        "managed handoff requires the Windows x64 release build"
    );
    ensure!(
        !fixed_anchor_tag(BUILD_TAG),
        "fixed service anchors cannot change versions under enrollment"
    );
    require_trial_tag(BUILD_TAG)
}

// An unsigned source trial must occupy its own immutable version slot.
// No CLI flag or runtime environment setting can opt a public binary into it.
fn local_trial_build() -> bool {
    let revision = env!("TELEX_SOURCE_REVISION");
    revision != crate::install::UNKNOWN_BUILD_ID
        && revision == crate::install::BUILD_ID
        && env!("CARGO_PKG_VERSION")
            .split_once("+local.")
            .is_some_and(|(_, id)| id == revision)
}

fn isolated_scope(root: &Path, home: &Path, run: &Path, config: &Path) -> Result<()> {
    let parent = root.parent().context("missing private trial directory")?;
    ensure!(
        root.is_absolute()
            && bootstrap::same_path(root, &parent.join("install"))
            && bootstrap::same_path(home, &parent.join("home"))
            && bootstrap::same_path(run, &parent.join("run"))
            && bootstrap::same_path(config, &parent.join("config.toml")),
        "use isolated install, home, run and config.toml paths under one private trial directory"
    );
    let canonical = fs::open_owner_private_dir(parent)?;
    ensure!(
        bootstrap::same_path(parent, &canonical),
        "redirected trial directory"
    );
    check_config_path(config)
}

fn check_config_path(config: &Path) -> Result<()> {
    if !std::fs::symlink_metadata(config).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        ensure!(
            bootstrap::same_path(config, &config.canonicalize()?),
            "redirected trial configuration"
        );
    }
    Ok(())
}

fn existing_scope(
    root: &Path,
    home: &Path,
    run: &Path,
    config: &Path,
    profile: &Path,
    local: &Path,
) -> Result<()> {
    // Use the OS account folders, not a caller-provided install or home override.
    let expected = local.join("telex");
    let expected_home = profile.join(".telex");
    ensure!(
        bootstrap::same_path(root, &expected)
            && bootstrap::same_path(home, &expected_home)
            && bootstrap::same_path(run, &expected.join("run"))
            && bootstrap::same_path(config, &expected_home.join("config.toml")),
        "existing-user enrollment requires the exact default install, home, run and config paths"
    );
    for dir in [root, home, run] {
        ensure!(
            bootstrap::same_path(dir, &bootstrap::validate_install_root_for_switch(dir)?),
            "redirected existing-user directory"
        );
    }
    check_config_path(config)
}

fn trial_scope(existing: bool, root: &Path, home: &Path, run: &Path, config: &Path) -> Result<()> {
    if !existing {
        return isolated_scope(root, home, run, config);
    }
    existing_scope(
        root,
        home,
        run,
        config,
        &dirs::home_dir().context("unknown user profile")?,
        &dirs::data_local_dir().context("unknown local application data directory")?,
    )
}

fn verify_recorded_layout(root: &Path, home: &Path, run: &Path, config: &Path) -> Result<()> {
    // The two layouts are disjoint. Infer the recorded choice on reactivation,
    // never from a mutable flag or from the requesting shell's defaults.
    trial_scope(
        !root
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case(std::ffi::OsStr::new("install"))),
        root,
        home,
        run,
        config,
    )
}

fn verify_trial_entry(entry: &Entry) -> Result<()> {
    let pin = &entry.entry;
    ensure!(
        pin.package_version == env!("CARGO_PKG_VERSION")
            && pin.tag == concat!("v", env!("CARGO_PKG_VERSION"))
            && pin.build_id == crate::install::BUILD_ID,
        "use the selected versioned executable and its matching launcher"
    );
    verify_recorded_layout(
        &pin.trusted_root,
        &entry.home,
        &entry.run_dir,
        &entry.config,
    )
}

fn verify_handoff_anchor(entry: &Entry) -> Result<()> {
    // The shipped Watcher can demand its matching service but has no updater.
    trial_build()?;
    ensure!(
        entry.phase == Phase::Registered
            && entry.fixed_anchor.is_none()
            && entry
                .archive_sha256
                .as_deref()
                .is_some_and(|s| { s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()) }),
        "missing attested Windows trial enrollment"
    );
    verify_recorded_layout(
        &entry.entry.trusted_root,
        &entry.home,
        &entry.run_dir,
        &entry.config,
    )?;
    super::handoff::verify_release_cli(&entry.entry, &entry.manifest_digest)
}

fn verify_approval(entry: &Entry, selected: &SelectionToken, digest: &str) -> Result<()> {
    ensure!(
        selected.trusted_root == entry.entry.trusted_root
            && selected.root_identity == entry.entry.root_identity,
        "trial root changed"
    );
    if selected.tag == entry.entry.tag {
        ensure!(
            *selected == entry.entry && digest == entry.manifest_digest,
            "anchor changed"
        );
    } else {
        super::handoff::verify_successor(selected, digest)?;
    }
    Ok(())
}

pub(super) fn verify_settled_side(
    paths: &DaemonPaths,
    state: &Enrollment,
    selected: &SelectionToken,
    digest: &str,
) -> Result<()> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    verify_handoff_anchor(&entry)?;
    verify_approval(&entry, selected, digest)
}

fn verify_demand_scope(entry: &Entry, state: &Enrollment) -> Result<()> {
    if let Some(proof) = &entry.fixed_anchor {
        ensure!(fixed_build(), "use the enrolled fixed release");
        demand_build()?;
        verify_trial_entry(entry)?;
        verify_fixed_selection(entry, state, proof)?;
        return Ok(());
    }
    if !cfg!(debug_assertions) {
        demand_build()?;
        ensure!(
            !fixed_anchor_tag(BUILD_TAG),
            "missing fixed release enrollment evidence"
        );
        if entry.archive_sha256.is_some() {
            verify_handoff_anchor(entry)?;
            if let Some(pending) = &state.pending {
                // Recovery owns the writer lock and verifies the side that won.
                // The requester may still be changing current at this point.
                pending.verify_scope(state)?;
            } else {
                ensure!(
                    [&entry.entry, &state.selection].iter().any(|pin| {
                        pin.package_version == env!("CARGO_PKG_VERSION")
                            && pin.build_id == crate::install::BUILD_ID
                    }),
                    "use the selected trial build or the pinned entry"
                );
                verify_approval(entry, &state.selection, &state.selected_digest)?;
                verify_selection(state)?;
            }
            return Ok(());
        }
        verify_trial_entry(entry)?;
        ensure!(
            state.selection == entry.entry && state.pending.is_none(),
            "the Windows RC supports only its original selection without a managed handoff"
        );
    }
    Ok(())
}

fn verify_fixed_selection(entry: &Entry, state: &Enrollment, proof: &FixedAnchor) -> Result<()> {
    ensure!(
        entry.phase == Phase::Registered
            && entry.archive_sha256.is_none()
            && proof.archive_sha256.len() == 64
            && proof.archive_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            && state.selection == entry.entry
            && state.selected_digest == entry.manifest_digest
            && state.pending.is_none(),
        "fixed release enrollment changed or has a pending switch"
    );
    verify_selection(state)?;
    super::handoff::verify_anchor_cli(&entry.entry, &entry.manifest_digest)
}

/// The operator has already drained the portable owner. A late caller must
/// lose this election or prevent selection, never trigger a second drain.
pub(crate) fn admit_offline(
    layout: &crate::install::InstallLayout,
    _selector: &SelectorAdmission,
    expected: &str,
    target: &str,
    record: Option<&Path>,
) -> Result<(SelectionToken, platform::Listener)> {
    demand_build()?;
    reject_managed_switch(&layout.root)?;
    let paths = DaemonPaths::current()?;
    ensure!(!enrolled(&paths)?, "remove the disabled registration first");
    let default = crate::watcher_installation::Installation::path(None)?;
    ensure!(
        !fs::path_present(&default)?
            || record.is_some_and(|path| bootstrap::same_path(path, &default)),
        "offline trial switch requires --watcher-record naming the stopped default installation"
    );
    let from = bootstrap::resolve_installed_current(&layout.root)?;
    ensure!(
        from.tag == expected && expected != target,
        "selection changed or already at target"
    );
    let to = bootstrap::managed_target(layout, target)?;
    let caller = canonical_current_exe()?;
    let entry = if caller == to.target_exe {
        verify_consumer_environment(&to, &to)?;
        to
    } else {
        ensure!(caller == from.target_exe, "run the pinned trial entry");
        from.clone()
    };
    verify_trial_entry(&new_entry(&paths, entry)?)?;
    let endpoint = platform::Listener::bind(&paths.endpoint)
        .context("endpoint busy; selection unchanged, do not drain a late peer")?;
    Ok((from, endpoint))
}

// Neither the bridge's fixed launcher nor a shell hook may fall through to
// a legacy binary. Inspect paths and bytes without running a PATH candidate.
fn verify_launchers(
    selection: &SelectionToken,
    bridge_root: &Path,
    search_path: &std::ffi::OsStr,
) -> Result<()> {
    let launcher = verified_launcher_path(selection, bridge_root, search_path)?;
    ensure!(
        crate::bundle::file_sha256(&launcher)? == crate::bundle::file_sha256(&selection.target_exe)?,
        "refresh the versioned launcher before enrollment; legacy launchers cannot honor withdrawal"
    );
    Ok(())
}

fn verified_launcher_path(
    selection: &SelectionToken,
    bridge_root: &Path,
    search_path: &std::ffi::OsStr,
) -> Result<PathBuf> {
    let layout = crate::install::layout_for_root(&selection.trusted_root);
    let launcher = layout.bin_dir.join(crate::install::exe_name());
    ensure!(
        bootstrap::validate_install_root_for_switch(bridge_root)? == layout.root,
        "bridge launcher belongs to a different installation"
    );
    bootstrap::validate_exact_executable_authority(&launcher)?;
    for dir in std::env::split_paths(search_path) {
        ensure!(
            dir.is_absolute() && !dir.to_string_lossy().starts_with(r"\\"),
            "unverifiable PATH entry before the managed launcher"
        );
        for name in [
            "telex",
            "telex.ps1",
            "telex.com",
            "telex.cmd",
            "telex.bat",
            "telex.exe",
        ] {
            let candidate = dir.join(name);
            if candidate.try_exists()? {
                ensure!(
                    bootstrap::same_path(&candidate.canonicalize()?, &launcher),
                    "put this installation's bin directory ahead of other Telex commands on PATH"
                );
                return Ok(launcher);
            }
        }
    }
    Err(anyhow::anyhow!("managed launcher missing from PATH"))
}

#[cfg(windows)]
async fn refresh_launcher(
    paths: &DaemonPaths,
    root: &Path,
    expected: &str,
    version: &str,
    old_hash: &str,
    new_hash: &str,
) -> Result<()> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;

    let _selector = SelectorAdmission::exclusive_async(root.to_owned()).await?;
    reject_managed_switch(root)?;
    ensure!(!enrolled(paths)?, "remove the disabled registration first");
    verify_recorded_layout(
        root,
        &paths.singleton.config_root,
        &paths.run_dir,
        &crate::profiles::config_path()?,
    )?;
    let current = bootstrap::resolve_installed_current(root)?;
    ensure!(current.tag == expected, "current selection changed");
    let source = bootstrap::managed_target(&crate::install::layout_for_root(root), version)?;
    if source != current {
        ensure!(
            canonical_current_exe()? == source.target_exe,
            "run the staged RC directly"
        );
        verify_trial_entry(&new_entry(paths, source.clone())?)?;
    }
    let launcher = verified_launcher_path(
        &source,
        &crate::install::default_install_root()?,
        &std::env::var_os("PATH").context("missing PATH")?,
    )?;
    let bytes = std::fs::read(&source.target_exe)?;
    ensure!(
        fs::sha256_hex(&bytes).eq_ignore_ascii_case(new_hash),
        "source hash mismatch"
    );
    // Require exclusive write access to detect a mapped image without truncating it.
    // MoveFileEx needs the handle closed. Keep selector admission through readback.
    let mut held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .share_mode(0)
        .open(&launcher)
        .context("launcher busy or not writable; leave the selection unchanged")?;
    let mut original = Vec::new();
    held.read_to_end(&mut original)?;
    ensure!(
        fs::sha256_hex(&original).eq_ignore_ascii_case(old_hash),
        "launcher hash mismatch"
    );
    drop(held);
    if original != bytes {
        fs::replace_owner_only_file_atomic(&launcher, &bytes)?;
    }
    bootstrap::validate_exact_executable_authority(&launcher)?;
    ensure!(
        crate::bundle::file_sha256(&launcher)?.eq_ignore_ascii_case(new_hash),
        "launcher replacement unconfirmed"
    );
    Ok(())
}

fn verify_consumer_environment(selection: &SelectionToken, anchor: &SelectionToken) -> Result<()> {
    require_background_profiles(&crate::profiles::load()?)?;
    ensure!(
        selection.build_id == crate::install::BUILD_ID
            || (anchor.build_id == crate::install::BUILD_ID
                && canonical_current_exe()? == anchor.target_exe),
        "selected build does not match this CLI"
    );
    let bridge_root = crate::install::default_install_root()?;
    verify_launchers(
        anchor,
        &bridge_root,
        &std::env::var_os("PATH").context("missing PATH")?,
    )
}

fn verify_consumers(
    selection: &SelectionToken,
    anchor: &SelectionToken,
    enrolled: Option<&watcher::Role>,
) -> Result<()> {
    verify_consumer_environment(selection, anchor)?;
    let record = crate::watcher_installation::Installation::path(None)?;
    // An enrolled role verifies its own record and program before launch.
    // A separate default registry still needs the legacy consumer check.
    if enrolled.is_some_and(|role| bootstrap::same_path(&role.path, &record)) {
        return Ok(());
    }
    if !std::fs::symlink_metadata(&record).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
    {
        let installation = crate::watcher_installation::Installation::read(Some(&record))?;
        ensure!(
            bootstrap::same_path(&installation.record.install_root, &selection.trusted_root)
                && installation.record.managed.is_some()
                && installation.record.follows_bundle(&selection.tag)?,
            "use the selected bundled v2 Watcher or isolate the legacy registry before enrollment"
        );
    }
    Ok(())
}

fn require_background_profiles(config: &crate::profiles::ConfigFile) -> Result<()> {
    ensure!(!config.backends.values().any(|p| p.password_env.is_some()),
        "scheduled activation cannot guarantee password_env availability; isolate these profiles in a private portable scope");
    Ok(())
}

async fn install(
    paths: &DaemonPaths,
    root: &Path,
    record: Option<PathBuf>,
    trial: bool,
    allow_upgrades: bool,
    recover_on_login: bool,
) -> Result<()> {
    platform::require_interactive_user()?;
    let _selector = SelectorAdmission::exclusive_async(root.to_owned()).await?;
    reject_managed_switch(root)?;
    let mut entry = proposed(paths, root)?;
    if trial {
        verify_trial_entry(&entry)?;
    }
    entry.approve(allow_upgrades, recover_on_login)?;
    crate::commands::watcher_handoff::switch::Switch::check_pending(
        &crate::install::layout_for_root(root),
        record.as_deref(),
    )?;
    verify_consumers(&entry.entry, &entry.entry, None)?;
    let watcher = match record {
        Some(path) => {
            let program = entry
                .entry
                .target_exe
                .parent()
                .context("missing bundle directory")?
                .join(crate::bundle::WATCHER_DIRECTORY)
                .join(crate::bundle::watcher_name());
            let _witness = bootstrap::open_windows_witness(&program)?;
            if entry.fixed_anchor.is_some() {
                super::handoff::verify_anchor_bundle(&entry.entry, &entry.manifest_digest)?;
            } else if allow_upgrades {
                super::handoff::verify_approved_bundle(&entry.entry, &entry.manifest_digest)?;
            } else if !cfg!(debug_assertions) && !local_trial_build() {
                crate::bundle::verify_signature(&entry.entry.target_exe)?;
                crate::bundle::verify_signature(&program)?;
            }
            Some(watcher::Role::enroll(path, root, &entry.entry.tag).await?)
        }
        None => None,
    };
    register(paths, entry, watcher, |task| {
        task.apply(Operation::CreateDisabled)
    })
}

fn register(
    paths: &DaemonPaths,
    mut entry: Entry,
    watcher: Option<watcher::Role>,
    create: impl FnOnce(&Task) -> Result<State>,
) -> Result<()> {
    let task = entry.task()?;
    // Hold the existing endpoint exclusion across the portable-to-managed
    // boundary. A live owner is never implicitly adopted or drained.
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    ensure!(
        !enrolled(paths)?,
        "enrollment already exists; inspect service status"
    );
    // Publish the recovery index first. A partial registration must fence
    // portable launch even if the caller disappears before creating the scope.
    entry.save()?;
    let dir = super::create_directory(paths)?;
    let _lock = transition(paths)?;
    let state = Enrollment {
        version: super::CONTRACT_VERSION,
        journal: super::JOURNAL.to_owned(),
        generation: 1,
        host: fs::host_id()?,
        scope: paths.singleton.material(),
        run_dir: paths.run_dir.clone(),
        config: entry.config.clone(),
        selection: entry.entry.clone(),
        selected_digest: entry.manifest_digest.clone(),
        anchor: entry.entry.target_exe.clone(),
        pending: None,
        last_switch: None,
        succession: None,
        running: false,
        enabled: false,
        exhausted: false,
        agent_reset_used: false,
        last_failure: None,
        starts: 0,
        child: None,
        supervisor: None,
        permit: None,
        registration: Some(entry.id.clone()),
        watcher,
    };
    fs::replace_owner_only_file_atomic(&dir.join(super::RECORD), &serde_json::to_vec(&state)?)?;
    drop(_lock);
    confirm_registration(create(&task))?;
    entry.phase = Phase::Registered;
    entry.save()
}

fn confirm_registration(observed: Result<State>) -> Result<()> {
    let observed = observed.context(
        "registration unconfirmed; inspect service status and remove the incomplete enrollment",
    )?;
    ensure!(
        observed == State::Disabled,
        "registration not confirmed disabled"
    );
    Ok(())
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub fn set_fixture_intent(generation: u64, enabled: bool) -> Result<u64> {
    let cmd = if enabled {
        ServiceCmd::Enable
    } else {
        ServiceCmd::Disable
    };
    change_intent(&DaemonPaths::current()?, None, generation, &cmd)
}

fn change_intent(
    paths: &DaemonPaths,
    entry: Option<&Entry>,
    expected: u64,
    cmd: &ServiceCmd,
) -> Result<u64> {
    let enabled = match cmd {
        ServiceCmd::Enable | ServiceCmd::Start { .. } => true,
        ServiceCmd::Disable => false,
        _ => anyhow::bail!("not a service intent change"),
    };
    // A publishing child holds the transition lock through its capability
    // write. Disable is a withdrawal, not a short peer-connect attempt.
    let _lock = if enabled {
        transition(paths)?
    } else {
        super::transition_until(paths, Instant::now() + Duration::from_secs(10))?
    };
    let mut state = read(paths)?;
    if let Some(entry) = entry {
        entry.verify_scope(paths, &state)?;
    } else {
        ensure!(state.registration.is_none(), "not a test fixture");
    }
    ensure!(
        state.generation == expected,
        "newer service intent superseded this request"
    );
    check_agent_start(&state, cmd)?;
    // A fresh generation does not entitle another agent to reset the same
    // unresolved crash loop. A stable child or an operator can clear it.
    state.agent_reset_used = matches!(
        cmd,
        ServiceCmd::Start {
            expect_generation: Some(_)
        }
    );
    state.generation = state
        .generation
        .checked_add(1)
        .context("generation overflow")?;
    state.enabled = enabled;
    state.running = enabled;
    state.succession = None;
    state.permit = None;
    state.supervisor = None;
    if let Some(role) = &mut state.watcher {
        role.permit = None;
    }
    state.starts = 0;
    state.exhausted = false;
    state.last_failure = None;
    save(paths, &state)?;
    Ok(state.generation)
}

pub(super) fn live_supervisor(state: &Enrollment) -> Option<(u32, u64)> {
    state.supervisor.filter(|&(pid, start)| {
        crate::session_watch::capture_process_start_time(pid) == Some(start)
    })
}

fn require_activation_environment() -> Result<()> {
    #[cfg(windows)]
    demand_build()?;
    #[cfg(not(windows))]
    preview_only()?;
    platform::require_interactive_user()
        .map_err(|e| super::refusal("activation_host_ineligible", e))?;
    crate::profiles::load()
        .and_then(|config| require_background_profiles(&config))
        .map_err(|e| super::refusal("activation_profile_unavailable", e))?;
    Ok(())
}

pub(super) fn run_task(task: &Task) -> Result<()> {
    require_activation_environment()?;
    #[cfg(windows)]
    if !cfg!(debug_assertions) {
        let entry = Entry::load(Path::new(&task.directory))?;
        let paths = DaemonPaths::current()?;
        let state = read(&paths)?;
        entry.verify_scope(&paths, &state)?;
        verify_demand_scope(&entry, &state)?;
        ensure!(
            entry.task()?.name == task.name,
            "registration changed before demand"
        );
    }
    task.apply(Operation::Run)?;
    Ok(())
}

pub(super) fn demand(
    paths: &DaemonPaths,
    state: &Enrollment,
    run: impl FnOnce(&Task) -> Result<()>,
) -> crate::daemon::Result<bool> {
    active(state, state.generation)?;
    let task = {
        // Offline settlement, repair and rollback hold the same election
        // as supervision. Do not queue a task against their temporary gap.
        let _owner = match lock(paths, "owner.lock") {
            Err(crate::daemon::DaemonError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::WouldBlock =>
            {
                return Ok(false)
            }
            other => other?,
        };
        let now = read(paths)?;
        active(&now, state.generation)?;
        verify_selection(&now)?;
        demand_task(paths, &now).map_err(|e| super::refusal("conflicting_enrollment", e))?
    };
    // The scheduled entry rechecks withdrawal under the election and
    // transition locks. Never call Enable or reset a budget from a client.
    run(&task).map_err(|e| match e.downcast::<crate::daemon::DaemonError>() {
        Ok(error) => error,
        Err(error) => super::refusal("conflicting_enrollment", error),
    })?;
    Ok(true)
}

pub(super) fn verify_selection(state: &Enrollment) -> crate::daemon::Result<()> {
    let pin = &state.selection;
    let selected = bootstrap::resolve_installed_current(&pin.trusted_root)
        .map_err(|e| super::refusal("selection_unverified", e))?;
    let manifest = pin
        .trusted_root
        .join("versions")
        .join(&pin.tag)
        .join("manifest.json");
    if selected != *pin
        || crate::bundle::file_sha256(&manifest)
            .map_err(|e| super::refusal("selection_unverified", e))?
            != state.selected_digest
    {
        return Err(super::refusal(
            "selection_unverified",
            "installed selection changed",
        ));
    }
    Ok(())
}

fn demand_task(paths: &DaemonPaths, state: &Enrollment) -> Result<Task> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    entry.verify_image()?;
    ensure!(
        state.enabled && entry.phase == Phase::Registered,
        "verify the enabled registration and selected version before activation"
    );
    entry.task()
}

pub(super) async fn probe(state: &Enrollment) -> crate::daemon::Result<()> {
    use crate::daemon::{DaemonError, CONNECT_ATTEMPT_TIMEOUT};
    let selection = &state.selection;
    tokio::time::timeout(CONNECT_ATTEMPT_TIMEOUT, async {
        let _admission = SelectorAdmission::shared_async(selection.trusted_root.clone())
            .await
            .map_err(|e| super::refusal("selection_unverified", e))?;
        verify_selection(state)?;
        crate::daemon::connect_existing_with_selection("managed", selection).await?;
        Ok(())
    })
    .await
    .map_err(|_| DaemonError::Timeout("service handshake timed out".into()))?
}

fn native_failure(native: &Result<State>, enabled: bool) -> Option<&'static str> {
    match native {
        Err(error) => match error.downcast_ref::<crate::daemon::DaemonError>() {
            Some(crate::daemon::DaemonError::Managed { reason, .. }) => Some(*reason),
            _ => Some("conflicting_enrollment"),
        },
        Ok(State::Disabled) if enabled => Some("task_disabled"),
        Ok(State::Enabled) if !enabled => Some("conflicting_enrollment"),
        Ok(State::Missing) => Some("conflicting_enrollment"),
        _ => None,
    }
}

async fn report(
    state: &Enrollment,
    phase: &Phase,
    native: Result<State>,
    verified_image: bool,
) -> (serde_json::Value, i32) {
    use crate::daemon::DaemonError;
    let (readiness, failure) = match probe(state).await {
        Ok(()) => ("authenticated", None),
        Err(DaemonError::NotRunning(_)) => ("not_running", None),
        Err(DaemonError::Timeout(_)) => ("timeout", Some("handshake_timeout")),
        Err(DaemonError::Managed { reason, .. }) => ("unverified", Some(reason)),
        Err(DaemonError::Unauthorized(_) | DaemonError::Bootstrap(_)) => {
            ("unverified", Some("peer_mismatch"))
        }
        Err(_) => ("unverified", Some("unverified_peer")),
    };
    let task = match &native {
        Ok(state) => format!("{state:?}"),
        Err(_) => "Unverified".into(),
    };
    let failure = if !verified_image || *phase != Phase::Registered {
        Some("conflicting_enrollment")
    } else {
        native_failure(&native, state.enabled)
            .or_else(|| state.pending.as_ref().map(super::handoff::Pending::reason))
            .or(failure)
    };
    let exit = i32::from(failure.is_some());
    let due = failure.is_none()
        && state.enabled
        && state.running
        && !state.exhausted
        && state.pending.is_none()
        && live_supervisor(state).is_none();
    let mut managed = super::describe(state);
    if let Some(role) = &state.watcher {
        if state.pending.is_none() {
            let check = role.installation();
            managed["watcher"]["verified"] = json!(check.is_ok());
            if let Err(component) = check {
                managed["watcher"]["reason"] = json!("watcher_unverified");
                managed["watcher"]["detail"] = json!(component);
                managed["watcher"]["startup_confirmed"] = json!(false);
            }
        }
    }
    (
        json!({
            "mode":"managed", "reason":failure.or_else(|| super::launch_blocker(state)).or(due.then_some("activation_due")),
            "activation_due":due,
            "task":task, "registration":phase, "entry_verified":verified_image,
            "managed":managed, "readiness":readiness,
            "authenticated":readiness == "authenticated",
        }),
        exit,
    )
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub async fn fixture_service_status() -> Result<(serde_json::Value, i32)> {
    let state = read(&DaemonPaths::current()?)?;
    ensure!(state.registration.is_none(), "not a test fixture");
    let native = if state.enabled {
        State::Enabled
    } else {
        State::Disabled
    };
    Ok(report(&state, &Phase::Registered, Ok(native), true).await)
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub async fn wait_fixture_ready(generation: u64, demand: impl FnMut() -> Result<()>) -> Result<()> {
    let paths = DaemonPaths::current()?;
    ensure!(read(&paths)?.registration.is_none(), "not a test fixture");
    wait_ready(&paths, generation, demand).await
}

async fn wait_ready(
    paths: &DaemonPaths,
    generation: u64,
    mut demand: impl FnMut() -> Result<()>,
) -> Result<()> {
    use crate::daemon::DaemonError;
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut next_run = Instant::now();
    loop {
        ensure!(
            Instant::now() < deadline,
            "startup unconfirmed; inspect service status"
        );
        let state = read(paths)?;
        active(&state, generation)?;
        if let Some(owner) = live_supervisor(&state) {
            match probe(&state).await {
                Ok(()) => {
                    let current = read(paths)?;
                    active(&current, generation)?;
                    if live_supervisor(&current) == Some(owner)
                        && current
                            .child
                            .as_ref()
                            .zip(state.child.as_ref())
                            .is_some_and(|(after, before)| after.instance == before.instance)
                    {
                        return Ok(());
                    }
                }
                Err(
                    DaemonError::NotRunning(_)
                    | DaemonError::Timeout(_)
                    | DaemonError::PeerCapabilityPending(_),
                ) => {}
                Err(error) => return Err(error.into()),
            }
        } else if Instant::now() >= next_run {
            demand()?;
            next_run = Instant::now() + Duration::from_secs(1);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn check_agent_start(state: &Enrollment, cmd: &ServiceCmd) -> Result<()> {
    if let ServiceCmd::Start {
        expect_generation: Some(expected),
    } = cmd
    {
        if !state.enabled || !state.running {
            return Err(super::refusal(
                "desired_stopped",
                "agent recovery cannot reverse withdrawal",
            )
            .into());
        }
        if state.generation != *expected {
            return Err(super::refusal("superseded", "inspect service status again").into());
        }
        if state.exhausted && state.agent_reset_used {
            return Err(super::refusal(
                "agent_recovery_exhausted",
                "request operator intervention; do not retry startup",
            )
            .into());
        }
    }
    Ok(())
}

fn verify_start_candidate(state: &Enrollment, anchor: &SelectionToken) -> Result<()> {
    verify_selection(state)?;
    verify_consumers(&state.selection, anchor, state.watcher.as_ref())
}

pub(super) fn verify_switch_consumers(paths: &DaemonPaths, state: &Enrollment) -> Result<()> {
    let entry = Entry::load(&state.selection.trusted_root)?;
    entry.verify_scope(paths, state)?;
    verify_start_candidate(state, &entry.entry)
}

async fn settle_for_start(paths: &DaemonPaths, observed: &Enrollment) -> Result<Enrollment> {
    // supervisor is cleared between settlement and readiness. Exclude both
    // the incumbent and a new election through the entire writer handoff.
    let _owner = match lock(paths, "owner.lock") {
        Err(crate::daemon::DaemonError::Io { source, .. })
            if source.kind() == std::io::ErrorKind::WouldBlock =>
        {
            return Err(super::refusal("switch_pending", "managed owner settling handoff").into())
        }
        other => other?,
    };
    let state = read(paths)?;
    ensure!(
        state.generation == observed.generation
            && state.registration == observed.registration
            && state.pending == observed.pending,
        "pending handoff changed before service start"
    );
    super::handoff::recover(paths).await?;
    Ok(read(paths)?)
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub async fn guarded_fixture_start(
    generation: u64,
    demand: impl FnMut() -> Result<()>,
) -> Result<()> {
    let paths = DaemonPaths::current()?;
    let state = read(&paths)?;
    ensure!(
        state.registration.is_none() && state.anchor == state.selection.target_exe,
        "not a primary-selection test fixture"
    );
    let cmd = ServiceCmd::Start {
        expect_generation: Some(generation),
    };
    check_agent_start(&state, &cmd)?;
    let state = if state.pending.is_some() {
        settle_for_start(&paths, &state).await?
    } else {
        state
    };
    check_agent_start(&state, &cmd)?;
    verify_start_candidate(&state, &state.selection)?;
    wait_ready(&paths, generation, demand).await
}

fn start(paths: &DaemonPaths, entry: &Entry, state: &Enrollment, cmd: &ServiceCmd) -> Result<u64> {
    let enable = matches!(cmd, ServiceCmd::Enable);
    entry.verify_image()?;
    ensure!(
        entry.phase == Phase::Registered,
        "remove the incomplete enrollment before trying again"
    );
    require_activation_environment()?;
    verify_start_candidate(state, &entry.entry)?;
    let task = entry.task()?;
    let observed = task.apply(Operation::Inspect)?;
    if enable && observed == State::Disabled {
        task.apply(Operation::Enable)?;
    } else if observed == State::Disabled {
        return Err(super::refusal(
            "task_disabled",
            "verified task disabled; do not retry demand",
        )
        .into());
    } else {
        ensure!(
            observed == State::Enabled && (enable || state.enabled),
            "use service enable for a disabled registration"
        );
    }
    let generation = if state.running && !state.exhausted {
        state.generation
    } else {
        change_intent(paths, Some(entry), state.generation, cmd)?
    };
    Ok(generation)
}

fn remove(
    paths: &DaemonPaths,
    mut entry: Entry,
    delete: impl FnOnce(&Task) -> Result<State>,
) -> Result<()> {
    entry.verify_paths(paths)?;
    let _endpoint = platform::Listener::bind(&paths.endpoint)?;
    let dir = directory(paths);
    let present = enrolled(paths)?;
    let guards = if present {
        Some((lock(paths, "owner.lock")?, transition(paths)?))
    } else {
        None
    };
    let record = dir.join(super::RECORD);
    let has_record = present && fs::path_present(&record)?;
    if has_record {
        let state = read(paths)?;
        entry.verify_scope(paths, &state)?;
        ensure!(
            !state.enabled && !state.running,
            "disable the service before removal"
        );
        ensure!(state.pending.is_none(), "managed handoff is unresolved");
        ensure!(
            state.watcher.as_ref().is_none_or(watcher::Role::stopped),
            "Watcher exit unconfirmed"
        );
        ensure!(
            state.child.as_ref().is_none_or(|c| {
                crate::session_watch::process_exited_with_start_time(c.pid, c.started)
            }),
            "daemon exit unconfirmed"
        );
    } else {
        ensure!(
            entry.phase != Phase::Registered,
            "missing enrollment record"
        );
    }
    ensure!(
        delete(&entry.task()?)? == State::Missing,
        "task removal not confirmed"
    );
    entry.phase = Phase::Removing;
    entry.save()?;
    if has_record {
        std::fs::remove_file(record)?;
    }
    drop(guards);
    if present {
        for name in ["owner.lock", "transition.lock"] {
            std::fs::remove_file(dir.join(name))?;
        }
        std::fs::remove_dir(&dir)?;
    }
    std::fs::remove_file(entry.entry.trusted_root.join(INDEX))?;
    Ok(())
}

#[cfg(all(debug_assertions, feature = "sqlite"))]
pub fn remove_disabled_fixture() -> Result<()> {
    let paths = DaemonPaths::current()?;
    let mut state = read(&paths)?;
    let root = state.selection.trusted_root.clone();
    ensure!(
        state.registration.is_none()
            && !indexed(&root)?
            && !state.enabled
            && !state.running
            && state.anchor == state.selection.target_exe,
        "not a disabled fixture on its original selection"
    );
    // The foreground fixture has no scheduler index. Bind a synthetic one
    // only for the production removal check, with a fake native delete.
    let mut entry = new_entry(&paths, bootstrap::resolve_installed_current(&root)?)?;
    entry.phase = Phase::Registered;
    state.registration = Some(entry.id.clone());
    entry.save()?;
    save(&paths, &state)?;
    remove(&paths, entry, |_| Ok(State::Missing))
}

// An intact scope can revoke permission without the installation index.
// A live child still requires independent capability, image and process proofs.
fn withdraw_without_index(paths: &DaemonPaths, disable: bool) -> Result<Option<u64>> {
    let _lock = super::transition_until(paths, Instant::now() + Duration::from_secs(10))?;
    let mut state = read(paths)?;
    if state.registration.is_none() || verify_index(paths, &state).is_ok() {
        return Ok(None);
    }
    if disable {
        state.enabled = false;
    }
    super::revoke_launch(paths, &mut state)?;
    Ok(Some(state.generation))
}

pub(crate) async fn run(ctx: &Ctx, cmd: ServiceCmd) -> Result<i32> {
    let scope_check = match &cmd {
        #[cfg(feature = "self-update")]
        ServiceCmd::VerifyAnchor { existing_user } => {
            let digest = verify_anchor(*existing_user).await?;
            emit(
                ctx.fmt,
                &json!({"verified_anchor":true, "archive_sha256":digest,
                "tag":concat!("v", env!("CARGO_PKG_VERSION")), "valid_hours":24}),
                || {
                    println!(
                        "Verified signed anchor for enrollment within 24 hours; service unchanged."
                    )
                },
            );
            return Ok(0);
        }
        #[cfg(windows)]
        ServiceCmd::RefreshLauncher { .. } => {
            demand_build()?;
            None
        }
        ServiceCmd::Install {
            experimental_windows,
            existing_user,
            ..
        } => {
            demand_build()?;
            ensure!(
                cfg!(debug_assertions) || *experimental_windows,
                "experimental enrollment requires service install --experimental-windows"
            );
            experimental_windows.then_some(*existing_user)
        }
        ServiceCmd::Preview { existing_user, .. } => {
            demand_build()?;
            (*existing_user || fixed_build()).then_some(*existing_user)
        }
        ServiceCmd::Enable | ServiceCmd::Start { .. } | ServiceCmd::WatcherStart => {
            demand_build()?;
            None
        }
        ServiceCmd::Settle if handoff_build().is_ok() => None,
        ServiceCmd::Settle | ServiceCmd::RepairManifest { .. } => {
            preview_only()?;
            None
        }
        _ => None,
    };
    if let Some(existing) = scope_check {
        trial_scope(
            existing,
            &crate::install::default_install_root()?,
            &crate::config::telex_home()?,
            &crate::daemon::resolved_runtime_dir()?,
            &crate::profiles::config_path()?,
        )?;
    }
    let paths = DaemonPaths::current()?;
    if matches!(cmd, ServiceCmd::Status) {
        let Some(managed) = super::status(&paths)? else {
            emit(
                ctx.fmt,
                &json!({"mode":"portable", "registration":"records_absent", "task":"Unverified"}),
                || println!("Portable scope; no enrollment records. Native tasks not inspected."),
            );
            return Ok(0);
        };
        if let Some(exit) = super::report_conflict(ctx.fmt, &managed) {
            return Ok(exit);
        }
    }
    if matches!(cmd, ServiceCmd::Stop | ServiceCmd::Disable)
        && read(&paths).is_ok_and(|s| s.registration.is_some() && verify_index(&paths, &s).is_err())
    {
        if let Some(generation) =
            withdraw_without_index(&paths, matches!(cmd, ServiceCmd::Disable))?
        {
            let state = read(&paths)?;
            let mut exited = None;
            if state.child.is_some() {
                let drain = super::handoff::drain(
                    &paths,
                    &state.selection,
                    super::handoff::Drain::Withdrawn(generation),
                    Duration::from_secs(10),
                )
                .await;
                match drain {
                    Ok(()) => exited = Some(true),
                    Err(error) => {
                        eprintln!("Managed withdrawal recorded; child exit unconfirmed: {error}")
                    }
                }
            }
            emit(
                ctx.fmt,
                &json!({
                    "mode":"unknown","reason":"unverified_index","withdrawn":true,
                    "generation":generation,"task":"Unverified","exited":exited
                }),
                || {
                    println!("Restart permission withdrawn; native task unverified. Child exit confirmed: {}", exited.is_some())
                },
            );
            return Ok(1);
        }
    }
    let layout = crate::install::current_layout()?;
    let root = bootstrap::validate_install_root_for_switch(&layout.root)?;
    // Release before waiting for readiness so service stop can supersede start.
    let operator = if matches!(cmd, ServiceCmd::Preview { .. } | ServiceCmd::Status) {
        None
    } else {
        Some(fs::try_acquire_owner_private_advisory_lock(
            &root.join("managed-operator.lock"),
        )?)
    };
    match cmd {
        #[cfg(windows)]
        ServiceCmd::RefreshLauncher {
            expect_current,
            version,
            expect_sha256,
            source_sha256,
        } => {
            refresh_launcher(
                &paths,
                &root,
                &expect_current,
                &version,
                &expect_sha256,
                &source_sha256,
            )
            .await?;
            emit(
                ctx.fmt,
                &json!({"launcher_verified":true,"current":expect_current,"launcher_version":version}),
                || println!("Launcher verified against {version}; selection unchanged"),
            );
            return Ok(0);
        }
        ServiceCmd::Preview {
            existing_user,
            allow_upgrades,
            recover_on_login,
        } => {
            let mut entry = proposed(&paths, &root)?;
            let fixed = fixed_build();
            if existing_user || allow_upgrades || fixed {
                platform::require_interactive_user()?;
                reject_managed_switch(&root)?;
                verify_trial_entry(&entry)?;
                verify_consumers(&entry.entry, &entry.entry, None)?;
            }
            entry.approve(allow_upgrades, recover_on_login)?;
            let task = entry.task()?;
            emit(
                ctx.fmt,
                &json!({"executable":task.executable,"interactive":true,"activation":"on_demand",
                    "recover_on_login":task.recover_on_login,"allow_upgrades":allow_upgrades}),
                || {
                    println!(
                        "Current user, on demand: {}. Login recovery: {recover_on_login}. Managed upgrades: {allow_upgrades}",
                        task.executable
                    );
                },
            );
            return Ok(0);
        }
        ServiceCmd::Install {
            watcher_record,
            experimental_windows,
            allow_upgrades,
            recover_on_login,
            ..
        } => {
            install(
                &paths,
                &root,
                watcher_record,
                experimental_windows,
                allow_upgrades,
                recover_on_login,
            )
            .await?;
            emit(
                ctx.fmt,
                &json!({"success":true,"allow_upgrades":allow_upgrades,"recover_on_login":recover_on_login}),
                || {
                    println!("Registered disabled demand task. Login recovery: {recover_on_login}. Managed upgrades: {allow_upgrades}")
                },
            );
            return Ok(0);
        }
        ServiceCmd::RepairManifest { from } => {
            super::handoff::repair_manifest(&paths, &root, &from).await?;
            emit(
                ctx.fmt,
                &json!({"manifest_restored":true, "authenticated":false}),
                || println!("Verified manifest restored. Service remains stopped."),
            );
            return Ok(0);
        }
        ServiceCmd::Settle => {
            if !cfg!(debug_assertions) {
                let entry = Entry::load(&root)?;
                let state = read(&paths)?;
                entry.verify_scope(&paths, &state)?;
                verify_demand_scope(&entry, &state)?;
                ensure!(
                    canonical_current_exe()? == state.anchor,
                    "use the pinned entry for settlement"
                );
            }
            let outcome = super::handoff::settle_offline(&paths, &root).await?;
            emit(ctx.fmt, &outcome, || {
                println!("Handoff settled offline. Service intent unchanged.")
            });
            return Ok(0);
        }
        ServiceCmd::Remove { restore_portable } => {
            ensure!(restore_portable, "explicit --restore-portable required");
            let _selector = SelectorAdmission::exclusive_async(root.clone()).await?;
            remove(&paths, Entry::load(&root)?, |task| {
                task.apply(Operation::Remove)
            })?;
        }
        _ => {
            if matches!(cmd, ServiceCmd::Disable) && super::read_record(&paths).is_err() {
                // The independent private index and native definition can
                // authorize disabling the task, never stopping a guessed PID.
                let entry = Entry::load(&root)?;
                entry.verify_paths(&paths)?;
                entry.task()?.apply(Operation::Disable)?;
                return Err(super::refusal("conflicting_enrollment",
                    "verified task disabled; damaged enrollment preserved, process exit unconfirmed").into());
            }
            let mut state = read(&paths)?;
            check_agent_start(&state, &cmd)?;
            #[cfg(all(debug_assertions, feature = "sqlite"))]
            if state.registration.is_none() && matches!(cmd, ServiceCmd::Stop | ServiceCmd::Disable)
            {
                if matches!(cmd, ServiceCmd::Disable) {
                    change_intent(&paths, None, state.generation, &cmd)?;
                }
                return crate::commands::daemon::service_stop(ctx).await;
            }
            let entry = Entry::load(&root)?;
            entry.verify_scope(&paths, &state)?;
            match cmd {
                ServiceCmd::Enable | ServiceCmd::Start { .. } => {
                    verify_demand_scope(&entry, &state)?;
                    if state.pending.is_some() {
                        state = settle_for_start(&paths, &state).await?;
                        check_agent_start(&state, &cmd)?;
                        entry.verify_scope(&paths, &state)?;
                        verify_demand_scope(&entry, &state)?;
                    }
                    let generation = start(&paths, &entry, &state, &cmd)?;
                    drop(operator);
                    let task = entry.task()?;
                    wait_ready(&paths, generation, || {
                        entry.verify_image()?;
                        run_task(&task)
                    })
                    .await?;
                }
                ServiceCmd::Stop => return crate::commands::daemon::service_stop(ctx).await,
                ServiceCmd::Disable => {
                    change_intent(&paths, Some(&entry), state.generation, &cmd)?;
                    entry.task()?.apply(Operation::Disable).context(
                        "restart permission withdrawn but task disable unconfirmed; use service stop to confirm shutdown",
                    )?;
                    return crate::commands::daemon::service_stop(ctx).await;
                }
                ServiceCmd::WatcherStart | ServiceCmd::WatcherStop => {
                    let desired = matches!(cmd, ServiceCmd::WatcherStart);
                    if desired {
                        verify_demand_scope(&entry, &state)?;
                        state
                            .watcher
                            .as_ref()
                            .context("no Watcher enrolled")?
                            .installation()
                            .map_err(|e| super::refusal("watcher_unverified", e))?;
                        ensure!(
                            entry.task()?.apply(Operation::Inspect)? == State::Enabled,
                            "task disabled"
                        );
                    }
                    watcher::request(&paths, state.generation, desired)?;
                    drop(operator);
                    watcher::wait(&paths, desired, Instant::now() + Duration::from_secs(65))
                        .await?;
                }
                ServiceCmd::Status => {
                    let native = entry.task()?.apply(Operation::Inspect);
                    let (mut out, exit) =
                        report(&state, &entry.phase, native, entry.verify_image().is_ok()).await;
                    out["allow_upgrades"] = json!(entry.archive_sha256.is_some());
                    out["fixed_anchor"] = json!(entry.fixed_anchor.is_some());
                    out["recover_on_login"] = json!(entry.recover_on_login());
                    emit(ctx.fmt, &out, || {
                        println!("Login recovery: {}", entry.recover_on_login());
                        println!("Managed upgrades: {}", out["allow_upgrades"]);
                        println!("Task: {}, registration: {:?}, entry verified: {}, requested running: {}, readiness: {}, exhausted: {}",
                            out["task"], entry.phase, out["entry_verified"], state.running, out["readiness"], state.exhausted);
                        if out["managed"]["watcher"]["reason"] == "watcher_unverified" {
                            println!(
                                "Watcher unverified ({}); monitoring is degraded.",
                                out["managed"]["watcher"]["detail"]
                            );
                        }
                    });
                    return Ok(exit);
                }
                #[cfg(windows)]
                ServiceCmd::RefreshLauncher { .. } => unreachable!(),
                #[cfg(feature = "self-update")]
                ServiceCmd::VerifyAnchor { .. } => unreachable!(),
                ServiceCmd::Install { .. }
                | ServiceCmd::Preview { .. }
                | ServiceCmd::Settle
                | ServiceCmd::RepairManifest { .. }
                | ServiceCmd::Remove { .. } => {
                    unreachable!()
                }
            }
        }
    }
    emit(ctx.fmt, &json!({"success":true}), || {
        println!("Service operation confirmed")
    });
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::bail;

    fn fixture_approval(
        entry: &Entry,
        bundle: crate::bundle::BundleManifest,
    ) -> Result<AnchorApproval> {
        Ok(AnchorApproval {
            tag: entry.entry.tag.clone(),
            version: super::super::CONTRACT_VERSION,
            journal: super::super::JOURNAL.into(),
            host: fs::host_id()?,
            sid: entry.sid.clone(),
            root: entry.entry.trusted_root.clone(),
            home: entry.home.clone(),
            run_dir: entry.run_dir.clone(),
            config: entry.config.clone(),
            verified_ms: 500,
            archive_sha256: "a".repeat(64),
            bundle,
        })
    }

    fn fixture_watcher(home: &Path) -> Result<watcher::Role> {
        Ok(serde_json::from_value(json!({
            "path": home.join("missing.json"), "registry":home.join("watch.sqlite"),
            "fingerprint":"missing", "desired":true, "starts":0,
            "child":null, "permit":null, "ready":false
        }))?)
    }

    #[test]
    fn fixed_enrollment_is_scoped_to_the_complete_candidate_and_exact_stable() {
        for tag in ["v0.4.0-rc.10", "v0.4.0-rc.11", "v0.4.0"] {
            assert!(fixed_anchor_tag(tag), "{tag}");
        }
        for other in [
            "v0.4.0-rc.9",
            "v0.4.0-rc.010",
            "v0.4.0-rc.10+local.1",
            "v0.4.0+local.1",
            "v0.4.0-nightly.1",
            "v0.4.1",
            "v0.5.0-rc.10",
        ] {
            assert!(!fixed_anchor_tag(other), "{other}");
        }
    }

    #[test]
    fn login_uses_running_intent_without_renewing_either_budget() -> Result<()> {
        let mut state: Enrollment = serde_json::from_value(super::super::journal_fixture())?;
        state.pending = None;
        state.enabled = true;
        state.running = true;
        let id = "fixture";
        assert!(activation_generation(&state, "stale").is_err());
        assert_eq!(activation_generation(&state, id)?, None);
        state.exhausted = false;
        state.starts = crate::daemon::CRASHLOOP_MAX - 1;
        let before = serde_json::to_value(&state)?;
        for _ in 0..3 {
            assert_eq!(activation_generation(&state, id)?, Some(state.generation));
        }
        assert_eq!(serde_json::to_value(&state)?, before);
        assert!(state.agent_reset_used && !state.watcher.as_ref().unwrap().desired);
        state.running = false;
        assert_eq!(activation_generation(&state, id)?, None);
        state.enabled = false;
        assert_eq!(activation_generation(&state, id)?, None);
        Ok(())
    }

    #[test]
    fn fixed_login_consent_round_trips_separately_from_the_upgrade_grant() -> Result<()> {
        let pin = serde_json::from_value(super::super::journal_fixture()["selection"].clone())?;
        let mut entry = Entry {
            id: "a".repeat(64),
            sid: "S-1-5-21-1-2-3-1001".into(),
            home: PathBuf::from(r"C:\fixture\home"),
            run_dir: PathBuf::from(r"C:\fixture\run"),
            config: PathBuf::from(r"C:\fixture\config.toml"),
            entry: pin,
            manifest_digest: "d".repeat(64),
            archive_sha256: None,
            fixed_anchor: None,
            phase: Phase::Registered,
        };
        let legacy = serde_json::to_value(&entry)?;
        assert!(legacy.get("fixed_anchor").is_none());
        assert!(
            !serde_json::from_value::<Entry>(legacy)?
                .task()?
                .recover_on_login
        );
        entry.fixed_anchor = Some(FixedAnchor {
            archive_sha256: "e".repeat(64),
            recover_on_login: true,
        });
        let mut value = serde_json::to_value(&entry)?;
        let stored: Entry = serde_json::from_value(value.clone())?;
        assert!(stored.task()?.recover_on_login && stored.archive_sha256.is_none());
        assert!(verify_handoff_anchor(&stored).is_err());
        value["fixed_anchor"]
            .as_object_mut()
            .unwrap()
            .remove("recover_on_login");
        assert!(serde_json::from_value::<Entry>(value).is_err());
        Ok(())
    }

    #[test]
    fn managed_trial_approval_binds_scope_time_and_exact_anchor_and_successor() -> Result<()> {
        use crate::{bundle, install};

        let temp = std::env::temp_dir().join(random_token("telex-trial-approval")?);
        let base = fs::ensure_owner_private_dir(&temp)?;
        let root = fs::ensure_owner_private_dir(&base.join("install"))?;
        let layout = install::layout_for_root(&root);
        let (source, mut metadata) = install::tests::bundled_source(&base);
        let install_trial =
            |tag: &str, mut metadata: install::SourceMetadata| -> Result<SelectionToken> {
                metadata.package_version = tag[1..].into();
                install::install_binary(&layout, tag, &source, "fixture", true, Some(metadata))?;
                Ok(bootstrap::resolve_installed_current(&root)?)
            };
        let anchor = install_trial("v0.4.0-rc.5", metadata.clone())?;
        let paths = DaemonPaths::for_key(
            crate::daemon::SingletonKey::from_parts(
                platform::current_user_identity()?,
                base.join("home"),
                crate::daemon_ipc::PROTOCOL_MAJOR,
            ),
            base.join("run"),
        );
        let mut entry = new_entry(&paths, anchor.clone())?;
        entry.config = base.join("config.toml");
        let approval = fixture_approval(&entry, metadata.bundle.clone().unwrap())?;
        approval.check_manifest_binding(&entry, 500)?;
        assert!(approval.check(&entry, 499).is_err());
        assert!(approval.check(&entry, 86_400_500).is_err());
        entry.run_dir = base.join("other");
        assert!(approval.check(&entry, 501).is_err());
        entry.run_dir = paths.run_dir.clone();
        verify_approval(&entry, &anchor, &entry.manifest_digest)?;
        assert!(verify_approval(&entry, &anchor, "wrong").is_err());
        // Complete but unsigned bytes never qualify the entry for enrollment.
        let error = super::super::handoff::verify_approved_bundle(&anchor, &entry.manifest_digest)
            .unwrap_err();
        assert!(
            error.to_string().contains("signature verification failed"),
            "{error}"
        );

        let successor = install_trial("v0.4.0-rc.6", metadata.clone())?;
        let dir = layout.versions_dir.join(&successor.tag);
        let digest = bundle::file_sha256(&dir.join("manifest.json"))?;
        assert!(verify_approval(&entry, &successor, &digest).is_err());
        let receipt = dir.join("managed-release.json");
        let mut proof = json!({"version":2, "managed_runtime":super::super::CONTRACT_VERSION,
            "journal":super::super::JOURNAL, "tag":successor.tag, "archive_sha256":"b".repeat(64),
            "manifest_sha256":digest});
        fs::write_owner_only_file_exact(&receipt, &serde_json::to_vec(&proof)?)?;
        verify_approval(&entry, &successor, &digest)?;
        assert!(verify_approval(&entry, &successor, &entry.manifest_digest).is_err());
        proof["journal"] = json!("different");
        fs::replace_owner_only_file_atomic(&receipt, &serde_json::to_vec(&proof)?)?;
        assert!(verify_approval(&entry, &successor, &digest).is_err());

        // Even a matching receipt cannot extend the pinned entry's release series.
        proof["journal"] = json!(super::super::JOURNAL);
        for tag in ["v0.4.0", "v0.5.0-rc.1"] {
            let target = install_trial(tag, metadata.clone())?;
            let dir = layout.versions_dir.join(tag);
            let digest = bundle::file_sha256(&dir.join("manifest.json"))?;
            proof["tag"] = json!(tag);
            proof["manifest_sha256"] = json!(digest);
            fs::write_owner_only_file_exact(
                &dir.join("managed-release.json"),
                &serde_json::to_vec(&proof)?,
            )?;
            let error = verify_approval(&entry, &target, &digest).unwrap_err();
            assert!(error.to_string().contains("v0.4.0-rc.5"), "{tag}: {error}");
        }
        metadata.copilot_bridge_protocol += 1;
        let wrong = install_trial("v0.4.0-rc.7", metadata)?;
        let digest =
            bundle::file_sha256(&layout.versions_dir.join(&wrong.tag).join("manifest.json"))?;
        assert!(super::super::handoff::verify_release_cli(&wrong, &digest).is_err());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[cfg(all(target_arch = "x86_64", feature = "sqlite", not(debug_assertions)))]
    #[tokio::test]
    async fn stable_anchor_evidence_never_grants_service_or_switch_authority() -> Result<()> {
        use crate::{bundle, install};

        let temp = std::env::temp_dir().join(random_token("telex-anchor-scope")?);
        let base = fs::ensure_owner_private_dir(&temp)?;
        let root = fs::ensure_owner_private_dir(&base.join("install"))?;
        let home = fs::ensure_owner_private_dir(&base.join("home"))?;
        let layout = install::layout_for_root(&root);
        let paths = DaemonPaths::for_key(
            crate::daemon::SingletonKey::from_parts(
                platform::current_user_identity()?,
                &home,
                crate::daemon_ipc::PROTOCOL_MAJOR,
            ),
            base.join("run"),
        );
        let tag = "v0.4.0";
        let (source, mut metadata) = install::tests::bundled_source(&base);
        metadata.package_version = "0.4.0".into();
        install::install_binary(&layout, tag, &source, "fixture", true, Some(metadata))?;
        let entry = new_entry(&paths, bootstrap::resolve_installed_current(&root)?)?;
        let dir = layout.versions_dir.join(tag);
        let bundle = bundle::BundleManifest::read(source.parent().unwrap())?;
        let mut proof = fixture_approval(&entry, bundle.clone())?;
        // Binding evidence is synthetic. Inert bytes must never pass Windows trust.
        proof.check_manifest_binding(&entry, 500)?;
        proof.bundle.verify(&dir, &entry.entry.build_id, true)?;
        assert!(bundle::verify_signature_offline(&entry.entry.target_exe).is_err());
        assert!(approve_anchor(&entry).is_err());
        assert!(!indexed(&root)? && !enrolled(&paths)?);
        assert!(!dir.join("managed-release.json").exists());
        proof.bundle.members[0].sha256 = "0".repeat(64);
        assert!(proof.check_manifest_binding(&entry, 500).is_err());
        proof.bundle = bundle;

        // Exercise the record writer with a fake disabled task, never Task Scheduler.
        register(&paths, entry, None, |_| Ok(State::Disabled))?;
        let entry = Entry::load(&root)?;
        assert!(entry.archive_sha256.is_none());
        assert!(verify_handoff_anchor(&entry).is_err());
        let mut state = read(&paths)?;
        assert!(!state.enabled && !state.running && state.watcher.is_none());
        assert!(watcher::request(&paths, state.generation, true).is_err());
        assert!(verify_demand_scope(&entry, &state).is_err());
        // Exercise the post-verification binding without manufacturing a signed cache.
        let fixed = FixedAnchor {
            archive_sha256: proof.archive_sha256.clone(),
            recover_on_login: false,
        };
        verify_fixed_selection(&entry, &state, &fixed)?;
        state.selected_digest = "changed".into();
        assert!(verify_fixed_selection(&entry, &state, &fixed).is_err());
        state.selected_digest = entry.manifest_digest.clone();
        state.selection.protocol_minor -= 1;
        assert!(verify_fixed_selection(&entry, &state, &fixed).is_err());
        state.selection = entry.entry.clone();
        let cli = std::fs::read(&entry.entry.target_exe)?;
        std::fs::write(&entry.entry.target_exe, b"changed in place")?;
        assert!(verify_fixed_selection(&entry, &state, &fixed).is_err());
        std::fs::write(&entry.entry.target_exe, cli)?;
        verify_fixed_selection(&entry, &state, &fixed)?;
        assert!(reject_managed_switch(&root).is_err());
        super::super::withdraw(&paths, Instant::now() + Duration::from_secs(1))?;
        let before = std::fs::read(directory(&paths).join(super::super::RECORD))?;
        proof.check_manifest_binding(&entry, 501)?;
        let withdrawn = read(&paths)?;
        assert!(demand(&paths, &withdrawn, |_| panic!("withdrawn task")).is_err());
        assert!(check_agent_start(
            &withdrawn,
            &ServiceCmd::Start {
                expect_generation: Some(withdrawn.generation),
            }
        )
        .is_err());
        assert_eq!(
            std::fs::read(directory(&paths).join(super::super::RECORD))?,
            before
        );
        assert!(Entry::load(&root)?.archive_sha256.is_none());
        remove(&paths, entry, |_| Ok(State::Missing))?;

        // A separate Watcher opt-in can be withdrawn before any activation.
        let entry = new_entry(&paths, bootstrap::resolve_installed_current(&root)?)?;
        register(&paths, entry, Some(fixture_watcher(&home)?), |_| {
            Ok(State::Disabled)
        })?;
        let entry = Entry::load(&root)?;
        let state = read(&paths)?;
        assert!(state.watcher.as_ref().unwrap().desired);
        watcher::request(&paths, state.generation, false)?;
        proof.check_manifest_binding(&entry, 502)?;
        assert!(watcher::request(&paths, state.generation, true).is_err());
        let state = read(&paths)?;
        assert!(!state.enabled && !state.running && !state.watcher.unwrap().desired);
        assert!(entry.archive_sha256.is_none());
        remove(&paths, entry, |_| Ok(State::Missing))?;
        assert!(!indexed(&root)? && !enrolled(&paths)?);
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[cfg(all(target_arch = "x86_64", feature = "sqlite", not(debug_assertions)))]
    #[tokio::test]
    async fn release_trial_admits_the_original_selection_with_an_optional_watcher() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-demand")?);
        let base = fs::ensure_owner_private_dir(&temp)?;
        let root = fs::ensure_owner_private_dir(&base.join("install"))?;
        let home = fs::ensure_owner_private_dir(&base.join("home"))?;
        let layout = crate::install::layout_for_root(&root);
        let inert = base.join("inert");
        std::fs::write(&inert, b"never executed")?;
        crate::install::install_binary(
            &layout,
            concat!("v", env!("CARGO_PKG_VERSION")),
            &inert,
            "fixture",
            true,
            None,
        )?;
        let paths = DaemonPaths::for_key(
            crate::daemon::SingletonKey::from_parts(
                platform::current_user_identity()?,
                &home,
                crate::daemon_ipc::PROTOCOL_MAJOR,
            ),
            base.join("run"),
        );
        let mut entry = new_entry(&paths, bootstrap::resolve_installed_current(&root)?)?;
        entry.config = base.join("config.toml");
        register(&paths, entry, Some(fixture_watcher(&home)?), |_| {
            Ok(State::Disabled)
        })?;
        let entry = Entry::load(&root)?;
        let mut state = super::super::read_record(&paths)?;
        assert!(!state.running && !state.enabled);
        assert!(entry.archive_sha256.is_none());
        assert!(verify_handoff_anchor(&entry).is_err());
        assert_eq!(
            verify_demand_scope(&entry, &state).is_ok(),
            legacy_trial_build()
        );
        state.selection.tag = "different".into();
        assert!(verify_demand_scope(&entry, &state).is_err());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn anchor_evidence_preserves_inherited_home_acl() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-anchor-home")?);
        let profile = fs::ensure_owner_private_dir(&temp)?;
        let sid = &fs::windows_self_owner_sid_strings()?[0];
        let acl = std::process::Command::new("icacls")
            .arg(&temp)
            .arg("/grant")
            .arg(format!("*{sid}:(OI)(CI)(F)"))
            .output()?;
        ensure!(acl.status.success(), "cannot prepare inherited profile ACL");
        let home = profile.join(".telex");
        std::fs::create_dir(&home)?;
        let local = fs::ensure_owner_private_dir(&profile.join("local"))?;
        let root = fs::ensure_owner_private_dir(&local.join("telex"))?;
        let run = fs::ensure_owner_private_dir(&root.join("run"))?;
        existing_scope(
            &root,
            &home,
            &run,
            &home.join("config.toml"),
            &profile,
            &local,
        )?;
        assert!(fs::open_owner_private_dir(&home).is_err());
        let home_acl = || {
            std::process::Command::new("icacls")
                .arg(temp.join(".telex"))
                .output()
        };
        let before = home_acl()?;
        assert!(before.status.success());
        let (identity, cache) = prepare_anchor_storage(&home, &run)?;
        assert_eq!(identity, home.canonicalize()?);
        assert_eq!(home_acl()?.stdout, before.stdout);
        assert!(!home.join(ANCHOR_CACHE).exists());
        assert_eq!(cache, anchor_cache(&run, false)?);
        let path = cache.join("approval.json");
        fs::replace_owner_only_file_atomic(&path, b"private")?;
        assert_eq!(fs::read_owner_only_file(&path, 65536)?, b"private");
        std::fs::remove_file(&path)?;
        std::fs::remove_dir(&cache)?;
        std::fs::create_dir(&cache)?;
        assert!(prepare_anchor_storage(&home, &run).is_err());
        assert!(anchor_cache(&run, false).is_err());
        assert!(fs::open_owner_private_dir(&cache).is_err());
        std::fs::remove_dir(&cache)?;
        // A private child is not sufficient if another user can replace its parent.
        let grant = std::process::Command::new("icacls")
            .arg(temp.join("local").join("telex"))
            .args(["/grant", "*S-1-1-0:(DC)"])
            .output()?;
        ensure!(grant.status.success(), "cannot prepare unsafe ancestor ACL");
        assert!(fs::open_owner_private_dir(&run).is_ok());
        assert!(prepare_anchor_storage(&home, &run).is_err());
        assert!(!cache.exists());
        assert!(!root.join(INDEX).exists());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn existing_user_admission_requires_one_complete_default_layout() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-existing")?);
        let profile = fs::ensure_owner_private_dir(&temp)?;
        let local = fs::ensure_owner_private_dir(&profile.join("local"))?;
        let home = fs::ensure_owner_private_dir(&profile.join(".telex"))?;
        let config = home.join("config.toml");
        let root = fs::ensure_owner_private_dir(&local.join("telex"))?;
        let run = fs::ensure_owner_private_dir(&root.join("run"))?;
        let check =
            |root, home, run, config| existing_scope(root, home, run, config, &profile, &local);
        check(&root, &home, &run, &config)?;
        assert!(isolated_scope(&root, &home, &run, &config).is_err());
        assert!(check(&local, &home, &run, &config).is_err());
        assert!(check(&root, &profile, &run, &config).is_err());
        assert!(check(&root, &home, &local, &config).is_err());
        assert!(check(&root, &home, &run, &profile.join("config.toml")).is_err());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[test]
    fn trial_scope_rejects_shared_paths_and_allows_an_isolated_profile() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-trial")?);
        let base = fs::ensure_owner_private_dir(&temp)?;
        let root = base.join("install");
        let home = base.join("home");
        let run = base.join("run");
        let config = base.join("config.toml");
        isolated_scope(&root, &home, &run, &config)?;
        std::fs::write(&config, "[backends.trial]\nkind = 'postgres'\n")?;
        isolated_scope(&root, &home, &run, &config)?;
        let shared = base.join("telex");
        assert!(isolated_scope(&shared, &home, &run, &config).is_err());
        assert!(isolated_scope(&root, &shared, &run, &config).is_err());
        assert!(isolated_scope(&root, &home, &shared, &config).is_err());
        assert!(isolated_scope(&root, &home, &run, &shared.join("config.toml")).is_err());
        std::fs::remove_file(config)?;
        std::fs::remove_dir(base)?;
        Ok(())
    }

    #[test]
    fn service_refuses_password_environment_profiles_without_exposing_their_values() {
        let mut config = crate::profiles::ConfigFile::default();
        require_background_profiles(&config).unwrap();
        let mut profile = crate::profiles::implicit_sqlite(None);
        profile.kind = "postgres".into();
        profile.password_env = Some("FIXTURE_ONLY_SECRET_NAME".into());
        config.backends.insert("fixture".into(), profile);
        let error = require_background_profiles(&config)
            .unwrap_err()
            .to_string();
        assert!(error.contains("password_env"));
        assert!(!error.contains("FIXTURE_ONLY_SECRET_NAME"));
    }

    #[test]
    fn service_rejects_task_expansion_and_remote_paths() {
        for path in [
            r"\\host\share\telex.exe",
            r"C:\%TEMP%\telex.exe",
            r"C:\$(Arg0)\telex.exe",
            "telex.exe",
        ] {
            assert!(action_path(Path::new(path)).is_err(), "{path}");
        }
        assert_eq!(
            action_path(Path::new(r"\\?\C:\Private Lab\telex.exe")).unwrap(),
            r"C:\Private Lab\telex.exe"
        );
    }

    #[test]
    fn service_denial_or_partial_creation_is_not_enrollment() {
        for value in [
            Err(anyhow::anyhow!("access denied")),
            Ok(State::Missing),
            Ok(State::Enabled),
        ] {
            assert!(confirm_registration(value).is_err());
        }
        confirm_registration(Ok(State::Disabled)).unwrap();
    }

    #[tokio::test]
    async fn service_refuses_legacy_launchers_without_probing_them() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-launcher")?);
        let root = fs::ensure_owner_private_dir(&temp)?;
        let layout = crate::install::layout_for_root(&root);
        let inert = root.join("inert");
        std::fs::write(&inert, b"same build")?;
        crate::install::install_binary(&layout, "v1", &inert, "fixture", true, None)?;
        let selection = bootstrap::resolve_installed_current(&root)?;
        let bin = temp.join("bin");
        verify_launchers(&selection, &temp, bin.as_os_str())?;
        assert!(verify_launchers(&selection, &bin, bin.as_os_str()).is_err());
        std::fs::write(root.join("telex.cmd"), b"not a launcher")?;
        let shadowed = std::env::join_paths([&temp, &bin])?;
        assert!(verify_launchers(&selection, &temp, &shadowed).is_err());
        std::fs::write(layout.bin_dir.join("telex.exe"), b"legacy")?;
        assert!(verify_launchers(&selection, &temp, bin.as_os_str()).is_err());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[tokio::test]
    async fn service_limits_agent_recovery_across_fresh_observations() -> Result<()> {
        let temp = std::env::temp_dir().join(random_token("telex-agent-reset")?);
        let home = fs::ensure_owner_private_dir(&temp)?;
        let root = fs::ensure_owner_private_dir(&home.join("install"))?;
        let layout = crate::install::layout_for_root(&root);
        let source = home.join("inert");
        std::fs::write(&source, b"never executed")?;
        crate::install::install_binary(&layout, "v1", &source, "test", true, None)?;
        let paths = DaemonPaths::for_key(
            crate::daemon::SingletonKey::from_parts(
                platform::current_user_identity()?,
                &home,
                crate::daemon_ipc::PROTOCOL_MAJOR,
            ),
            home.join("run"),
        );
        register(
            &paths,
            new_entry(&paths, bootstrap::resolve_installed_current(&root)?)?,
            None,
            |_| Ok(State::Disabled),
        )?;
        let entry = Entry::load(&root)?;
        let exhaust = || -> Result<u64> {
            let mut state = read(&paths)?;
            state.running = true;
            state.enabled = true;
            state.starts = crate::daemon::CRASHLOOP_MAX;
            state.latch_if_spent();
            save(&paths, &state)?;
            Ok(state.generation)
        };
        let recover = |generation| {
            change_intent(
                &paths,
                Some(&entry),
                generation,
                &ServiceCmd::Start {
                    expect_generation: Some(generation),
                },
            )
        };
        let first = exhaust()?;
        let second = recover(first)?;
        assert!(recover(first).is_err(), "concurrent stale observation");
        let current = exhaust()?;
        assert_eq!(current, second);
        assert!(
            recover(current).is_err(),
            "another agent cannot renew the loop"
        );
        let spent = read(&paths)?;
        assert!(spent.exhausted && spent.agent_reset_used && spent.generation == current);
        assert_eq!(spent.starts, crate::daemon::CRASHLOOP_MAX);
        assert_eq!(
            native_failure(&Ok(State::Disabled), spent.enabled),
            Some("task_disabled")
        );
        change_intent(
            &paths,
            Some(&entry),
            current,
            &ServiceCmd::Start {
                expect_generation: None,
            },
        )?;
        assert!(!read(&paths)?.agent_reset_used);
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }

    #[tokio::test]
    async fn service_registration_survives_denial_withdrawal_and_interrupted_removal() -> Result<()>
    {
        use crate::daemon::SingletonKey;
        use crate::install;

        let temp = std::env::temp_dir().join(random_token("telex-service")?);
        let home = fs::ensure_owner_private_dir(&temp)?;
        let root = fs::ensure_owner_private_dir(&home.join("install"))?;
        let layout = install::layout_for_root(&root);
        let source = home.join("inert");
        std::fs::write(&source, b"not executable")?;
        install::install_binary(&layout, "v1", &source, "test", true, None)?;
        let paths = DaemonPaths::for_key(
            SingletonKey::from_parts(platform::current_user_identity()?, &home, 1),
            home.join("run"),
        );
        let proposal = || new_entry(&paths, bootstrap::resolve_installed_current(&root)?);
        let load = || Entry::load(&root);

        let preparing = proposal()?;
        preparing.save()?;
        let mut other_key = paths.singleton.clone();
        other_key.protocol_major += 1;
        let other = DaemonPaths::for_key(other_key, &paths.run_dir);
        assert!(!enrolled(&paths)?);
        assert!(super::super::require_portable(&paths, &preparing.entry.target_exe).is_err());
        super::super::require_portable(&other, &preparing.entry.target_exe)?;
        remove(&paths, load()?, |_| Ok(State::Missing))?;

        let late_owner = platform::Listener::bind(&paths.endpoint)?;
        assert!(register(&paths, proposal()?, None, |_| panic!(
            "must not register over a late owner"
        ))
        .is_err());
        assert!(!indexed(&root)? && !enrolled(&paths)?);
        drop(late_owner);

        let error = register(&paths, proposal()?, None, |_| bail!("access denied")).unwrap_err();
        assert!(error.to_string().contains("unconfirmed"));
        assert_eq!(load()?.phase, Phase::Preparing);
        assert!(super::super::require_portable(&paths, &load()?.entry.target_exe).is_err());
        assert!(reject_managed_switch(&root).is_err());
        remove(&paths, load()?, |_| Ok(State::Missing))?;
        let installed = install::current_binary(&layout)?.unwrap();
        super::super::require_portable(&paths, &installed)?;

        register(&paths, proposal()?, None, |_| {
            let state = read(&paths)?;
            assert!(!state.enabled && !state.running);
            assert_eq!(load()?.phase, Phase::Preparing);
            Ok(State::Disabled)
        })?;
        let entry = load()?;
        assert_eq!(entry.phase, Phase::Registered);
        super::super::require_portable(&other, &entry.entry.target_exe)?;
        let original = read(&paths)?.generation;
        assert!(demand(&paths, &read(&paths)?, |_| panic!("disabled task")).is_err());
        super::super::withdraw(&paths, Instant::now() + Duration::from_secs(1))?;
        assert!(change_intent(&paths, Some(&entry), original, &ServiceCmd::Enable).is_err());
        let enabled = change_intent(
            &paths,
            Some(&entry),
            read(&paths)?.generation,
            &ServiceCmd::Enable,
        )?;
        let mut state = read(&paths)?;
        let mut requests = 0;
        let offline = lock(&paths, "owner.lock")?;
        let login = activation_generation(&state, &entry.id)?.unwrap();
        assert!(super::super::elect(&paths, login, Some(&entry.id)).is_err());
        assert!(!demand(&paths, &state, |_| panic!(
            "must not request a competing owner"
        ))?);
        assert_eq!(read(&paths)?.starts, state.starts);
        drop(offline);
        let (owner, _) = super::super::elect(&paths, login, Some(&entry.id))?;
        assert!(!demand(&paths, &state, |_| panic!(
            "login already elected"
        ))?);
        assert!(super::super::elect(&paths, login, Some(&entry.id)).is_err());
        drop(owner);
        demand(&paths, &state, |task| {
            assert_eq!(task.name, entry.task()?.name);
            assert_eq!(task.arguments, format!("daemon activate {}", entry.id));
            requests += 1;
            Ok(())
        })?;
        assert_eq!(requests, 1);
        // A missing optional installation must not block a verified task.
        state.watcher = Some(fixture_watcher(&home)?);
        save(&paths, &state)?;
        assert!(demand(&paths, &state, |_| {
            requests += 1;
            Ok(())
        })?);
        assert_eq!(requests, 2);
        let manifest = root.join("versions").join("v1").join("manifest.json");
        let original = std::fs::read(&manifest)?;
        std::fs::write(&manifest, b"invalid")?;
        assert!(demand(&paths, &state, |_| panic!("invalid selection")).is_err());
        std::fs::write(&manifest, original)?;
        state.watcher = None;
        save(&paths, &state)?;
        let elect = || super::super::elect(&paths, enabled, Some(&entry.id));
        assert!(demand(&paths, &state, |_| {
            let _maintenance = lock(&paths, "owner.lock")?;
            assert!(
                matches!(elect(), Err(crate::daemon::DaemonError::Io {source, ..})
                if source.kind() == std::io::ErrorKind::WouldBlock)
            );
            Ok(())
        })?);
        assert_eq!(read(&paths)?.starts, state.starts);
        let error = demand(&paths, &state, |_| {
            Err(super::super::refusal("activation_unconfirmed", "Run failed").into())
        })
        .unwrap_err();
        assert!(matches!(
            error,
            crate::daemon::DaemonError::Managed {
                reason: "activation_unconfirmed",
                ..
            }
        ));
        assert_eq!(read(&paths)?.generation, enabled);
        state.exhausted = true;
        assert!(demand(&paths, &state, |_| panic!("exhausted task")).is_err());
        state.exhausted = false;
        state.running = false;
        assert!(demand(&paths, &state, |_| panic!("withdrawn task")).is_err());
        assert!(demand(&paths, &read(&paths)?, |_| {
            super::super::withdraw(&paths, Instant::now() + Duration::from_secs(1))?;
            assert!(matches!(
                elect(),
                Err(crate::daemon::DaemonError::Managed {
                    reason: "desired_stopped",
                    ..
                })
            ));
            Ok(())
        })?);
        let stopped = read(&paths)?;
        assert!(!stopped.running && stopped.child.is_none() && stopped.permit.is_none());
        assert_eq!(stopped.starts, state.starts);
        let enabled = change_intent(
            &paths,
            Some(&entry),
            stopped.generation,
            &ServiceCmd::Enable,
        )?;
        assert!(matches!(
            elect(),
            Err(crate::daemon::DaemonError::Managed {
                reason: "superseded",
                ..
            })
        ));
        assert!(remove(&paths, load()?, |_| panic!("must disable first")).is_err());
        std::fs::remove_file(root.join(INDEX))?;
        assert!(demand(&paths, &read(&paths)?, |_| panic!("missing index")).is_err());
        assert_eq!(withdraw_without_index(&paths, false)?, Some(enabled + 1));
        let withdrawn = read(&paths)?;
        assert!(!withdrawn.running && withdrawn.enabled && withdrawn.permit.is_none());
        assert!(!root.join(INDEX).exists());
        entry.save()?;
        let enabled = change_intent(
            &paths,
            Some(&entry),
            withdrawn.generation,
            &ServiceCmd::Enable,
        )?;
        let image = &entry.entry.target_exe;
        let original_image = image.with_extension("retained");
        std::fs::rename(image, &original_image)?;
        assert!(load()?.verify_image().is_err());
        change_intent(&paths, Some(&load()?), enabled, &ServiceCmd::Disable)?;
        assert!(!read(&paths)?.enabled);
        std::fs::copy(&original_image, image)?;
        assert!(load()?.verify_image().is_err());
        assert!(remove(&paths, load()?, |_| bail!("foreign task")).is_err());
        let mut foreign = load()?;
        foreign.id = "a".repeat(64);
        assert!(remove(&paths, foreign, |_| panic!(
            "must not delete a foreign task"
        ))
        .is_err());
        assert!(remove(&paths, load()?, |_| Ok(State::Enabled)).is_err());
        assert_eq!(load()?.phase, Phase::Registered);
        let extra = directory(&paths).join("unrelated");
        std::fs::write(&extra, b"keep")?;
        assert!(remove(&paths, load()?, |_| Ok(State::Missing)).is_err());
        assert_eq!(std::fs::read(&extra)?, b"keep");
        assert_eq!(load()?.phase, Phase::Removing);
        assert!(super::super::require_portable(&paths, &installed).is_err());
        std::fs::remove_file(extra)?;
        std::fs::remove_dir(directory(&paths))?;
        assert!(super::super::require_portable(&paths, &installed).is_err());
        remove(&paths, load()?, |_| Ok(State::Missing))?;
        super::super::require_portable(&paths, &installed)?;
        reject_managed_switch(&root)?;
        assert!(layout.current_path.is_file());
        assert!(image.is_file() && original_image.is_file());
        std::fs::remove_dir_all(temp)?;
        Ok(())
    }
}
