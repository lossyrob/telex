#![cfg(all(
    feature = "sqlite",
    any(windows, target_os = "linux", target_os = "macos")
))]

#[path = "../../tests/support/telex_isolation.rs"]
mod isolation;

#[cfg(all(windows, debug_assertions))]
#[path = "installation/guards.rs"]
mod guards;

use isolation::{run_with_timeout, CliOutput, Isolation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
#[cfg(all(windows, debug_assertions))]
use telex::daemon::test_support::{ManagedPin, ManagedProbe, VerifyError};

struct Fixture {
    isolation: Isolation,
    watcher: PathBuf,
    registry: PathBuf,
    user_home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let isolation = Isolation::with_live_leases("watcher-installation");
        let mut profile = telex::profiles::implicit_sqlite(None);
        profile.path = Some(isolation.db_path.to_string_lossy().into_owned());
        isolation.write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([("fixture".into(), profile)]),
        });
        let watcher = isolation
            .root
            .join(format!("telex-watcher{}", std::env::consts::EXE_SUFFIX));
        std::fs::copy(env!("CARGO_BIN_EXE_telex-watcher"), &watcher).unwrap();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        std::fs::copy(
            env!("CARGO_BIN_EXE_watcher_process_guard"),
            isolation.root.join("watcher_process_guard"),
        )
        .unwrap();
        #[cfg(windows)]
        let user_home = isolation.root.join("user");
        #[cfg(unix)]
        let user_home = PathBuf::from(
            std::env::var_os("TELEX_TEST_HOME_ROOT")
                .expect("set the private short TELEX_TEST_HOME_ROOT described in CONTRIBUTING.md"),
        )
        .join(&uuid::Uuid::new_v4().simple().to_string()[..8]);
        isolation::create_owner_private_dir(&user_home);
        let registry = isolation.root.join("registry.sqlite");
        Self {
            isolation,
            watcher,
            registry,
            user_home,
        }
    }

    fn process(&self, binary: &Path) -> Command {
        let mut command = self.isolation.command_for(binary);
        command
            .env("HOME", &self.user_home)
            .env("USERPROFILE", &self.user_home)
            .env("LOCALAPPDATA", &self.isolation.state_dir)
            .env_remove("TELEX_WATCHER_REGISTRY")
            .env_remove("TELEX_BOOTSTRAP_TEST_CREDENTIAL");
        command
    }

    fn parameters(&self) -> Value {
        json!({
            "Action": "create",
            "TelexExecutable": self.isolation.current_binary(),
            "WatcherExecutable": self.watcher,
            "WatcherRegistry": self.registry,
            "InstallRoot": self.isolation.install_root,
            "BackendProfile": "fixture",
            "Sender": "service:watcher/bootstrap",
            "EnvironmentNames": ["TELEX_HOME", "TELEX_CONFIG", "LOCALAPPDATA"]
        })
    }

    fn tool(&self, parameters: Value) -> CliOutput {
        self.tool_with_home(parameters, true)
    }

    fn tool_with_home(&self, parameters: Value, explicit_telex_home: bool) -> CliOutput {
        let output = run_with_timeout(
            self.tool_command(parameters, explicit_telex_home),
            Duration::from_secs(30),
        );
        assert!(!output.timed_out, "bootstrap command timed out: {output:?}");
        output
    }

    fn tool_command(&self, parameters: Value, explicit_telex_home: bool) -> Command {
        let mut command = self.process(Path::new("pwsh"));
        if !explicit_telex_home {
            command.env_remove("TELEX_HOME");
        }
        command
            .env(
                "TELEX_TEST_INSTALLATION_TOOL",
                Path::new(env!("CARGO_MANIFEST_DIR")).join("installation.ps1"),
            )
            .env("TELEX_TEST_INSTALLATION_ARGS", parameters.to_string())
            .args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                "$ErrorActionPreference='Stop'; \
                 $p=$env:TELEX_TEST_INSTALLATION_ARGS | ConvertFrom-Json -AsHashtable; \
                 try { & $env:TELEX_TEST_INSTALLATION_TOOL @p } \
                 catch { [Console]::Error.WriteLine($_.Exception.Message); exit 1 }",
            ]);
        command
    }

    fn discover(&self, explicit_telex_home: bool) -> CliOutput {
        let instructions = include_str!("../../copilot/COPILOT.md");
        let template = instructions
            .split("### Register the watch")
            .nth(1)
            .unwrap()
            .split("```powershell\n")
            .nth(1)
            .unwrap()
            .split("$groupDirectory =")
            .next()
            .unwrap();
        let mut command = self.process(Path::new("pwsh"));
        if !explicit_telex_home {
            command.env_remove("TELEX_HOME");
        }
        command.args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            &format!("{template}\n$installation | ConvertTo-Json -Depth 4"),
        ]);
        run_with_timeout(command, Duration::from_secs(30))
    }

    fn record_path(&self) -> PathBuf {
        self.isolation
            .home
            .join("watcher")
            .join("installation.json")
    }

    fn management(&self, args: &[&str]) -> Value {
        let mut command = self.process(&self.watcher);
        command
            .arg("--registry")
            .arg(&self.registry)
            .arg("--json")
            .args(args);
        let output = run_with_timeout(command, Duration::from_secs(45));
        serde_json::from_str(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"))
    }

    fn telex_watcher(&self, args: &[&str]) -> Value {
        let mut command = self.process(&self.isolation.current_binary());
        command.args(["--json", "watcher"]).args(args);
        let output = run_with_timeout(command, Duration::from_secs(120));
        let reply: Value =
            serde_json::from_str(&output.stdout).unwrap_or_else(|e| panic!("{e}: {output:?}"));
        assert_eq!(reply["ok"], output.code == Some(0), "{output:?}");
        reply
    }

    fn bundle(&self) -> PathBuf {
        use telex::bundle::{self, BundleManifest, BundleMember};
        let root = self.isolation.root.join("candidate-bundle");
        std::fs::create_dir(&root).unwrap();
        let mut members = Vec::new();
        for name in bundle::member_names() {
            let source = if name == telex::install::exe_name() {
                self.isolation.current_binary()
            } else {
                self.watcher.with_file_name(name)
            };
            let dest = root.join(name);
            std::fs::copy(source, &dest).unwrap();
            members.push(BundleMember {
                name: name.into(),
                sha256: bundle::file_sha256(&dest).unwrap(),
                build_id: telex::install::BUILD_ID.into(),
            });
        }
        let manifest = BundleManifest {
            schema_version: 1,
            build_id: telex::install::BUILD_ID.into(),
            members,
        };
        std::fs::write(
            root.join(bundle::MANIFEST_NAME),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        root
    }

    fn bundled() -> (Self, PathBuf) {
        let mut fixture = Self::new();
        let bundle = fixture.bundle();
        let mut command = fixture.process(&fixture.isolation.current_binary());
        command
            .args(["--json", "--backend", "fixture", "upgrade", "--from"])
            .arg(&bundle)
            .args(["--version", "before"]);
        run_with_timeout(command, Duration::from_secs(180)).assert_success("select initial bundle");
        fixture.watcher = fixture
            .isolation
            .current_binary()
            .parent()
            .unwrap()
            .join(telex::bundle::WATCHER_DIRECTORY)
            .join(telex::bundle::watcher_name());
        (fixture, bundle)
    }
}

#[test]
fn unset_telex_home_uses_only_the_isolated_user_home_default() {
    let fixture = Fixture::new();
    let mut probe = fixture.process(Path::new("pwsh"));
    probe.args(["-NoProfile", "-NonInteractive", "-Command", "$HOME"]);
    let home = run_with_timeout(probe, Duration::from_secs(15));
    home.assert_success("resolve PowerShell home without any state access");
    assert_eq!(
        PathBuf::from(home.stdout.trim()),
        fixture.user_home,
        "refuse bootstrap if shell home isolation did not take effect"
    );
    let config_root = fixture.user_home.join(".telex");
    isolation::create_owner_private_dir(&config_root);
    let output = fixture.tool_with_home(fixture.parameters(), false);
    output.assert_success("create default under user home when TELEX_HOME is absent");
    let record: Value = serde_json::from_str(&output.stdout).unwrap();
    assert_eq!(record["configRoot"], json!(config_root));
    assert!(config_root
        .join("watcher")
        .join("installation.json")
        .exists());
    fixture
        .discover(false)
        .assert_success("discover the companion tool under the same home without a supplied path");
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.isolation.cap_path().is_some() {
            self.isolation.stop_daemon();
        }
        std::fs::remove_dir_all(&self.user_home).expect("remove private fixture home");
        self.isolation.cleanup();
    }
}

struct Host(Child);

impl Drop for Host {
    fn drop(&mut self) {
        if self.0.try_wait().unwrap().is_none() {
            self.0.kill().expect("kill only fixture runtime");
        }
        self.0.wait().expect("reap fixture runtime");
    }
}

struct ManagedFixture(Fixture);

impl ManagedFixture {
    fn new() -> Self {
        Self::prepare(Fixture::new(), false)
    }

    fn bundled(pin: bool) -> (Self, PathBuf) {
        let (fixture, bundle) = Fixture::bundled();
        (Self::prepare(fixture, pin), bundle)
    }

    fn prepare(fixture: Fixture, pin: bool) -> Self {
        Self::with_interval(fixture, pin, 30)
    }

    fn with_interval(mut fixture: Fixture, pin: bool, seconds: u32) -> Self {
        fixture.registry = fixture
            .isolation
            .home
            .join("runtime")
            .join("managed.sqlite");
        let mut parameters = fixture.parameters();
        parameters["Managed"] = json!(true);
        parameters["PinWatcher"] = json!(pin);
        parameters["PollIntervalSeconds"] = json!(seconds);
        let output = fixture.tool(parameters);
        output.assert_success("operator prepares managed registry");
        let record: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(record["schemaVersion"], 2);
        assert!(record["managed"]["registryId"].is_string());
        assert!(fixture.registry.is_file());
        assert_eq!(
            fixture.management(&["inspect"])["result"]["value"]["state"],
            "unowned"
        );
        Self(fixture)
    }

    fn switch(&self, source: Option<&Path>) -> CliOutput {
        let mut command = self.0.process(&self.0.isolation.current_binary());
        command.args(["--json", "--backend", "fixture"]);
        if let Some(source) = source {
            command
                .arg("upgrade")
                .arg("--from")
                .arg(source)
                .args(["--version", "after"]);
        } else {
            command.args(["rollback", "--version", "before"]);
        }
        run_with_timeout(command, Duration::from_secs(300))
    }

    fn stop(&self) {
        let stopped = self.0.management(&["shutdown"]);
        assert_eq!(stopped["ok"], true, "{stopped}");
        let deadline = Instant::now() + Duration::from_secs(30);
        while self.0.management(&["inspect"])["result"]["value"]["state"] != "unowned" {
            assert!(Instant::now() < deadline, "managed owner did not stop");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for ManagedFixture {
    fn drop(&mut self) {
        if self.0.registry.is_file() && self.0.management(&["status"])["ok"] == true {
            self.stop();
        }
    }
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
#[ignore = "child process for the isolated interruption proof"]
async fn enrolled_switch_controller() {
    let Some(root) = std::env::var_os("TELEX_TEST_SWITCH_FIXTURE_ROOT") else {
        return;
    };
    let target = if std::env::var_os("TELEX_TEST_RESCUE_AFTER_COMMIT").is_some() {
        "before"
    } else {
        "after"
    };
    telex::daemon::test_support::switch_managed_fixture(Path::new(&root), target)
        .await
        .unwrap();
}

#[cfg(all(windows, debug_assertions))]
fn paused_controller(f: &Fixture, committed: bool) -> Host {
    let cut = if committed {
        "TELEX_TEST_HANDOFF_AFTER_COMMIT"
    } else {
        "TELEX_TEST_HANDOFF_BEFORE_COMMIT"
    };
    pause_switch_at(f, cut)
}

#[cfg(all(windows, debug_assertions))]
fn pause_switch_at(f: &Fixture, cut: &str) -> Host {
    switch_barrier(f, cut).0
}

#[cfg(all(windows, debug_assertions))]
fn switch_barrier(f: &Fixture, cut: &str) -> (Host, PathBuf) {
    let iso = &f.isolation;
    let marker = iso.root.join(format!("{cut}-{}", uuid::Uuid::new_v4()));
    let mut controller = Host(
        f.process(&std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "enrolled_switch_controller",
                "--nocapture",
            ])
            .env("TELEX_TEST_SWITCH_FIXTURE_ROOT", iso.trusted_root())
            .env(cut, &marker)
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(150);
    while !marker.is_file() {
        assert!(
            Instant::now() < deadline && controller.0.try_wait().unwrap().is_none(),
            "switch did not reach {cut}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    (controller, marker)
}

#[cfg(all(windows, debug_assertions))]
fn enrollment_path(iso: &Isolation) -> PathBuf {
    let hash = telex::daemon::DaemonPaths::current()
        .unwrap()
        .singleton_hash;
    iso.home
        .join("managed-runtime")
        .join(hash)
        .join("enrollment.json")
}

#[cfg(all(windows, debug_assertions))]
fn await_recovery(f: &Fixture, committed: bool) {
    // No recovery CLI, Watcher ensure, login or new client.
    let record = enrollment_path(&f.isolation);
    let deadline = Instant::now() + Duration::from_secs(100);
    loop {
        let state: Value = serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        if state["pending"].is_null()
            && state["supervisor"].is_array()
            && state["watcher"]["ready"] == true
        {
            assert_eq!(state["last_switch"]["committed"], committed);
            assert_eq!(
                state["selection"]["tag"],
                if committed { "after" } else { "before" }
            );
            break;
        }
        assert!(
            Instant::now() < deadline,
            "owner failed to recover committed={committed}"
        );
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(all(windows, debug_assertions))]
fn supervisor_command(f: &Fixture) -> Command {
    let anchor = f
        .isolation
        .layout()
        .versions_dir
        .join("before")
        .join("telex.exe");
    let mut command = f.process(&anchor);
    command
        .args([
            "--backend",
            "fixture",
            "daemon",
            "supervise",
            "--generation",
            "1",
        ])
        .stderr(Stdio::inherit())
        .stdout(Stdio::null());
    command
}

#[cfg(all(windows, debug_assertions))]
fn activate_fixture(f: &Fixture) -> Host {
    Host(supervisor_command(f).spawn().unwrap())
}

#[cfg(all(windows, debug_assertions))]
async fn start_enrolled(f: &Fixture, bundle: &Path) -> (Host, Value) {
    start_enrolled_with(f, bundle, supervisor_command(f)).await
}

#[cfg(all(windows, debug_assertions))]
fn stage_after(f: &Fixture, bundle: &Path) {
    let iso = &f.isolation;
    let mut stage = f.process(&iso.current_binary());
    stage
        .args(["--json", "--backend", "fixture", "upgrade", "--from"])
        .arg(bundle)
        .args(["--version", "after", "--no-switch"]);
    run_with_timeout(stage, Duration::from_secs(120)).assert_success("stage same-build fixture");
}

#[cfg(all(windows, debug_assertions))]
async fn start_enrolled_with(f: &Fixture, bundle: &Path, mut supervisor: Command) -> (Host, Value) {
    let iso = &f.isolation;
    stage_after(f, bundle);
    telex::daemon::test_support::enroll_managed_watcher_fixture(
        &iso.trusted_root(),
        f.record_path(),
    )
    .await
    .unwrap();
    assert_eq!(
        f.telex_watcher(&["ensure"])["error"]["code"],
        "watcher_owner_required"
    );
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["state"],
        "unowned"
    );
    let mut host = Host(supervisor.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(90);
    let original = loop {
        let observed = f.management(&["inspect"]);
        let owner = &observed["result"]["value"]["owner"];
        // The runtime can report healthy before the supervisor records its
        // authenticated launch. A switch needs both observations.
        if owner["productionReady"] == true && {
            let (status, _) = telex::daemon::test_support::fixture_service_status()
                .await
                .unwrap();
            let role = &status["managed"]["watcher"];
            role["startup_confirmed"] == true && role["runtime_id"] == owner["runtimeId"]
        } {
            break owner.clone();
        }
        assert!(
            host.0.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "{observed}"
        );
        std::thread::sleep(Duration::from_millis(250));
    };
    (host, original)
}

#[cfg(all(windows, debug_assertions))]
async fn pin_daemon() -> ManagedPin {
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let cap = telex::daemon::read_cap_file(&paths.cap_path).unwrap();
    ManagedPin::capture(&cap.instance_id, "managed")
        .await
        .unwrap()
}

#[cfg(all(windows, debug_assertions))]
async fn request_pinned(mut client: telex::daemon::DaemonClient, instance: &str) {
    use telex::daemon_ipc::{Request, Response};
    let cap = telex::daemon::read_cap_file(&client.paths.cap_path).unwrap();
    let request = Request::Status {
        store_key: None,
        detail: false,
        proof: Some(cap.admin_cap),
    };
    let response = tokio::time::timeout(Duration::from_secs(5), client.request(&request))
        .await
        .expect("fixture status timed out")
        .unwrap();
    assert!(
        matches!(response, Response::StatusReport { status } if status.instance_id == instance)
    );
}

#[cfg(all(windows, debug_assertions))]
async fn verified_successor(probe: ManagedProbe) -> ManagedPin {
    let ManagedProbe::Successor(next, client) = probe else {
        panic!("expected admitted successor");
    };
    request_pinned(client, next.instance()).await;
    *next
}

#[cfg(all(windows, debug_assertions))]
#[test]
fn enrolled_switch_daemon_only_probe_crosses_selector_settlement() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(daemon_only_selector_race());
}

#[cfg(all(windows, debug_assertions))]
async fn daemon_only_selector_race() {
    use telex::daemon::test_support::{
        enroll_managed_fixture, switch_managed_fixture, wait_fixture_ready,
    };
    let _guard = isolation::ENV_LOCK.lock().await;
    let (f, bundle) = Fixture::bundled();
    let iso = &f.isolation;
    let _env = iso.apply_env();
    stage_after(&f, &bundle);
    enroll_managed_fixture(&iso.trusted_root()).unwrap();
    let _owner = activate_fixture(&f);
    wait_fixture_ready(1, || Ok(())).await.unwrap();
    let mut pin = pin_daemon().await;

    // Park an actual poll after it read the old enrollment but before
    // shared selector admission. Do not poll it again until settlement.
    {
        let writer = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(iso.trusted_root().join(".telex-selector.lock"))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&writer).unwrap();
        // Queue the first selector attempt on the only blocking worker.
        // A sentinel behind it proves WouldBlock was observed before unlock.
        let (release, wait) = std::sync::mpsc::channel();
        let worker = tokio::task::spawn_blocking(move || wait.recv().unwrap());
        let poll = pin.probe("managed");
        tokio::pin!(poll);
        assert!(futures_util::poll!(&mut poll).is_pending());
        release.send(()).unwrap();
        worker.await.unwrap();
        tokio::task::spawn_blocking(|| ()).await.unwrap();
        assert!(futures_util::poll!(&mut poll).is_pending());
        drop(writer);
        let result = switch_managed_fixture(&iso.trusted_root(), "after")
            .await
            .unwrap();
        assert_eq!(result["authenticated"], true);
        // A selector lock timeout alone is not evidence of observing the link.
        assert!(matches!(poll.await, Err(VerifyError::Retry(e))
            if matches!(e.downcast_ref::<telex::daemon::DaemonError>(), Some(telex::daemon::DaemonError::Timeout(_)))));
    }
    let next = verified_successor(pin.probe("managed").await.unwrap()).await;
    pin.recheck_successor(&next).await.unwrap();
    iso.stop_daemon();
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_switch_observers_distinguish_first_child_from_later_restart() {
    use telex::daemon::test_support::connect_fixture;
    use telex::session_watch::{capture_process_start_time, ProcessExitWatch};

    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let record = enrollment_path(iso);
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&record).unwrap()).unwrap();
    let launching = iso.root.join("launching");
    let mut supervisor = supervisor_command(f);
    supervisor
        .env("TELEX_TEST_CHILD_BEFORE_ADMISSION_DELAY_MS", "1500")
        .env("TELEX_TEST_CHILD_BEFORE_ADMISSION_MARKER", &launching);
    let (host, _) = start_enrolled_with(f, &bundle, supervisor).await;
    std::fs::remove_file(&launching).unwrap();

    let observe_child = || async {
        let state = read();
        assert!(state["permit"].is_null() && state["pending"].is_null());
        assert_eq!(state["supervisor"][0], host.0.id());
        let child = &state["child"];
        let cap = telex::daemon::read_cap_file(&paths.cap_path).unwrap();
        assert_eq!(child["pid"], cap.server_pid.unwrap());
        assert_eq!(child["started"], cap.server_start_time.unwrap());
        assert_eq!(child["instance"], cap.instance_id);
        let watch = ProcessExitWatch::open(cap.server_pid.unwrap(), cap.server_start_time.unwrap())
            .unwrap();
        let connection = connect_fixture(&iso.install_root).await.unwrap();
        request_pinned(connection, &cap.instance_id).await;
        assert!(!watch.wait_until(Instant::now()).unwrap());
        (state, watch)
    };
    let (original, predecessor) = observe_child().await;
    let (mut early, mut missed_launch, mut late_reader) =
        (pin_daemon().await, pin_daemon().await, pin_daemon().await);
    let lock_transition = || {
        telex::platform_fs::try_acquire_owner_private_advisory_lock(
            &record.with_file_name("transition.lock"),
        )
        .unwrap()
    };
    let aborted = pause_switch_at(f, "TELEX_TEST_HANDOFF_BEFORE_DRAIN");
    let transition = lock_transition();
    assert!(matches!(
        early.probe("managed").await,
        Ok(ManagedProbe::Pending)
    ));
    drop(transition);
    drop(aborted);
    await_recovery(f, false);
    let resumed = read();
    assert_eq!(resumed["child"], original["child"]);
    assert_eq!(resumed["supervisor"], original["supervisor"]);
    assert!(resumed["permit"].is_null() && resumed["succession"].is_null());
    assert!(!predecessor.wait_until(Instant::now()).unwrap());
    let transition = lock_transition();
    assert!(matches!(early.recheck().await, Err(VerifyError::Retry(_))));
    drop(transition);
    let ManagedProbe::Current(current) = early.probe("managed").await.unwrap() else {
        panic!("aborted operation must preserve the exact predecessor");
    };
    request_pinned(current, early.instance()).await;
    // This barrier follows the authenticated maintenance ACK and exact process exit.
    // The controller still owns the switch lock, so recovery cannot publish a child.
    let controller = paused_controller(f, true);
    let drained = read();
    assert!(predecessor.wait_until(Instant::now()).unwrap());
    assert_eq!(drained["child"], original["child"]);
    assert!(drained["permit"].is_null());
    let pending = &drained["pending"];
    assert!(pending["id"].is_string());
    assert_eq!(pending["generation"], original["generation"]);
    assert_eq!(pending["target"]["tag"], "after");
    let transition = lock_transition();
    assert!(matches!(
        early.probe("managed").await,
        Ok(ManagedProbe::Pending)
    ));
    drop(transition);
    let competing = telex::daemon::test_support::guarded_fixture_start(1, || {
        panic!("start must not dispatch a second owner")
    });
    let error = tokio::time::timeout(Duration::from_secs(3), competing)
        .await
        .expect("start must not queue behind the selector writer")
        .unwrap_err();
    assert!(matches!(
        error.downcast_ref::<telex::daemon::DaemonError>(),
        Some(telex::daemon::DaemonError::Managed {
            reason: "switch_pending",
            ..
        })
    ));
    drop(controller);

    // The debug delay only opens an observation window. Check the real permit
    // and pin the process before either reader authenticates the published peer.
    let observe_launch = || async {
        let pid = loop {
            if let Some(pid) = std::fs::read_to_string(&launching)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
            {
                break pid;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        let started = capture_process_start_time(pid).unwrap();
        let watch = ProcessExitWatch::open(pid, started).unwrap();
        let state = read();
        assert_eq!(state["generation"], original["generation"]);
        assert_eq!(state["selection"], pending["target"]);
        assert_eq!(state["starts"], drained["starts"].as_u64().unwrap() + 1);
        assert_eq!(state["last_switch"]["id"], pending["id"]);
        assert_eq!(state["last_switch"]["committed"], true);
        assert!(state["pending"].is_null() && state["child"].is_null());
        assert!(state["permit"]["nonce"]
            .as_str()
            .is_some_and(|nonce| !nonce.is_empty()));
        (state, watch, started)
    };
    let (left, right) = tokio::time::timeout(Duration::from_secs(100), async {
        tokio::join!(observe_launch(), observe_launch())
    })
    .await
    .unwrap();
    assert!(left.0["permit"] == right.0["permit"]);
    assert!(matches!(
        early.connect("managed").await,
        Err(VerifyError::Retry(_))
    ));
    assert!(matches!(early.recheck().await, Err(VerifyError::Retry(_))));
    await_recovery(f, true);
    assert!(matches!(early.recheck().await, Err(VerifyError::Retry(_))));
    let (a, b) = tokio::join!(early.probe("managed"), missed_launch.probe("managed"));
    let next = verified_successor(a.unwrap()).await;
    let other = verified_successor(b.unwrap()).await;
    assert_eq!(next.instance(), other.instance());
    early.recheck_successor(&next).await.unwrap();
    request_pinned(next.connect("managed").await.unwrap(), next.instance()).await;
    next.recheck().await.unwrap();
    let ((first, first_exit), (second, second_exit)) =
        tokio::join!(observe_child(), observe_child());
    for ((launch, process, started), admitted) in [(&left, &first), (&right, &second)] {
        assert!(!process.wait_until(Instant::now()).unwrap());
        assert_eq!(admitted["child"]["pid"], process.pid());
        assert_eq!(admitted["child"]["started"], *started);
        assert_eq!(admitted["last_switch"], launch["last_switch"]);
        assert_eq!(admitted["generation"], launch["generation"]);
    }
    assert_eq!(first["child"], second["child"]);
    assert_eq!(first["child"]["instance"], next.instance());
    assert_eq!(first["succession"]["step"]["permit"], left.0["permit"]);
    assert_ne!(first["child"]["instance"], original["child"]["instance"]);

    isolation::terminate_process(first_exit.pid());
    assert!(first_exit
        .wait_until(Instant::now() + Duration::from_secs(5))
        .unwrap());
    assert!(second_exit.wait_until(Instant::now()).unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let state = read();
        if state["supervisor"].is_array()
            && state["child"].is_object()
            && state["child"] != first["child"]
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "no replacement after fixture loss"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // The new peer authenticates, but it was never the planned successor.
    let (late, _) = observe_child().await;
    assert_eq!(late["generation"], first["generation"]);
    assert_eq!(late["last_switch"], first["last_switch"]);
    assert_eq!(late["selection"], first["selection"]);
    assert_ne!(late["child"]["instance"], first["child"]["instance"]);
    assert!(matches!(
        late_reader.probe("managed").await,
        Err(VerifyError::Ended(_))
    ));
    assert!(matches!(
        early.recheck_successor(&next).await,
        Err(VerifyError::Ended(_))
    ));
    assert!(matches!(
        next.connect("managed").await,
        Err(VerifyError::Ended(_))
    ));
    assert!(matches!(next.recheck().await, Err(VerifyError::Ended(_))));
    fixture.stop();
    iso.stop_daemon();
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_switch_recovers_pair_loss_and_requires_verified_operator_repair() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let (mut host, _) = start_enrolled(f, &bundle).await;
    for committed in [false, true] {
        let mut pin = pin_daemon().await;
        let controller = paused_controller(f, committed);
        drop(host);
        drop(controller);
        let (pending, code) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        assert_eq!(code, 1);
        assert_eq!(pending["reason"], "switch_pending");
        assert!(pending["managed"]["watcher"].get("verified").is_none());
        // Model only the next native activation, never a client fallback.
        host = activate_fixture(f);
        await_recovery(f, committed);
        assert!(matches!(
            pin.probe("managed").await,
            Err(VerifyError::Ended(_))
        ));
    }
    let switch = |tag: &'static str| {
        telex::daemon::test_support::switch_managed_fixture(&iso.install_root, tag)
    };
    switch("before").await.unwrap();
    let controller = paused_controller(f, true);
    drop(host);
    drop(controller);
    let manifest = |tag: &str| iso.layout().versions_dir.join(tag).join("manifest.json");
    std::fs::write(manifest("after"), b"broken").unwrap();
    let mut stranded = activate_fixture(f);
    let deadline = Instant::now() + Duration::from_secs(20);
    while stranded.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!stranded.0.wait().unwrap().success());
    let record = enrollment_path(iso);
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&record).unwrap()).unwrap();
    assert_eq!(read()["pending"]["repair_required"], true);
    let (status, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    assert_eq!(code, 1);
    assert_eq!(status["reason"], "repair_required");
    assert_eq!(status["managed"]["enrolled_version"], "before");
    assert!(
        switch("after").await.is_err(),
        "cannot clear the broken selection"
    );
    let original = std::fs::read(manifest("before")).unwrap();
    let mut changed = original.clone();
    changed.push(b' ');
    std::fs::write(manifest("before"), changed).unwrap();
    assert!(switch("before").await.is_err(), "unverified prior manifest");
    assert_eq!(
        std::fs::read_to_string(iso.layout().current_path)
            .unwrap()
            .trim(),
        "after"
    );
    assert_eq!(read()["pending"]["repair_required"], true);
    std::fs::write(manifest("before"), original).unwrap();
    let mut stop = f.process(&iso.layout().versions_dir.join("before").join("telex.exe"));
    stop.args(["--json", "service", "stop"]);
    run_with_timeout(stop, Duration::from_secs(20)).assert_success("withdraw before repair");
    let result = switch("before").await.unwrap();
    assert_eq!(result["repaired"], true);
    assert_eq!(result["authenticated"], false);
    assert_eq!(result["desired_running"], false);
    assert_eq!(read()["selection"]["tag"], "before");
    assert!(read()["pending"].is_null());
    assert!(read()["child"].is_null());
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_offline_settlement_preserves_withdrawal_and_allows_removal() {
    let _guard = isolation::ENV_LOCK.lock().await;
    for committed in [false, true] {
        let (fixture, bundle) = ManagedFixture::bundled(false);
        let f = &fixture.0;
        let iso = &f.isolation;
        let _env = iso.apply_env();
        let (host, _) = start_enrolled(f, &bundle).await;
        fixture.stop();
        let mut pin = pin_daemon().await;
        let controller = paused_controller(f, committed);
        assert!(matches!(
            pin.probe("managed").await,
            Ok(ManagedProbe::Pending)
        ));
        drop(host);
        drop(controller);
        let pinned = iso.layout().versions_dir.join("before").join("telex.exe");
        let service = |args: &[&str]| {
            let mut command = f.process(&pinned);
            command.args(["--json", "service"]).args(args);
            run_with_timeout(command, Duration::from_secs(35))
        };
        if committed {
            service(&["stop"]).assert_success("stop after commit");
        } else {
            telex::daemon::test_support::set_fixture_intent(1, false).unwrap();
        }
        let paths = telex::daemon::DaemonPaths::current().unwrap();
        let unrelated = telex::daemon::test_support::bind_listener(&paths).unwrap();
        assert_eq!(service(&["settle"]).code, Some(1));
        drop(unrelated);
        let settled = service(&["settle"]);
        settled.assert_success("settle without reversing stop");
        assert!(matches!(
            pin.probe("managed").await,
            Err(VerifyError::Ended(_))
        ));
        let output: Value = serde_json::from_str(&settled.stdout).unwrap();
        let scope = &output["managed"];
        assert_eq!(scope["last_switch"]["committed"], committed);
        assert_eq!(scope["enabled"], committed);
        assert_eq!(scope["desired"], "stopped");
        assert_eq!(scope["watcher"]["desired"], false);
        assert_eq!(scope["generation"], 2);
        assert!(scope["supervisor_pid"].is_null());
        assert!(scope["pending_switch"].is_null());
        if committed {
            // A later damaged manifest is not an interrupted switch.
            let manifest = iso
                .layout()
                .versions_dir
                .join("after")
                .join("manifest.json");
            let bytes = std::fs::read(&manifest).unwrap();
            let backup = iso.root.join("saved-manifest");
            let repair = || service(&["repair-manifest", "--from", backup.to_str().unwrap()]);
            std::fs::write(&manifest, b"broken").unwrap();
            telex::platform_fs::write_owner_only_file_exact(&backup, b"untrusted").unwrap();
            assert_eq!(repair().code, Some(1));
            assert_eq!(std::fs::read(&manifest).unwrap(), b"broken");
            std::fs::write(&backup, &bytes).unwrap();
            repair().assert_success("restore only the approved manifest without starting it");
            assert_eq!(std::fs::read(&manifest).unwrap(), bytes);
        }
        let switch = |tag: &'static str| {
            telex::daemon::test_support::switch_managed_fixture(&iso.install_root, tag)
        };
        if !committed {
            assert_eq!(switch("after").await.unwrap()["desired_running"], false);
        }
        let result = switch("before").await.unwrap();
        assert_eq!(result["authenticated"], false);
        assert_eq!(result["reason"], "desired_stopped");
        assert_eq!(result["watcher"]["desired"], false);
        let (report, _) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        for field in [
            "generation",
            "desired",
            "enabled",
            "charged_starts",
            "restart_exhausted",
        ] {
            assert_eq!(report["managed"][field], scope[field]);
        }
        drop(telex::daemon::test_support::bind_listener(&paths).unwrap());
        if committed {
            telex::daemon::test_support::set_fixture_intent(2, false).unwrap();
        }
        telex::daemon::test_support::remove_disabled_fixture().unwrap();
        assert!(f.registry.is_file() && f.record_path().is_file());
        assert!(!iso.trusted_root().join("managed-entry.json").exists());
    }
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_pinned_entry_drains_switched_child_and_rescues_damaged_selection() {
    let _guard = isolation::ENV_LOCK.lock().await;
    for broken_watcher in [false, true] {
        let (fixture, bundle) = ManagedFixture::bundled(false);
        let f = &fixture.0;
        let iso = &f.isolation;
        let _env = iso.apply_env();
        let (mut host, _) = start_enrolled(f, &bundle).await;
        let pinned = iso.current_binary();
        let switch = |tag: &'static str| {
            telex::daemon::test_support::switch_managed_fixture(&iso.install_root, tag)
        };
        assert_eq!(switch("after").await.unwrap()["authenticated"], true);
        assert_ne!(iso.current_binary(), pinned);
        fixture.stop();
        let paths = telex::daemon::DaemonPaths::current().unwrap();
        let cap = telex::daemon::read_cap_file(&paths.cap_path).unwrap();
        let child = telex::session_watch::ProcessExitWatch::open(
            cap.server_pid.unwrap(),
            cap.server_start_time.unwrap(),
        )
        .unwrap();
        let service = |verb: &str| {
            let mut command = f.process(&pinned);
            command.args(["--json", "service", verb]);
            run_with_timeout(command, Duration::from_secs(30))
        };
        if broken_watcher {
            let mut foreign = cap.clone();
            foreign.instance_id.push_str("-foreign");
            telex::daemon::write_cap_file(&paths.cap_path, &foreign).unwrap();
            let denied = service("stop");
            telex::daemon::write_cap_file(&paths.cap_path, &cap).unwrap();
            assert_eq!(denied.code, Some(1));
            assert!(!child.wait_until(Instant::now()).unwrap());
        }
        let stopped = service(if broken_watcher { "disable" } else { "stop" });
        stopped.assert_success("original entry drains the exact switched image");
        assert_eq!(
            serde_json::from_str::<Value>(&stopped.stdout).unwrap()["server_pid"],
            cap.server_pid.unwrap()
        );
        assert!(child
            .wait_until(Instant::now() + Duration::from_secs(2))
            .unwrap());
        let deadline = Instant::now() + Duration::from_secs(10);
        while host.0.try_wait().unwrap().is_none() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(100));
        }
        let directory = iso.layout().versions_dir.join("after");
        let damaged = if broken_watcher {
            directory.join("watcher").join("telex-watcher.exe")
        } else {
            directory.join("manifest.json")
        };
        std::fs::write(&damaged, b"must not execute").unwrap();
        let (report, code) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        if broken_watcher {
            assert_eq!(code, 0);
            assert_eq!(report["reason"], "desired_stopped");
            assert_eq!(report["managed"]["watcher"]["reason"], "watcher_unverified");
        } else {
            assert_eq!(code, 1);
            assert_eq!(report["reason"], "selection_unverified");
        }
        assert!(report["managed"]["pending_switch"].is_null());
        let tool = f.record_path().with_file_name("installation.ps1");
        let saved_tool = std::fs::read(&tool).unwrap();
        std::fs::write(&tool, b"changed").unwrap();
        let denied = switch("before").await;
        std::fs::write(&tool, saved_tool).unwrap();
        assert!(
            denied.is_err(),
            "damaged verification tool needs manual repair"
        );
        let busy = std::fs::File::open(&f.registry).unwrap();
        assert!(switch("before").await.is_err(), "registry still open");
        drop(busy);
        assert_eq!(iso.current_binary(), directory.join("telex.exe"));
        if broken_watcher {
            drop(pause_switch_at(f, "TELEX_TEST_RESCUE_AFTER_COMMIT"));
            let (interrupted, _) = telex::daemon::test_support::fixture_service_status()
                .await
                .unwrap();
            assert_eq!(
                interrupted["managed"]["pending_switch"]["offline_rescue"],
                true
            );
            assert_eq!(interrupted["managed"]["pending_switch"]["target"], "before");
            assert!(
                switch("after").await.is_err(),
                "cannot substitute a different target"
            );
        }
        let restored = switch("before").await.unwrap();
        assert_eq!(restored["repaired"], true);
        assert_eq!(restored["desired_running"], false);
        assert_eq!(restored["watcher"]["desired"], false);
        assert_eq!(iso.current_binary(), pinned);
        assert_eq!(std::fs::read(damaged).unwrap(), b"must not execute");
        let (after, _) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        for field in [
            "enabled",
            "desired",
            "generation",
            "charged_starts",
            "restart_exhausted",
        ] {
            assert_eq!(report["managed"][field], after["managed"][field]);
        }
        if !broken_watcher {
            service("disable").assert_success("disable after offline rescue");
        }
        telex::daemon::test_support::remove_disabled_fixture().unwrap();
        assert!(f.registry.is_file());
    }
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_watcher_damage_does_not_take_the_daemon_offline() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, _) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let mut env = iso.apply_env();
    env.set(
        "PATH",
        std::env::join_paths(
            std::iter::once(iso.layout().bin_dir)
                .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap(),
    );
    telex::daemon::test_support::enroll_managed_watcher_fixture(
        &iso.trusted_root(),
        f.record_path(),
    )
    .await
    .unwrap();
    for (path, detail) in [
        (f.record_path(), "record"),
        (
            f.record_path().with_file_name("installation.ps1"),
            "verification_tool",
        ),
        (f.registry.clone(), "registry"),
    ] {
        let backup = path.with_extension("retained");
        std::fs::rename(&path, &backup).unwrap();
        let observed = telex::daemon::test_support::fixture_service_status().await;
        std::fs::rename(backup, path).unwrap();
        let (report, code) = observed.unwrap();
        assert_eq!(code, 0);
        assert_eq!(report["reason"], "activation_due");
        assert_eq!(report["managed"]["watcher"]["detail"], detail);
        assert_eq!(report["managed"]["watcher"]["charged_starts"], 0);
        assert!(iso.daemon_pid().is_none());
    }
    let saved = f.watcher.with_extension("retained");
    std::fs::rename(&f.watcher, &saved).unwrap();
    struct Restore<'a>(&'a Path, &'a Path);
    impl Drop for Restore<'_> {
        fn drop(&mut self) {
            std::fs::rename(self.0, self.1).unwrap();
        }
    }
    let _restore = Restore(&saved, &f.watcher);
    let check = |status: &Value| {
        let role = &status["managed"]["watcher"];
        assert_eq!(role["desired"], true);
        assert_eq!(role["verified"], false);
        assert_eq!(role["reason"], "watcher_unverified");
        assert_eq!(role["startup_confirmed"], false);
        assert_eq!(role["charged_starts"], 0);
        assert!(role["runtime_id"].is_null());
    };
    let (offline, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(offline["reason"], "activation_due");
    assert_eq!(offline["managed"]["watcher"]["detail"], "program");
    check(&offline);
    let manifest = iso.current_binary().with_file_name("manifest.json");
    let original = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, b"corrupt").unwrap();
    let refused = telex::daemon::test_support::guarded_fixture_start(1, || {
        panic!("invalid selection must not demand")
    })
    .await;
    let (damaged, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    std::fs::write(&manifest, original).unwrap();
    assert!(refused.is_err());
    assert_eq!(code, 1);
    assert_eq!(damaged["reason"], "selection_unverified");
    assert_eq!(damaged["managed"]["watcher"]["detail"], "selection");
    let mut owner = None;
    telex::daemon::test_support::guarded_fixture_start(1, || {
        owner.get_or_insert_with(|| activate_fixture(f));
        Ok(())
    })
    .await
    .unwrap();
    let (ready, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(ready["authenticated"], true);
    assert!(ready["reason"].is_null());
    check(&ready);
    let pid = iso.daemon_pid().unwrap();
    let original = std::fs::read(&manifest).unwrap();
    let mut changed = original.clone();
    changed.push(b' ');
    std::fs::write(&manifest, changed).unwrap();
    let refused = iso.run_cli(
        [
            "--json",
            "--backend",
            "fixture",
            "--address",
            "agent:unsafe",
            "attach",
        ],
        Duration::from_secs(15),
    );
    std::fs::write(&manifest, original).unwrap();
    assert_eq!(refused.code, Some(1));
    assert_eq!(
        serde_json::from_str::<Value>(&refused.stdout).unwrap()["reason"],
        "selection_unverified"
    );
    iso.run_cli(
        [
            "--backend",
            "fixture",
            "--address",
            "agent:independent",
            "attach",
        ],
        Duration::from_secs(15),
    )
    .assert_success("healthy daemon remains usable with no Watcher binary");
    let (after, _) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    check(&after);
    assert_eq!(iso.daemon_pid(), Some(pid));
    iso.stop_daemon();
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_watcher_damage_after_start_preserves_daemon_recovery() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let (_host, original) = start_enrolled(f, &bundle).await;
    let first = iso.daemon_pid().unwrap();
    let watcher = u32::try_from(original["pid"].as_u64().unwrap()).unwrap();
    let watch = telex::session_watch::ProcessExitWatch::open(
        watcher,
        telex::session_watch::capture_process_start_time(watcher).unwrap(),
    )
    .unwrap();
    let tool = f.record_path().with_file_name("installation.ps1");
    let saved = std::fs::read(&tool).unwrap();
    std::fs::write(&tool, b"unverified tool").unwrap();
    let (damaged, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    assert_eq!(code, 0);
    assert_eq!(damaged["managed"]["watcher"]["detail"], "verification_tool");
    assert_eq!(
        damaged["managed"]["watcher"]["runtime_id"],
        original["runtimeId"]
    );
    isolation::terminate_process(watcher);
    assert!(watch
        .wait_until(Instant::now() + Duration::from_secs(5))
        .unwrap());
    isolation::terminate_process(first);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (report, _) = telex::daemon::test_support::fixture_service_status()
            .await
            .unwrap();
        if report["authenticated"] == true && iso.daemon_pid().is_some_and(|pid| pid != first) {
            break;
        }
        assert!(Instant::now() < deadline, "daemon not recovered: {report}");
        std::thread::sleep(Duration::from_millis(100));
    }
    iso.run_cli(
        [
            "--backend",
            "fixture",
            "--address",
            "agent:recovered",
            "attach",
        ],
        Duration::from_secs(10),
    )
    .assert_success("messaging after loss of the optional monitor");
    let (report, code) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    let role = &report["managed"]["watcher"];
    assert_eq!(code, 0);
    assert_eq!(role["detail"], "verification_tool");
    assert_eq!(
        role["charged_starts"],
        damaged["managed"]["watcher"]["charged_starts"]
    );
    assert!(role["runtime_id"].is_null());
    std::fs::write(&tool, saved).unwrap();
    let deadline = Instant::now() + Duration::from_secs(75);
    loop {
        let inspected = f.management(&["inspect"]);
        let next = &inspected["result"]["value"]["owner"];
        if next["productionReady"] == true {
            assert_eq!(next["registryId"], original["registryId"]);
            assert_ne!(next["runtimeId"], original["runtimeId"]);
            break;
        }
        assert!(
            Instant::now() < deadline,
            "Watcher did not recover after verified restore"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    iso.stop_daemon();
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_daemon_crashes_do_not_spend_a_live_watchers_budget() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let (mut host, original) = start_enrolled(f, &bundle).await;
    let mut previous = None;
    // The first daemon may already have reached the stable window while
    // the Watcher was starting. Only terminate authenticated fixture peers.
    for _ in 0..=telex::daemon::CRASHLOOP_MAX {
        let deadline = Instant::now() + Duration::from_secs(30);
        let pid = loop {
            let (status, _) = telex::daemon::test_support::fixture_service_status()
                .await
                .unwrap();
            let role = &status["managed"]["watcher"];
            assert_eq!(role["runtime_id"], original["runtimeId"]);
            assert!(role["charged_starts"].as_u64().unwrap() <= 1);
            if status["managed"]["restart_exhausted"] == true {
                break None;
            }
            if let Some(pid) = iso.daemon_pid().filter(|p| Some(*p) != previous) {
                if status["authenticated"] == true
                    && status["managed"]["supervisor_pid"] == host.0.id()
                    && role["startup_confirmed"] == true
                {
                    break Some(pid);
                }
            }
            assert!(
                Instant::now() < deadline,
                "no authenticated replacement: {status}"
            );
            std::thread::sleep(Duration::from_millis(100));
        };
        let Some(pid) = pid else { break };
        isolation::terminate_process(pid);
        previous = Some(pid);
    }
    let deadline = Instant::now() + Duration::from_secs(20);
    while host.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(100));
    }
    let (status, _) = telex::daemon::test_support::fixture_service_status()
        .await
        .unwrap();
    assert_eq!(status["managed"]["restart_exhausted"], true);
    assert_eq!(status["managed"]["watcher"]["restart_exhausted"], false);
    assert_eq!(status["managed"]["watcher"]["startup_confirmed"], true);
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["owner"]["runtimeId"],
        original["runtimeId"]
    );
    fixture.stop();
}

#[cfg(all(windows, debug_assertions))]
#[tokio::test]
async fn enrolled_watcher_delivers_without_creators_and_honors_role_withdrawal() {
    let _guard = isolation::ENV_LOCK.lock().await;
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let iso = &f.isolation;
    let _env = iso.apply_env();
    let (mut host, original) = start_enrolled(f, &bundle).await;
    let gate = iso.root.join("creators-exited");
    let registration = |id: &str, label: &str| {
        let detector = iso.root.join(format!("{label}-detector.json"));
        let event = json!({"schemaVersion":2,"outcome":"event","nextState":{"sent":label},
                "event":{"kind":"fixture.changed","subject":"Changed","body":label}});
        std::fs::write(
            &detector,
            json!({"waitForFile":gate,"idleWhenState":{"sent":label},"stdout":event.to_string()})
                .to_string(),
        )
        .unwrap();
        let registration = iso.root.join(format!("{label}.json"));
        std::fs::write(
            &registration,
            json!({
                "schemaVersion":2,"id":id,"target":format!("agent:{id}"),
                "command":[env!("CARGO_BIN_EXE_fake_detector"),detector],
                "intervalSeconds":86400,"timeoutSeconds":60
            })
            .to_string(),
        )
        .unwrap();
        registration
    };
    for id in ["one", "two"] {
        let mut command = f.process(&iso.current_binary());
        command
            .env("TELEX_SESSION_ID", id)
            .args(["--json", "watcher", "register"])
            .arg(registration(id, id));
        run_with_timeout(command, Duration::from_secs(75))
            .assert_success("register independent route");
    }
    // Neither detector can return an event until both registration clients
    // have exited. Observe receipts before opening a recipient CLI.
    std::fs::write(&gate, b"release").unwrap();
    let accepted = |id: &str, count: usize| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let events = f.management(&["events", id, "--limit", "10"]);
            if events["result"]["value"].as_array().is_some_and(|rows| {
                rows.len() == count && rows.iter().all(|row| row["status"] == "accepted")
            }) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "expected {count} accepted events for {id}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    accepted("one", 1);
    accepted("two", 1);
    for id in ["one", "two"] {
        let mut command = f.process(&iso.current_binary());
        command.env("TELEX_SESSION_ID", id).args([
            "--json",
            "--backend",
            "fixture",
            "--address",
            &format!("agent:{id}"),
            "inbox",
            "--all",
        ]);
        let output = run_with_timeout(command, Duration::from_secs(30));
        output.assert_success("recipient reads accepted message");
        let inbox: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(inbox["items"].as_array().unwrap().len(), 1);
        assert_eq!(inbox["items"][0]["body"], id);
    }
    assert_eq!(f.telex_watcher(&["remove", "one"])["ok"], true);
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["owner"]["runtimeId"],
        original["runtimeId"]
    );
    let before = iso.daemon_pid().unwrap();
    let mut interrupted = pin_daemon().await;
    drop(paused_controller(f, false));
    await_recovery(f, false);
    assert!(matches!(
        interrupted.probe("managed").await,
        Err(VerifyError::Ended(_))
    ));
    let mut predecessor = pin_daemon().await;
    drop(paused_controller(f, true));
    await_recovery(f, true);
    let mut successor = verified_successor(predecessor.probe("managed").await.unwrap()).await;
    assert_ne!(iso.daemon_pid(), Some(before));
    let switched = f.management(&["inspect"]);
    let next = &switched["result"]["value"]["owner"];
    assert_eq!(next["registryId"], original["registryId"]);
    assert_ne!(next["runtimeId"], original["runtimeId"]);
    let remaining = f.telex_watcher(&["list", "--active"]);
    assert_eq!(remaining["result"]["value"].as_array().unwrap().len(), 1);
    assert_eq!(remaining["result"]["value"][0]["id"], "two");
    assert_eq!(f.telex_watcher(&["pause", "two"])["ok"], true);
    let updated = registration("two", "after-switch");
    assert_eq!(
        f.telex_watcher(&["update", "two", updated.to_str().unwrap()])["ok"],
        true
    );
    assert_eq!(f.telex_watcher(&["resume", "two"])["ok"], true);
    accepted("two", 2);
    let inbox = iso.run_cli(
        [
            "--json",
            "--backend",
            "fixture",
            "--address",
            "agent:two",
            "inbox",
            "--all",
        ],
        Duration::from_secs(30),
    );
    inbox.assert_success("delivery to the surviving route on the new selection");
    let inbox: Value = serde_json::from_str(&inbox.stdout).unwrap();
    let items = inbox["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(
        items
            .iter()
            .filter(|item| item["body"] == "after-switch")
            .count(),
        1
    );
    let rollback =
        telex::daemon::test_support::switch_managed_fixture(&iso.trusted_root(), "before")
            .await
            .unwrap();
    assert_eq!(rollback["selected"], "before");
    let returned = verified_successor(successor.probe("managed").await.unwrap()).await;
    assert_ne!(returned.instance(), predecessor.instance());
    assert!(predecessor.recheck_successor(&successor).await.is_err());
    assert!(matches!(
        predecessor.probe("managed").await,
        Err(VerifyError::Ended(_))
    ));
    fixture.stop();
    assert_eq!(
        f.telex_watcher(&["ensure"])["error"]["code"],
        "watcher_stopped"
    );
    let status = iso.run_cli(["--json", "daemon", "status"], Duration::from_secs(10));
    status.assert_success("daemon still ready after Watcher stop");
    let report: Value = serde_json::from_str(&status.stdout).unwrap();
    assert_eq!(report["managed"]["watcher"]["desired"], false);
    assert!(report["instance_id"].is_string(), "{report}");

    // A crash loop must not require a healthy daemon to escape the selected
    // build. Induce real exits, then require both election and pipe exclusion.
    let mut previous = None;
    for _ in 0..telex::daemon::CRASHLOOP_MAX {
        let deadline = Instant::now() + Duration::from_secs(15);
        let pid = loop {
            if host.0.try_wait().unwrap().is_some() {
                break None;
            }
            if let Some(pid) = iso.daemon_pid().filter(|p| Some(*p) != previous) {
                let view = iso.run_cli(["--json", "daemon", "status"], Duration::from_secs(5));
                if view.code == Some(0)
                    && serde_json::from_str::<Value>(&view.stdout).unwrap()["managed"]
                        ["supervisor_pid"]
                        == host.0.id()
                {
                    break Some(pid);
                }
            }
            assert!(Instant::now() < deadline, "no replacement or exhaustion");
            std::thread::sleep(Duration::from_millis(50));
        };
        let Some(pid) = pid else { break };
        isolation::terminate_process(pid);
        previous = Some(pid);
    }
    let deadline = Instant::now() + Duration::from_secs(15);
    while host.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let paths = telex::daemon::DaemonPaths::current().unwrap();
    let unrelated = telex::daemon::test_support::bind_listener(&paths).unwrap();
    let switch = || telex::daemon::test_support::switch_managed_fixture(&iso.install_root, "after");
    assert!(switch().await.is_err());
    assert_eq!(
        std::fs::read_to_string(iso.layout().current_path)
            .unwrap()
            .trim(),
        "before"
    );
    drop(unrelated);
    let offline = switch().await.unwrap();
    assert_eq!(offline["selected"], "after");
    assert_eq!(offline["authenticated"], false);
    assert_eq!(offline["activation_required"], true);
    let out = iso.run_cli(["--json", "daemon", "status"], Duration::from_secs(10));
    out.assert_success("offline rollback status");
    let offline: Value = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(offline["running"], false);
    assert_eq!(offline["managed"]["desired"], "running");
    assert_eq!(offline["managed"]["restart_exhausted"], true);
    assert_eq!(offline["managed"]["watcher"]["desired"], false);
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn rc_offline_fixture(before: &str, after: &str) -> ManagedFixture {
    let mut f = Fixture::new();
    let config = f.isolation.root.join("config.toml");
    std::fs::rename(&f.isolation.config_path, &config).unwrap();
    f.isolation.config_path = config;
    let bundle = f.bundle();
    for tag in [before, after] {
        let mut stage = f.process(&f.isolation.current_binary());
        stage
            .args(["upgrade", "--from"])
            .arg(&bundle)
            .args(["--version", tag, "--no-switch"]);
        run_with_timeout(stage, Duration::from_secs(120)).assert_success("stage matched bundle");
    }
    let layout = f.isolation.layout();
    telex::install::switch_to(&layout, before).unwrap();
    f.watcher = f
        .isolation
        .current_binary()
        .parent()
        .unwrap()
        .join(telex::bundle::WATCHER_DIRECTORY)
        .join(telex::bundle::watcher_name());
    ManagedFixture::prepare(f, false)
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn offline_switch(f: &Fixture, from: &str, to: &str, explicit: bool) -> CliOutput {
    let layout = f.isolation.layout();
    let rc = layout
        .versions_dir
        .join(format!("v{}", telex::daemon_ipc::DAEMON_VERSION))
        .join("telex.exe");
    let mut cmd = f.process(&rc);
    cmd.env("PATH", &layout.bin_dir).args([
        "--json",
        "rollback",
        "--offline-from",
        from,
        "--version",
        to,
    ]);
    if explicit {
        cmd.arg("--watcher-record").arg(f.record_path());
    }
    run_with_timeout(cmd, Duration::from_secs(120))
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn rc_offline_switch_repins_only_an_idle_registry_and_backs_out_without_launch() {
    let after = format!("v{}", telex::daemon_ipc::DAEMON_VERSION);
    if !after.contains("-rc.") {
        return;
    }
    let before = "v0.4.0-rc.1";
    let after = after.as_str();
    let fixture = rc_offline_fixture(before, after);
    let f = &fixture.0;
    let record =
        || serde_json::from_slice::<Value>(&std::fs::read(f.record_path()).unwrap()).unwrap();
    let original = record();
    assert_eq!(offline_switch(f, before, after, false).code, Some(1));
    assert_eq!(f.telex_watcher(&["ensure"])["ok"], true);
    assert_eq!(offline_switch(f, before, after, true).code, Some(1));
    assert_eq!(record(), original);
    fixture.stop();
    if f.isolation.daemon_pid().is_some() {
        f.isolation.stop_daemon();
    }
    for (from, to) in [(before, after), (after, before)] {
        let out = offline_switch(f, from, to, true);
        out.assert_success("move selector and stopped Watcher together");
        let report: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(
            report["watcher"]["registryId"],
            original["managed"]["registryId"]
        );
        assert!(report["watcher"]["runtimeId"].is_null());
        let current = record();
        assert_eq!(current["managed"], original["managed"]);
        assert_eq!(current["watcherRegistry"], original["watcherRegistry"]);
        assert_eq!(
            current["telexExecutable"],
            json!(f.isolation.current_binary())
        );
        assert!(current["watcherExecutable"].as_str().unwrap().contains(to));
        assert!(f.isolation.cap_json().is_none());
        assert!(!f.isolation.install_root.join("managed-entry.json").exists());
    }
    assert_eq!(record(), original);
}

#[cfg(all(windows, target_arch = "x86_64"))]
#[test]
fn rc_offline_switch_refuses_unfinished_work_before_writing_a_marker() {
    let after = format!("v{}", telex::daemon_ipc::DAEMON_VERSION);
    if !after.contains("-rc.") {
        return;
    }
    let before = "v0.4.0-rc.1";
    let after = after.as_str();
    let fixture = rc_offline_fixture(before, after);
    let f = &fixture.0;
    let layout = f.isolation.layout();
    // Defer recovery inside the staging transaction so we can remove the
    // watch before its first send. Capture the preceding in-flight row too.
    let db = || rusqlite::Connection::open(&f.registry).unwrap();
    db().execute_batch(
        "CREATE TABLE running(data TEXT);
         CREATE TRIGGER defer_send AFTER INSERT ON watcher_v2_operations BEGIN
           INSERT INTO running SELECT data FROM watcher_v2_watches WHERE id=NEW.watch_id;
           UPDATE watcher_v2_operations SET data=json_set(data,'$.nextRecoveryMs',9223372036854775807)
             WHERE id=NEW.id;
         END;",
    )
    .unwrap();
    let detector = f.isolation.root.join("event.json");
    let event = json!({"schemaVersion":2,"outcome":"event","nextState":{"cursor":1},
        "event":{"kind":"fixture.changed","subject":"Changed","body":"pending"}});
    std::fs::write(&detector, json!({"stdout":event.to_string()}).to_string()).unwrap();
    let registration = f.isolation.root.join("watch.json");
    std::fs::write(
        &registration,
        json!({
            "schemaVersion":2,"id":"pending","target":"agent:recipient",
            "command":[env!("CARGO_BIN_EXE_fake_detector"),detector],
            "intervalSeconds":86400,"timeoutSeconds":30
        })
        .to_string(),
    )
    .unwrap();
    let reply = f.telex_watcher(&["register", registration.to_str().unwrap()]);
    assert_eq!(reply["ok"], true, "{reply}");
    let deadline = Instant::now() + Duration::from_secs(60);
    while !f.management(&["show", "pending"])["result"]["value"]["pendingOperationId"].is_string() {
        assert!(Instant::now() < deadline, "operation did not stage");
        std::thread::sleep(Duration::from_millis(100));
    }
    let removed = f.telex_watcher(&["remove", "pending"]);
    assert_eq!(
        removed["result"]["value"]["watch"]["lifecycle"], "removed",
        "{removed}"
    );
    fixture.stop();
    f.isolation.stop_daemon();
    let stopped_pid = f.isolation.daemon_pid();

    let refuse = |from: &str, to: &str, pending: usize, in_flight: usize| {
        let plan = f.telex_watcher(&["preflight", "--version", to]);
        assert_eq!(plan["ok"], true, "{plan}");
        let state = &plan["result"]["value"]["state"];
        assert!(state["runtimeId"].is_null());
        assert_eq!(state["summary"]["pending"], pending);
        assert_eq!(state["summary"]["inFlight"], in_flight);
        let snapshot = || {
            [
                std::fs::read(&layout.current_path).unwrap(),
                std::fs::read(&layout.previous_path).unwrap(),
                std::fs::read(f.record_path()).unwrap(),
                std::fs::read(&f.registry).unwrap(),
            ]
        };
        let original = snapshot();
        let out = offline_switch(f, from, to, true);
        assert_eq!(out.code, Some(1), "{out:?}");
        assert!(out.stderr.contains("no pending sends"), "{out:?}");
        assert!(
            snapshot() == original,
            "refusal changed selector, pins or registry"
        );
        assert!(!f.record_path().with_extension("json.handoff").exists());
        assert_eq!(f.isolation.daemon_pid(), stopped_pid);
        assert!(!f.isolation.daemon_running());
    };
    let pending: String = db()
        .query_row("SELECT data FROM watcher_v2_watches", [], |row| row.get(0))
        .unwrap();
    let running: String = db()
        .query_row("SELECT data FROM running", [], |row| row.get(0))
        .unwrap();
    let set_watch = |data: &str| {
        db().execute(
            "UPDATE watcher_v2_watches SET data=?1 WHERE id='pending'",
            [data],
        )
        .unwrap();
    };
    for (from, to) in [(before, after), (after, before)] {
        refuse(from, to, 1, 0);
        set_watch(&running);
        refuse(from, to, 0, 1);
        set_watch(&pending);
        // The ordinary portable path can carry the same pending operation.
        let mut portable = f.process(&f.isolation.current_binary());
        portable.args(["--backend", "fixture", "rollback", "--version", to]);
        run_with_timeout(portable, Duration::from_secs(120)).assert_success("portable handoff");
    }
}

#[test]
fn managed_first_use_converges_and_restart_preserves_the_registry() {
    let fixture = ManagedFixture::new();
    fixture
        .0
        .tool(json!({"Action":"preflight"}))
        .assert_success("preflight managed record");
    let (sent, capture) = std::sync::mpsc::channel();
    for session in ["first", "second"] {
        let mut client = fixture.0.process(&fixture.0.isolation.current_binary());
        client
            .env("TELEX_SESSION_ID", session)
            .args(["--json", "watcher", "ensure"]);
        let sent = sent.clone();
        std::thread::spawn(move || {
            let _ = sent.send(client.output().unwrap());
        });
    }
    let results = [0, 1].map(|_| {
        let output = capture
            .recv_timeout(Duration::from_secs(75))
            .expect("ensure client did not close its capture pipes");
        let reply: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert!(output.status.success(), "{reply}");
        reply["result"]["value"].clone()
    });
    assert_ne!(results[0]["started"], results[1]["started"]);
    let owner = &results[0]["owner"];
    assert_eq!(owner["runtimeId"], results[1]["owner"]["runtimeId"]);
    assert_eq!(owner["pid"], results[1]["owner"]["pid"]);
    assert_eq!(owner["productionReady"], true);
    let inspected = fixture.0.telex_watcher(&["inspect"]);
    assert_eq!(inspected["result"]["value"]["management"], "managed");
    assert_eq!(
        inspected["result"]["value"]["owner"]["runtimeId"],
        owner["runtimeId"]
    );
    fixture.stop();
    let next = fixture.0.telex_watcher(&[
        "ensure",
        "--record",
        fixture.0.record_path().to_str().unwrap(),
    ]);
    assert_eq!(next["ok"], true, "{next}");
    let restarted = &next["result"]["value"]["owner"];
    assert_ne!(restarted["runtimeId"], owner["runtimeId"]);
    assert_eq!(restarted["registryId"], owner["registryId"]);
}

#[test]
fn telex_discovery_uses_only_the_requested_record_and_never_starts_an_owner() {
    let fixture = ManagedFixture::new();
    let missing = fixture
        .0
        .isolation
        .home
        .join("unconfigured")
        .join("installation.json");
    let absent = fixture
        .0
        .telex_watcher(&["inspect", "--record", missing.to_str().unwrap()]);
    assert_eq!(absent["error"]["code"], "installation-absent");
    assert!(!missing.parent().unwrap().exists());
    let invalid = fixture
        .0
        .telex_watcher(&["--record", "relative.json", "inspect"]);
    assert_eq!(invalid["error"]["code"], "invalid-record-path");
    let observed = fixture.0.telex_watcher(&["inspect"]);
    assert_eq!(
        observed["result"]["value"]["installation"]["management"],
        "managed"
    );
    assert_eq!(
        observed["result"]["value"]["installation"]["selectionMatches"],
        true
    );
    assert_eq!(
        observed["result"]["value"]["state"], "unowned",
        "{observed}"
    );
    assert!(!fixture
        .0
        .record_path()
        .with_file_name("startup.lock")
        .exists());
    let parked = fixture.0.registry.with_extension("saved");
    std::fs::rename(&fixture.0.registry, parked).unwrap();
    assert_eq!(
        fixture.0.telex_watcher(&["inspect"])["result"]["value"]["state"],
        "absent"
    );
    assert_eq!(fixture.0.telex_watcher(&["ensure"])["ok"], false);
    assert!(!fixture.0.registry.exists());
    let tool = fixture.0.record_path().with_file_name("installation.ps1");
    std::fs::write(tool, b"test-only-private-marker").unwrap();
    let rejected = fixture.0.telex_watcher(&["inspect"]);
    assert_eq!(rejected["error"]["code"], "installation-invalid");
    assert!(!rejected.to_string().contains("test-only-private-marker"));
}

#[cfg(windows)]
#[test]
fn scheduled_github_read_survives_fresh_sessions_and_profile_repair() {
    let fixture = ManagedFixture::with_interval(Fixture::new(), false, 3);
    let f = &fixture.0;
    let root = &f.isolation.root;
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("field-validation/github-pr");
    for name in ["github_pr_detector.py", "watch_pr.py"] {
        std::fs::copy(source.join(name), root.join(name)).unwrap();
    }
    // Substitute python.exe for gh.exe so each gh verb runs a private script.
    for verb in ["config", "api"] {
        std::fs::copy(source.join("fixtures/fake_gh.py"), root.join(verb)).unwrap();
    }
    std::fs::copy(source.join("fixtures/pr-open.json"), root.join("pr.json")).unwrap();
    let mut probe = f.process(Path::new("python"));
    probe.args(["-c", "import sys; print(sys.executable)"]);
    let python = run_with_timeout(probe, Duration::from_secs(10));
    python.assert_success("locate Python for the offline provider");
    let profile = root.join("GitHub CLI");
    std::fs::create_dir(&profile).unwrap();
    let hosts = profile.join("hosts.yml");
    let session = |name: &str, success: bool| {
        let mut cmd = f.process(Path::new(python.stdout.trim()));
        cmd.env("TELEX_SESSION_ID", name)
            .env("GH_TOKEN", "unusable-fixture")
            .env("GH_HOST", "other.invalid")
            .env("GH_CONFIG_DIR", root.join("wrong"))
            .args(["-B"])
            .arg(root.join("watch_pr.py"))
            .args([
                "https://github.com/example/project/pull/162",
                "--account",
                "expected",
            ])
            .args(["--target", "agent:fixture", "--gh", python.stdout.trim()])
            .arg("--telex")
            .arg(f.isolation.current_binary())
            .arg("--record")
            .arg(f.record_path());
        if name == "first" {
            cmd.env("APPDATA", root);
        } else {
            cmd.env_remove("APPDATA").arg("--profile").arg(&profile);
        }
        let out = run_with_timeout(cmd, Duration::from_secs(120));
        let reply: Value = serde_json::from_str(&out.stdout).unwrap();
        assert_eq!(
            out.code,
            Some(if success { 0 } else { 1 }),
            "{name}: {out:?}\n{}",
            f.management(&["attempts", reply["id"].as_str().unwrap(), "--limit", "1"])
        );
        assert_eq!(reply["access"] == "verified", success, "{reply}");
        reply
    };
    let missing = session("first", false);
    assert_eq!(missing["registration"], "register", "{missing}");
    let id = missing["id"].as_str().unwrap();
    let show = || f.management(&["show", id])["result"]["value"].clone();
    assert!(show()["lastSuccessAt"].is_null());
    std::fs::write(&hosts, "expected").unwrap();
    let verified = session("second", true);
    assert_eq!(verified["registration"], "register-match");
    let baseline = show();
    assert!(baseline["lastSuccessAt"].is_string());
    std::fs::write(&hosts, "different").unwrap();
    let wrong = session("third", false);
    assert_eq!(wrong["registration"], "register-match");
    let failed = show();
    assert_eq!(failed["stateHash"], baseline["stateHash"]);
    assert_eq!(failed["lastSuccessAt"], baseline["lastSuccessAt"]);
    assert_eq!(failed["health"], "degraded");
    std::fs::write(&hosts, "expected").unwrap();
    let repaired = session("fourth", true);
    assert_ne!(repaired["attemptId"], verified["attemptId"]);
    assert_eq!(show()["lastAllocatedEventSequence"], 0);
    assert_eq!(show()["registrationRevision"], 1);
}

#[test]
fn telex_registers_two_routes_and_retries_without_duplicate_delivery() {
    let fixture = ManagedFixture::new();
    let f = &fixture.0;
    let telex = f.isolation.current_binary();
    let make_registration = |id: &str, label: &str| {
        let detector = f.isolation.root.join(format!("{label}.json"));
        let event = json!({"schemaVersion":2,"outcome":"event","nextState":{"sent":label},
            "event":{"kind":"fixture.changed","subject":"Changed","body":label}});
        std::fs::write(&detector, json!({"stdout":event.to_string()}).to_string()).unwrap();
        let registration = f.isolation.root.join(format!("{id} registration.json"));
        std::fs::write(
            &registration,
            json!({
                "schemaVersion":2, "id":id, "target":format!("agent:{id}"),
                "command":[env!("CARGO_BIN_EXE_fake_detector"),detector],
                "intervalSeconds":86400, "timeoutSeconds":30
            })
            .to_string(),
        )
        .unwrap();
        registration
    };
    let first = make_registration("first", "first-delivery");
    let second = make_registration("second", "second-delivery");
    let invalid = f.isolation.root.join("bad.json");
    std::fs::write(&invalid, br#"{"id":"one","id":"two"}"#).unwrap();
    assert_eq!(
        f.telex_watcher(&["register", invalid.to_str().unwrap()])["error"]["code"],
        "invalid-registration"
    );
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["state"],
        "unowned"
    );
    let mut conflict: Value = serde_json::from_slice(&std::fs::read(&first).unwrap()).unwrap();
    conflict["sender"] = json!("service:not-the-recorded-sender");
    std::fs::write(&invalid, conflict.to_string()).unwrap();
    assert_eq!(
        f.telex_watcher(&["register", invalid.to_str().unwrap()])["error"]["code"],
        "invalid-registration"
    );
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["state"],
        "unowned"
    );
    let clients = [("first", &first), ("second", &second)].map(|(session, path)| {
        let mut command = f.process(&telex);
        command
            .env("TELEX_SESSION_ID", session)
            .args(["--json", "watcher", "register"])
            .arg(path);
        std::thread::spawn(move || run_with_timeout(command, Duration::from_secs(120)))
    });
    for client in clients {
        let output = client.join().unwrap();
        output.assert_success("independent registration");
        let reply: Value = serde_json::from_str(&output.stdout).unwrap();
        assert_eq!(
            reply["result"]["value"]["watch"]["registration"]["sender"],
            "service:watcher/bootstrap"
        );
    }
    let delivered = |id: &str, sequence: u64| {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            let status = f.management(&["health", id]);
            if status["result"]["value"]["lastCommittedEventSequence"] == sequence {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{status}\n{}",
                f.management(&["attempts", id])
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        let events = f.telex_watcher(&["events", id, "--limit", "1"]);
        assert_eq!(
            events["result"]["value"][0]["status"], "accepted",
            "{events}"
        );
    };
    delivered("first", 1);
    delivered("second", 1);
    let original = f.management(&["inspect"])["result"]["value"]["owner"].clone();
    let replay = f.telex_watcher(&["register", first.to_str().unwrap()]);
    assert_eq!(
        replay["result"]["value"]["audit"]["action"], "register-match",
        "{replay}"
    );
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["owner"]["registryRevision"],
        original["registryRevision"]
    );
    assert_eq!(f.telex_watcher(&["remove", "first"])["ok"], true);
    let tombstone = f.telex_watcher(&["register", first.to_str().unwrap()]);
    assert_eq!(tombstone["error"]["code"], "id-already-allocated");
    let paused = f.telex_watcher(&["pause", "second"]);
    assert_eq!(paused["result"]["value"]["watch"]["lifecycle"], "paused");
    let retry = f.telex_watcher(&["register", second.to_str().unwrap()]);
    assert_eq!(retry["result"]["value"]["watch"]["lifecycle"], "paused");
    let updated = make_registration("second", "after-retirement");
    let collision = f.telex_watcher(&["register", updated.to_str().unwrap()]);
    assert_eq!(collision["error"]["code"], "id-already-allocated");
    let change = f.telex_watcher(&["update", "second", updated.to_str().unwrap()]);
    assert_eq!(change["ok"], true, "{change}");
    assert_eq!(
        change["result"]["value"]["watch"]["stateHash"],
        paused["result"]["value"]["watch"]["stateHash"]
    );
    assert_eq!(f.telex_watcher(&["resume", "second"])["ok"], true);
    delivered("second", 2);
    let listed = f.telex_watcher(&["list", "--active"]);
    assert_eq!(listed["result"]["value"].as_array().unwrap().len(), 1);
    assert_eq!(listed["result"]["value"][0]["id"], "second");
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["owner"]["runtimeId"],
        original["runtimeId"]
    );
    for (address, expected) in [
        ("agent:first", vec!["first-delivery"]),
        ("agent:second", vec!["after-retirement", "second-delivery"]),
    ] {
        let mut command = f.process(&telex);
        command.env("TELEX_SESSION_ID", address.trim_start_matches("agent:"));
        command.args([
            "--json",
            "--backend",
            "fixture",
            "--address",
            address,
            "inbox",
            "--all",
        ]);
        let output = run_with_timeout(command, Duration::from_secs(30));
        output.assert_success("read dedicated recipient inbox");
        let inbox: Value = serde_json::from_str(&output.stdout).unwrap();
        let mut bodies: Vec<_> = inbox["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["body"].as_str().unwrap())
            .collect();
        bodies.sort();
        assert_eq!(bodies, expected);
    }
}

#[test]
fn managed_upgrade_and_rollback_keep_receipts_pause_and_detector_state() {
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let detector = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("examples")
        .join("v2")
        .join("file-json.ps1");
    let condition = f.isolation.home.join("condition.json");
    let set_ready = |ready| std::fs::write(&condition, json!({"ready":ready}).to_string()).unwrap();
    set_ready(true);
    for id in ["paused", "active"] {
        let file = f.isolation.home.join(format!("{id}.json"));
        std::fs::write(&file, json!({
            "schemaVersion":2,"id":id,"command":["pwsh","-NoProfile","-NonInteractive","-File",detector],
            "intervalSeconds":1,"timeoutSeconds":20,"target":format!("agent:{id}"),
            "sharedObservation":{"sourceId":"condition","semantics":"file-v1",
                "credentialScope":"local","visibilityScope":"same-user"},
            "parameters":{"path":condition}
        }).to_string()).unwrap();
        let reply = f.telex_watcher(&["register", file.to_str().unwrap()]);
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let observed = |id: &str, ready: bool, sequence: u64| {
        let deadline = Instant::now() + Duration::from_secs(60);
        let hash = telex::watcher_protocol::hash_value(&json!({"ready":ready})).unwrap();
        loop {
            let response = f.management(&["show", id]);
            let watch = &response["result"]["value"];
            if watch["stateHash"] == hash && watch["lastCommittedEventSequence"] == sequence {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{response}\n{}",
                f.management(&["attempts", id, "--limit", "2"])
            );
            std::thread::sleep(Duration::from_millis(150));
        }
    };
    observed("paused", true, 1);
    observed("active", true, 1);
    // Force the sender reconciliation triggered by pause to overlap a
    // selector writer, without relying on a particular host's hashing speed.
    let writer = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(f.isolation.install_root.join(".telex-selector.lock"))
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(45);
    while fs2::FileExt::try_lock_exclusive(&writer).is_err() {
        assert!(
            Instant::now() < deadline,
            "could not acquire fixture selector writer"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(f.management(&["pause", "paused"])["ok"], true);
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let health = f.management(&["status"]);
        if health["result"]["value"]["diagnostics"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item == "sender-unready"))
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "sender reconciliation did not overlap writer: {health}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    drop(writer);
    let initial = f.management(&["inspect"])["result"]["value"]["owner"].clone();
    let receipt = f.management(&["events", "active"])["result"]["value"][0]["receipt"].clone();
    assert!(receipt.is_object());
    let mut legacy = f.process(&f.isolation.current_binary());
    legacy.args([
        "--json",
        "--backend",
        "fixture",
        "rollback",
        "--version",
        &f.isolation.tag,
    ]);
    let refusal = run_with_timeout(legacy, Duration::from_secs(120));
    assert!(
        !refusal.timed_out
            && refusal.code == Some(1)
            && refusal.stderr.contains("complete Watcher bundle"),
        "{refusal:?}"
    );
    assert_eq!(
        f.management(&["status"])["result"]["value"]["runtimeId"],
        initial["runtimeId"]
    );
    let upgrade = fixture.switch(Some(&bundle));
    upgrade.assert_success("coordinated managed upgrade");
    let result: Value = serde_json::from_str(&upgrade.stdout).unwrap();
    let handoff = &result["watcher_handoff"];
    assert_eq!(handoff["verified"], true, "{result}");
    assert_eq!(handoff["previousRuntimeId"], initial["runtimeId"]);
    assert_ne!(handoff["runtimeId"], initial["runtimeId"]);
    assert_eq!(handoff["registryId"], initial["registryId"]);
    f.tool(json!({"Action":"verify"}))
        .assert_success("successor record verifies");
    assert_eq!(
        f.telex_watcher(&["show", "paused"])["result"]["value"]["lifecycle"],
        "paused"
    );
    observed("active", true, 1);
    set_ready(false);
    observed("active", false, 1);
    set_ready(true);
    observed("active", true, 2);
    let rollback = fixture.switch(None);
    rollback.assert_success("coordinated compatible rollback");
    let rolled_back: Value = serde_json::from_str(&rollback.stdout).unwrap();
    assert_eq!(
        rolled_back["watcher_handoff"]["previousRuntimeId"],
        handoff["runtimeId"]
    );
    assert_eq!(
        rolled_back["watcher_handoff"]["registryId"],
        initial["registryId"]
    );
    f.tool(json!({"Action":"verify"}))
        .assert_success("rollback record verifies");
    set_ready(false);
    observed("active", false, 2);
    let attempts = f.telex_watcher(&["attempts", "active", "--limit", "1"]);
    assert!(
        attempts["result"]["value"][0]["observationId"].is_string(),
        "{attempts}"
    );
    let events = f.telex_watcher(&["events", "active"]);
    let events = events["result"]["value"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events
        .iter()
        .any(|event| event["receipt"] == receipt && event["eventSequence"] == 1));
    assert!(events
        .iter()
        .any(|event| event["status"] == "accepted" && event["eventSequence"] == 2));
    assert_eq!(
        f.management(&["show", "paused"])["result"]["value"]["lifecycle"],
        "paused"
    );
    let mut inbox = f.process(&f.isolation.current_binary());
    inbox.args([
        "--json",
        "--backend",
        "fixture",
        "--address",
        "agent:active",
        "inbox",
        "--all",
    ]);
    let output = run_with_timeout(inbox, Duration::from_secs(30));
    output.assert_success("read active watch deliveries");
    assert_eq!(
        serde_json::from_str::<Value>(&output.stdout).unwrap()["count"],
        2
    );
}

#[test]
fn interrupted_idle_handoff_recovers_with_or_without_on_demand_start_on_either_side() {
    use telex::platform_fs::{sha256_hex, write_owner_only_file_exact};
    let (fixture, bundle) = ManagedFixture::bundled(false);
    let f = &fixture.0;
    let path = f.record_path();
    let marker = path.with_file_name("installation.json.handoff");
    let before = std::fs::read(&path).unwrap();
    let registry = std::fs::read(&f.registry).unwrap();
    let result = fixture.switch(Some(&bundle));
    result.assert_success("switch an idle installation");
    let report: Value = serde_json::from_str(&result.stdout).unwrap();
    assert_eq!(report["watcher_handoff"]["verified"], true);
    assert!(report["watcher_handoff"]["runtimeId"].is_null());
    let after = std::fs::read(&path).unwrap();
    let manifest = telex::install::read_manifest(&f.isolation.layout(), "after").unwrap();
    let pending = json!({
        "version":1, "from":"before", "to":"after", "before":sha256_hex(&before), "after":sha256_hex(&after),
        "manifestHash":sha256_hex(&serde_json::to_vec(&manifest).unwrap()),
        "registryId":report["watcher_handoff"]["registryId"], "revision":0, "runtimeId":null
    });
    // Simulate loss of the upgrader after selector publication but before
    // replacement of the record, using the exact bytes from both sides.
    std::fs::write(&path, &before).unwrap();
    write_owner_only_file_exact(&marker, &serde_json::to_vec(&pending).unwrap()).unwrap();
    assert_eq!(
        f.telex_watcher(&["inspect"])["result"]["value"]["installation"]["selectionMatches"],
        false
    );
    let refused = fixture.switch(None);
    assert!(
        !refused.timed_out && refused.code == Some(1) && refused.stderr.contains("recover"),
        "{refused:?}"
    );
    assert_eq!(std::fs::read(&path).unwrap(), before);
    let mut mismatched = pending.clone();
    mismatched["manifestHash"] = json!("different");
    std::fs::write(&marker, serde_json::to_vec(&mismatched).unwrap()).unwrap();
    assert_eq!(f.telex_watcher(&["recover"])["ok"], false);
    assert_eq!(std::fs::read(&path).unwrap(), before);
    std::fs::write(&marker, serde_json::to_vec(&pending).unwrap()).unwrap();
    let recovered = f.telex_watcher(&["recover"]);
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(std::fs::read(&path).unwrap(), after);
    assert_eq!(std::fs::read(&f.registry).unwrap(), registry);
    assert!(!marker.exists());
    assert_eq!(
        f.management(&["inspect"])["result"]["value"]["state"],
        "unowned"
    );
    assert_eq!(f.telex_watcher(&["recover"])["ok"], false);

    // A client may start the selected successor after record publication
    // but before the upgrader observes it and clears the marker.
    write_owner_only_file_exact(&marker, &serde_json::to_vec(&pending).unwrap()).unwrap();
    let started = f.telex_watcher(&["ensure"]);
    assert_eq!(started["result"]["value"]["started"], true, "{started}");
    let owner = &started["result"]["value"]["owner"];
    let recovered = f.telex_watcher(&["recover"]);
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(
        recovered["result"]["value"]["runtimeId"],
        owner["runtimeId"]
    );
    assert_eq!(
        recovered["result"]["value"]["registryId"],
        owner["registryId"]
    );
    assert!(!marker.exists());
    fixture.stop();

    // An interrupted rollback still on its original side can likewise be
    // followed by register, which starts the owner and advances the revision.
    let rollback_manifest = telex::install::read_manifest(&f.isolation.layout(), "before").unwrap();
    let original: telex::watcher_installation::Record = serde_json::from_slice(&before).unwrap();
    let mut pending = json!({
        "version":1, "from":"after", "to":"before", "before":sha256_hex(&after),
        "after":sha256_hex(&serde_json::to_vec_pretty(&original).unwrap()),
        "manifestHash":sha256_hex(&serde_json::to_vec(&rollback_manifest).unwrap()),
        "registryId":owner["registryId"], "revision":0, "runtimeId":null
    });
    write_owner_only_file_exact(&marker, &serde_json::to_vec(&pending).unwrap()).unwrap();
    let detector = f.isolation.home.join("idle.json");
    std::fs::write(
        &detector,
        r#"{"stdout":"{\"schemaVersion\":2,\"outcome\":\"idle\"}"}"#,
    )
    .unwrap();
    let watch = f.isolation.home.join("on-demand.json");
    std::fs::write(
        &watch,
        json!({"schemaVersion":2,"id":"on-demand","target":"agent:observer",
        "command":[env!("CARGO_BIN_EXE_fake_detector"),detector],"timeoutSeconds":10})
        .to_string(),
    )
    .unwrap();
    let registered = f.telex_watcher(&["register", watch.to_str().unwrap()]);
    assert_eq!(registered["ok"], true, "{registered}");
    let deadline = Instant::now() + Duration::from_secs(45);
    let live = loop {
        let current = f.management(&["inspect"]);
        if current["result"]["value"]["state"] == "healthy" {
            break current["result"]["value"]["owner"].clone();
        }
        assert!(Instant::now() < deadline, "{current}");
        std::thread::sleep(Duration::from_millis(100));
    };
    assert_eq!(live["registryRevision"], 1);
    pending["revision"] = json!(2);
    std::fs::write(&marker, serde_json::to_vec(&pending).unwrap()).unwrap();
    assert_eq!(f.telex_watcher(&["recover"])["ok"], false);
    assert!(marker.exists());
    pending["revision"] = json!(0);
    std::fs::write(&marker, serde_json::to_vec(&pending).unwrap()).unwrap();
    let recovered = f.telex_watcher(&["recover"]);
    assert_eq!(recovered["ok"], true, "{recovered}");
    assert_eq!(recovered["result"]["value"]["runtimeId"], live["runtimeId"]);
    assert_eq!(recovered["result"]["value"]["registryRevision"], 1);
    assert!(!marker.exists());
    let rollback = fixture.switch(None);
    rollback.assert_success("rollback after normal on-demand starts during recovery");
    let report: Value = serde_json::from_str(&rollback.stdout).unwrap();
    assert_eq!(
        report["watcher_handoff"]["previousRuntimeId"],
        live["runtimeId"]
    );
    assert_eq!(report["watcher_handoff"]["registryId"], owner["registryId"]);
    assert_ne!(report["watcher_handoff"]["runtimeId"], live["runtimeId"]);
    assert_eq!(f.telex_watcher(&["show", "on-demand"])["ok"], true);
    assert!(!marker.exists());
}

#[test]
fn legacy_external_record_and_registry_are_not_adopted_by_upgrade() {
    let f = Fixture::new();
    f.tool(f.parameters())
        .assert_success("create external record");
    let original = std::fs::read(f.record_path()).unwrap();
    let mut command = f.process(&f.isolation.current_binary());
    command
        .args(["--json", "--backend", "fixture", "upgrade", "--from"])
        .arg(f.bundle())
        .args(["--version", "after"]);
    let output = run_with_timeout(command, Duration::from_secs(180));
    output.assert_success("upgrade Telex without adopting the external installation");
    let report: Value = serde_json::from_str(&output.stdout).unwrap();
    assert!(report["watcher_handoff"].is_null());
    assert_eq!(std::fs::read(f.record_path()).unwrap(), original);
    assert!(!f.registry.exists());
    let inspection = f.telex_watcher(&["inspect"]);
    assert_eq!(
        inspection["result"]["value"]["installation"]["management"],
        "external"
    );
    assert_eq!(
        inspection["result"]["value"]["installation"]["selectionMatches"],
        false
    );
}

#[test]
fn managed_pin_refuses_switch_before_disrupting_a_running_owner() {
    let (fixture, bundle) = ManagedFixture::bundled(true);
    let f = &fixture.0;
    let owner = f.telex_watcher(&["ensure"]);
    assert_eq!(owner["ok"], true, "{owner}");
    let before = std::fs::read(f.record_path()).unwrap();
    let selected = f.isolation.current_binary();
    let refused = fixture.switch(Some(&bundle));
    assert!(
        !refused.timed_out && refused.code == Some(1) && refused.stderr.contains("pinned"),
        "{refused:?}"
    );
    assert_eq!(f.isolation.current_binary(), selected);
    assert_eq!(std::fs::read(f.record_path()).unwrap(), before);
    assert_eq!(
        f.management(&["status"])["result"]["value"]["runtimeId"],
        owner["result"]["value"]["owner"]["runtimeId"]
    );
}

#[test]
fn preflight_checks_installed_pair_and_only_the_exact_owner_can_quiesce() {
    let fixture = ManagedFixture::new();
    let f = &fixture.0;
    let original = f.isolation.current_binary();
    let mut command = f.process(&original);
    command.arg("upgrade").arg("--from").arg(f.bundle()).args([
        "--version",
        "candidate",
        "--no-switch",
    ]);
    run_with_timeout(command, Duration::from_secs(120))
        .assert_success("stage complete local bundle");
    let preflight = || f.telex_watcher(&["preflight", "--version", "candidate"]);
    let before = std::fs::read(&f.registry).unwrap();
    let offline = preflight();
    assert_eq!(offline["ok"], true, "{offline}");
    assert!(offline["result"]["value"]["state"]["runtimeId"].is_null());
    assert_eq!(std::fs::read(&f.registry).unwrap(), before);
    assert_eq!(f.isolation.current_binary(), original);
    let ensure = f.telex_watcher(&["ensure"]);
    assert_eq!(ensure["ok"], true, "{ensure}");
    let owner = &ensure["result"]["value"]["owner"];
    let active = preflight();
    assert_eq!(active["ok"], true, "{active}");
    assert_eq!(
        active["result"]["value"]["state"]["runtimeId"],
        owner["runtimeId"]
    );
    let target = json!({
        "installation":owner["installation"],"runtimeId":owner["runtimeId"],
        "registryId":owner["registryId"],"registryRevision":owner["registryRevision"],
        "buildId":owner["buildId"]
    });
    for field in [
        "installation",
        "runtimeId",
        "registryId",
        "registryRevision",
        "buildId",
    ] {
        let mut wrong = target.clone();
        wrong[field] = if field == "registryRevision" {
            json!(42)
        } else {
            json!("other")
        };
        let refused = f.management(&["handoff", &wrong.to_string()]);
        assert_eq!(refused["error"]["code"], "handoff-refused", "{refused}");
    }
    let candidate = f
        .isolation
        .layout()
        .versions_dir
        .join("candidate")
        .join(telex::bundle::WATCHER_DIRECTORY)
        .join(telex::bundle::watcher_name());
    std::fs::write(&candidate, b"damaged candidate").unwrap();
    assert_eq!(preflight()["error"]["code"], "handoff-incompatible");
    assert_eq!(f.isolation.current_binary(), original);
    assert_eq!(
        f.management(&["status"])["result"]["value"]["runtimeId"],
        owner["runtimeId"]
    );
    let stopped = f.management(&["handoff", &target.to_string()]);
    assert_eq!(stopped["result"]["type"], "stopping", "{stopped}");
    let deadline = Instant::now() + Duration::from_secs(30);
    while f.management(&["inspect"])["result"]["value"]["state"] != "unowned" {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let summary = f.management(&["handoff-status"]);
    assert_eq!(
        summary["result"]["value"]["summary"]["registryId"],
        owner["registryId"]
    );
    assert!(summary["result"]["value"]["runtimeId"].is_null());
}

#[test]
fn managed_start_never_recreates_replaced_or_unbound_data() {
    let fixture = ManagedFixture::new();
    let registry = &fixture.0.registry;
    let saved = registry.with_extension("saved");
    std::fs::rename(registry, &saved).unwrap();
    let missing = fixture.0.management(&["ensure"]);
    assert_eq!(missing["ok"], false);
    assert!(!registry.exists());
    std::fs::copy(&saved, registry).unwrap();
    let replaced = fixture.0.management(&["ensure"]);
    assert_eq!(replaced["ok"], false);
    assert_eq!(
        std::fs::read(&saved).unwrap(),
        std::fs::read(registry).unwrap()
    );
    std::fs::remove_file(registry).unwrap();
    std::fs::rename(saved, registry).unwrap();
    let connection = rusqlite::Connection::open(registry).unwrap();
    connection
        .execute("UPDATE watcher_v2_meta SET responsibility='different'", [])
        .unwrap();
    drop(connection);
    let before = std::fs::read(registry).unwrap();
    let changed = fixture.0.management(&["ensure"]);
    assert_eq!(changed["ok"], false, "{changed}");
    assert_eq!(std::fs::read(registry).unwrap(), before);
}

#[test]
fn managed_start_refuses_wrong_installation_and_leaves_external_owner_alone() {
    let fixture = ManagedFixture::new();
    let wrong = fixture.0.isolation.home.join("another.sqlite");
    let mut client = fixture.0.process(&fixture.0.watcher);
    client
        .arg("--registry")
        .arg(&wrong)
        .args(["--json", "ensure"]);
    let reply = run_with_timeout(client, Duration::from_secs(30));
    let reply: Value = serde_json::from_str(&reply.stdout).unwrap();
    assert_eq!(reply["error"]["code"], "installation-mismatch");
    assert!(!wrong.exists());
    let mut host = Host(
        fixture
            .0
            .process(&fixture.0.watcher)
            .arg("--registry")
            .arg(&fixture.0.registry)
            .arg("run")
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap(),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while fixture.0.management(&["status"])["ok"] != true {
        assert!(host.0.try_wait().unwrap().is_none());
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(50));
    }
    let refusal = fixture.0.management(&["ensure"]);
    assert_eq!(refusal["error"]["code"], "different-owner", "{refusal}");
    assert_eq!(
        fixture.0.management(&["status"])["result"]["value"]["pid"],
        host.0.id()
    );
    fixture.stop();
}

#[test]
fn record_creation_discovery_verification_and_refusals() {
    let fixture = Fixture::new();
    let parameters = fixture.parameters();
    let created = fixture.tool(parameters.clone());
    created.assert_success("create default installation record");
    let record: Value = serde_json::from_str(&created.stdout).unwrap();
    assert_eq!(record["schemaVersion"], 1);
    let refused = fixture.management(&["ensure"]);
    assert_eq!(refused["error"]["code"], "externally-managed", "{refused}");
    assert_eq!(record["configRoot"], json!(fixture.isolation.home));
    assert_eq!(record["watcherRegistry"], json!(fixture.registry));
    #[cfg(windows)]
    assert_eq!(record["processGuardSha256"], Value::Null);
    assert!(!fixture.registry.exists(), "record preparation is offline");
    assert!(!fixture.isolation.daemon_running());
    let original = std::fs::read(fixture.record_path()).unwrap();
    let tool_path = fixture.record_path().with_file_name("installation.ps1");
    let tool_bytes = std::fs::read(&tool_path).unwrap();
    assert_eq!(
        tool_bytes,
        std::fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("installation.ps1")).unwrap()
    );
    let mut tool_hash = String::new();
    for byte in Sha256::digest(&tool_bytes) {
        write!(tool_hash, "{byte:02x}").unwrap();
    }
    assert_eq!(record["verificationToolSha256"], tool_hash);
    fixture
        .tool(parameters.clone())
        .assert_failure("existing record is never overwritten");
    assert_eq!(std::fs::read(fixture.record_path()).unwrap(), original);
    fixture
        .discover(true)
        .assert_success("execute default discovery without a supplied tool or checkout path");
    let parked_tool = tool_path.with_file_name("installation.ps1.parked");
    std::fs::rename(&tool_path, &parked_tool).unwrap();
    let missing_tool = fixture.discover(true);
    missing_tool
        .assert_failure("missing companion points back to bootstrap, not a checkout search");
    assert!(missing_tool.stderr.contains("bootstrap guide"));
    std::fs::rename(&parked_tool, &tool_path).unwrap();
    fixture
        .tool(json!({"Action": "preflight"}))
        .assert_success("preflight the prepared launch environment");
    std::fs::write(&tool_path, b"changed verification tool").unwrap();
    fixture
        .tool(json!({"Action":"verify"}))
        .assert_failure("changed companion tool is refused before using recorded executables");
    std::fs::write(&tool_path, &tool_bytes).unwrap();
    let mut missing = parameters.clone();
    missing["RecordPath"] = json!(fixture
        .isolation
        .root
        .join("missing")
        .join("installation.json"));
    fixture
        .tool(json!({"Action": "verify", "RecordPath": missing["RecordPath"]}))
        .assert_failure("an explicit missing record never falls back to the default");
    for (key, value) in [
        ("schemaVersion", json!(2)),
        ("schemaVersion", json!(true)),
        ("watcherExecutable", json!("relative-watcher")),
        ("watcherSha256", json!("changed")),
        ("verificationToolSha256", json!("changed")),
        ("processGuardSha256", json!("changed")),
        ("pollIntervalSeconds", json!(0)),
        ("environmentNames", json!(["TELEX_HOME", "INVALID-NAME"])),
    ] {
        let mut changed = record.clone();
        changed[key] = value;
        std::fs::write(fixture.record_path(), changed.to_string()).unwrap();
        fixture
            .tool(json!({"Action": "verify"}))
            .assert_failure(&format!("reject changed {key}"));
    }
    let duplicate = format!(
        "{},\"sender\":\"duplicate\"}}",
        record.to_string().trim_end_matches('}')
    );
    std::fs::write(fixture.record_path(), duplicate).unwrap();
    fixture
        .tool(json!({"Action": "verify"}))
        .assert_failure("duplicate fields are invalid, not last-value-wins configuration");
    std::fs::write(fixture.record_path(), &original).unwrap();
    fixture
        .isolation
        .install_tag("v0.3.0-bootstrap-candidate", true);
    fixture
        .tool(json!({"Action": "verify"}))
        .assert_failure("a selector change does not silently adopt the new installation");
    telex::install::switch_to(&fixture.isolation.layout(), &fixture.isolation.tag).unwrap();
    fixture
        .tool(json!({"Action": "verify"}))
        .assert_success("rolling the isolated selector back restores the original record");
    assert_eq!(std::fs::read(fixture.record_path()).unwrap(), original);
    let mut explicit = parameters.clone();
    explicit["RecordPath"] = json!(fixture
        .isolation
        .root
        .join("second")
        .join("installation.json"));
    fixture
        .tool(explicit.clone())
        .assert_success("create explicit second record");
    let explicit_path = explicit["RecordPath"].clone();
    fixture
        .tool(json!({"Action": "verify", "RecordPath": explicit_path}))
        .assert_success("verify only explicit record when supplied");
    let mut explicit_command = fixture.tool_command(
        json!({"Action": "verify", "RecordPath": explicit["RecordPath"]}),
        true,
    );
    explicit_command.env(
        "TELEX_TEST_INSTALLATION_TOOL",
        PathBuf::from(explicit["RecordPath"].as_str().unwrap()).with_file_name("installation.ps1"),
    );
    run_with_timeout(explicit_command, Duration::from_secs(30))
        .assert_success("execute the companion beside an explicit record");
    let occupied = fixture.isolation.root.join("occupied");
    isolation::create_owner_private_dir(&occupied);
    let occupied_tool = occupied.join("installation.ps1");
    std::fs::write(&occupied_tool, b"existing tool must stay").unwrap();
    let mut collision = parameters;
    collision["RecordPath"] = json!(occupied.join("installation.json"));
    fixture
        .tool(collision)
        .assert_failure("an existing companion is never overwritten");
    assert_eq!(
        std::fs::read(occupied_tool).unwrap(),
        b"existing tool must stay"
    );
    assert!(!occupied.join("installation.json").exists());
    std::fs::write(&fixture.registry, b"existing registry must stay").unwrap();
    explicit["RecordPath"] = json!(fixture
        .isolation
        .root
        .join("third")
        .join("installation.json"));
    fixture
        .tool(explicit)
        .assert_failure("initial setup refuses any existing registry");
    assert_eq!(
        std::fs::read(&fixture.registry).unwrap(),
        b"existing registry must stay"
    );
    std::fs::write(&fixture.watcher, b"changed executable").unwrap();
    fixture
        .tool(json!({"Action": "verify"}))
        .assert_failure("changed retained executable is refused");
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn unix_process_guard_is_required_and_pinned_beside_the_retained_watcher() {
    use std::os::unix::fs::PermissionsExt;

    let fixture = Fixture::new();
    let guard = fixture.watcher.with_file_name("watcher_process_guard");
    let saved = guard.with_file_name("watcher_process_guard.saved");
    std::fs::rename(&guard, &saved).unwrap();
    let missing = fixture.tool(fixture.parameters());
    missing.assert_failure("create refuses a missing adjacent guard");
    assert!(missing.stderr.contains("requires watcher_process_guard"));
    assert!(!fixture.record_path().exists());
    std::fs::create_dir(&guard).unwrap();
    fixture
        .tool(fixture.parameters())
        .assert_failure("create refuses a directory in place of the guard");
    std::fs::remove_dir(&guard).unwrap();
    std::fs::rename(&saved, &guard).unwrap();
    let permissions = std::fs::metadata(&guard).unwrap().permissions();
    std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o600)).unwrap();
    fixture
        .tool(fixture.parameters())
        .assert_failure("create refuses a non-executable guard");
    std::fs::set_permissions(&guard, permissions.clone()).unwrap();
    fixture
        .tool(fixture.parameters())
        .assert_success("create with the same-build retained pair");
    let original = std::fs::read(&guard).unwrap();
    let record: Value =
        serde_json::from_slice(&std::fs::read(fixture.record_path()).unwrap()).unwrap();
    let mut hash = String::new();
    for byte in Sha256::digest(&original) {
        write!(hash, "{byte:02x}").unwrap();
    }
    assert_eq!(record["processGuardSha256"], hash);
    for action in ["verify", "preflight"] {
        std::fs::rename(&guard, &saved).unwrap();
        fixture
            .tool(json!({"Action":action}))
            .assert_failure("missing guard is never silently adopted");
        std::fs::create_dir(&guard).unwrap();
        fixture
            .tool(json!({"Action":action}))
            .assert_failure("a directory is not an executable guard");
        std::fs::remove_dir(&guard).unwrap();
        std::fs::rename(&saved, &guard).unwrap();
        std::fs::write(&guard, b"changed guard").unwrap();
        fixture
            .tool(json!({"Action":action}))
            .assert_failure("changed guard hash is refused");
        std::fs::write(&guard, &original).unwrap();
        std::fs::set_permissions(&guard, std::fs::Permissions::from_mode(0o600)).unwrap();
        fixture
            .tool(json!({"Action":action}))
            .assert_failure("verification refuses a non-executable guard");
        std::fs::set_permissions(&guard, permissions.clone()).unwrap();
    }
    fixture
        .tool(json!({"Action":"verify"}))
        .assert_success("restoring the exact pair restores verification");
}

#[test]
fn discovery_does_not_require_credentials_but_launch_preflight_does() {
    let fixture = Fixture::new();
    let mut profile = telex::profiles::implicit_sqlite(None);
    profile.path = Some(fixture.isolation.db_path.to_string_lossy().into_owned());
    profile.password_env = Some("TELEX_BOOTSTRAP_TEST_CREDENTIAL".into());
    fixture
        .isolation
        .write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([("fixture".into(), profile)]),
        });
    let mut parameters = fixture.parameters();
    parameters["EnvironmentNames"] = json!([
        "TELEX_HOME",
        "TELEX_CONFIG",
        "LOCALAPPDATA",
        "TELEX_BOOTSTRAP_TEST_CREDENTIAL"
    ]);
    fixture
        .tool(parameters.clone())
        .assert_failure("create checks the operator's launch environment");
    assert!(!fixture.record_path().exists());
    let mut create = fixture.tool_command(parameters, true);
    create.env(
        "TELEX_BOOTSTRAP_TEST_CREDENTIAL",
        "fixture-only-not-a-secret",
    );
    run_with_timeout(create, Duration::from_secs(30))
        .assert_success("create in the prepared operator launch environment");
    let original = std::fs::read(fixture.record_path()).unwrap();
    assert!(!String::from_utf8_lossy(&original).contains("fixture-only-not-a-secret"));
    fixture
        .discover(true)
        .assert_success("root discovery needs no credential value");
    let missing = fixture.tool(json!({"Action":"preflight"}));
    missing.assert_failure("launch preflight requires the named variable");
    assert!(missing
        .stderr
        .contains("Required launch environment is missing: TELEX_BOOTSTRAP_TEST_CREDENTIAL"));
    let mut launch = fixture.tool_command(json!({"Action":"preflight"}), true);
    launch.env(
        "TELEX_BOOTSTRAP_TEST_CREDENTIAL",
        "fixture-only-not-a-secret",
    );
    run_with_timeout(launch, Duration::from_secs(30))
        .assert_success("launch preflight succeeds in the correct environment");
    assert_eq!(std::fs::read(fixture.record_path()).unwrap(), original);
    assert!(!fixture.registry.exists());
}

#[test]
fn unsafe_record_authority_and_missing_auth_features_are_refused() {
    let fixture = Fixture::new();
    fixture
        .tool(fixture.parameters())
        .assert_success("create authority fixture");
    let mut command = fixture.process(Path::new("pwsh"));
    command
        .env("TELEX_TEST_RECORD", fixture.record_path())
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference='Stop'; $p=$env:TELEX_TEST_RECORD; \
             if ($IsWindows) { \
               $f=[IO.FileInfo]::new($p); \
               $a=[IO.FileSystemAclExtensions]::GetAccessControl($f,[Security.AccessControl.AccessControlSections]::Access); \
               $s=[Security.Principal.SecurityIdentifier]::new('S-1-1-0'); \
               $a.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($s,'Write','Allow')); \
               [IO.FileSystemAclExtensions]::SetAccessControl($f,$a) \
             } else { [IO.File]::SetUnixFileMode($p,[IO.UnixFileMode]438) }",
        ]);
    run_with_timeout(command, Duration::from_secs(15))
        .assert_success("make only disposable record unsafe");
    fixture
        .tool(json!({"Action": "verify"}))
        .assert_failure("record writable by another user is refused");
    let mut profile = telex::profiles::implicit_sqlite(None);
    profile.kind = "postgres".into();
    profile.auth = Some("entra".into());
    fixture
        .isolation
        .write_config(&telex::profiles::ConfigFile {
            default: None,
            backends: BTreeMap::from([("fixture".into(), profile)]),
        });
    let mut parameters = fixture.parameters();
    parameters["RecordPath"] = json!(fixture
        .isolation
        .root
        .join("auth")
        .join("installation.json"));
    if !cfg!(feature = "entra") {
        let output = fixture.tool(parameters);
        output.assert_failure("missing Watcher Entra support is refused before launch");
        assert!(
            output
                .stderr
                .contains("lacks the configured backend/authentication feature"),
            "{output:?}"
        );
    }
}

#[test]
fn record_launch_registration_shutdown_and_retained_registry() {
    let fixture = Fixture::new();
    fixture
        .tool(fixture.parameters())
        .assert_success("prepare launch record");
    fixture
        .tool(json!({"Action":"preflight"}))
        .assert_success("preflight in the environment inherited by the runtime");
    let mut command = fixture.process(&fixture.watcher);
    command
        .arg("--registry")
        .arg(&fixture.registry)
        .arg("--install-root")
        .arg(&fixture.isolation.install_root)
        .args(["--json", "run"])
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    let mut host = Host(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = fixture.management(&["status"]);
        if status["ok"] == true && status["result"]["value"]["productionReady"] == true {
            break;
        }
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "fixture runtime exited"
        );
        assert!(Instant::now() < deadline, "{status}");
        std::thread::sleep(Duration::from_millis(25));
    }
    let config = fixture.isolation.root.join("detector.json");
    std::fs::write(
        &config,
        r#"{"stdout":"{\"schemaVersion\":2,\"outcome\":\"idle\",\"nextState\":null}"}"#,
    )
    .unwrap();
    let registration = fixture.isolation.root.join("registration.txt");
    std::fs::write(
        &registration,
        json!({
            "schemaVersion": 2,
            "id": "bootstrap-proof",
            "command": [env!("CARGO_BIN_EXE_fake_detector"), config],
            "intervalSeconds": 30,
            "timeoutSeconds": 30,
            "backendProfile": "fixture",
            "sender": "service:watcher/bootstrap",
            "target": "project:bootstrap/root",
            "environmentAllowlist": ["TELEX_HOME", "TELEX_CONFIG", "LOCALAPPDATA"]
        })
        .to_string(),
    )
    .unwrap();
    assert_eq!(
        fixture.management(&["register", registration.to_str().unwrap()])["ok"],
        true
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let status = fixture.management(&["status"]);
        let watch = fixture.management(&["show", "bootstrap-proof"]);
        if status["result"]["value"]["senders"]
            .as_array()
            .unwrap()
            .iter()
            .any(|sender| sender["ready"] == true)
            && watch["result"]["value"]["lastSuccessAt"].is_string()
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "{status}\n{watch}\n{}",
            fixture.management(&["attempts", "bootstrap-proof"])
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    fixture
        .tool(json!({"Action":"verify"}))
        .assert_success("verify running installation without mutating it");
    assert_eq!(fixture.management(&["shutdown"])["ok"], true);
    let deadline = Instant::now() + Duration::from_secs(15);
    while host.0.try_wait().unwrap().is_none() {
        assert!(
            Instant::now() < deadline,
            "shutdown must exit the exact owner"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
    assert_eq!(
        fixture.management(&["status"])["error"]["code"],
        "runtime-not-running"
    );
    assert!(fixture.registry.exists());
    assert!(fixture.record_path().exists());
}
