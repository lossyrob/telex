use anyhow::{anyhow, bail, Context, Result};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

use super::watcher_handoff::Switch;
use crate::cli::{Ctx, GcArgs, RollbackArgs, UpgradeArgs, VersionArgs};
use crate::daemon::DaemonError;
use crate::daemon_ipc::{
    IntentRecoveryState, Request, Response, ERROR_NOT_RUNNING, ERROR_UNAUTHORIZED,
};
use crate::install;
use crate::output::emit;

#[cfg(all(windows, feature = "self-update"))]
mod managed_release;
#[cfg(windows)]
use crate::daemon::managed::handoff::Intent;
#[cfg(all(windows, feature = "self-update"))]
pub(crate) use managed_release::authenticate_anchor;

const HANDOFF_RECOVERY: &str = "Watcher handoff not confirmed; a failed drain can leave a marker. Inspect the original installation and run `telex watcher recover` with the same record before retrying if the marker exists";

pub async fn version(ctx: &Ctx, args: VersionArgs) -> Result<i32> {
    let info = install::version_info(args.root)?;
    let daemon_metadata = crate::daemon::daemon_version_metadata();
    let out = json!({
        "version": info,
        "watcherHandoff": {
            "version": 1,
            "sharedObservations": true,
            "sqlite": cfg!(feature = "sqlite"),
            "postgres": cfg!(feature = "postgres"),
            "entra": cfg!(feature = "entra"),
        },
        "daemon_metadata": daemon_metadata,
        "copilot": {
            "bridge_protocol": crate::commands::copilot::COPILOT_BRIDGE_PROTOCOL,
            "min_compatible_plugin_version": crate::commands::copilot::MIN_COMPATIBLE_PLUGIN_VERSION,
        }
    });
    #[cfg(windows)]
    let out = {
        let mut report = out;
        report["managedRuntime"] = json!({"version": crate::daemon::managed::CONTRACT_VERSION,
            "journal":crate::daemon::managed::JOURNAL,
            "explicitDrain":true, "watcherGrant":true,
            "guardHandoff":crate::daemon::managed::service::handoff_build().is_ok()});
        report
    };
    emit(ctx.fmt, &out, || {
        println!("telex {}", info.package_version);
        println!("build {}", info.build_id);
        println!("exe {}", info.current_exe);
        println!("install_root {}", info.install.root);
        println!(
            "current {}",
            info.install
                .current_tag
                .as_deref()
                .unwrap_or("(not versioned)")
        );
        if let Some(binary) = info.install.current_binary.as_deref() {
            println!("current_binary {binary}");
        }
        if let Some(watcher) = info.install.current_watcher.as_deref() {
            println!("current_watcher {watcher}");
        }
        if let Some(error) = &info.install.bundle_verification_error {
            println!("warning bundled Watcher unavailable: {error}");
        }
        println!(
            "protocol {}.{}",
            daemon_metadata.protocol_version.major, daemon_metadata.protocol_version.minor
        );
        println!(
            "copilot_bridge v{} min_plugin v{}",
            crate::commands::copilot::COPILOT_BRIDGE_PROTOCOL,
            crate::commands::copilot::MIN_COMPATIBLE_PLUGIN_VERSION
        );
    });
    Ok(0)
}

pub async fn upgrade(ctx: &Ctx, args: UpgradeArgs) -> Result<i32> {
    let layout = install::layout_from_optional_root(args.root.clone())?;
    #[cfg(windows)]
    if crate::daemon::managed::service::managed_root(&layout.root)? {
        anyhow::ensure!(args.from.is_none() && !args.force && !args.skip_drain
            && args.repo == "lossyrob/telex",
            "managed staging requires an official release; local, forced and skip-drain operations are not allowed");
    }
    if !args.no_switch {
        Switch::check_pending(&layout, args.watcher_record.as_deref())?;
    }
    match args.from.clone() {
        Some(from) => upgrade_local(ctx, &args, &layout, &from).await,
        None => upgrade_release(ctx, &args, &layout).await,
    }
}

/// A resolved binary ready to install through the versioned layout, plus optional
/// release metadata for JSON transparency.
struct InstallPlan {
    tag: String,
    source: PathBuf,
    source_label: String,
    release: Option<serde_json::Value>,
    /// When set (release path), assert the probed binary self-reports this version before
    /// installing, so a mislabeled release asset cannot be installed under the wrong tag.
    #[cfg_attr(not(feature = "self-update"), allow(dead_code))]
    expected_version: Option<String>,
    bundle_required: bool,
    #[cfg(all(windows, feature = "self-update"))]
    authenticated: Option<managed_release::Authenticated>,
}

/// Local/manual upgrade path (`telex upgrade --from <binary>`).
async fn upgrade_local(
    ctx: &Ctx,
    args: &UpgradeArgs,
    layout: &install::InstallLayout,
    from: &Path,
) -> Result<i32> {
    let tag = args
        .version
        .clone()
        .unwrap_or_else(|| format!("v{}", env!("CARGO_PKG_VERSION")));
    let source = resolve_source_binary(from)?;
    let mut bundle_required = false;
    if from.is_dir() {
        for name in std::iter::once(crate::bundle::MANIFEST_NAME)
            .chain(crate::bundle::member_names().into_iter().skip(1))
        {
            bundle_required |= from.join(name).try_exists()?;
        }
    }
    let plan = InstallPlan {
        tag,
        source,
        source_label: format!("local:{}", from.display()),
        release: None,
        expected_version: None,
        bundle_required,
        #[cfg(all(windows, feature = "self-update"))]
        authenticated: None,
    };
    perform_upgrade(ctx, layout, plan, args).await
}

/// Release upgrade path (`telex upgrade` with no --from): discover a public GitHub release,
/// download + verify + extract the platform asset, then install through the versioned layout.
#[cfg(feature = "self-update")]
async fn upgrade_release(
    ctx: &Ctx,
    args: &UpgradeArgs,
    layout: &install::InstallLayout,
) -> Result<i32> {
    use crate::release;

    let requested = args
        .version
        .as_deref()
        .map(release::normalize_tag)
        .transpose()?;
    let (target, kind) = release::current_target().ok_or_else(|| {
        anyhow!(
            "self-update is not supported on this platform ({}/{}); install from source with \
             `cargo install --git https://github.com/lossyrob/telex --features entra`",
            std::env::consts::OS,
            std::env::consts::ARCH
        )
    })?;
    let cfg = release::FetchConfig::from_repo(&args.repo);
    #[cfg(windows)]
    let managed = crate::daemon::managed::service::managed_root(&layout.root)?;
    #[cfg(windows)]
    if managed {
        managed_release::require_official_source(&cfg)?;
        crate::daemon::managed::service::require_trial_tag(
            requested
                .as_deref()
                .context("managed upgrades require an explicit RC tag")?,
        )?;
    }

    progress(
        ctx,
        &format!(
            "Resolving {} release from {}...",
            requested.as_deref().unwrap_or("latest"),
            cfg.repo
        ),
    );
    let rel = release::discover_release(&cfg, requested.as_deref()).await?;
    let tag = rel.tag_name.clone();
    #[cfg(windows)]
    if managed {
        managed_release::require_public_trial(&rel, requested.as_deref())?;
    }

    // Already-current short-circuit — only when BOTH tags normalize successfully and are equal,
    // so two un-normalizable tags are never treated as "the same".
    if !args.force {
        let current = install::version_info(Some(layout.root.clone()))?.install;
        if let Some(cur) = &current.current_tag {
            if let (Ok(cur_norm), Ok(tag_norm)) =
                (release::normalize_tag(cur), release::normalize_tag(&tag))
            {
                if cur_norm == tag_norm
                    && current.current_watcher.is_some()
                    && current
                        .current_manifest
                        .as_ref()
                        .is_some_and(|manifest| manifest.bundle.is_some())
                {
                    let out = json!({
                        "upgrade": false,
                        "status": "already_current",
                        "tag": tag,
                        "current": cur,
                    });
                    emit(ctx.fmt, &out, || {
                        println!("already current {tag}; complete bundle verified");
                    });
                    return Ok(0);
                }
            }
        }
    }

    let selected = release::select_asset(&rel.asset_names(), &tag, target, kind)?;
    progress(ctx, &format!("Downloading {}...", selected.archive_name));
    let archive = download_verified(&cfg, &tag, &selected).await?;
    progress(ctx, "Checksum verified.");

    // Stage the verified binary before promoting it through the versioned installer. `Staging`
    // cleans itself up on drop (including the early-return path below).
    let staging = staging_dir(layout)?;
    #[cfg(windows)]
    let proof = if managed {
        Some(
            managed_release::verify_archive(&staging.path, &archive, &tag, &selected.archive_name)
                .await?,
        )
    } else {
        None
    };
    let staged = release::safe_extract_bundle(kind, &archive, &staging.path)?;
    #[cfg(windows)]
    let authenticated = proof.map(|proof| proof.bind(&staging.path)).transpose()?;
    let plan = InstallPlan {
        tag: tag.clone(),
        source: staged,
        source_label: format!("github-release:{}@{}", cfg.repo, tag),
        release: Some(json!({
            "repo": cfg.repo,
            "tag": tag,
            "asset": selected.archive_name,
            "sidecar": selected.sidecar_name,
            "verified": true,
            "prerelease": rel.prerelease,
        })),
        expected_version: Some(tag.clone()),
        bundle_required: true,
        #[cfg(windows)]
        authenticated,
    };
    perform_upgrade(ctx, layout, plan, args).await
    // `staging` is dropped here (after install copies the staged binary), removing the temp dir.
}

#[cfg(feature = "self-update")]
async fn download_verified(
    cfg: &crate::release::FetchConfig,
    tag: &str,
    selected: &crate::release::SelectedAsset,
) -> Result<Vec<u8>> {
    use crate::release;
    let archive =
        release::download_asset(cfg, tag, &selected.archive_name, release::MAX_ARCHIVE_BYTES)
            .await?;
    let sidecar =
        release::download_asset(cfg, tag, &selected.sidecar_name, release::MAX_SIDECAR_BYTES)
            .await?;
    let expected = release::parse_sha256_sidecar(&String::from_utf8_lossy(&sidecar))?;
    release::verify_checksum(&archive, &expected)?;
    Ok(archive)
}

/// Release path stub for builds compiled without the `self-update` feature.
#[cfg(not(feature = "self-update"))]
async fn upgrade_release(
    _ctx: &Ctx,
    _args: &UpgradeArgs,
    _layout: &install::InstallLayout,
) -> Result<i32> {
    bail!(
        "this telex build was compiled without release-upgrade support (the `self-update` \
         feature is disabled). Install a specific local build with `telex upgrade --from \
         <binary>`, reinstall the published binary (which includes self-update), or run \
         `cargo install --git https://github.com/lossyrob/telex --features entra`."
    )
}

/// Install a resolved binary through the versioned layout and switch/drain as requested.
/// Shared by the local and release upgrade paths.
async fn perform_upgrade(
    ctx: &Ctx,
    layout: &install::InstallLayout,
    plan: InstallPlan,
    args: &UpgradeArgs,
) -> Result<i32> {
    install::prepare_install_root(&layout.root)
        .map_err(|error| anyhow!("create install root before selector admission: {error}"))?;
    let canonical_root = crate::daemon_bootstrap::validate_install_root_for_switch(&layout.root)
        .map_err(|error| anyhow!("validate install root before upgrade: {error}"))?;
    let canonical_layout = install::layout_for_root(canonical_root);
    let layout = &canonical_layout;
    #[cfg(all(windows, feature = "self-update"))]
    let managed = plan.authenticated.is_some();
    #[cfg(not(all(windows, feature = "self-update")))]
    let managed = false;
    // A managed writer can only publish a new immutable directory. Serialize
    // writers, but let existing guards continue authenticating the old selection
    // while the candidate is probed, copied and hashed. Portable completion
    // can change a selected directory and still requires exclusive admission.
    let mut selector_admission = if managed {
        crate::daemon_bootstrap::SelectorAdmission::shared_async(layout.root.clone())
            .await
            .context("acquire managed staging admission")?
    } else {
        crate::daemon_bootstrap::SelectorAdmission::exclusive_async(layout.root.clone())
            .await
            .context("acquire exclusive selector admission before install/switch")?
    };
    #[cfg(all(windows, feature = "self-update"))]
    let staging_writer = managed
        .then(|| {
            crate::platform_fs::try_acquire_owner_private_advisory_lock(
                &layout.root.join("managed-switch.lock"),
            )
        })
        .transpose()?;
    #[cfg(all(windows, not(feature = "self-update")))]
    crate::daemon::managed::service::reject_managed_switch(&layout.root)?;
    #[cfg(all(windows, feature = "self-update"))]
    {
        let managed = crate::daemon::managed::service::managed_root(&layout.root)?;
        anyhow::ensure!(managed == plan.authenticated.is_some(),
            "enrollment changed or authenticated release evidence missing; refusing source execution");
        if let Some(proof) = &plan.authenticated {
            proof.check_source(&plan.source, &plan.tag)?;
            anyhow::ensure!(
                !layout.versions_dir.join(&plan.tag).try_exists()?,
                "managed targets are immutable; after resolving any refusal, use `telex rollback --version {}` to select an approved staged bundle",
                plan.tag
            );
        }
    }
    let mut source_metadata = source_metadata(&plan.source, &layout.root, managed)?;
    if plan.bundle_required {
        let directory = plan
            .source
            .parent()
            .context("bundle source has no parent")?;
        let bundle = crate::bundle::BundleManifest::read(directory)?;
        bundle.verify(directory, &source_metadata.build_id, false)?;
        source_metadata.bundle = Some(bundle);
    }
    #[cfg(feature = "self-update")]
    if let Some(expected) = &plan.expected_version {
        let probed = crate::release::normalize_tag(&source_metadata.package_version)?;
        let want = crate::release::normalize_tag(expected)?;
        if probed != want {
            bail!(
                "release {expected} contains a binary that reports version {} (tag/binary \
                 mismatch); refusing to install",
                source_metadata.package_version
            );
        }
    }
    if layout.versions_dir.join(&plan.tag).exists() {
        anyhow::ensure!(
            !managed,
            "managed target appeared during staging; inspect the installation before retrying"
        );
        if (args.force || plan.release.is_some()) && source_metadata.bundle.is_some() {
            crate::daemon_bootstrap::validate_installed_target_for_switch(layout, &plan.tag)
                .map_err(|error| anyhow!("unsafe bundle completion target: {error}"))?;
            let changed =
                install::complete_bundle(layout, &plan.tag, &plan.source, &source_metadata)?;
            let watcher = layout
                .versions_dir
                .join(&plan.tag)
                .join(crate::bundle::WATCHER_DIRECTORY)
                .join(crate::bundle::watcher_name());
            emit(
                ctx.fmt,
                &json!({
                    "upgrade": changed, "status": if changed { "bundle_completed" } else { "already_bundled" },
                    "tag": plan.tag, "watcher": watcher, "release": plan.release,
                    "runtime_changed": false,
                }),
                || {
                    println!(
                        "{} {}",
                        if changed {
                            "completed bundle"
                        } else {
                            "already bundled"
                        },
                        plan.tag
                    );
                    println!("watcher {}", watcher.display());
                    println!("Watcher runtime and installation record unchanged; explicit cutover is required.");
                },
            );
            return Ok(0);
        }
        bail!(
            "installed version {} is immutable; choose a new version tag or use rollback/switch; \
             a verified bundle can complete the selected Telex-only version with --force",
            plan.tag
        );
    }
    let selected_predecessor = if managed || args.no_switch || args.skip_drain {
        None
    } else {
        preflight_selected_predecessor_for_drain(layout)?
    };
    let mut installed = install::install_binary_without_launcher(
        layout,
        &plan.tag,
        &plan.source,
        &plan.source_label,
        Some(source_metadata),
        |_directory, _manifest| {
            #[cfg(all(windows, feature = "self-update"))]
            if let Some(proof) = &plan.authenticated {
                crate::daemon::managed::handoff::compatible_release(_manifest)?;
                proof.record(_directory, _manifest)?;
            }
            Ok(())
        },
    )?;
    let validation = (|| -> Result<()> {
        let manifest = install::read_manifest(layout, &plan.tag)?;
        install::validate_manifest_for_current(&manifest)?;
        crate::daemon_bootstrap::validate_installed_target_for_switch(layout, &plan.tag)
            .map_err(|error| anyhow!("candidate is not safe for installed-current: {error}"))
    })();
    if let Err(error) = validation {
        let cleanup = install::remove_rejected_candidate(layout, &plan.tag);
        return match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => Err(anyhow!(
                "{error}; additionally failed to remove rejected candidate: {cleanup_error}"
            )),
        };
    }
    #[cfg(all(windows, feature = "self-update"))]
    if plan.authenticated.is_some() {
        drop(staging_writer);
        if !args.no_switch {
            return managed_switch(
                ctx,
                layout,
                selector_admission,
                &plan.tag,
                args.watcher_record.as_deref(),
                args.drain_timeout_ms,
                Intent::Upgrade,
            )
            .await;
        }
        let output = json!({"upgrade":true,"installed":installed,"release":plan.release,"runtime_changed":false,
            "switch":null,"drain":{"skipped":true},"provenance_verified":true});
        emit(ctx.fmt, &output, || {
            println!(
                "Verified and staged {}; launcher and runtime unchanged",
                plan.tag
            )
        });
        return Ok(0);
    }
    let reservation = if args.no_switch {
        None
    } else {
        match Switch::reserve(
            layout,
            &plan.tag,
            args.watcher_record.as_deref(),
            args.skip_drain,
        ) {
            Ok(watcher) => watcher,
            Err(error) => {
                install::remove_rejected_candidate(layout, &plan.tag).context(
                    "Watcher preflight refused and the rejected candidate could not be removed",
                )?;
                return Err(error.context("Watcher preflight refused before selector switch"));
            }
        }
    };
    let watcher = if let Some(reservation) = reservation {
        let (exclusive, switch) = reservation
            .quiesce(
                layout,
                selector_admission,
                selected_predecessor.as_ref(),
                args.drain_timeout_ms,
            )
            .await
            .context(HANDOFF_RECOVERY)?;
        selector_admission = exclusive;
        Some(switch)
    } else {
        None
    };
    let installed_binary = PathBuf::from(&installed.binary);
    if installed.watcher.is_some() && watcher.is_none() {
        installed.warnings.push(
            "Watcher files installed only; any installation record remains pinned and requires explicit cutover after a Telex selector change. No Watcher runtime was changed.".into(),
        );
    }
    let launcher = install::refresh_launcher(layout, &installed_binary);
    installed.warnings.extend(if watcher.is_some() {
        launcher.context(HANDOFF_RECOVERY)?
    } else {
        launcher?
    });
    let drain = if args.no_switch || args.skip_drain {
        json!({"skipped": true})
    } else {
        let result = drain_daemon(ctx, args.drain_timeout_ms, selected_predecessor.as_ref()).await;
        if watcher.is_some() {
            result.context(HANDOFF_RECOVERY)?
        } else {
            result?
        }
    };
    for warning in &installed.warnings {
        eprintln!("warning: {warning}");
    }
    let switched = if args.no_switch {
        None
    } else {
        Some(switch_with_watcher(layout, &plan.tag, watcher.as_ref()).await?)
    };
    drop(selector_admission);
    let handoff = finish_watcher(watcher).await;
    // Post-switch successor (ADR 0052 decision 14c): spawn the daemon this switch just installed
    // and wait, bounded, for a reconcile pass, so an idle attached session regains push without
    // the user running anything. Skipped when nothing was drained or nothing is recoverable.
    let reconcile = match &switched {
        Some(switched) => {
            verify_successor_reconcile(
                ctx,
                &drain,
                Path::new(&switched.current_binary),
                &layout.root,
            )
            .await
        }
        None => json!({
            "attempted": false,
            "successor_binary": serde_json::Value::Null,
            "reason": "no switch performed",
        }),
    };
    let handoff = handoff?;
    let out = json!({
        "upgrade": true,
        "installed": installed,
        "watcher_handoff": handoff,
        "drain": drain,
        "switch": switched,
        "release": plan.release,
        "station_intent_reconcile": reconcile,
    });
    emit(ctx.fmt, &out, || {
        println!("installed {}", plan.tag);
        for warning in &installed.warnings {
            println!("warning {warning}");
        }
        if let Some(switched) = &switched {
            println!("current {}", switched.switched_to);
            println!("binary {}", switched.current_binary);
        } else {
            println!("current unchanged (--no-switch)");
        }
        if let Some(watcher) = &installed.watcher {
            println!("watcher {watcher}");
        }
        if let Some(handoff) = &handoff {
            println!("verified Watcher handoff: {handoff}");
        }
        print_station_intent_summary(&drain, &reconcile);
    });
    Ok(0)
}

async fn switch_with_watcher(
    layout: &install::InstallLayout,
    tag: &str,
    watcher: Option<&Switch>,
) -> Result<install::SwitchResult> {
    let Some(watcher) = watcher else {
        return install::switch_to(layout, tag);
    };
    watcher
        .confirm_selection_target(layout, tag)
        .await
        .context(HANDOFF_RECOVERY)?;
    let switched = install::switch_to(layout, tag).context(HANDOFF_RECOVERY)?;
    watcher.publish().context(HANDOFF_RECOVERY)?;
    Ok(switched)
}

async fn finish_watcher(watcher: Option<Switch>) -> Result<Option<serde_json::Value>> {
    match watcher {
        Some(watcher) => Ok(Some(watcher.finish().await.context(HANDOFF_RECOVERY)?)),
        None => Ok(None),
    }
}

/// Emit progress to stderr in text mode only (JSON consumers get the structured result).
#[cfg(feature = "self-update")]
fn progress(ctx: &Ctx, msg: &str) {
    if ctx.fmt == crate::output::Format::Text {
        eprintln!("{msg}");
    }
}

/// A controlled staging directory under the install root, removed on drop (RAII) so an
/// early return, `?`, or panic cannot leak multi-MB temp dirs under `<root>/.staging`.
#[cfg(feature = "self-update")]
struct Staging {
    path: PathBuf,
}

#[cfg(feature = "self-update")]
impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(feature = "self-update")]
fn staging_dir(layout: &install::InstallLayout) -> Result<Staging> {
    use anyhow::Context;
    let base = layout.root.join(".staging");
    std::fs::create_dir_all(&base)
        .with_context(|| format!("creating staging base {}", base.display()))?;
    // Best-effort sweep of orphaned staging dirs from earlier aborted upgrades (crash, SIGKILL,
    // power loss) so they cannot accumulate under the install root.
    sweep_stale_staging(&base);
    let dir = base.join(format!(
        "upgrade-{}-{}",
        std::process::id(),
        crate::model::now_ms()
    ));
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("creating staging dir {}", dir.display()))?;
    Ok(Staging { path: dir })
}

/// Remove staging entries older than one hour (best-effort). Never removes this process's own
/// staging dirs (name prefix `upgrade-<pid>-`), so a long-running upgrade under clock skew
/// cannot delete its own in-flight staging.
#[cfg(feature = "self-update")]
fn sweep_stale_staging(base: &Path) {
    let Ok(entries) = std::fs::read_dir(base) else {
        return;
    };
    let own_prefix = format!("upgrade-{}-", std::process::id());
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        if entry
            .file_name()
            .to_str()
            .is_some_and(|n| n.starts_with(&own_prefix))
        {
            continue;
        }
        let stale = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|modified| now.duration_since(modified).ok())
            .map(|age| age.as_secs() > 3600)
            .unwrap_or(false);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

#[cfg(windows)]
async fn managed_switch(
    ctx: &Ctx,
    layout: &install::InstallLayout,
    selector: crate::daemon_bootstrap::SelectorAdmission,
    tag: &str,
    watcher: Option<&Path>,
    timeout_ms: u64,
    intent: Intent,
) -> Result<i32> {
    let evidence = crate::daemon::managed::handoff::execute(
        layout, selector, tag, watcher, timeout_ms, intent,
    )
    .await?;
    let rollback = intent != Intent::Upgrade;
    let out = json!({"upgrade": !rollback, "rollback":rollback,"managed_handoff":evidence});
    emit(ctx.fmt, &out, || {
        if evidence["authenticated"] == true {
            println!("Managed runtime authenticated on {tag}")
        } else if evidence["repaired"] == true {
            println!(
                "Restored the approved selector {tag}; no roles started. Inspect service status."
            );
        } else {
            println!("Selected {tag} offline; service intent and restart budget unchanged. Inspect service status.")
        }
    });
    Ok(0)
}

pub async fn rollback(ctx: &Ctx, args: RollbackArgs) -> Result<i32> {
    let layout = install::layout_from_optional_root(args.root)?;
    if args.version.is_none() && !layout.root.exists() {
        bail!("no previous installed version recorded; pass --version");
    }
    let canonical_root = crate::daemon_bootstrap::validate_install_root_for_switch(&layout.root)
        .map_err(|error| anyhow!("validate install root before rollback: {error}"))?;
    let layout = install::layout_for_root(canonical_root);
    #[cfg(windows)]
    let managed =
        args.offline_from.is_none() && crate::daemon::managed::service::managed_root(&layout.root)?;
    let mut selector_admission =
        crate::daemon_bootstrap::SelectorAdmission::exclusive_async(layout.root.clone())
            .await
            .map_err(|error| {
                anyhow!("acquire exclusive selector admission before rollback resolution: {error}")
            })?;
    #[cfg(windows)]
    let intent = if args.version.is_some() {
        Intent::ExplicitRollback
    } else {
        Intent::Previous
    };
    let target = match args.version {
        Some(tag) => tag,
        None => install::read_tag_file(&layout.previous_path)?
            .ok_or_else(|| anyhow!("no previous installed version recorded; pass --version"))?,
    };
    #[cfg(windows)]
    if let Some(expected) = args.offline_from {
        let record = args.watcher_record.as_deref();
        Switch::check_pending(&layout, record)?;
        let (from, _endpoint) = crate::daemon::managed::service::admit_offline(
            &layout,
            &selector_admission,
            &expected,
            &target,
            record,
        )?;
        let watcher = if let Some(path) = record {
            let mut reservation = Switch::reserve(&layout, &target, Some(path), false)?
                .context("expected a stopped bundle-following Watcher")?;
            reservation.require_idle();
            let (exclusive, switch) = reservation
                .quiesce(
                    &layout,
                    selector_admission,
                    Some(&from),
                    args.drain_timeout_ms,
                )
                .await
                .context(HANDOFF_RECOVERY)?;
            selector_admission = exclusive;
            crate::daemon::managed::service::reject_managed_switch(&layout.root)?;
            Some(switch)
        } else {
            None
        };
        let switched = switch_with_watcher(&layout, &target, watcher.as_ref()).await?;
        drop(selector_admission);
        let handoff = finish_watcher(watcher).await?;
        emit(
            ctx.fmt,
            &json!({"offline":true,"switch":switched,"watcher":handoff}),
            || {
                println!(
                    "Selected {} offline; launcher and service unchanged",
                    switched.switched_to
                )
            },
        );
        return Ok(0);
    }
    #[cfg(windows)]
    if managed {
        anyhow::ensure!(!args.skip_drain, "cannot bypass a managed handoff");
        return managed_switch(
            ctx,
            &layout,
            selector_admission,
            &target,
            args.watcher_record.as_deref(),
            args.drain_timeout_ms,
            intent,
        )
        .await;
    }
    #[cfg(windows)]
    crate::daemon::managed::service::reject_managed_switch(&layout.root)?;
    let selected_predecessor = if args.skip_drain {
        None
    } else {
        preflight_selected_predecessor_for_drain(&layout)?
    };
    let manifest = install::read_manifest(&layout, &target)?;
    install::validate_manifest_for_current(&manifest)?;
    crate::daemon_bootstrap::validate_installed_target_for_switch(&layout, &target)
        .map_err(|error| anyhow!("rollback target is not safe for installed-current: {error}"))?;
    let reservation = Switch::reserve(
        &layout,
        &target,
        args.watcher_record.as_deref(),
        args.skip_drain,
    )?;
    let watcher = if let Some(reservation) = reservation {
        let (exclusive, switch) = reservation
            .quiesce(
                &layout,
                selector_admission,
                selected_predecessor.as_ref(),
                args.drain_timeout_ms,
            )
            .await
            .context(HANDOFF_RECOVERY)?;
        selector_admission = exclusive;
        Some(switch)
    } else {
        None
    };
    let drain = if args.skip_drain {
        json!({"skipped": true})
    } else {
        let result = drain_daemon(ctx, args.drain_timeout_ms, selected_predecessor.as_ref()).await;
        if watcher.is_some() {
            result.context(HANDOFF_RECOVERY)?
        } else {
            result?
        }
    };
    let switched = switch_with_watcher(&layout, &target, watcher.as_ref()).await?;
    drop(selector_admission);
    let handoff = finish_watcher(watcher).await;
    // Rollback gets the same pre-flight report as upgrade, plus an explicit warning: a target
    // binary that predates station-intent reconciliation cannot restore these intents, and the
    // documented consequence is a return to manual `telex copilot resume`. Intents are never
    // deleted by a rollback — an older daemon simply ignores a directory it does not know, the
    // singleton-hash namespacing plus the schema range keep it inert with respect to them, and GC
    // deliberately never removes a manifest it cannot read because of its schema version.
    //
    // The successor is the binary the rollback just selected, invoked as a child. Calling
    // `connect_or_spawn` here would have spawned the *new* binary this rollback is moving away
    // from, resurrecting exactly what the operator asked to roll back.
    let reconcile = verify_successor_reconcile(
        ctx,
        &drain,
        Path::new(&switched.current_binary),
        &layout.root,
    )
    .await;
    let handoff = handoff?;
    let out = json!({
        "rollback": true,
        "watcher_handoff": handoff,
        "drain": drain,
        "switch": switched,
        "station_intent_reconcile": reconcile,
    });
    emit(ctx.fmt, &out, || {
        println!("current {}", switched.switched_to);
        println!("binary {}", switched.current_binary);
        if let Some(handoff) = &handoff {
            println!("verified Watcher handoff: {handoff}");
        }
        print_station_intent_summary(&drain, &reconcile);
        if recoverable_intent_count(&drain).unwrap_or(0) > 0 {
            println!(
                "station intents  WARNING: if {} predates station-intent reconciliation it cannot restore these bindings; \
                 run `telex --address <station> copilot resume` per station after rolling back",
                switched.switched_to
            );
        }
    });
    Ok(0)
}

pub async fn gc(ctx: &Ctx, args: GcArgs) -> Result<i32> {
    let layout = install::layout_from_optional_root(args.root)?;
    install::prepare_install_root(&layout.root)
        .map_err(|error| anyhow!("create install root before selector admission: {error}"))?;
    let canonical_root = crate::daemon_bootstrap::validate_install_root_for_switch(&layout.root)
        .map_err(|error| anyhow!("validate install root before gc: {error}"))?;
    let layout = install::layout_for_root(canonical_root);
    let _selector_admission =
        crate::daemon_bootstrap::SelectorAdmission::exclusive_async(layout.root.clone())
            .await
            .map_err(|error| anyhow!("acquire exclusive selector admission before gc: {error}"))?;
    #[cfg(windows)]
    crate::daemon::managed::service::reject_managed_switch(&layout.root)?;
    let report = install::gc_with_bundle_removal(
        &layout,
        args.dry_run,
        args.force,
        args.remove_bundle.as_deref(),
    )?;
    emit(ctx.fmt, &report, || {
        println!("install_root {}", report.root);
        for entry in &report.entries {
            println!("{} {} ({})", entry.action, entry.tag, entry.reason);
        }
    });
    Ok(0)
}

fn resolve_source_binary(path: &Path) -> Result<PathBuf> {
    if path.is_dir() {
        let binary = path.join(install::exe_name());
        if binary.is_file() {
            return Ok(binary);
        }
        bail!(
            "upgrade source directory {} does not contain {}",
            path.display(),
            install::exe_name()
        );
    }
    Ok(path.to_path_buf())
}

/// Environment variables stripped from the version-probe child. The release path forks a
/// freshly downloaded binary (checksum-verified against its sidecar, but not authenticated) to
/// read its metadata before install; it must not inherit the user's credentials, since a
/// compromised release or download mirror could otherwise execute code with the token in-env.
const SENSITIVE_PROBE_ENV: &[&str] = &["GITHUB_TOKEN", "GH_TOKEN"];

fn strip_sensitive_env(cmd: &mut Command) {
    for var in SENSITIVE_PROBE_ENV {
        cmd.env_remove(var);
    }
}

fn source_metadata(source: &Path, root: &Path, managed: bool) -> Result<install::SourceMetadata> {
    if !source.is_file() {
        bail!("upgrade source is not a file: {}", source.display());
    }
    let output = source_version_output(source, root, Duration::from_secs(10))?;
    if !output.status.success() {
        bail!(
            "upgrade source {} did not run `telex --json version` successfully: {}",
            source.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    fn source_version_output(source: &Path, root: &Path, timeout: Duration) -> Result<Output> {
        let mut command = Command::new(source);
        command
            .arg("--json")
            .arg("version")
            .arg("--root")
            .arg(root)
            .env(install::LAUNCHER_GUARD_ENV, "1")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        strip_sensitive_env(&mut command);
        let mut child = command
            .spawn()
            .map_err(|e| anyhow!("running source telex binary {}: {e}", source.display()))?;
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(_status)) => {
                    return child
                        .wait_with_output()
                        .map_err(|e| anyhow!("collecting source telex version output: {e}"));
                }
                Ok(None) if Instant::now() >= deadline => {
                    let _ = child.kill();
                    let _ = child.wait();
                    bail!(
                        "upgrade source {} timed out while running `telex --json version`",
                        source.display()
                    );
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(e) => bail!("waiting for source telex version command: {e}"),
            }
        }
    }
    let value: serde_json::Value = serde_json::from_slice(&output.stdout).map_err(|e| {
        anyhow!(
            "upgrade source {} did not emit valid version JSON: {e}",
            source.display()
        )
    })?;
    #[cfg(windows)]
    if managed {
        require_managed_contract(&value)?;
    }
    #[cfg(not(windows))]
    debug_assert!(!managed);
    parse_source_metadata(&value)
}

#[cfg(windows)]
fn require_managed_contract(value: &serde_json::Value) -> Result<()> {
    let contract = &value["managedRuntime"];
    anyhow::ensure!(
        contract["version"] == crate::daemon::managed::CONTRACT_VERSION
            && contract["journal"] == crate::daemon::managed::JOURNAL
            && contract["explicitDrain"] == true
            && contract["watcherGrant"] == true
            && contract["guardHandoff"] == true,
        "candidate is incompatible with the pinned entry's enrollment, guard, drain or Watcher grant contract"
    );
    Ok(())
}

fn parse_source_metadata(value: &serde_json::Value) -> Result<install::SourceMetadata> {
    let version = value
        .get("version")
        .ok_or_else(|| anyhow!("source version JSON missing `version` object"))?;
    let daemon = value
        .get("daemon_metadata")
        .ok_or_else(|| anyhow!("source version JSON missing `daemon_metadata` object"))?;
    let protocol = daemon
        .get("protocol_version")
        .ok_or_else(|| anyhow!("source version JSON missing protocol_version"))?;
    let copilot = value
        .get("copilot")
        .ok_or_else(|| anyhow!("source version JSON missing `copilot` object"))?;
    Ok(install::SourceMetadata {
        package_version: required_str(version, "package_version")?.to_string(),
        build_id: version
            .get("build_id")
            .and_then(|value| value.as_str())
            .filter(|value| !value.trim().is_empty())
            .unwrap_or(install::UNKNOWN_BUILD_ID)
            .to_string(),
        schema_min: required_i64(version, "supported_schema_min")?,
        schema_max: required_i64(version, "supported_schema_max")?,
        protocol_major: required_u16(protocol, "major")?,
        protocol_minor: required_u16(protocol, "minor")?,
        required_capabilities: daemon
            .get("required_capabilities")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow!("source version JSON missing required_capabilities"))?
            .iter()
            .map(|v| {
                v.as_str()
                    .map(str::to_string)
                    .ok_or_else(|| anyhow!("required_capabilities must be strings"))
            })
            .collect::<Result<Vec<_>>>()?,
        application_bootstrap_admission_version: version
            .get("application_bootstrap_admission_version")
            .and_then(|value| value.as_u64())
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or(0),
        copilot_bridge_protocol: required_u32(copilot, "bridge_protocol")?,
        min_compatible_plugin_version: required_str(copilot, "min_compatible_plugin_version")?
            .to_string(),
        bundle: None,
    })
}

fn required_str<'a>(value: &'a serde_json::Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow!("source version JSON missing string field `{key}`"))
}

fn required_i64(value: &serde_json::Value, key: &str) -> Result<i64> {
    value
        .get(key)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| anyhow!("source version JSON missing integer field `{key}`"))
}

fn required_u16(value: &serde_json::Value, key: &str) -> Result<u16> {
    let raw = required_i64(value, key)?;
    u16::try_from(raw).map_err(|_| anyhow!("source version field `{key}` is out of range: {raw}"))
}

fn required_u32(value: &serde_json::Value, key: &str) -> Result<u32> {
    let raw = required_i64(value, key)?;
    u32::try_from(raw).map_err(|_| anyhow!("source version field `{key}` is out of range: {raw}"))
}

fn unauthorized_drain_message(message: &str, response_rejected: bool) -> String {
    let reason = if response_rejected {
        format!("the daemon rejected the drain request as unauthorized ({message})")
    } else {
        format!("cannot authenticate the running daemon — {message}")
    };
    format!(
        "drain failed: {reason}; \
         the daemon may have been started by a different telex binary \
         (a foreign-executable daemon); re-run this command from the \
         daemon's owning binary, or pass --skip-drain to bypass drain \
         coordination"
    )
}

fn validate_drain_caller_paths(caller: &Path, selected_executable: Option<&Path>) -> Result<()> {
    let Some(selected_executable) = selected_executable else {
        bail!(
            "refusing ordinary daemon drain because the target install root has no selected \
             current image; pass --skip-drain for an explicit break-glass transition"
        );
    };
    if caller != selected_executable {
        bail!(
            "refusing ordinary daemon drain because the caller does not match the target install \
             root's selected current image; run the selected binary or pass --skip-drain for the \
             explicit break-glass transition"
        );
    }
    Ok(())
}

fn validate_drain_caller(selected_executable: Option<&Path>) -> Result<()> {
    let caller = std::env::current_exe()
        .context("resolve the upgrade caller executable")?
        .canonicalize()
        .context("canonicalize the upgrade caller executable")?;
    let Some(selected_executable) = selected_executable else {
        return validate_drain_caller_paths(&caller, None);
    };
    let selected = selected_executable.canonicalize().with_context(|| {
        format!(
            "canonicalize selected predecessor {}",
            selected_executable.display()
        )
    })?;
    validate_drain_caller_paths(&caller, Some(&selected))
}

fn preflight_selected_predecessor_for_drain(
    layout: &install::InstallLayout,
) -> Result<Option<crate::daemon_bootstrap::SelectionToken>> {
    let selected = crate::daemon_bootstrap::resolve_selected_current_for_drain(&layout.root)
        .map_err(|error| anyhow!("validate selected predecessor before drain: {error}"))?;
    if let Some(selected) = selected {
        validate_drain_caller(Some(&selected.target_exe))?;
        return Ok(Some(selected));
    }
    let paths = crate::daemon::DaemonPaths::current()?;
    match crate::daemon::read_cap_file(&paths.cap_path) {
        Err(DaemonError::NotRunning(_)) => Ok(None),
        Ok(_) => {
            validate_drain_caller(None)?;
            unreachable!()
        }
        Err(error) => Err(error.into()),
    }
}

async fn drain_daemon(
    ctx: &Ctx,
    timeout_ms: u64,
    selected: Option<&crate::daemon_bootstrap::SelectionToken>,
) -> Result<serde_json::Value> {
    let store_key = ctx.store_key()?;
    let paths = crate::daemon::DaemonPaths::current()?;
    let cap = match crate::daemon::read_cap_file(&paths.cap_path) {
        Ok(cap) => cap,
        Err(DaemonError::NotRunning(_)) => {
            return Ok(json!({"drained": false, "status": "not_running"}));
        }
        Err(e) => return Err(e.into()),
    };
    let selected = selected.ok_or_else(|| {
        anyhow!(
            "refusing ordinary daemon drain because the target install root has no selected \
             current image; pass --skip-drain for an explicit break-glass transition"
        )
    })?;
    validate_drain_caller(Some(&selected.target_exe))?;
    let server_pid = cap.server_pid;
    let server_start_time = cap.server_start_time;
    let timeout = Duration::from_millis(timeout_ms.max(1));
    let response = match tokio::time::timeout(timeout, async {
        let mut client =
            crate::daemon::connect_existing_with_selection(&store_key, selected).await?;
        client
            .request(&Request::Drain {
                proof: Some(cap.admin_cap),
            })
            .await
    })
    .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(DaemonError::NotRunning(message))) => {
            return Ok(json!({"drained": false, "status": "not_running", "message": message}));
        }
        Ok(Err(DaemonError::Unauthorized(msg))) => {
            bail!(unauthorized_drain_message(&msg, false))
        }
        Ok(Err(e)) => return Err(e.into()),
        Err(_) => bail!("daemon drain timed out after {timeout_ms}ms"),
    };
    match response {
        Response::Ack { drain_intents, .. } => {
            let Some(pid) = server_pid else {
                bail!("daemon drain acknowledged without a reuse-safe server pid")
            };
            let deadline = Instant::now() + timeout;
            while crate::session_watch::process_alive_with_start_time(pid, server_start_time) {
                if Instant::now() >= deadline {
                    bail!("daemon drain acknowledged but process {pid} did not exit in time");
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            Ok(json!({
                "drained": true,
                "status": "stopped",
                // Preserve the pre-drain station-intent signal for the
                // successor reconciliation proof.
                "station_intents": drain_intents,
            }))
        }
        Response::Error { code, message, .. } if code == ERROR_NOT_RUNNING => {
            Ok(json!({"drained": false, "status": "not_running", "message": message}))
        }
        Response::Error { code, message, .. } if code == ERROR_UNAUTHORIZED => {
            bail!(unauthorized_drain_message(&message, true))
        }
        Response::Error { code, message, .. } => bail!("daemon drain failed: {code}: {message}"),
        other => bail!("unexpected daemon drain response: {other:?}"),
    }
}

/// How long a post-switch successor is given to report a completed reconciliation pass.
///
/// Derived from the published graceful bound plus the successor's own spawn/readiness time, so it
/// is generous enough not to be flaky and still bounded — `upgrade`/`rollback` must never hang.
const SUCCESSOR_RECONCILE_TIMEOUT: Duration = Duration::from_secs(30);

/// Wall-clock bound on the successor *process*: its own reconcile bound plus spawn/exit slack.
const SUCCESSOR_WAIT_TIMEOUT: Duration =
    Duration::from_secs(SUCCESSOR_RECONCILE_TIMEOUT.as_secs() + 10);

/// How long a killed (or already exited) successor gets to close its pipes before we give up on
/// its diagnostics. Never unbounded: a grandchild that inherited a pipe can hold it open forever.
#[cfg(test)]
const SUCCESSOR_PIPE_DRAIN_GRACE: Duration = Duration::from_secs(2);

/// How long we wait to *reap* a successor we just killed, so the child never outlives this
/// process as a zombie (Unix) or an unclosed handle (Windows).
#[cfg(test)]
const SUCCESSOR_REAP_GRACE: Duration = Duration::from_secs(5);

/// Byte caps on what we capture from the successor's pipes. Follows the watcher's
/// `MAX_STDOUT_BYTES` / `MAX_STDERR_BYTES` split: stdout carries a JSON report, stderr a message.
#[cfg(test)]
const SUCCESSOR_STDOUT_CAP: usize = 64 * 1024;
#[cfg(test)]
const SUCCESSOR_STDERR_CAP: usize = 16 * 1024;

/// Character cap on any successor-provided text that reaches the result JSON.
#[cfg(test)]
const SUCCESSOR_DIAGNOSTIC_CHARS: usize = 512;

/// Number of recoverable intents at drain time, or `None` when the daemon did not report any.
fn recoverable_intent_count(drain: &serde_json::Value) -> Option<u64> {
    drain.get("station_intents")?.get("recoverable")?.as_u64()
}

/// Spawn the successor daemon the switch just installed and wait, bounded, for one reconcile pass.
///
/// This is a deliberate, bounded extension of "only `attach` auto-spawns" (ADR 0028), recorded in
/// ADR 0052: it is what makes the issue's motivating scenario — `telex upgrade` with an idle
/// Copilot session — recover without the user typing anything.
///
/// It runs the pass by **invoking the newly selected binary**, not by calling
/// `connect_or_spawn` in this process. Two reasons, both load-bearing:
///
/// * `connect_or_spawn` spawns `current_exe()`, which during an upgrade is the *pre-switch*
///   binary (the launcher execs `versions/<current>/telex`). That left the old binary running as
///   the daemon, and because `connect_existing` requires the server executable to match the
///   client's, every subsequent client — all of which are the new binary — got `Unauthorized`
///   from a daemon that has no idle shutdown. `telex daemon stop` failed the same way.
/// * The same executable-match rule means this process cannot request a pass from a
///   correctly-spawned successor either. The child does both, and its own
///   `telex daemon reconcile` retries a draining predecessor and a pass that did not run.
///
/// It never fails the upgrade: a successor that cannot be reached is reported, not fatal, because
/// the binary is already switched and the next client operation will spawn one anyway.
async fn verify_successor_reconcile(
    ctx: &Ctx,
    drain: &serde_json::Value,
    successor_binary: &Path,
    trusted_root: &Path,
) -> serde_json::Value {
    let Some(recoverable) = recoverable_intent_count(drain) else {
        return json!({
            "attempted": false,
            "successor_binary": successor_binary.to_string_lossy(),
            "reason": "no station-intent report from the drained daemon",
        });
    };
    if recoverable == 0 {
        return json!({
            "attempted": false,
            "successor_binary": successor_binary.to_string_lossy(),
            "recoverable_at_drain": 0,
            "reason": "no recoverable station intents",
        });
    }
    if !successor_binary.is_file() {
        return json!({
            "attempted": false,
            "successor_binary": successor_binary.to_string_lossy(),
            "recoverable_at_drain": recoverable,
            "reason": format!("successor binary {} is missing", successor_binary.display()),
        });
    }
    let policy = match crate::daemon_bootstrap::BootstrapPolicy::installed_current(
        trusted_root.to_path_buf(),
    ) {
        Ok(policy) => policy,
        Err(error) => {
            return json!({
                "attempted": true,
                "successor_binary": successor_binary.to_string_lossy(),
                "recoverable_at_drain": recoverable,
                "reconciled": false,
                "error": format!("successor bootstrap policy failed: {error}"),
            });
        }
    };
    let store_key = match ctx.store_key() {
        Ok(store_key) => store_key,
        Err(error) => {
            return json!({
                "attempted": true,
                "successor_binary": successor_binary.to_string_lossy(),
                "recoverable_at_drain": recoverable,
                "reconciled": false,
                "error": format!("successor store resolution failed: {error}"),
            });
        }
    };
    let deadline = Instant::now() + SUCCESSOR_WAIT_TIMEOUT;
    let mut last_error = None;
    loop {
        let attempt = async {
            let mut client =
                crate::daemon::connect_or_spawn_with_bootstrap(&store_key, policy.as_ref())
                    .await
                    .map_err(|error| error.to_string())?;
            let paths = crate::daemon::DaemonPaths::current().map_err(|error| error.to_string())?;
            let cap =
                crate::daemon::read_cap_file(&paths.cap_path).map_err(|error| error.to_string())?;
            let proof = cap.admin_cap;
            let response = client
                .request(&Request::ReconcileIntents {
                    proof: Some(proof),
                    scope: None,
                })
                .await
                .map_err(|error| error.to_string())?;
            let status = if matches!(
                &response,
                Response::Reconciled { report } if report.ran && report.restored == 0
            ) {
                drop(client);
                let mut status_client =
                    crate::daemon::connect_existing_with_bootstrap(&store_key, policy.as_ref())
                        .await
                        .map_err(|error| error.to_string())?;
                let paths =
                    crate::daemon::DaemonPaths::current().map_err(|error| error.to_string())?;
                let status_cap = crate::daemon::read_cap_file(&paths.cap_path)
                    .map_err(|error| error.to_string())?;
                match status_client
                    .request(&Request::Status {
                        store_key: Some(store_key.clone()),
                        detail: true,
                        proof: Some(status_cap.admin_cap),
                    })
                    .await
                    .map_err(|error| error.to_string())?
                {
                    Response::StatusReport { status } => Some(status),
                    _ => None,
                }
            } else {
                None
            };
            Ok((response, status))
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, attempt).await {
            Ok(Ok((Response::Reconciled { report }, status))) if report.ran => {
                let observed_restored = status
                    .as_ref()
                    .map(|status| {
                        status
                            .intents
                            .iter()
                            .filter(|intent| {
                                intent.has_member
                                    && matches!(
                                        intent.state,
                                        IntentRecoveryState::Live | IntentRecoveryState::Restored
                                    )
                            })
                            .count()
                    })
                    .unwrap_or_default();
                let restored = report
                    .restored
                    .max(observed_restored.min(recoverable as usize));
                return json!({
                    "attempted": true,
                    "successor_binary": successor_binary.to_string_lossy(),
                    "recoverable_at_drain": recoverable,
                    "reconciled": true,
                    "restored": restored,
                    "refreshed_no_op": report.refreshed_no_op,
                    "deferred_lease": report.deferred_lease,
                    "failed": report.failed,
                    "pass_seq": report.pass_seq,
                });
            }
            Ok(Ok((Response::Reconciled { report }, _))) => {
                last_error = Some(format!(
                    "successor reconcile skipped: {}",
                    report
                        .skipped_reason
                        .as_deref()
                        .unwrap_or("no pass completed")
                ));
            }
            Ok(Ok((Response::Error { code, message, .. }, _))) => {
                last_error = Some(format!("{code}: {message}"));
            }
            Ok(Ok((other, _))) => {
                last_error = Some(format!("unexpected daemon reconcile response: {other:?}"));
            }
            Ok(Err(error)) => last_error = Some(error),
            Err(_) => last_error = Some("successor reconcile attempt timed out".to_string()),
        }
        if Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    json!({
        "attempted": true,
        "successor_binary": successor_binary.to_string_lossy(),
        "recoverable_at_drain": recoverable,
        "reconciled": false,
        "error": last_error.unwrap_or_else(|| "successor reconcile timed out".to_string()),
    })
}

/// Run one successor `daemon reconcile` child to completion (or to a kill), bounded end to end.
///
/// Three properties this owes the caller, none of which `Command::output()` under a timeout gives:
///
/// * **No pipe deadlock.** Both pipes are drained concurrently in their own tasks and keep reading
///   past the capture cap, so a child that fills one stream while we read the other cannot wedge.
/// * **No direct-child survivor.** A child that overruns the bound is explicitly killed *and
///   reaped*: dropping a `tokio` child neither signals nor collects it. A daemon the child
///   successfully spawned is a separate detached service and remains governed by daemon lifecycle.
/// * **A result on every path.** Every branch reports `successor_binary`, so a consumer can always
///   tell which binary the report is about.
#[cfg(test)]
async fn run_successor_reconcile(
    mut command: tokio::process::Command,
    successor_binary: &Path,
    recoverable: u64,
    wait_timeout: Duration,
) -> serde_json::Value {
    let binary = successor_binary.to_string_lossy().to_string();
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            return json!({
                "attempted": true,
                "successor_binary": binary,
                "recoverable_at_drain": recoverable,
                "error": format!("spawning the successor: {e}"),
            })
        }
    };
    let pid = child.id();
    let stdout_capture = child
        .stdout
        .take()
        .map(|pipe| tokio::spawn(drain_capped(pipe, SUCCESSOR_STDOUT_CAP)));
    let stderr_capture = child
        .stderr
        .take()
        .map(|pipe| tokio::spawn(drain_capped(pipe, SUCCESSOR_STDERR_CAP)));
    let status = match tokio::time::timeout(wait_timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => {
            // A failed `wait` leaves the child's fate unknown, so it gets the same kill-and-reap
            // treatment as an overrun rather than being abandoned.
            let terminated = child.start_kill().is_ok();
            let reaped = matches!(
                tokio::time::timeout(SUCCESSOR_REAP_GRACE, child.wait()).await,
                Ok(Ok(_))
            );
            let stderr = collect_capture(stderr_capture).await;
            let _ = collect_capture(stdout_capture).await;
            return json!({
                "attempted": true,
                "successor_binary": binary,
                "recoverable_at_drain": recoverable,
                "terminated": terminated,
                "reaped": reaped,
                "successor_pid": pid,
                "stderr": bounded_diagnostic(&stderr),
                "error": format!("waiting for the successor: {e}"),
            });
        }
        Err(_) => {
            let terminated = child.start_kill().is_ok();
            let reaped = matches!(
                tokio::time::timeout(SUCCESSOR_REAP_GRACE, child.wait()).await,
                Ok(Ok(_))
            );
            let stderr = collect_capture(stderr_capture).await;
            let _ = collect_capture(stdout_capture).await;
            return json!({
                "attempted": true,
                "successor_binary": binary,
                "recoverable_at_drain": recoverable,
                "timed_out": true,
                "terminated": terminated,
                "reaped": reaped,
                "successor_pid": pid,
                "stderr": bounded_diagnostic(&stderr),
                "error": format!(
                    "successor did not report a reconcile pass within {}",
                    render_bound(wait_timeout)
                ),
            });
        }
    };
    let stdout = collect_capture(stdout_capture).await;
    let stderr = collect_capture(stderr_capture).await;
    successor_reconcile_result(
        recoverable,
        status.success(),
        status.code(),
        &stdout,
        &stderr,
        successor_binary,
    )
}

/// Drain a child pipe to EOF, keeping at most `cap` bytes.
///
/// It keeps reading after the cap instead of stopping: the point is that the child never blocks on
/// a full pipe, which is exactly what a capped-then-abandoned reader would cause.
#[cfg(test)]
async fn drain_capped<R: tokio::io::AsyncRead + Unpin>(mut reader: R, cap: usize) -> Vec<u8> {
    use tokio::io::AsyncReadExt;
    let mut captured = Vec::new();
    let mut buffer = [0u8; 8192];
    loop {
        match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => return captured,
            Ok(count) => {
                if captured.len() < cap {
                    let take = count.min(cap - captured.len());
                    captured.extend_from_slice(&buffer[..take]);
                }
            }
        }
    }
}

/// Collect a pipe-drain task, bounded. A reader still blocked after the grace is aborted rather
/// than awaited: a grandchild holding the inherited pipe open must not extend `upgrade`.
#[cfg(test)]
async fn collect_capture(capture: Option<tokio::task::JoinHandle<Vec<u8>>>) -> Vec<u8> {
    let Some(mut capture) = capture else {
        return Vec::new();
    };
    match tokio::time::timeout(SUCCESSOR_PIPE_DRAIN_GRACE, &mut capture).await {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => Vec::new(),
        Err(_) => {
            capture.abort();
            Vec::new()
        }
    }
}

/// Trimmed, character-bounded rendering of captured child output for a diagnostic JSON field.
#[cfg(test)]
fn bounded_diagnostic(bytes: &[u8]) -> String {
    bounded_text(&String::from_utf8_lossy(bytes))
}

#[cfg(test)]
fn bounded_text(text: &str) -> String {
    text.trim()
        .chars()
        .take(SUCCESSOR_DIAGNOSTIC_CHARS)
        .collect()
}

/// Render a bound for the operator-facing message: whole seconds normally, milliseconds for a
/// sub-second bound, which would otherwise read as "within 0s".
#[cfg(test)]
fn render_bound(bound: Duration) -> String {
    if bound.subsec_millis() == 0 {
        format!("{}s", bound.as_secs())
    } else {
        format!("{}ms", bound.as_millis())
    }
}

/// Classify one finished successor run into the `station_intent_reconcile` result.
///
/// stdout is parsed **before** the exit status is consulted. `telex daemon reconcile` exits
/// non-zero precisely when it reports `reconciled: false` — a structured, actionable answer
/// ("no reconcile pass completed before the timeout", "the daemon did not answer...") — so keying
/// on the status first threw away the only diagnosis the successor produced and replaced it with a
/// generic "rejected" plus a stderr tail the daemon never writes.
///
/// Every branch carries `successor_binary`, and every non-zero exit still carries `exit_code` and
/// `min_daemon_minor`, so existing consumers see nothing removed.
#[cfg(test)]
fn successor_reconcile_result(
    recoverable: u64,
    success: bool,
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &[u8],
    successor_binary: &Path,
) -> serde_json::Value {
    let binary = successor_binary.to_string_lossy().to_string();
    let stderr_tail = bounded_diagnostic(stderr);
    let min_daemon_minor = crate::daemon_reconcile::RECONCILE_MIN_DAEMON_MINOR;
    let parsed: serde_json::Value = match serde_json::from_slice(stdout) {
        Ok(parsed) => parsed,
        Err(e) => {
            // No structured report to preserve. A non-zero exit with unparseable stdout is the
            // "successor is too old to understand `daemon reconcile`" shape (a clap usage error),
            // which is what `min_daemon_minor` is a hint for.
            let mut result = json!({
                "attempted": true,
                "successor_binary": binary,
                "recoverable_at_drain": recoverable,
                "exit_code": exit_code,
                "stderr": stderr_tail,
                "stdout": bounded_diagnostic(stdout),
                "error": if success {
                    format!("successor reconcile output was not JSON ({e})")
                } else {
                    "the successor rejected `daemon reconcile`".to_string()
                },
            });
            if !success {
                result["min_daemon_minor"] = json!(min_daemon_minor);
            }
            return result;
        }
    };
    if parsed
        .get("reconciled")
        .and_then(serde_json::Value::as_bool)
        != Some(true)
    {
        let mut result = json!({
            "attempted": true,
            "successor_binary": binary,
            "recoverable_at_drain": recoverable,
            "exit_code": exit_code,
            "reconciled": false,
            "stderr": stderr_tail,
            "error": parsed
                .get("error")
                .and_then(serde_json::Value::as_str)
                .map(bounded_text)
                .unwrap_or_else(|| "successor reported no completed reconcile pass".to_string()),
        });
        if let Some(store_key) = parsed.get("store_key").and_then(serde_json::Value::as_str) {
            result["store_key"] = json!(bounded_text(store_key));
        }
        if !success {
            result["min_daemon_minor"] = json!(min_daemon_minor);
        }
        return result;
    }
    let report = parsed.get("report").cloned().unwrap_or(json!({}));
    let count = |key: &str| {
        report
            .get(key)
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
    };
    json!({
        "attempted": true,
        "reconciled": true,
        "recoverable_at_drain": recoverable,
        "exit_code": exit_code,
        "restored": count("restored"),
        "refreshed_no_op": count("refreshed_no_op"),
        "deferred_lease": count("deferred_lease"),
        "failed": count("failed"),
        "pass_seq": count("pass_seq"),
        "successor_binary": binary,
    })
}

/// Render the station-intent part of an upgrade/rollback result in text mode.
fn print_station_intent_summary(drain: &serde_json::Value, reconcile: &serde_json::Value) {
    match drain.get("station_intents") {
        Some(serde_json::Value::Object(report)) => {
            let get = |key: &str| {
                report
                    .get(key)
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            };
            println!(
                "station intents  recoverable {} pending {} degraded {} incompatible {} unknown {}",
                get("recoverable"),
                get("pending"),
                get("degraded"),
                get("incompatible"),
                get("unknown")
            );
            if get("pending") > 0 {
                println!(
                    "station intents  {} pending intent(s) are not finalized; a successor cannot restore them until the next Copilot turn boundary",
                    get("pending")
                );
            }
            if get("degraded") + get("incompatible") > 0 {
                println!(
                    "station intents  {} intent(s) need `telex --address <station> copilot resume` after this switch",
                    get("degraded") + get("incompatible")
                );
            }
        }
        _ => println!("station intents  unavailable (no report from the drained daemon)"),
    }
    if reconcile
        .get("attempted")
        .and_then(serde_json::Value::as_bool)
        == Some(true)
    {
        match reconcile.get("error").and_then(serde_json::Value::as_str) {
            Some(error) => println!("station intents  successor reconcile incomplete: {error}"),
            None => println!(
                "station intents  successor restored {} / deferred {} / failed {}",
                reconcile
                    .get("restored")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                reconcile
                    .get("deferred_lease")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0),
                reconcile
                    .get("failed")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0)
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn managed_switch_requires_the_anchor_contract_before_staging() {
        let version = crate::daemon::managed::CONTRACT_VERSION;
        let journal = crate::daemon::managed::JOURNAL;
        for contract in [
            json!(null),
            json!({"version":1, "explicitDrain":true,"watcherGrant":true}),
            json!({"version":version, "explicitDrain":true,"watcherGrant":true}),
            json!({"version":version + 1, "journal":journal,"explicitDrain":true,"watcherGrant":true}),
            json!({"version":version, "journal":journal,"explicitDrain":false,"watcherGrant":true}),
            json!({"version":version, "journal":journal,"explicitDrain":true}),
            json!({"version":version, "journal":journal,"explicitDrain":true,"watcherGrant":true}),
            json!({"version":version, "journal":"other","explicitDrain":true,"watcherGrant":true,"guardHandoff":true}),
        ] {
            assert!(require_managed_contract(&json!({"managedRuntime":contract})).is_err());
        }
        require_managed_contract(&json!({"managedRuntime":{
            "version":crate::daemon::managed::CONTRACT_VERSION,
            "journal":journal,
            "explicitDrain":true,"watcherGrant":true,"guardHandoff":true
        }}))
        .unwrap();
    }

    /// When a foreign-executable daemon (started by a different telex binary) owns the store, the
    /// IPC auth check returns DaemonError::Unauthorized before the drain request is even sent.
    /// The error should name the cause and suggest --skip-drain so it is actionable (issue #81).
    #[test]
    fn drain_unauthorized_connection_error_is_actionable() {
        let inner = "server executable /a/telex does not match /b/telex";
        let formatted = unauthorized_drain_message(inner, false);
        assert!(
            formatted.contains("foreign-executable daemon"),
            "message should name the foreign-executable cause: {formatted}"
        );
        assert!(
            formatted.contains("--skip-drain"),
            "message should suggest --skip-drain: {formatted}"
        );
        assert!(
            formatted.contains(inner),
            "message should include original detail: {formatted}"
        );
    }

    /// When the daemon responds with Unauthorized to a Drain request (response-level auth error),
    /// the error message should also be actionable (issue #81).
    #[test]
    fn drain_unauthorized_response_error_is_actionable() {
        let raw_message = "proof rejected by daemon".to_string();
        let formatted = unauthorized_drain_message(&raw_message, true);
        assert!(
            formatted.contains("foreign-executable daemon"),
            "message should name the foreign-executable cause: {formatted}"
        );
        assert!(
            formatted.contains("--skip-drain"),
            "message should suggest --skip-drain: {formatted}"
        );
        assert!(
            formatted.contains(&raw_message),
            "message should include original detail: {formatted}"
        );
    }

    #[test]
    fn ordinary_drain_requires_the_target_roots_selected_image() {
        let selected = Path::new("/install-b/versions/v1/telex");
        assert!(validate_drain_caller_paths(selected, Some(selected)).is_ok());

        let mismatch = validate_drain_caller_paths(Path::new("/install-a/telex"), Some(selected))
            .expect_err("a caller from another install root must not drain");
        assert!(mismatch.to_string().contains("does not match"));

        let missing = validate_drain_caller_paths(Path::new("/install-a/telex"), None)
            .expect_err("a root without current has no ordinary drain authority");
        assert!(missing.to_string().contains("--skip-drain"));
    }

    #[test]
    fn strip_sensitive_env_hides_github_token_from_child() {
        // MF-1: the version probe must not leak the user's token to the forked candidate binary.
        std::env::set_var("GITHUB_TOKEN", "SENTINEL_LEAK_9x7q");
        #[cfg(windows)]
        let mut cmd = {
            let mut c = Command::new("cmd");
            c.args(["/c", "echo", "%GITHUB_TOKEN%"]);
            c
        };
        #[cfg(unix)]
        let mut cmd = {
            let mut c = Command::new("sh");
            c.args(["-c", "printf %s \"${GITHUB_TOKEN:-}\""]);
            c
        };
        strip_sensitive_env(&mut cmd);
        let output = cmd.output().expect("run env-echo child");
        std::env::remove_var("GITHUB_TOKEN");
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            !stdout.contains("SENTINEL_LEAK_9x7q"),
            "GITHUB_TOKEN leaked to the probe child: {stdout:?}"
        );
    }

    #[test]
    fn source_metadata_intentionally_maps_legacy_missing_build_id_to_unknown() {
        let value = serde_json::json!({
            "version": {
                "package_version": "0.1.0",
                "supported_schema_min": 2,
                "supported_schema_max": 2
            },
            "daemon_metadata": {
                "protocol_version": {
                    "major": 1,
                    "minor": 0
                },
                "required_capabilities": ["send"]
            },
            "copilot": {
                "bridge_protocol": 1,
                "min_compatible_plugin_version": "0.1.0"
            }
        });

        // An older candidate cannot report a field it predates. Preserve that
        // first-hop uncertainty explicitly rather than inventing build identity.
        let metadata = parse_source_metadata(&value).unwrap();
        assert_eq!(metadata.build_id, install::UNKNOWN_BUILD_ID);
        assert_eq!((metadata.schema_min, metadata.schema_max), (2, 2));

        let mut current = value;
        current["version"]["build_id"] = serde_json::json!("candidate-build");
        let metadata = parse_source_metadata(&current).unwrap();
        assert_eq!(metadata.build_id, "candidate-build");
    }

    #[test]
    fn successor_reconcile_reports_rejection_with_bounded_stderr() {
        let stderr = format!("unsupported argument {}", "x".repeat(700));
        let result = successor_reconcile_result(
            2,
            false,
            Some(2),
            b"",
            stderr.as_bytes(),
            Path::new("old-telex"),
        );
        assert_eq!(result["attempted"], true);
        assert_eq!(result["recoverable_at_drain"], 2);
        assert_eq!(result["exit_code"], 2);
        assert_eq!(result["error"], "the successor rejected `daemon reconcile`");
        assert!(
            result["stderr"].as_str().unwrap().chars().count() <= 512,
            "stderr must stay bounded in JSON and text output"
        );
        assert_eq!(
            result["min_daemon_minor"],
            crate::daemon_reconcile::RECONCILE_MIN_DAEMON_MINOR
        );
    }

    #[test]
    fn successor_reconcile_preserves_non_json_diagnostics() {
        let result = successor_reconcile_result(
            1,
            true,
            Some(0),
            b"not json",
            b"current successor could not open the intent scope",
            Path::new("current-telex"),
        );
        assert_eq!(result["attempted"], true);
        assert!(result["error"]
            .as_str()
            .unwrap()
            .contains("output was not JSON"));
        assert_eq!(
            result["stderr"],
            "current successor could not open the intent scope"
        );
    }

    fn test_ctx() -> Ctx {
        Ctx {
            cfg: crate::config::Config {
                backend_selector: None,
                db_override: None,
                default_address: None,
                liveness_window_secs: 30,
            },
            fmt: crate::output::Format::Json,
            address: None,
        }
    }

    /// A command that outlives any bound this test gives it, with no grandchildren to orphan.
    fn long_sleep_command() -> tokio::process::Command {
        #[cfg(windows)]
        {
            let mut command = tokio::process::Command::new("powershell");
            command.args(["-NoProfile", "-Command", "Start-Sleep -Seconds 120"]);
            command
        }
        #[cfg(unix)]
        {
            let mut command = tokio::process::Command::new("sh");
            command.args(["-c", "sleep 120"]);
            command
        }
    }

    #[cfg(unix)]
    fn process_is_running(pid: u32) -> bool {
        // The child has already been reaped, so ESRCH here means "gone", not "not ours".
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    #[cfg(windows)]
    fn process_is_running(pid: u32) -> bool {
        // Reuse the daemon's own liveness probe, which is deliberately conservative: an ambiguous
        // failure reports *alive*, so this assertion cannot pass by accident.
        crate::session_watch::process_alive(pid)
    }

    /// `telex daemon reconcile` exits non-zero for exactly the case it explains best: a pass that
    /// did not run. Keying on the exit status first discarded that structured answer, so an
    /// operator saw "the successor rejected `daemon reconcile`" for a successor that had in fact
    /// answered in full.
    #[test]
    fn successor_reconcile_preserves_a_structured_report_from_a_nonzero_exit() {
        let stdout = br#"{"reconciled":false,"store_key":"scope-abc","error":"no reconcile pass completed before the timeout"}"#;
        let result = successor_reconcile_result(
            3,
            false,
            Some(1),
            stdout,
            b"",
            Path::new("versions/v2/telex"),
        );
        assert_eq!(result["attempted"], true);
        assert_eq!(result["reconciled"], false);
        assert_eq!(result["exit_code"], 1);
        assert_eq!(result["recoverable_at_drain"], 3);
        assert_eq!(
            result["error"], "no reconcile pass completed before the timeout",
            "the successor's own diagnosis must survive its non-zero exit: {result}"
        );
        assert_eq!(result["store_key"], "scope-abc");
        assert_eq!(result["successor_binary"], "versions/v2/telex");
        // Additive compatibility: every non-zero exit still carries the old hint fields.
        assert_eq!(
            result["min_daemon_minor"],
            crate::daemon_reconcile::RECONCILE_MIN_DAEMON_MINOR
        );
    }

    #[test]
    fn successor_reconcile_bounds_a_structured_error_from_a_nonzero_exit() {
        let stdout = serde_json::to_vec(&json!({
            "reconciled": false,
            "store_key": "s".repeat(4096),
            "error": "x".repeat(9000),
        }))
        .expect("encode oversized successor report");
        let result =
            successor_reconcile_result(1, false, Some(1), &stdout, b"", Path::new("next-telex"));
        assert_eq!(result["reconciled"], false);
        assert!(
            result["error"].as_str().unwrap().chars().count() <= SUCCESSOR_DIAGNOSTIC_CHARS,
            "a child-provided error must stay bounded: {result}"
        );
        assert!(
            result["store_key"].as_str().unwrap().chars().count() <= SUCCESSOR_DIAGNOSTIC_CHARS,
            "a child-provided store key must stay bounded: {result}"
        );
    }

    /// Whichever way the successor step ends, the result must say which binary it is about —
    /// otherwise a report from `upgrade` and one from `rollback` are indistinguishable.
    #[tokio::test]
    async fn successor_reconcile_names_the_binary_on_every_branch() {
        let ctx = test_ctx();
        let missing = std::env::current_dir()
            .expect("cwd")
            .join("no-such-successor-telex");
        let skipped = vec![
            (
                "no station-intent report",
                verify_successor_reconcile(&ctx, &json!({}), &missing, &missing).await,
            ),
            (
                "nothing recoverable",
                verify_successor_reconcile(
                    &ctx,
                    &json!({"station_intents": {"recoverable": 0}}),
                    &missing,
                    &missing,
                )
                .await,
            ),
            (
                "missing successor binary",
                verify_successor_reconcile(
                    &ctx,
                    &json!({"station_intents": {"recoverable": 2}}),
                    &missing,
                    &missing,
                )
                .await,
            ),
        ];
        for (label, result) in &skipped {
            assert_eq!(result["attempted"], false, "{label}: {result}");
            assert_eq!(
                result["successor_binary"],
                missing.to_string_lossy().as_ref(),
                "{label} must still name the successor: {result}"
            );
        }

        let spawn_failure = run_successor_reconcile(
            tokio::process::Command::new(&missing),
            &missing,
            2,
            Duration::from_secs(5),
        )
        .await;
        assert_eq!(spawn_failure["attempted"], true);
        assert_eq!(
            spawn_failure["successor_binary"],
            missing.to_string_lossy().as_ref(),
            "a spawn failure must name the successor: {spawn_failure}"
        );

        let reconciled = successor_reconcile_result(
            1,
            true,
            Some(0),
            br#"{"reconciled":true,"report":{"restored":1,"pass_seq":4}}"#,
            b"",
            Path::new("done-telex"),
        );
        let structured_failure = successor_reconcile_result(
            1,
            false,
            Some(1),
            br#"{"reconciled":false,"error":"the daemon did not answer"}"#,
            b"",
            Path::new("failed-telex"),
        );
        let malformed_zero =
            successor_reconcile_result(1, true, Some(0), b"not json", b"", Path::new("odd-telex"));
        let malformed_nonzero = successor_reconcile_result(
            1,
            false,
            Some(2),
            b"error: unrecognized subcommand",
            b"usage: telex daemon",
            Path::new("old-telex"),
        );
        for (label, result, expected) in [
            ("reconciled", &reconciled, "done-telex"),
            ("structured failure", &structured_failure, "failed-telex"),
            ("malformed on exit 0", &malformed_zero, "odd-telex"),
            ("malformed on exit 2", &malformed_nonzero, "old-telex"),
        ] {
            assert_eq!(result["attempted"], true, "{label}: {result}");
            assert_eq!(
                result["successor_binary"], expected,
                "{label} must name the successor: {result}"
            );
        }
        assert_eq!(reconciled["restored"], 1);
        assert_eq!(reconciled["pass_seq"], 4);
        assert_eq!(reconciled["reconciled"], true);
    }

    /// A successor CLI child that never exits must not outlive the `upgrade` that started it: the
    /// old code dropped the direct child on timeout, which neither signals nor collects it.
    #[tokio::test]
    async fn successor_reconcile_kills_and_reaps_a_child_that_overruns_the_bound() {
        let started = Instant::now();
        let result = run_successor_reconcile(
            long_sleep_command(),
            Path::new("hung-telex"),
            4,
            Duration::from_millis(750),
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(30),
            "the successor step must stay bounded, took {:?}",
            started.elapsed()
        );
        assert_eq!(result["attempted"], true, "{result}");
        assert_eq!(result["timed_out"], true, "{result}");
        assert_eq!(result["terminated"], true, "{result}");
        assert_eq!(result["reaped"], true, "{result}");
        assert_eq!(result["recoverable_at_drain"], 4, "{result}");
        assert_eq!(result["successor_binary"], "hung-telex", "{result}");
        assert!(
            result["error"]
                .as_str()
                .unwrap()
                .contains("did not report a reconcile pass within 750ms"),
            "the message must name the bound it actually applied: {result}"
        );
        let pid = result["successor_pid"]
            .as_u64()
            .expect("the timeout branch must report the pid it killed") as u32;
        assert!(
            !process_is_running(pid),
            "the timed-out successor (pid {pid}) must be terminated, not abandoned"
        );
    }

    /// The capture is bounded, but the reader must keep draining past the cap — a reader that
    /// stops reading is exactly how a child blocks forever on a full pipe.
    #[tokio::test]
    async fn successor_capture_is_bounded_but_keeps_draining() {
        let payload = vec![b'x'; 200_000];
        let captured = drain_capped(&payload[..], 1024).await;
        assert_eq!(
            captured.len(),
            1024,
            "capture must stop growing at the cap while the drain continues"
        );
        let bounded = bounded_diagnostic(&captured);
        assert!(bounded.chars().count() <= SUCCESSOR_DIAGNOSTIC_CHARS);
    }
}
