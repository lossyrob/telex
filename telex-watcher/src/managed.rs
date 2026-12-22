//! Explicit managed-start authority. No installation discovery by PATH, no
//! adoption of existing data, no fallback to creating a missing registry.

use crate::cli::Cli;
use crate::inspection::{probe, Observation, Owner};
use crate::management::LocalManagement;
use crate::ownership::physical_identity;
use crate::presentation::{Envelope, ProjectedResult, OUTPUT_SCHEMA_VERSION};
#[cfg(windows)]
use crate::process::ManagedChild;
use crate::registry_v2::{now_ms, Registry};
use crate::{Runtime, RuntimeConfig};
use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use std::path::Path;
use std::process::Command;
#[cfg(unix)]
use std::process::{Child as ManagedChild, Stdio};
use std::time::Duration;
use telex::platform_fs::{self, FsError};
use telex::watcher_installation::{Installation, ManagedRegistry};
use tokio::time::{sleep, timeout};

fn success(command: &str, value: Value) -> Envelope {
    Envelope {
        schema_version: OUTPUT_SCHEMA_VERSION,
        command: command.into(),
        ok: true,
        result: Some(ProjectedResult {
            r#type: command.into(),
            value,
        }),
        error: None,
    }
}

/// Called by operator bootstrap only. Publish the installation record last.
pub fn initialize(path: &Path) -> Envelope {
    fn create(path: &Path) -> Result<ManagedRegistry> {
        ensure!(path.is_absolute(), "absolute registry path required");
        platform_fs::require_supported_local_filesystem(path.parent().context("missing parent")?)?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut sidecar = path.as_os_str().to_owned();
            sidecar.push(suffix);
            ensure!(
                !platform_fs::path_present(Path::new(&sidecar))?,
                "registry sidecar present"
            );
        }
        Registry::initialize_managed(path)
    }
    match create(path) {
        Ok(binding) => success("initialize-managed", json!(binding)),
        Err(_) => Envelope::error("initialize-managed", "initialization-refused", "use a new absolute registry in a private local directory; preserve any files from incomplete bootstrap"),
    }
}

fn matches_installation(
    installation: &Installation,
    registry: Option<&Path>,
    root: Option<&Path>,
) -> Result<()> {
    let record = &installation.record;
    let binding = record.managed.as_ref().context("external installation")?;
    ensure!(
        std::env::current_exe()?.canonicalize()? == record.watcher_executable.canonicalize()?,
        "wrong Watcher executable"
    );
    ensure!(
        registry.is_none_or(|path| path == record.watcher_registry)
            && root.is_none_or(|path| path == record.install_root),
        "installation override mismatch"
    );
    ensure!(
        physical_identity(&record.watcher_registry)? == binding.file_identity,
        "wrong physical registry"
    );
    Ok(())
}

pub async fn open(
    config: RuntimeConfig,
    path: &Path,
    fingerprint: &str,
) -> Result<(Runtime, LocalManagement)> {
    let installation = Installation::read(Some(path))?;
    ensure!(
        installation.fingerprint == fingerprint,
        "installation changed"
    );
    let telex::application_client::ApplicationDaemonBootstrap::InstalledCurrent { trusted_root } =
        &config.daemon
    else {
        anyhow::bail!("managed startup requires installed-current");
    };
    matches_installation(&installation, Some(&config.registry), Some(trusted_root))?;
    let _selector = installation.admit().await?;
    installation.preflight()?;
    Runtime::open_inner(config, Some(&installation))
}

fn launch(installation: &Installation, concurrency: u8) -> Result<ManagedChild> {
    let record = &installation.record;
    let mut command = Command::new(&record.watcher_executable);
    command
        .arg("--registry")
        .arg(&record.watcher_registry)
        .arg("--install-root")
        .arg(&record.install_root)
        .arg("--concurrency")
        .arg(concurrency.to_string())
        .arg("run-managed")
        .arg(&installation.path)
        .arg(&installation.fingerprint)
        .env_clear();
    for name in [
        "PATH",
        "PATHEXT",
        "SystemRoot",
        "WINDIR",
        "HOME",
        "USERPROFILE",
        "HOMEDRIVE",
        "HOMEPATH",
        "TMPDIR",
        "TMP",
        "TEMP",
        "LANG",
        "LC_ALL",
        "TELEX_RUN_DIR",
    ]
    .into_iter()
    .chain(record.environment_names.iter().map(String::as_str))
    {
        if let Some(value) = std::env::var_os(name) {
            command.env(name, value);
        }
    }
    #[cfg(windows)]
    return crate::process::spawn_managed(&command);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // Only the async-signal-safe setsid runs between fork and exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(command.spawn()?)
    }
}

fn contended(source: &std::io::Error) -> bool {
    // A concurrent CREATE_NEW briefly denies sharing until the file is synced.
    #[cfg(windows)]
    if source.raw_os_error() == Some(windows_sys::Win32::Foundation::ERROR_SHARING_VIOLATION as i32)
    {
        return true;
    }
    source.kind() == std::io::ErrorKind::WouldBlock
}

fn refusal(code: &str, message: &str) -> Envelope {
    Envelope::error("ensure", code, message)
}

fn compatible(owner: &Owner, installation: &Installation) -> bool {
    owner.installation.as_ref() == Some(&installation.fingerprint)
        && owner.build_id == telex::install::BUILD_ID
        && installation
            .record
            .managed
            .as_ref()
            .is_some_and(|m| owner.registry_id == m.registry_id)
        && platform_fs::process_exe_path(owner.pid).is_ok_and(|exe| {
            installation
                .record
                .watcher_executable
                .canonicalize()
                .is_ok_and(|expected| exe == expected)
        })
}

pub async fn ensure(args: &Cli, path: Option<&Path>) -> Envelope {
    match timeout(Duration::from_secs(60), ensure_inner(args, path)).await {
        Ok(result) => result,
        Err(_) => refusal(
            "startup-uncertain",
            "startup deadline expired; inspect the owner, do not start a replacement",
        ),
    }
}

async fn ensure_inner(args: &Cli, path: Option<&Path>) -> Envelope {
    let Ok(installation) = Installation::read(path) else {
        return refusal(
            "installation-invalid",
            "verify the private installation record, selected build and registry before retrying",
        );
    };
    if installation.record.managed.is_none() {
        return refusal(
            "externally-managed",
            "this record does not authorize startup; inspect the operator's existing owner",
        );
    }
    if matches_installation(
        &installation,
        args.registry.as_deref(),
        args.install_root.as_deref(),
    )
    .is_err()
    {
        return refusal("installation-mismatch", "use the exact recorded Watcher, registry and install root; do not create a replacement");
    }
    let Ok(_selector) = installation.admit().await else {
        return refusal(
            "selection-unavailable",
            "wait for the selector operation to finish and verify the installation",
        );
    };
    let lock = installation.path.with_file_name("startup.lock");
    let _admission = loop {
        match platform_fs::try_acquire_owner_private_advisory_lock(&lock) {
            Ok(guard) => break guard,
            Err(FsError::Io { source, .. }) if contended(&source) => {
                sleep(Duration::from_millis(100)).await;
            }
            Err(_) => {
                return refusal(
                    "admission-unavailable",
                    "check the private installation directory and local filesystem",
                )
            }
        }
    };
    if !Installation::read(Some(&installation.path))
        .is_ok_and(|current| current.fingerprint == installation.fingerprint)
    {
        return refusal(
            "installation-changed",
            "verify the installation again before retrying",
        );
    }
    let registry = &installation.record.watcher_registry;
    let mut child: Option<ManagedChild> = None;
    loop {
        match probe(registry).await {
            Ok(Observation::Owner(owner)) => {
                if !compatible(&owner, &installation) {
                    return refusal(
                        "different-owner",
                        "a different owner answered; leave it running and check the installation",
                    );
                }
                if owner.state(now_ms()) == "healthy" {
                    let started = child.as_ref().is_some_and(|child| child.id() == owner.pid);
                    return success(
                        "ensure",
                        json!({"started":started,"owner":owner,"registry":registry}),
                    );
                }
                if child.is_none() {
                    return refusal(
                        "owner-not-ready",
                        "the existing owner is not ready; check health before retrying",
                    );
                }
            }
            Ok(Observation::Unowned) if child.is_none() => {
                if installation.preflight().is_err() {
                    return refusal(
                        "preflight-failed",
                        "restore the approved launch environment and backend profile",
                    );
                }
                match launch(&installation, args.concurrency) {
                    Ok(process) => child = Some(process),
                    Err(_) => {
                        return refusal(
                            "launch-failed",
                            "could not launch the recorded Watcher; check executable permissions",
                        )
                    }
                }
            }
            Ok(Observation::Absent) => {
                return refusal(
                    "missing-registry",
                    "restore the original registry; no replacement was created",
                )
            }
            Err(code) if child.is_none() => {
                return refusal(
                    code.as_str(),
                    "owner status is uncertain; inspect before retrying, do not replace the owner",
                )
            }
            _ => {}
        }
        if let Some(process) = &mut child {
            #[cfg(unix)]
            let running = matches!(process.try_wait(), Ok(None));
            #[cfg(windows)]
            let running = process.running();
            if !running {
                return refusal("startup-failed", "the launched owner exited or could not be observed; verify registry identity, schema and ownership");
            }
        }
        sleep(Duration::from_millis(100)).await;
    }
}
