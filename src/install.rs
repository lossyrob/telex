//! Versioned install layout, stable launcher dispatch, and local upgrade helpers.

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::bundle::{self, BundleManifest};

pub const LAUNCHER_GUARD_ENV: &str = "TELEX_LAUNCHER_ACTIVE";
pub const INSTALL_ROOT_ENV: &str = "TELEX_INSTALL_ROOT";
pub const UNKNOWN_BUILD_ID: &str = "unknown";
pub const BUILD_ID: &str = env!("TELEX_BUILD_ID");
pub const SUPPORTED_SCHEMA_MIN: i64 = 2;
pub const SUPPORTED_SCHEMA_MAX: i64 = 3;
pub const APPLICATION_BOOTSTRAP_ADMISSION_VERSION: u16 = 1;
#[cfg(feature = "sqlite")]
const _: () = assert!(SUPPORTED_SCHEMA_MAX == crate::backend::sqlite::CURRENT_SCHEMA_VERSION);
#[cfg(feature = "postgres")]
const _: () = assert!(SUPPORTED_SCHEMA_MAX == crate::backend::postgres::CURRENT_SCHEMA_VERSION);

#[derive(Debug, Clone, Serialize)]
pub struct InstallLayout {
    pub root: PathBuf,
    pub bin_dir: PathBuf,
    pub versions_dir: PathBuf,
    pub current_path: PathBuf,
    pub previous_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionManifest {
    pub tag: String,
    pub package_version: String,
    #[serde(default = "unknown_build_id")]
    pub build_id: String,
    pub binary: String,
    pub installed_at_ms: i64,
    pub source: String,
    pub schema_min: i64,
    pub schema_max: i64,
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub required_capabilities: Vec<String>,
    #[serde(default)]
    pub application_bootstrap_admission_version: u16,
    pub copilot_bridge_protocol: u32,
    pub min_compatible_plugin_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle: Option<BundleManifest>,
}

#[derive(Debug, Clone)]
pub struct SourceMetadata {
    pub package_version: String,
    pub build_id: String,
    pub schema_min: i64,
    pub schema_max: i64,
    pub protocol_major: u16,
    pub protocol_minor: u16,
    pub required_capabilities: Vec<String>,
    pub application_bootstrap_admission_version: u16,
    pub copilot_bridge_protocol: u32,
    pub min_compatible_plugin_version: String,
    pub bundle: Option<BundleManifest>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VersionInfo {
    pub package_version: &'static str,
    pub build_id: &'static str,
    pub current_exe: String,
    pub launcher_guard_env: &'static str,
    pub supported_schema_min: i64,
    pub supported_schema_max: i64,
    pub application_bootstrap_admission_version: u16,
    pub install: InstallInfo,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallInfo {
    pub root: String,
    pub bin: String,
    pub current_tag: Option<String>,
    pub previous_tag: Option<String>,
    pub active_tag: Option<String>,
    pub current_binary: Option<String>,
    pub current_manifest: Option<VersionManifest>,
    pub current_watcher: Option<String>,
    pub bundle_verification_error: Option<String>,
    pub layout_detected: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallResult {
    pub installed: String,
    pub binary: String,
    pub launcher: String,
    pub root: String,
    pub current_tag: Option<String>,
    pub previous_tag: Option<String>,
    pub switched: bool,
    pub warnings: Vec<String>,
    pub watcher: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SwitchResult {
    pub switched_to: String,
    pub previous_tag: Option<String>,
    pub current_binary: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcEntry {
    pub tag: String,
    pub path: String,
    pub action: &'static str,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct GcReport {
    pub root: String,
    pub dry_run: bool,
    pub force: bool,
    pub entries: Vec<GcEntry>,
}

pub fn exe_name() -> &'static str {
    if cfg!(windows) {
        "telex.exe"
    } else {
        "telex"
    }
}

pub fn default_install_root() -> Result<PathBuf> {
    if let Some(root) = std::env::var_os(INSTALL_ROOT_ENV) {
        return Ok(PathBuf::from(root));
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
            .ok_or_else(|| anyhow!("cannot resolve LOCALAPPDATA for telex install root"))?;
        Ok(base.join("telex"))
    }
    #[cfg(not(windows))]
    {
        let home = dirs::home_dir().ok_or_else(|| anyhow!("could not determine home directory"))?;
        Ok(home.join(".local").join("share").join("telex"))
    }
}

pub fn layout_for_root(root: impl Into<PathBuf>) -> InstallLayout {
    let root = root.into();
    InstallLayout {
        bin_dir: root.join("bin"),
        versions_dir: root.join("versions"),
        current_path: root.join("current"),
        previous_path: root.join("previous"),
        root,
    }
}

pub fn current_layout() -> Result<InstallLayout> {
    let exe = std::env::current_exe().context("resolving current executable")?;
    Ok(layout_for_root(match infer_install_root_from_exe(&exe) {
        Some(root) => root,
        None => default_install_root()?,
    }))
}

pub fn layout_from_optional_root(root: Option<PathBuf>) -> Result<InstallLayout> {
    Ok(layout_for_root(match root {
        Some(root) => root,
        None => current_layout()?.root,
    }))
}

pub(crate) fn prepare_install_root(path: &Path) -> Result<()> {
    ensure_private_dir(path)
}

pub fn infer_install_root_from_exe(exe: &Path) -> Option<PathBuf> {
    let parent = exe.parent()?;
    if parent.file_name().and_then(|n| n.to_str()) == Some("bin") {
        return parent.parent().map(Path::to_path_buf);
    }
    let tag_dir = parent;
    let versions = tag_dir.parent()?;
    if versions.file_name().and_then(|n| n.to_str()) == Some("versions") {
        return versions.parent().map(Path::to_path_buf);
    }
    None
}

pub fn maybe_dispatch_launcher() -> Result<Option<i32>> {
    // Run this binary's own CLI when any launcher invariant is absent: recursion guard already set,
    // executable is outside a telex install root, executable is not the root bin/ launcher, no current
    // tag is selected, current points back to this launcher, or the selected target cannot be exec'd.
    if std::env::var_os(LAUNCHER_GUARD_ENV).is_some() {
        return Ok(None);
    }
    let exe = std::env::current_exe().context("resolving current executable")?;
    let Some(root) = infer_install_root_from_exe(&exe) else {
        return Ok(None);
    };
    let parent_is_bin = exe
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        == Some("bin");
    if !parent_is_bin {
        return Ok(None);
    }
    let layout = layout_for_root(root);
    let Some(target) = current_binary(&layout)? else {
        return Ok(None);
    };
    if !target.is_file() {
        eprintln!(
            "telex launcher: selected version binary is missing ({}); running bundled CLI. Run `telex rollback` or rerun the installer to repair.",
            target.display()
        );
        return Ok(None);
    }
    let exe_canon = fs::canonicalize(&exe).unwrap_or(exe);
    let target_canon = fs::canonicalize(&target).unwrap_or(target.clone());
    let versions_canon = fs::canonicalize(&layout.versions_dir).unwrap_or(layout.versions_dir);
    if !target_canon.starts_with(&versions_canon) {
        eprintln!(
            "telex launcher: selected version binary {} is outside {}; running bundled CLI.",
            target_canon.display(),
            versions_canon.display()
        );
        return Ok(None);
    }
    if exe_canon == target_canon {
        return Ok(None);
    }

    let status = match Command::new(&target)
        .args(std::env::args_os().skip(1))
        .env(LAUNCHER_GUARD_ENV, "1")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
    {
        Ok(status) => status,
        Err(e) => {
            eprintln!(
                "telex launcher: failed to exec {} ({e}); running bundled CLI.",
                target.display()
            );
            return Ok(None);
        }
    };
    Ok(Some(status.code().unwrap_or(1)))
}

pub fn version_info(root: Option<PathBuf>) -> Result<VersionInfo> {
    let exe = std::env::current_exe().context("resolving current executable")?;
    let layout = layout_from_optional_root(root)?;
    let current_tag = read_tag_file(&layout.current_path)?;
    let previous_tag = read_tag_file(&layout.previous_path)?;
    let active_tag = active_tag_from_exe(&exe);
    let current_binary = current_binary(&layout)?;
    let current_manifest = current_tag
        .as_deref()
        .and_then(|tag| read_manifest(&layout, tag).ok());
    let (current_watcher, bundle_verification_error) = match &current_manifest {
        Some(manifest) if manifest.bundle.is_some() => {
            let directory = layout.versions_dir.join(&manifest.tag);
            match verify_installed_bundle(&directory, manifest) {
                Ok(()) => (
                    Some(
                        directory
                            .join(bundle::WATCHER_DIRECTORY)
                            .join(bundle::watcher_name())
                            .to_string_lossy()
                            .into_owned(),
                    ),
                    None,
                ),
                Err(error) => (None, Some(format!("{error:#}"))),
            }
        }
        _ => (None, None),
    };
    Ok(VersionInfo {
        package_version: env!("CARGO_PKG_VERSION"),
        build_id: BUILD_ID,
        current_exe: exe.to_string_lossy().into_owned(),
        launcher_guard_env: LAUNCHER_GUARD_ENV,
        supported_schema_min: SUPPORTED_SCHEMA_MIN,
        supported_schema_max: SUPPORTED_SCHEMA_MAX,
        application_bootstrap_admission_version: APPLICATION_BOOTSTRAP_ADMISSION_VERSION,
        install: InstallInfo {
            root: layout.root.to_string_lossy().into_owned(),
            bin: layout
                .bin_dir
                .join(exe_name())
                .to_string_lossy()
                .into_owned(),
            current_tag,
            previous_tag,
            active_tag,
            current_binary: current_binary.map(|p| p.to_string_lossy().into_owned()),
            current_manifest,
            current_watcher,
            bundle_verification_error,
            layout_detected: layout.current_path.exists() && layout.versions_dir.exists(),
        },
    })
}

pub fn install_binary(
    layout: &InstallLayout,
    tag: &str,
    source_binary: &Path,
    source_label: &str,
    switch_current: bool,
    source_metadata: Option<SourceMetadata>,
) -> Result<InstallResult> {
    install_binary_inner(
        layout,
        tag,
        source_binary,
        source_label,
        source_metadata,
        Publication::Launcher { switch_current },
    )
}

pub(crate) fn install_binary_without_launcher(
    layout: &InstallLayout,
    tag: &str,
    source_binary: &Path,
    source_label: &str,
    source_metadata: Option<SourceMetadata>,
    finalize: impl Fn(&Path, &VersionManifest) -> Result<()>,
) -> Result<InstallResult> {
    install_binary_inner(
        layout,
        tag,
        source_binary,
        source_label,
        source_metadata,
        Publication::Staged(&finalize),
    )
}

enum Publication<'a> {
    Launcher { switch_current: bool },
    Staged(&'a dyn Fn(&Path, &VersionManifest) -> Result<()>),
}

fn install_binary_inner(
    layout: &InstallLayout,
    tag: &str,
    source_binary: &Path,
    source_label: &str,
    source_metadata: Option<SourceMetadata>,
    publication: Publication<'_>,
) -> Result<InstallResult> {
    let switch_current = matches!(
        publication,
        Publication::Launcher {
            switch_current: true
        }
    );
    let refresh_path_launcher = matches!(publication, Publication::Launcher { .. });
    validate_tag(tag)?;
    if !source_binary.is_file() {
        bail!("upgrade source is not a file: {}", source_binary.display());
    }
    let previous_tag = read_tag_file(&layout.current_path)?;
    let version_dir = layout.versions_dir.join(tag);
    let version_binary = version_dir.join(exe_name());
    ensure_private_dir(&layout.root)?;
    ensure_private_dir(&layout.versions_dir)?;
    if version_dir.exists() {
        bail!("installed version {tag} is immutable; choose a new version tag or switch to it");
    }
    let staging_dir = layout.versions_dir.join(format!(
        ".{tag}.install-{}-{}",
        std::process::id(),
        crate::model::now_ms()
    ));
    if staging_dir.exists() {
        std::fs::remove_dir_all(&staging_dir)?;
    }
    ensure_private_dir(&staging_dir)
        .with_context(|| format!("creating staging dir {}", staging_dir.display()))?;
    let staging_binary = staging_dir.join(exe_name());
    let staged = (|| -> Result<()> {
        copy_if_different(source_binary, &staging_binary)
            .with_context(|| format!("staging binary into {}", staging_binary.display()))?;
        if let Some(metadata) = &source_metadata {
            if let Some(bundle) = &metadata.bundle {
                let source_dir = source_binary
                    .parent()
                    .context("bundle source has no parent")?;
                bundle.verify(source_dir, &metadata.build_id, false)?;
                stage_companions(
                    source_dir,
                    &staging_dir.join(bundle::WATCHER_DIRECTORY),
                    bundle,
                )?;
                bundle.verify(&staging_dir, &metadata.build_id, true)?;
            }
        }
        let canonical_versions =
            std::fs::canonicalize(&layout.versions_dir).with_context(|| {
                format!(
                    "canonicalizing versions directory {}",
                    layout.versions_dir.display()
                )
            })?;
        let final_manifest_binary = canonical_versions.join(tag).join(exe_name());
        let manifest = current_manifest(
            tag,
            &final_manifest_binary,
            source_label,
            previous_tag.clone(),
            source_metadata,
        );
        let raw = serde_json::to_string_pretty(&manifest)?;
        atomic_write(&staging_dir.join("manifest.json"), &raw)?;
        // Publish the receipt and immutable files as one directory. A crash
        // before rename may leave private scratch files but never claims TAG.
        if let Publication::Staged(finalize) = publication {
            finalize(&staging_dir, &manifest)?;
        }
        std::fs::rename(&staging_dir, &version_dir).with_context(|| {
            format!(
                "publishing immutable version directory {}",
                version_dir.display()
            )
        })?;
        Ok(())
    })();
    if let Err(error) = staged {
        let _ = std::fs::remove_dir_all(&staging_dir);
        return Err(error);
    }

    let launcher = layout.bin_dir.join(exe_name());
    let warnings = if refresh_path_launcher {
        refresh_launcher(layout, &version_binary)?
    } else {
        Vec::new()
    };

    if switch_current {
        switch_to(layout, tag)?;
    }

    Ok(InstallResult {
        installed: tag.to_string(),
        binary: version_binary.to_string_lossy().into_owned(),
        launcher: launcher.to_string_lossy().into_owned(),
        root: layout.root.to_string_lossy().into_owned(),
        current_tag: read_tag_file(&layout.current_path)?,
        previous_tag,
        switched: switch_current,
        warnings,
        watcher: read_manifest(layout, tag)?.bundle.map(|_| {
            version_dir
                .join(bundle::WATCHER_DIRECTORY)
                .join(bundle::watcher_name())
                .to_string_lossy()
                .into_owned()
        }),
    })
}

pub(crate) fn refresh_launcher(
    layout: &InstallLayout,
    source_binary: &Path,
) -> Result<Vec<String>> {
    let launcher = layout.bin_dir.join(exe_name());
    ensure_private_dir(&layout.bin_dir)
        .with_context(|| format!("creating bin dir {}", layout.bin_dir.display()))?;
    let mut warnings = Vec::new();
    if !launcher.exists() {
        copy_if_different(source_binary, &launcher)
            .with_context(|| format!("creating launcher {}", launcher.display()))?;
    } else if std::fs::canonicalize(&launcher).ok() != std::fs::canonicalize(source_binary).ok() {
        if let Err(error) = copy_if_different(source_binary, &launcher) {
            warnings.push(format!(
                "could not refresh launcher {} ({error}); existing PATH binary may predate launcher mode, so rerun the installer after old processes exit",
                launcher.display()
            ));
        }
    }
    Ok(warnings)
}

fn stage_companions(source: &Path, destination: &Path, bundle: &BundleManifest) -> Result<()> {
    ensure_private_dir(destination)?;
    for member in &bundle.members {
        if member.name != exe_name() {
            copy_if_different(&source.join(&member.name), &destination.join(&member.name))?;
        }
    }
    Ok(())
}

pub(crate) fn verify_installed_bundle(directory: &Path, manifest: &VersionManifest) -> Result<()> {
    if let Some(bundle) = &manifest.bundle {
        bundle.verify(directory, &manifest.build_id, true)?;
    }
    Ok(())
}

/// Complete an RC3-created version without replacing Telex or changing runtime selection.
pub(crate) fn complete_bundle(
    layout: &InstallLayout,
    tag: &str,
    source: &Path,
    metadata: &SourceMetadata,
) -> Result<bool> {
    validate_tag(tag)?;
    let bundle = metadata
        .bundle
        .as_ref()
        .context("completion requires a complete release bundle")?;
    let source_dir = source.parent().context("bundle source has no parent")?;
    bundle.verify(source_dir, &metadata.build_id, false)?;
    if read_tag_file(&layout.current_path)?.as_deref() != Some(tag) {
        bail!("bundle completion requires {tag} to be selected; use rollback first");
    }
    let directory = layout.versions_dir.join(tag);
    let mut manifest = read_manifest(layout, tag)?;
    if manifest.build_id != metadata.build_id
        || manifest.package_version != metadata.package_version
    {
        bail!("bundle completion refuses a different installed Telex build or package version");
    }
    let telex_member = bundle
        .members
        .iter()
        .find(|member| member.name == exe_name())
        .context("bundle is missing Telex")?;
    if bundle::file_sha256(&directory.join(exe_name()))? != telex_member.sha256 {
        bail!("bundle completion refuses a different installed Telex SHA-256");
    }
    if let Some(installed) = &manifest.bundle {
        if installed != bundle {
            bail!("installed bundle is immutable and differs from the requested bundle");
        }
        verify_installed_bundle(&directory, &manifest)?;
        return Ok(false);
    }
    let destination = directory.join(bundle::WATCHER_DIRECTORY);
    if !destination.try_exists()? {
        let staging = directory.join(format!(
            ".watcher-install-{}-{}",
            std::process::id(),
            crate::model::now_ms()
        ));
        ensure_private_dir(&staging)?;
        let result = (|| -> Result<()> {
            stage_companions(source_dir, &staging, bundle)?;
            for member in &bundle.members {
                if member.name != exe_name()
                    && bundle::file_sha256(&staging.join(&member.name))? != member.sha256
                {
                    bail!(
                        "staged bundle companion {} has a SHA-256 mismatch",
                        member.name
                    );
                }
            }
            fs::rename(&staging, &destination).context("publishing complete Watcher directory")?;
            Ok(())
        })();
        if let Err(error) = result {
            let cleanup = fs::remove_dir_all(&staging);
            return match cleanup {
                Ok(()) => Err(error),
                Err(cleanup) => Err(anyhow!("{error}; staging cleanup failed: {cleanup}")),
            };
        }
    }
    // An interrupted completion can leave the directory but no published metadata.
    // Reuse it only after verifying every existing member; never replace any file.
    let expected: BTreeSet<_> = bundle
        .members
        .iter()
        .filter(|member| member.name != exe_name())
        .map(|member| member.name.clone())
        .collect();
    let actual = fs::read_dir(&destination)?
        .map(|entry| Ok(entry?.file_name().to_string_lossy().into_owned()))
        .collect::<Result<BTreeSet<_>>>()?;
    if actual != expected {
        bail!(
            "existing Watcher directory differs from the complete bundle; no files were replaced"
        );
    }
    bundle.verify(&directory, &metadata.build_id, true)?;
    manifest.bundle = Some(bundle.clone());
    crate::platform_fs::replace_owner_only_file_atomic(
        &directory.join("manifest.json"),
        &serde_json::to_vec_pretty(&manifest)?,
    )
    .context(
        "publishing completed bundle metadata; verified Watcher directory retained for retry",
    )?;
    Ok(true)
}

pub fn switch_to(layout: &InstallLayout, tag: &str) -> Result<SwitchResult> {
    validate_tag(tag)?;
    let manifest = read_manifest(layout, tag)?;
    validate_manifest_for_current(&manifest)?;
    let binary = layout.versions_dir.join(tag).join(exe_name());
    if !binary.is_file() {
        bail!(
            "installed version {tag} is missing binary {}",
            binary.display()
        );
    }
    verify_installed_bundle(&layout.versions_dir.join(tag), &manifest)?;
    let previous_tag = read_tag_file(&layout.current_path)?;
    if let Some(previous) = previous_tag.as_deref().filter(|p| *p != tag) {
        atomic_write(&layout.previous_path, previous)?;
    }
    atomic_write(&layout.current_path, tag)?;
    Ok(SwitchResult {
        switched_to: tag.to_string(),
        previous_tag,
        current_binary: binary.to_string_lossy().into_owned(),
    })
}

pub fn read_manifest(layout: &InstallLayout, tag: &str) -> Result<VersionManifest> {
    validate_tag(tag)?;
    let path = layout.versions_dir.join(tag).join("manifest.json");
    let raw = std::fs::read_to_string(&path)
        .with_context(|| format!("reading manifest {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parsing manifest {}", path.display()))
}

pub fn validate_manifest_for_current(manifest: &VersionManifest) -> Result<()> {
    if manifest.protocol_major != crate::daemon_ipc::PROTOCOL_MAJOR {
        bail!(
            "version {} uses protocol major {}, current binary requires {}",
            manifest.tag,
            manifest.protocol_major,
            crate::daemon_ipc::PROTOCOL_MAJOR
        );
    }
    if !(manifest.schema_min..=manifest.schema_max).contains(&SUPPORTED_SCHEMA_MAX) {
        bail!(
            "version {} supports schema {}..{}, but this binary requires schema {}",
            manifest.tag,
            manifest.schema_min,
            manifest.schema_max,
            SUPPORTED_SCHEMA_MAX
        );
    }
    Ok(())
}

pub fn gc(layout: &InstallLayout, dry_run: bool, force: bool) -> Result<GcReport> {
    gc_with_bundle_removal(layout, dry_run, force, None)
}

pub(crate) fn gc_with_bundle_removal(
    layout: &InstallLayout,
    dry_run: bool,
    force: bool,
    remove_bundle: Option<&str>,
) -> Result<GcReport> {
    if let Some(tag) = remove_bundle {
        validate_tag(tag)?;
        if !layout.versions_dir.join(tag).is_dir() {
            bail!("bundled version {tag} is not installed");
        }
    }
    let current = read_tag_file(&layout.current_path)?;
    let previous = read_tag_file(&layout.previous_path)?;
    let active = std::env::current_exe()
        .ok()
        .and_then(|p| active_tag_from_exe(&p));
    let protected: BTreeSet<String> = [current.clone(), previous.clone(), active.clone()]
        .into_iter()
        .flatten()
        .collect();
    if remove_bundle.is_some_and(|tag| protected.contains(tag)) {
        bail!("cannot remove a current, previous, or active version");
    }
    let mut entries = Vec::new();
    if !layout.versions_dir.exists() {
        return Ok(GcReport {
            root: layout.root.to_string_lossy().into_owned(),
            dry_run,
            force,
            entries,
        });
    }
    for entry in std::fs::read_dir(&layout.versions_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let tag = entry.file_name().to_string_lossy().into_owned();
        let path = entry.path();
        if protected.contains(&tag) {
            entries.push(GcEntry {
                tag,
                path: path.to_string_lossy().into_owned(),
                action: "keep",
                reason: "current, previous, or active process version".to_string(),
            });
            continue;
        }
        let retention = match read_manifest(layout, &tag) {
            Ok(manifest) if manifest.bundle.is_some() => {
                Some("bundled Watcher may be pinned or running")
            }
            Ok(_) if path.join(bundle::WATCHER_DIRECTORY).try_exists()? => {
                Some("unpublished Watcher directory retained after interrupted completion")
            }
            Ok(_) => None,
            Err(error) => {
                entries.push(GcEntry {
                    tag,
                    path: path.to_string_lossy().into_owned(),
                    action: "keep",
                    reason: format!("cannot establish bundle retention: {error}"),
                });
                continue;
            }
        };
        if let Some(reason) = retention {
            if remove_bundle != Some(tag.as_str()) {
                entries.push(GcEntry {
                    tag,
                    path: path.to_string_lossy().into_owned(),
                    action: "keep",
                    reason: format!(
                        "{reason}; explicit --remove-bundle <tag> required after unpinning"
                    ),
                });
                continue;
            }
        } else if remove_bundle == Some(tag.as_str()) {
            bail!("version {tag} has no bundled Watcher; use ordinary gc");
        }
        if remove_bundle.is_some_and(|selected| selected != tag) {
            entries.push(GcEntry {
                tag,
                path: path.to_string_lossy().into_owned(),
                action: "keep",
                reason: "not the explicitly named bundle".to_string(),
            });
            continue;
        }
        if dry_run {
            entries.push(GcEntry {
                tag,
                path: path.to_string_lossy().into_owned(),
                action: "would_remove",
                reason: "stale installed version".to_string(),
            });
            continue;
        }
        match remove_version_dir(&path, force) {
            Ok(()) => entries.push(GcEntry {
                tag,
                path: path.to_string_lossy().into_owned(),
                action: "removed",
                reason: "stale installed version".to_string(),
            }),
            Err(e) => entries.push(GcEntry {
                tag,
                path: path.to_string_lossy().into_owned(),
                action: "keep",
                reason: format!("remove failed, treating as possibly in use: {e}"),
            }),
        }
    }
    Ok(GcReport {
        root: layout.root.to_string_lossy().into_owned(),
        dry_run,
        force,
        entries,
    })
}

pub fn active_tag_from_exe(exe: &Path) -> Option<String> {
    let tag_dir = exe.parent()?;
    let versions = tag_dir.parent()?;
    (versions.file_name().and_then(|n| n.to_str()) == Some("versions"))
        .then(|| tag_dir.file_name()?.to_str().map(str::to_string))
        .flatten()
}

pub fn current_binary(layout: &InstallLayout) -> Result<Option<PathBuf>> {
    let Some(tag) = read_tag_file(&layout.current_path)? else {
        return Ok(None);
    };
    validate_tag(&tag)?;
    Ok(Some(layout.versions_dir.join(tag).join(exe_name())))
}

fn current_manifest(
    tag: &str,
    binary: &Path,
    source: &str,
    previous_tag: Option<String>,
    source_metadata: Option<SourceMetadata>,
) -> VersionManifest {
    let source_metadata = source_metadata.unwrap_or_else(current_source_metadata);
    VersionManifest {
        tag: tag.to_string(),
        package_version: source_metadata.package_version,
        build_id: source_metadata.build_id,
        binary: binary.to_string_lossy().into_owned(),
        installed_at_ms: crate::model::now_ms(),
        source: source.to_string(),
        schema_min: source_metadata.schema_min,
        schema_max: source_metadata.schema_max,
        protocol_major: source_metadata.protocol_major,
        protocol_minor: source_metadata.protocol_minor,
        required_capabilities: source_metadata.required_capabilities,
        application_bootstrap_admission_version: source_metadata
            .application_bootstrap_admission_version,
        copilot_bridge_protocol: source_metadata.copilot_bridge_protocol,
        min_compatible_plugin_version: source_metadata.min_compatible_plugin_version,
        previous_tag,
        bundle: source_metadata.bundle,
    }
}

fn current_source_metadata() -> SourceMetadata {
    SourceMetadata {
        package_version: env!("CARGO_PKG_VERSION").to_string(),
        build_id: BUILD_ID.to_string(),
        schema_min: SUPPORTED_SCHEMA_MIN,
        schema_max: SUPPORTED_SCHEMA_MAX,
        protocol_major: crate::daemon_ipc::PROTOCOL_MAJOR,
        protocol_minor: crate::daemon_ipc::PROTOCOL_MINOR,
        required_capabilities: crate::daemon_ipc::REQUIRED_CAPABILITIES
            .iter()
            .map(|cap| (*cap).to_string())
            .collect(),
        application_bootstrap_admission_version: APPLICATION_BOOTSTRAP_ADMISSION_VERSION,
        copilot_bridge_protocol: crate::commands::copilot::COPILOT_BRIDGE_PROTOCOL,
        min_compatible_plugin_version: crate::commands::copilot::MIN_COMPATIBLE_PLUGIN_VERSION
            .to_string(),
        bundle: None,
    }
}

fn unknown_build_id() -> String {
    UNKNOWN_BUILD_ID.to_string()
}

fn remove_version_dir(path: &Path, force: bool) -> Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(first) if force => {
            make_tree_writable(path).ok();
            std::fs::remove_dir_all(path).with_context(|| {
                format!(
                    "forced removal failed after clearing read-only bits; original error: {first}"
                )
            })
        }

        Err(e) => Err(e.into()),
    }
}

pub(crate) fn remove_rejected_candidate(layout: &InstallLayout, tag: &str) -> Result<()> {
    remove_version_dir(&layout.versions_dir.join(tag), false)
}

fn make_tree_writable(path: &Path) -> Result<()> {
    if path.is_dir() {
        for entry in std::fs::read_dir(path)? {
            make_tree_writable(&entry?.path())?;
        }
    }
    let mut perms = std::fs::metadata(path)?.permissions();
    if perms.readonly() {
        #[cfg(unix)]
        perms.set_mode(perms.mode() | 0o200);
        #[cfg(not(unix))]
        #[allow(clippy::permissions_set_readonly_false)]
        perms.set_readonly(false);
        std::fs::set_permissions(path, perms)?;
    }
    Ok(())
}

fn read_tag_file(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(raw) => {
            let tag = raw.trim();
            Ok((!tag.is_empty()).then(|| tag.to_string()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn atomic_write(path: &Path, value: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }
    let tmp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&tmp, value)?;
    ensure_private_file(&tmp, false)?;
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            std::fs::remove_file(path)?;
            std::fs::rename(&tmp, path)?;
            Ok(())
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e.into())
        }
    }
}

fn copy_if_different(source: &Path, dest: &Path) -> Result<()> {
    if let Some(parent) = dest.parent() {
        ensure_private_dir(parent)?;
    }
    if std::fs::canonicalize(source).ok() == std::fs::canonicalize(dest).ok() {
        ensure_private_file(dest, true)?;
        return Ok(());
    }
    std::fs::copy(source, dest)?;
    ensure_private_file(dest, true)?;
    Ok(())
}

fn ensure_private_dir(path: &Path) -> Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn ensure_private_file(path: &Path, executable: bool) -> Result<()> {
    #[cfg(unix)]
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(if executable { 0o700 } else { 0o600 }),
    )?;
    #[cfg(not(unix))]
    let _ = path;
    #[cfg(not(unix))]
    let _ = executable;
    Ok(())
}

fn validate_tag(tag: &str) -> Result<()> {
    if tag.trim().is_empty()
        || tag.contains(['/', '\\'])
        || tag == "."
        || tag == ".."
        || tag.contains("..")
    {
        bail!("invalid version tag {tag:?}");
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT: AtomicUsize = AtomicUsize::new(1);

    fn temp_root(name: &str) -> PathBuf {
        let id = NEXT.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!(
            "telex-install-test-{}-{name}-{id}",
            std::process::id()
        ))
    }

    fn source_binary(root: &Path, name: &str) -> PathBuf {
        let path = root.join(name).join(exe_name());
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, b"fake-telex").unwrap();
        path
    }

    pub(crate) fn bundled_source(root: &Path) -> (PathBuf, SourceMetadata) {
        let source = source_binary(root, "bundle");
        let directory = source.parent().unwrap();
        let members = bundle::member_names()
            .into_iter()
            .map(|name| {
                let path = directory.join(name);
                if name != exe_name() {
                    fs::write(&path, format!("same-build {name}")).unwrap();
                }
                ensure_private_file(&path, true).unwrap();
                bundle::BundleMember {
                    name: name.into(),
                    sha256: bundle::file_sha256(&path).unwrap(),
                    build_id: BUILD_ID.into(),
                }
            })
            .collect();
        let bundle = BundleManifest {
            schema_version: 1,
            build_id: BUILD_ID.into(),
            members,
        };
        fs::write(
            directory.join(bundle::MANIFEST_NAME),
            serde_json::to_vec(&bundle).unwrap(),
        )
        .unwrap();
        let mut metadata = current_source_metadata();
        metadata.bundle = Some(bundle);
        (source, metadata)
    }

    #[test]
    fn managed_publication_never_strands_an_unreceipted_tag() {
        const CUT: &str = "TELEX_TEST_CUT_BEFORE_PUBLISH";
        let child = std::env::var_os(CUT);
        let root = child
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| temp_root("receipt"));
        let layout = layout_for_root(&root);
        let (source, metadata) = bundled_source(&root);
        let target = layout.versions_dir.join("candidate");
        let stage = |fail: bool| {
            install_binary_without_launcher(
                &layout,
                "candidate",
                &source,
                "test",
                Some(metadata.clone()),
                |directory, manifest| {
                    assert!(!target.exists());
                    assert_eq!(manifest.tag, "candidate");
                    verify_installed_bundle(directory, manifest)?;
                    assert!(directory.join("manifest.json").is_file());
                    if child.is_some() {
                        // Terminate without unwinding, before the receipt is written.
                        std::process::exit(73);
                    }
                    if fail {
                        bail!("receipt write refused");
                    }
                    fs::write(directory.join("managed-release.json"), b"fixture")?;
                    Ok(())
                },
            )
        };
        if child.is_some() {
            stage(false).unwrap();
            panic!("fault not reached");
        }
        install_binary(&layout, "original", &source, "test", true, None).unwrap();
        assert!(stage(true)
            .unwrap_err()
            .to_string()
            .contains("receipt write refused"));
        assert!(!target.exists());
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "install::tests::managed_publication_never_strands_an_unreceipted_tag",
            ])
            .env(CUT, &root)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        assert!(!target.exists());
        stage(false).unwrap();
        assert_eq!(
            fs::read(target.join("managed-release.json")).unwrap(),
            b"fixture"
        );
        assert!(stage(false).is_err());
        assert_eq!(
            read_tag_file(&layout.current_path).unwrap().as_deref(),
            Some("original")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn bundle_install_rollback_completion_and_retention() {
        let root = temp_root("bundled");
        let layout = layout_for_root(&root);
        let (source, metadata) = bundled_source(&root);
        install_binary(&layout, "legacy", &source, "test", true, None).unwrap();
        assert!(read_manifest(&layout, "legacy").unwrap().bundle.is_none());
        let telex = layout.versions_dir.join("legacy").join(exe_name());
        let before = [
            telex.clone(),
            layout.current_path.clone(),
            layout.bin_dir.join(exe_name()),
        ]
        .map(|path| (path.clone(), fs::read(path).unwrap()));
        assert!(complete_bundle(&layout, "legacy", &source, &metadata).unwrap());
        for (path, bytes) in before {
            assert_eq!(fs::read(path).unwrap(), bytes);
        }
        assert!(!layout.previous_path.exists());
        let manifest_path = layout.versions_dir.join("legacy").join("manifest.json");
        let completed = fs::read(&manifest_path).unwrap();
        assert!(!complete_bundle(&layout, "legacy", &source, &metadata).unwrap());
        assert_eq!(fs::read(&manifest_path).unwrap(), completed);

        // A crash after directory publication is recoverable without replacing members.
        let watcher = layout
            .versions_dir
            .join("legacy")
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name());
        let modified = fs::metadata(&watcher).unwrap().modified().unwrap();
        let mut manifest = read_manifest(&layout, "legacy").unwrap();
        manifest.bundle = None;
        fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            let original = fs::read(&manifest_path).unwrap();
            let held = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(&manifest_path)
                .unwrap();
            assert!(complete_bundle(&layout, "legacy", &source, &metadata).is_err());
            assert_eq!(fs::read(&manifest_path).unwrap(), original);
            assert!(watcher.is_file());
            drop(held);
        }
        assert!(complete_bundle(&layout, "legacy", &source, &metadata).unwrap());
        assert_eq!(
            fs::metadata(&watcher).unwrap().modified().unwrap(),
            modified
        );

        install_binary(
            &layout,
            "next",
            &source,
            "test",
            true,
            Some(metadata.clone()),
        )
        .unwrap();
        switch_to(&layout, "legacy").unwrap();
        assert!(watcher.is_file());
        install_binary(&layout, "third", &source, "test", true, None).unwrap();
        install_binary(&layout, "fourth", &source, "test", true, None).unwrap();
        let report = gc(&layout, false, true).unwrap();
        assert!(report.entries.iter().any(|entry| entry.tag == "legacy"
            && entry.action == "keep"
            && entry.reason.contains("pinned")));
        assert!(gc_with_bundle_removal(&layout, false, true, Some("fourth")).is_err());
        gc_with_bundle_removal(&layout, false, true, Some("legacy")).unwrap();
        assert!(!watcher.exists());
        assert!(layout.versions_dir.join("next").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn damaged_selected_bundle_preserves_version_metadata_and_strict_selection() {
        for name in bundle::member_names().into_iter().skip(1) {
            for missing in [false, true] {
                let root = temp_root("damaged-selected");
                let layout = layout_for_root(&root);
                let (source, metadata) = bundled_source(&root);
                install_binary(&layout, "previous", &source, "test", true, None).unwrap();
                install_binary(&layout, "broken", &source, "test", true, Some(metadata)).unwrap();
                let member = layout
                    .versions_dir
                    .join("broken")
                    .join("watcher")
                    .join(name);
                if missing {
                    fs::remove_file(member).unwrap();
                } else {
                    fs::write(member, b"damaged").unwrap();
                }
                let info = version_info(Some(root.clone())).unwrap().install;
                assert_eq!(info.current_tag.as_deref(), Some("broken"));
                assert_eq!(info.previous_tag.as_deref(), Some("previous"));
                assert!(info.current_watcher.is_none());
                assert!(info.bundle_verification_error.unwrap().contains(name));
                assert!(switch_to(&layout, "broken").is_err());
                switch_to(&layout, "previous").unwrap();
                fs::remove_dir_all(root).unwrap();
            }
        }
    }

    #[test]
    fn interrupted_completion_refuses_changed_members_without_replacing_them() {
        let root = temp_root("interrupted-mismatch");
        let layout = layout_for_root(&root);
        let (source, metadata) = bundled_source(&root);
        install_binary(&layout, "legacy", &source, "test", true, None).unwrap();
        let directory = layout.versions_dir.join("legacy");
        let watcher = directory.join(bundle::WATCHER_DIRECTORY);
        stage_companions(
            source.parent().unwrap(),
            &watcher,
            metadata.bundle.as_ref().unwrap(),
        )
        .unwrap();
        let original_manifest = fs::read(directory.join("manifest.json")).unwrap();
        let member = watcher.join(bundle::watcher_name());
        fs::write(&member, b"different member").unwrap();
        assert!(complete_bundle(&layout, "legacy", &source, &metadata).is_err());
        assert_eq!(fs::read(&member).unwrap(), b"different member");
        assert_eq!(
            fs::read(directory.join("manifest.json")).unwrap(),
            original_manifest
        );
        #[cfg(unix)]
        {
            fs::remove_dir_all(&watcher).unwrap();
            std::os::unix::fs::symlink(source.parent().unwrap(), &watcher).unwrap();
            assert!(complete_bundle(&layout, "legacy", &source, &metadata).is_err());
            assert_eq!(
                fs::read(directory.join("manifest.json")).unwrap(),
                original_manifest
            );
            fs::remove_file(&watcher).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incomplete_corrupt_or_mixed_bundle_never_replaces_selected_installation() {
        for failure in ["missing", "corrupt", "mixed", "duplicate", "telex-mismatch"] {
            let root = temp_root(failure);
            let layout = layout_for_root(&root);
            let (source, mut metadata) = bundled_source(&root);
            install_binary(&layout, "legacy", &source, "test", true, None).unwrap();
            let old_manifest =
                fs::read(layout.versions_dir.join("legacy").join("manifest.json")).unwrap();
            let bundle = metadata.bundle.as_mut().unwrap();
            let companion = source.parent().unwrap().join(bundle::watcher_name());
            match failure {
                "missing" => fs::remove_file(companion).unwrap(),
                "corrupt" => fs::write(companion, b"corrupt").unwrap(),
                "mixed" => bundle.members[1].build_id = "other-build".into(),
                "duplicate" => bundle.members.push(bundle.members[0].clone()),
                "telex-mismatch" => {
                    fs::write(
                        layout.versions_dir.join("legacy").join(exe_name()),
                        b"other",
                    )
                    .unwrap();
                }
                _ => unreachable!(),
            }
            if failure == "telex-mismatch" {
                assert!(complete_bundle(&layout, "legacy", &source, &metadata).is_err());
            } else {
                assert!(install_binary_without_launcher(
                    &layout,
                    "bad",
                    &source,
                    "test",
                    Some(metadata.clone()),
                    |_, _| Ok(())
                )
                .is_err());
                assert!(complete_bundle(&layout, "legacy", &source, &metadata).is_err());
            }
            assert_eq!(
                fs::read_to_string(&layout.current_path).unwrap().trim(),
                "legacy"
            );
            assert_eq!(
                fs::read(layout.versions_dir.join("legacy").join("manifest.json")).unwrap(),
                old_manifest
            );
            assert!(!layout.versions_dir.join("bad").exists());
            assert!(!layout
                .versions_dir
                .join("legacy")
                .join(bundle::WATCHER_DIRECTORY)
                .exists());
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn install_switch_and_gc_preserve_current_and_previous() {
        let root = temp_root("switch-gc");
        let layout = layout_for_root(&root);
        let src1 = source_binary(&root, "src1");
        let src2 = source_binary(&root, "src2");

        install_binary(&layout, "v1", &src1, "test", true, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&layout.current_path)
                .unwrap()
                .trim(),
            "v1"
        );
        install_binary(&layout, "v2", &src2, "test", true, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&layout.current_path)
                .unwrap()
                .trim(),
            "v2"
        );
        assert_eq!(
            std::fs::read_to_string(&layout.previous_path)
                .unwrap()
                .trim(),
            "v1"
        );

        let report = gc(&layout, true, false).unwrap();
        let kept = report
            .entries
            .iter()
            .filter(|e| e.action == "keep")
            .map(|e| e.tag.as_str())
            .collect::<BTreeSet<_>>();
        assert!(kept.contains("v1"));
        assert!(kept.contains("v2"));

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn manifest_persists_build_id_and_maps_legacy_missing_value_to_unknown() {
        let root = temp_root("manifest-build-id");
        let layout = layout_for_root(&root);
        let src = source_binary(&root, "src");
        install_binary(&layout, "v1", &src, "test", false, None).unwrap();

        let manifest_path = layout.versions_dir.join("v1").join("manifest.json");
        let manifest = read_manifest(&layout, "v1").unwrap();
        assert_eq!(manifest.build_id, BUILD_ID);
        assert!(!manifest.build_id.is_empty());

        let candidate = source_binary(&root, "candidate");
        let candidate_metadata = SourceMetadata {
            package_version: "9.9.9".to_string(),
            build_id: "candidate-build".to_string(),
            schema_min: SUPPORTED_SCHEMA_MIN,
            schema_max: SUPPORTED_SCHEMA_MAX,
            protocol_major: crate::daemon_ipc::PROTOCOL_MAJOR,
            protocol_minor: crate::daemon_ipc::PROTOCOL_MINOR,
            required_capabilities: Vec::new(),
            application_bootstrap_admission_version: APPLICATION_BOOTSTRAP_ADMISSION_VERSION,
            copilot_bridge_protocol: crate::commands::copilot::COPILOT_BRIDGE_PROTOCOL,
            min_compatible_plugin_version: crate::commands::copilot::MIN_COMPATIBLE_PLUGIN_VERSION
                .to_string(),
            bundle: None,
        };
        install_binary(
            &layout,
            "v2",
            &candidate,
            "candidate",
            false,
            Some(candidate_metadata),
        )
        .unwrap();
        assert_eq!(
            read_manifest(&layout, "v2").unwrap().build_id,
            "candidate-build"
        );

        let mut value: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        value.as_object_mut().unwrap().remove("build_id");
        atomic_write(
            &manifest_path,
            &serde_json::to_string_pretty(&value).unwrap(),
        )
        .unwrap();

        // Legacy writers omit build_id. Reading that manifest as unknown is the
        // intentional cross-version contract; do not infer identity from the path.
        let legacy = read_manifest(&layout, "v1").unwrap();
        assert_eq!(legacy.build_id, UNKNOWN_BUILD_ID);

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn switch_rejects_manifest_with_wrong_protocol_major() {
        let root = temp_root("bad-protocol");
        let layout = layout_for_root(&root);
        let src = source_binary(&root, "src");
        install_binary(&layout, "v1", &src, "test", false, None).unwrap();
        let manifest_path = layout.versions_dir.join("v1").join("manifest.json");
        let mut manifest = read_manifest(&layout, "v1").unwrap();
        manifest.protocol_major = manifest.protocol_major.saturating_add(1);
        atomic_write(
            &manifest_path,
            &serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let err = switch_to(&layout, "v1").unwrap_err();
        assert!(err.to_string().contains("protocol major"));

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn switch_rejects_manifest_with_unsupported_schema_range() {
        let root = temp_root("bad-schema");
        let layout = layout_for_root(&root);
        let src = source_binary(&root, "src");
        install_binary(&layout, "v1", &src, "test", false, None).unwrap();
        let manifest_path = layout.versions_dir.join("v1").join("manifest.json");
        let mut manifest = read_manifest(&layout, "v1").unwrap();
        manifest.schema_min = SUPPORTED_SCHEMA_MAX + 1;
        manifest.schema_max = SUPPORTED_SCHEMA_MAX + 2;
        atomic_write(
            &manifest_path,
            &serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();

        let err = switch_to(&layout, "v1").unwrap_err();
        assert!(err.to_string().contains("requires schema"));

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn current_binary_rejects_path_traversal_tag() {
        let root = temp_root("bad-current-tag");
        let layout = layout_for_root(&root);
        atomic_write(&layout.current_path, "..\\evil").unwrap();

        let err = current_binary(&layout).unwrap_err();
        assert!(err.to_string().contains("invalid version tag"));

        std::fs::remove_dir_all(root).ok();
    }

    #[test]
    fn gc_removes_unprotected_stale_version() {
        let root = temp_root("gc-remove");
        let layout = layout_for_root(&root);
        let src = source_binary(&root, "src");
        install_binary(&layout, "v1", &src, "test", true, None).unwrap();
        install_binary(&layout, "v2", &src, "test", true, None).unwrap();
        install_binary(&layout, "v3", &src, "test", false, None).unwrap();

        let report = gc(&layout, false, false).unwrap();
        let removed = report
            .entries
            .iter()
            .find(|entry| entry.tag == "v3")
            .expect("v3 entry");
        assert_eq!(removed.action, "removed");
        assert!(!layout.versions_dir.join("v3").exists());
        assert!(layout.versions_dir.join("v1").exists());
        assert!(layout.versions_dir.join("v2").exists());

        std::fs::remove_dir_all(root).ok();
    }
}
