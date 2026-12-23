//! Managed upgrades authenticate the release before extracting or probing it.
//! The verifier is installed independently of Telex, never taken from PATH.
use crate::{bundle, daemon_bootstrap as bootstrap, install, platform_fs, release};
use anyhow::{ensure, Context, Result};
#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Stdio;
use std::time::Duration;
#[cfg(windows)]
use windows_sys::Win32::Security::WinTrust::*;

const REPO: &str = "lossyrob/telex";
const WORKFLOW: &str = "lossyrob/telex/.github/workflows/release.yml";

pub(super) fn require_official_source(config: &release::FetchConfig) -> Result<()> {
    ensure!(
        config.repo == REPO
            && config.api_base == "https://api.github.com"
            && config.download_base == "https://github.com",
        "managed upgrades require the official release source"
    );
    Ok(())
}

#[cfg(windows)]
fn verifier() -> Result<PathBuf> {
    use windows_sys::Win32::UI::Shell::{FOLDERID_ProgramFiles, SHGetKnownFolderPath};
    let mut raw = std::ptr::null_mut();
    // SAFETY: the successful known-folder call allocates one terminated
    // string with CoTaskMemAlloc. Copy it and free it on either decode result.
    let base = unsafe {
        windows::core::HRESULT(SHGetKnownFolderPath(&FOLDERID_ProgramFiles, 0, 0, &mut raw))
            .ok()?;
        let decoded = windows::core::PWSTR(raw).to_string();
        windows::Win32::System::Com::CoTaskMemFree(Some(raw.cast()));
        PathBuf::from(decoded?)
    };
    let path = base.join("GitHub CLI").join("gh.exe");
    ensure!(
        bootstrap::same_path(
            &path
                .canonicalize()
                .context("install the system GitHub CLI to verify release attestations")?,
            &path
        ),
        "unexpected GitHub CLI installation path"
    );
    Ok(path)
}

#[cfg(windows)]
fn verify_signature(path: &Path) -> Result<()> {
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
            dwProvFlags: WTD_REVOCATION_CHECK_CHAIN_EXCLUDE_ROOT | WTD_DISABLE_MD2_MD4,
            ..std::mem::zeroed()
        };
        let mut policy = WINTRUST_ACTION_GENERIC_VERIFY_V2;
        WinVerifyTrust(-1, &mut policy, std::ptr::addr_of_mut!(data).cast())
    };
    ensure!(
        status == 0,
        "Windows signature verification failed ({status:#x})"
    );
    Ok(())
}

#[cfg(windows)]
async fn attest(gh: &Path, path: &Path, tag: &str) -> Result<()> {
    let mut command = tokio::process::Command::new(gh);
    command
        .env_clear()
        .current_dir(gh.parent().context("verifier directory")?)
        .args(["attestation", "verify"])
        .arg(path)
        .args([
            "--repo",
            REPO,
            "--signer-workflow",
            WORKFLOW,
            "--source-ref",
        ])
        .arg(format!("refs/tags/{tag}"))
        .arg("--deny-self-hosted-runners")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    for name in [
        "SystemRoot",
        "WINDIR",
        "APPDATA",
        "LOCALAPPDATA",
        "USERPROFILE",
        "TEMP",
        "TMP",
        "GH_CONFIG_DIR",
    ] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    let status = tokio::time::timeout(Duration::from_secs(60), command.status())
        .await
        .context("release attestation deadline expired")??;
    ensure!(
        status.success(),
        "release attestation unverified; check GitHub CLI authentication and release provenance"
    );
    Ok(())
}

#[cfg(windows)]
fn zip_manifest(archive: &[u8]) -> Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
    let mut bytes = Vec::new();
    zip.by_name(bundle::MANIFEST_NAME)?
        .take(65537)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "release bundle manifest too large");
    Ok(bytes)
}

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
use macos::{verifier, verify_signature};

pub(super) struct VerifiedArchive {
    tag: String,
    digest: String,
    bundle: bundle::BundleManifest,
}

pub(super) async fn verify_archive(
    directory: &Path,
    archive: &[u8],
    tag: &str,
    asset: &str,
) -> Result<VerifiedArchive> {
    let (target, kind) = release::current_target().context("unknown managed target")?;
    ensure!(
        release::normalize_tag(tag)? == tag && asset == release::asset_name(tag, target, kind),
        "unexpected managed release tag or platform asset"
    );
    let path = directory.join(asset);
    platform_fs::write_owner_only_file_exact(&path, archive)?;
    let _archive = bootstrap::open_managed_witness(&path)?;
    let digest = platform_fs::sha256_hex(archive);
    ensure!(
        bundle::file_sha256(&path)? == digest,
        "archive changed before verification"
    );
    let gh = verifier()?;
    let _verifier_image = bootstrap::open_managed_witness(&gh)?;
    #[cfg(windows)]
    attest(&gh, &path, tag).await?;
    #[cfg(target_os = "macos")]
    macos::attest(&gh, &_verifier_image, &path, tag, asset, &digest)?;
    // Read the approved member digests from the authenticated bytes, not
    // from a second, independently replaceable copy of bundle.json on disk.
    #[cfg(windows)]
    let bytes = zip_manifest(archive)?;
    #[cfg(target_os = "macos")]
    let bytes = release::authenticated_manifest(archive)?;
    let bundle: bundle::BundleManifest = serde_json::from_slice(&bytes)?;
    bundle.validate(&bundle.build_id)?;
    Ok(VerifiedArchive {
        tag: tag.into(),
        digest,
        bundle,
    })
}

pub(super) struct Authenticated {
    archive: VerifiedArchive,
    #[cfg_attr(windows, allow(dead_code))]
    witnesses: Vec<bootstrap::ManagedExecutableWitness>,
}

impl VerifiedArchive {
    pub(super) fn bind(self, directory: &Path) -> Result<Authenticated> {
        self.bundle
            .verify(directory, &self.bundle.build_id, false)?;
        let mut witnesses = Vec::new();
        for name in bundle::member_names() {
            let member = directory.join(name);
            let witness = bootstrap::open_managed_witness(&member)?;
            #[cfg(windows)]
            verify_signature(&member)?;
            #[cfg(target_os = "macos")]
            verify_signature(&member, &witness)?;
            witnesses.push(witness);
        }
        self.bundle
            .verify(directory, &self.bundle.build_id, false)?;
        Ok(Authenticated {
            archive: self,
            witnesses,
        })
    }
}

impl Authenticated {
    pub(super) fn check_source(&self, source: &Path, tag: &str) -> Result<()> {
        ensure!(
            tag == self.archive.tag && source.file_name() == Some(install::exe_name().as_ref()),
            "unexpected managed candidate"
        );
        let directory = source.parent().context("missing staged directory")?;
        self.archive
            .bundle
            .verify(directory, &self.archive.bundle.build_id, false)
    }

    pub(super) fn record(
        &self,
        directory: &Path,
        manifest: &install::VersionManifest,
    ) -> Result<()> {
        let raw = serde_json::to_vec_pretty(manifest)?;
        ensure!(
            manifest.tag == self.archive.tag
                && manifest.bundle.as_ref() == Some(&self.archive.bundle)
                && std::fs::read(directory.join("manifest.json"))? == raw,
            "installed manifest differs from authenticated release"
        );
        self.archive
            .bundle
            .verify(directory, &manifest.build_id, true)?;
        let receipt = serde_json::json!({
            "version":1, "managed_runtime":crate::daemon::managed::CONTRACT_VERSION,
            "journal":crate::daemon::managed::JOURNAL,
            "tag":manifest.tag, "archive_sha256":self.archive.digest,
            "manifest_sha256":platform_fs::sha256_hex(&raw),
        });
        #[cfg(target_os = "macos")]
        let receipt = {
            let mut receipt = receipt;
            receipt["activation"] = serde_json::json!(crate::daemon::managed::ACTIVATION_ID);
            receipt
        };
        platform_fs::write_owner_only_file_exact(
            &directory.join("managed-release.json"),
            &serde_json::to_vec(&receipt)?,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(windows, target_arch = "x86_64"))]
    #[tokio::test]
    #[ignore = "requires a local signed v0.3.2 archive, network and an authenticated system GitHub CLI"]
    async fn managed_release_attestation_and_native_signatures_without_execution() -> Result<()> {
        let archive = std::fs::read(
            std::env::var_os("TELEX_TEST_SIGNED_ARCHIVE")
                .context("provide the official Windows x64 v0.3.2 archive")?,
        )?;
        release::verify_checksum(
            &archive,
            "35b6ac8616f211b03684353303d521311cc41b9ea890270c5c3359ab183bdfac",
        )?;
        let root = std::env::temp_dir().join(format!(
            "telex-attestation-{}-{}",
            std::process::id(),
            crate::model::now_ms()
        ));
        std::fs::create_dir(&root)?;
        let staging = super::super::Staging { path: root };
        let proof = verify_archive(
            &staging.path,
            &archive,
            "v0.3.2",
            "telex-v0.3.2-x86_64-pc-windows-msvc.zip",
        )
        .await?;
        let source =
            release::safe_extract_bundle(release::ArchiveKind::Zip, &archive, &staging.path)?;
        let verified = proof.bind(&staging.path)?;
        verified.check_source(&source, "v0.3.2")?;
        assert!(verified.check_source(&source, "v0.3.3").is_err());
        Ok(())
    }

    #[test]
    fn managed_receipt_is_published_with_the_verified_manifest() -> Result<()> {
        let scratch = std::env::temp_dir().join(format!(
            "telex-receipt-{}-{}",
            std::process::id(),
            crate::model::now_ms()
        ));
        let root = super::super::Staging {
            path: platform_fs::open_or_create_owner_private_dir(&scratch)?,
        };
        let layout = install::layout_for_root(&root.path);
        let (source, metadata) = install::tests::bundled_source(&root.path);
        // Exercise publication only. No fixture image is probed or executed.
        let proof = Authenticated {
            archive: VerifiedArchive {
                tag: "candidate".into(),
                digest: "a".repeat(64),
                bundle: metadata.bundle.clone().unwrap(),
            },
            witnesses: Vec::new(),
        };
        install::install_binary_without_launcher(
            &layout,
            "candidate",
            &source,
            "fixture",
            Some(metadata),
            |dir, manifest| proof.record(dir, manifest),
        )?;
        let directory = layout.versions_dir.join("candidate");
        let raw = platform_fs::read_owner_only_file(&directory.join("managed-release.json"), 4096)?;
        let receipt: serde_json::Value = serde_json::from_slice(&raw)?;
        assert_eq!(
            receipt["manifest_sha256"],
            bundle::file_sha256(&directory.join("manifest.json"))?
        );
        assert_eq!(receipt["archive_sha256"], "a".repeat(64));
        #[cfg(target_os = "macos")]
        assert_eq!(receipt["activation"], crate::daemon::managed::ACTIVATION_ID);
        #[cfg(windows)]
        assert!(receipt.get("activation").is_none());
        assert!(!layout.current_path.exists());
        Ok(())
    }

    #[test]
    fn managed_staging_refuses_mirrors_and_unsigned_images() {
        let config = release::FetchConfig {
            repo: REPO.into(),
            api_base: "https://example.invalid".into(),
            download_base: "https://github.com".into(),
            token: None,
        };
        assert!(require_official_source(&config).is_err());
        #[cfg(windows)]
        assert!(verify_signature(&std::env::current_exe().unwrap()).is_err());
    }
}
