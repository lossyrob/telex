//! Local installation authority. Reading a record never executes its tool,
//! opens the registry, resolves credentials, or creates selector state.

use crate::{bundle, config, daemon, daemon_bootstrap as bootstrap, platform_fs, profiles};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// A handoff command is valid for one observed owner and registry revision.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandoffTarget {
    pub installation: String,
    pub registry_id: String,
    pub runtime_id: String,
    pub registry_revision: u64,
    pub build_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandoffCapabilities {
    pub version: u32,
    pub build_id: String,
    pub protocol: u16,
    pub registration_schema: u32,
    pub registry_schema: u32,
    pub sqlite: bool,
    pub postgres: bool,
    pub entra: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RegistrySummary {
    pub registry_id: String,
    pub registry_revision: u64,
    pub active: usize,
    pub paused: usize,
    pub pending: usize,
    pub in_flight: usize,
    pub profiles: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_shared_observations: bool,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HandoffState {
    pub installation: String,
    pub runtime_id: Option<String>,
    pub summary: RegistrySummary,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Record {
    schema_version: u32,
    config_root: PathBuf,
    telex_executable: PathBuf,
    pub watcher_executable: PathBuf,
    pub watcher_registry: PathBuf,
    pub install_root: PathBuf,
    pub backend_profile: String,
    pub sender: String,
    pub poll_interval_seconds: u32,
    pub environment_names: Vec<String>,
    pub(crate) telex_build_id: String,
    watcher_sha256: String,
    verification_tool_sha256: String,
    process_guard_sha256: Option<String>,
    pub managed: Option<ManagedRegistry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ManagedRegistry {
    pub registry_id: String,
    pub file_identity: String,
    config_path: PathBuf,
    run_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin_watcher: Option<bool>,
}

impl ManagedRegistry {
    pub fn new(registry_id: String, file_identity: String) -> Result<Self> {
        let config_path = profiles::config_path()?;
        let run_dir = daemon::resolved_runtime_dir()?;
        ensure!(
            config_path.is_absolute() && run_dir.is_absolute(),
            "absolute launch paths required"
        );
        Ok(Self {
            registry_id,
            file_identity,
            config_path,
            run_dir,
            pin_watcher: None,
        })
    }
}

pub struct Installation {
    pub path: PathBuf,
    pub record: Record,
    pub fingerprint: String,
}

#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn lock_registry(file: &std::fs::File, exclusive: bool) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    // Darwin's whole-file flock conflicts with SQLite's POSIX locks. An OFD
    // byte outside SQLite's range retains last-close lifetime and exclusion
    // across separate opens, even in this process, without extending the file.
    let lock = libc::flock {
        l_start: i64::MAX - 1,
        l_len: 1,
        l_pid: 0,
        l_type: if exclusive {
            libc::F_WRLCK
        } else {
            libc::F_RDLCK
        },
        l_whence: libc::SEEK_SET as libc::c_short,
    };
    let result = unsafe {
        libc::fcntl(
            file.as_raw_fd(),
            libc::F_OFD_SETLK,
            &lock as *const libc::flock,
        )
    };
    if result == -1 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn registry_file_identity(file: &std::fs::File) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(std::io::ErrorKind::InvalidInput.into());
    }
    Ok(format!("unix:{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
#[doc(hidden)]
pub fn registry_file_identity(file: &std::fs::File) -> std::io::Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, FILE_ID_INFO,
    };
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "registry is not a regular file",
        ));
    }
    // SAFETY: the live file handle and output buffer match FileIdInfo.
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle() as isize,
            FileIdInfo,
            (&mut info as *mut FILE_ID_INFO).cast(),
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let id: String = info
        .FileId
        .Identifier
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    Ok(format!("windows:{}:{id}", info.VolumeSerialNumber))
}

fn trusted_file(path: &Path) -> Result<()> {
    ensure!(path.is_absolute(), "absolute installation path required");
    bootstrap::validate_exact_executable_authority(path)
        .map_err(|_| anyhow::anyhow!("unsafe installation authority"))
}

fn verify_program(path: &Path, digest: &str) -> Result<()> {
    trusted_file(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        ensure!(
            path.metadata()?.permissions().mode() & 0o100 != 0,
            "program is not executable"
        );
    }
    ensure!(
        bundle::file_sha256(path)? == digest,
        "pinned program changed"
    );
    Ok(())
}

impl Record {
    pub(crate) fn for_bundle(&self, tag: &str) -> Result<Self> {
        let layout = crate::install::layout_for_root(&self.install_root);
        let manifest = crate::install::read_manifest(&layout, tag)?;
        ensure!(manifest.tag == tag, "bundle tag mismatch");
        let bundle = manifest
            .bundle
            .context("a complete Watcher bundle is required")?;
        let directory = layout.versions_dir.join(tag);
        bundle.verify(&directory, &manifest.build_id, true)?;
        let digest = |name: &str| {
            bundle
                .members
                .iter()
                .find(|m| m.name == name)
                .map(|m| m.sha256.clone())
                .context("missing bundle member")
        };
        let mut record = self.clone();
        record.telex_build_id = manifest.build_id;
        record.telex_executable = directory.join(crate::install::exe_name());
        record.watcher_executable = directory
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name());
        record.watcher_sha256 = digest(bundle::watcher_name())?;
        #[cfg(unix)]
        {
            record.process_guard_sha256 = Some(digest("watcher_process_guard")?);
        }
        Ok(record)
    }

    pub(crate) fn follows_bundle(&self, current: &str) -> Result<bool> {
        if self
            .managed
            .as_ref()
            .is_none_or(|managed| managed.pin_watcher == Some(true))
        {
            return Ok(false);
        }
        let expected = crate::install::layout_for_root(&self.install_root)
            .versions_dir
            .join(current)
            .join(bundle::WATCHER_DIRECTORY)
            .join(bundle::watcher_name());
        if !bootstrap::same_path(&self.watcher_executable, &expected) {
            return Ok(false);
        }
        let installed = self.for_bundle(current)?;
        Ok(self.telex_build_id == installed.telex_build_id
            && self.watcher_sha256 == installed.watcher_sha256
            && self.process_guard_sha256 == installed.process_guard_sha256)
    }

    pub(crate) fn check_selection(&self) -> Result<()> {
        let selected = bootstrap::resolve_installed_current(&self.install_root)
            .map_err(|_| anyhow::anyhow!("cannot verify current Telex selection"))?;
        ensure!(
            bootstrap::same_path(&selected.target_exe, &self.telex_executable)
                && selected.build_id == self.telex_build_id,
            "Telex selection changed"
        );
        Ok(())
    }
}

impl Installation {
    pub(crate) fn record_at(path: &Path) -> Result<(Record, String)> {
        trusted_file(path)?;
        let bytes = platform_fs::read_owner_only_file(path, 65536)?;
        let record: Record = serde_json::from_slice(&bytes).context("invalid Watcher record")?;
        ensure!(
            matches!(
                (record.schema_version, &record.managed),
                (1, None) | (2, Some(_))
            ),
            "unsupported Watcher record"
        );
        Ok((record, platform_fs::sha256_hex(&bytes)))
    }

    pub fn path(path: Option<&Path>) -> Result<PathBuf> {
        Ok(match path {
            Some(path) => path.to_path_buf(),
            None => config::telex_home()?
                .join("watcher")
                .join("installation.json"),
        })
    }

    pub fn read(path: Option<&Path>) -> Result<Self> {
        let installation = Self::for_inspection(path)?;
        installation.record.check_selection()?;
        if installation.record.managed.is_some() {
            trusted_file(&installation.record.watcher_registry)?;
        }
        Ok(installation)
    }

    /// Still verify the exact program and tool. Selector drift and a missing
    /// registry are observations, not reasons to suppress read-only evidence.
    pub fn for_inspection(path: Option<&Path>) -> Result<Self> {
        let path = Self::path(path)?;
        let (record, fingerprint) = Self::record_and_tool(&path)?;
        verify_program(&record.watcher_executable, &record.watcher_sha256)?;
        Self::validate_record(path, record, fingerprint)
    }

    pub(crate) fn record_and_tool(path: &Path) -> Result<(Record, String)> {
        let (record, fingerprint) = Self::record_at(path)?;
        Self::verify_tool(path, &record)?;
        Ok((record, fingerprint))
    }

    fn verify_tool(path: &Path, record: &Record) -> Result<()> {
        let home = config::telex_home()?;
        ensure!(
            home.is_absolute() && bootstrap::same_path(&home, &record.config_root),
            "wrong config root"
        );
        ensure!(
            record.watcher_registry.is_absolute() && record.install_root.is_absolute(),
            "absolute installation paths required"
        );
        let tool = path.with_file_name("installation.ps1");
        trusted_file(&tool)?;
        let script = platform_fs::read_owner_only_file(&tool, 1024 * 1024)?;
        ensure!(
            platform_fs::sha256_hex(&script) == record.verification_tool_sha256,
            "installation tool changed"
        );
        Ok(())
    }

    /// Identify the first unverified component without running a helper or
    /// following a path from a record that no longer matches enrollment.
    #[cfg(any(windows, target_os = "macos"))]
    pub(crate) fn enrolled(path: &Path, expected: &str) -> std::result::Result<Self, &'static str> {
        let (record, fingerprint) = Self::record_at(path).map_err(|_| "record")?;
        if fingerprint != expected {
            return Err("record");
        }
        Self::verify_tool(path, &record).map_err(|_| "verification_tool")?;
        let installation =
            Self::validate_record(path.to_owned(), record, fingerprint).map_err(|_| "record")?;
        let record = &installation.record;
        let binding = record.managed.as_ref().ok_or("record")?;
        record.check_selection().map_err(|_| "selection")?;
        verify_program(&record.watcher_executable, &record.watcher_sha256)
            .map_err(|_| "program")?;
        trusted_file(&record.watcher_registry).map_err(|_| "registry")?;
        let registry = std::fs::File::open(&record.watcher_registry).map_err(|_| "registry")?;
        if registry_file_identity(&registry).map_err(|_| "registry")? != binding.file_identity {
            return Err("registry");
        }
        Ok(installation)
    }

    fn validate_record(path: PathBuf, record: Record, fingerprint: String) -> Result<Self> {
        #[cfg(unix)]
        {
            let guard = record
                .watcher_executable
                .with_file_name("watcher_process_guard");
            verify_program(
                &guard,
                record
                    .process_guard_sha256
                    .as_deref()
                    .context("missing process guard pin")?,
            )?;
        }
        #[cfg(windows)]
        ensure!(
            record.process_guard_sha256.is_none(),
            "unexpected process guard"
        );
        if let Some(managed) = &record.managed {
            ensure!(
                bootstrap::same_path(&managed.config_path, &profiles::config_path()?)
                    && bootstrap::same_path(&managed.run_dir, &daemon::resolved_runtime_dir()?),
                "managed launch configuration changed"
            );
        }
        ensure!(
            (1..=86400).contains(&record.poll_interval_seconds)
                && !record.backend_profile.is_empty()
                && !record.sender.is_empty()
                && record
                    .environment_names
                    .iter()
                    .any(|key| key == "TELEX_HOME")
                && record.environment_names.iter().all(|key| {
                    !key.is_empty()
                        && key.bytes().enumerate().all(|(i, b)| {
                            b == b'_' || b.is_ascii_alphabetic() || (i != 0 && b.is_ascii_digit())
                        })
                }),
            "invalid installation settings"
        );
        Ok(Self {
            path,
            record,
            fingerprint,
        })
    }

    /// Keep a selector switch from racing authorization and managed startup.
    pub async fn admit(&self) -> Result<impl Drop> {
        let guard = bootstrap::SelectorAdmission::shared_async(self.record.install_root.clone())
            .await
            .map_err(|_| anyhow::anyhow!("selector admission unavailable"))?;
        self.record.check_selection()?;
        let current = platform_fs::read_owner_only_file(&self.path, 65536)?;
        ensure!(
            platform_fs::sha256_hex(&current) == self.fingerprint,
            "installation changed during admission"
        );
        Ok(guard)
    }

    pub fn preflight(&self) -> Result<()> {
        let record = &self.record;
        for name in &record.environment_names {
            ensure!(
                name == "TELEX_HOME" || std::env::var_os(name).is_some_and(|v| !v.is_empty()),
                "required launch variable unavailable"
            );
        }
        let (_, profile) = profiles::resolve(Some(&record.backend_profile), None)?;
        ensure!(
            match profile.kind.as_str() {
                "sqlite" =>
                    cfg!(feature = "sqlite")
                        && profile
                            .path
                            .as_ref()
                            .is_some_and(|p| Path::new(p).is_absolute()),
                "postgres" =>
                    cfg!(feature = "postgres")
                        && (profile.auth.as_deref() != Some("entra") || cfg!(feature = "entra")),
                _ => false,
            },
            "unsupported backend profile"
        );
        if let Some(name) = profile.password_env {
            ensure!(
                record.environment_names.contains(&name),
                "required profile variable not declared"
            );
        }
        Ok(())
    }
}
