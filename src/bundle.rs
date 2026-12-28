//! Same-build release payloads. Runtime selection remains installation-record owned.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

pub const MANIFEST_NAME: &str = "bundle.json";
pub const WATCHER_DIRECTORY: &str = "watcher";
const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

#[cfg(windows)]
pub(crate) fn verify_signature(path: &Path) -> Result<()> {
    verify_windows_signature(path, 0)
}

#[cfg(windows)]
pub(crate) fn verify_signature_offline(path: &Path) -> Result<()> {
    use windows_sys::Win32::Security::WinTrust::WTD_CACHE_ONLY_URL_RETRIEVAL;
    verify_windows_signature(path, WTD_CACHE_ONLY_URL_RETRIEVAL)
}

#[cfg(windows)]
fn verify_windows_signature(path: &Path, flags: u32) -> Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Security::WinTrust::*;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    // SAFETY: all optional fields are null, the selected union member and
    // UTF-16 path remain live for WinVerifyTrust. No state handle is retained.
    let status = unsafe {
        let mut file = WINTRUST_FILE_INFO {
            cbStruct: std::mem::size_of::<WINTRUST_FILE_INFO>() as u32,
            pcwszFilePath: wide.as_ptr(),
            hFile: 0,
            pgKnownSubject: std::ptr::null_mut(),
        };
        let mut data = WINTRUST_DATA {
            cbStruct: std::mem::size_of::<WINTRUST_DATA>() as u32,
            dwUIChoice: WTD_UI_NONE,
            fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
            dwUnionChoice: WTD_CHOICE_FILE,
            Anonymous: WINTRUST_DATA_0 { pFile: &mut file },
            dwStateAction: WTD_STATEACTION_IGNORE,
            dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT | WTD_DISABLE_MD2_MD4 | flags,
            ..std::mem::zeroed()
        };
        let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        WinVerifyTrust(-1, &mut policy, std::ptr::addr_of_mut!(data).cast())
    };
    anyhow::ensure!(
        status == 0,
        "Windows signature verification failed ({status:#x})"
    );
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleManifest {
    pub schema_version: u32,
    pub build_id: String,
    pub members: Vec<BundleMember>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleMember {
    pub name: String,
    pub sha256: String,
    pub build_id: String,
}

pub fn watcher_name() -> &'static str {
    if cfg!(windows) {
        "telex-watcher.exe"
    } else {
        "telex-watcher"
    }
}

pub fn member_names() -> Vec<&'static str> {
    let mut names = vec![crate::install::exe_name(), watcher_name()];
    if cfg!(unix) {
        names.push("watcher_process_guard");
    }
    names
}

pub fn file_sha256(path: &Path) -> Result<String> {
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("reading bundle member {}", path.display()))?;
    if !metadata.file_type().is_file() || metadata.len() == 0 {
        bail!(
            "bundle member must be a nonempty regular file: {}",
            path.display()
        );
    }
    let mut file = fs::File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        digest.update(&buffer[..count]);
    }
    use std::fmt::Write;
    let mut result = String::with_capacity(64);
    for byte in digest.finalize() {
        write!(&mut result, "{byte:02x}")?;
    }
    Ok(result)
}

impl BundleManifest {
    pub fn read(directory: &Path) -> Result<Self> {
        let path = directory.join(MANIFEST_NAME);
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("complete release bundle requires {}", path.display()))?;
        if !metadata.file_type().is_file() || metadata.len() > MAX_MANIFEST_BYTES {
            bail!("bundle manifest must be a regular file of at most 64 KiB");
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)?
            .take(MAX_MANIFEST_BYTES + 1)
            .read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            bail!("bundle manifest exceeds 64 KiB");
        }
        serde_json::from_slice(&bytes).context("parsing release bundle manifest")
    }

    pub fn validate(&self, expected_build: &str) -> Result<()> {
        if self.schema_version != 1 {
            bail!("unsupported bundle schema version {}", self.schema_version);
        }
        if self.build_id == crate::install::UNKNOWN_BUILD_ID
            || self.build_id.is_empty()
            || self.build_id != expected_build
        {
            bail!("bundle build identity does not match Telex build {expected_build}");
        }
        let expected: BTreeSet<_> = member_names().into_iter().collect();
        let actual: BTreeSet<_> = self
            .members
            .iter()
            .map(|member| member.name.as_str())
            .collect();
        if actual != expected || self.members.len() != expected.len() {
            bail!("bundle must contain exactly one of each same-platform member: {expected:?}");
        }
        for member in &self.members {
            if member.build_id != self.build_id {
                bail!(
                    "bundle member {} has a mismatched build identity",
                    member.name
                );
            }
            if member.sha256.len() != 64
                || !member
                    .sha256
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            {
                bail!("bundle member {} has an invalid SHA-256", member.name);
            }
        }
        Ok(())
    }

    pub fn member_path(directory: &Path, name: &str, installed: bool) -> PathBuf {
        if installed && name != crate::install::exe_name() {
            directory.join(WATCHER_DIRECTORY).join(name)
        } else {
            directory.join(name)
        }
    }

    pub fn verify(&self, directory: &Path, expected_build: &str, installed: bool) -> Result<()> {
        self.validate(expected_build)?;
        for member in &self.members {
            let path = Self::member_path(directory, &member.name, installed);
            crate::platform_fs::contained_under(directory, &path)
                .with_context(|| format!("unsafe bundle member path {}", path.display()))?;
            if file_sha256(&path)? != member.sha256 {
                bail!("bundle member {} has a SHA-256 mismatch", path.display());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if fs::metadata(&path)?.permissions().mode() & 0o111 == 0 {
                    bail!("bundle member is not executable: {}", path.display());
                }
            }
        }
        Ok(())
    }
}
