//! Darwin has no Windows-style deny-replace handle. Authenticate the
//! attestation subject itself, then check mapped images before execution.
use super::*;
use std::process::Command;

// Public Developer ID team identifiers from the notarized distributions.
// A signer rotation needs review before an enrolled entry trusts a new key.
const GITHUB: &str = "VEKTX9H2N7";
const TELEX: &str = "M5DG35SVA7";

pub(super) fn verifier() -> Result<PathBuf> {
    let path = std::env::var_os("TELEX_MANAGED_GH")
        .map(PathBuf::from)
        .unwrap_or(
            PathBuf::from(std::env::var_os("HOME").context("missing HOME")?).join(".local/bin/gh"),
        );
    ensure!(path.is_absolute(), "TELEX_MANAGED_GH must be absolute");
    verify_cli_path(&path)?;
    Ok(path)
}

fn verify_cli_path(path: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)
        .context("provide GitHub's signed macOS CLI with TELEX_MANAGED_GH")?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "use a regular copy of GitHub's signed gh, not a symlink"
    );
    ensure!(
        metadata.uid() == unsafe { libc::geteuid() },
        "use a user-owned copy of GitHub's signed gh from the official macOS zip"
    );
    bootstrap::validate_exact_executable_authority(path)
        .context("provide an owner-controlled, canonical path to GitHub's signed macOS CLI using TELEX_MANAGED_GH")?;
    Ok(())
}

fn signed_image(
    path: &Path,
    team: &str,
    id: &str,
    image: &bootstrap::ManagedExecutableWitness,
) -> Result<()> {
    let requirement = format!(
        r#"-R=anchor apple generic and certificate leaf[field.1.2.840.113635.100.6.1.13] exists and certificate leaf[subject.OU] = "{team}" and identifier "{id}""#
    );
    if !codesign(path, &requirement, true)? {
        ensure!(
            codesign(path, &requirement, false)?,
            "signature, Developer ID or identifier rejected for {id}"
        );
        anyhow::bail!(
            "online notarization unconfirmed for {id}; check network and ticket availability"
        );
    }
    ensure!(
        bootstrap::file_identity(path)? == image.identity,
        "signed image changed"
    );
    Ok(())
}

fn codesign(path: &Path, requirement: &str, notarization: bool) -> Result<bool> {
    let tool = Path::new("/usr/bin/codesign");
    use std::{process::Stdio, time::Instant};
    let mut command = Command::new(tool);
    command
        .env_clear()
        .args(["--verify", "--strict", "--all-architectures"]);
    if notarization {
        command.arg("--check-notarization");
    }
    command.arg(requirement).arg(path);
    // The sealed system tool is protected against mapped-image inspection.
    // Only the OS tool gets this path. The verifier and candidate must pass
    // the suspended-image check below.
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            other => {
                let _ = child.kill();
                let _ = child.wait();
                other?;
                anyhow::bail!("notarization verification deadline expired");
            }
        }
    };
    Ok(status.success())
}

pub(super) fn verify_signature(
    path: &Path,
    image: &bootstrap::ManagedExecutableWitness,
) -> Result<()> {
    let name = bundle::member_names()
        .into_iter()
        .find(|name| path.file_name() == Some(name.as_ref()))
        .context("unknown release executable")?;
    signed_image(
        path,
        TELEX,
        &format!("com.lossyrob.telex.{}", name.replace('_', "-")),
        image,
    )
}

pub(super) fn attest(
    gh: &Path,
    image: &bootstrap::ManagedExecutableWitness,
    path: &Path,
    tag: &str,
    asset: &str,
    digest: &str,
) -> Result<()> {
    signed_image(gh, GITHUB, "gh", image)?;
    let mut command = Command::new(gh);
    command
        .env_clear()
        .env(
            "HOME",
            std::env::var_os("HOME").context("missing HOME for GitHub CLI")?,
        )
        .env("PATH", "/usr/bin:/bin")
        .env("GH_PROMPT_DISABLED", "1")
        .env("GH_NO_UPDATE_NOTIFIER", "1")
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
        .args([
            "--deny-self-hosted-runners",
            "--format",
            "json",
            "--jq",
            "[.[].verificationResult.statement.subject[]]",
        ]);
    let out = bootstrap::managed_probe(command, image, Duration::from_secs(60)).context(
        "release attestation unverified; check the default GitHub CLI login under HOME, keychain access and release provenance",
    )?;
    check_subject(&out, asset, digest)
}

fn check_subject(out: &[u8], asset: &str, digest: &str) -> Result<()> {
    let subjects: Vec<serde_json::Value> = serde_json::from_slice(out)?;
    ensure!(
        subjects
            .iter()
            .any(|s| s["name"] == asset && s["digest"]["sha256"] == digest),
        "attestation does not cover this release asset and digest"
    );
    Ok(())
}

impl Authenticated {
    pub(in crate::commands::upgrade) fn probe(
        &self,
        source: &Path,
        root: &Path,
    ) -> Result<install::SourceMetadata> {
        let mut command = Command::new(source);
        command
            .env_clear()
            .env(install::LAUNCHER_GUARD_ENV, "1")
            .args(["--json", "version", "--root"])
            .arg(root);
        let image = self
            .witnesses
            .iter()
            .find(|w| bootstrap::file_identity(source).ok() == Some(w.identity))
            .context("candidate image changed after verification")?;
        let out = bootstrap::managed_probe(command, image, Duration::from_secs(10))?;
        let value = serde_json::from_slice(&out)?;
        super::super::require_managed_contract(&value)?;
        super::super::parse_source_metadata(&value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_verifier_rejects_a_symlink_and_a_system_owned_file() {
        let path = std::env::temp_dir().join(format!(
            "telex-gh-link-{}-{}",
            std::process::id(),
            crate::model::now_ms()
        ));
        std::os::unix::fs::symlink(std::env::current_exe().unwrap(), &path).unwrap();
        let err = verify_cli_path(&path).unwrap_err();
        std::fs::remove_file(path).unwrap();
        assert!(err.to_string().contains("symlink"));
        if unsafe { libc::geteuid() } != 0 {
            assert!(verify_cli_path(Path::new("/usr/bin/codesign"))
                .unwrap_err()
                .to_string()
                .contains("user-owned"));
        }
    }

    #[test]
    fn managed_refuses_an_unsigned_verifier() {
        let path = std::env::current_exe().unwrap();
        let witness = bootstrap::open_managed_witness(&path).unwrap();
        let err = signed_image(&path, GITHUB, "gh", &witness).unwrap_err();
        assert!(err.to_string().contains("Developer ID"), "{err}");
    }

    #[test]
    fn managed_subject_must_match_name_and_digest_together() {
        let out = br#"[{"name":"a","digest":{"sha256":"1"}},{"name":"b","digest":{"sha256":"2"}}]"#;
        check_subject(out, "a", "1").unwrap();
        assert!(check_subject(out, "b", "1").is_err());
        assert!(check_subject(out, "a", "2").is_err());
        assert!(check_subject(b"[]", "a", "1").is_err());
    }

    #[cfg(target_arch = "aarch64")]
    #[tokio::test]
    #[ignore = "requires the arm64 v0.3.2 archive, online notarization and an authenticated, GitHub-signed gh"]
    async fn managed_macos_attestation_and_signatures_without_execution() -> Result<()> {
        let archive = std::fs::read(
            std::env::var_os("TELEX_TEST_SIGNED_ARCHIVE").context("missing archive")?,
        )?;
        release::verify_checksum(
            &archive,
            "de3847addc5997989943efd82205b343eb06548d8d2cb0a0069683b5cd2367c8",
        )?;
        let dir = std::env::temp_dir().join(format!(
            "telex-attestation-{}-{}",
            std::process::id(),
            crate::model::now_ms()
        ));
        std::fs::create_dir(&dir)?;
        let staging = super::super::super::Staging { path: dir };
        let proof = verify_archive(
            &staging.path,
            &archive,
            "v0.3.2",
            "telex-v0.3.2-aarch64-apple-darwin.tar.gz",
        )
        .await?;
        let source =
            release::safe_extract_bundle(release::ArchiveKind::TarGz, &archive, &staging.path)?;
        let verified = proof.bind(&staging.path)?;
        verified.check_source(&source, "v0.3.2")?;
        assert!(verified.check_source(&source, "v0.3.3").is_err());
        std::fs::write(staging.path.join(bundle::watcher_name()), b"changed")?;
        assert!(verified.check_source(&source, "v0.3.2").is_err());
        Ok(())
    }
}
