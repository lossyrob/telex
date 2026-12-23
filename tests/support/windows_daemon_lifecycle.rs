use super::{
    configure_copilot_home, reconcile_report, seed_station_intent_for_external_producer,
    spawn_external_producer, station_intent_store_key, wait_until_push_restored, ProcessEnv,
};
use serde_json::Value;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::ptr;
use std::time::{Duration, Instant};
use telex::daemon_ipc::{self, HelloAck, Request, Response, ERROR_UNAUTHORIZED};
use tokio::io::BufReader;
use tokio::net::windows::named_pipe::ClientOptions;
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, HANDLE, WAIT_OBJECT_0};
use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OVERLAPPED;
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Daemon(Child);

impl Drop for Daemon {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(None)) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("fixture runtime")
}

fn start(env: &ProcessEnv, delay_exit: bool) -> (Daemon, Value) {
    assert!(env.bin.is_absolute());
    let mut command = env.command_with_session(&env.session_id);
    configure_copilot_home(&mut command, &env.home);
    command
        .args(["daemon", "serve"])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if delay_exit {
        // The diagnostic writer is intentionally detached. A loaded Windows
        // runner can spend >500 ms on ACL checks and durable replacement.
        // Use the existing process-proof window, still below the 5 s drain
        // deadline. Keep the undelayed abrupt-loss case and exact assertions.
        command.env("TELEX_TEST_POST_DRAIN_EXIT_DELAY_MS", "3000");
    }
    let mut daemon = Daemon(command.spawn().expect("start exact fixture binary"));
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let out = env.daemon_status();
        if out.code == Some(0) {
            let status = out.json("fixture daemon status");
            if status["instance_id"].is_string() {
                let cap = env.cap_json();
                assert_eq!(cap["server_pid"].as_u64(), Some(u64::from(daemon.0.id())));
                assert_eq!(cap["instance_id"], status["instance_id"]);
                return (daemon, status);
            }
        }
        assert!(daemon
            .0
            .try_wait()
            .expect("query fixture process")
            .is_none());
        assert!(Instant::now() < deadline, "no authenticated readiness");
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn stop(env: &ProcessEnv, daemon: &mut Daemon) {
    let result = env.run(
        [
            "--json",
            "daemon",
            "stop",
            "--drain",
            "--drain-timeout-ms",
            "5000",
        ],
        Duration::from_secs(8),
    );
    result.assert_success("authenticated fixture drain");
    let report = result.json("fixture drain receipt");
    assert_eq!(report["exited"], true);
    assert_eq!(
        report["server_pid"].as_u64(),
        Some(u64::from(daemon.0.id()))
    );
    assert!(
        daemon
            .0
            .try_wait()
            .expect("query the exact child handle")
            .is_some_and(|status| status.success()),
        "stop must return only after this daemon exits normally"
    );
}

fn history_path(env: &ProcessEnv, hash: &str) -> PathBuf {
    env.run_dir
        .with_file_name("telex-daemon-lifecycle")
        .join(format!("daemon-{hash}.lifecycle.ndjson"))
}

fn read_history(path: &Path) -> Vec<Value> {
    let bytes = telex::platform_fs::read_owner_only_file(path, 64 * 1024)
        .expect("read bounded owner-private history");
    assert!(bytes.ends_with(b"\n"));
    bytes
        .split_inclusive(|&byte| byte == b'\n')
        .map(|line| serde_json::from_slice(line).expect("complete diagnostic row"))
        .collect()
}

fn check_ready_history(env: &ProcessEnv, status: &Value) -> PathBuf {
    let cap = env.cap_json();
    let hash = cap["singleton_hash"].as_str().expect("singleton hash");
    let path = history_path(env, hash);
    crate::wait_until_path_exists(&path, Duration::from_secs(5));
    assert!(path.exists(), "publication self-report was not persisted");
    let rows = read_history(&path);
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    let build_id = env!("TELEX_SOURCE_REVISION");
    let expected_fields = if build_id == "unknown" {
        assert!(row.get("build_id").is_none());
        6
    } else {
        assert_eq!(row["build_id"], build_id);
        7
    };
    assert_eq!(
        row.as_object().expect("diagnostic record").len(),
        expected_fields + usize::from(row.get("daemon_host_contained").is_some())
    );
    assert_eq!(
        row["daemon_host_contained"],
        status["daemon_host_contained"]
    );
    assert_eq!(row["singleton_hash"], hash);
    assert_eq!(row["instance_id"], status["instance_id"]);
    assert_eq!(row["server_pid"], cap["server_pid"]);
    assert_eq!(row["server_start_time"], cap["server_start_time"]);
    assert!(row["server_pid"].as_u64().is_some_and(|pid| pid > 0));
    assert!(row["server_start_time"].as_u64().is_some_and(|at| at > 0));
    assert_eq!(row["observation"], "endpoint_published");
    assert!(row["at_ms"].as_i64().is_some_and(|ms| ms > 0));
    path
}

fn endpoint(hash: &str) -> String {
    format!(r"\\.\pipe\telex-daemon-{hash}")
}

#[test]
fn ready_and_intentional_drain_produce_attributed_self_reports() {
    let delays: &[bool] = if cfg!(debug_assertions) {
        &[false, true]
    } else {
        &[false]
    };
    for &delay_exit in delays {
        let env = ProcessEnv::new("lifecycle-intentional");
        let _scratch = Scratch(env.root.clone());
        let (mut daemon, status) = start(&env, delay_exit);
        let history = check_ready_history(&env, &status);
        let cap = env.cap_json();
        let hash = cap["singleton_hash"].as_str().expect("singleton hash");
        runtime().block_on(async {
            let pipe = ClientOptions::new()
                .open(endpoint(hash))
                .expect("fixture pipe");
            let mut reader = BufReader::new(pipe);
            daemon_ipc::write_json_line(
                reader.get_mut(),
                &daemon_ipc::client_hello(station_intent_store_key(&env)),
            )
            .await
            .expect("send fixture Hello");
            let hello: HelloAck = daemon_ipc::read_json_line(&mut reader)
                .await
                .expect("HelloAck");
            assert!(hello.accepted);
            daemon_ipc::write_json_line(reader.get_mut(), &Request::Drain { proof: None })
                .await
                .expect("send drain without admin proof");
            let response: Response = daemon_ipc::read_json_line(&mut reader)
                .await
                .expect("refusal");
            assert!(matches!(response, Response::Error { code, .. } if code == ERROR_UNAUTHORIZED));
        });
        env.attach(&env.session_id, "addr:fixture-drain");
        assert_eq!(read_history(&history).len(), 1);
        stop(&env, &mut daemon);

        let rows = read_history(&history);
        let observations: Vec<_> = rows
            .iter()
            .map(|row| {
                for field in ["instance_id", "server_pid", "server_start_time", "build_id"] {
                    assert_eq!(row.get(field), rows[0].get(field));
                }
                row["observation"].as_str().expect("observation")
            })
            .collect();
        let expected = [
            "endpoint_published",
            "authenticated_drain_requested",
            "exit_intent",
        ];
        assert!(expected.starts_with(&observations));
        if delay_exit {
            assert_eq!(observations, expected);
        }
        eprintln!(
            "fixture intentional drain: delayed_exit={delay_exit} exact_exit=true observations={observations:?} stage_present={}",
            history.with_extension("stage").exists()
        );
    }
}

#[test]
fn abrupt_loss_leaves_bridge_live_and_does_not_invent_an_exit_or_restart() {
    let mut env = ProcessEnv::new("lifecycle-abrupt");
    let _scratch = Scratch(env.root.clone());
    env.liveness_window_secs = 60;
    let (mut daemon, status) = start(&env, false);
    let history = check_ready_history(&env, &status);
    env.attach(&env.session_id, "addr:fixture-side");
    let session = &env.session_id;
    let address = "addr:fixture-push";
    let secret = "a".repeat(64);
    let mut bridge = spawn_external_producer(&env, session, &secret);
    let _seeded = runtime().block_on(seed_station_intent_for_external_producer(
        &env, session, address, &bridge, &secret,
    ));
    let report = reconcile_report(&env, session, None);
    assert_eq!(report["ran"], true);
    assert!(wait_until_push_restored(&env, session, address, Duration::from_secs(30)).is_some());
    let up = env.run(
        ["--json", "--address", address, "status"],
        Duration::from_secs(5),
    );
    up.assert_success("attendance while fixture daemon and bridge are live");
    let up = up.json("attended fixture status");
    assert_eq!(up["daemon_members"][0]["session_id"], session.as_str());
    assert_eq!(up["station_health"], "attended_push");
    assert_eq!(up["push_registered"], true);
    assert_eq!(up["durable_lease_live"], true);

    let cap = env.cap_json();
    let hash = cap["singleton_hash"].as_str().expect("singleton hash");
    daemon
        .0
        .kill()
        .expect("terminate only the owned daemon child");
    daemon.0.wait().expect("reap the terminated daemon");
    assert!(bridge
        .child
        .try_wait()
        .expect("query fixture bridge")
        .is_none());
    let gone = env.daemon_status();
    gone.assert_success("no-spawn daemon check after abrupt loss");
    assert_eq!(gone.json("no-spawn daemon status")["running"], false);
    let gone_text = env.run(["--text", "daemon", "status"], Duration::from_secs(5));
    gone_text.assert_success("daemon text status without authenticated status");
    assert!(gone_text.stdout.contains("daemon  unverified"));
    let down = env.run(
        ["--text", "--address", address, "status"],
        Duration::from_secs(5),
    );
    down.assert_success("no-spawn address check after abrupt loss");
    assert!(down.stdout.contains("daemon_members unknown"));
    let down_json = env.run(
        ["--json", "--address", address, "status"],
        Duration::from_secs(5),
    );
    down_json.assert_success("durable lease check after abrupt loss");
    let down_json = down_json.json("degraded fixture status");
    assert_eq!(down_json["durable_lease_live"], true);
    assert!(down_json.get("push_registered").is_none());
    assert_eq!(env.cap_json()["instance_id"], status["instance_id"]);
    runtime().block_on(async {
        let error = ClientOptions::new()
            .open(endpoint(hash))
            .expect_err("no-spawn checks must not bring up a pipe");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    });
    assert!(bridge
        .child
        .try_wait()
        .expect("query fixture bridge")
        .is_none());
    let rows = read_history(&history);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["observation"], "endpoint_published");
    eprintln!(
        "fixture abrupt loss: ready_membership=true ready_health=attended_push ready_registered=true \
         positive_no_endpoint=true successor=false bridge_live=true durable_lease_live=true \
         degraded_membership=unknown final_event=missing"
    );
}

fn writer_errors(env: &ProcessEnv, instance: &Value) -> Vec<daemon_ipc::RecentErrorStatus> {
    // CLI status is store-scoped and omits the daemon-wide writer errors.
    let cap = env.cap_json();
    runtime().block_on(async {
        let pipe = ClientOptions::new()
            .open(endpoint(cap["singleton_hash"].as_str().unwrap()))
            .unwrap();
        let mut reader = BufReader::new(pipe);
        daemon_ipc::write_json_line(
            reader.get_mut(),
            &daemon_ipc::client_hello(station_intent_store_key(env)),
        )
        .await
        .unwrap();
        let hello: HelloAck = daemon_ipc::read_json_line(&mut reader).await.unwrap();
        assert!(hello.accepted);
        daemon_ipc::write_json_line(
            reader.get_mut(),
            &Request::Status {
                store_key: None,
                detail: true,
                proof: Some(cap["admin_cap"].as_str().unwrap().into()),
            },
        )
        .await
        .unwrap();
        let Response::StatusReport { status } =
            daemon_ipc::read_json_line(&mut reader).await.unwrap()
        else {
            panic!("daemon-wide status unavailable");
        };
        assert_eq!(status.instance_id, instance.as_str().unwrap());
        status.recent_errors
    })
}

fn publication_or_refusal(
    env: &ProcessEnv,
    path: &Path,
    instance: &Value,
    residue: Option<&(Vec<u8>, Vec<u8>)>,
) -> Option<Value> {
    let deadline = Instant::now() + Duration::from_secs(8);
    let stage = path.with_extension("stage");
    loop {
        let rows = read_history(path);
        if let Some((original_history, original_stage)) = residue {
            let errors = writer_errors(env, instance);
            if errors.iter().any(|e| {
                e.kind == "LifecycleHistory"
                    && e.message == "diagnostic stage already exists; left unchanged"
            }) {
                assert_eq!(&fs::read(path).unwrap(), original_history);
                assert_eq!(&fs::read(&stage).unwrap(), original_stage);
                eprintln!("instance={instance} preserved {} stage bytes and {} history bytes; writer={errors:?}", original_stage.len(), original_history.len());
                return None;
            }
        } else if let Some(row) = rows.iter().find(|row| {
            row["instance_id"] == *instance && row["observation"] == "endpoint_published"
        }) {
            return Some(row.clone());
        }
        if Instant::now() >= deadline {
            let stage_len = fs::symlink_metadata(&stage).map(|m| m.len());
            panic!("missing publication/refusal for {instance}; stage bytes={stage_len:?}; history={rows:?}; daemon errors={:?}", writer_errors(env, instance));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn successor_records_exact_predecessor_after_abrupt_loss() {
    mixed_history(false);
    if cfg!(debug_assertions) {
        // Give A's asynchronous exit observation time to finish; this case must publish.
        mixed_history(true);
    }
}

fn mixed_history(delay_exit: bool) {
    let env = ProcessEnv::new("lifecycle-successor");
    let _scratch = Scratch(env.root.clone());
    let (mut original, a) = start(&env, delay_exit);
    let path = check_ready_history(&env, &a);
    stop(&env, &mut original);
    let stage = path.with_extension("stage");
    let residue = match fs::read(&stage) {
        Ok(bytes) if !delay_exit => Some((fs::read(&path).unwrap(), bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        other => panic!("unexpected post-drain stage: {:?}", other.map(|b| b.len())),
    };

    let (mut predecessor, b) = start(&env, false);
    assert_ne!(a["instance_id"], b["instance_id"]);
    let publication = publication_or_refusal(&env, &path, &b["instance_id"], residue.as_ref());
    predecessor.0.kill().expect("kill owned predecessor");
    predecessor.0.wait().expect("reap owned predecessor");

    let (mut successor, c) = start(&env, false);
    assert_ne!(b["instance_id"], c["instance_id"]);
    let record = publication_or_refusal(&env, &path, &c["instance_id"], residue.as_ref());
    if residue.is_none() {
        let published_at = publication.unwrap()["at_ms"].as_i64().unwrap();
        let record = record.unwrap();
        let gap = &record["previous_without_recorded_exit"];
        assert_eq!(gap["instance_id"], b["instance_id"]);
        assert_eq!(gap["last_observation_ms"].as_i64(), Some(published_at));
        assert!(0 < published_at && published_at <= record["at_ms"].as_i64().unwrap());
    }
    stop(&env, &mut successor);
}

struct HeldOplock {
    file: File,
    event: OwnedHandle,
    pending: Box<OVERLAPPED>,
}

impl HeldOplock {
    fn request(path: &Path) -> Self {
        // A test-owned level-1 NTFS oplock; only dropping this handle acknowledges the break.
        const FSCTL_REQUEST_OPLOCK_LEVEL_1: u32 = 0x90000;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(FILE_FLAG_OVERLAPPED)
            .open(path)
            .expect("open fixture history for oplock");
        let raw = unsafe { CreateEventW(ptr::null(), 1, 0, ptr::null()) };
        assert_ne!(raw, 0, "create oplock completion event");
        let event = unsafe { OwnedHandle::from_raw_handle(raw as _) };
        let mut pending: Box<OVERLAPPED> = Box::new(unsafe { std::mem::zeroed() });
        pending.hEvent = raw;
        let mut bytes = 0;
        let ok = unsafe {
            DeviceIoControl(
                file.as_raw_handle() as HANDLE,
                FSCTL_REQUEST_OPLOCK_LEVEL_1,
                ptr::null(),
                0,
                ptr::null_mut(),
                0,
                &mut bytes,
                &mut *pending,
            )
        };
        assert_eq!(ok, 0, "oplock must be pending");
        assert_eq!(
            io::Error::last_os_error().raw_os_error(),
            Some(ERROR_IO_PENDING as i32)
        );
        Self {
            file,
            event,
            pending,
        }
    }

    fn wait_for_break(&mut self) {
        let handle = self.file.as_raw_handle() as HANDLE;
        assert_eq!(
            unsafe { WaitForSingleObject(self.event.as_raw_handle() as HANDLE, 8_000) },
            WAIT_OBJECT_0,
            "daemon diagnostic worker did not attempt the oplocked history"
        );
        let mut bytes = 0;
        assert_ne!(
            unsafe { GetOverlappedResult(handle, &*self.pending, &mut bytes, 0) },
            0,
            "level-1 oplock break was not confirmed"
        );
    }
}

impl Drop for HeldOplock {
    fn drop(&mut self) {
        let handle = self.file.as_raw_handle() as HANDLE;
        let mut bytes = 0;
        unsafe {
            // Keep the OVERLAPPED alive even if the test failed before an oplock break.
            CancelIoEx(handle, &*self.pending);
            GetOverlappedResult(handle, &*self.pending, &mut bytes, 1);
        }
    }
}

#[test]
fn stop_confirms_exact_exit_while_actual_history_worker_is_oplock_stalled() {
    let env = ProcessEnv::new("lifecycle-oplock");
    let _scratch = Scratch(env.root.clone());
    let preflight = env.daemon_status();
    preflight.assert_success("discover the fixture singleton without starting it");
    let metadata = preflight.json("no-spawn fixture metadata");
    assert_eq!(metadata["running"], false);
    let hash = metadata["singleton_hash"]
        .as_str()
        .expect("fixture singleton");
    let history = history_path(&env, hash);
    telex::platform_fs::ensure_owner_private_dir(history.parent().unwrap())
        .expect("create the fixture diagnostic directory");
    let seed = format!(
        "{{\"at_ms\":1,\"singleton_hash\":\"{hash}\",\"instance_id\":\"inst-{}\",\"observation\":\"endpoint_published\"}}\n",
        "a".repeat(64)
    );
    telex::platform_fs::write_owner_only_file_exact(&history, seed.as_bytes())
        .expect("create the fixture-owned history");
    let mut held = HeldOplock::request(&history);
    let (mut daemon, _) = start(&env, false);
    held.wait_for_break();
    assert!(daemon
        .0
        .try_wait()
        .expect("query fixture process")
        .is_none());
    let started = Instant::now();
    stop(&env, &mut daemon);
    eprintln!(
        "fixture stalled diagnostics: oplock_break=true held_through_exact_normal_exit=true drain_ms={}",
        started.elapsed().as_millis()
    );
    drop(held);
    assert_eq!(
        fs::read(&history).expect("read fixture history"),
        seed.as_bytes()
    );
    assert!(!history.with_extension("stage").exists());
}
