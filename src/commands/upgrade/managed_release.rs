//! Managed upgrades authenticate the release before extracting or probing it.
//! The verifier is installed independently of Telex, never taken from PATH.
use crate::bundle::verify_signature;
use crate::{bundle, daemon_bootstrap as bootstrap, install, platform_fs, release};
use anyhow::{ensure, Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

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

fn matches_published_release(
    release: &release::Release,
    requested: Option<&str>,
    prerelease: bool,
) -> bool {
    !release.draft && release.prerelease == prerelease && requested == Some(&release.tag_name)
}

pub(super) fn require_public_trial(
    release: &release::Release,
    requested: Option<&str>,
) -> Result<()> {
    ensure!(
        matches_published_release(release, requested, true),
        "managed trial requires the exact published prerelease"
    );
    crate::daemon::managed::service::require_trial_tag(&release.tag_name)
}

fn require_public_anchor(release: &release::Release, tag: &str) -> Result<()> {
    if tag == crate::daemon::managed::service::STABLE_ANCHOR {
        ensure!(
            matches_published_release(release, Some(tag), false),
            "service enrollment requires the exact published stable release"
        );
        Ok(())
    } else {
        require_public_trial(release, Some(tag))
    }
}

pub(crate) async fn authenticate_anchor(cache: &Path) -> Result<(String, bundle::BundleManifest)> {
    let executable = std::env::current_exe()?.canonicalize()?;
    let directory = executable.parent().context("missing anchor directory")?;
    ensure!(
        executable.file_name() == Some(install::exe_name().as_ref()),
        "run the extracted release CLI"
    );
    let _image = bootstrap::open_windows_witness(&executable)?;
    verify_signature(&executable)?;
    let config = release::FetchConfig::from_repo(REPO);
    require_official_source(&config)?;
    let tag = concat!("v", env!("CARGO_PKG_VERSION"));
    let published = release::discover_release(&config, Some(tag)).await?;
    require_public_anchor(&published, tag)?;
    let (target, kind) = release::current_target().context("unknown managed target")?;
    let asset = release::select_asset(&published.asset_names(), tag, target, kind)?;
    let bytes = super::download_verified(&config, tag, &asset).await?;
    let staging = super::staging_dir(&install::layout_for_root(cache))?;
    let proof = verify_archive(&staging.path, &bytes, tag, &asset.archive_name)
        .await?
        .bind(directory)?;
    ensure!(
        proof.archive.bundle.build_id == install::BUILD_ID
            && bundle::BundleManifest::read(directory)? == proof.archive.bundle,
        "extracted bundle differs from the published release"
    );
    Ok((proof.archive.digest, proof.archive.bundle))
}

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
    let _archive = bootstrap::open_windows_witness(&path)?;
    let digest = platform_fs::sha256_hex(archive);
    ensure!(
        bundle::file_sha256(&path)? == digest,
        "archive changed before verification"
    );
    let gh = verifier()?;
    let _verifier = bootstrap::open_windows_witness(&gh)?;
    let mut command = tokio::process::Command::new(&gh);
    command
        .env_clear()
        .current_dir(gh.parent().context("verifier directory")?)
        .args(["attestation", "verify"])
        .arg(&path)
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
    // Read the approved member digests from the authenticated bytes, not
    // from a second, independently replaceable copy of bundle.json on disk.
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(archive))?;
    let mut bytes = Vec::new();
    zip.by_name(bundle::MANIFEST_NAME)?
        .take(65537)
        .read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 65536, "release bundle manifest too large");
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
    _witnesses: Vec<bootstrap::WindowsExecutableWitness>,
}

impl VerifiedArchive {
    pub(super) fn bind(self, directory: &Path) -> Result<Authenticated> {
        let mut witnesses = Vec::new();
        for name in bundle::member_names() {
            let member = directory.join(name);
            witnesses.push(bootstrap::open_windows_witness(&member)?);
            verify_signature(&member)?;
        }
        self.bundle
            .verify(directory, &self.bundle.build_id, false)?;
        Ok(Authenticated {
            archive: self,
            _witnesses: witnesses,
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
            "version":2, "managed_runtime":crate::daemon::managed::CONTRACT_VERSION,
            "journal":crate::daemon::managed::JOURNAL,
            "tag":manifest.tag, "archive_sha256":self.archive.digest,
            "manifest_sha256":platform_fs::sha256_hex(&raw),
        });
        platform_fs::write_owner_only_file_exact(
            &directory.join("managed-release.json"),
            &serde_json::to_vec(&receipt)?,
        )
        .context("writing managed release receipt")?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_arch = "x86_64")]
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
    fn managed_publication_is_atomic_and_retryable() -> Result<()> {
        use std::fs;

        const CUT: &str = "TELEX_TEST_CUT_BEFORE_RECEIPT";
        let child_root = std::env::var_os(CUT);
        let scratch;
        let root = if let Some(path) = &child_root {
            Path::new(path)
        } else {
            let path = std::env::temp_dir().join(format!(
                "telex-receipt-{}-{}",
                std::process::id(),
                crate::model::now_ms()
            ));
            scratch = super::super::Staging {
                path: platform_fs::open_or_create_owner_private_dir(&path)?,
            };
            &scratch.path
        };
        let layout = install::layout_for_root(root);
        let (source, metadata) = install::tests::bundled_source(root);
        // Test publication with known member digests; never execute the fixture images.
        let proof = Authenticated {
            archive: VerifiedArchive {
                tag: "candidate".into(),
                digest: "a".repeat(64),
                bundle: metadata.bundle.clone().unwrap(),
            },
            _witnesses: Vec::new(),
        };
        let target = layout.versions_dir.join("candidate");
        let stage = |block_receipt: bool| {
            install::install_binary_without_launcher(
                &layout,
                "candidate",
                &source,
                "fixture",
                Some(metadata.clone()),
                |dir, manifest| {
                    assert!(!target.try_exists()?);
                    assert!(dir.join("manifest.json").is_file());
                    if child_root.is_some() {
                        install::verify_installed_bundle(dir, manifest)?;
                        // Exit without unwinding the installer's staging cleanup.
                        std::process::exit(73);
                    }
                    if block_receipt {
                        fs::write(dir.join("managed-release.json"), b"occupied")?;
                    }
                    proof.record(dir, manifest)
                },
            )
        };
        if child_root.is_some() {
            stage(false)?;
            panic!("interruption point not reached");
        }

        let original = root.join("original.exe");
        fs::write(&original, b"original launcher")?;
        for tag in ["previous", "selected"] {
            install::install_binary(&layout, tag, &original, "fixture", true, None)?;
        }
        let selected = layout.versions_dir.join("selected");
        let previous = layout.versions_dir.join("previous");
        let preserved = [
            layout.current_path.clone(),
            layout.previous_path.clone(),
            layout.bin_dir.join(install::exe_name()),
            selected.join("manifest.json"),
            previous.join("manifest.json"),
            selected.join(install::exe_name()),
            previous.join(install::exe_name()),
        ];
        let snapshot = || preserved.each_ref().map(|path| fs::read(path).unwrap());
        let before = snapshot();
        let status = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "commands::upgrade::managed_release::tests::managed_publication_is_atomic_and_retryable",
            ])
            .env(CUT, root)
            .status()?;
        assert_eq!(status.code(), Some(73));
        assert!(!target.try_exists()?);
        assert_eq!(snapshot(), before);

        assert_eq!(
            stage(true).unwrap_err().to_string(),
            "writing managed release receipt"
        );
        assert!(!target.try_exists()?);
        assert_eq!(snapshot(), before);

        stage(false)?;
        let path = target.join("managed-release.json");
        let raw = platform_fs::read_owner_only_file(&path, 4096)?;
        let receipt: serde_json::Value = serde_json::from_slice(&raw)?;
        assert_eq!(
            receipt,
            serde_json::json!({
                "version": 2, "managed_runtime": crate::daemon::managed::CONTRACT_VERSION,
                "journal": crate::daemon::managed::JOURNAL, "tag": "candidate",
                "archive_sha256": proof.archive.digest,
                "manifest_sha256": bundle::file_sha256(&target.join("manifest.json"))?,
            })
        );
        let manifest = install::read_manifest(&layout, "candidate")?;
        install::verify_installed_bundle(&target, &manifest)?;
        assert!(stage(false).unwrap_err().to_string().contains("immutable"));
        assert_eq!(fs::read(path)?, raw);
        assert_eq!(snapshot(), before);
        Ok(())
    }

    #[test]
    fn managed_trial_requires_an_explicit_public_numeric_tag() {
        let mut release = release::Release {
            tag_name: "v0.4.0-rc.5".into(),
            prerelease: true,
            draft: false,
            assets: Vec::new(),
        };
        let check = |r: &release::Release| require_public_trial(r, Some(&r.tag_name));
        assert!(check(&release).is_ok());
        assert!(require_public_trial(&release, None).is_err());
        assert!(require_public_trial(&release, Some("v0.4.0-rc.6")).is_err());
        release.draft = true;
        assert!(check(&release).is_err());
        release.draft = false;
        release.prerelease = false;
        assert!(check(&release).is_err());
        release.prerelease = true;
        for tag in [
            "v0.4.0",
            "v0.4.0-rc.4",
            "v0.4.0-rc.05",
            "v0.4.0-rc.6+local.1",
            "v0.4.0-rc.6.test",
            "v0.5.0-rc.6",
        ] {
            release.tag_name = tag.into();
            assert!(check(&release).is_err(), "{tag}");
        }
        release.tag_name = "v0.4.0-rc.10".into();
        assert!(check(&release).is_ok());
    }

    #[test]
    fn stable_anchor_metadata_is_not_a_managed_upgrade_grant() -> Result<()> {
        let tag = "v0.4.0";
        let target = "x86_64-pc-windows-msvc";
        let kind = release::ArchiveKind::Zip;
        let mut published: release::Release = serde_json::from_value(serde_json::json!({
            "tag_name":tag, "draft":false, "prerelease":false,
            "assets":[{"name":"telex-v0.4.0-x86_64-pc-windows-msvc.zip"},
                      {"name":"telex-v0.4.0-x86_64-pc-windows-msvc.zip.sha256"}]
        }))?;
        require_public_anchor(&published, tag)?;
        release::select_asset(&published.asset_names(), tag, target, kind)?;
        assert!(require_public_trial(&published, Some(tag)).is_err());
        assert!(!matches_published_release(&published, None, false));
        published.draft = true;
        assert!(require_public_anchor(&published, tag).is_err());
        published.draft = false;
        published.prerelease = true;
        assert!(require_public_anchor(&published, tag).is_err());
        published.prerelease = false;
        for other in [
            "main",
            "v0.4.0-rc.7",
            "v0.4.0+local",
            "v0.4.1",
            "v0.5.0-rc.1",
        ] {
            published.tag_name = other.into();
            assert!(require_public_anchor(&published, tag).is_err(), "{other}");
            assert!(require_public_anchor(&published, other).is_err(), "{other}");
        }
        published.tag_name = "v0.4.0-rc.10".into();
        published.prerelease = true;
        require_public_anchor(&published, &published.tag_name)?;
        assert!(require_public_anchor(&published, tag).is_err());
        for incomplete in [
            serde_json::json!({"tag_name":tag,"prerelease":false}),
            serde_json::json!({"tag_name":tag,"draft":false}),
        ] {
            assert!(serde_json::from_value::<release::Release>(incomplete).is_err());
        }
        Ok(())
    }

    #[test]
    fn managed_staging_refuses_mirrors_and_unsigned_images() {
        let mut config = release::FetchConfig {
            repo: REPO.into(),
            api_base: "https://api.github.com".into(),
            download_base: "https://github.com".into(),
            token: None,
        };
        require_official_source(&config).unwrap();
        config.api_base = "https://example.invalid".into();
        assert!(require_official_source(&config).is_err());
        config.api_base = "https://api.github.com".into();
        config.download_base = "https://example.invalid".into();
        assert!(require_official_source(&config).is_err());
        config.download_base = "https://github.com".into();
        config.repo = "fixture/other".into();
        assert!(require_official_source(&config).is_err());
        assert!(verify_signature(&std::env::current_exe().unwrap()).is_err());
    }
}
