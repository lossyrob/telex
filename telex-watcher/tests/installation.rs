#![cfg(all(
    feature = "sqlite",
    any(windows, target_os = "linux", target_os = "macos")
))]

#[path = "../../tests/support/telex_isolation.rs"]
mod isolation;

use isolation::{run_with_timeout, CliOutput, Isolation};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

struct Fixture {
    isolation: Isolation,
    watcher: PathBuf,
    registry: PathBuf,
    user_home: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let isolation = Isolation::new("watcher-installation");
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
        let mut fixture = Fixture::new();
        fixture.registry = fixture
            .isolation
            .home
            .join("runtime")
            .join("managed.sqlite");
        let mut parameters = fixture.parameters();
        parameters["Managed"] = json!(true);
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
