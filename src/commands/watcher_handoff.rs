//! Operator preflight shared by the CLI and selector handoff. Every error
//! exposed here is a fixed diagnostic, never record or subprocess contents.

use crate::watcher_installation::{HandoffCapabilities, HandoffState, Installation};
use crate::{bundle, daemon_bootstrap, install, profiles};
use anyhow::{ensure, Context, Result};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

pub(crate) mod switch;
pub(super) use switch::{recover, Switch};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Plan {
    pub state: HandoffState,
    pub candidate: HandoffCapabilities,
    pub manifest_hash: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TelexFeatures {
    version: u32,
    #[serde(default)]
    shared_observations: bool,
    sqlite: bool,
    postgres: bool,
    entra: bool,
}

#[derive(Deserialize)]
struct Version {
    build_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TelexReport {
    version: Version,
    watcher_handoff: TelexFeatures,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Reply<T> {
    schema_version: u32,
    command: String,
    ok: bool,
    result: Payload<T>,
}

#[derive(Deserialize)]
struct Payload<T> {
    r#type: String,
    value: T,
}

// Read through EOF inside the deadline. A truncated prefix, extra JSON,
// error exit or inherited open pipe must never count as a complete reply.
async fn capture<T: DeserializeOwned>(command: &mut Command, deadline: Duration) -> Result<T> {
    const LIMIT: u64 = 1024 * 1024;
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("cannot launch handoff helper")?;
    let mut stdout = child
        .stdout
        .take()
        .context("missing handoff output")?
        .take(LIMIT + 1);
    let mut bytes = Vec::new();
    let outcome = tokio::time::timeout(deadline, async {
        stdout
            .read_to_end(&mut bytes)
            .await
            .context("cannot read handoff result")?;
        ensure!(bytes.len() as u64 <= LIMIT, "handoff result is too large");
        ensure!(
            child
                .wait()
                .await
                .context("cannot wait for handoff result")?
                .success(),
            "handoff helper refused the operation"
        );
        serde_json::from_slice(&bytes).context("unsupported or incomplete handoff result")
    })
    .await;
    if !matches!(outcome, Ok(Ok(_))) {
        // This is the one-shot client, never the registry owner.
        if child.try_wait()?.is_none() {
            child.kill().await.context("cannot reap handoff helper")?;
        }
    }
    outcome.context("handoff helper timed out")?
}

fn metadata(program: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env(install::LAUNCHER_GUARD_ENV, "1")
        .arg("--json");
    for name in ["SystemRoot", "WINDIR", "TMP", "TEMP", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    command
}

async fn watcher<T: DeserializeOwned>(command: &mut Command, verb: &str, kind: &str) -> Result<T> {
    let reply: Reply<T> = capture(command, Duration::from_secs(55)).await?;
    ensure!(
        reply.schema_version == 1
            && reply.command == verb
            && reply.ok
            && reply.result.r#type == kind,
        "unexpected Watcher reply"
    );
    Ok(reply.result.value)
}

async fn capabilities(program: &Path) -> Result<HandoffCapabilities> {
    watcher(
        metadata(program).arg("handoff-info"),
        "handoff-info",
        "handoff-info",
    )
    .await
}

pub(crate) async fn state(installation: &Installation) -> Result<HandoffState> {
    let record = &installation.record;
    let binding = record.managed.as_ref().context("managed record required")?;
    let state: HandoffState = watcher(
        Command::new(&record.watcher_executable)
            .arg("--json")
            .arg("--registry")
            .arg(&record.watcher_registry)
            .arg("--install-root")
            .arg(&record.install_root)
            .arg("handoff-status")
            .arg("--record")
            .arg(&installation.path),
        "handoff-status",
        "handoff-status",
    )
    .await
    .context("verify the current owner, record and registry before handoff")?;
    ensure!(
        state.installation == installation.fingerprint
            && state.summary.registry_id == binding.registry_id,
        "handoff state no longer matches this installation"
    );
    Ok(state)
}

#[cfg(any(windows, target_os = "macos"))]
pub(crate) async fn ensure_enrolled(installation: &Installation, permit: &str) -> Result<String> {
    let record = &installation.record;
    let mut command = Command::new(&record.watcher_executable);
    command
        .arg("--json")
        .arg("--registry")
        .arg(&record.watcher_registry)
        .arg("--install-root")
        .arg(&record.install_root)
        .arg("ensure")
        .arg("--record")
        .arg(&installation.path)
        .env(crate::daemon::WATCHER_PERMIT, permit);
    let value: serde_json::Value = watcher(&mut command, "ensure", "ensure").await?;
    Ok(value["owner"]["runtimeId"]
        .as_str()
        .context("Watcher did not return a ready runtime")?
        .to_owned())
}

fn compatible(current: &HandoffCapabilities, candidate: &HandoffCapabilities) -> bool {
    current.version == 1
        && candidate.version == current.version
        && candidate.protocol == current.protocol
        && candidate.registration_schema == current.registration_schema
        && candidate.registry_schema == current.registry_schema
}

pub(super) async fn preflight(installation: &Installation, tag: &str) -> Result<Plan> {
    let record = &installation.record;
    installation
        .preflight()
        .context("restore the approved Watcher environment and profile")?;
    let layout = install::layout_for_root(&record.install_root);
    let manifest =
        install::read_manifest(&layout, tag).context("select a valid installed version")?;
    let manifest_hash = crate::platform_fs::sha256_hex(&serde_json::to_vec(&manifest)?);
    ensure!(
        manifest.tag == tag
            && manifest.application_bootstrap_admission_version
                == install::APPLICATION_BOOTSTRAP_ADMISSION_VERSION,
        "candidate does not support current bootstrap admission"
    );
    let bundle = manifest
        .bundle
        .context("candidate has no complete Watcher bundle")?;
    daemon_bootstrap::validate_installed_target_for_switch(&layout, tag)
        .map_err(|_| anyhow::anyhow!("candidate executable or selector authority is invalid"))?;
    let directory = layout.versions_dir.join(tag);
    bundle
        .verify(&directory, &manifest.build_id, true)
        .context("candidate bundle verification failed")?;
    let program = directory
        .join(bundle::WATCHER_DIRECTORY)
        .join(bundle::watcher_name());
    daemon_bootstrap::validate_exact_executable_authority(&program)
        .map_err(|_| anyhow::anyhow!("candidate Watcher authority is invalid"))?;
    let candidate = capabilities(&program)
        .await
        .context("candidate has no compatible Watcher handoff metadata")?;
    let current = capabilities(&record.watcher_executable)
        .await
        .context("current Watcher does not support coordinated handoff")?;
    ensure!(candidate.build_id == manifest.build_id && compatible(&current, &candidate),
        "incompatible Watcher build, management protocol or registry schema; migration requires operator review");
    let telex: TelexReport = capture(
        metadata(&directory.join(install::exe_name()))
            .arg("version")
            .arg("--root")
            .arg(&layout.root),
        Duration::from_secs(30),
    )
    .await
    .context("candidate Telex cannot verify a managed handoff")?;
    let features = telex.watcher_handoff;
    ensure!(
        telex.version.build_id == manifest.build_id && features.version == 1,
        "candidate Telex does not match its bundle or handoff contract"
    );
    let state = state(installation).await?;
    ensure!(
        !state.summary.requires_shared_observations || features.shared_observations,
        "candidate cannot read retained shared observation registrations"
    );
    for name in state
        .summary
        .profiles
        .iter()
        .chain(std::iter::once(&record.backend_profile))
    {
        let (_, profile) = profiles::resolve(Some(name), None)
            .context("a required Watcher profile is unavailable")?;
        ensure!(
            match profile.kind.as_str() {
                "sqlite" => candidate.sqlite && features.sqlite,
                "postgres" =>
                    candidate.postgres
                        && features.postgres
                        && (profile.auth.as_deref() != Some("entra")
                            || candidate.entra && features.entra),
                _ => false,
            },
            "candidate lacks a required Watcher backend or authentication feature"
        );
        if let Some(variable) = profile.password_env {
            ensure!(
                record.environment_names.contains(&variable),
                "a required profile variable is not in the approved environment"
            );
        }
    }
    Ok(Plan {
        state,
        candidate,
        manifest_hash,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changed_build_is_allowed_but_not_an_implicit_migration() {
        let current = HandoffCapabilities {
            version: 1,
            build_id: "before".into(),
            protocol: 1,
            registration_schema: 2,
            registry_schema: 3,
            sqlite: true,
            postgres: false,
            entra: false,
        };
        let mut next = HandoffCapabilities {
            build_id: "after".into(),
            ..current
        };
        assert!(compatible(&current, &next));
        next.registry_schema += 1;
        assert!(!compatible(&current, &next));
        next.registry_schema = current.registry_schema;
        next.protocol += 1;
        assert!(!compatible(&current, &next));
    }
}
