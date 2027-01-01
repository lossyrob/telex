#![cfg(all(
    feature = "sqlite",
    any(windows, target_os = "linux", target_os = "macos")
))]
//! Real-process proofs for the `InstalledCurrent` Application Client bootstrap.
//!
//! Every test builds a unique, owner-private install root from the *branch*
//! binary (absolute `CARGO_BIN_EXE_telex`), points
//! `ApplicationDaemonBootstrap::InstalledCurrent` at it, and observes real
//! daemon processes. Installed/user state is never targeted.
//!
//! These tests mutate process-global `TELEX_*` selection (the daemon rendezvous
//! is derived from it), so each holds the shared environment lock for its whole
//! duration and restores the previous environment afterwards.
//!
//! Coverage:
//! - current-version spawn + matching prestarted reuse
//! - concurrent first use
//! - crash / restart / reattach
//! - upgrade and rollback `current` selector behavior
//! - selector movement at resolution and spawn boundaries
//! - hard-killed selector client does not wedge the selector
//! - stale prestarted image
//! - PID-reuse evidence in the runtime capability record
//! - symlink / reparse-point authority escape
//! - unsafe (foreign-writable) authority
//! - incompatible manifest, build, protocol, and capability metadata
//! - platform file-identity mismatch (pinned exact target)
//! - foreign / hostile pre-bound endpoint
//! - spawned-child readiness refusal without a valid selection

#[path = "support/telex_isolation.rs"]
mod isolation;

use std::collections::BTreeMap;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

#[cfg(any(windows, target_os = "macos"))]
use sha2::{Digest, Sha256};
#[cfg(any(windows, target_os = "macos"))]
use std::process::Command;
#[cfg(any(windows, target_os = "macos"))]
use std::time::Instant;
use telex::application_client::{
    AddressSpec, ApplicationCapability, ApplicationClient, ApplicationClientConfig,
    ApplicationClientError, ApplicationDaemonBootstrap, ApplicationResponsibility,
    DaemonBootstrapFailure, RecoveryPolicy,
};
use telex::install::{self, VersionManifest};
use telex::model::now_ms;
use telex::profiles::ConfigFile;

use isolation::{Isolation, ENV_LOCK};

/// Hidden child-side selection handoff. Reproduced here as a *test-only*
/// constant so a spawned daemon can be driven into readiness refusal; the
/// production constant stays crate-private.
const BOOTSTRAP_TOKEN_ENV: &str = "TELEX_DAEMON_SELECTION_TOKEN";
static PROCESS_PROFILE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(all(windows, target_arch = "x86_64", not(debug_assertions)))]
#[tokio::test]
async fn release_trial_preview_and_refusals_do_not_register() {
    let _guard = ENV_LOCK.lock().await;
    let mut iso = Isolation::new_empty("rc-demand");
    iso.install_tag(concat!("v", env!("CARGO_PKG_VERSION")), true);
    let limit = Duration::from_secs(10);
    let status = iso.run_cli(["--json", "service", "status"], limit);
    status.assert_success("inspect portable installation");
    let report: serde_json::Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(report["mode"], "portable");
    assert_eq!(report["registration"], "records_absent");
    let preview = iso.run_cli(["--json", "service", "preview"], limit);
    let consent = iso.run_cli(["service", "install", "--existing-user"], limit);
    assert_eq!(consent.code, Some(2), "{consent:?}");
    assert!(consent.stderr.contains("--experimental-windows"));
    // The fixture config initially lives in home, not at the private trial root.
    let shared = iso.run_cli(["service", "install", "--experimental-windows"], limit);
    assert_eq!(shared.code, Some(1), "{shared:?}");
    let with_watcher = iso.run_cli(
        [
            "service",
            "install",
            "--experimental-windows",
            "--watcher-record",
            "missing.json",
        ],
        limit,
    );
    assert_eq!(with_watcher.code, Some(1), "{with_watcher:?}");
    let fixed = env!("CARGO_PKG_VERSION") == "0.4.0"
        || env!("CARGO_PKG_VERSION")
            .strip_prefix("0.4.0-rc.")
            .is_some_and(|n| n.parse::<u64>().is_ok_and(|n| n >= 10));
    if fixed {
        assert!(shared.stderr.contains("use isolated install"), "{shared:?}");
        assert_eq!(preview.code, Some(1), "{preview:?}");
        assert!(
            preview.stderr.contains("use isolated install"),
            "{preview:?}"
        );
        iso.config_path = iso.root.join("config.toml");
        let no_consent = iso.run_cli(["service", "install"], limit);
        assert!(
            no_consent.stderr.contains("--experimental-windows"),
            "{no_consent:?}"
        );
        let unproved = iso.run_cli(["service", "install", "--experimental-windows"], limit);
        assert_eq!(unproved.code, Some(1), "{unproved:?}");
        let version = iso.run_cli(["--json", "version"], limit);
        version.assert_success("inspect fixed release capabilities");
        let info: serde_json::Value = serde_json::from_str(&version.stdout).unwrap();
        assert_eq!(info["managedRuntime"]["guardHandoff"], false);
        assert!(!iso.install_root.join("managed-entry.json").exists());
        assert!(!iso.home.join("managed-runtime").exists());
        assert!(iso.cap_json().is_none());
        return;
    }
    if env!("CARGO_PKG_VERSION_PRE").starts_with("rc.") {
        assert!(
            with_watcher.stderr.contains("use isolated install"),
            "{with_watcher:?}"
        );
        let restart = iso.run_cli(["service", "watcher-start"], limit);
        assert_eq!(restart.code, Some(1), "{restart:?}");
        assert!(!restart.stderr.contains("validation build"), "{restart:?}");
        let repair = iso.run_cli(["service", "settle"], limit);
        assert_eq!(repair.code, Some(1), "{repair:?}");
        let manifest = iso.run_cli(["service", "repair-manifest", "--from", "not-used"], limit);
        assert!(manifest.stderr.contains("validation build"), "{manifest:?}");
    } else {
        assert!(with_watcher.stderr.contains("requires"), "{with_watcher:?}");
    }
    if !env!("CARGO_PKG_VERSION_PRE").starts_with("rc.") {
        assert!(shared.stderr.contains("release candidate"), "{shared:?}");
        assert_eq!(preview.code, Some(1), "{preview:?}");
        assert!(preview.stderr.contains("release candidate"), "{preview:?}");
        let version = iso.run_cli(["--json", "version"], limit);
        version.assert_success("inspect release capabilities");
        let info: serde_json::Value = serde_json::from_str(&version.stdout).unwrap();
        assert_eq!(info["managedRuntime"]["guardHandoff"], false);
        assert!(!iso.install_root.join("managed-entry.json").exists());
        assert!(!iso.home.join("managed-runtime").exists());
        assert!(iso.cap_json().is_none());
        return;
    }
    assert!(shared.stderr.contains("use isolated install"), "{shared:?}");
    iso.config_path = iso.root.join("config.toml");
    let mixed = iso.run_cli(["service", "preview", "--existing-user"], limit);
    assert_eq!(mixed.code, Some(1), "{mixed:?}");
    assert!(mixed.stderr.contains("exact default"), "{mixed:?}");
    let missing = iso.run_cli(["service", "install"], limit);
    assert_eq!(missing.code, Some(1), "{missing:?}");
    assert!(
        missing.stderr.contains("--experimental-windows"),
        "{missing:?}"
    );
    preview.assert_success("inspect without native registration");
    let action: serde_json::Value = serde_json::from_str(&preview.stdout).unwrap();
    assert_eq!(action["activation"], "on_demand");
    assert_eq!(action["allow_upgrades"], false);
    let unproved = iso.run_cli(
        [
            "service",
            "install",
            "--experimental-windows",
            "--allow-upgrades",
        ],
        limit,
    );
    assert_eq!(unproved.code, Some(1), "{unproved:?}");
    assert_eq!(
        std::fs::canonicalize(action["executable"].as_str().unwrap()).unwrap(),
        iso.current_binary().canonicalize().unwrap()
    );
    assert!(!iso.install_root.join("managed-entry.json").exists());
    assert!(!iso.home.join("managed-runtime").exists());
    assert!(iso.cap_json().is_none());
}

#[cfg(all(windows, target_arch = "x86_64", not(debug_assertions)))]
#[tokio::test]
async fn release_trial_offline_switch_refuses_late_owner_and_backs_out_without_launch() {
    if !env!("CARGO_PKG_VERSION_PRE").starts_with("rc.") && env!("CARGO_PKG_VERSION") != "0.4.0" {
        return;
    }
    let _guard = ENV_LOCK.lock().await;
    let mut iso = Isolation::new_empty("rc-switch");
    iso.config_path = iso.root.join("config.toml");
    let _env = iso.apply_env();
    let layout = iso.layout();
    let tag = concat!("v", env!("CARGO_PKG_VERSION"));
    iso.install_tag("prior", true);
    let original = iso.current_binary();
    let launcher = layout.bin_dir.join("telex.exe");
    std::fs::write(&launcher, b"old launcher bytes").unwrap();
    let backup = std::fs::read(&launcher).unwrap();
    // Keep an actual sharing violation across staging. The launcher warning is
    // independent of the successful version installation and unchanged selector.
    use std::os::windows::fs::OpenOptionsExt;
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ)
        .open(&launcher)
        .unwrap();
    let stage = iso.run_cli(
        [
            "--json",
            "upgrade",
            "--from",
            original.to_str().unwrap(),
            "--version",
            tag,
            "--no-switch",
        ],
        Duration::from_secs(20),
    );
    stage.assert_success("stage without selecting");
    assert!(
        stage.stderr.contains("could not refresh launcher"),
        "{stage:?}"
    );
    assert_eq!(iso.current_binary(), original);
    assert_eq!(std::fs::read(&launcher).unwrap(), backup);
    let rc = layout.versions_dir.join(tag).join("telex.exe");
    let digest = |path: &Path| telex::bundle::file_sha256(path).unwrap();
    let refresh = |version: &str, expected: &str, source: &str| {
        let mut cmd = iso.command_for(&rc);
        cmd.env("PATH", &layout.bin_dir).args([
            "--json",
            "service",
            "refresh-launcher",
            "--version",
            version,
            "--expect-current",
            "prior",
            "--expect-sha256",
            expected,
            "--source-sha256",
            source,
        ]);
        isolation::run_with_timeout(cmd, Duration::from_secs(10))
    };
    let stale_hash = digest(&launcher);
    let rc_hash = digest(&rc);
    let locked = refresh(tag, &stale_hash, &rc_hash);
    assert!(locked.stderr.contains("launcher busy"), "{locked:?}");
    drop(held);
    assert_eq!(refresh(tag, &rc_hash, &rc_hash).code, Some(1));
    assert_eq!(refresh(tag, &stale_hash, &stale_hash).code, Some(1));
    assert_eq!(digest(&launcher), stale_hash);
    let select = |from: &str, to: &str| {
        let mut cmd = iso.command_for(&rc);
        cmd.env("PATH", &layout.bin_dir).args([
            "--json",
            "rollback",
            "--offline-from",
            from,
            "--version",
            to,
        ]);
        isolation::run_with_timeout(cmd, Duration::from_secs(10))
    };
    let stale = select("prior", tag);
    assert!(
        stale.stderr.contains("refresh the versioned launcher"),
        "{stale:?}"
    );
    assert_eq!(iso.current_binary(), original);
    refresh(tag, &stale_hash, &rc_hash).assert_success("refresh without re-staging");
    let late = ForeignBinder::bind(&telex::daemon::DaemonPaths::current().unwrap());
    let busy = select("prior", tag);
    assert!(busy.stderr.contains("endpoint busy"), "{busy:?}");
    assert_eq!(iso.current_binary(), original);
    drop(late);
    select("prior", tag).assert_success("select RC offline");
    assert_eq!(iso.current_binary(), rc);
    assert_eq!(select("prior", tag).code, Some(1));
    // Even a partial enrollment fences the portable exit. No scheduler calls.
    let index = iso.install_root.join("managed-entry.json");
    std::fs::write(&index, b"incomplete fixture").unwrap();
    let enrolled = select(tag, "prior");
    assert!(
        enrolled.stderr.contains("coordinated handoff"),
        "{enrolled:?}"
    );
    assert_eq!(iso.current_binary(), rc);
    assert_eq!(digest(&launcher), rc_hash);
    std::fs::remove_file(index).unwrap();
    select(tag, "prior").assert_success("restore previous selection offline");
    assert_eq!(iso.current_binary(), original);
    assert_eq!(digest(&launcher), digest(&rc));
    refresh("prior", &rc_hash, &digest(&original)).assert_success("verify selected launcher");
    assert_eq!(digest(&launcher), digest(&original));
    assert!(iso.cap_json().is_none());
    assert!(!iso.home.join("managed-runtime").exists());
}

#[cfg(target_os = "macos")]
#[tokio::test]
async fn macos_fixture_socket_budget_retains_private_unique_roots() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::net::UnixListener;

    let _env = ENV_LOCK.lock().await;
    // The longest label in this process suite, including its real namespace.
    let first = Isolation::new_empty("ic-child-build-mismatch");
    let second = Isolation::new_empty("ic-child-build-mismatch");
    assert_ne!(first.root, second.root);
    for iso in [&first, &second] {
        let _restore = iso.apply_env();
        for path in [&iso.root, &iso.home, &iso.run_dir, &iso.install_root] {
            let metadata = std::fs::symlink_metadata(path).expect("fixture authority");
            assert!(!metadata.file_type().is_symlink());
            assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
            assert_eq!(metadata.mode() & 0o777, 0o700);
        }
        let paths = telex::daemon::DaemonPaths::current().expect("actual daemon paths");
        let telex::daemon::Endpoint::UnixSocket(endpoint) = paths.endpoint;
        let capacity = unsafe { std::mem::zeroed::<libc::sockaddr_un>() }
            .sun_path
            .len();
        let bytes = endpoint.as_os_str().as_bytes().len();
        assert!(
            bytes < capacity,
            "composed daemon socket is {bytes} bytes, capacity {capacity}: {}",
            endpoint.display()
        );
        let listener = UnixListener::bind(&endpoint).expect("bind fully composed fixture socket");
        println!("macos-fixture-socket bytes={bytes} capacity={capacity}");
        drop(listener);
        std::fs::remove_file(endpoint).expect("remove bound fixture socket");
    }
}

fn config(responsibility: &str, db: &Path) -> ApplicationClientConfig {
    if let Ok(url) = std::env::var("TELEX_PROCESS_PG_URL") {
        if !url.trim().is_empty() {
            let _guard = PROCESS_PROFILE_LOCK.lock().unwrap();
            let profile_name = "installed_current_process_pg";
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            db.hash(&mut hasher);
            let schema = format!("telex_ic_{:016x}", hasher.finish());
            let mut profile = telex::profiles::implicit_sqlite(None);
            profile.kind = "postgres".to_string();
            profile.path = None;
            profile.url = Some(url);
            profile.schema = Some(schema);
            profile.auth = Some("password".to_string());
            if std::env::var("TELEX_PG_PASSWORD").is_ok() {
                profile.password_env = Some("TELEX_PG_PASSWORD".to_string());
            }
            let config_path =
                PathBuf::from(std::env::var_os("TELEX_CONFIG").expect("isolated TELEX_CONFIG"));
            let configured = std::fs::read_to_string(&config_path)
                .ok()
                .and_then(|text| toml::from_str::<ConfigFile>(&text).ok())
                .is_some_and(|config| config.backends.contains_key(profile_name));
            if !configured {
                std::fs::write(
                    config_path,
                    toml::to_string_pretty(&ConfigFile {
                        default: None,
                        backends: BTreeMap::from([(profile_name.to_string(), profile)]),
                    })
                    .expect("serialize process Postgres profile"),
                )
                .expect("write process Postgres profile");
            }
            return ApplicationClientConfig {
                responsibility: ApplicationResponsibility(responsibility.to_string()),
                backend: Some(profile_name.to_string()),
                db_override: None,
            };
        }
    }
    let require_postgres = std::env::var("TELEX_PG_REQUIRE")
        .is_ok_and(|value| value == "1" || value.eq_ignore_ascii_case("true"));
    assert!(
        !require_postgres,
        "TELEX_PG_REQUIRE is set but TELEX_PROCESS_PG_URL is unset/empty; \
         refusing to run InstalledCurrent process proofs on SQLite"
    );
    ApplicationClientConfig {
        responsibility: ApplicationResponsibility(responsibility.to_string()),
        backend: None,
        db_override: Some(db.to_string_lossy().into_owned()),
    }
}

fn installed_current(iso: &Isolation) -> ApplicationDaemonBootstrap {
    ApplicationDaemonBootstrap::InstalledCurrent {
        trusted_root: iso.trusted_root(),
    }
}

fn spec(address: &str, capability: ApplicationCapability) -> AddressSpec {
    AddressSpec {
        address: address.to_string(),
        capability,
        description: Some("installed-current process proof".to_string()),
        scope: None,
        tags: None,
    }
}

async fn connect(iso: &Isolation, responsibility: &str, db: &Path) -> ApplicationClient {
    ApplicationClient::connect_with_daemon(config(responsibility, db), installed_current(iso))
        .await
        .unwrap_or_else(|e| panic!("connect {responsibility}: {e}"))
}

async fn assert_initial_send_only_attach(client: &ApplicationClient, address: &str) {
    let outcome = client
        .attach(&[spec(address, ApplicationCapability::SendOnly)])
        .await;
    if !outcome.ready {
        let error = match outcome.results.get(address) {
            Some(telex::application_client::AddressLifecycleResult::Failed(error)) => Some(error),
            _ => outcome.validation_error.as_ref(),
        };
        // Free-form backend errors can contain connection details. Report the typed
        // variant, not its payload, except for enum-valued bootstrap reasons.
        let reason = match error {
            Some(ApplicationClientError::DaemonBootstrap(reason)) => {
                format!("DaemonBootstrap({reason:?})")
            }
            Some(error) => serde_json::to_value(error)
                .expect("serialize typed attach error")
                .as_object()
                .and_then(|object| object.keys().next())
                .expect("externally tagged attach error")
                .clone(),
            None => "no per-address or validation error".into(),
        };
        panic!("initial SendOnly attach for {address} was not ready: {reason}");
    }
}

fn bootstrap_failure(error: &ApplicationClientError) -> DaemonBootstrapFailure {
    match error {
        ApplicationClientError::DaemonBootstrap(failure) => *failure,
        other => panic!("expected a typed daemon bootstrap failure, got {other:?}"),
    }
}

fn attach_failure(
    outcome: &telex::application_client::MultiAddressOutcome,
) -> DaemonBootstrapFailure {
    let error = outcome
        .results
        .values()
        .find_map(|result| match result {
            telex::application_client::AddressLifecycleResult::Failed(error) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected a failed address, got {outcome:?}"));
    bootstrap_failure(error)
}

fn write_manifest(iso: &Isolation, tag: &str, mutate: impl FnOnce(&mut VersionManifest)) {
    let layout = iso.layout();
    let mut manifest = install::read_manifest(&layout, tag).expect("read manifest");
    mutate(&mut manifest);
    let path = layout.versions_dir.join(tag).join("manifest.json");
    std::fs::write(
        &path,
        serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
    )
    .expect("write manifest");
}

fn remove_manifest_admission_field(iso: &Isolation, tag: &str) -> PathBuf {
    let path = iso.layout().versions_dir.join(tag).join("manifest.json");
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("read manifest JSON"))
            .expect("parse manifest JSON");
    value
        .as_object_mut()
        .expect("manifest object")
        .remove("application_bootstrap_admission_version")
        .expect("manifest admission field");
    std::fs::write(
        &path,
        serde_json::to_vec_pretty(&value).expect("serialize v0.2.1-shaped manifest"),
    )
    .expect("write v0.2.1-shaped manifest");
    path
}

#[cfg(unix)]
fn platform_file_identity(path: &Path) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).expect("manifest metadata");
    (metadata.dev(), metadata.ino())
}

#[cfg(windows)]
fn platform_file_identity(path: &Path) -> (u64, u64) {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_READ, OPEN_EXISTING,
    };
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_READ,
            FILE_SHARE_READ,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            0,
        )
    };
    assert_ne!(
        handle,
        INVALID_HANDLE_VALUE,
        "open proof file/directory identity: {}",
        std::io::Error::last_os_error()
    );
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    assert_ne!(
        unsafe { GetFileInformationByHandle(handle, &mut info) },
        0,
        "read manifest identity"
    );
    unsafe {
        CloseHandle(handle);
    }
    (
        u64::from(info.dwVolumeSerialNumber),
        (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
    )
}

fn build_public_fixture() -> PathBuf {
    isolation::build_consumer_fixture(if process_postgres_enabled() {
        "postgres"
    } else {
        "sqlite"
    })
}

fn process_postgres_enabled() -> bool {
    std::env::var("TELEX_PROCESS_PG_URL").is_ok_and(|url| !url.trim().is_empty())
}

#[cfg(any(windows, target_os = "macos"))]
fn proof_sha256(path: &Path) -> String {
    Sha256::digest(std::fs::read(path).expect("read proof input"))
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[cfg(any(windows, target_os = "macos"))]
fn run_released_proof_command(
    mut command: Command,
    evidence_dir: &Path,
    name: &str,
    timeout: Duration,
) -> isolation::CliOutput {
    let program = command
        .get_program()
        .to_str()
        .expect("UTF-8 proof program")
        .to_string();
    let argv: Vec<_> = std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(|arg| arg.to_str().expect("UTF-8 proof argument").to_string())
        .collect();
    let mut environment: BTreeMap<_, _> = std::env::vars_os().collect();
    for (key, value) in command.get_envs() {
        if let Some(value) = value {
            environment.insert(key.to_os_string(), value.to_os_string());
        } else {
            environment.remove(key);
        }
    }
    command.env_clear().envs(&environment);
    let environment_keys: Vec<_> = command
        .get_envs()
        .filter_map(|(key, value)| {
            value.map(|_| key.to_str().expect("UTF-8 environment key").to_string())
        })
        .collect();
    let executed_command = serde_json::json!({
        "program": program,
        "argv": argv,
        "environmentKeys": environment_keys,
        "environmentValuesRecorded": false,
        "workingDirectory": std::env::current_dir().expect("proof working directory"),
    });
    let stdout_path = evidence_dir.join(format!("{name}.stdout.txt"));
    let stderr_path = evidence_dir.join(format!("{name}.stderr.txt"));
    let metadata_path = evidence_dir.join(format!("{name}.metadata.json"));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(
            std::fs::File::create(&stdout_path).expect("create proof stdout"),
        ))
        .stderr(Stdio::from(
            std::fs::File::create(&stderr_path).expect("create proof stderr"),
        ));

    let started = Instant::now();
    let deadline = started + timeout;
    let cleanup_reserve =
        Duration::from_millis((timeout.as_millis() / 10).clamp(1_000, 5_000) as u64);
    let run_deadline = deadline - cleanup_reserve;
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            let output = isolation::CliOutput {
                code: None,
                stdout: String::new(),
                stderr: format!("spawn failed: {error}"),
                timed_out: false,
            };
            std::fs::write(
                metadata_path,
                serde_json::to_vec_pretty(&serde_json::json!({
                    "name": name,
                    "command": executed_command,
                    "spawned": false,
                    "timedOut": false,
                    "directTerminationConfirmed": false,
                    "error": output.stderr,
                    "elapsedMilliseconds": started.elapsed().as_millis(),
                }))
                .expect("serialize spawn failure"),
            )
            .expect("write spawn failure");
            return output;
        }
    };

    let mut status = None;
    let mut timed_out = false;
    let mut kill_requested = false;
    while Instant::now() < run_deadline {
        status = child.try_wait().expect("observe proof child");
        if status.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    if status.is_none() {
        timed_out = true;
        kill_requested = child.kill().is_ok();
        while Instant::now() < deadline {
            status = child.try_wait().expect("observe killed proof child");
            if status.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    let stdout_bytes = std::fs::read(&stdout_path).expect("read proof stdout");
    let stderr_bytes = std::fs::read(&stderr_path).expect("read proof stderr");
    let stdout = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    let stderr = String::from_utf8_lossy(&stderr_bytes).trim().to_string();
    std::fs::write(
        metadata_path,
        serde_json::to_vec_pretty(&serde_json::json!({
            "name": name,
            "command": executed_command,
            "spawned": true,
            "timedOut": timed_out,
            "killRequested": kill_requested,
            "directTerminationConfirmed": status.is_some(),
            "exitCode": status.and_then(|status| status.code()),
            "elapsedMilliseconds": started.elapsed().as_millis(),
            "stdoutBytes": stdout_bytes.len(),
            "stderrBytes": stderr_bytes.len(),
            "stdoutFile": stdout_path.file_name().unwrap(),
            "stdoutSha256": proof_sha256(&stdout_path),
            "stderrFile": stderr_path.file_name().unwrap(),
            "stderrSha256": proof_sha256(&stderr_path),
            "rootDisposition": "retained for ephemeral runner teardown",
        }))
        .expect("serialize command metadata"),
    )
    .expect("write command metadata");

    isolation::CliOutput {
        code: status.and_then(|status| status.code()),
        stdout,
        stderr,
        timed_out,
    }
}

#[cfg(any(windows, target_os = "macos"))]
#[test]
fn released_proof_command_receipt_preserves_argv_and_hash_without_environment_values() {
    let iso = Isolation::new_empty("ic-proof-command");
    let executable = std::env::current_exe().unwrap();
    let mut command = Command::new(&executable);
    command.arg("--list").env(
        "TELEX_TEST_REPORT_SECRET",
        "synthetic-value-not-for-receipts",
    );
    let output = run_released_proof_command(command, &iso.root, "list", Duration::from_secs(10));
    output.assert_success("proof receipt fixture");
    let raw = std::fs::read_to_string(iso.root.join("list.metadata.json")).unwrap();
    let metadata: serde_json::Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(metadata["command"]["program"], executable.to_str().unwrap());
    assert_eq!(
        metadata["command"]["argv"],
        serde_json::json!([executable, "--list"])
    );
    assert!(metadata["command"]["environmentKeys"]
        .as_array()
        .unwrap()
        .iter()
        .any(|key| key == "TELEX_TEST_REPORT_SECRET"));
    assert!(!raw.contains("synthetic-value-not-for-receipts"));
    assert_eq!(
        metadata["stdoutSha256"],
        proof_sha256(&iso.root.join("list.stdout.txt"))
    );
    assert_eq!(
        metadata["stdoutBytes"],
        std::fs::metadata(iso.root.join("list.stdout.txt"))
            .unwrap()
            .len()
    );
}

#[cfg(windows)]
#[test]
fn released_proof_identity_observes_directories_as_well_as_files() {
    let iso = Isolation::new_empty("ic-proof-directory");
    let directory = platform_file_identity(&iso.root);
    let file = iso.root.join("identity");
    std::fs::write(&file, b"proof").unwrap();
    assert_ne!(platform_file_identity(&file), directory);
}

fn write_fixture_profile(iso: &Isolation, profile_name: &str) {
    let db = iso.root.join("selector-client.db");
    let mut profile = telex::profiles::implicit_sqlite(None);
    if let Ok(url) = std::env::var("TELEX_PROCESS_PG_URL") {
        if !url.trim().is_empty() {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            db.hash(&mut hasher);
            profile.kind = "postgres".to_string();
            profile.path = None;
            profile.url = Some(url);
            profile.schema = Some(format!("telex_ic_fixture_{:016x}", hasher.finish()));
            profile.auth = Some("password".to_string());
            if std::env::var("TELEX_PG_PASSWORD").is_ok() {
                profile.password_env = Some("TELEX_PG_PASSWORD".to_string());
            }
        } else {
            profile.path = Some(db.to_string_lossy().into_owned());
        }
    } else {
        profile.path = Some(db.to_string_lossy().into_owned());
    }
    iso.write_config(&ConfigFile {
        default: None,
        backends: BTreeMap::from([(profile_name.to_string(), profile)]),
    });
}

// ----------------------------------------------------------------------------------------
// Spawn, reuse, concurrency, crash recovery
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_spawns_selected_version_and_reuses_matching_prestarted_daemon() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-spawn-reuse");
    let _restore = iso.apply_env();
    let db = iso.root.join("spawn.db");

    assert!(iso.cap_path().is_none(), "the environment starts cold");
    let first = connect(&iso, "proof", &db).await;
    let outcome = first
        .attach(&[spec("ic:spawn:a", ApplicationCapability::Bidirectional)])
        .await;
    assert!(outcome.ready, "cold-start attach must spawn: {outcome:?}");
    let pid = iso
        .daemon_pid()
        .expect("the spawned daemon records its pid");

    // A second client must *reuse* the matching prestarted daemon rather than
    // spawning a second one.
    let second = connect(&iso, "proof", &db).await;
    let outcome = second
        .attach(&[spec("ic:spawn:b", ApplicationCapability::SendOnly)])
        .await;
    assert!(outcome.ready, "reuse attach must succeed: {outcome:?}");
    assert_eq!(
        iso.daemon_pid().expect("cap still present"),
        pid,
        "a matching prestarted daemon must be reused, not replaced"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_concurrent_first_use_converges_on_one_daemon() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-concurrent");
    let _restore = iso.apply_env();
    let db = iso.root.join("concurrent.db");
    let initialized = connect(&iso, "proof-initializer", &db).await;
    drop(initialized);

    let mut tasks = Vec::new();
    for index in 0..4 {
        let root = iso.trusted_root();
        let db = db.clone();
        tasks.push(tokio::spawn(async move {
            let client_config = config(&format!("proof-{index}"), &db);
            let client = ApplicationClient::connect_with_daemon(
                client_config,
                ApplicationDaemonBootstrap::InstalledCurrent { trusted_root: root },
            )
            .await
            .expect("concurrent connect");
            client
                .attach(&[spec(
                    &format!("ic:concurrent:{index}"),
                    ApplicationCapability::Bidirectional,
                )])
                .await
                .ready
        }));
    }
    for task in tasks {
        assert!(
            task.await.expect("concurrent task"),
            "every concurrent first use must attach"
        );
    }

    let caps: Vec<_> = std::fs::read_dir(&iso.run_dir)
        .expect("read run dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.file_name().to_string_lossy().ends_with(".cap"))
        .collect();
    assert_eq!(
        caps.len(),
        1,
        "concurrent first use must converge on exactly one daemon singleton"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_crash_restart_and_reattach_recovers_membership() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-crash");
    let mut restore = iso.apply_env();
    let db = iso.root.join("crash.db");

    let client = connect(&iso, "proof", &db).await;
    let station = spec("ic:crash:station", ApplicationCapability::Bidirectional);
    assert!(client.attach(std::slice::from_ref(&station)).await.ready);
    let pid = iso.daemon_pid().expect("daemon pid");

    // Hard-kill the daemon: no drain, no graceful release.
    terminate_pid(pid);
    wait_until_gone(&iso, pid, Duration::from_secs(15));

    // Force the successor endpoint to become connectable while the stale
    // predecessor capability record is still present. The client must
    // authenticate the selected process image, observe that cap generation as
    // pending, and retry without sending Hello or spawning beside the child.
    let publication_marker = iso.root.join("cap-publication-delayed");
    let spawn_counter = iso.root.join("restart-bootstrap-spawns");
    restore.set("TELEX_TEST_CAP_PUBLICATION_DELAY_MS", "1500");
    restore.set(
        "TELEX_TEST_CAP_PUBLICATION_DELAY_MARKER",
        &publication_marker,
    );
    restore.set("TELEX_TEST_BOOTSTRAP_SPAWN_COUNTER", &spawn_counter);

    // The next spawning call restarts the daemon, and bounded repair recovers
    // the membership.
    let outcome = client
        .reconcile_many(
            std::slice::from_ref(&station),
            RecoveryPolicy::BoundedRepair { retries: 4 },
        )
        .await;
    assert!(
        outcome.ready,
        "reattach after a crash must recover: {outcome:?}"
    );
    let restarted = iso.daemon_pid().expect("restarted daemon pid");
    assert_ne!(restarted, pid, "a crashed daemon must be replaced");
    assert!(
        publication_marker.is_file(),
        "the restart proof must exercise the endpoint-before-cap publication window"
    );
    assert_eq!(
        std::fs::read_to_string(&spawn_counter)
            .expect("restart spawn counter")
            .lines()
            .count(),
        1,
        "the operation must remember its authenticated pending peer and suppress a second spawn"
    );
}

// ----------------------------------------------------------------------------------------
// Selector movement, upgrade/rollback, stale image
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_upgrade_and_rollback_move_the_selector() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-upgrade");
    let _restore = iso.apply_env();
    let db = iso.root.join("upgrade.db");
    let first_tag = iso.tag.clone();

    let client = connect(&iso, "proof", &db).await;
    assert_initial_send_only_attach(&client, "ic:upgrade:a").await;
    let first_pid = iso.daemon_pid().expect("first selected daemon pid");

    // Exercise the production upgrade path: it takes exclusive selector
    // admission, drains the predecessor, validates the candidate, and publishes
    // `current` atomically.
    let second_tag = format!("{first_tag}-next");
    let source = iso.current_binary();
    let upgraded = iso.run_cli(
        [
            "--json",
            "upgrade",
            "--from",
            &source.to_string_lossy(),
            "--version",
            &second_tag,
            "--force",
        ],
        Duration::from_secs(90),
    );
    upgraded.assert_success("coordinated installed-current upgrade");
    assert_eq!(
        install::version_info(Some(iso.install_root.clone()))
            .expect("version info after upgrade")
            .install
            .current_tag
            .as_deref(),
        Some(second_tag.as_str())
    );
    let upgraded_client = connect(&iso, "proof", &db).await;
    let outcome = upgraded_client
        .attach(&[spec("ic:upgrade:c", ApplicationCapability::SendOnly)])
        .await;
    assert!(
        outcome.ready,
        "the upgraded selection must serve: {outcome:?}"
    );
    assert_ne!(
        iso.daemon_pid().expect("successor daemon pid"),
        first_pid,
        "upgrade must drain and replace the selected daemon"
    );

    // Exercise the production rollback path under the same exclusive admission.
    let successor_pid = iso.daemon_pid().expect("successor daemon pid");
    let rolled_back = iso.run_cli(
        ["--json", "rollback", "--version", &first_tag],
        Duration::from_secs(90),
    );
    rolled_back.assert_success("coordinated installed-current rollback");
    assert_eq!(
        install::version_info(Some(iso.install_root.clone()))
            .expect("version info after rollback")
            .install
            .current_tag
            .as_deref(),
        Some(first_tag.as_str())
    );
    let after_rollback = connect(&iso, "proof", &db).await;
    assert!(
        after_rollback
            .attach(&[spec("ic:upgrade:e", ApplicationCapability::SendOnly)])
            .await
            .ready,
        "the rolled-back selection must serve"
    );
    assert_ne!(
        iso.daemon_pid().expect("rolled-back daemon pid"),
        successor_pid,
        "rollback must drain and replace the selected daemon"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_selector_movement_fails_closed_at_resolution_and_spawn() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-movement");
    let _restore = iso.apply_env();
    let db = iso.root.join("movement.db");
    let layout = iso.layout();
    let tag = iso.tag.clone();

    let client = connect(&iso, "proof", &db).await;
    assert_initial_send_only_attach(&client, "ic:move:a").await;
    iso.stop_daemon();

    // The selector disappears between calls: resolution fails closed.
    std::fs::remove_file(&layout.current_path).expect("remove current selector");
    let outcome = client
        .attach(&[spec("ic:move:b", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::MissingCurrent
    );

    // The selector is replaced with a path-escaping value: refused as invalid,
    // never followed out of the trusted root.
    std::fs::write(&layout.current_path, "../escape").expect("write escaping selector");
    let outcome = client
        .attach(&[spec("ic:move:c", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::InvalidManifest
    );

    // The selector points at a version that was never installed: the authority
    // chain below the trusted root cannot be validated, so it fails closed.
    std::fs::write(&layout.current_path, "v-not-installed").expect("write unknown selector");
    let outcome = client
        .attach(&[spec("ic:move:d", ApplicationCapability::SendOnly)])
        .await;
    assert!(
        matches!(
            attach_failure(&outcome),
            DaemonBootstrapFailure::InvalidTrustedRoot
                | DaemonBootstrapFailure::UnsafeInstallAuthority
                | DaemonBootstrapFailure::InvalidManifest
                | DaemonBootstrapFailure::MissingExecutable
        ),
        "an uninstalled selector must fail closed: {outcome:?}"
    );

    // Restoring the selector restores service; movement is recoverable, not
    // permanently poisoning.
    std::fs::write(&layout.current_path, &tag).expect("restore selector");
    assert!(
        client
            .attach(&[spec("ic:move:e", ApplicationCapability::SendOnly)])
            .await
            .ready,
        "a restored selector must serve again"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_frozen_root_identity_rejects_path_replacement() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-root-identity");
    let _restore = iso.apply_env();
    let db = iso.root.join("root-identity.db");
    let client = connect(&iso, "proof", &db).await;

    let displaced = iso.root.join("displaced-install");
    std::fs::rename(&iso.install_root, &displaced).expect("move the frozen install root");
    isolation::create_owner_private_dir(&iso.install_root);
    iso.install_tag(&iso.tag, true);

    let outcome = client
        .attach(&[spec("ic:root-identity:a", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::SelectionUnstable,
        "a replacement at the same canonical root path must not inherit trust"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_hard_killed_daemon_does_not_wedge_the_selector() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-wedge");
    let _restore = iso.apply_env();
    let db = iso.root.join("wedge.db");

    let client = connect(&iso, "proof", &db).await;
    assert!(
        client
            .attach(&[spec("ic:wedge:a", ApplicationCapability::SendOnly)])
            .await
            .ready
    );
    let pid = iso.daemon_pid().expect("daemon pid");
    terminate_pid(pid);
    wait_until_gone(&iso, pid, Duration::from_secs(15));

    // Upgrade takes exclusive selector admission. A hard-killed child must not
    // leave its readiness admission wedged after process death.
    let next_tag = format!("{}-after-kill", iso.tag);
    let output = iso.run_cli(
        [
            "--json",
            "upgrade",
            "--from",
            &iso.current_binary().to_string_lossy(),
            "--version",
            &next_tag,
            "--skip-drain",
            "--force",
        ],
        Duration::from_secs(90),
    );
    output.assert_success("upgrade after a hard-killed selector client");
    assert_eq!(
        install::read_manifest(&iso.layout(), &next_tag)
            .expect("post-upgrade manifest")
            .tag,
        next_tag
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_killed_selector_client_releases_shared_admission() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-client-death");
    let _restore = iso.apply_env();
    let fixture = build_public_fixture();
    let profile = "selector_client";
    write_fixture_profile(&iso, profile);
    let delayed_marker = iso.root.join("hello-delayed");
    let admission_marker = iso.root.join("parent-admission-held");

    let mut command = iso.command_for(&fixture);
    command
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "selector-client-death")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "30000")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &delayed_marker)
        .env("TELEX_TEST_PARENT_ADMISSION_MARKER", &admission_marker)
        .arg("watcher")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut client = command.spawn().expect("spawn public selector client");

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while (!delayed_marker.is_file() || !admission_marker.is_file())
        && std::time::Instant::now() < deadline
    {
        assert!(
            client.try_wait().expect("poll selector client").is_none(),
            "selector client exited before reaching the delayed HelloAck"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        delayed_marker.is_file(),
        "spawned daemon must enter the delayed HelloAck while the parent holds admission"
    );
    assert!(
        admission_marker.is_file(),
        "selector client must report its live parent admission"
    );
    assert!(
        client
            .try_wait()
            .expect("poll delayed selector client")
            .is_none(),
        "selector client must still be waiting for the delayed HelloAck"
    );

    let mut rollback = iso.command();
    rollback
        .args(["--json", "rollback", "--version", &iso.tag, "--skip-drain"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut exclusive = rollback.spawn().expect("start exclusive rollback waiter");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        exclusive
            .try_wait()
            .expect("poll exclusive rollback waiter")
            .is_none(),
        "exclusive admission must remain blocked while the selector client holds shared admission"
    );

    client.kill().expect("kill selector client");
    let _ = client.wait();

    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = exclusive.try_wait().expect("poll released rollback waiter") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            exclusive.kill().expect("kill wedged rollback waiter");
            panic!("exclusive admission did not recover after selector client death");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        status.success(),
        "exclusive admission must complete after selector client death: {status}"
    );
    iso.stop_daemon_with_timeout(Duration::from_secs(45));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_gc_obeys_exclusive_selector_admission() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-gc-admission");
    let _restore = iso.apply_env();
    let fixture = build_public_fixture();
    let profile = "gc_admission";
    write_fixture_profile(&iso, profile);
    let stale_tag = format!("{}-stale", iso.tag);
    iso.install_tag(&stale_tag, false);
    let delayed_marker = iso.root.join("gc-hello-delayed");
    let admission_marker = iso.root.join("gc-parent-admission");

    let mut command = iso.command_for(&fixture);
    command
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "gc-admission")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "30000")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &delayed_marker)
        .env("TELEX_TEST_PARENT_ADMISSION_MARKER", &admission_marker)
        .arg("watcher")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut client = command.spawn().expect("spawn selector client");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while (!delayed_marker.is_file() || !admission_marker.is_file())
        && std::time::Instant::now() < deadline
    {
        assert!(
            client.try_wait().expect("poll selector client").is_none(),
            "selector client exited before holding admission"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(delayed_marker.is_file() && admission_marker.is_file());

    let mut gc = iso.command();
    gc.args(["--json", "gc"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut exclusive_gc = gc.spawn().expect("start gc exclusive waiter");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        exclusive_gc.try_wait().expect("poll blocked gc").is_none(),
        "gc must not snapshot/delete versions while shared selection admission is live"
    );

    client.kill().expect("kill selector client");
    let _ = client.wait();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = exclusive_gc.try_wait().expect("poll gc") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            exclusive_gc.kill().expect("kill wedged gc");
            panic!("gc did not recover after shared admission released");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(status.success(), "gc must complete after admission release");
    assert!(
        !iso.layout().versions_dir.join(stale_tag).exists(),
        "gc must remove only the stale version after taking its protected selector snapshot"
    );
    iso.stop_daemon_with_timeout(Duration::from_secs(45));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_child_lease_survives_parent_death_until_readiness() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-child-lease");
    let _restore = iso.apply_env();
    let fixture = build_public_fixture();
    let profile = "child_lease";
    write_fixture_profile(&iso, profile);
    let prior_tag = format!("{}-prior", iso.tag);
    iso.install_tag(&prior_tag, false);
    let child_marker = iso.root.join("child-admission-held");

    let mut command = iso.command_for(&fixture);
    command
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "child-lease-parent-death")
        .env("TELEX_TEST_CHILD_ADMISSION_HELD_DELAY_MS", "2000")
        .env("TELEX_TEST_CHILD_ADMISSION_HELD_MARKER", &child_marker)
        .arg("watcher")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut parent = command.spawn().expect("spawn public selector client");

    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !child_marker.is_file() && std::time::Instant::now() < deadline {
        assert!(
            parent.try_wait().expect("poll selector parent").is_none(),
            "selector parent exited before the child acquired admission"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        child_marker.is_file(),
        "spawned child must report independently held selector admission"
    );

    parent.kill().expect("kill selector parent");
    let _ = parent.wait();

    let mut rollback = iso.command();
    rollback
        .args(["--json", "rollback", "--version", &prior_tag])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut exclusive = rollback
        .spawn()
        .expect("start rollback while child admission is held");
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        exclusive
            .try_wait()
            .expect("poll rollback blocked by child")
            .is_none(),
        "parent death must not release the child's readiness admission"
    );

    let deadline = std::time::Instant::now() + Duration::from_secs(90);
    let status = loop {
        if let Some(status) = exclusive.try_wait().expect("poll rollback completion") {
            break status;
        }
        if std::time::Instant::now() >= deadline {
            exclusive.kill().expect("kill wedged rollback");
            panic!("rollback did not proceed after child readiness publication");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(
        status.success(),
        "exclusive rollback must complete after the child publishes readiness: {status}"
    );
    assert_eq!(
        std::fs::read_to_string(iso.layout().current_path)
            .expect("read current selector")
            .trim(),
        prior_tag
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_existing_peer_handshake_is_bounded() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-existing-timeout");
    let _restore = iso.apply_env();
    let fixture = build_public_fixture();
    let profile = "existing_timeout";
    write_fixture_profile(&iso, profile);
    let delayed_marker = iso.root.join("existing-hello-delayed");

    let mut starter_command = iso.command_for(&fixture);
    starter_command
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "existing-timeout-starter")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "30000")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &delayed_marker)
        .arg("watcher")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut starter = starter_command
        .spawn()
        .expect("start token-backed installed daemon");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while (iso.cap_path().is_none() || !delayed_marker.is_file())
        && std::time::Instant::now() < deadline
    {
        assert!(
            starter.try_wait().expect("poll starter client").is_none(),
            "starter client exited before the daemon published admitted capability"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        iso.cap_path().is_some() && delayed_marker.is_file(),
        "token-backed daemon must publish capability and delay HelloAck"
    );
    starter.kill().expect("stop starter client");
    let _ = starter.wait();
    std::fs::remove_file(&delayed_marker).expect("reset delayed-Hello marker");

    let mut probe = iso.command_for(&fixture);
    probe
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "existing-timeout")
        .arg("health");
    let started = std::time::Instant::now();
    let output = isolation::run_with_timeout(probe, Duration::from_secs(10));
    let elapsed = started.elapsed();
    output.assert_failure("existing-daemon delayed HelloAck");
    assert!(
        !output.timed_out,
        "the fixture process must return its bounded handshake failure"
    );
    assert!(
        elapsed < Duration::from_secs(5),
        "existing-peer handshake held admission too long: {elapsed:?}"
    );
    assert!(
        delayed_marker.is_file(),
        "the matching daemon must have accepted the connection and delayed HelloAck"
    );
    assert!(
        output.stderr.contains("timeout"),
        "the public health operation must report the bounded handshake timeout: {}",
        output.stderr
    );

    iso.stop_daemon_with_timeout(Duration::from_secs(45));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_prestarted_peer_without_admission_evidence_is_refused_before_hello() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-no-cap");
    let _restore = iso.apply_env();
    let db = iso.root.join("missing-cap-evidence.db");
    let hello_marker = iso.root.join("unexpected-hello");

    let mut daemon_command = iso.command_for(&iso.current_binary());
    daemon_command
        .env_remove(install::INSTALL_ROOT_ENV)
        .env_remove("TELEX_DAEMON_SELECTION_TOKEN")
        .env_remove("TELEX_DAEMON_SELECTION_RESULT")
        .env_remove("TELEX_DAEMON_EXECUTABLE_WITNESS_HANDLE")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "1")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &hello_marker)
        .args(["daemon", "serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut daemon = daemon_command
        .spawn()
        .expect("start matching path without bootstrap token");
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while iso.cap_path().is_none() && std::time::Instant::now() < deadline {
        assert!(
            daemon.try_wait().expect("poll manual daemon").is_none(),
            "manual daemon exited before publishing capability"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(iso.cap_path().is_some(), "manual daemon must publish cap");

    let client = connect(&iso, "proof", &db).await;
    let outcome = client
        .attach(&[spec(
            "ic:missing-cap-evidence:a",
            ApplicationCapability::SendOnly,
        )])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::ForeignDaemon
    );
    assert!(
        !hello_marker.exists(),
        "missing token-backed cap evidence must fail before any Hello reaches the daemon"
    );

    daemon.kill().expect("stop manual daemon");
    let _ = daemon.wait();
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_stale_prestarted_image_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-stale");
    let _restore = iso.apply_env();
    let db = iso.root.join("stale.db");
    let client = connect(&iso, "proof", &db).await;
    assert!(
        client
            .attach(&[spec("ic:stale:a", ApplicationCapability::SendOnly)])
            .await
            .ready
    );
    let stale_pid = iso.daemon_pid().expect("prestarted daemon pid");

    // Replace the selected target in place. The running daemon keeps the old
    // image, so its platform file identity no longer matches the selection.
    let target = iso.current_binary();
    let displaced = target.with_extension("running-image");
    let source = isolation::branch_binary();
    std::fs::rename(&target, &displaced).expect("retain the running image");
    std::fs::copy(&source, &target).expect("install a fresh copy at the same path");

    let outcome = client
        .attach(&[spec("ic:stale:b", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::ForeignDaemon,
        "a prestarted daemon running a stale image must be refused"
    );
    assert_eq!(
        iso.daemon_pid(),
        Some(stale_pid),
        "authentication failure must not launch another daemon beside the stale peer"
    );
    std::fs::remove_file(&target).expect("remove replacement selected image");
    std::fs::rename(&displaced, &target).expect("restore admitted running image pathname");
    iso.stop_daemon_with_executable(&target);
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_stale_prestarted_image_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-stale");
    let _restore = iso.apply_env();
    let db = iso.root.join("stale.db");
    let client = connect(&iso, "proof", &db).await;
    assert!(
        client
            .attach(&[spec("ic:stale:a", ApplicationCapability::SendOnly)])
            .await
            .ready
    );

    // Windows can keep the mapped image alive after its directory entry is
    // renamed. Replace the original pathname with another copy of the same
    // build: canonical path and HelloAck still match, so only the
    // token-backed startup file identity can reject the stale process before
    // Hello.
    let target = iso.current_binary();
    let displaced = target.with_extension("running-image");
    std::fs::rename(&target, &displaced).expect("rename the running image");
    std::fs::copy(isolation::branch_binary(), &target)
        .expect("replace the original executable pathname");

    let outcome = client
        .attach(&[spec("ic:stale:b", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::ForeignDaemon,
        "a replacement at the running image pathname must be refused before Hello"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_capability_record_carries_pid_reuse_evidence() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-pidreuse");
    let _restore = iso.apply_env();
    let db = iso.root.join("pidreuse.db");

    let client = connect(&iso, "proof", &db).await;
    assert!(
        client
            .attach(&[spec("ic:pid:a", ApplicationCapability::SendOnly)])
            .await
            .ready
    );
    let cap = iso.cap_json().expect("capability record");
    let pid = cap.get("server_pid").and_then(|v| v.as_u64());
    let start_time = cap.get("server_start_time").and_then(|v| v.as_u64());
    assert!(
        pid.is_some() && start_time.is_some(),
        "the capability record must carry both pid and start time so a reused \
         pid can never be mistaken for the same daemon: {cap}"
    );
    assert_eq!(
        cap.get("bootstrap_admission_version")
            .and_then(|value| value.as_u64()),
        Some(u64::from(
            telex::install::APPLICATION_BOOTSTRAP_ADMISSION_VERSION
        )),
        "InstalledCurrent child capability must record successful admission"
    );
    assert!(
        cap.get("startup_executable_file_identity").is_some(),
        "InstalledCurrent child capability must bind startup file identity"
    );

    let cap_path = iso
        .cap_path()
        .unwrap_or_else(|| iso.run_dir.join("daemon-tampered.cap"));
    let mut identity_tampered = cap.clone();
    let original_low = identity_tampered["startup_executable_file_identity"]["low"]
        .as_u64()
        .expect("startup identity low");
    identity_tampered["startup_executable_file_identity"]["low"] =
        serde_json::json!(original_low.wrapping_add(1));
    std::fs::write(
        &cap_path,
        serde_json::to_string(&identity_tampered).expect("serialize identity-tampered cap"),
    )
    .expect("write identity-tampered cap");
    let outcome = client
        .attach(&[spec(
            "ic:pid:identity-tamper",
            ApplicationCapability::SendOnly,
        )])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::ForeignDaemon,
        "cap startup identity mismatch must fail before Hello"
    );
    std::fs::write(
        &cap_path,
        serde_json::to_string(&cap).expect("serialize original cap"),
    )
    .expect("restore original cap");

    // Tamper the record so it names *this* live process with an impossible
    // start time -- a reused pid. The client must not accept it as the daemon;
    // it must fail closed or replace it, never bind to the impostor.
    iso.stop_daemon();
    let mut tampered = cap;
    tampered["server_pid"] = serde_json::json!(std::process::id());
    tampered["server_start_time"] = serde_json::json!(1u64);
    std::fs::write(
        &cap_path,
        serde_json::to_string(&tampered).expect("serialize tampered cap"),
    )
    .expect("write tampered cap");

    let outcome = client
        .attach(&[spec("ic:pid:b", ApplicationCapability::SendOnly)])
        .await;
    assert!(
        outcome.ready,
        "a stale/reused-pid capability record must never be trusted; the client \
         must fall back to spawning the selected daemon: {outcome:?}"
    );
    let fresh = iso.cap_json().expect("fresh capability record");
    assert_ne!(
        fresh.get("server_pid").and_then(|v| v.as_u64()),
        Some(u64::from(std::process::id())),
        "the fresh capability record must name the real daemon"
    );
    assert_ne!(
        fresh.get("server_start_time").and_then(|v| v.as_u64()),
        Some(1),
        "the tampered start time must not survive"
    );
}

// ----------------------------------------------------------------------------------------
// Authority: reparse/symlink escape, unsafe writability, manifest compatibility
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_reparse_or_symlink_authority_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-reparse");
    let _restore = iso.apply_env();
    let db = iso.root.join("reparse.db");

    // A trusted root reached through a reparse point / symlink is refused at
    // configuration time: the authority chain must be canonical.
    let alias = iso.root.join("install-alias");
    make_dir_link(&iso.install_root, &alias);
    let error = match ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: alias.clone(),
        },
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("a reparse-point trusted root must be refused"),
    };
    assert_eq!(
        bootstrap_failure(&error),
        DaemonBootstrapFailure::InvalidTrustedRoot
    );

    // A relative root is refused before any filesystem access.
    let error = match ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: PathBuf::from("relative/install"),
        },
    )
    .await
    {
        Err(error) => error,
        Ok(_) => panic!("a relative trusted root must be refused"),
    };
    assert_eq!(
        bootstrap_failure(&error),
        DaemonBootstrapFailure::InvalidTrustedRoot
    );

    // A versioned target that is a symlink escapes containment and is refused.
    #[cfg(unix)]
    {
        let target = iso.current_binary();
        let outside = iso.root.join("outside-telex");
        std::fs::copy(isolation::branch_binary(), &outside).expect("stage an outside image");
        std::fs::remove_file(&target).expect("remove the versioned target");
        std::os::unix::fs::symlink(&outside, &target).expect("link the versioned target out");
        let client = ApplicationClient::connect_with_daemon(
            config("proof", &db),
            ApplicationDaemonBootstrap::InstalledCurrent {
                trusted_root: iso.trusted_root(),
            },
        )
        .await
        .expect("configuration still succeeds; resolution fails at use");
        let outcome = client
            .attach(&[spec("ic:reparse:a", ApplicationCapability::SendOnly)])
            .await;
        assert_eq!(
            attach_failure(&outcome),
            DaemonBootstrapFailure::UnsafeInstallAuthority
        );
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_foreign_writable_authority_is_refused() {
    use std::os::unix::fs::PermissionsExt;

    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-writable");
    let _restore = iso.apply_env();
    let db = iso.root.join("writable.db");

    let client = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .expect("configuration succeeds while the authority chain is safe");
    std::fs::set_permissions(&iso.root, std::fs::Permissions::from_mode(0o777))
        .expect("make a frozen-policy ancestor world-writable");
    let outcome = client
        .attach(&[spec("ic:writable:a", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::UnsafeInstallAuthority
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_foreign_writable_authority_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-writable");
    let _restore = iso.apply_env();
    let db = iso.root.join("writable.db");

    let client = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::InstalledCurrent {
            trusted_root: iso.trusted_root(),
        },
    )
    .await
    .expect("configuration succeeds while the authority chain is safe");

    // Grant the world-scoped `Everyone` SID write access on the version
    // directory's parent after the policy is frozen, so per-connection
    // resolution must revalidate the complete authority chain.
    let mut command = std::process::Command::new("icacls");
    command
        .arg(&iso.root)
        .arg("/grant")
        .arg("*S-1-1-0:(OI)(CI)(F)")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let granted = isolation::run_with_timeout(command, Duration::from_secs(30));
    granted.assert_success("granting Everyone write on the version directory");

    let outcome = client
        .attach(&[spec("ic:writable:a", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::UnsafeInstallAuthority
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_incompatible_manifest_metadata_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-manifest");
    let _restore = iso.apply_env();
    let db = iso.root.join("manifest.db");
    let tag = iso.tag.clone();
    let client = connect(&iso, "proof", &db).await;

    // Protocol skew is a compatibility failure.
    write_manifest(&iso, &tag, |manifest| manifest.protocol_major += 1);
    let outcome = client
        .attach(&[spec("ic:manifest:a", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest
    );

    // A schema range this build cannot serve is a compatibility failure.
    write_manifest(&iso, &tag, |manifest| {
        manifest.protocol_major -= 1;
        manifest.schema_min = install::SUPPORTED_SCHEMA_MAX + 5;
        manifest.schema_max = install::SUPPORTED_SCHEMA_MAX + 9;
    });
    let outcome = client
        .attach(&[spec("ic:manifest:b", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest
    );

    // A missing required capability is a compatibility failure.
    write_manifest(&iso, &tag, |manifest| {
        manifest.schema_min = install::SUPPORTED_SCHEMA_MIN;
        manifest.schema_max = install::SUPPORTED_SCHEMA_MAX;
        manifest.required_capabilities.clear();
    });
    let outcome = client
        .attach(&[spec("ic:manifest:c", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest
    );

    // Missing build identity forfeits the HelloAck build binding: an
    // incomplete manifest, not a compatibility skew.
    write_manifest(&iso, &tag, |manifest| {
        manifest.required_capabilities = telex::daemon_ipc::REQUIRED_CAPABILITIES
            .iter()
            .map(|capability| (*capability).to_string())
            .collect();
        manifest.build_id = install::UNKNOWN_BUILD_ID.to_string();
    });
    let outcome = client
        .attach(&[spec("ic:manifest:d", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::InvalidManifest
    );

    // A manifest that binds a different tag is foreign, not skewed.
    write_manifest(&iso, &tag, |manifest| {
        manifest.build_id = install::BUILD_ID.to_string();
        manifest.tag = format!("{}-other", manifest.tag);
    });
    let outcome = client
        .attach(&[spec("ic:manifest:e", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::InvalidManifest
    );

    // Restoring a strict, matching manifest restores service.
    write_manifest(&iso, &tag, |manifest| manifest.tag = tag.clone());
    assert!(
        client
            .attach(&[spec("ic:manifest:f", ApplicationCapability::SendOnly)])
            .await
            .ready,
        "a strict, matching manifest must serve"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_child_rejects_mismatched_build_before_readiness() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-child-build-mismatch");
    let _restore = iso.apply_env();
    let db = iso.root.join("child-build-mismatch.db");
    let tag = iso.tag.clone();

    write_manifest(&iso, &tag, |manifest| {
        manifest.build_id = "different-nonempty-build".to_string();
    });
    let client = connect(&iso, "proof", &db).await;
    let outcome = client
        .attach(&[spec(
            "ic:child-build-mismatch:a",
            ApplicationCapability::SendOnly,
        )])
        .await;
    assert!(
        !outcome.ready,
        "a child whose compiled build does not match the manifest must fail"
    );
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest,
        "child admission rejection must preserve its typed bootstrap failure"
    );
    assert!(
        iso.cap_path().is_none(),
        "a mismatched child must not publish capability or readiness"
    );
    assert!(
        !iso.daemon_running(),
        "a mismatched child must not remain serving"
    );
}

#[cfg(windows)]
#[test]
fn incomplete_installed_current_isolation_drops_without_a_second_panic() {
    let iso = Isolation::new_empty("ic-incomplete-drop");
    assert!(
        !iso.stop_daemon_best_effort(),
        "an incomplete install has no verified executable authority for teardown"
    );
    drop(iso);
}

#[cfg(any(windows, target_os = "macos"))]
fn released_v021_asset() -> (&'static str, &'static str) {
    #[cfg(windows)]
    return (
        "telex-v0.2.1-x86_64-pc-windows-msvc.zip",
        "f5ffdaaa252d21edeb10d086a34bdcc67327b96db541e422ea725458d33090d0",
    );
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return (
        "telex-v0.2.1-aarch64-apple-darwin.tar.gz",
        "07ab2088645363716c1fa826aa877866e7b3195f155ac8463c973cd2c5256f0f",
    );
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    return (
        "telex-v0.2.1-x86_64-apple-darwin.tar.gz",
        "220c49cf3924024d733d0429f2ceaa01289ac95b5eb984c30647100c50478d34",
    );
}

#[cfg(any(windows, target_os = "macos"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "required hosted proof using the architecture-matching official v0.2.1 asset"]
async fn released_v021_writer_installs_exact_candidate() {
    let _env = ENV_LOCK.lock().await;
    let released = PathBuf::from(
        std::env::var_os("TELEX_RELEASED_V021_EXE")
            .expect("TELEX_RELEASED_V021_EXE must name the verified release asset"),
    );
    let expected_head = std::env::var("TELEX_V021_EXPECTED_HEAD").expect("exact candidate head");
    let expected_tree = std::env::var("TELEX_V021_EXPECTED_TREE").expect("exact candidate tree");
    let archive_sha = std::env::var("TELEX_RELEASED_V021_ARCHIVE_SHA256")
        .expect("verified release archive digest");
    let report_path =
        PathBuf::from(std::env::var_os("TELEX_V021_PROOF_REPORT").expect("proof report path"));
    let evidence_dir = report_path.parent().expect("proof evidence directory");
    std::fs::create_dir_all(evidence_dir).expect("create proof evidence directory");
    assert!(released.is_absolute() && released.is_file());
    let (release_asset, expected_archive_sha) = released_v021_asset();
    assert_eq!(archive_sha, expected_archive_sha);
    let archive_path = PathBuf::from(
        std::env::var_os("TELEX_RELEASED_V021_ARCHIVE_PATH").expect("official archive path"),
    );
    let sidecar_path = PathBuf::from(
        std::env::var_os("TELEX_RELEASED_V021_SIDECAR_PATH").expect("official checksum path"),
    );
    let archive_observed_sha = proof_sha256(&archive_path);
    let sidecar_text = std::fs::read_to_string(&sidecar_path).expect("official checksum bytes");
    let sidecar_observed_sha = sidecar_text
        .split_whitespace()
        .next()
        .expect("official checksum value");
    assert_eq!(archive_observed_sha, expected_archive_sha);
    assert_eq!(sidecar_observed_sha, expected_archive_sha);

    let iso = Isolation::new_empty("ic-released-v021");
    let mut restore = iso.apply_env();
    let candidate = isolation::branch_binary();
    let tag = format!("v{}", env!("CARGO_PKG_VERSION"));
    let probe_counter = iso.root.join("admission-probes");
    let parent_marker = iso.root.join("parent-admission-held.marker");
    let child_marker = iso.root.join("child-admission-held.marker");
    restore.set("TELEX_TEST_ADMISSION_PROBE_COUNTER", &probe_counter);
    restore.set("TELEX_TEST_PARENT_ADMISSION_MARKER", &parent_marker);
    restore.set("TELEX_TEST_CHILD_ADMISSION_HELD_DELAY_MS", "1");
    restore.set("TELEX_TEST_CHILD_ADMISSION_HELD_MARKER", &child_marker);

    let mut released_version = iso.command_for(&released);
    released_version
        .env(install::LAUNCHER_GUARD_ENV, "1")
        .args(["--json", "version", "--root"])
        .arg(&iso.install_root);
    let released_version = run_released_proof_command(
        released_version,
        evidence_dir,
        "released-version",
        Duration::from_secs(30),
    );
    released_version.assert_success("released v0.2.1 version");
    let released_json: serde_json::Value =
        serde_json::from_str(&released_version.stdout).expect("released version JSON");
    assert_eq!(released_json["version"]["package_version"], "0.2.1");
    assert_eq!(
        released_json["version"]["build_id"],
        "212b76a4c586101bdc2a53264e2a4c3e2326671a"
    );

    let mut candidate_version = iso.command_for(&candidate);
    candidate_version
        .env(install::LAUNCHER_GUARD_ENV, "1")
        .args(["--json", "version", "--root"])
        .arg(&iso.install_root);
    let candidate_version = run_released_proof_command(
        candidate_version,
        evidence_dir,
        "candidate-version",
        Duration::from_secs(30),
    );
    candidate_version.assert_success("exact candidate version");
    let candidate_json: serde_json::Value =
        serde_json::from_str(&candidate_version.stdout).expect("candidate version JSON");
    assert_eq!(
        candidate_json["version"]["package_version"],
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!(candidate_json["version"]["build_id"], expected_head);
    assert_eq!(
        candidate_json["version"]["application_bootstrap_admission_version"],
        1
    );

    let mut upgrade = iso.command_for(&released);
    upgrade
        .env(install::LAUNCHER_GUARD_ENV, "1")
        .args(["--json", "upgrade", "--from"])
        .arg(&candidate)
        .args(["--version", &tag, "--root"])
        .arg(&iso.install_root)
        .args(["--skip-drain", "--force"]);
    let upgrade = run_released_proof_command(
        upgrade,
        evidence_dir,
        "released-upgrade",
        Duration::from_secs(60),
    );
    upgrade.assert_success("released v0.2.1 writer installs exact candidate");

    let manifest_path = iso
        .install_root
        .join("versions")
        .join(&tag)
        .join("manifest.json");
    let installed_candidate = iso
        .install_root
        .join("versions")
        .join(&tag)
        .join(format!("telex{}", std::env::consts::EXE_SUFFIX));
    let manifest_before = std::fs::read(&manifest_path).expect("old-writer manifest bytes");
    let manifest_mtime_before = std::fs::metadata(&manifest_path)
        .expect("old-writer manifest metadata")
        .modified()
        .expect("old-writer manifest mtime");
    let manifest_identity_before = platform_file_identity(&manifest_path);
    let manifest_sha_before = proof_sha256(&manifest_path);
    let manifest_json: serde_json::Value =
        serde_json::from_slice(&manifest_before).expect("old-writer manifest JSON");
    std::fs::write(
        evidence_dir.join("old-writer-manifest.json"),
        &manifest_before,
    )
    .expect("retain the genuine old-writer manifest");
    assert!(
        manifest_json
            .get("application_bootstrap_admission_version")
            .is_none(),
        "the official v0.2.1 writer must produce the compatibility shape"
    );
    assert_eq!(manifest_json["package_version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest_json["build_id"], expected_head);
    for (manifest_key, candidate_key) in [
        ("schema_min", "supported_schema_min"),
        ("schema_max", "supported_schema_max"),
    ] {
        assert_eq!(
            manifest_json[manifest_key],
            candidate_json["version"][candidate_key]
        );
    }
    assert_eq!(
        manifest_json["protocol_major"],
        candidate_json["daemon_metadata"]["protocol_version"]["major"]
    );
    assert_eq!(
        manifest_json["protocol_minor"],
        candidate_json["daemon_metadata"]["protocol_version"]["minor"]
    );
    assert_eq!(
        manifest_json["required_capabilities"],
        candidate_json["daemon_metadata"]["required_capabilities"]
    );
    assert_eq!(
        std::fs::canonicalize(manifest_json["binary"].as_str().expect("manifest target")).unwrap(),
        std::fs::canonicalize(&installed_candidate).unwrap()
    );
    let current_path = iso.layout().current_path;
    let selector_content_before = std::fs::read_to_string(&current_path).expect("selector bytes");
    assert_eq!(selector_content_before.trim(), tag);
    let selector_identity = platform_file_identity(&current_path);
    let frozen_root = std::fs::canonicalize(&iso.install_root).expect("frozen absolute root");
    let frozen_root_identity = platform_file_identity(&frozen_root);
    let installed_identity_before = platform_file_identity(&installed_candidate);
    let installed_canonical_before =
        std::fs::canonicalize(&installed_candidate).expect("canonical installed target");
    let installed_sha_before = proof_sha256(&installed_candidate);
    assert_eq!(
        std::fs::read(&installed_candidate).expect("installed candidate bytes"),
        std::fs::read(&candidate).expect("exact candidate bytes")
    );

    let fixture = build_public_fixture();
    let mut attach = iso.command_for(&fixture);
    attach
        .env("TELEX_FIXTURE_TRUSTED_ROOT", &frozen_root)
        .env("TELEX_FIXTURE_RUN_ID", "released-v021-ci");
    #[cfg(windows)]
    attach.arg("attach");
    #[cfg(target_os = "macos")]
    {
        write_fixture_profile(&iso, "released_v021");
        attach
            .env("TELEX_FIXTURE_BACKEND", "released_v021")
            .arg("watcher");
    }
    let attach = run_released_proof_command(
        attach,
        evidence_dir,
        "public-attach",
        Duration::from_secs(180),
    );
    attach.assert_success("public Application Client attach through released writer");
    #[cfg(windows)]
    assert!(attach.stdout.contains("attach=ready"));
    #[cfg(target_os = "macos")]
    assert!(attach.stdout.contains("attendance=send-only"));
    assert!(attach.stdout.contains("probe-result=ok"));
    #[cfg(target_os = "macos")]
    let structured_receipt = |prefix: &str| -> serde_json::Value {
        serde_json::from_str(
            attach
                .stdout
                .lines()
                .find_map(|line| line.strip_prefix(prefix))
                .expect("public structured sender receipt"),
        )
        .expect("parse public structured sender receipt")
    };
    #[cfg(target_os = "macos")]
    let sender_health = structured_receipt("sender-health=");
    #[cfg(target_os = "macos")]
    let sender_operation = structured_receipt("sender-operation=");
    #[cfg(target_os = "macos")]
    {
        assert_eq!(sender_health["registered"], true);
        assert_eq!(sender_health["sender_ready"], true);
        assert_eq!(sender_health["receive_ready"], false);
        assert_eq!(sender_health["attended_but_deaf"], false);
        assert_eq!(sender_health["pending_unconsumed"], 0);
        assert_eq!(sender_health["inbound_actionable"], 0);
        assert_eq!(
            sender_operation["send"]["axes"]["durable_acceptance"],
            "Accepted"
        );
        assert!(sender_operation["send"]["message_id"]
            .as_i64()
            .is_some_and(|id| id > 0));
        assert_eq!(sender_operation["replay"]["replayed"], true);
        assert_eq!(
            sender_operation["send"]["message_id"],
            sender_operation["replay"]["message_id"]
        );
        assert_eq!(sender_operation["recovery"]["classification"], "Recorded");
        assert!(sender_operation["send"]["axes"]["occupied_at_acceptance"].is_boolean());
        for connection in ["firstConnection", "reconnection"] {
            for field in ["logical_store_id", "runtime_id"] {
                assert!(sender_operation[connection][field]
                    .as_str()
                    .is_some_and(|id| !id.is_empty()));
            }
        }
        assert_eq!(
            sender_operation["firstConnection"]["logical_store_id"],
            sender_operation["reconnection"]["logical_store_id"]
        );
        assert_ne!(
            sender_operation["firstConnection"]["runtime_id"],
            sender_operation["reconnection"]["runtime_id"]
        );
    }
    let frozen_root_identity_after = platform_file_identity(&frozen_root);
    let selector_identity_after = platform_file_identity(&current_path);
    let selector_content_after =
        std::fs::read_to_string(&current_path).expect("selector after admission");
    let installed_identity_after = platform_file_identity(&installed_candidate);
    let installed_sha_after = proof_sha256(&installed_candidate);
    let installed_canonical_after =
        std::fs::canonicalize(&installed_candidate).expect("canonical target after admission");
    assert_eq!(frozen_root_identity_after, frozen_root_identity);
    assert_eq!(selector_identity_after, selector_identity);
    assert_eq!(selector_content_after, selector_content_before);
    assert_eq!(installed_identity_after, installed_identity_before);
    assert_eq!(installed_sha_after, installed_sha_before);
    assert_eq!(installed_sha_after, proof_sha256(&candidate));
    assert_eq!(installed_canonical_after, installed_canonical_before);

    assert_eq!(
        std::fs::read(&manifest_path).expect("manifest bytes after admission"),
        manifest_before
    );
    let manifest_mtime_after = std::fs::metadata(&manifest_path)
        .expect("manifest metadata after admission")
        .modified()
        .expect("manifest mtime after admission");
    let manifest_identity_after = platform_file_identity(&manifest_path);
    let manifest_sha_after = proof_sha256(&manifest_path);
    assert_eq!(manifest_mtime_after, manifest_mtime_before);
    assert_eq!(manifest_identity_after, manifest_identity_before);
    assert_eq!(
        std::fs::read_to_string(&probe_counter)
            .expect("admission probe counter")
            .lines()
            .count(),
        1
    );
    assert!(parent_marker.is_file());
    assert!(child_marker.is_file());

    let cap_path = iso.cap_path().expect("admitted capability record");
    let cap = iso.cap_json().expect("capability JSON");
    assert_eq!(cap["bootstrap_admission_version"], 1);
    assert!(cap["startup_executable_file_identity"].is_object());
    let daemon_pid = cap["server_pid"].as_u64().expect("daemon pid");
    let daemon_start_time = cap["server_start_time"]
        .as_u64()
        .expect("daemon start time");
    iso.stop_daemon_with_executable(&installed_candidate);

    #[cfg(windows)]
    let volume_root = iso
        .root
        .ancestors()
        .last()
        .expect("proof volume root")
        .to_path_buf();
    #[cfg(windows)]
    assert_eq!(iso.root.parent(), Some(volume_root.as_path()));
    let commands: BTreeMap<_, serde_json::Value> = [
        "released-version",
        "candidate-version",
        "released-upgrade",
        "public-attach",
    ]
    .into_iter()
    .map(|name| {
        let bytes = std::fs::read(evidence_dir.join(format!("{name}.metadata.json")))
            .expect("command metadata bytes");
        (
            name,
            serde_json::from_slice(&bytes).expect("command metadata JSON"),
        )
    })
    .collect();
    let report = serde_json::json!({
        "schemaVersion": 2,
        "result": "pass",
        "source": { "commit": expected_head, "tree": expected_tree },
        "host": {
            "os": std::env::var("TELEX_V021_HOST_OS").expect("host OS receipt"),
            "architecture": std::env::var("TELEX_V021_HOST_ARCH").expect("host architecture receipt"),
            "sdk": std::env::var("TELEX_V021_HOST_SDK").expect("host SDK receipt"),
        },
        "artifact": {
            "name": std::env::var("TELEX_V021_ARTIFACT_NAME").expect("artifact name"),
            "runId": std::env::var("GITHUB_RUN_ID").ok(),
            "attempt": std::env::var("GITHUB_RUN_ATTEMPT").ok(),
            "job": std::env::var("GITHUB_JOB").ok(),
            "report": "report.json",
        },
        "commands": commands,
        "candidate": {
            "commit": expected_head,
            "packageVersion": candidate_json["version"]["package_version"],
            "buildId": candidate_json["version"]["build_id"],
            "executable": candidate.display().to_string(),
            "sha256": proof_sha256(&candidate),
            "installedExecutable": installed_candidate.display().to_string(),
            "installedSha256": proof_sha256(&installed_candidate),
            "installedFileIdentity": installed_identity_before,
        },
        "releasedWriter": {
            "release": "https://github.com/lossyrob/telex/releases/tag/v0.2.1",
            "tag": "v0.2.1",
            "commit": "212b76a4c586101bdc2a53264e2a4c3e2326671a",
            "asset": release_asset,
            "assetSha256": archive_sha,
            "archiveFileSha256": archive_observed_sha,
            "sidecarObservedSha256": sidecar_observed_sha,
            "sidecarFileSha256": proof_sha256(&sidecar_path),
            "reportedBuildId": released_json["version"]["build_id"],
            "executable": released.display().to_string(),
            "executableSha256": proof_sha256(&released),
        },
        "isolation": {
            "executionRoot": iso.root.display().to_string(),
            "executionRootParentIsVolumeRoot": cfg!(windows),
            "platform": std::env::consts::OS,
            "architecture": std::env::consts::ARCH,
            "frozenCanonicalTrustedRoot": frozen_root,
            "frozenRootIdentity": frozen_root_identity,
            "selectorIdentity": selector_identity,
            "telexHome": iso.home.display().to_string(),
            "runDir": iso.run_dir.display().to_string(),
            "db": iso.db_path.display().to_string(),
            "installRoot": iso.install_root.display().to_string(),
            "stateDirectory": iso.state_dir.display().to_string(),
            "localAppData": cfg!(windows).then(|| iso.state_dir.display().to_string()),
            "parentAclMutation": false,
            "workstationState": false,
            "sharedDb": false,
            "userInstall": false,
            "rootDisposition": "retained for ephemeral runner teardown",
        },
        "oldWriterManifest": {
            "path": manifest_path.display().to_string(),
            "tag": tag,
            "packageVersion": manifest_json["package_version"],
            "buildId": manifest_json["build_id"],
            "admissionFieldPresent": false,
            "sha256Before": manifest_sha_before,
            "sha256After": manifest_sha_after,
            "mtimeUnchanged": true,
            "fileIdentityBefore": manifest_identity_before,
            "fileIdentityAfter": manifest_identity_after,
            "mtimeBeforeUnixNanoseconds": manifest_mtime_before.duration_since(std::time::UNIX_EPOCH).expect("manifest mtime after epoch").as_nanos().to_string(),
            "mtimeAfterUnixNanoseconds": manifest_mtime_after.duration_since(std::time::UNIX_EPOCH).expect("manifest mtime after epoch").as_nanos().to_string(),
            "bytesUnchanged": true,
            "rawManifestEvidence": "old-writer-manifest.json",
            "manifest": manifest_json,
        },
        "bindings": {
            "root": {
                "canonicalPath": frozen_root,
                "identityBefore": frozen_root_identity,
                "identityAfter": frozen_root_identity_after,
            },
            "selector": {
                "tag": tag,
                "contentBefore": selector_content_before,
                "contentAfter": selector_content_after,
                "identityBefore": selector_identity,
                "identityAfter": selector_identity_after,
            },
            "target": {
                "canonicalPathBefore": installed_canonical_before,
                "canonicalPathAfter": installed_canonical_after,
                "identityBefore": installed_identity_before,
                "identityAfter": installed_identity_after,
                "sha256Before": installed_sha_before,
                "sha256After": installed_sha_after,
            },
        },
        "runtimeProof": {
            "preSpawnProbeCount": 1,
            "parentAdmissionObserved": true,
            "childAdmissionObserved": true,
            "capPath": cap_path.display().to_string(),
            "capBootstrapAdmissionVersion": cap["bootstrap_admission_version"],
            "capStartupExecutableFileIdentity": cap["startup_executable_file_identity"],
            "capServerPid": daemon_pid,
            "capServerStartTime": daemon_start_time,
            "publicAttachReady": cfg!(windows),
            "publicWatcherProbeReady": cfg!(target_os = "macos"),
            "publicStdoutFile": "public-attach.stdout.txt",
            "publicStdoutSha256": proof_sha256(&evidence_dir.join("public-attach.stdout.txt")),
            "daemonExited": true,
        },
    });
    #[cfg(target_os = "macos")]
    let report = {
        let mut report = report;
        report["runtimeProof"]["senderHealth"] = sender_health;
        report["runtimeProof"]["senderOperation"] = sender_operation;
        report
    };
    std::fs::write(
        report_path,
        serde_json::to_vec_pretty(&report).expect("serialize proof report"),
    )
    .expect("write proof report");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_accepts_v021_writer_missing_admission_after_exact_probe() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-v021-manifest");
    let mut restore = iso.apply_env();
    let db = iso.root.join("v021-manifest.db");
    let tag = iso.tag.clone();
    let manifest_path = remove_manifest_admission_field(&iso, &tag);
    let bytes_before = std::fs::read(&manifest_path).expect("read legacy-shaped manifest");
    let metadata_before = std::fs::metadata(&manifest_path).expect("legacy manifest metadata");
    let modified_before = metadata_before.modified().expect("legacy manifest mtime");
    let identity_before = platform_file_identity(&manifest_path);
    let probe_counter = iso.root.join("admission-probes");
    restore.set("TELEX_TEST_ADMISSION_PROBE_COUNTER", &probe_counter);

    let first = connect(&iso, "proof", &db).await;
    assert!(
        first
            .attach(&[spec("ic:v021-manifest:a", ApplicationCapability::SendOnly,)])
            .await
            .ready,
        "the exact candidate probe must complete an absent v0.2.1-written field in memory"
    );
    let first_pid = iso.daemon_pid().expect("first admitted daemon pid");
    let second = connect(&iso, "proof", &db).await;
    assert!(
        second
            .attach(&[spec("ic:v021-manifest:b", ApplicationCapability::SendOnly,)])
            .await
            .ready
    );
    assert_eq!(
        iso.daemon_pid(),
        Some(first_pid),
        "matching prestarted reuse must retain complete runtime admission evidence"
    );

    assert_eq!(
        std::fs::read_to_string(&probe_counter)
            .expect("probe counter")
            .lines()
            .count(),
        1,
        "one process must singleflight/cache the exact successful probe"
    );
    assert_eq!(
        std::fs::read(&manifest_path).expect("manifest after compatibility completion"),
        bytes_before,
        "compatibility completion must never rewrite the immutable manifest"
    );
    assert_eq!(
        std::fs::metadata(&manifest_path)
            .expect("manifest metadata after completion")
            .modified()
            .expect("manifest mtime after completion"),
        modified_before,
        "compatibility completion must preserve manifest mtime"
    );
    assert_eq!(
        platform_file_identity(&manifest_path),
        identity_before,
        "compatibility completion must preserve manifest file identity"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installed_current_missing_admission_probe_is_cross_process_serialized() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-v021-cross-process");
    let _restore = iso.apply_env();
    let tag = iso.tag.clone();
    let manifest_path = remove_manifest_admission_field(&iso, &tag);
    let manifest_before = std::fs::read(&manifest_path).expect("legacy-shaped manifest");
    let fixture = build_public_fixture();
    let profile = "v021_cross_process";
    write_fixture_profile(&iso, profile);
    let (_, backend_profile) =
        telex::profiles::resolve(Some(profile), None).expect("resolve fixture profile");
    drop(
        telex::profiles::build(&backend_profile, None)
            .await
            .expect("initialize fixture store before concurrent processes"),
    );

    let mut first = iso.command_for(&fixture);
    first
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "v021-cross-process-a")
        .arg("attach");
    let mut second = iso.command_for(&fixture);
    second
        .env("TELEX_FIXTURE_TRUSTED_ROOT", iso.trusted_root())
        .env("TELEX_FIXTURE_BACKEND", profile)
        .env("TELEX_FIXTURE_RUN_ID", "v021-cross-process-b")
        .arg("attach");
    let first_run =
        std::thread::spawn(move || isolation::run_with_timeout(first, Duration::from_secs(180)));
    let second_run =
        std::thread::spawn(move || isolation::run_with_timeout(second, Duration::from_secs(180)));
    first_run
        .join()
        .expect("join first compatibility process")
        .assert_success("first compatibility process");
    second_run
        .join()
        .expect("join second compatibility process")
        .assert_success("second compatibility process");
    assert_eq!(
        std::fs::read(&manifest_path).expect("manifest after concurrent probes"),
        manifest_before,
        "cross-process compatibility probes must leave the manifest byte-identical"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn missing_admission_drain_requires_the_selected_callers_own_metadata() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-drain-evidence");
    let _restore = iso.apply_env();
    iso.install_tag("prior", false);
    let path = remove_manifest_admission_field(&iso, &iso.tag);
    let original = std::fs::read(&path).unwrap();
    let mut changed: serde_json::Value = serde_json::from_slice(&original).unwrap();
    changed["build_id"] = serde_json::json!("different-build");
    std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
    let rollback = || {
        iso.run_cli(
            ["--json", "rollback", "--version", "prior"],
            Duration::from_secs(15),
        )
    };
    let selected = iso.current_binary();
    let result = rollback();
    assert_eq!(result.code, Some(1), "{result:?}");
    assert!(
        result
            .stderr
            .contains("validate selected predecessor before drain"),
        "{result:?}"
    );
    assert_eq!(iso.current_binary(), selected);

    std::fs::write(&path, &original).unwrap();
    rollback().assert_success("the exact selected caller can switch away from a legacy manifest");
    assert_ne!(iso.current_binary(), selected);
    assert_eq!(std::fs::read(path).unwrap(), original);
    assert!(iso.cap_path().is_none());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_refuses_missing_admission_when_probe_version_disagrees() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-probe-mismatch");
    let _restore = iso.apply_env();
    write_manifest(&iso, &iso.tag, |manifest| {
        manifest.package_version.push_str("+mismatch");
    });
    let path = remove_manifest_admission_field(&iso, &iso.tag);
    let before = std::fs::read(&path).unwrap();
    let client = connect(&iso, "proof", &iso.root.join("mismatch.db")).await;
    let outcome = client
        .attach(&[spec("ic:probe:mismatch", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest
    );
    assert!(iso.cap_path().is_none());
    assert_eq!(std::fs::read(path).unwrap(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_rejects_legacy_daemon_without_admission_support() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-legacy-admission");
    let _restore = iso.apply_env();
    let db = iso.root.join("legacy-admission.db");
    let tag = iso.tag.clone();

    write_manifest(&iso, &tag, |manifest| {
        manifest.application_bootstrap_admission_version = 0;
    });
    let client = connect(&iso, "proof", &db).await;
    let outcome = client
        .attach(&[spec(
            "ic:legacy-admission:a",
            ApplicationCapability::SendOnly,
        )])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::IncompatibleManifest
    );
    assert!(
        iso.cap_path().is_none(),
        "a legacy daemon must be refused before capability publication"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_executable_file_identity_change_is_refused() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-identity");
    let _restore = iso.apply_env();
    let db = iso.root.join("identity.db");

    // The pinned development/test seam captures the platform file identity of
    // its target when the policy is frozen.
    let pinned_dir = iso.root.join("pinned");
    isolation::create_owner_private_dir(&pinned_dir);
    let pinned = pinned_dir.join(install::exe_name());
    std::fs::copy(isolation::branch_binary(), &pinned).expect("stage the pinned target");

    let client = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::ExactExecutable {
            executable: pinned.clone(),
        },
    )
    .await
    .expect("pinned exact-executable configuration");
    assert!(
        client
            .attach(&[spec("ic:identity:a", ApplicationCapability::SendOnly)])
            .await
            .ready,
        "the pinned target must serve"
    );
    iso.stop_daemon_with_executable(&pinned);

    // Replace the target so its platform file identity changes.
    let displaced = pinned.with_extension("original-image");
    std::fs::rename(&pinned, &displaced).expect("retain the original pinned file identity");
    std::fs::copy(isolation::branch_binary(), &pinned).expect("re-stage the pinned target");

    let outcome = client
        .attach(&[spec("ic:identity:b", ApplicationCapability::SendOnly)])
        .await;
    assert!(
        matches!(
            attach_failure(&outcome),
            DaemonBootstrapFailure::ExecutableIdentityMismatch
                | DaemonBootstrapFailure::ForeignDaemon
        ),
        "a replaced pinned target must fail closed: {outcome:?}"
    );
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_executable_fresh_policy_refuses_stale_running_image() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("exact-stale-running");
    let _restore = iso.apply_env();
    let db = iso.root.join("exact-stale-running.db");
    let pinned_dir = iso.root.join("pinned-stale-running");
    isolation::create_owner_private_dir(&pinned_dir);
    let pinned = pinned_dir.join(install::exe_name());
    std::fs::copy(isolation::branch_binary(), &pinned).expect("stage pinned target");

    let first = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::ExactExecutable {
            executable: pinned.clone(),
        },
    )
    .await
    .expect("first exact policy");
    assert!(
        first
            .attach(&[spec("ic:exact-stale:a", ApplicationCapability::SendOnly,)])
            .await
            .ready
    );

    let displaced = pinned.with_extension("running-image");
    std::fs::rename(&pinned, &displaced).expect("rename running exact image");
    std::fs::copy(isolation::branch_binary(), &pinned).expect("replace exact executable pathname");
    let fresh = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::ExactExecutable {
            executable: pinned.clone(),
        },
    )
    .await
    .expect("fresh exact policy over replacement");
    let outcome = fresh
        .attach(&[spec("ic:exact-stale:b", ApplicationCapability::SendOnly)])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::ForeignDaemon,
        "fresh exact policy must reject the stale mapped peer before Hello"
    );
    drop(fresh);
    std::fs::remove_file(&pinned).expect("remove replacement exact image");
    std::fs::rename(&displaced, &pinned).expect("restore admitted exact image pathname");
    iso.stop_daemon_with_executable(&pinned);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn exact_executable_authority_change_is_refused_on_reconnect() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("exact-authority");
    let _restore = iso.apply_env();
    let db = iso.root.join("exact-authority.db");
    let pinned_dir = iso.root.join("pinned-authority");
    isolation::create_owner_private_dir(&pinned_dir);
    let pinned = pinned_dir.join(install::exe_name());
    std::fs::copy(isolation::branch_binary(), &pinned).expect("stage pinned target");
    let client = ApplicationClient::connect_with_daemon(
        config("proof", &db),
        ApplicationDaemonBootstrap::ExactExecutable { executable: pinned },
    )
    .await
    .expect("freeze safe exact executable");

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&pinned_dir, std::fs::Permissions::from_mode(0o777))
            .expect("make pinned parent foreign-writable");
    }
    #[cfg(windows)]
    {
        let mut command = std::process::Command::new("icacls");
        command
            .arg(&pinned_dir)
            .arg("/grant")
            .arg("*S-1-1-0:(OI)(CI)(W)");
        isolation::run_with_timeout(command, Duration::from_secs(30))
            .assert_success("make pinned parent foreign-writable");
    }

    let outcome = client
        .attach(&[spec(
            "ic:exact-authority:a",
            ApplicationCapability::SendOnly,
        )])
        .await;
    assert_eq!(
        attach_failure(&outcome),
        DaemonBootstrapFailure::UnsafeInstallAuthority
    );
}

// ----------------------------------------------------------------------------------------
// Foreign binder and child readiness refusal
// ----------------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_foreign_binder_is_refused_before_hello() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-foreign");
    let _restore = iso.apply_env();
    let db = iso.root.join("foreign.db");

    // Learn this environment's rendezvous, then bind it from *this* process --
    // a same-user peer that is not the selected daemon image.
    let paths = telex::daemon::DaemonPaths::current().expect("daemon paths");
    let _binder = ForeignBinder::bind(&paths);
    write_foreign_cap(&paths);

    let client = connect(&iso, "proof", &db).await;
    let outcome = client
        .attach(&[spec("ic:foreign:a", ApplicationCapability::SendOnly)])
        .await;
    let failure = attach_failure(&outcome);
    // Remove the planted record before teardown so the harness never mistakes
    // this process for the daemon it should stop.
    let _ = std::fs::remove_file(&paths.cap_path);
    assert_eq!(
        failure,
        DaemonBootstrapFailure::ForeignDaemon,
        "a same-user peer that is not the selected image must be refused \
         before any Hello is exchanged"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installed_current_child_refuses_readiness_without_a_valid_selection() {
    let _env = ENV_LOCK.lock().await;
    let iso = Isolation::new("ic-readiness");
    let _restore = iso.apply_env();

    let mut command = iso.command();
    command
        .env(BOOTSTRAP_TOKEN_ENV, "not-a-valid-selection-token")
        .args(["daemon", "serve"]);
    let output = isolation::run_with_timeout(command, Duration::from_secs(30));
    output.assert_failure("a child with an invalid selection token must refuse readiness");
    assert!(
        iso.cap_path().is_none(),
        "a refused child must not publish a capability record"
    );
    assert!(
        !iso.daemon_running(),
        "a refused child must not serve requests"
    );
}

// ----------------------------------------------------------------------------------------
// Platform helpers (isolated setup / fault induction only)
// ----------------------------------------------------------------------------------------

fn wait_until_gone(iso: &Isolation, pid: u32, timeout: Duration) {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if !isolation::process_alive(pid) {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = iso;
    panic!("daemon {pid} did not exit within the deadline");
}

fn terminate_pid(pid: u32) {
    isolation::terminate_process(pid);
}

#[cfg(unix)]
fn make_dir_link(target: &std::path::Path, link: &std::path::Path) {
    std::os::unix::fs::symlink(target, link).expect("create a symlinked install alias");
}

#[cfg(windows)]
fn make_dir_link(target: &std::path::Path, link: &std::path::Path) {
    // A directory junction is a reparse point and needs no elevation.
    let mut command = std::process::Command::new("cmd");
    command
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let output = isolation::run_with_timeout(command, Duration::from_secs(30));
    output.assert_success("creating a directory junction install alias");
}

fn write_foreign_cap(paths: &telex::daemon::DaemonPaths) {
    let start_time = telex::session_watch::capture_process_start_time(std::process::id());
    let cap = serde_json::json!({
        "instance_id": format!("foreign-{}", now_ms()),
        "admin_cap": "foreign-cap",
        "singleton_hash": paths.singleton_hash,
        "protocol_major": telex::daemon_ipc::PROTOCOL_MAJOR,
        "server_pid": std::process::id(),
        "server_start_time": start_time,
    });
    if let Some(parent) = paths.cap_path.parent() {
        std::fs::create_dir_all(parent).ok();
    }
    std::fs::write(
        &paths.cap_path,
        serde_json::to_string(&cap).expect("serialize foreign cap"),
    )
    .expect("write foreign cap");
}

#[cfg(unix)]
struct ForeignBinder {
    _listener: std::os::unix::net::UnixListener,
    path: PathBuf,
}

#[cfg(unix)]
impl ForeignBinder {
    fn bind(paths: &telex::daemon::DaemonPaths) -> Self {
        let path = PathBuf::from(paths.endpoint.display());
        let _ = std::fs::remove_file(&path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let listener =
            std::os::unix::net::UnixListener::bind(&path).expect("bind a foreign endpoint");
        let accepting = listener.try_clone().expect("clone the foreign listener");
        std::thread::spawn(move || {
            // Accept and briefly hold connections so the client reaches peer
            // authentication rather than a connection error.
            for stream in accepting.incoming() {
                match stream {
                    Ok(stream) => {
                        std::thread::sleep(Duration::from_millis(250));
                        drop(stream);
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            _listener: listener,
            path,
        }
    }
}

#[cfg(unix)]
impl Drop for ForeignBinder {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(windows)]
struct ForeignBinder {
    handle: isize,
}

#[cfg(windows)]
impl ForeignBinder {
    fn bind(paths: &telex::daemon::DaemonPaths) -> Self {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX};
        use windows_sys::Win32::System::Pipes::{
            CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
        };

        let name = paths.endpoint.display();
        let wide: Vec<u16> = std::ffi::OsStr::new(&name)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                8,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(
            handle,
            -1isize,
            "binding a foreign named pipe endpoint: {}",
            std::io::Error::last_os_error()
        );
        Self { handle }
    }
}

#[cfg(windows)]
impl Drop for ForeignBinder {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        unsafe {
            CloseHandle(self.handle);
        }
    }
}
