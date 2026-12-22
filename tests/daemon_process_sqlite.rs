#![cfg(feature = "sqlite")]

use serde_json::Value;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[cfg(windows)]
#[path = "support/windows_daemon_lifecycle.rs"]
mod windows_daemon_lifecycle;

static NEXT_ENV: AtomicUsize = AtomicUsize::new(1);
static NEXT_CAPTURE: AtomicUsize = AtomicUsize::new(1);

#[derive(Debug)]
struct CmdOutput {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    timed_out: bool,
}

impl CmdOutput {
    fn assert_success(&self, context: &str) {
        assert!(
            !self.timed_out && self.code == Some(0),
            "{context} failed: code={:?} timed_out={} stdout={} stderr={}",
            self.code,
            self.timed_out,
            self.stdout,
            self.stderr
        );
    }

    fn assert_failure(&self, context: &str) {
        assert!(
            self.timed_out || self.code != Some(0),
            "{context} unexpectedly succeeded: stdout={} stderr={}",
            self.stdout,
            self.stderr
        );
    }

    fn json(&self, context: &str) -> Value {
        serde_json::from_str(&self.stdout).unwrap_or_else(|e| {
            panic!(
                "{context} did not emit JSON: {e}; code={:?} stdout={} stderr={}",
                self.code, self.stdout, self.stderr
            )
        })
    }
}

#[derive(Debug)]
struct ProcessEnv {
    bin: PathBuf,
    daemon_executable: Mutex<PathBuf>,
    root: PathBuf,
    home: PathBuf,
    run_dir: PathBuf,
    db: PathBuf,
    state_dir: PathBuf,
    session_id: String,
    liveness_window_secs: i64,
}

impl ProcessEnv {
    fn new(name: &str) -> Self {
        let id = NEXT_ENV.fetch_add(1, Ordering::SeqCst);
        let root = process_test_root(id);
        let db = root.join("db.sqlite");
        let state_dir = root.join("state");
        Self::with_paths(name, root, db, state_dir)
    }

    fn with_shared_store(name: &str, db: PathBuf, state_dir: PathBuf) -> Self {
        let id = NEXT_ENV.fetch_add(1, Ordering::SeqCst);
        let root = process_test_root(id);
        Self::with_paths(name, root, db, state_dir)
    }

    fn with_paths(name: &str, root: PathBuf, db: PathBuf, state_dir: PathBuf) -> Self {
        let home = root.join("h");
        let run_dir = root.join("r");
        #[cfg(windows)]
        {
            create_owner_private_daemon_fixture_dir(&root);
            create_owner_private_daemon_fixture_dir(&home);
            create_owner_private_daemon_fixture_dir(&run_dir);
        }
        #[cfg(not(windows))]
        std::fs::create_dir_all(&root).expect("create test root");
        std::fs::create_dir_all(&state_dir).expect("create lock state dir");
        Self {
            bin: telex_bin(),
            daemon_executable: Mutex::new(telex_bin()),
            root,
            home,
            run_dir,
            db,
            state_dir,
            session_id: format!("{name}-session"),
            liveness_window_secs: 0,
        }
    }

    fn command_with_session(&self, session: &str) -> Command {
        let mut cmd = Command::new(&self.bin);
        self.configure_command(&mut cmd, session);
        cmd
    }

    #[cfg(any(windows, target_os = "linux"))]
    fn set_daemon_executable(&self, executable: &Path) {
        *self.daemon_executable.lock().unwrap() = executable.to_path_buf();
    }

    fn configure_command(&self, cmd: &mut Command, session: &str) {
        cmd.env("TELEX_HOME", &self.home)
            .env("TELEX_RUN_DIR", &self.run_dir)
            .env("TELEX_DB", &self.db)
            .env("TELEX_INSTALL_ROOT", self.root.join("install"))
            .env("TELEX_CONFIG", self.home.join("config.toml"))
            .env("TELEX_SESSION_ID", session)
            .env("TELEX_RECONNECT_GRACE_MS", "3000")
            .env(
                "TELEX_LIVENESS_WINDOW_SECS",
                self.liveness_window_secs.to_string(),
            )
            .env_remove("TELEX_BACKEND")
            .env_remove("TELEX_ADDRESS")
            .env_remove("TELEX_SESSION_PID");
        #[cfg(windows)]
        {
            cmd.env("LOCALAPPDATA", &self.state_dir);
        }
        #[cfg(not(windows))]
        {
            cmd.env("XDG_STATE_HOME", &self.state_dir);
        }
    }

    fn run<I, S>(&self, args: I, timeout: Duration) -> CmdOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        self.run_with_session(&self.session_id, args, timeout)
    }

    fn run_with_session<I, S>(&self, session: &str, args: I, timeout: Duration) -> CmdOutput
    where
        I: IntoIterator<Item = S>,
        S: AsRef<std::ffi::OsStr>,
    {
        let mut cmd = self.command_with_session(session);
        cmd.args(args);
        run_command_with_capture(cmd, &self.root, timeout)
    }

    fn attach(&self, session: &str, address: &str) -> Value {
        let out = self.run_with_session(
            session,
            [
                "--json",
                "--address",
                address,
                "attach",
                "--session",
                session,
                "--description",
                "process integration test",
            ],
            Duration::from_secs(8),
        );
        out.assert_success("attach");
        out.json("attach")
    }

    fn daemon_status(&self) -> CmdOutput {
        self.run(["--json", "daemon", "status"], Duration::from_secs(4))
    }

    fn daemon_identity(&self) -> Option<(u32, u64)> {
        let cap_path = self.cap_path()?;
        let cap: Value = serde_json::from_slice(&std::fs::read(cap_path).ok()?).ok()?;
        let pid = cap
            .get("server_pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())?;
        let start_time = cap.get("server_start_time").and_then(Value::as_u64)?;
        Some((pid, start_time))
    }

    fn stop_daemon_best_effort(&self) -> bool {
        let Some((pid, start_time)) = self.daemon_identity() else {
            return false;
        };
        let executable = self.daemon_executable.lock().unwrap().clone();
        let mut stop = Command::new(executable);
        self.configure_command(&mut stop, &self.session_id);
        stop.args(["--json", "daemon", "stop", "--drain"]);
        let _ = run_command_with_capture(stop, &self.root, Duration::from_secs(30));
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if !telex::session_watch::process_alive_with_start_time(pid, Some(start_time)) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn wait_until_not_running(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            let status = self.daemon_status();
            if status.code == Some(0) {
                let json = status.json("daemon status");
                if json.get("running").and_then(Value::as_bool) == Some(false) {
                    return true;
                }
            } else {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }

    fn cap_json(&self) -> Value {
        let path = self.cap_path().unwrap_or_else(|| {
            panic!(
                "no daemon cap file found in run dir {}",
                self.run_dir.display()
            )
        });
        let text = std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("reading cap file {}: {e}", path.display()));
        serde_json::from_str(&text)
            .unwrap_or_else(|e| panic!("parsing cap file {}: {e}", path.display()))
    }

    fn cap_path(&self) -> Option<PathBuf> {
        std::fs::read_dir(&self.run_dir)
            .ok()?
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| {
                path.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|name| name.starts_with("daemon-") && name.ends_with(".cap"))
            })
    }

    fn daemon_pid(&self) -> u32 {
        self.cap_json()
            .get("server_pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok())
            .expect("cap file contains server_pid")
    }
}

impl Drop for ProcessEnv {
    fn drop(&mut self) {
        let _ = self.stop_daemon_best_effort();
    }
}

fn telex_bin() -> PathBuf {
    if let Some(path) = option_env!("CARGO_BIN_EXE_telex") {
        return PathBuf::from(path);
    }
    let exe = std::env::current_exe().expect("current test exe");
    let dir = exe.parent().expect("test exe dir");
    let target_dir = if dir.file_name().and_then(|n| n.to_str()) == Some("deps") {
        dir.parent().expect("target debug dir")
    } else {
        dir
    };
    target_dir.join(format!("telex{}", std::env::consts::EXE_SUFFIX))
}

#[cfg(windows)]
fn process_test_root(id: usize) -> PathBuf {
    let local = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let base = local
        .ancestors()
        .last()
        .expect("Windows local path has a volume root");
    for attempt in 0..100 {
        let root = base.join(format!(
            "telex-process-tx{}-{:x}-{id}-{attempt}",
            std::process::id(),
            process_run_nonce()
        ));
        if create_owner_private_daemon_fixture_dir(&root) {
            return root;
        }
    }
    panic!("could not allocate a unique Windows process-test root");
}

#[cfg(not(windows))]
fn process_test_root(id: usize) -> PathBuf {
    use std::os::unix::fs::DirBuilderExt;
    for attempt in 0..100 {
        let root = PathBuf::from("/tmp").join(format!(
            "tx{}-{:x}-{id}-{attempt}",
            std::process::id(),
            process_run_nonce()
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&root) {
            Ok(()) => return root,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => panic!(
                "creating unique process-test root {}: {error}",
                root.display()
            ),
        }
    }
    panic!("could not allocate a unique Unix process-test root");
}

fn process_run_nonce() -> u128 {
    static NONCE: std::sync::OnceLock<u128> = std::sync::OnceLock::new();
    *NONCE.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time is after Unix epoch")
            .as_nanos()
    })
}

#[cfg(windows)]
fn create_owner_private_daemon_fixture_dir(path: &Path) -> bool {
    use std::ffi::{c_void, OsStr};
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, TokenUser, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let sid = current_user_sid_string();
    let sddl = format!("O:{sid}G:{sid}D:P(A;OICI;GA;;;{sid})");
    let mut descriptor: *mut c_void = std::ptr::null_mut();
    let sddl_wide = wide_null(OsStr::new(&sddl));
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            sddl_wide.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    assert_ne!(
        ok,
        0,
        "building owner-only test directory security descriptor: {}",
        std::io::Error::last_os_error()
    );

    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let path_wide = wide_null(path.as_os_str());
    let ok = unsafe { CreateDirectoryW(path_wide.as_ptr(), &attrs) };
    unsafe {
        LocalFree(descriptor);
    }
    let created = if ok == 0 {
        let err = unsafe { GetLastError() };
        assert_eq!(
            err,
            ERROR_ALREADY_EXISTS,
            "creating owner-only test daemon directory {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        );
        false
    } else {
        true
    };

    fn current_user_sid_string() -> String {
        use std::mem::{size_of, MaybeUninit};

        let mut token = 0;
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        assert_ne!(
            ok,
            0,
            "opening current process token: {}",
            std::io::Error::last_os_error()
        );
        let mut needed = 0u32;
        unsafe {
            GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut needed);
        }
        assert!(needed > 0, "querying token user buffer length");
        // Match the production TOKEN_USER alignment without initializing the SID tail.
        let mut buf = vec![
            MaybeUninit::<TOKEN_USER>::uninit();
            (needed as usize).div_ceil(size_of::<TOKEN_USER>())
        ];
        let ok = unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                buf.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            unsafe {
                CloseHandle(token);
            }
            panic!(
                "reading current token user: {}",
                std::io::Error::last_os_error()
            );
        }
        let token_user = buf.as_ptr().cast::<TOKEN_USER>();
        assert_eq!(
            std::mem::align_of_val(&buf[0]),
            std::mem::align_of::<TOKEN_USER>(),
            "the allocation element must guarantee TOKEN_USER alignment"
        );
        assert!(
            token_user.is_aligned(),
            "TOKEN_USER pointer before dereference"
        );
        let token_user = unsafe { &*token_user };
        let mut sid_ptr: *mut u16 = std::ptr::null_mut();
        let ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) };
        unsafe {
            CloseHandle(token);
        }
        assert_ne!(
            ok,
            0,
            "converting current SID to string: {}",
            std::io::Error::last_os_error()
        );
        let sid = unsafe { wide_ptr_to_string(sid_ptr) };
        unsafe {
            LocalFree(sid_ptr as *mut c_void);
        }
        sid
    }

    fn wide_null(value: &OsStr) -> Vec<u16> {
        value.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    created
}

fn run_command_with_capture(mut cmd: Command, root: &Path, timeout: Duration) -> CmdOutput {
    let capture_id = NEXT_CAPTURE.fetch_add(1, Ordering::SeqCst);
    #[cfg(windows)]
    let mut invocation = serde_json::json!({
        "program": cmd.get_program().to_string_lossy(),
        "args": cmd.get_args().map(|arg| arg.to_string_lossy()).collect::<Vec<_>>(),
    });
    let capture_dir = root.join("cmd");
    std::fs::create_dir_all(&capture_dir).expect("create command capture dir");
    let stdout_path = capture_dir.join(format!("cmd-{capture_id}.out"));
    let stderr_path = capture_dir.join(format!("cmd-{capture_id}.err"));
    let mut stdout_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&stdout_path)
        .unwrap_or_else(|e| panic!("opening stdout capture {}: {e}", stdout_path.display()));
    let mut stderr_file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .read(true)
        .write(true)
        .open(&stderr_path)
        .unwrap_or_else(|e| panic!("opening stderr capture {}: {e}", stderr_path.display()));
    cmd.stdout(Stdio::from(
        stdout_file.try_clone().expect("clone stdout capture"),
    ))
    .stderr(Stdio::from(
        stderr_file.try_clone().expect("clone stderr capture"),
    ));

    let child = cmd.spawn().unwrap_or_else(|e| {
        panic!(
            "spawning command failed; stdout={} stderr={}: {e}",
            stdout_path.display(),
            stderr_path.display()
        )
    });
    #[cfg(windows)]
    {
        invocation["pid"] = child.id().into();
    }
    let (code, timed_out) = wait_status_with_timeout_raw(child, timeout);
    let stdout = read_capture(&mut stdout_file, &stdout_path);
    let stderr = read_capture(&mut stderr_file, &stderr_path);
    #[cfg(windows)]
    {
        invocation["exit_code"] = serde_json::json!(code);
        invocation["timed_out"] = timed_out.into();
        if let Some(evidence) = std::env::var_os("TELEX_PROCESS_EVIDENCE") {
            let evidence = PathBuf::from(evidence);
            let name = format!("{}-cmd-{capture_id}", std::process::id());
            std::fs::create_dir_all(&evidence).expect("create process evidence directory");
            std::fs::copy(&stdout_path, evidence.join(format!("{name}.out")))
                .expect("preserve child stdout");
            std::fs::copy(&stderr_path, evidence.join(format!("{name}.err")))
                .expect("preserve child stderr");
            std::fs::write(
                evidence.join(format!("{name}.json")),
                serde_json::to_vec_pretty(&invocation).expect("serialize child invocation"),
            )
            .expect("preserve child invocation");
        }
    }
    #[cfg(windows)]
    if let Some(exception) = windows_abnormal_exit_status(code) {
        panic!(
            "command exited through abnormal Windows status 0x{exception:08x}; \
             invocation={invocation} stdout_path={} stderr_path={} stdout={} stderr={}",
            stdout_path.display(),
            stderr_path.display(),
            stdout.trim(),
            stderr.trim()
        );
    }
    CmdOutput {
        code,
        stdout: stdout.trim().to_string(),
        stderr: stderr.trim().to_string(),
        timed_out,
    }
}

#[cfg(windows)]
fn windows_abnormal_exit_status(code: Option<i32>) -> Option<u32> {
    let raw = code? as u32;
    (raw > u8::MAX as u32).then_some(raw)
}

fn read_capture(file: &mut std::fs::File, path: &Path) -> String {
    file.seek(SeekFrom::Start(0))
        .unwrap_or_else(|e| panic!("seeking capture {}: {e}", path.display()));
    let mut text = String::new();
    file.read_to_string(&mut text)
        .unwrap_or_else(|e| panic!("reading capture {}: {e}", path.display()));
    text
}

fn wait_until_path_exists(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for {}", path.display());
}

fn copilot_session_bridge_dir(home: &Path, session: &str) -> PathBuf {
    home.join(".copilot")
        .join("session-state")
        .join(session)
        .join("extensions")
        .join("telex-bridge")
}

fn copilot_bridge_root(home: &Path) -> PathBuf {
    home.join(".copilot").join("telex-bridge")
}

fn copilot_bridge_bindings_path(home: &Path, session: &str) -> PathBuf {
    copilot_bridge_root(home).join(format!("{session}.bindings.json"))
}

fn copilot_bridge_registry_path(home: &Path, session: &str) -> PathBuf {
    copilot_bridge_root(home).join(format!("{session}.json"))
}

fn copilot_turn_guard_state_path(env: &ProcessEnv, session: &str) -> PathBuf {
    env.run_dir
        .join("copilot")
        .join("turn-guard")
        .join(format!("{session}.json"))
}

fn configure_copilot_home(cmd: &mut Command, home: &Path) {
    cmd.env("HOME", home).env("USERPROFILE", home);
}

#[cfg(windows)]
#[test]
fn windows_exit_status_must_be_an_ordinary_application_code() {
    assert_eq!(
        windows_abnormal_exit_status(Some(-1_073_740_940)),
        Some(0xc000_0374)
    );
    assert_eq!(
        windows_abnormal_exit_status(Some(0x4000_0015)),
        Some(0x4000_0015)
    );
    assert_eq!(windows_abnormal_exit_status(Some(255)), None);
    assert_eq!(windows_abnormal_exit_status(Some(256)), Some(256));
    assert_eq!(windows_abnormal_exit_status(None), None);
}

fn copilot_runtime_home(env: &ProcessEnv) -> PathBuf {
    env.home.clone()
}

struct CopilotBridgeArtifacts {
    bridge_dir: PathBuf,
    bindings: PathBuf,
    registry: PathBuf,
}

impl CopilotBridgeArtifacts {
    fn for_env(env: &ProcessEnv, session: &str) -> Self {
        let home = copilot_runtime_home(env);
        Self {
            bridge_dir: copilot_session_bridge_dir(&home, session),
            bindings: copilot_bridge_bindings_path(&home, session),
            registry: copilot_bridge_registry_path(&home, session),
        }
    }

    fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.bridge_dir);
        let _ = std::fs::remove_file(&self.bindings);
        let _ = std::fs::remove_file(&self.registry);
    }
}

impl Drop for CopilotBridgeArtifacts {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn wait_until_daemon_lists_waiter(env: &ProcessEnv, waiter_pid: u32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let status = env.daemon_status();
        if status.code == Some(0) {
            let status_json = status.json("daemon status while waiting for waiter");
            if let Some(waiters) = status_json.get("live_waiters").and_then(Value::as_array) {
                if waiters
                    .iter()
                    .any(|w| w.get("pid").and_then(Value::as_u64) == Some(waiter_pid as u64))
                {
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    panic!("timed out waiting for daemon to list waiter pid {waiter_pid}");
}

fn wait_status_with_timeout(child: std::process::Child, timeout: Duration) -> (Option<i32>, bool) {
    let outcome = wait_status_with_timeout_raw(child, timeout);
    #[cfg(windows)]
    if let Some(exception) = windows_abnormal_exit_status(outcome.0) {
        panic!("direct child exited through abnormal Windows status 0x{exception:08x}");
    }
    outcome
}

fn wait_status_with_timeout_raw(
    mut child: std::process::Child,
    timeout: Duration,
) -> (Option<i32>, bool) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => {
                let status = child.wait().expect("collect process status");
                return (status.code(), false);
            }
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let status = child.wait().expect("collect killed status");
                return (status.code(), true);
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(20)),
            Err(e) => panic!("waiting for child process: {e}"),
        }
    }
}

fn assert_text_contains_any(text: &str, needles: &[&str], context: &str) {
    let lower = text.to_ascii_lowercase();
    assert!(
        needles
            .iter()
            .any(|needle| lower.contains(&needle.to_ascii_lowercase())),
        "{context}: expected one of {needles:?} in {text:?}"
    );
}

fn message_id(json: &Value) -> i64 {
    json.get("id")
        .and_then(Value::as_i64)
        .expect("message id in wait JSON")
}

fn wait_for_message(env: &ProcessEnv, session: &str, address: &str, body: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut last = None;
    while Instant::now() < deadline {
        let out = env.run_with_session(
            session,
            [
                "--json",
                "--address",
                address,
                "wait",
                "--session",
                session,
                "--timeout-ms",
                "1500",
                "--hang-ms",
                "1000",
                "--reconnect-grace-ms",
                "3000",
            ],
            Duration::from_secs(5),
        );
        if out.code == Some(0) && !out.timed_out {
            let json = out.json("wait");
            assert_eq!(json.get("body").and_then(Value::as_str), Some(body));
            return json;
        }
        last = Some(out);
        std::thread::sleep(Duration::from_millis(100));
    }
    let last = last.expect("wait attempted");
    panic!(
        "wait never delivered message: code={:?} timed_out={} stdout={} stderr={}",
        last.code, last.timed_out, last.stdout, last.stderr
    );
}

#[test]
fn real_process_01_concurrent_first_use() {
    let env = ProcessEnv::new("real01");
    let workers = 8;
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(workers));
    let handles = (0..workers)
        .map(|i| {
            let barrier = barrier.clone();
            let bin = env.bin.clone();
            let home = env.home.clone();
            let run_dir = env.run_dir.clone();
            let db = env.db.clone();
            let config = env.home.join("config.toml");
            let state_dir = env.state_dir.clone();
            let capture_root = env.root.clone();
            std::thread::spawn(move || {
                barrier.wait();
                let session = format!("real01-s{i}");
                let address = format!("addr:real01-{i}");
                let mut cmd = Command::new(bin);
                cmd.env("TELEX_HOME", home)
                    .env("TELEX_RUN_DIR", run_dir)
                    .env("TELEX_DB", db)
                    .env("TELEX_CONFIG", config)
                    .env("TELEX_SESSION_ID", &session)
                    .env("TELEX_RECONNECT_GRACE_MS", "3000")
                    .env("TELEX_LIVENESS_WINDOW_SECS", "0")
                    .env_remove("TELEX_BACKEND")
                    .env_remove("TELEX_ADDRESS")
                    .env_remove("TELEX_SESSION_PID")
                    .args([
                        "--json",
                        "--address",
                        &address,
                        "attach",
                        "--session",
                        &session,
                        "--description",
                        "herd worker",
                    ]);
                #[cfg(windows)]
                {
                    cmd.env("LOCALAPPDATA", state_dir);
                }
                #[cfg(not(windows))]
                {
                    cmd.env("XDG_STATE_HOME", state_dir);
                }
                run_command_with_capture(cmd, &capture_root, Duration::from_secs(8))
            })
        })
        .collect::<Vec<_>>();

    let mut owner_ids = Vec::new();
    for handle in handles {
        let out = handle.join().expect("attach worker thread");
        out.assert_success("concurrent attach");
        let json = out.json("concurrent attach");
        owner_ids.push(
            json.get("owner_instance_id")
                .and_then(Value::as_str)
                .expect("owner instance id")
                .to_string(),
        );
    }
    owner_ids.sort();
    owner_ids.dedup();
    assert_eq!(
        owner_ids.len(),
        1,
        "all workers should register with one daemon"
    );

    let status = env.daemon_status();
    status.assert_success("daemon status after herd");
    let status_json = status.json("daemon status after herd");
    assert_eq!(
        status_json.get("instance_id").and_then(Value::as_str),
        Some(owner_ids[0].as_str())
    );
    let cap = env.cap_json();
    assert_eq!(
        cap.get("instance_id").and_then(Value::as_str),
        Some(owner_ids[0].as_str())
    );
    assert!(
        cap.get("server_start_time")
            .and_then(Value::as_u64)
            .is_some_and(|start_time| start_time > 0),
        "daemon cap file must include server_start_time: {cap}"
    );
    assert_ne!(env.daemon_pid(), std::process::id());
}

#[test]
fn real_process_02_second_instance_and_store_lock() {
    let first = ProcessEnv::new("real02-a");
    first.attach("real02-a-session", "addr:real02-a");

    let second_serve = first.run(["daemon", "serve"], Duration::from_secs(3));
    second_serve.assert_failure("second daemon serve");
    assert!(
        !second_serve.timed_out,
        "second daemon serve should fail closed quickly"
    );
    assert_text_contains_any(
        &format!("{} {}", second_serve.stdout, second_serve.stderr),
        &["already", "live", "exists", "busy", "first instance"],
        "second daemon refusal",
    );

    let second =
        ProcessEnv::with_shared_store("real02-b", first.db.clone(), first.state_dir.clone());
    let locked = second.run_with_session(
        "real02-b-session",
        [
            "--json",
            "--address",
            "addr:real02-b",
            "attach",
            "--session",
            "real02-b-session",
            "--description",
            "store lock contender",
        ],
        Duration::from_secs(5),
    );
    locked.assert_failure("second config root same sqlite store");
    assert!(
        !locked.timed_out,
        "store-lock contention must fail closed rather than deadlock"
    );
    assert_text_contains_any(
        &format!("{} {}", locked.stdout, locked.stderr),
        &[
            "cannot acquire store lock",
            "lock",
            "another instance",
            "unsupported",
        ],
        "canonical store lock refusal",
    );
    second.stop_daemon_best_effort();
}

#[test]
fn real_process_14_os_trust_same_user_and_prebound() {
    let env = ProcessEnv::new("real14");
    let attached = env.attach("real14-session", "addr:real14");
    let owner = attached
        .get("owner_instance_id")
        .and_then(Value::as_str)
        .expect("owner instance");

    let status = env.daemon_status();
    status.assert_success("same-user daemon status");
    let status_json = status.json("same-user daemon status");
    assert_eq!(
        status_json.get("instance_id").and_then(Value::as_str),
        Some(owner)
    );
    env.stop_daemon_best_effort();

    #[cfg(target_os = "linux")]
    assert_hostile_prebound_endpoint_rejected_before_hello(&env);

    #[cfg(not(target_os = "linux"))]
    {
        // Different-OS-user and hostile pre-bound endpoint negatives depend on OS-specific
        // peer-credential primitives. Linux exercises the real pre-bound Unix socket path above;
        // Windows named-pipe owner/auth is covered here by the real same-user status path and by
        // the existing daemon helper tests for first-instance and verifier-before-Hello behavior.
    }
}

#[test]
fn real_process_idle_wait_timeout_is_not_hung() {
    let env = ProcessEnv::new("real-idle-wait");
    let session = "real-idle-wait-session";
    let address = "addr:real-idle-wait";
    env.attach(session, address);

    let idle = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "250",
            "--hang-ms",
            "1000",
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        idle.code,
        Some(2),
        "idle wait should timeout, not report daemon HUNG: stdout={} stderr={}",
        idle.stdout,
        idle.stderr
    );
    assert!(
        idle.stderr.contains("idle-timeout"),
        "timeout stderr should be explicit: {}",
        idle.stderr
    );
}

#[test]
fn real_process_wait_out_dir_writes_artifacts() {
    let env = ProcessEnv::new("real-out-dir");
    let session = "real-out-dir-session";
    let address = "addr:real-out-dir";
    env.attach(session, address);

    let out_dir = env.root.join("wait-out");
    let idle = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "250",
            "--hang-ms",
            "1000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        idle.code,
        Some(2),
        "idle wait should timeout: stdout={} stderr={}",
        idle.stdout,
        idle.stderr
    );

    let exit_code =
        std::fs::read_to_string(out_dir.join("exit.code")).expect("exit.code artifact written");
    assert_eq!(
        exit_code.trim(),
        "2",
        "artifact exit.code reflects the real wait exit, not the launcher"
    );

    let status: Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("status.json"))
            .expect("status.json artifact written"),
    )
    .expect("status.json parses");
    assert_eq!(
        status.get("outcome").and_then(Value::as_str),
        Some("idle-timeout")
    );
    assert_eq!(status.get("exit_code").and_then(Value::as_i64), Some(2));
    assert!(
        !out_dir.join("message.json").exists(),
        "no message.json on idle timeout"
    );
}

#[test]
fn real_process_attach_with_redirected_output_returns_after_daemon_spawn() {
    let env = ProcessEnv::new("real-attach-redirect");
    let session = "real-attach-redirect-session";
    let address = "addr:real-attach-redirect";
    let out = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "attach",
            "--session",
            session,
            "--description",
            "redirected attach should return",
        ],
        Duration::from_secs(8),
    );
    out.assert_success("redirected attach");
    let attached = out.json("redirected attach");
    assert_eq!(
        attached.get("address").and_then(Value::as_str),
        Some(address)
    );
}

#[test]
fn real_process_wait_without_daemon_does_not_spawn() {
    let env = ProcessEnv::new("real-wait-no-spawn");
    let session = "real-wait-no-spawn-session";
    let address = "addr:real-wait-no-spawn";
    let out_dir = env.root.join("wait-no-spawn");

    let wait = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "250",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ],
        Duration::from_secs(5),
    );
    assert_eq!(
        wait.code,
        Some(3),
        "wait should report daemon-gone rather than spawning a daemon: stdout={} stderr={}",
        wait.stdout,
        wait.stderr
    );
    assert!(
        wait.stderr.contains("daemon-gone"),
        "stderr should tell the agent to re-attach/recover: {}",
        wait.stderr
    );
    assert!(
        env.wait_until_not_running(Duration::from_millis(500)),
        "wait without a daemon must not auto-spawn one"
    );
}

#[test]
fn versioned_launcher_dispatches_to_current_binary() {
    let env = ProcessEnv::new("versioned-launcher");
    let install_root = env.root.join("install");
    let source = env.bin.to_string_lossy().into_owned();
    let root_arg = install_root.to_string_lossy().into_owned();
    let upgraded = env.run(
        [
            "--json",
            "upgrade",
            "--from",
            &source,
            "--version",
            "vtest-launcher",
            "--root",
            &root_arg,
            "--skip-drain",
        ],
        Duration::from_secs(8),
    );
    upgraded.assert_success("versioned upgrade");

    let launcher = install_root
        .join("bin")
        .join(format!("telex{}", std::env::consts::EXE_SUFFIX));
    assert!(
        launcher.exists(),
        "launcher exists at {}",
        launcher.display()
    );
    let mut cmd = Command::new(&launcher);
    cmd.env("TELEX_HOME", &env.home)
        .env("TELEX_RUN_DIR", &env.run_dir)
        .env("TELEX_DB", &env.db)
        .env("TELEX_CONFIG", env.home.join("config.toml"))
        .env("TELEX_SESSION_ID", &env.session_id)
        .arg("--json")
        .arg("version")
        .arg("--root")
        .arg(&install_root);
    #[cfg(windows)]
    {
        cmd.env("LOCALAPPDATA", &env.state_dir);
    }
    let out = run_command_with_capture(cmd, &env.root, Duration::from_secs(8));
    out.assert_success("launcher version");
    let json = out.json("launcher version");
    let version = json.get("version").expect("version field");
    assert_eq!(
        version
            .get("install")
            .and_then(|v| v.get("active_tag"))
            .and_then(Value::as_str),
        Some("vtest-launcher")
    );
    let current_exe = version
        .get("current_exe")
        .and_then(Value::as_str)
        .expect("current_exe");
    assert!(
        current_exe.contains("versions") && current_exe.contains("vtest-launcher"),
        "launcher should dispatch to versioned binary, got {current_exe}"
    );

    env.run(
        [
            "--json",
            "upgrade",
            "--from",
            &source,
            "--version",
            "vtest-next",
            "--root",
            &root_arg,
            "--skip-drain",
        ],
        Duration::from_secs(8),
    )
    .assert_success("upgrade next");
    let rollback = env.run(
        ["--json", "rollback", "--root", &root_arg, "--skip-drain"],
        Duration::from_secs(8),
    );
    rollback.assert_success("rollback to previous");
    let json = rollback.json("rollback");
    assert_eq!(
        json.get("switch")
            .and_then(|s| s.get("switched_to"))
            .and_then(Value::as_str),
        Some("vtest-launcher")
    );
    assert_eq!(
        std::fs::read_to_string(install_root.join("current"))
            .unwrap()
            .trim(),
        "vtest-launcher"
    );

    let empty_root = env.root.join("empty-install");
    let empty_root_arg = empty_root.to_string_lossy().into_owned();
    let missing_previous = env.run(
        [
            "--json",
            "rollback",
            "--root",
            &empty_root_arg,
            "--skip-drain",
        ],
        Duration::from_secs(8),
    );
    missing_previous.assert_failure("rollback without previous");
    assert!(
        missing_previous
            .stderr
            .contains("no previous installed version"),
        "stderr should name missing previous version: {}",
        missing_previous.stderr
    );

    let fake = env
        .root
        .join(format!("not-telex{}", std::env::consts::EXE_SUFFIX));
    std::fs::write(&fake, b"not a telex binary").expect("write fake source");
    let fake_arg = fake.to_string_lossy().into_owned();

    let out = env.run(
        [
            "--json",
            "upgrade",
            "--from",
            &fake_arg,
            "--version",
            "vbad",
            "--root",
            &empty_root_arg,
        ],
        Duration::from_secs(8),
    );
    out.assert_failure("upgrade rejects non-telex source");
    assert!(
        !empty_root.join("versions").join("vbad").exists(),
        "invalid source must fail before writing versions/vbad"
    );
}

#[test]
fn real_process_send_without_daemon_does_not_spawn() {
    let env = ProcessEnv::new("real-send-no-spawn");
    let sender = "real-send-no-spawn-session";
    let sender_addr = "addr:real-send-no-spawn-sender";
    let receiver_addr = "addr:real-send-no-spawn-receiver";

    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "no daemon",
            "--body",
            "should not spawn",
        ],
        Duration::from_secs(5),
    );
    sent.assert_failure("send without daemon");
    assert!(
        env.wait_until_not_running(Duration::from_millis(500)),
        "send without a daemon must not auto-spawn one"
    );
}

#[test]
fn watcher_private_send_returns_needs_attach_without_registering() {
    let env = ProcessEnv::new("watcher-private-send");
    let runtime = "watcher-runtime-uuid";
    let sender_addr = "addr:watcher-private-sender";
    let receiver_addr = "addr:watcher-private-receiver";

    env.attach(runtime, sender_addr);
    let detached = env.run_with_session(
        runtime,
        [
            "--json",
            "--address",
            sender_addr,
            "detach",
            "--session",
            runtime,
        ],
        Duration::from_secs(5),
    );
    detached.assert_success("detach Watcher sender");

    let mut command = env.command_with_session(runtime);
    command
        .env("TELEX_WATCHER_INTERNAL_SEND_ONCE_V1", runtime)
        .args([
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            runtime,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "strict private send",
            "--body",
            "must not re-register",
        ]);
    let private = run_command_with_capture(command, &env.root, Duration::from_secs(5));
    private.assert_success("private Watcher send");
    let response = private.json("private Watcher send");
    assert_eq!(response["type"], "error");
    assert_eq!(response["code"], "NeedsAttach");
    assert_eq!(response["needs_attach_reason"], "deliberately_detached");

    let status = env.run(
        ["--json", "--address", sender_addr, "status"],
        Duration::from_secs(5),
    );
    status.assert_success("status after private Watcher send");
    assert!(
        status.json("status")["daemon_members"]
            .as_array()
            .expect("daemon members array")
            .is_empty(),
        "private send must not restore sender membership"
    );
}

#[test]
fn mismatched_watcher_private_token_preserves_ordinary_send_output() {
    let env = ProcessEnv::new("watcher-private-mismatch");
    let session = "ordinary-send-session";
    let sender_addr = "addr:watcher-private-mismatch-sender";
    let receiver_addr = "addr:watcher-private-mismatch-receiver";
    let args = [
        "--json",
        "--address",
        sender_addr,
        "send",
        "--session",
        session,
        "--from",
        sender_addr,
        "--to",
        receiver_addr,
        "--subject",
        "ordinary send",
        "--body",
        "daemon is intentionally absent",
    ];

    let mut baseline = env.command_with_session(session);
    baseline.args(args);
    let baseline = run_command_with_capture(baseline, &env.root, Duration::from_secs(5));

    let mut mismatched = env.command_with_session(session);
    mismatched
        .env("TELEX_WATCHER_INTERNAL_SEND_ONCE_V1", "a-different-runtime")
        .args(args);
    let mismatched = run_command_with_capture(mismatched, &env.root, Duration::from_secs(5));

    assert_eq!(mismatched.code, baseline.code);
    assert_eq!(mismatched.stdout, baseline.stdout);
    assert_eq!(mismatched.stderr, baseline.stderr);
}

#[test]
fn ordinary_send_happy_path_is_identical_with_and_without_mismatched_watcher_token() {
    let sender = "ordinary-parity-sender";
    let receiver = "ordinary-parity-receiver";
    let sender_addr = "addr:ordinary-parity-sender";
    let receiver_addr = "addr:ordinary-parity-receiver";
    let send_args = [
        "--json",
        "--address",
        sender_addr,
        "send",
        "--session",
        sender,
        "--from",
        sender_addr,
        "--to",
        receiver_addr,
        "--subject",
        "ordinary parity",
        "--body",
        "identical happy path",
    ];

    // Perform the same successful ordinary send against two separate but equivalent stores: the
    // first message in each fresh store is deterministic, so a normal send with no private env and
    // one with a mismatched TELEX_WATCHER_INTERNAL_SEND_ONCE_V1 must be byte-for-byte identical.
    let run_send = |env: &ProcessEnv, token: Option<&str>| -> CmdOutput {
        env.attach(receiver, receiver_addr);
        env.attach(sender, sender_addr);
        let mut cmd = env.command_with_session(sender);
        if let Some(token) = token {
            cmd.env("TELEX_WATCHER_INTERNAL_SEND_ONCE_V1", token);
        }
        cmd.args(send_args);
        run_command_with_capture(cmd, &env.root, Duration::from_secs(6))
    };

    let baseline_env = ProcessEnv::new("ordinary-parity-baseline");
    let baseline = run_send(&baseline_env, None);
    baseline.assert_success("ordinary send without private token");

    let mismatched_env = ProcessEnv::new("ordinary-parity-mismatched");
    let mismatched = run_send(&mismatched_env, Some("a-different-runtime"));
    mismatched.assert_success("ordinary send with mismatched private token");

    assert_eq!(mismatched.code, baseline.code);
    assert_eq!(mismatched.stdout, baseline.stdout);
    assert_eq!(mismatched.stderr, baseline.stderr);
}

#[test]
fn real_process_wait_out_dir_delivers_message_artifact() {
    let env = ProcessEnv::new("real-out-dir-msg");
    let receiver = "real-out-dir-msg-receiver";
    let sender = "real-out-dir-msg-sender";
    let receiver_addr = "addr:real-out-dir-msg-receiver";
    let sender_addr = "addr:real-out-dir-msg-sender";
    let body = "delivered through --out-dir artifacts";

    env.attach(receiver, receiver_addr);
    env.attach(sender, sender_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "out-dir delivery",
            "--body",
            body,
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send before out-dir wait");

    let out_dir = env.root.join("wait-out-msg");
    let delivered = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "4000",
            "--hang-ms",
            "1000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ],
        Duration::from_secs(6),
    );
    assert_eq!(
        delivered.code,
        Some(0),
        "buffered message should deliver: stdout={} stderr={}",
        delivered.stdout,
        delivered.stderr
    );

    assert_eq!(
        std::fs::read_to_string(out_dir.join("exit.code"))
            .expect("exit.code artifact written")
            .trim(),
        "0"
    );
    let message: Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("message.json"))
            .expect("message.json artifact written"),
    )
    .expect("message.json parses");
    assert_eq!(message.get("body").and_then(Value::as_str), Some(body));
    assert_eq!(
        message.get("to").and_then(Value::as_str),
        Some(receiver_addr)
    );

    let status: Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("status.json"))
            .expect("status.json artifact written"),
    )
    .expect("status.json parses");
    assert_eq!(
        status.get("outcome").and_then(Value::as_str),
        Some("message")
    );
    let delivery: Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("delivery.json"))
            .expect("delivery.json artifact written"),
    )
    .expect("delivery.json parses");
    assert_eq!(
        delivery
            .get("message")
            .and_then(|m| m.get("body"))
            .and_then(Value::as_str),
        Some(body)
    );
    assert_eq!(
        delivery
            .get("delivery")
            .and_then(|d| d.get("delivery_role"))
            .and_then(Value::as_str),
        Some("to")
    );
}

#[test]
fn real_process_wait_min_attention_delivers_interrupt_and_leaves_background() {
    let env = ProcessEnv::new("real-min-attention");
    let receiver = "real-min-attention-receiver";
    let sender = "real-min-attention-sender";
    let receiver_addr = "addr:real-min-attention-receiver";
    let sender_addr = "addr:real-min-attention-sender";

    env.attach(receiver, receiver_addr);
    env.attach(sender, sender_addr);
    let background = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "background",
            "--body",
            "background body",
        ],
        Duration::from_secs(5),
    );
    background.assert_success("send background");
    let interrupt = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "interrupt",
            "--body",
            "interrupt body",
            "--attention",
            "interrupt",
        ],
        Duration::from_secs(5),
    );
    interrupt.assert_success("send interrupt");

    let out_dir = env.root.join("wait-min-attention");
    let filtered = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--min-attention",
            "interrupt",
            "--timeout-ms",
            "4000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ],
        Duration::from_secs(6),
    );
    assert_eq!(
        filtered.code,
        Some(0),
        "interrupt-eligible message should deliver: stdout={} stderr={}",
        filtered.stdout,
        filtered.stderr
    );
    let delivered: Value = serde_json::from_str(
        &std::fs::read_to_string(out_dir.join("message.json"))
            .expect("message.json artifact written"),
    )
    .expect("message.json parses");
    assert_eq!(
        delivered.get("subject").and_then(Value::as_str),
        Some("interrupt")
    );
    let id = message_id(&delivered);
    let ack = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "ack",
            "--session",
            receiver,
            "--id",
            &id.to_string(),
        ],
        Duration::from_secs(5),
    );
    ack.assert_success("ack interrupt");

    let background_delivered = wait_for_message(&env, receiver, receiver_addr, "background body");
    assert_eq!(
        background_delivered.get("subject").and_then(Value::as_str),
        Some("background")
    );
}

#[test]
fn real_process_delivery_role_metadata_for_primary_and_cc() {
    let env = ProcessEnv::new("real-delivery-role");
    let sender = "real-delivery-role-sender";
    let primary = "real-delivery-role-primary";
    let cc = "real-delivery-role-cc";
    let sender_addr = "addr:real-delivery-role-sender";
    let primary_addr = "addr:real-delivery-role-primary";
    let cc_addr = "addr:real-delivery-role-cc";

    env.attach(sender, sender_addr);
    env.attach(primary, primary_addr);
    env.attach(cc, cc_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            primary_addr,
            "--cc",
            cc_addr,
            "--subject",
            "role metadata",
            "--body",
            "role body",
            "--requires-disposition",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send role metadata");
    let sent_json = sent.json("send role metadata");
    let id = message_id(&sent_json);

    let cc_inbox = env.run_with_session(
        cc,
        ["--json", "--address", cc_addr, "inbox", "--all"],
        Duration::from_secs(5),
    );
    cc_inbox.assert_success("cc inbox");
    let cc_inbox_json = cc_inbox.json("cc inbox");
    let cc_item = cc_inbox_json
        .get("items")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|item| item.get("id").and_then(Value::as_i64) == Some(id))
        .expect("cc inbox item");
    assert_eq!(
        cc_item.get("delivery_role").and_then(Value::as_str),
        Some("cc")
    );
    assert_eq!(
        cc_item
            .get("requires_disposition_for_current_recipient")
            .and_then(Value::as_bool),
        Some(false)
    );

    let cc_read = env.run_with_session(
        cc,
        [
            "--json",
            "--address",
            cc_addr,
            "read",
            "--id",
            &id.to_string(),
        ],
        Duration::from_secs(5),
    );
    cc_read.assert_success("cc read");
    let cc_read_json = cc_read.json("cc read");
    assert_eq!(
        cc_read_json
            .get("delivery")
            .and_then(|d| d.get("delivery_role"))
            .and_then(Value::as_str),
        Some("cc")
    );

    let cc_wait = env.run_with_session(
        cc,
        [
            "--json",
            "--address",
            cc_addr,
            "wait",
            "--session",
            cc,
            "--timeout-ms",
            "250",
            "--hang-ms",
            "1000",
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        cc_wait.code,
        Some(2),
        "CC observer should not be woken/wedged by visibility-only delivery: stdout={} stderr={}",
        cc_wait.stdout,
        cc_wait.stderr
    );

    let wake_out_dir = env.root.join("cc-wake-wait");
    let mut wake_cmd = env.command_with_session(cc);
    wake_cmd
        .args([
            "--json",
            "--address",
            cc_addr,
            "wait",
            "--session",
            cc,
            "--wake-on-cc",
            "--timeout-ms",
            "5000",
            "--out-dir",
            wake_out_dir.to_str().expect("wake out dir is utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let wake_waiter = wake_cmd.spawn().expect("spawn wake-on-cc waiter");
    wait_until_path_exists(&wake_out_dir.join("wait.pid"), Duration::from_secs(3));
    let wake_waiter_pid: u32 = std::fs::read_to_string(wake_out_dir.join("wait.pid"))
        .expect("wake wait.pid written")
        .trim()
        .parse()
        .expect("wake wait.pid parses");
    let status = env
        .daemon_status()
        .json("daemon status with wake-on-cc waiter");
    assert!(
        status
            .get("live_waiters")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|w| {
                w.get("pid").and_then(Value::as_u64) == Some(wake_waiter_pid as u64)
                    && w.get("wake_on_cc").and_then(Value::as_bool) == Some(true)
            }),
        "daemon status should list wake-on-cc waiter pid {wake_waiter_pid}: {status}"
    );

    let wake_sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            primary_addr,
            "--cc",
            cc_addr,
            "--subject",
            "role metadata wake",
            "--body",
            "role wake body",
        ],
        Duration::from_secs(5),
    );
    wake_sent.assert_success("send role metadata wake");
    let wake_id = message_id(&wake_sent.json("send role metadata wake"));
    let (wake_code, wake_timed_out) = wait_status_with_timeout(wake_waiter, Duration::from_secs(6));
    assert_eq!(wake_code, Some(0), "wake-on-cc waiter should deliver");
    assert!(!wake_timed_out, "wake-on-cc waiter timed out");
    wait_until_path_exists(&wake_out_dir.join("exit.code"), Duration::from_secs(1));
    let wake_message: Value = serde_json::from_str(
        &std::fs::read_to_string(wake_out_dir.join("message.json")).expect("wake message.json"),
    )
    .expect("wake message json parses");
    assert_eq!(
        wake_message.get("id").and_then(Value::as_i64),
        Some(wake_id)
    );
    assert_eq!(
        wake_message.get("delivery_role").and_then(Value::as_str),
        Some("cc")
    );
    assert_eq!(
        wake_message
            .get("requires_disposition_for_current_recipient")
            .and_then(Value::as_bool),
        Some(false)
    );

    let primary_wait = wait_for_message(&env, primary, primary_addr, "role body");
    assert_eq!(
        primary_wait.get("delivery_role").and_then(Value::as_str),
        Some("to")
    );
    assert_eq!(
        primary_wait
            .get("requires_disposition_for_current_recipient")
            .and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn real_process_send_accepts_repeated_cc_flags() {
    let env = ProcessEnv::new("real-repeat-cc");
    let sender = "real-repeat-cc-sender";
    let primary = "real-repeat-cc-primary";
    let cc_one = "real-repeat-cc-one";
    let cc_two = "real-repeat-cc-two";
    let sender_addr = "addr:real-repeat-cc-sender";
    let primary_addr = "addr:real-repeat-cc-primary";
    let cc_one_addr = "addr:real-repeat-cc-one";
    let cc_two_addr = "addr:real-repeat-cc-two";

    env.attach(sender, sender_addr);
    env.attach(primary, primary_addr);
    env.attach(cc_one, cc_one_addr);
    env.attach(cc_two, cc_two_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            primary_addr,
            "--cc",
            cc_one_addr,
            "--cc",
            cc_two_addr,
            "--subject",
            "repeat cc",
            "--body",
            "repeat cc body",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send repeated cc");
    let id = message_id(&sent.json("send repeated cc"));

    for (session, address) in [(cc_one, cc_one_addr), (cc_two, cc_two_addr)] {
        let inbox = env.run_with_session(
            session,
            ["--json", "--address", address, "inbox", "--all"],
            Duration::from_secs(5),
        );
        inbox.assert_success("cc inbox repeated");
        let inbox_json = inbox.json("cc inbox repeated");
        assert!(
            inbox_json
                .get("items")
                .and_then(Value::as_array)
                .unwrap()
                .iter()
                .any(|item| {
                    item.get("id").and_then(Value::as_i64) == Some(id)
                        && item.get("delivery_role").and_then(Value::as_str) == Some("cc")
                }),
            "cc recipient {address} should see repeated-cc message: {inbox_json}"
        );
    }
}

#[test]
fn real_process_reply_accepts_cc_and_preserves_thread() {
    let env = ProcessEnv::new("real-reply-cc");
    let origin = "real-reply-cc-origin";
    let replier = "real-reply-cc-replier";
    let observer = "real-reply-cc-observer";
    let origin_addr = "addr:real-reply-cc-origin";
    let replier_addr = "addr:real-reply-cc-replier";
    let observer_addr = "addr:real-reply-cc-observer";

    env.attach(origin, origin_addr);
    env.attach(replier, replier_addr);
    env.attach(observer, observer_addr);
    let sent = env.run_with_session(
        origin,
        [
            "--json",
            "--address",
            origin_addr,
            "send",
            "--session",
            origin,
            "--from",
            origin_addr,
            "--to",
            replier_addr,
            "--subject",
            "root",
            "--body",
            "root body",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send root for reply");
    let root = sent.json("send root for reply");
    let root_id = message_id(&root);
    let root_thread = root
        .get("thread_id")
        .and_then(Value::as_i64)
        .expect("root thread id");

    let reply = env.run_with_session(
        replier,
        [
            "--json",
            "--address",
            replier_addr,
            "reply",
            "--session",
            replier,
            "--from",
            replier_addr,
            "--to-message",
            &root_id.to_string(),
            "--body",
            "reply body",
            "--cc",
            observer_addr,
        ],
        Duration::from_secs(5),
    );
    reply.assert_success("reply with cc");
    let reply_json = reply.json("reply with cc");
    let reply_id = message_id(&reply_json);
    assert_eq!(
        reply_json.get("parent_id").and_then(Value::as_i64),
        Some(root_id)
    );
    assert_eq!(
        reply_json.get("thread_id").and_then(Value::as_i64),
        Some(root_thread)
    );

    let observer_inbox = env.run_with_session(
        observer,
        ["--json", "--address", observer_addr, "inbox", "--all"],
        Duration::from_secs(5),
    );
    observer_inbox.assert_success("observer inbox for reply cc");
    let observer_json = observer_inbox.json("observer inbox for reply cc");
    assert!(
        observer_json
            .get("items")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|item| {
                item.get("id").and_then(Value::as_i64) == Some(reply_id)
                    && item.get("delivery_role").and_then(Value::as_str) == Some("cc")
            }),
        "observer should see cc reply in thread: {observer_json}"
    );
}

#[test]
fn real_process_reply_normalizes_inherited_subjects_only() {
    let env = ProcessEnv::new("real-reply-subject");
    let origin = "real-reply-subject-origin";
    let replier = "real-reply-subject-replier";
    let origin_addr = "addr:reply-subject-origin";
    let replier_addr = "addr:reply-subject-replier";
    env.attach(origin, origin_addr);
    env.attach(replier, replier_addr);

    for (parent_subject, expected) in [
        (Some("Status update"), Some("Re: Status update")),
        (
            Some(" \tRE :\n re:\tRe : Status update"),
            Some("Re: Status update"),
        ),
        (None, None),
    ] {
        let mut args = vec![
            "--json",
            "--address",
            origin_addr,
            "send",
            "--to",
            replier_addr,
            "--body",
            "root",
        ];
        if let Some(subject) = parent_subject {
            args.extend(["--subject", subject]);
        }
        let sent = env.run_with_session(origin, args, Duration::from_secs(5));
        sent.assert_success("send root for reply subject");
        let root_id = message_id(&sent.json("send root for reply subject"));
        let mut parent_id = root_id;
        for (session, address) in [(replier, replier_addr), (origin, origin_addr)] {
            let reply = env.run_with_session(
                session,
                [
                    "--json",
                    "--address",
                    address,
                    "reply",
                    "--to-message",
                    &parent_id.to_string(),
                    "--body",
                    "reply",
                ],
                Duration::from_secs(5),
            );
            reply.assert_success("reply with inherited subject");
            parent_id = message_id(&reply.json("reply with inherited subject"));
            let read = env.run_with_session(
                session,
                [
                    "--json",
                    "--address",
                    address,
                    "read",
                    "--id",
                    &parent_id.to_string(),
                ],
                Duration::from_secs(5),
            );
            read.assert_success("read inherited reply");
            assert_eq!(
                read.json("read inherited reply")["message"]["subject"].as_str(),
                expected
            );
        }

        for explicit in [" \tRE: Re: Authored subject  ", ""] {
            let reply = env.run_with_session(
                replier,
                [
                    "--json",
                    "--address",
                    replier_addr,
                    "reply",
                    "--to-message",
                    &root_id.to_string(),
                    "--subject",
                    explicit,
                    "--body",
                    "explicit reply",
                ],
                Duration::from_secs(5),
            );
            reply.assert_success("reply with explicit subject");
            let id = message_id(&reply.json("reply with explicit subject"));
            let read = env.run_with_session(
                replier,
                [
                    "--json",
                    "--address",
                    replier_addr,
                    "read",
                    "--id",
                    &id.to_string(),
                ],
                Duration::from_secs(5),
            );
            read.assert_success("read explicit reply");
            assert_eq!(
                read.json("read explicit reply")["message"]["subject"].as_str(),
                Some(explicit)
            );
        }

        let read = env.run_with_session(
            replier,
            [
                "--json",
                "--address",
                replier_addr,
                "read",
                "--id",
                &root_id.to_string(),
            ],
            Duration::from_secs(5),
        );
        read.assert_success("read unchanged parent");
        assert_eq!(
            read.json("read unchanged parent")["message"]["subject"].as_str(),
            parent_subject
        );
    }
}

#[test]
fn real_process_disposition_defaults_to_current_recipient_not_primary() {
    let env = ProcessEnv::new("real-disposition-recipient");
    let sender = "real-disposition-recipient-sender";
    let primary = "real-disposition-recipient-primary";
    let cc = "real-disposition-recipient-cc";
    let sender_addr = "addr:real-disposition-recipient-sender";
    let primary_addr = "addr:real-disposition-recipient-primary";
    let cc_addr = "addr:real-disposition-recipient-cc";

    env.attach(sender, sender_addr);
    env.attach(primary, primary_addr);
    env.attach(cc, cc_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            primary_addr,
            "--cc",
            cc_addr,
            "--subject",
            "recipient safety",
            "--body",
            "recipient body",
            "--requires-disposition",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send recipient safety");
    let id = message_id(&sent.json("send recipient safety"));

    let no_address = env.run_with_session(
        cc,
        ["--json", "handle", "--id", &id.to_string()],
        Duration::from_secs(5),
    );
    no_address.assert_failure("handle without address should fail");
    assert!(
        no_address.stderr.contains("--address") || no_address.stderr.contains("--recipient"),
        "failure should tell caller how to disambiguate: {}",
        no_address.stderr
    );

    let cc_handle = env.run_with_session(
        cc,
        [
            "--json",
            "--address",
            cc_addr,
            "handle",
            "--id",
            &id.to_string(),
        ],
        Duration::from_secs(5),
    );
    cc_handle.assert_success("cc handle");
    let cc_handle_json = cc_handle.json("cc handle");
    assert_eq!(
        cc_handle_json.get("recipient").and_then(Value::as_str),
        Some(cc_addr),
        "cc handle should not default to primary recipient"
    );

    let primary_inbox = env.run_with_session(
        primary,
        ["--json", "--address", primary_addr, "inbox", "--all"],
        Duration::from_secs(5),
    );
    primary_inbox.assert_success("primary inbox after cc handle");
    let primary_inbox_json = primary_inbox.json("primary inbox after cc handle");
    let primary_item = primary_inbox_json
        .get("items")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|item| item.get("id").and_then(Value::as_i64) == Some(id))
        .expect("primary inbox item");
    assert_eq!(
        primary_item.get("delivery_role").and_then(Value::as_str),
        Some("to")
    );
    assert_eq!(
        primary_item
            .get("requires_disposition_for_current_recipient")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        primary_item.get("latest_disposition"),
        Some(&Value::Null),
        "cc disposition must not clobber primary disposition"
    );
}

#[test]
fn real_process_station_stop_drains_waiter_and_preserves_next_message() {
    let env = ProcessEnv::new("real-station-stop");
    let receiver = "real-station-stop-receiver";
    let sender = "real-station-stop-sender";
    let next_receiver = "real-station-stop-next";
    let receiver_addr = "addr:real-station-stop-receiver";
    let sender_addr = "addr:real-station-stop-sender";
    env.attach(receiver, receiver_addr);
    env.attach(sender, sender_addr);

    let out_dir = env.root.join("station-stop-wait");
    let mut wait_cmd = env.command_with_session(receiver);
    wait_cmd
        .args([
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "10000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(3));
    let waiter_pid: u32 = std::fs::read_to_string(out_dir.join("wait.pid"))
        .expect("wait.pid written")
        .trim()
        .parse()
        .expect("wait.pid parses");
    assert!(waiter_pid > 0);

    let status = env.daemon_status().json("daemon status with waiter");
    assert!(
        status
            .get("live_waiters")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|w| w.get("pid").and_then(Value::as_u64) == Some(waiter_pid as u64)),
        "daemon status should list waiter pid {waiter_pid}: {status}"
    );

    let stopped = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "station",
            "stop",
            "--session",
            receiver,
            "--wait-grace-ms",
            "3000",
        ],
        Duration::from_secs(6),
    );
    stopped.assert_success("station stop");
    let stopped_json = stopped.json("station stop");
    assert_eq!(
        stopped_json.get("waiters_after").and_then(Value::as_u64),
        Some(0)
    );
    assert_eq!(
        stopped_json.get("push_registered").and_then(Value::as_bool),
        Some(false),
        "a pull station reports push_registered=false in station stop JSON (no push-bridge warning)"
    );

    let (wait_code, wait_timed_out) = wait_status_with_timeout(waiter, Duration::from_secs(3));
    assert_eq!(wait_code, Some(5), "waiter should exit presence-ended");
    assert!(
        !wait_timed_out,
        "station stop should not leave waiter running"
    );

    let body = "message after station stop";
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "after station stop",
            "--body",
            body,
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send after station stop");
    let sent_json = sent.json("send after station stop");
    assert_eq!(
        sent_json.get("occupied").and_then(Value::as_bool),
        Some(false),
        "stopped station should be unoccupied: {sent_json}"
    );

    env.attach(next_receiver, receiver_addr);
    let delivered = wait_for_message(&env, next_receiver, receiver_addr, body);
    assert_eq!(delivered.get("body").and_then(Value::as_str), Some(body));
}

#[test]
fn real_process_killed_waiter_leaves_daemon_authored_abnormal_status() {
    let env = ProcessEnv::new("real-abnormal-waiter-status");
    let receiver = "real-abnormal-waiter-status-receiver";
    let address = "addr:real-abnormal-waiter-status";
    env.attach(receiver, address);

    let out_dir = env.root.join("abnormal-wait-out");
    let mut wait_cmd = env.command_with_session(receiver);
    wait_cmd
        .args([
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "30000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn abnormal waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(3));
    let waiter_pid: u32 = std::fs::read_to_string(out_dir.join("wait.pid"))
        .expect("wait.pid written")
        .trim()
        .parse()
        .expect("wait.pid parses");
    wait_until_daemon_lists_waiter(&env, waiter_pid, Duration::from_secs(3));
    terminate_pid(waiter_pid);
    let (_wait_code, wait_timed_out) = wait_status_with_timeout(waiter, Duration::from_secs(3));
    assert!(
        !wait_timed_out,
        "killed waiter process should exit promptly"
    );

    std::thread::sleep(Duration::from_secs(6));

    let status = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            address,
            "station",
            "status",
            "--session",
            receiver,
            "--all-sessions",
        ],
        Duration::from_secs(5),
    );
    status.assert_success("station status after killed waiter");
    let status_json = status.json("station status after killed waiter");
    let station = &status_json
        .get("stations")
        .and_then(Value::as_array)
        .unwrap()[0];
    assert_eq!(
        station.get("last_waiter_outcome").and_then(Value::as_str),
        Some("abnormal-exit"),
        "daemon should author terminal abnormal-exit status: {status_json}"
    );
    assert_eq!(
        station.get("last_waiter_pid").and_then(Value::as_u64),
        Some(waiter_pid as u64)
    );
    assert!(
        !out_dir.join("exit.code").exists(),
        "killed waiter should not have to write exit.code for daemon status to be useful"
    );
}

#[test]
fn real_process_status_and_address_list_agree_after_attach() {
    let env = ProcessEnv::new("real-status");
    let session = "real-status-session";
    let address = "addr:real-status";
    env.attach(session, address);

    let daemon_status = env.daemon_status().json("daemon status");
    assert!(
        !daemon_status
            .get("stores")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "daemon status should include stores: {daemon_status}"
    );
    assert!(
        daemon_status
            .get("members")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|m| m.get("address").and_then(Value::as_str) == Some(address)),
        "daemon status should include attached member: {daemon_status}"
    );

    let status = env.run_with_session(
        session,
        ["--json", "--address", address, "status"],
        Duration::from_secs(5),
    );
    status.assert_success("status --address");
    let status_json = status.json("status --address");
    let status_occupied = status_json
        .get("occupancy")
        .and_then(|o| o.get("occupied"))
        .and_then(Value::as_bool);
    assert_eq!(
        status_occupied,
        Some(false),
        "status --address should report durable lease liveness, not daemon membership: {status_json}"
    );
    assert_eq!(
        status_json
            .get("daemon_member_present")
            .and_then(Value::as_bool),
        Some(true),
        "status --address should report daemon member presence separately: {status_json}"
    );
    assert!(
        !status_json
            .get("daemon_members")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "status --address should include daemon members: {status_json}"
    );

    let list = env.run(
        ["--json", "address", "list", "--match", "real-status"],
        Duration::from_secs(5),
    );
    list.assert_success("address list");
    let list_json = list.json("address list");
    let listed = list_json
        .get("addresses")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|entry| entry.get("address").and_then(Value::as_str) == Some(address))
        .expect("address listed");
    assert_eq!(
        listed.get("occupied").and_then(Value::as_bool),
        status_occupied,
        "address list should agree with status --address: {list_json}"
    );
}

#[test]
fn real_process_status_reports_unattended_with_backlog() {
    let env = ProcessEnv::new("real-health-backlog");
    let receiver = "real-health-backlog-receiver";
    let sender = "real-health-backlog-sender";
    let receiver_addr = "addr:real-health-backlog-receiver";
    let sender_addr = "addr:real-health-backlog-sender";
    env.attach(receiver, receiver_addr);
    env.attach(sender, sender_addr);

    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "health backlog",
            "--body",
            "queued without waiter",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send backlog message");

    let status = env.run_with_session(
        receiver,
        ["--json", "--address", receiver_addr, "status"],
        Duration::from_secs(5),
    );
    status.assert_success("status --address backlog");
    let status_json = status.json("status --address backlog");
    assert_eq!(
        status_json.get("station_health").and_then(Value::as_str),
        Some("unattended_with_backlog"),
        "status should flag unattended backlog: {status_json}"
    );
    assert_eq!(
        status_json
            .get("pending_unconsumed_count")
            .and_then(Value::as_i64),
        Some(1)
    );
    assert_eq!(
        status_json
            .get("live_waiters_count")
            .and_then(Value::as_u64),
        Some(0)
    );
}

#[test]
fn real_process_station_status_filters_by_session_and_reports_waiter_state() {
    let env = ProcessEnv::new("real-station-status");
    let session = "real-station-status-session";
    let address = "addr:real-station-status";
    env.attach(session, address);

    let initial = env.run_with_session(
        session,
        ["--json", "station", "status", "--session", session],
        Duration::from_secs(5),
    );
    initial.assert_success("station status initial");
    let initial_json = initial.json("station status initial");
    assert_eq!(initial_json.get("count").and_then(Value::as_u64), Some(1));
    assert_eq!(
        initial_json
            .get("stations")
            .and_then(Value::as_array)
            .unwrap()[0]
            .get("station_health")
            .and_then(Value::as_str),
        Some("unattended")
    );

    let out_dir = env.root.join("station-status-wait");
    let mut wait_cmd = env.command_with_session(session);
    wait_cmd
        .args([
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "10000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn station status waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(3));

    let armed = env.run_with_session(
        session,
        ["--json", "station", "status", "--session", session],
        Duration::from_secs(5),
    );
    armed.assert_success("station status armed");
    let armed_json = armed.json("station status armed");
    let station = &armed_json
        .get("stations")
        .and_then(Value::as_array)
        .unwrap()[0];
    assert_eq!(
        station.get("station_health").and_then(Value::as_str),
        Some("armed")
    );
    assert_eq!(
        station.get("live_waiters_count").and_then(Value::as_u64),
        Some(1)
    );

    let stopped = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "station",
            "stop",
            "--session",
            session,
            "--wait-grace-ms",
            "3000",
        ],
        Duration::from_secs(5),
    );
    stopped.assert_success("station stop after status");
    let _ = wait_status_with_timeout(waiter, Duration::from_secs(3));
}

#[test]
fn real_process_station_status_all_sessions_exposes_foreign_station() {
    let env = ProcessEnv::new("real-station-all-sessions");
    let foreign_session = "real-station-all-sessions-foreign";
    let observer_session = "real-station-all-sessions-observer";
    let address = "addr:real-station-all-sessions";
    env.attach(foreign_session, address);

    let scoped = env.run_with_session(
        observer_session,
        [
            "--json",
            "--address",
            address,
            "station",
            "status",
            "--session",
            observer_session,
        ],
        Duration::from_secs(5),
    );
    scoped.assert_success("station status scoped foreign");
    let scoped_json = scoped.json("station status scoped foreign");
    assert_eq!(scoped_json.get("count").and_then(Value::as_u64), Some(0));

    let all = env.run_with_session(
        observer_session,
        [
            "--json",
            "--address",
            address,
            "station",
            "status",
            "--session",
            observer_session,
            "--all-sessions",
        ],
        Duration::from_secs(5),
    );
    all.assert_success("station status all sessions");
    let all_json = all.json("station status all sessions");
    assert_eq!(all_json.get("count").and_then(Value::as_u64), Some(1));
    let station = &all_json.get("stations").and_then(Value::as_array).unwrap()[0];
    assert_eq!(
        station.get("session_id").and_then(Value::as_str),
        Some(foreign_session)
    );
    assert_eq!(
        station.get("foreign_session").and_then(Value::as_bool),
        Some(true)
    );

    let text = env.run_with_session(
        observer_session,
        [
            "--text",
            "--address",
            address,
            "station",
            "status",
            "--session",
            observer_session,
            "--all-sessions",
        ],
        Duration::from_secs(5),
    );
    text.assert_success("station status all sessions text");
    assert!(
        text.stdout.contains("foreign"),
        "text output should mark foreign station: {}",
        text.stdout
    );

    let mut all_cmd = env.command_with_session("unused-session");
    all_cmd
        .env_remove("TELEX_SESSION_ID")
        .env_remove("COPILOT_AGENT_SESSION_ID")
        .args([
            "--json",
            "--address",
            address,
            "station",
            "status",
            "--all-sessions",
        ]);
    let all = run_command_with_capture(all_cmd, &env.root, Duration::from_secs(5));
    all.assert_success("station status all sessions without session env");
    let all_json = all.json("station status all sessions without session env");
    assert_eq!(all_json.get("session_id"), Some(&Value::Null));
    assert_eq!(all_json.get("count").and_then(Value::as_u64), Some(1));
    let station = &all_json.get("stations").and_then(Value::as_array).unwrap()[0];
    assert_eq!(
        station.get("foreign_session").and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn real_process_copilot_attach_maps_session_and_loader_pid() {
    let env = ProcessEnv::new("real-copilot-attach");
    let session = "real-copilot-session";
    let address = "addr:real-copilot-attach";
    let mut cmd = env.command_with_session("ignored");
    cmd.env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("COPILOT_LOADER_PID", std::process::id().to_string())
        .args([
            "--json",
            "--address",
            address,
            "copilot",
            "attach",
            "--description",
            "copilot process test",
        ]);
    let attach = run_command_with_capture(cmd, &env.root, Duration::from_secs(8));
    attach.assert_success("copilot attach");
    let attach_json = attach.json("copilot attach");
    assert_eq!(
        attach_json.get("session_id").and_then(Value::as_str),
        Some(session)
    );

    let status = env.daemon_status();
    status.assert_success("daemon status after copilot attach");
    let status_json = status.json("daemon status after copilot attach");
    let member = status_json
        .get("members")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|member| member.get("address").and_then(Value::as_str) == Some(address))
        .expect("copilot-attached member");
    assert_eq!(
        member.get("session_id").and_then(Value::as_str),
        Some(session)
    );
    assert_eq!(
        member.get("watch_pids").and_then(Value::as_array).unwrap()[0]
            .get("pid")
            .and_then(Value::as_u64),
        Some(std::process::id() as u64)
    );
}

#[test]
fn real_process_copilot_fallback_cold_start() {
    let env = ProcessEnv::new("real-copilot-fallback-cold");
    let receiver = "fallback-cold-receiver";
    let receiver_addr = "addr:fallback-cold-receiver";
    let sender = "fallback-cold-sender";
    let sender_addr = "addr:fallback-cold-sender";
    let copilot_home = env.root.join("copilot-home");
    std::fs::create_dir_all(&copilot_home).expect("create isolated Copilot home");

    let prepare = || {
        let mut cmd = env.command_with_session(receiver);
        cmd.env_remove("TELEX_SESSION_ID")
            .env("COPILOT_AGENT_SESSION_ID", receiver)
            .env("COPILOT_LOADER_PID", std::process::id().to_string())
            .env("HOME", &copilot_home)
            .env("USERPROFILE", &copilot_home)
            .args([
                "--json",
                "--address",
                receiver_addr,
                "copilot",
                "fallback",
                "prepare",
                "--description",
                "cold-start fallback test",
                "--timeout-ms",
                "10000",
            ]);
        let output = run_command_with_capture(cmd, &env.root, Duration::from_secs(8));
        output.assert_success("prepare cold-start fallback");
        output.json("prepare cold-start fallback")
    };
    let launcher_command = |prepared: &Value| {
        let launcher = prepared.get("launcher").expect("launcher object");
        let mut cmd = Command::new(
            launcher
                .get("program")
                .and_then(Value::as_str)
                .expect("launcher program"),
        );
        for arg in launcher
            .get("args")
            .and_then(Value::as_array)
            .expect("launcher args")
        {
            cmd.arg(arg.as_str().expect("launcher arg string"));
        }
        env.configure_command(&mut cmd, receiver);
        cmd.env("HOME", &copilot_home)
            .env("USERPROFILE", &copilot_home)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        cmd
    };

    env.attach(sender, sender_addr);
    let run_delivery = |prepared: &Value, body: &str| {
        let run_dir = PathBuf::from(
            prepared
                .get("run_dir")
                .and_then(Value::as_str)
                .expect("prepared run_dir"),
        );
        let waiter = launcher_command(prepared)
            .spawn()
            .expect("spawn cold-start fallback launcher");
        wait_until_path_exists(&run_dir.join("wait.pid"), Duration::from_secs(5));

        let status = env.run_with_session(
            receiver,
            ["--json", "--address", receiver_addr, "status"],
            Duration::from_secs(5),
        );
        status.assert_success("cold-start fallback status");
        assert_eq!(
            status
                .json("cold-start fallback status")
                .get("delivery_mode")
                .and_then(Value::as_str),
            Some("pull")
        );

        let sent = env.run_with_session(
            sender,
            [
                "--json",
                "--address",
                sender_addr,
                "send",
                "--session",
                sender,
                "--to",
                receiver_addr,
                "--body",
                body,
            ],
            Duration::from_secs(5),
        );
        sent.assert_success("send to cold-start fallback");
        let (code, timed_out) = wait_status_with_timeout(waiter, Duration::from_secs(8));
        assert!(!timed_out);
        assert_eq!(code, Some(0));

        let delivery: Value = serde_json::from_slice(
            &std::fs::read(run_dir.join("delivery.json")).expect("cold-start fallback delivery"),
        )
        .expect("parse cold-start fallback delivery");
        assert_eq!(
            delivery.pointer("/message/body").and_then(Value::as_str),
            Some(body)
        );
        let message_id = delivery
            .pointer("/message/id")
            .and_then(Value::as_i64)
            .expect("cold-start fallback message id");
        let message_id = message_id.to_string();
        let ack = env.run_with_session(
            receiver,
            [
                "--json",
                "--address",
                receiver_addr,
                "ack",
                "--session",
                receiver,
                "--id",
                &message_id,
            ],
            Duration::from_secs(5),
        );
        ack.assert_success("ack cold-start fallback delivery");
        run_dir
    };

    let first = prepare();
    let first_dir = run_delivery(&first, "cold-start first delivery");
    let second = prepare();
    let second_dir = run_delivery(&second, "cold-start second delivery");
    assert_ne!(
        first_dir, second_dir,
        "re-arm must allocate a fresh run after terminal artifacts are processed"
    );
}

#[test]
fn real_process_copilot_fallback_cross_platform() {
    let env = ProcessEnv::new("real-copilot-fallback");
    let receiver = "fallback-receiver";
    let receiver_addr = "addr:fallback-receiver";
    let sender = "fallback-sender";
    let sender_addr = "addr:fallback-sender";
    let copilot_home = env.root.join("copilot-home");
    std::fs::create_dir_all(&copilot_home).expect("create isolated Copilot home");

    let configure_copilot = |cmd: &mut Command, session: &str| {
        cmd.env_remove("TELEX_SESSION_ID")
            .env("COPILOT_AGENT_SESSION_ID", session)
            .env("COPILOT_LOADER_PID", std::process::id().to_string())
            .env("HOME", &copilot_home)
            .env("USERPROFILE", &copilot_home);
    };
    let prepare = || {
        let mut cmd = env.command_with_session(receiver);
        configure_copilot(&mut cmd, receiver);
        cmd.args([
            "--json",
            "--address",
            receiver_addr,
            "copilot",
            "fallback",
            "prepare",
            "--timeout-ms",
            "10000",
        ]);
        let output = run_command_with_capture(cmd, &env.root, Duration::from_secs(8));
        output.assert_success("prepare Copilot fallback");
        output.json("prepare Copilot fallback")
    };
    let launcher_command = |prepared: &Value| {
        let launcher = prepared.get("launcher").expect("launcher object");
        let program = launcher
            .get("program")
            .and_then(Value::as_str)
            .expect("launcher program");
        let args = launcher
            .get("args")
            .and_then(Value::as_array)
            .expect("launcher args");
        let mut cmd = Command::new(program);
        for arg in args {
            cmd.arg(arg.as_str().expect("launcher arg string"));
        }
        env.configure_command(&mut cmd, receiver);
        cmd.env("HOME", &copilot_home)
            .env("USERPROFILE", &copilot_home);
        cmd
    };

    let mut push_attach = env.command_with_session(receiver);
    configure_copilot(&mut push_attach, receiver);
    push_attach.args([
        "--json",
        "--address",
        receiver_addr,
        "copilot",
        "attach",
        "--copilot-bridge",
        "--description",
        "cross-platform fallback test",
    ]);
    let push_attach = run_command_with_capture(push_attach, &env.root, Duration::from_secs(8));
    push_attach.assert_success("initial Copilot push attach");

    // Read the scope now so the later "the fallback withdrew it" assertion is a real observation
    // of a transition and not a vacuous claim about an intent that was never written.
    let singleton_hash = env
        .cap_json()
        .get("singleton_hash")
        .and_then(Value::as_str)
        .expect("cap file records the singleton hash")
        .to_string();
    let intent_scope = telex::station_intent::IntentStore::open(&env.run_dir, &singleton_hash)
        .expect("open the daemon intent scope");
    let downgraded = telex::station_intent::IntentId::derive(
        &station_intent_store_key(&env),
        receiver,
        receiver_addr,
    );
    assert!(
        intent_scope.load(&downgraded).is_ok(),
        "the push attach must record the desired state the fallback later withdraws"
    );

    let prepared = prepare();
    assert_eq!(prepared.get("reused").and_then(Value::as_bool), Some(false));
    let run_dir = PathBuf::from(
        prepared
            .get("run_dir")
            .and_then(Value::as_str)
            .expect("prepared run_dir"),
    );
    let prepared_again = prepare();
    assert_eq!(
        prepared_again.get("reused").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        prepared_again.get("run_dir"),
        prepared.get("run_dir"),
        "preparing before completion must return the same run"
    );

    #[cfg(windows)]
    assert_eq!(
        prepared
            .pointer("/launcher/program")
            .and_then(Value::as_str),
        Some("pwsh")
    );
    #[cfg(not(windows))]
    assert_eq!(
        prepared
            .pointer("/launcher/program")
            .and_then(Value::as_str),
        Some(env.bin.to_str().expect("binary path is utf8"))
    );

    let before_launch = env.run_with_session(
        receiver,
        ["--json", "--address", receiver_addr, "status"],
        Duration::from_secs(5),
    );
    before_launch.assert_success("status before fallback launch");
    assert_eq!(
        before_launch
            .json("status before fallback launch")
            .get("delivery_mode")
            .and_then(Value::as_str),
        Some("push"),
        "preparing without launching must leave push intact"
    );

    let mut launcher = launcher_command(&prepared);
    launcher.stdout(Stdio::null()).stderr(Stdio::null());
    let fallback_waiter = launcher.spawn().expect("spawn prepared fallback launcher");
    wait_until_path_exists(&run_dir.join("wait.pid"), Duration::from_secs(5));

    let pull_status = env.run_with_session(
        receiver,
        ["--json", "--address", receiver_addr, "status"],
        Duration::from_secs(5),
    );
    pull_status.assert_success("status with fallback waiter");
    let pull_status = pull_status.json("status with fallback waiter");
    assert_eq!(
        pull_status.get("delivery_mode").and_then(Value::as_str),
        Some("pull")
    );
    assert_eq!(
        pull_status
            .get("live_waiters_count")
            .and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        pull_status.get("push_registered").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        pull_status
            .pointer("/daemon_members/0/description")
            .and_then(Value::as_str),
        Some("cross-platform fallback test"),
        "fallback transition must inherit existing station metadata"
    );
    assert_eq!(
        pull_status
            .pointer("/daemon_members/0/watch_pids")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1),
        "fallback must replace bridge-lifecycle watch anchors with the loader anchor"
    );
    assert_eq!(
        pull_status
            .pointer("/daemon_members/0/watch_pids/0/pid")
            .and_then(Value::as_u64),
        Some(u64::from(std::process::id())),
        "fallback must bind pull attendance to the configured loader PID"
    );

    // The push→pull downgrade is a deliberate teardown of push coverage, so the durable desired
    // state must go with it. It did not before: the fallback cleared the push registration and tore
    // down the bridge while leaving a manifest saying "restore push", and the next reconcile pass
    // re-registered the push member on top of this live pull waiter — two coverages for one
    // station, which is the duplicate delivery the fallback's own pre-checks refuse.
    //
    // The attach here never reached its turn-boundary finalize, so the record is `pending` and an
    // explicit withdrawal deletes it outright rather than leaving an identity-less tombstone.
    assert!(
        intent_scope.load(&downgraded).is_err(),
        "the fallback downgrade must withdraw the station intent it disarmed"
    );

    env.attach(sender, sender_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--to",
            receiver_addr,
            "--body",
            "fallback process delivery",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send to fallback waiter");

    let (wait_code, wait_timed_out) =
        wait_status_with_timeout(fallback_waiter, Duration::from_secs(8));
    assert!(!wait_timed_out);
    assert_eq!(wait_code, Some(0));
    assert_eq!(
        std::fs::read_to_string(run_dir.join("exit.code"))
            .expect("fallback exit.code")
            .trim(),
        "0"
    );
    let delivery: Value = serde_json::from_slice(
        &std::fs::read(run_dir.join("delivery.json")).expect("fallback delivery.json"),
    )
    .expect("parse fallback delivery.json");
    assert_eq!(
        delivery.pointer("/message/body").and_then(Value::as_str),
        Some("fallback process delivery")
    );
    let message_id = delivery
        .pointer("/message/id")
        .and_then(Value::as_i64)
        .expect("fallback message id");
    let ack = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "ack",
            "--session",
            receiver,
            "--id",
            &message_id.to_string(),
        ],
        Duration::from_secs(5),
    );
    ack.assert_success("ack fallback delivery");

    let next = prepare();
    let next_run_dir = PathBuf::from(
        next.get("run_dir")
            .and_then(Value::as_str)
            .expect("next run_dir"),
    );
    assert_ne!(next_run_dir, run_dir);
    let mut next_launcher = launcher_command(&next);
    next_launcher.stdout(Stdio::null()).stderr(Stdio::null());
    let next_waiter = next_launcher
        .spawn()
        .expect("spawn second prepared fallback launcher");
    wait_until_path_exists(&next_run_dir.join("wait.pid"), Duration::from_secs(5));

    let duplicate =
        run_command_with_capture(launcher_command(&next), &env.root, Duration::from_secs(5));
    duplicate.assert_failure("duplicate fallback launcher");
    assert!(
        !next_run_dir.join("exit.code").exists(),
        "duplicate launcher must not overwrite the live run's artifacts"
    );

    let mut rejected_push = env.command_with_session(receiver);
    configure_copilot(&mut rejected_push, receiver);
    rejected_push.args([
        "--json",
        "--address",
        receiver_addr,
        "copilot",
        "attach",
        "--copilot-bridge",
    ]);
    let rejected_push = run_command_with_capture(rejected_push, &env.root, Duration::from_secs(5));
    rejected_push.assert_failure("push attach with live fallback waiter");
    assert!(
        rejected_push.stderr.contains("station stop"),
        "push rejection should give transition guidance: {}",
        rejected_push.stderr
    );

    let stop = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "station",
            "stop",
            "--session",
            receiver,
        ],
        Duration::from_secs(5),
    );
    stop.assert_success("stop fallback before returning to push");
    let (next_code, next_timed_out) = wait_status_with_timeout(next_waiter, Duration::from_secs(5));
    assert!(!next_timed_out);
    assert_eq!(next_code, Some(5));
    assert_eq!(
        std::fs::read_to_string(next_run_dir.join("exit.code"))
            .expect("second fallback exit.code")
            .trim(),
        "5"
    );

    let mut retry_push = env.command_with_session(receiver);
    configure_copilot(&mut retry_push, receiver);
    retry_push.args([
        "--json",
        "--address",
        receiver_addr,
        "copilot",
        "attach",
        "--copilot-bridge",
    ]);
    let retry_push = run_command_with_capture(retry_push, &env.root, Duration::from_secs(8));
    retry_push.assert_success("push attach after explicit fallback stop");

    let direct_wait = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "100",
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        direct_wait.code,
        Some(5),
        "generic waiter must reject a push-covered member: stdout={} stderr={}",
        direct_wait.stdout,
        direct_wait.stderr
    );

    let mut detach = env.command_with_session(receiver);
    configure_copilot(&mut detach, receiver);
    detach.args(["--json", "--address", receiver_addr, "copilot", "detach"]);
    run_command_with_capture(detach, &env.root, Duration::from_secs(5))
        .assert_success("detach final push station");
}

/// #66 self-stop: a deliberate `copilot detach` durably tombstones the session/address, and the
/// `telex copilot push` helper preflights that tombstone and refuses (permanent exit 3) — so a
/// session can stop delivery to itself and it sticks even against a racing/late push, without
/// killing the session.
#[test]
fn real_process_copilot_push_refuses_after_detach_tombstone() {
    let env = ProcessEnv::new("real-push-tombstone-stop");
    let session = "real-push-stop-session";
    let address = "addr:real-push-stop";

    let attach = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "attach",
            "--session",
            session,
            "--description",
            "push-stop test",
        ],
        Duration::from_secs(8),
    );
    attach.assert_success("attach before push-stop");

    // Deliberate detach writes the durable tombstone the push helper honors.
    let _detach = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "copilot",
            "detach",
            "--session",
            session,
        ],
        Duration::from_secs(8),
    );

    // `telex copilot push` with a descriptor on stdin must refuse with the permanent exit code.
    let mut cmd = env.command_with_session(session);
    cmd.args(["copilot", "push", "--session", session])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().expect("spawn copilot push");
    {
        use std::io::Write;
        let descriptor = format!(r#"{{"message_id":1,"address":"{address}"}}"#);
        child
            .stdin
            .take()
            .expect("push stdin")
            .write_all(descriptor.as_bytes())
            .expect("write push descriptor");
    }
    let out = child.wait_with_output().expect("wait copilot push");
    assert_eq!(
        out.status.code(),
        Some(3),
        "copilot push must refuse with permanent exit 3 when a detach tombstone exists; stderr={}",
        String::from_utf8_lossy(&out.stderr)
    );

    env.stop_daemon_best_effort();
}

#[test]
fn real_process_copilot_bridge_attach_does_not_watch_loader_pid() {
    let env = ProcessEnv::new("real-copilot-bridge-attach");
    let session = "real-copilot-bridge-session";
    let address = "addr:real-copilot-bridge-attach";
    let mut cmd = env.command_with_session("ignored");
    cmd.env_remove("TELEX_SESSION_ID")
        .env("HOME", &env.home)
        .env("USERPROFILE", &env.home)
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("COPILOT_LOADER_PID", u32::MAX.to_string())
        .env("TELEX_SESSION_PID", u32::MAX.to_string())
        .args([
            "--json",
            "--address",
            address,
            "copilot",
            "attach",
            "--copilot-bridge",
            "--description",
            "copilot bridge process test",
        ]);
    let attach = run_command_with_capture(cmd, &env.root, Duration::from_secs(8));
    attach.assert_success("copilot bridge attach");
    let attach_json = attach.json("copilot bridge attach");
    assert_eq!(
        attach_json.get("session_id").and_then(Value::as_str),
        Some(session)
    );

    let status = env.daemon_status();
    status.assert_success("daemon status after copilot bridge attach");
    let status_json = status.json("daemon status after copilot bridge attach");
    let member = status_json
        .get("members")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|member| member.get("address").and_then(Value::as_str) == Some(address))
        .expect("copilot bridge-attached member");
    assert_eq!(
        member.get("session_id").and_then(Value::as_str),
        Some(session)
    );
    assert_eq!(
        member
            .get("watch_pids")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "bridge attach must not bind station liveness to the transient Copilot loader pid"
    );
    assert_eq!(
        member.get("push_registered").and_then(Value::as_bool),
        Some(true)
    );

    let status = env.run(
        ["--json", "--address", address, "status"],
        Duration::from_secs(4),
    );
    status.assert_success("status after copilot bridge attach");
    let status_json = status.json("status after copilot bridge attach");
    assert_eq!(
        status_json
            .get("daemon_members")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(1)
    );
    assert_eq!(
        status_json.get("push_registered").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        status_json
            .get("watch_pids")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "bridge status must not inherit ambient TELEX_SESSION_PID watch anchors"
    );

    let station = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "station",
            "status",
            "--session",
            session,
        ],
        Duration::from_secs(4),
    );
    station.assert_success("station status after copilot bridge attach");
    let station_json = station.json("station status after copilot bridge attach");
    let station = &station_json
        .get("stations")
        .and_then(Value::as_array)
        .unwrap()[0];
    assert_eq!(
        station.get("push_registered").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        station
            .get("watch_pids")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "station status should expose that bridge membership has no watch-pid anchors"
    );

    let status_text = env.run(
        ["--text", "--address", address, "status"],
        Duration::from_secs(4),
    );
    status_text.assert_success("text status after copilot bridge attach");
    assert!(
        status_text.stdout.contains("push="),
        "text status should identify registered push state: {}",
        status_text.stdout
    );

    let station_text = env.run_with_session(
        session,
        [
            "--text",
            "--address",
            address,
            "station",
            "status",
            "--session",
            session,
        ],
        Duration::from_secs(4),
    );
    station_text.assert_success("text station status after copilot bridge attach");
    assert!(
        station_text.stdout.contains("push="),
        "text station status should identify registered push state: {}",
        station_text.stdout
    );
}

#[test]
fn real_process_copilot_bridge_refresh_keeps_push_liveness_unanchored() {
    let env = ProcessEnv::new("real-copilot-bridge-refresh");
    let session = "real-copilot-bridge-refresh-session";
    let address = "addr:real-copilot-bridge-refresh";

    let mut bridge = env.command_with_session("ignored");
    configure_copilot_home(&mut bridge, &env.home);
    bridge
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("COPILOT_LOADER_PID", u32::MAX.to_string())
        .env("TELEX_SESSION_PID", u32::MAX.to_string())
        .args([
            "--json",
            "--address",
            address,
            "copilot",
            "attach",
            "--copilot-bridge",
            "--description",
            "copilot bridge refresh setup",
        ]);
    let bridge = run_command_with_capture(bridge, &env.root, Duration::from_secs(8));
    bridge.assert_success("initial copilot bridge attach");

    let mut plain = env.command_with_session("ignored");
    configure_copilot_home(&mut plain, &env.home);
    plain
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("COPILOT_LOADER_PID", std::process::id().to_string())
        .env("TELEX_SESSION_PID", std::process::id().to_string())
        .args([
            "--json",
            "--address",
            address,
            "copilot",
            "attach",
            "--description",
            "plain copilot refresh should not process-anchor preserved bridge push",
        ]);
    let plain = run_command_with_capture(plain, &env.root, Duration::from_secs(8));
    plain.assert_success("plain copilot refresh after bridge attach");

    let status = env.daemon_status();
    status.assert_success("daemon status after copilot bridge refresh");
    let status_json = status.json("daemon status after copilot bridge refresh");
    let member = status_json
        .get("members")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .find(|member| member.get("address").and_then(Value::as_str) == Some(address))
        .expect("refreshed copilot bridge member");
    assert_eq!(
        member.get("push_registered").and_then(Value::as_bool),
        Some(true),
        "plain refresh preserves the existing bridge push handler"
    );
    assert_eq!(
        member
            .get("watch_pids")
            .and_then(Value::as_array)
            .map(Vec::len),
        Some(0),
        "plain refresh must not add loader/session watch-pid anchors to preserved bridge push"
    );
}

#[test]
fn real_process_copilot_app_turn_complete_keeps_live_bridge_attended_until_true_end() {
    let env = ProcessEnv::new("real-copilot-bridge-session-end");
    let session = format!("real-copilot-bridge-session-end-{}", std::process::id());
    let address = format!(
        "addr:real-copilot-bridge-session-end-{}",
        std::process::id()
    );
    let artifacts = CopilotBridgeArtifacts::for_env(&env, &session);
    artifacts.cleanup();

    let mut attach_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut attach_cmd, &env.home);
    attach_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .env("COPILOT_LOADER_PID", u32::MAX.to_string())
        .args([
            "--json",
            "--address",
            address.as_str(),
            "copilot",
            "attach",
            "--copilot-bridge",
            "--description",
            "copilot bridge preserve across session end",
        ]);
    let attach = run_command_with_capture(attach_cmd, &env.root, Duration::from_secs(8));
    attach.assert_success("copilot bridge attach before session end");

    let extension = artifacts.bridge_dir.join("extension.mjs");
    let bindings = &artifacts.bindings;
    let registry = &artifacts.registry;
    let simulated_bridge_pid = env.daemon_pid();
    wait_until_path_exists(&extension, Duration::from_secs(3));
    wait_until_path_exists(bindings, Duration::from_secs(3));
    telex::platform_fs::write_owner_only_file_atomic(
        registry,
        &serde_json::to_vec(&serde_json::json!({
            "sessionId": &session,
            "pid": simulated_bridge_pid,
            "lifecyclePid": simulated_bridge_pid,
            "secret": "process-test-secret",
            "maxRequestBytes": 1048576
        }))
        .expect("bridge registry json"),
    )
    .expect("write simulated live bridge registry");
    assert!(
        registry.exists(),
        "test registry should exist before session end"
    );

    let guard_state = copilot_turn_guard_state_path(&env, &session);
    std::fs::create_dir_all(guard_state.parent().expect("turn guard parent"))
        .expect("create turn guard dir");
    std::fs::write(
        &guard_state,
        br#"{"nudges":1,"last_decision":"coverage_gap","updated_at_ms":1}"#,
    )
    .expect("write turn guard state");

    let complete_payload_path = env.root.join("session-end-complete.json");
    std::fs::write(
        &complete_payload_path,
        serde_json::to_vec(&serde_json::json!({
            "sessionId": &session,
            "reason": "complete"
        }))
        .expect("complete payload json"),
    )
    .expect("write complete payload");
    let mut complete_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut complete_cmd, &env.home);
    complete_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .args(["--json", "copilot", "session-end"])
        .stdin(Stdio::from(
            std::fs::File::open(&complete_payload_path).expect("open complete payload"),
        ));
    let completed = run_command_with_capture(complete_cmd, &env.root, Duration::from_secs(8));
    completed.assert_success("copilot App turn completion");
    assert_eq!(
        completed
            .json("copilot App turn completion")
            .get("outcome")
            .and_then(Value::as_str),
        Some("live_bridge_complete"),
        "unexpected complete-hook output: stdout={} stderr={}",
        completed.stdout,
        completed.stderr
    );
    assert!(extension.exists(), "session-end must retain extension.mjs");
    assert!(bindings.exists(), "session-end must retain bridge bindings");
    assert!(registry.exists(), "session-end must retain bridge registry");
    assert!(
        guard_state.exists(),
        "a non-terminal App turn boundary must retain transient turn-guard state"
    );

    let active_status = env.run_with_session(
        &session,
        ["--json", "station", "status", "--session", session.as_str()],
        Duration::from_secs(5),
    );
    active_status.assert_success("station status after App turn completion");
    let active_status_json = active_status.json("station status after App turn completion");
    assert_eq!(
        active_status_json["stations"][0]
            .get("idle")
            .and_then(Value::as_bool),
        Some(false),
        "App turn completion must preserve live bridge attendance: {active_status_json}"
    );
    assert_eq!(
        active_status_json["stations"][0]
            .get("watch_pids")
            .and_then(Value::as_array)
            .and_then(|pids| pids.first())
            .and_then(|watch| watch.get("pid"))
            .and_then(Value::as_u64),
        Some(u64::from(simulated_bridge_pid)),
        "completed sessions must bind attendance to the live bridge process: {active_status_json}"
    );

    let mut reattach_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut reattach_cmd, &env.home);
    reattach_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .args([
            "--json",
            "--address",
            address.as_str(),
            "copilot",
            "attach",
            "--copilot-bridge",
            "--description",
            "reprovision without erasing bridge lifetime",
        ]);
    let reattached = run_command_with_capture(reattach_cmd, &env.root, Duration::from_secs(8));
    reattached.assert_success("copilot reattach preserves bridge watch");
    let reattached_status = env.run_with_session(
        &session,
        ["--json", "station", "status", "--session", session.as_str()],
        Duration::from_secs(5),
    );
    reattached_status.assert_success("station status after copilot reattach");
    let reattached_status_json = reattached_status.json("station status after copilot reattach");
    assert_eq!(
        reattached_status_json["stations"][0]
            .get("watch_pids")
            .and_then(Value::as_array)
            .and_then(|pids| pids.first())
            .and_then(|watch| watch.get("pid"))
            .and_then(Value::as_u64),
        Some(u64::from(simulated_bridge_pid)),
        "push re-provision must preserve the bridge lifetime anchor: {reattached_status_json}"
    );

    let exit_payload_path = env.root.join("session-end-user-exit.json");
    std::fs::write(
        &exit_payload_path,
        serde_json::to_vec(&serde_json::json!({
            "sessionId": &session,
            "reason": "user_exit"
        }))
        .expect("user-exit payload json"),
    )
    .expect("write user-exit payload");
    let mut end_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut end_cmd, &env.home);
    end_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .args(["--json", "copilot", "session-end"])
        .stdin(Stdio::from(
            std::fs::File::open(&exit_payload_path).expect("open user-exit payload"),
        ));
    let ended = run_command_with_capture(end_cmd, &env.root, Duration::from_secs(8));
    ended.assert_success("copilot true session end preserves bridge state");
    assert!(
        !guard_state.exists(),
        "a true session end still clears transient turn-guard state"
    );

    let ended_status = env.run_with_session(
        &session,
        ["--json", "station", "status", "--session", session.as_str()],
        Duration::from_secs(5),
    );
    ended_status.assert_success("station status after true session end");
    let ended_status_json = ended_status.json("station status after true session end");
    assert_eq!(
        Some(true),
        ended_status_json["stations"][0]
            .get("idle")
            .and_then(Value::as_bool),
        "a true session end should mark daemon membership idle: {ended_status_json}"
    );

    let mut resume_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut resume_cmd, &env.home);
    resume_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .args([
            "--json",
            "--address",
            address.as_str(),
            "copilot",
            "resume",
            "--description",
            "resume after true session end",
        ]);
    let resumed = run_command_with_capture(resume_cmd, &env.root, Duration::from_secs(8));
    resumed.assert_success("copilot resume before final detach");

    let mut detach_cmd = env.command_with_session("ignored");
    configure_copilot_home(&mut detach_cmd, &env.home);
    detach_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", &session)
        .args(["--json", "--address", address.as_str(), "copilot", "detach"]);
    let detached = run_command_with_capture(detach_cmd, &env.root, Duration::from_secs(8));
    detached.assert_success("copilot detach removes final bridge binding");
    assert!(
        !artifacts.bridge_dir.exists(),
        "final-binding detach must remove the bridge extension dir"
    );
    assert!(
        !bindings.exists(),
        "final-binding detach must remove bridge bindings"
    );
    assert!(
        !registry.exists(),
        "final-binding detach must remove bridge registry"
    );
}

#[test]
fn real_process_address_surfaces_report_deaf_and_foreign_state() {
    let env = ProcessEnv::new("real-visibility-surfaces");
    let receiver = "real-visibility-surfaces-receiver";
    let sender = "real-visibility-surfaces-sender";
    let observer = "real-visibility-surfaces-observer";
    let receiver_addr = "addr:real-visibility-surfaces-receiver";
    let sender_addr = "addr:real-visibility-surfaces-sender";
    let mut attach_receiver = env.command_with_session(receiver);
    attach_receiver.env("TELEX_DEAF_WARN_MS", "0").args([
        "--json",
        "--address",
        receiver_addr,
        "attach",
        "--session",
        receiver,
        "--description",
        "process integration test",
    ]);
    let attached_receiver =
        run_command_with_capture(attach_receiver, &env.root, Duration::from_secs(8));
    attached_receiver.assert_success("attach receiver with deaf threshold");
    env.attach(sender, sender_addr);

    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "deaf visibility",
            "--body",
            "queued without waiter",
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send visibility backlog");

    let mut status_cmd = env.command_with_session(observer);
    status_cmd.env("TELEX_DEAF_WARN_MS", "0").args([
        "--json",
        "--address",
        receiver_addr,
        "status",
    ]);
    let status = run_command_with_capture(status_cmd, &env.root, Duration::from_secs(5));
    status.assert_success("status deaf foreign");
    let status_json = status.json("status deaf foreign");
    assert_eq!(
        status_json.get("station_health").and_then(Value::as_str),
        Some("unattended_with_backlog")
    );
    assert_eq!(
        status_json.get("deaf_warn").and_then(Value::as_bool),
        Some(true)
    );
    assert!(
        !status_json
            .get("foreign_members")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "status should expose foreign current-store members: {status_json}"
    );

    let mut show_cmd = env.command_with_session(observer);
    show_cmd.env("TELEX_DEAF_WARN_MS", "0").args([
        "--json",
        "--address",
        receiver_addr,
        "address",
        "show",
    ]);
    let show = run_command_with_capture(show_cmd, &env.root, Duration::from_secs(5));
    show.assert_success("address show deaf foreign");
    let show_json = show.json("address show deaf foreign");
    assert_eq!(
        show_json.get("deaf_warn").and_then(Value::as_bool),
        Some(true)
    );
    assert!(
        !show_json
            .get("foreign_members")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "address show should expose foreign members: {show_json}"
    );

    let mut list_cmd = env.command_with_session(observer);
    list_cmd.env("TELEX_DEAF_WARN_MS", "0").args([
        "--json",
        "address",
        "list",
        "--match",
        receiver_addr,
    ]);
    let list = run_command_with_capture(list_cmd, &env.root, Duration::from_secs(5));
    list.assert_success("address list deaf foreign");
    let list_json = list.json("address list deaf foreign");
    let listed = &list_json
        .get("addresses")
        .and_then(Value::as_array)
        .unwrap()[0];
    assert_eq!(listed.get("deaf_warn").and_then(Value::as_bool), Some(true));
    assert!(
        !listed
            .get("foreign_members")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "address list should expose foreign members: {list_json}"
    );
}

#[test]
fn real_process_copilot_session_end_is_store_scoped() {
    let env = ProcessEnv::new("real-copilot-session-end-store");
    let session = "real-copilot-store-session";
    let addr_a = "addr:copilot-store-a";
    let addr_b = "addr:copilot-store-b";
    let db_b = env.root.join("store-b.sqlite");
    env.attach(session, addr_a);
    let attach_b = env.run_with_session(
        session,
        [
            "--json",
            "--db",
            db_b.to_str().expect("db_b path"),
            "--address",
            addr_b,
            "attach",
            "--session",
            session,
            "--description",
            "store b",
        ],
        Duration::from_secs(8),
    );
    attach_b.assert_success("attach store b");

    let mut end_cmd = env.command_with_session("ignored");
    end_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .args(["--json", "copilot", "session-end"]);
    let ended = run_command_with_capture(end_cmd, &env.root, Duration::from_secs(8));
    ended.assert_success("copilot session-end");

    let status_a = env.run_with_session(
        session,
        ["--json", "station", "status", "--session", session],
        Duration::from_secs(5),
    );
    status_a.assert_success("station status store a");
    let status_a_json = status_a.json("station status store a");
    assert_eq!(
        status_a_json["stations"][0]
            .get("idle")
            .and_then(Value::as_bool),
        Some(true)
    );

    let status_b = env.run_with_session(
        session,
        [
            "--json",
            "--db",
            db_b.to_str().expect("db_b path"),
            "station",
            "status",
            "--session",
            session,
        ],
        Duration::from_secs(5),
    );
    status_b.assert_success("station status store b");
    let status_b_json = status_b.json("station status store b");
    assert_eq!(
        status_b_json["stations"][0]
            .get("idle")
            .and_then(Value::as_bool),
        Some(false),
        "sessionEnd for store A must not mark store B idle: {status_b_json}"
    );
}

#[test]
fn real_process_status_reports_foreign_members_without_session_env() {
    let env = ProcessEnv::new("real-foreign-no-session");
    let owner = "real-foreign-no-session-owner";
    let address = "addr:real-foreign-no-session";
    env.attach(owner, address);

    let mut status_cmd = env.command_with_session("unused-session");
    status_cmd
        .env_remove("TELEX_SESSION_ID")
        .env_remove("COPILOT_AGENT_SESSION_ID")
        .args(["--json", "--address", address, "status"]);
    let status = run_command_with_capture(status_cmd, &env.root, Duration::from_secs(5));
    status.assert_success("status without session env");
    let status_json = status.json("status without session env");

    assert!(
        !status_json
            .get("foreign_members")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "session-less operator status should still expose foreign members: {status_json}"
    );
}

#[test]
fn real_process_copilot_turn_guard_caps_mixed_armed_unarmed_state() {
    let env = ProcessEnv::new("real-copilot-guard-cap");
    let session = "real-copilot-guard-session";
    let armed = "addr:copilot-armed";
    let unarmed = "addr:copilot-unarmed";
    env.attach(session, armed);
    env.attach(session, unarmed);

    let out_dir = env.root.join("copilot-armed-wait");
    let mut wait_cmd = env.command_with_session(session);
    wait_cmd
        .args([
            "--json",
            "--address",
            armed,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "10000",
            "--out-dir",
            out_dir.to_str().expect("out dir"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn armed waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(3));

    let mut first_cmd = env.command_with_session("ignored");
    first_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("TELEX_TURN_GUARD_MAX_NUDGES", "1")
        .args(["--json", "copilot", "turn-guard"]);
    let first = run_command_with_capture(first_cmd, &env.root, Duration::from_secs(5));
    first.assert_success("first copilot turn guard");
    assert_eq!(
        first
            .json("first copilot turn guard")
            .get("decision")
            .and_then(Value::as_str),
        Some("block")
    );

    let mut second_cmd = env.command_with_session("ignored");
    second_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .env("TELEX_TURN_GUARD_MAX_NUDGES", "1")
        .args(["--json", "copilot", "turn-guard"]);
    let second = run_command_with_capture(second_cmd, &env.root, Duration::from_secs(5));
    second.assert_success("second copilot turn guard");
    assert_eq!(
        second
            .json("second copilot turn guard")
            .get("decision")
            .and_then(Value::as_str),
        Some("allow"),
        "same unresolved unarmed station should hit cap even while another station is armed"
    );

    let stopped = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            armed,
            "station",
            "stop",
            "--session",
            session,
        ],
        Duration::from_secs(5),
    );
    stopped.assert_success("stop armed station");
    let _ = wait_status_with_timeout(waiter, Duration::from_secs(3));
}

#[test]
fn real_process_copilot_turn_guard_nudges_delivered_unacked_message() {
    let env = ProcessEnv::new("real-copilot-unacked-guard");
    let session = "real-copilot-unacked-session";
    let address = "addr:copilot-unacked";
    env.attach(session, address);

    let out_dir = env.root.join("copilot-unacked-wait");
    let mut wait_cmd = env.command_with_session(session);
    wait_cmd
        .args([
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "10000",
            "--out-dir",
            out_dir.to_str().expect("out dir"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn unacked waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(3));

    let send = env.run_with_session(
        session,
        [
            "--json",
            "send",
            "--to",
            address,
            "--body",
            "needs ack",
            "--from",
            address,
        ],
        Duration::from_secs(5),
    );
    send.assert_success("send unacked message");
    let _ = wait_status_with_timeout(waiter, Duration::from_secs(5));
    wait_until_path_exists(&out_dir.join("message.json"), Duration::from_secs(3));

    let mut guard_cmd = env.command_with_session("ignored");
    guard_cmd
        .env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", session)
        .args(["--json", "copilot", "turn-guard"]);
    let guard = run_command_with_capture(guard_cmd, &env.root, Duration::from_secs(5));
    guard.assert_success("copilot turn guard delivered unacked");
    let guard_json = guard.json("copilot turn guard delivered unacked");
    assert_eq!(
        guard_json.get("decision").and_then(Value::as_str),
        Some("block")
    );
    assert!(
        guard_json
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .contains("delivered/unacked"),
        "guard should mention delivered/unacked work: {guard_json}"
    );
}

#[test]
fn real_process_copilot_turn_guard_daemon_down_fails_open_and_logs() {
    let env = ProcessEnv::new("real-copilot-daemon-down");
    let mut cmd = env.command_with_session("ignored");
    cmd.env_remove("TELEX_SESSION_ID")
        .env("COPILOT_AGENT_SESSION_ID", "daemon-down-session")
        .args(["--json", "copilot", "turn-guard"]);
    let out = run_command_with_capture(cmd, &env.root, Duration::from_secs(5));
    out.assert_success("daemon-down turn guard");
    assert_eq!(
        out.json("daemon-down turn guard")
            .get("decision")
            .and_then(Value::as_str),
        Some("allow")
    );
    let log = env.run_dir.join("copilot").join("hook-events.ndjson");
    let text = std::fs::read_to_string(&log)
        .unwrap_or_else(|e| panic!("reading hook log {}: {e}", log.display()));
    assert!(text.contains("daemon_unavailable"), "hook log was: {text}");
}

#[test]
fn real_process_status_hints_when_address_active_on_other_store() {
    let env = ProcessEnv::new("real-backend-hint");
    let session = "real-backend-hint-session";
    let address = "addr:real-backend-hint";
    env.attach(session, address);

    let wrong_db = env.root.join("wrong-store.sqlite");
    let status = env.run_with_session(
        session,
        [
            "--json",
            "--db",
            wrong_db.to_str().expect("wrong db is utf8"),
            "--address",
            address,
            "status",
        ],
        Duration::from_secs(5),
    );
    status.assert_success("wrong-store status");
    let status_json = status.json("wrong-store status");
    assert_eq!(
        status_json
            .get("occupancy")
            .and_then(|o| o.get("occupied"))
            .and_then(Value::as_bool),
        Some(false),
        "wrong selected store should not report direct occupancy: {status_json}"
    );
    assert!(
        !status_json
            .get("also_active_on")
            .and_then(Value::as_array)
            .unwrap()
            .is_empty(),
        "status should hint active station on another store: {status_json}"
    );
    assert!(
        status_json
            .get("backend_warning")
            .and_then(Value::as_str)
            .is_some(),
        "status should include backend warning: {status_json}"
    );
}

#[cfg(target_os = "linux")]
fn assert_hostile_prebound_endpoint_rejected_before_hello(env: &ProcessEnv) {
    use std::io::Read;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;

    let local = env.daemon_status();
    local.assert_success("local daemon status");
    let local_json = local.json("local daemon status");
    let endpoint = PathBuf::from(
        local_json
            .get("endpoint")
            .and_then(Value::as_str)
            .expect("local endpoint"),
    );
    let cap_path = PathBuf::from(
        local_json
            .get("cap_path")
            .and_then(Value::as_str)
            .expect("local cap path"),
    );
    let singleton_hash = local_json
        .get("singleton_hash")
        .and_then(Value::as_str)
        .expect("singleton hash");
    let protocol_major = local_json
        .get("protocol_version")
        .and_then(|v| v.get("major"))
        .and_then(Value::as_u64)
        .expect("protocol major");

    let _ = std::fs::remove_file(&endpoint);
    let listener = UnixListener::bind(&endpoint).expect("bind hostile unix listener");
    std::fs::set_permissions(&endpoint, std::fs::Permissions::from_mode(0o600))
        .expect("restrict hostile socket path");

    let fake_cap = serde_json::json!({
        "instance_id": "hostile-instance",
        "admin_cap": "hostile-admin-cap",
        "singleton_hash": singleton_hash,
        "protocol_major": protocol_major,
        "server_pid": std::process::id(),
        "server_start_time": 1,
    });
    std::fs::write(
        &cap_path,
        serde_json::to_vec(&fake_cap).expect("fake cap json"),
    )
    .expect("write fake cap");

    let (tx, rx) = mpsc::channel();
    let acceptor = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().expect("accept hostile client");
        stream
            .set_read_timeout(Some(Duration::from_millis(500)))
            .expect("set read timeout");
        let mut buf = [0u8; 512];
        let read = match stream.read(&mut buf) {
            Ok(n) => buf[..n].to_vec(),
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                Vec::new()
            }
            Err(e) => panic!("hostile read failed: {e}"),
        };
        tx.send(read).expect("send leaked bytes");
    });

    let out = env.run_with_session(
        "real14-hostile-session",
        [
            "--json",
            "--address",
            "addr:real14-hostile",
            "attach",
            "--session",
            "real14-hostile-session",
        ],
        Duration::from_secs(4),
    );
    out.assert_failure("hostile pre-bound attach");
    assert_text_contains_any(
        &format!("{} {}", out.stdout, out.stderr),
        &[
            "server executable",
            "unauthorized",
            "server authentication failed",
        ],
        "hostile pre-bound rejection",
    );

    let leaked = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("hostile listener observed connection");
    acceptor.join().expect("hostile listener thread");
    assert!(
        leaked.is_empty(),
        "client disclosed Hello/store metadata to hostile endpoint: {:?}",
        String::from_utf8_lossy(&leaked)
    );
}

#[test]
fn real_process_crash_recovery_wait_needsattach_no_loss() {
    let env = ProcessEnv::new("real-crash");
    let receiver = "real-crash-receiver";
    let sender = "real-crash-sender";
    let receiver_addr = "addr:real-crash-receiver";
    let sender_addr = "addr:real-crash-sender";
    let body = "durable body across daemon crash";

    env.attach(receiver, receiver_addr);
    env.attach(sender, sender_addr);
    let sent = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            receiver_addr,
            "--subject",
            "crash recovery",
            "--body",
            body,
        ],
        Duration::from_secs(5),
    );
    sent.assert_success("send before crash");

    let old_pid = env.daemon_pid();
    terminate_pid(old_pid);
    std::thread::sleep(Duration::from_millis(120));

    let no_spawn_wait = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "250",
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        no_spawn_wait.code,
        Some(3),
        "wait should not respawn after crash; attach owns daemon recovery: stdout={} stderr={}",
        no_spawn_wait.stdout,
        no_spawn_wait.stderr
    );

    env.attach(receiver, receiver_addr);
    let delivered = wait_for_message(&env, receiver, receiver_addr, body);
    let id = message_id(&delivered);
    let ack = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "ack",
            "--session",
            receiver,
            "--id",
            &id.to_string(),
        ],
        Duration::from_secs(5),
    );
    ack.assert_success("ack after crash recovery");
    let ack_json = ack.json("ack after crash recovery");
    assert_eq!(
        ack_json
            .get("delivery_outcome")
            .and_then(Value::as_str)
            .unwrap_or_default(),
        "marked"
    );

    let redelivery = env.run_with_session(
        receiver,
        [
            "--json",
            "--address",
            receiver_addr,
            "wait",
            "--session",
            receiver,
            "--timeout-ms",
            "250",
            "--hang-ms",
            "1000",
        ],
        Duration::from_secs(3),
    );
    assert_eq!(
        redelivery.code,
        Some(2),
        "consumed message should not redeliver: stdout={} stderr={}",
        redelivery.stdout,
        redelivery.stderr
    );
}

#[test]
fn real_process_drain_respawn_epoch_advances() {
    let env = ProcessEnv::new("real-epoch");
    let first = env.attach("real-epoch-one", "addr:real-epoch");
    let first_epoch = first
        .get("lease_epoch")
        .and_then(Value::as_i64)
        .expect("first lease epoch");

    env.stop_daemon_best_effort();
    assert!(env.wait_until_not_running(Duration::from_secs(3)));

    let second = env.attach("real-epoch-two", "addr:real-epoch");
    let second_epoch = second
        .get("lease_epoch")
        .and_then(Value::as_i64)
        .expect("second lease epoch");
    assert!(
        second_epoch > first_epoch,
        "lease epoch should advance after drain/respawn: {first_epoch} -> {second_epoch}"
    );
}

#[cfg(unix)]
fn terminate_pid(pid: u32) {
    assert_ne!(pid, std::process::id(), "refusing to kill current process");
    let rc = unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            panic!("killing daemon pid {pid}: {err}");
        }
    }
}

#[cfg(windows)]
fn terminate_pid(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, TerminateProcess, PROCESS_TERMINATE};

    assert_ne!(pid, std::process::id(), "refusing to kill current process");
    let handle = unsafe { OpenProcess(PROCESS_TERMINATE, 0, pid) };
    if handle == 0 {
        panic!(
            "opening daemon pid {pid} for termination: {}",
            std::io::Error::last_os_error()
        );
    }
    let terminated = unsafe { TerminateProcess(handle, 1) };
    if terminated == 0 {
        let err = std::io::Error::last_os_error();
        unsafe {
            CloseHandle(handle);
        }
        panic!("terminating daemon pid {pid}: {err}");
    }
    unsafe {
        CloseHandle(handle);
    }
    std::thread::sleep(Duration::from_millis(150));
}

#[cfg(not(any(unix, windows)))]
fn terminate_pid(_pid: u32) {
    panic!("daemon process termination is not implemented for this platform");
}

// ---------------------------------------------------------------------------------------------
// Station-intent reconciliation, end to end against a real daemon process (issue #106 / ADR 0052).
//
// These are named with a `station_intent_` prefix so CI can run them on macOS alongside the
// Copilot fallback E2E: the intent store, the owner-private credential rules, and the producer
// probe are all platform-specific, and a Linux-only run would leave the two platforms where the
// rules differ most completely untested.
//
// The fake producer runs *inside the test process*, which is what makes peer verification real
// rather than mocked: the daemon resolves the peer pid over the transport and matches it against
// the pid/start-time/executable the intent records, and those are this test process's own.
// ---------------------------------------------------------------------------------------------

/// A live intent seeded into a running daemon's scope, plus the producer it points at.
struct SeededIntent {
    _producer: telex::intent_test_support::FakeProducer,
    intent: telex::station_intent::StationIntentV1,
    store: telex::station_intent::IntentStore,
}

fn station_intent_store_key(env: &ProcessEnv) -> String {
    format!("sqlite:{}", env.db.display())
}

#[cfg(windows)]
fn bridge_command(env: &ProcessEnv, session: &str, address: &str, args: &[&str]) -> CmdOutput {
    let mut cmd = env.command_with_session(session);
    configure_copilot_home(&mut cmd, &env.home);
    cmd.env("COPILOT_AGENT_SESSION_ID", session)
        .args(["--json", "--address", address, "copilot"])
        .args(args);
    run_command_with_capture(cmd, &env.root, Duration::from_secs(12))
}

#[cfg(windows)]
fn publish_bridge(env: &ProcessEnv, session: &str, secret: &str) {
    let registry = serde_json::json!({
        "sessionId": session, "pid": std::process::id(), "protocol": 2, "secret": secret
    });
    telex::platform_fs::write_owner_only_file_atomic(
        &copilot_bridge_registry_path(&env.home, session),
        registry.to_string().as_bytes(),
    )
    .unwrap();
}

#[cfg(windows)]
fn transfer_fixture_lease(db: &Path, address: &str, owner: &str, epoch: i64) {
    let db = rusqlite::Connection::open(db).unwrap();
    assert_eq!(
        db.execute(
            "UPDATE leases SET owner_instance_id='fixture-successor',
             lease_epoch=lease_epoch+1, daemon_fence_token=daemon_fence_token+1
             WHERE address=?1 AND owner_instance_id=?2 AND lease_epoch=?3",
            rusqlite::params![address, owner, epoch],
        )
        .unwrap(),
        1
    );
}

#[cfg(windows)]
#[test]
fn station_intent_watch_bridge_refuses_handoff_or_unavailable_lease_during_probe() {
    use telex::station_intent::{IntentId, IntentStore};
    for handoff in [true, false] {
        let env = ProcessEnv::new("watch-bridge-lease");
        let session = format!("watch-lease-{}-{handoff}", std::process::id());
        let address = "addr:watch-lease";
        bridge_command(&env, &session, address, &["attach", "--copilot-bridge"])
            .assert_success("cold attach");
        let cap = env.cap_json();
        let store =
            IntentStore::open(&env.run_dir, cap["singleton_hash"].as_str().unwrap()).unwrap();
        let id = IntentId::derive(&station_intent_store_key(&env), &session, address);
        let pending = store.load(&id).unwrap();
        assert_eq!(
            pending.state,
            telex::daemon_ipc::IntentRecoveryState::Pending
        );
        let owner = pending.armed.as_ref().unwrap().daemon_instance_id.clone();
        let db = rusqlite::Connection::open(&env.db).unwrap();
        let lease = || {
            db.query_row(
                "SELECT owner_instance_id, lease_epoch FROM leases WHERE address=?1",
                [address],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        let (original, epoch) = lease();
        assert_eq!(owner, original);
        let path = env.db.clone();
        let secret = "w".repeat(64);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _bridge = runtime.block_on(
            telex::intent_test_support::FakeProducer::start_copilot_bridge(
                &session,
                &secret,
                move || {
                    // The detailed daemon status has returned, but the authenticated probe has not.
                    if handoff {
                        transfer_fixture_lease(&path, address, &owner, epoch);
                    } else {
                        let db = rusqlite::Connection::open(&path).unwrap();
                        db.execute_batch("ALTER TABLE leases RENAME TO saved_leases")
                            .unwrap();
                    }
                },
            ),
        );
        publish_bridge(&env, &session, &secret);
        let refused = bridge_command(
            &env,
            &session,
            address,
            &["watch-bridge", "--for-secs", "1"],
        );
        if !handoff {
            db.execute_batch("ALTER TABLE saved_leases RENAME TO leases")
                .unwrap();
        }
        assert_eq!(refused.code, Some(1), "{refused:?}");
        assert!(refused.stderr.contains("durable push lease"), "{refused:?}");
        assert!(!refused.stderr.contains("Watching authenticated"));
        assert_eq!(store.load(&id).unwrap(), pending);
        if handoff {
            assert_eq!(lease(), ("fixture-successor".into(), epoch + 1));
        } else {
            assert_eq!(lease(), (original, epoch));
        }
    }
}

#[cfg(windows)]
#[test]
fn station_intent_watch_bridge_never_waits_out_a_handoff_to_promote_or_announce() {
    use telex::daemon_ipc::IntentRecoveryState::{Live, Pending};
    use telex::station_intent::{IntentId, IntentStore};

    for state in [Pending, Live] {
        let env = ProcessEnv::new("watch-contended");
        let session = format!("watch-lock-{}-{state:?}", std::process::id());
        let address = "addr:watch-contended";
        let copilot = |args: &[&str]| bridge_command(&env, &session, address, args);
        copilot(&["attach", "--copilot-bridge"]).assert_success("cold attach");
        let cap = env.cap_json();
        let store =
            IntentStore::open(&env.run_dir, cap["singleton_hash"].as_str().unwrap()).unwrap();
        let id = IntentId::derive(&station_intent_store_key(&env), &session, address);
        let lock_path = store.root().join(format!("{}.lock", id.file_name()));
        let secret = "w".repeat(64);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let (arm, armed) = std::sync::mpsc::channel();
        let (locked, holder) = std::sync::mpsc::channel();
        let _bridge = runtime.block_on(
            telex::intent_test_support::FakeProducer::start_copilot_bridge(
                &session,
                &secret,
                move || {
                    if armed.try_recv().is_ok() {
                        let lock =
                            telex::platform_fs::try_acquire_owner_private_advisory_lock(&lock_path)
                                .unwrap();
                        locked.send(lock).unwrap();
                    }
                },
            ),
        );
        publish_bridge(&env, &session, &secret);
        let watch = || copilot(&["watch-bridge", "--for-secs", "1"]);
        if state == Live {
            watch().assert_success("warm up the live binding");
        }
        let before = store.load(&id).unwrap();
        assert_eq!(before.state, state);
        let owner = &before.armed.as_ref().unwrap().daemon_instance_id;
        let db = rusqlite::Connection::open(&env.db).unwrap();
        let epoch: i64 = db
            .query_row(
                "SELECT lease_epoch FROM leases WHERE address=?1",
                [address],
                |r| r.get(0),
            )
            .unwrap();

        // Hold the guard from the probe callback through the handoff. A retrying writer
        // could still get the lock within its 480 ms budget and use the old lease proof.
        let refused = std::thread::scope(|scope| {
            arm.send(()).unwrap();
            let startup = scope.spawn(watch);
            let lock = holder
                .recv_timeout(Duration::from_secs(12))
                .expect("probe held the intent lock");
            std::thread::sleep(Duration::from_millis(175));
            transfer_fixture_lease(&env.db, address, owner, epoch);
            drop(lock);
            startup.join().unwrap()
        });
        assert_eq!(refused.code, Some(1), "{refused:?}");
        // A slow backend may see the new owner on the first read instead.
        assert!(
            refused.stderr.contains("immediately after lease proof")
                || refused.stderr.contains("durable push lease"),
            "{refused:?}"
        );
        assert!(!refused.stderr.contains("Watching authenticated"));
        let after = store.load(&id).unwrap();
        assert_eq!(after.state, before.state);
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.producer, before.producer);
        assert_eq!(after.armed, before.armed);
        let successor: (String, i64) = db
            .query_row(
                "SELECT owner_instance_id, lease_epoch FROM leases WHERE address=?1",
                [address],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(successor, ("fixture-successor".into(), epoch + 1));
    }
}

#[cfg(windows)]
#[test]
fn station_intent_turn_stop_refuses_mismatched_hooks_and_recovers_unchanged_bridge() {
    use telex::daemon_ipc::IntentRecoveryState::{Live, Pending};
    use telex::station_intent::{IntentId, IntentStore};

    let mut env = ProcessEnv::new("turn-stop-recovery");
    env.liveness_window_secs = 15;
    let session = format!("turn-stop-{}", std::process::id());
    let address = "addr:turn-stop";
    bridge_command(&env, &session, address, &["attach", "--copilot-bridge"])
        .assert_success("cold attach");
    let cap = env.cap_json();
    let store = IntentStore::open(&env.run_dir, cap["singleton_hash"].as_str().unwrap()).unwrap();
    let id = IntentId::derive(&station_intent_store_key(&env), &session, address);
    let pending = store.load(&id).unwrap();
    assert_eq!(pending.state, Pending);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let secret = "h".repeat(64);
    let _bridge = runtime.block_on(
        telex::intent_test_support::FakeProducer::start_copilot_bridge(&session, &secret, || {}),
    );
    publish_bridge(&env, &session, &secret);
    let payload = env.root.join("agent-stop.json");
    std::fs::write(
        &payload,
        serde_json::json!({"sessionId": session}).to_string(),
    )
    .unwrap();
    let hook = |name: &str, current: &str| {
        let mut cmd = env.command_with_session(current);
        configure_copilot_home(&mut cmd, &env.home);
        cmd.env("COPILOT_AGENT_SESSION_ID", current)
            .env("TELEX_COPILOT_DRAIN", "on")
            .env("TELEX_TURN_GUARD", "on")
            .env("TELEX_TURN_GUARD_MAX_NUDGES", "2")
            .args(["--json", "copilot", name])
            .stdin(Stdio::from(std::fs::File::open(&payload).unwrap()));
        let result = run_command_with_capture(cmd, &env.root, Duration::from_secs(20));
        result.assert_success(name);
        result.json(name)
    };

    let warning = hook("turn-guard", "different-session");
    assert_eq!(warning["decision"], "block");
    let reason = warning["reason"].as_str().unwrap();
    assert!(reason.contains("push-status") && reason.contains("30 seconds"));
    assert!(!reason.contains(&session) && !reason.contains(address));
    assert_eq!(hook("turn-guard", "different-session")["decision"], "allow");
    assert_eq!(
        hook("drain", "different-session")["outcome"],
        "session_mismatch"
    );
    assert_eq!(store.load(&id).unwrap(), pending);
    assert_eq!(hook("drain", &session)["drain"], true);
    let live = store.load(&id).unwrap();
    assert_eq!(live.state, Live);

    let hook_log =
        std::fs::read_to_string(env.run_dir.join("copilot").join("hook-events.ndjson")).unwrap();
    let mismatch = hook_log
        .lines()
        .find(|line| line.contains("selected_id_hash="))
        .unwrap();
    assert!(mismatch.contains("hook_pid=") && mismatch.contains("environment_id_hash="));
    assert!(!mismatch.contains(&session) && !mismatch.contains("different-session"));

    terminate_pid(env.daemon_pid());
    assert_eq!(
        hook("drain", "different-session")["outcome"],
        "session_mismatch"
    );
    assert!(env.wait_until_not_running(Duration::from_secs(3)));
    assert_eq!(store.load(&id).unwrap().generation, live.generation);
    assert_eq!(hook("drain", &session)["drain"], true);
    assert_ne!(env.cap_json()["instance_id"], cap["instance_id"]);
    wait_until_push_restored(&env, &session, address, Duration::from_secs(30))
        .expect("matching turn stop should restore push without reattaching");
    let restored = store.load(&id).unwrap();
    assert_eq!(restored.producer, live.producer);
    assert_eq!(restored.generation, live.generation);
    assert!(env.stop_daemon_best_effort());
    assert_eq!(hook("drain", &session)["drain"], false);
    assert!(env.wait_until_not_running(Duration::from_secs(3)));
}

#[cfg(windows)]
fn start_watch_host(
    env: &ProcessEnv,
    runtime: &tokio::runtime::Runtime,
    session: &str,
) -> telex::intent_test_support::FakeProducer {
    let secret = "b".repeat(64);
    let bridge = runtime.block_on(
        telex::intent_test_support::FakeProducer::start_copilot_bridge(session, &secret, || {}),
    );
    let registry = serde_json::json!({
        "sessionId": session, "pid": std::process::id(), "lifecyclePid": std::process::id(),
        "protocol": 2, "secret": secret
    });
    telex::platform_fs::write_owner_only_file_atomic(
        &copilot_bridge_registry_path(&env.home, session),
        registry.to_string().as_bytes(),
    )
    .unwrap();
    bridge
}

#[cfg(windows)]
fn watch_command(env: &ProcessEnv, session: &str, address: &str, log: &Path) -> Command {
    let mut cmd = env.command_with_session(session);
    configure_copilot_home(&mut cmd, &env.home);
    cmd.env("COPILOT_AGENT_SESSION_ID", session)
        .args(["--json", "--address", address, "copilot", "watch-bridge"])
        .stderr(std::fs::File::create(log).unwrap())
        .stdout(Stdio::null());
    cmd
}

#[cfg(windows)]
fn expect_watch(child: &mut std::process::Child, log: &Path, text: &str, seconds: u64) {
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        let output = std::fs::read_to_string(log).unwrap();
        assert!(
            child.try_wait().unwrap().is_none() && Instant::now() < deadline,
            "{}: missing {text} or exited: {output}",
            log.display()
        );
        if output.contains(text) {
            return;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(all(windows, debug_assertions))]
#[test]
fn station_intent_watch_follower_bounds_publication_and_hello_ack_together() {
    use telex::platform_fs::try_acquire_owner_private_advisory_lock;
    use telex::station_intent::{IntentId, IntentStore};

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut env = ProcessEnv::new("watch-stall");
    env.liveness_window_secs = 15;
    let session = format!("watch-stall-{}", std::process::id());
    let address = "addr:watch-stall";
    bridge_command(&env, &session, address, &["attach", "--copilot-bridge"])
        .assert_success("attach");
    let _bridge = start_watch_host(&env, &runtime, &session);
    let log = env.root.join("watch.log");
    let mut watch = watch_command(&env, &session, address, &log)
        .spawn()
        .unwrap();
    expect_watch(&mut watch, &log, "Watching authenticated", 12);

    let cap = env.cap_json();
    let store = IntentStore::open(&env.run_dir, cap["singleton_hash"].as_str().unwrap()).unwrap();
    let id = IntentId::derive(&station_intent_store_key(&env), &session, address);
    let watch_lock = store.root().join(format!("{id}.bridge-watch.lock"));
    assert!(watch_lock.exists() && try_acquire_owner_private_advisory_lock(&watch_lock).is_err());

    // Act as the elected launcher so this watch can only take the follower path.
    let _leader = try_acquire_owner_private_advisory_lock(
        &env.cap_path().unwrap().with_extension("recovery.lock"),
    )
    .unwrap();
    terminate_pid(env.daemon_pid());
    expect_watch(&mut watch, &log, "watch coverage suspended", 6);
    let start = Instant::now();
    let marker = env.root.join("waiting-for-ack");
    let mut successor = env
        .command_with_session(&session)
        .args(["daemon", "serve"])
        .env(
            "TELEX_DAEMON_RECOVERY_FROM",
            cap["instance_id"].as_str().unwrap(),
        )
        .env("TELEX_TEST_CAP_PUBLICATION_DELAY_MS", "2000")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MS", "20000")
        .env("TELEX_TEST_HELLO_ACK_DELAY_MARKER", &marker)
        .spawn()
        .unwrap();
    let budget = telex::daemon::READINESS_TIMEOUT + Duration::from_millis(1500);
    let exit = wait_status_with_timeout(watch, budget.saturating_sub(start.elapsed()));
    let elapsed = start.elapsed();
    successor.kill().unwrap();
    successor.wait().unwrap();
    let output = std::fs::read_to_string(&log).unwrap();
    assert!(marker.exists(), "follower never sent Hello: {output}");
    assert_eq!(exit, (Some(1), false), "{elapsed:?}: {output}");
    assert!(
        output.contains("waiting for recovery successor and HelloAck"),
        "{output}"
    );
    assert!(
        output.contains("Check addr:watch-stall on") && output.contains("copilot push-status"),
        "{output}"
    );
    let _released = try_acquire_owner_private_advisory_lock(&watch_lock).unwrap();
}

#[cfg(all(windows, debug_assertions))]
#[test]
fn station_intent_watch_followers_retain_exclusivity_across_delayed_publication() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let mut env = ProcessEnv::new("watch-followers");
    env.liveness_window_secs = 15;
    let session = format!("watch-followers-{}", std::process::id());
    let addresses = ["addr:watch-one", "addr:watch-two"];
    for address in addresses {
        bridge_command(&env, &session, address, &["attach", "--copilot-bridge"])
            .assert_success("attach");
    }
    let _bridge = start_watch_host(&env, &runtime, &session);
    let marker = env.root.join("endpoint-bound");
    let mut watches = Vec::new();
    for address in addresses {
        let log = env.root.join(format!("watch-{}.log", watches.len()));
        let mut child = watch_command(&env, &session, address, &log)
            .env("TELEX_TEST_CAP_PUBLICATION_DELAY_MS", "1500")
            .env("TELEX_TEST_CAP_PUBLICATION_DELAY_MARKER", &marker)
            .spawn()
            .unwrap();
        expect_watch(&mut child, &log, "Watching authenticated", 12);
        watches.push((address, child, log));
        std::thread::sleep(Duration::from_millis(120));
    }
    assert!(!env
        .cap_path()
        .unwrap()
        .with_extension("recovery.lock")
        .exists());
    let predecessor = env.cap_json()["instance_id"].clone();
    terminate_pid(env.daemon_pid());
    wait_until_path_exists(&marker, Duration::from_secs(8));
    for (_, child, log) in &mut watches {
        expect_watch(child, log, "watch coverage suspended", 3);
    }
    assert_eq!(env.cap_json()["instance_id"], predecessor);
    for (_, child, log) in &mut watches {
        expect_watch(child, log, "Verified fresh push watch", 45);
    }
    let cap = env.cap_json();
    assert_ne!(cap["instance_id"], predecessor);
    assert_eq!(cap["recovery"]["Ready"]["predecessor"], predecessor);
    for (address, child, _) in &mut watches {
        assert!(child.try_wait().unwrap().is_none());
        let duplicate = bridge_command(
            &env,
            &session,
            address,
            &["watch-bridge", "--for-secs", "1"],
        );
        assert_eq!(duplicate.code, Some(1), "{duplicate:?}");
        assert!(
            duplicate.stderr.contains("exclusive bridge watch"),
            "{duplicate:?}"
        );
    }
    assert!(env.stop_daemon_best_effort());
    for (_, child, _) in watches {
        assert_eq!(
            wait_status_with_timeout(child, Duration::from_secs(12)),
            (Some(1), false)
        );
    }
}

#[cfg(windows)]
#[test]
fn station_intent_watch_recovers_only_unexpected_loss_with_current_authority() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    for case in ["loss", "drain", "handoff", "expired", "timed"] {
        let mut env = ProcessEnv::new(&format!("watch-loss-{case}"));
        env.liveness_window_secs = 15;
        let session = format!("watch-loss-{case}-{}", std::process::id());
        let address = "addr:watch-loss";
        bridge_command(&env, &session, address, &["attach", "--copilot-bridge"])
            .assert_success("attach");
        let _bridge = start_watch_host(&env, &runtime, &session);
        let log = env.root.join("watch.log");
        let mut cmd = watch_command(&env, &session, address, &log);
        if case == "timed" {
            cmd.args(["--for-secs", "30"]);
        }
        let mut child = cmd.spawn().unwrap();
        expect_watch(&mut child, &log, "Watching authenticated", 12);
        let original = env.cap_json();
        if case == "drain" {
            assert!(env.stop_daemon_best_effort());
        } else {
            terminate_pid(env.daemon_pid());
            if case == "handoff" {
                transfer_fixture_lease(
                    &env.db,
                    address,
                    original["instance_id"].as_str().unwrap(),
                    1,
                );
            } else if case == "expired" {
                let db = rusqlite::Connection::open(&env.db).unwrap();
                assert_eq!(
                    db.execute(
                        "UPDATE leases SET heartbeat_at_ms=0, daemon_fence_token=daemon_fence_token+1 WHERE address=?1",
                        [address]
                    )
                    .unwrap(),
                    1
                );
            }
        }
        if case == "loss" {
            expect_watch(&mut child, &log, "Verified fresh push watch", 45);
            assert_ne!(env.cap_json()["instance_id"], original["instance_id"]);
            let info =
                bridge_command(&env, &session, address, &["push-status"]).json("push status");
            assert_eq!(info["attended_push"], true);
            terminate_pid(env.daemon_pid());
        }
        assert_eq!(
            wait_status_with_timeout(child, Duration::from_secs(12)),
            (Some(1), false),
            "{case}"
        );
        let output = std::fs::read_to_string(&log).unwrap();
        assert!(output.contains("copilot push-status"), "{case}: {output}");
        if case == "loss" {
            assert!(output.contains("refusing a restart loop"), "{output}");
        } else {
            assert_eq!(
                env.cap_json()["instance_id"],
                original["instance_id"],
                "{case}"
            );
        }
        assert!(env.wait_until_not_running(Duration::from_secs(3)));
    }
}

#[cfg(windows)]
#[test]
fn station_intent_watch_bridge_finalizes_cold_attach_without_hooks_and_survives_restart() {
    use telex::daemon_ipc::IntentRecoveryState::{Live, Pending};
    use telex::station_intent::{IntentId, IntentStore, STATION_INTENT_ARMED_PENDING_TTL};

    let mut env = ProcessEnv::new("watch-bridge-cold");
    // The general crash fixtures use zero to expire every heartbeat immediately.
    env.liveness_window_secs = 15;
    let session = format!("watch-cold-{}", std::process::id());
    let address = "addr:watch-cold";
    let copilot = |args: &[&str]| bridge_command(&env, &session, address, args);
    copilot(&["attach", "--copilot-bridge", "--wake-on-cc"]).assert_success("cold attach");
    let cap = env.cap_json();
    let store = IntentStore::open(&env.run_dir, cap["singleton_hash"].as_str().unwrap()).unwrap();
    let id = IntentId::derive(&station_intent_store_key(&env), &session, address);
    let pending = store.load(&id).unwrap();
    assert_eq!(pending.state, Pending);
    assert!(pending.armed.is_some());
    assert_eq!(pending.producer.pid, 0);

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let secret = "w".repeat(64);
    let _bridge = runtime.block_on(
        telex::intent_test_support::FakeProducer::start_copilot_bridge(&session, &secret, || {}),
    );
    let watch = || copilot(&["watch-bridge", "--for-secs", "1"]);
    let status = || copilot(&["push-status"]).json("push status");
    publish_bridge(&env, &session, &"x".repeat(64));
    let unverified = status();
    assert_eq!(unverified["bridge_reachable"], false);
    assert_eq!(unverified["daemon_member_present"], true);
    assert!(unverified["attended_push"].is_null());
    let refused = watch();
    assert_eq!(refused.code, Some(1), "{refused:?}");
    assert!(refused.stderr.contains("refused the probe"), "{refused:?}");
    assert!(!refused.stderr.contains("Watching authenticated"));
    assert_eq!(store.load(&id).unwrap(), pending);

    publish_bridge(&env, &session, &secret);
    let ready = watch();
    ready.assert_success("hookless watch");
    assert!(ready
        .stderr
        .contains("Watching authenticated push bridge PID"));
    assert_eq!(ready.json("watch")["outcome"], "window_ended");
    let live = store.load(&id).unwrap();
    assert_eq!(live.state, Live);
    assert_eq!(live.generation, pending.generation + 1);
    assert_eq!(live.armed, pending.armed);
    assert_eq!(live.producer.pid, std::process::id());
    assert!(live.wake_on_cc && live.cc_watermark_ms.is_some());
    watch().assert_success("already live watch");
    assert_eq!(store.load(&id).unwrap().generation, live.generation);

    assert!(env.stop_daemon_best_effort());
    let down = status();
    assert_eq!(down["bridge_reachable"], true);
    assert_eq!(down["daemon_present"], false);
    assert_eq!(down["attended_push"], false);
    assert_eq!(store.load(&id).unwrap().generation, live.generation);
    let after_ttl = pending.armed.unwrap().armed_at_ms
        + STATION_INTENT_ARMED_PENDING_TTL.as_millis() as i64
        + 1;
    let gc = store
        .gc_complete_local(
            after_ttl,
            Some(&live.producer.host_id),
            Some(&live.producer.boot_id),
        )
        .unwrap();
    assert!(gc.removed.is_empty(), "{:?}", gc.reasons);
    assert_eq!(store.load(&id).unwrap().state, Live);
    spawn_daemon_via_side_station(&env, "watch-successor");
    wait_until_push_restored(&env, &session, address, Duration::from_secs(30))
        .expect("the successor must restore the watched binding without a hook or reattach");
    assert_ne!(cap["server_pid"], env.cap_json()["server_pid"]);
    let restored = status();
    assert_eq!(restored["bridge_pid"], down["bridge_pid"]);
    assert_eq!(
        restored["daemon_instance_id"],
        env.cap_json()["instance_id"]
    );
    assert_eq!(restored["attended_push"], true, "{restored}");
    transfer_fixture_lease(
        &env.db,
        address,
        restored["daemon_instance_id"].as_str().unwrap(),
        restored["lease_epoch"].as_i64().unwrap(),
    );
    assert_eq!(status()["attended_push"], false);
}

/// Seed a `Live` intent for `session`/`address` into the daemon scope that `env` uses.
///
/// The daemon is already running at this point, so its singleton hash is read from the capability
/// file rather than recomputed — the scope must be the one the daemon will actually scan.
async fn seed_station_intent(
    env: &ProcessEnv,
    session: &str,
    address: &str,
    behavior: telex::intent_test_support::ProducerBehavior,
) -> SeededIntent {
    seed_station_intent_in_store(
        env,
        &station_intent_store_key(env),
        session,
        address,
        behavior,
    )
    .await
}

/// Seed a `Live` intent for `session`/`address` naming an explicit `store_key`.
///
/// The intent scope is keyed by the daemon's run dir and singleton hash, not by the store, so one
/// daemon's scope legitimately holds intents for several stores. Tests about multi-store behaviour
/// need to say which store each record names, which the `env`-derived form cannot express.
async fn seed_station_intent_in_store(
    env: &ProcessEnv,
    store_key: &str,
    session: &str,
    address: &str,
    behavior: telex::intent_test_support::ProducerBehavior,
) -> SeededIntent {
    use telex::intent_test_support::{
        live_intent, register_test_handler_kind, write_credential_file, FakeProducer,
    };

    register_test_handler_kind();
    let singleton_hash = env
        .cap_json()
        .get("singleton_hash")
        .and_then(Value::as_str)
        .expect("cap file records the singleton hash")
        .to_string();

    // The producer root is the one the daemon registers at composition time, resolved from the
    // same HOME the daemon process was spawned with.
    let home = copilot_runtime_home(env);
    let root = telex::platform_fs::ensure_producer_root(&copilot_bridge_root(&home))
        .expect("secure the bridge producer root");
    telex::handler_kinds::register_producer_root(
        telex::handler_kinds::COPILOT_BRIDGE_ROOT_ID,
        root.clone(),
    );

    let secret = "p".repeat(64);
    let producer = FakeProducer::start(&root, session, &secret, behavior).await;
    let credential = root.join(format!("{session}.json"));
    write_credential_file(&credential, &secret);

    let store = telex::station_intent::IntentStore::open(&env.run_dir, &singleton_hash)
        .expect("open the daemon intent scope");
    let intent = live_intent(
        store_key,
        session,
        address,
        &singleton_hash,
        &producer,
        telex::handler_kinds::COPILOT_BRIDGE_ROOT_ID,
        &credential,
    );
    store
        .write_atomic(&intent)
        .expect("seed the station intent");
    SeededIntent {
        _producer: producer,
        intent,
        store,
    }
}

/// Spawn (or keep alive) a daemon without touching the station under test.
///
/// `status` deliberately never spawns a daemon, and attaching to the *target* address would run
/// straight into the anti-downgrade guard — which is the subject of other tests, not the setup of
/// these. Attaching a side station is the neutral way to get a successor running.
fn spawn_daemon_via_side_station(env: &ProcessEnv, label: &str) {
    let session = format!("{label}-spawner");
    let address = format!("addr:{label}-spawner");
    let mut cmd = env.command_with_session(&session);
    configure_copilot_home(&mut cmd, &copilot_runtime_home(env));
    cmd.args([
        "--json",
        "--address",
        &address,
        "attach",
        "--session",
        &session,
    ]);
    run_command_with_capture(cmd, &env.root, Duration::from_secs(10))
        .assert_success("attach a side station to spawn the daemon");
}

/// Poll until the running daemon has observed the seeded intent in a reconcile pass.
///
/// The index is populated by a pass, not by the write, so a test that drains immediately after
/// seeding would assert against an index that has legitimately not caught up yet.
fn wait_until_intent_observed(
    env: &ProcessEnv,
    session: &str,
    address: &str,
    timeout: Duration,
) -> bool {
    wait_until_intent_observed_with_executable(env, &env.bin, session, address, timeout)
}

fn wait_until_intent_observed_with_executable(
    env: &ProcessEnv,
    executable: &Path,
    session: &str,
    address: &str,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let mut command = Command::new(executable);
        env.configure_command(&mut command, session);
        command.args(["--json", "--address", address, "status"]);
        let status = run_command_with_capture(command, &env.root, Duration::from_secs(8));
        if status.code == Some(0) {
            let json = status.json("station status");
            if json
                .get("station_intents")
                .and_then(Value::as_array)
                .is_some_and(|rows| !rows.is_empty())
            {
                return true;
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// Poll `telex --address <addr> status` until push is registered, or return the elapsed time.
fn wait_until_push_restored(
    env: &ProcessEnv,
    session: &str,
    address: &str,
    timeout: Duration,
) -> Option<Duration> {
    let started = Instant::now();
    let deadline = started + timeout;
    while Instant::now() < deadline {
        let status = env.run_with_session(
            session,
            ["--json", "--address", address, "status"],
            Duration::from_secs(8),
        );
        if status.code == Some(0) {
            let json = status.json("station status");
            if json.get("push_registered").and_then(Value::as_bool) == Some(true) {
                return Some(started.elapsed());
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    None
}

/// Issue #212: `daemon stop --drain` must not report completion while the drained process -- which
/// may still own its store lock -- is alive, even though its endpoint is already gone. Exit is not
/// itself treated as lock-release proof: the successor's real store open is asserted separately,
/// and live-holder refusal stays covered by `real_process_02_second_instance_and_store_lock`.
///
/// A debug-only fault hook drops the predecessor's endpoint on drain and then keeps the process
/// alive for a bounded window. The test separates the three boundaries: the hook's marker proves
/// the endpoint-gone/process-alive window was exercised; the reuse-safe pid/start-time probe proves
/// the drained process had exited (its process object was signaled) when `stop --drain` returned;
/// and an immediate successor spawn proves actual store admission rather than inferring it.
#[test]
fn daemon_stop_drain_returns_only_after_the_drained_process_exits() {
    let env = ProcessEnv::new("stop-drain-exit");
    let session = "stop-drain-exit-session";
    let address = "addr:stop-drain-exit";
    let marker = env.root.join("post-drain-exit-delayed");

    let mut attach = env.command_with_session(session);
    attach
        .env("TELEX_TEST_POST_DRAIN_EXIT_DELAY_MS", "3000")
        .env("TELEX_TEST_POST_DRAIN_EXIT_DELAY_MARKER", &marker)
        .args([
            "--json",
            "--address",
            address,
            "attach",
            "--session",
            session,
            "--description",
            "stop drain exit",
        ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach spawns the predecessor and opens its store");
    let (pid, start_time) = env
        .daemon_identity()
        .expect("the predecessor publishes a reuse-safe identity");

    let stop = env.run_with_session(
        session,
        ["--json", "daemon", "stop", "--drain"],
        Duration::from_secs(20),
    );
    stop.assert_success("daemon stop --drain");
    let drained = stop.json("daemon stop --drain");
    assert_eq!(
        std::fs::read_to_string(&marker).ok().as_deref(),
        Some(pid.to_string().as_str()),
        "the drained predecessor must have exercised the endpoint-gone/process-alive window"
    );
    assert!(
        telex::session_watch::process_exited_with_start_time(pid, start_time),
        "stop --drain returned while the drained process {pid} was still alive: {drained}"
    );
    assert_eq!(drained.get("exited").and_then(Value::as_bool), Some(true));
    assert_eq!(
        drained.get("server_pid").and_then(Value::as_u64),
        Some(u64::from(pid))
    );

    // No wait of any kind here: the completed drain is the successor's precondition.
    spawn_daemon_via_side_station(&env, "stop-drain-exit");
    let (successor, _) = env
        .daemon_identity()
        .expect("the successor publishes a reuse-safe identity");
    assert_ne!(successor, pid, "a fresh successor must own the store");
    eprintln!(
        "[#212] predecessor pid={pid} start_time={start_time} endpoint_dropped_marker=present \
         stop={drained} successor_pid={successor} successor_store_open=ok"
    );
}

#[test]
fn station_intent_daemon_restart_restores_push_without_manual_resume() {
    let env = ProcessEnv::new("station-intent-restart");
    let session = "station-intent-restart-session";
    let address = "addr:station-intent-restart";
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    // A plain attach spawns the daemon and creates the store the reconciler is allowed to open.
    let mut attach = env.command_with_session(session);
    configure_copilot_home(&mut attach, &copilot_runtime_home(&env));
    attach.args([
        "--json",
        "--address",
        address,
        "attach",
        "--session",
        session,
        "--description",
        "station intent restart",
    ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach before seeding the station intent");

    let seeded = runtime.block_on(seed_station_intent(
        &env,
        session,
        address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));

    // Graceful drain: the pre-drain report must name the recoverable intent *before* any lease is
    // released, so an operator knows what a successor has to restore. Wait for the running daemon
    // to observe the seeded intent first — the index is populated by a pass, not by the write.
    assert!(
        wait_until_intent_observed(&env, session, address, Duration::from_secs(30)),
        "the running daemon must observe the seeded intent within a few reconcile ticks"
    );
    let mut stop = env.command_with_session(session);
    configure_copilot_home(&mut stop, &copilot_runtime_home(&env));
    stop.args(["--json", "daemon", "stop", "--drain"]);
    let stop = run_command_with_capture(stop, &env.root, Duration::from_secs(20));
    stop.assert_success("daemon stop --drain");
    let drained = stop.json("daemon stop --drain");
    assert_eq!(
        drained
            .pointer("/station_intents/recoverable")
            .and_then(Value::as_u64),
        Some(1),
        "the drain report must name the recoverable station intent: {drained}"
    );
    assert!(
        drained
            .pointer("/station_intents/index_as_of_ms")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            > 0,
        "the drain report must carry its own staleness"
    );
    assert!(env.wait_until_not_running(Duration::from_secs(5)));

    // Any client operation spawns the successor; its startup scan must restore push with no
    // manual resume anywhere in this test.
    spawn_daemon_via_side_station(&env, "station-intent-restart");
    let elapsed = wait_until_push_restored(&env, session, address, Duration::from_secs(45))
        .expect("push delivery must be restored automatically after a daemon replacement");

    // The published graceful bound, read from the constants rather than a literal.
    let bound = Duration::from_millis(telex::daemon_reconcile::graceful_recovery_bound_ms());
    assert!(
        elapsed <= bound * 4,
        "recovery took {elapsed:?}, well past the published bound of {bound:?} (allowing for process spawn)"
    );

    // The restored member carries the shared argv, including the epoch fence flag.
    let status = env.run_with_session(
        session,
        ["--json", "--address", address, "status"],
        Duration::from_secs(8),
    );
    status.assert_success("station status after restore");
    let status = status.json("station status after restore");
    assert_eq!(
        status.get("push_registered").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        status
            .get("live_intent_missing_member")
            .and_then(Value::as_bool),
        Some(false),
        "a restored intent must no longer be reported as missing its member"
    );

    // The durable manifest was not consumed or rewritten into a terminal state by restoration.
    let reloaded = seeded
        .store
        .load(&seeded.intent.id())
        .expect("the intent manifest survives restoration");
    assert_ne!(
        reloaded.state,
        telex::daemon_ipc::IntentRecoveryState::Revoked
    );

    // The published pass bound, observed across the real IPC surface rather than in-process.
    //
    // The bound is end-to-end by construction — the admin handler hands the pass one
    // request-originated deadline and joins it — so the only way to check the claim a caller
    // actually experiences is to make a caller. Both halves matter: the daemon's own reported
    // duration proves the pass bounded itself, and the wall clock proves the answer came back
    // rather than the handler outliving it.
    let mut reconcile = env.command_with_session(session);
    configure_copilot_home(&mut reconcile, &copilot_runtime_home(&env));
    reconcile.args([
        "--json",
        "daemon",
        "reconcile",
        "--timeout-ms",
        &telex::daemon_reconcile::RECONCILE_REQUEST_DEADLINE
            .as_millis()
            .to_string(),
    ]);
    let started = std::time::Instant::now();
    let reconciled = run_command_with_capture(reconcile, &env.root, Duration::from_secs(20));
    let round_trip = started.elapsed();
    reconciled.assert_success("daemon reconcile over IPC");
    let reconciled = reconciled.json("daemon reconcile over IPC");
    let duration_ms = reconciled
        .pointer("/report/duration_ms")
        .and_then(Value::as_u64)
        .expect("a successful reconcile exits 0 only with a report, and every report is timed");
    assert!(
        duration_ms <= telex::daemon_reconcile::RECONCILE_PASS_DEADLINE.as_millis() as u64,
        "the daemon reported a pass of {duration_ms} ms, past its own published deadline"
    );
    // Generous on the spawn side and strict on the bound: a debug-build client start dominates the
    // measurement, so this catches a handler that never answers, not one that is merely slow to
    // launch. The strict in-process form of this assertion — a real IPC round trip held to the
    // 4-second bound with no process-spawn term — lives in `tests/station_intent.rs`.
    assert!(
        round_trip <= telex::daemon_reconcile::RECONCILE_REQUEST_DEADLINE + Duration::from_secs(10),
        "a reconcile round trip took {round_trip:?}; the request is bounded at {:?} plus process \
         spawn",
        telex::daemon_reconcile::RECONCILE_REQUEST_DEADLINE
    );
}

#[cfg(any(windows, target_os = "linux"))]
#[test]
fn station_intent_upgrade_runs_the_selected_successor_and_restores_push() {
    let env = ProcessEnv::new("station-intent-upgrade");
    let session = "station-intent-upgrade-session";
    let address = "addr:station-intent-upgrade";
    let install_root = env.root.join("install");
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let source = env.bin.to_string_lossy().into_owned();
    let root_arg = install_root.to_string_lossy().into_owned();
    env.run_with_session(
        session,
        [
            "--json",
            "upgrade",
            "--from",
            &source,
            "--version",
            "vtest-station-predecessor",
            "--root",
            &root_arg,
            "--skip-drain",
        ],
        Duration::from_secs(30),
    )
    .assert_success("install selected predecessor");
    let predecessor = install_root
        .join("versions")
        .join("vtest-station-predecessor")
        .join(format!("telex{}", std::env::consts::EXE_SUFFIX));
    env.set_daemon_executable(&predecessor);

    let mut attach = Command::new(&predecessor);
    env.configure_command(&mut attach, session);
    configure_copilot_home(&mut attach, &copilot_runtime_home(&env));
    attach.args([
        "--json",
        "--address",
        address,
        "attach",
        "--session",
        session,
    ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach before successor upgrade");
    let _seeded = runtime.block_on(seed_station_intent(
        &env,
        session,
        address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));
    assert!(
        wait_until_intent_observed_with_executable(
            &env,
            &predecessor,
            session,
            address,
            Duration::from_secs(30)
        ),
        "the predecessor must observe the recoverable intent before drain"
    );

    let mut upgrade = Command::new(&predecessor);
    env.configure_command(&mut upgrade, session);
    configure_copilot_home(&mut upgrade, &copilot_runtime_home(&env));
    upgrade.env("TELEX_INSTALL_ROOT", &install_root).args([
        "--json",
        "upgrade",
        "--from",
        &source,
        "--version",
        "vtest-station-intent",
        "--root",
        &root_arg,
    ]);
    let upgraded = run_command_with_capture(upgrade, &env.root, Duration::from_secs(60));
    upgraded.assert_success("upgrade with successor reconciliation");
    let successor = install_root
        .join("versions")
        .join("vtest-station-intent")
        .join(format!("telex{}", std::env::consts::EXE_SUFFIX));
    env.set_daemon_executable(&successor);
    let json = upgraded.json("upgrade with successor reconciliation");
    assert_eq!(
        json.pointer("/station_intent_reconcile/attempted")
            .and_then(Value::as_bool),
        Some(true),
        "a recoverable drain must execute the selected successor: {json}"
    );
    let restored = json
        .pointer("/station_intent_reconcile/restored")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let refreshed_no_op = json
        .pointer("/station_intent_reconcile/refreshed_no_op")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    assert!(
        restored + refreshed_no_op >= 1,
        "the successor must reconcile the recoverable binding: {json}"
    );
    assert_eq!(
        json.pointer("/station_intent_reconcile/successor_binary")
            .and_then(Value::as_str),
        json.pointer("/switch/current_binary")
            .and_then(Value::as_str),
        "verification must run the binary selected by the switch"
    );

    let mut status = Command::new(&successor);
    env.configure_command(&mut status, session);
    status.args(["--json", "--address", address, "status"]);
    let status = run_command_with_capture(status, &env.root, Duration::from_secs(10));
    status.assert_success("query restored push through the isolated successor");
    assert_eq!(
        status
            .json("successor station status")
            .get("push_registered")
            .and_then(Value::as_bool),
        Some(true),
        "the selected successor must leave push delivery restored"
    );

    let mut stop = Command::new(&successor);
    env.configure_command(&mut stop, session);
    stop.env("TELEX_INSTALL_ROOT", &install_root)
        .args(["--json", "daemon", "stop", "--drain"]);
    run_command_with_capture(stop, &env.root, Duration::from_secs(20))
        .assert_success("stop the isolated successor daemon");
}

#[test]
fn station_intent_dead_producer_is_not_restored_after_restart() {
    let env = ProcessEnv::new("station-intent-dead");
    let session = "station-intent-dead-session";
    let address = "addr:station-intent-dead";
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let mut attach = env.command_with_session(session);
    configure_copilot_home(&mut attach, &copilot_runtime_home(&env));
    attach.args([
        "--json",
        "--address",
        address,
        "attach",
        "--session",
        session,
    ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach before seeding the station intent");

    let seeded = runtime.block_on(seed_station_intent(
        &env,
        session,
        address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));
    // The producer dies with the daemon, exactly as a closed Copilot session would.
    seeded._producer.kill();

    env.stop_daemon_best_effort();
    assert!(env.wait_until_not_running(Duration::from_secs(5)));

    // Spawn a successor and give it several reconcile ticks.
    spawn_daemon_via_side_station(&env, "station-intent-dead");
    assert!(
        wait_until_intent_observed(&env, session, address, Duration::from_secs(30)),
        "the successor must observe the intent even though it cannot restore it"
    );
    assert!(
        wait_until_push_restored(&env, session, address, Duration::from_secs(12)).is_none(),
        "a dead producer must never be restored: an unprovable producer is not a live one"
    );

    // And the condition is *surfaced*, not silent.
    let status = env.run_with_session(
        session,
        ["--json", "--address", address, "status"],
        Duration::from_secs(8),
    );
    status.assert_success("station status with a dead producer");
    let status = status.json("station status with a dead producer");
    let intents = status
        .get("station_intents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    assert!(
        !intents.is_empty(),
        "the unrestored intent must be visible in status: {status}"
    );
    assert!(
        intents
            .iter()
            .all(|row| row.get("has_member").and_then(Value::as_bool) == Some(false)),
        "an unrestored intent row must report that it has no member"
    );
}

#[test]
fn station_intent_push_helper_refuses_a_stale_daemon_instance_fence() {
    // The epoch fence (decision 8): a helper spawned by a dying daemon must not inject a turn into
    // a session its successor now owns. Exercised directly through the real helper CLI.
    let env = ProcessEnv::new("station-intent-fence");
    let session = "station-intent-fence-session";
    let address = "addr:station-intent-fence";
    env.attach(session, address);

    let descriptor = serde_json::json!({
        "message_id": 1,
        "address": address,
        "kind": "note",
        "attention": "normal",
        "requires_disposition": false,
        "body": "fenced",
    })
    .to_string();

    let mut push = env.command_with_session(session);
    configure_copilot_home(&mut push, &copilot_runtime_home(&env));
    push.args([
        "copilot",
        "push",
        "--session",
        session,
        "--daemon-instance",
        "inst-that-never-owned-anything",
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    let mut child = push.spawn().expect("spawn telex copilot push");
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("push stdin")
            .write_all(descriptor.as_bytes())
            .expect("write descriptor");
    }
    let output = child.wait_with_output().expect("push output");
    assert_eq!(
        output.status.code(),
        Some(3),
        "a stale instance fence must dead-letter (permanent), not retry: stderr={}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("daemon instance changed"),
        "the refusal must name the cause: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

// ---------------------------------------------------------------------------------------------
// Destructive process-boundary evidence for issue #106.
//
// Everything above proves the reconciler's decisions; these prove them against a real process
// death. The producer here is a *separate process* this test owns by handle, so the kill is a
// genuine SIGKILL/TerminateProcess against a pid the test spawned -- never a name-matched kill,
// and never an in-process flag flip that only simulates a dead peer. Each test keeps its own
// isolated `ProcessEnv` root, run dir, and store, so a crash in one can never reach another.
// ---------------------------------------------------------------------------------------------

/// Env var that turns this test binary into the out-of-process producer helper.
const EXTERNAL_PRODUCER_SPEC_ENV: &str = "TELEX_TEST_EXTERNAL_PRODUCER_SPEC";

/// A producer endpoint served by a separate process that this test owns by handle.
///
/// The pid is the child's own, taken from the spawn handle rather than looked up by name, and the
/// start time and executable are the ones the child recorded about itself -- so the identity the
/// intent names is exactly the process the daemon will peer-verify over the transport.
struct ExternalProducer {
    child: std::process::Child,
    pid: u32,
    endpoint_path: String,
    start_time: u64,
    exe_path: PathBuf,
    reaped: bool,
}

impl ExternalProducer {
    /// Kill the producer outright: no shutdown handshake, no socket/pipe cleanup, no chance to
    /// answer one more probe. That is the whole point -- a Copilot session that is killed, panics,
    /// or loses its extension host leaves exactly this behind.
    fn hard_kill(&mut self) {
        terminate_pid(self.pid);
        let _ = self.child.wait();
        self.reaped = true;
    }
}

impl Drop for ExternalProducer {
    fn drop(&mut self) {
        if !self.reaped {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The out-of-process producer itself.
///
/// Under an ordinary `cargo test` run this is a no-op: it becomes a producer only when the parent
/// re-execs this same test binary with `TELEX_TEST_EXTERNAL_PRODUCER_SPEC` pointing at a spec file.
/// Re-exec is what buys a real second process without adding a fixture binary to the workspace.
#[test]
fn station_intent_external_producer_helper() {
    let Some(spec_path) = std::env::var_os(EXTERNAL_PRODUCER_SPEC_ENV) else {
        return;
    };
    let spec: Value = serde_json::from_str(
        &std::fs::read_to_string(&spec_path).expect("read the external producer spec"),
    )
    .expect("the external producer spec is JSON");
    let session = spec["session"]
        .as_str()
        .expect("spec names a session")
        .to_string();
    let secret = spec["secret"]
        .as_str()
        .expect("spec names a secret")
        .to_string();
    let root = PathBuf::from(spec["root"].as_str().expect("spec names a root"));
    let ready = PathBuf::from(spec["ready"].as_str().expect("spec names a readiness path"));

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("external producer runtime");
    runtime.block_on(async move {
        let producer = telex::intent_test_support::FakeProducer::start(
            &root,
            &session,
            &secret,
            telex::intent_test_support::ProducerBehavior::Healthy,
        )
        .await;
        let pid = std::process::id();
        let announcement = serde_json::json!({
            "endpoint_path": producer.endpoint_path(),
            "pid": pid,
            "start_time": telex::session_watch::capture_process_start_time(pid)
                .expect("own start time"),
            "exe_path": telex::platform_fs::process_exe_path(pid).expect("own exe path"),
        });
        // Published by rename so the parent can never read a half-written announcement, which is
        // what lets the parent use file existence as a readiness barrier instead of a sleep.
        let staging = ready.with_extension("staging");
        std::fs::write(&staging, announcement.to_string()).expect("stage the announcement");
        std::fs::rename(&staging, &ready).expect("publish the announcement");
        // Serve until the parent kills this process. There is deliberately no clean exit path.
        loop {
            tokio::time::sleep(Duration::from_secs(3_600)).await;
        }
    });
}

/// Start the out-of-process producer and block until it has announced its endpoint and identity.
fn spawn_external_producer(env: &ProcessEnv, session: &str, secret: &str) -> ExternalProducer {
    let dir = env.root.join("external-producer");
    std::fs::create_dir_all(&dir).expect("create the external producer dir");
    let ready = dir.join(format!("{session}.ready.json"));
    let spec_path = dir.join(format!("{session}.spec.json"));
    let _ = std::fs::remove_file(&ready);
    std::fs::write(
        &spec_path,
        serde_json::json!({
            "session": session,
            "secret": secret,
            "root": dir,
            "ready": ready,
        })
        .to_string(),
    )
    .expect("write the external producer spec");

    let mut cmd = Command::new(std::env::current_exe().expect("this test binary"));
    cmd.args([
        "--exact",
        "station_intent_external_producer_helper",
        "--nocapture",
        "--test-threads=1",
    ])
    .env(EXTERNAL_PRODUCER_SPEC_ENV, &spec_path)
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    let mut child = cmd.spawn().expect("spawn the out-of-process producer");
    let pid = child.id();

    let deadline = Instant::now() + Duration::from_secs(30);
    while !ready.exists() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!(
                "the out-of-process producer never announced itself at {}",
                ready.display()
            );
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            panic!("the out-of-process producer exited before announcing itself");
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let announced: Value = serde_json::from_str(
        &std::fs::read_to_string(&ready).expect("read the producer announcement"),
    )
    .expect("the producer announcement is JSON");
    assert_eq!(
        announced.get("pid").and_then(Value::as_u64),
        Some(pid as u64),
        "the producer must announce the pid this test spawned: {announced}"
    );
    ExternalProducer {
        child,
        pid,
        endpoint_path: announced["endpoint_path"]
            .as_str()
            .expect("announced endpoint")
            .to_string(),
        start_time: announced["start_time"]
            .as_u64()
            .expect("announced start time"),
        exe_path: PathBuf::from(announced["exe_path"].as_str().expect("announced exe path")),
        reaped: false,
    }
}

/// A seeded intent whose producer lives in another process.
struct SeededExternalIntent {
    intent: telex::station_intent::StationIntentV1,
    store: telex::station_intent::IntentStore,
}

/// Seed a `Live` intent that names a real out-of-process producer.
///
/// `live_intent` still builds the record, so the host/boot binding, the credential descriptor
/// rules, and the handler argv stay exactly what attach writes; only the producer *process*
/// identity is replaced. That keeps the difference between this record and an ordinary seeded one
/// visible in one place: the peer the daemon will verify is a process this test can kill.
async fn seed_station_intent_for_external_producer(
    env: &ProcessEnv,
    session: &str,
    address: &str,
    producer: &ExternalProducer,
    secret: &str,
) -> SeededExternalIntent {
    use telex::intent_test_support::{
        live_intent, register_test_handler_kind, write_credential_file, FakeProducer,
        ProducerBehavior,
    };

    register_test_handler_kind();
    let singleton_hash = env
        .cap_json()
        .get("singleton_hash")
        .and_then(Value::as_str)
        .expect("cap file records the singleton hash")
        .to_string();
    let home = copilot_runtime_home(env);
    let root = telex::platform_fs::ensure_producer_root(&copilot_bridge_root(&home))
        .expect("secure the bridge producer root");
    telex::handler_kinds::register_producer_root(
        telex::handler_kinds::COPILOT_BRIDGE_ROOT_ID,
        root.clone(),
    );
    let credential = root.join(format!("{session}.json"));
    write_credential_file(&credential, secret);

    let placeholder = FakeProducer::start(&root, session, secret, ProducerBehavior::Healthy).await;
    let mut intent = live_intent(
        &station_intent_store_key(env),
        session,
        address,
        &singleton_hash,
        &placeholder,
        telex::handler_kinds::COPILOT_BRIDGE_ROOT_ID,
        &credential,
    );
    placeholder.kill();
    intent.producer.endpoint_path = producer.endpoint_path.clone();
    intent.producer.pid = producer.pid;
    intent.producer.start_time = producer.start_time;
    intent.producer.exe_path = producer.exe_path.clone();

    let store = telex::station_intent::IntentStore::open(&env.run_dir, &singleton_hash)
        .expect("open the daemon intent scope");
    store
        .write_atomic(&intent)
        .expect("seed the external-producer station intent");
    SeededExternalIntent { intent, store }
}

/// Drive one reconcile pass through the real admin IPC and return its report.
///
/// A pass on demand is what makes these tests deterministic without a sleep: the assertion is
/// about the pass the test asked for, not about whichever tick happened to land.
fn reconcile_report(env: &ProcessEnv, session: &str, scope: Option<&str>) -> Value {
    let mut cmd = env.command_with_session(session);
    configure_copilot_home(&mut cmd, &copilot_runtime_home(env));
    cmd.args(["--json", "daemon", "reconcile", "--timeout-ms", "20000"]);
    if let Some(scope) = scope {
        cmd.args(["--scope", scope]);
    }
    let out = run_command_with_capture(cmd, &env.root, Duration::from_secs(40));
    out.assert_success("daemon reconcile");
    let json = out.json("daemon reconcile");
    json.get("report")
        .cloned()
        .unwrap_or_else(|| panic!("a successful reconcile carries a report: {json}"))
}

fn report_count(report: &Value, field: &str) -> u64 {
    report
        .get(field)
        .and_then(Value::as_u64)
        .unwrap_or_else(|| panic!("reconcile report is missing {field}: {report}"))
}

fn send_message(env: &ProcessEnv, sender: &str, sender_addr: &str, to: &str, body: &str) -> Value {
    let out = env.run_with_session(
        sender,
        [
            "--json",
            "--address",
            sender_addr,
            "send",
            "--session",
            sender,
            "--from",
            sender_addr,
            "--to",
            to,
            "--body",
            body,
        ],
        Duration::from_secs(8),
    );
    out.assert_success("send");
    out.json("send")
}

fn ack_message(env: &ProcessEnv, session: &str, address: &str, id: i64) -> Value {
    let out = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "ack",
            "--session",
            session,
            "--id",
            &id.to_string(),
        ],
        Duration::from_secs(8),
    );
    out.assert_success("ack");
    out.json("ack")
}

fn station_status(env: &ProcessEnv, session: &str, address: &str) -> Value {
    let out = env.run_with_session(
        session,
        ["--json", "--address", address, "status"],
        Duration::from_secs(8),
    );
    out.assert_success("station status");
    out.json("station status")
}

fn intent_rows(status: &Value) -> Vec<Value> {
    status
        .get("station_intents")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default()
}

/// Poll status until the daemon has recorded a failure against the binding, and return its code.
///
/// This is the readiness barrier for "the daemon has now tried and failed", which a single
/// on-demand pass cannot guarantee: a successor's own startup scan may already have attempted the
/// binding and put it inside its retry window, so the next pass legitimately skips it.
fn wait_until_intent_failure(
    env: &ProcessEnv,
    session: &str,
    address: &str,
    timeout: Duration,
) -> Option<String> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = station_status(env, session, address);
        if let Some(code) = intent_rows(&status)
            .iter()
            .find_map(|row| row.get("failure_code").and_then(Value::as_str))
        {
            return Some(code.to_string());
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn station_intent_a_hard_killed_producer_process_loses_no_message_and_no_unacked_delivery() {
    // The destructive case the whole reconciler exists for: the producer *process* dies without
    // warning while the daemon is not even running to watch it happen. Nothing about the message
    // fabric may soften -- an accepted message stays accepted, a delivered-but-unacked message
    // stays redeliverable, and a station whose push path cannot be proved is refused rather than
    // silently downgraded to pull.
    let env = ProcessEnv::new("station-intent-crash");
    let session = "station-intent-crash-session";
    let address = "addr:station-intent-crash";
    let sender = "station-intent-crash-sender";
    let sender_addr = "addr:station-intent-crash-sender";
    let before_body = "accepted and delivered before the producer crash";
    let after_body = "accepted while the producer was dead";
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let mut attach = env.command_with_session(session);
    configure_copilot_home(&mut attach, &copilot_runtime_home(&env));
    attach.args([
        "--json",
        "--address",
        address,
        "attach",
        "--session",
        session,
        "--description",
        "station intent crash evidence",
    ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach the station under test");
    env.attach(sender, sender_addr);

    // Accepted, delivered to a real pull waiter, and deliberately never acked.
    send_message(&env, sender, sender_addr, address, before_body);
    let delivered = wait_for_message(&env, session, address, before_body);
    let before_id = message_id(&delivered);

    // A real producer process, and an intent that names *that* process.
    let secret = "c".repeat(64);
    let mut producer = spawn_external_producer(&env, session, &secret);
    let seeded = runtime.block_on(seed_station_intent_for_external_producer(
        &env, session, address, &producer, &secret,
    ));
    assert!(
        wait_until_intent_observed(&env, session, address, Duration::from_secs(30)),
        "the running daemon must observe the seeded intent before the drain"
    );

    let mut stop = env.command_with_session(session);
    configure_copilot_home(&mut stop, &copilot_runtime_home(&env));
    stop.args(["--json", "daemon", "stop", "--drain"]);
    let stop = run_command_with_capture(stop, &env.root, Duration::from_secs(20));
    stop.assert_success("daemon stop --drain before the successor");
    assert_eq!(
        stop.json("daemon stop --drain")
            .pointer("/station_intents/recoverable")
            .and_then(Value::as_u64),
        Some(1),
        "the drain report must name the recoverable intent a successor is expected to restore"
    );
    assert!(env.wait_until_not_running(Duration::from_secs(5)));

    // The successor proves the producer over the real transport, across the process boundary.
    spawn_daemon_via_side_station(&env, "station-intent-crash-live");
    assert!(
        wait_until_push_restored(&env, session, address, Duration::from_secs(45)).is_some(),
        "a live out-of-process producer must be verified and restored by the successor"
    );

    // Quiesce the daemon first so the crash is observed by a *startup scan*, with no in-flight
    // push attempt racing it -- the shape a machine that loses a Copilot session then restarts
    // telex actually produces.
    env.stop_daemon_best_effort();
    assert!(env.wait_until_not_running(Duration::from_secs(5)));
    producer.hard_kill();

    spawn_daemon_via_side_station(&env, "station-intent-crash-dead");
    // The successor's own startup scan already attempts the binding, so the on-demand pass may
    // legitimately find the record inside its retry window. What may never happen -- on that pass
    // or any other -- is a restore against a process that no longer exists.
    let report = reconcile_report(&env, session, Some(&station_intent_store_key(&env)));
    assert_eq!(
        report.get("ran").and_then(Value::as_bool),
        Some(true),
        "the pass under test must actually have run: {report}"
    );
    assert_eq!(
        report_count(&report, "restored"),
        0,
        "a killed producer must never be restored: an unprovable producer is not a live one: {report}"
    );
    let failure = wait_until_intent_failure(&env, session, address, Duration::from_secs(30))
        .expect("the crashed producer must be recorded as a failure against the intent");
    assert_text_contains_any(
        &failure,
        &[
            "producer_unreachable",
            "producer_connect_timeout",
            "producer_identity_mismatch",
            "probe_io_failed",
            "probe_timeout",
        ],
        "the failure must name the unreachable producer rather than a generic error",
    );

    // A message accepted while the producer is dead is still accepted and still durable.
    let accepted = send_message(&env, sender, sender_addr, address, after_body);
    assert_eq!(
        accepted.get("occupied").and_then(Value::as_bool),
        Some(false),
        "a station whose producer died is not occupied: {accepted}"
    );

    let status = station_status(&env, session, address);
    assert_ne!(
        status.get("push_registered").and_then(Value::as_bool),
        Some(true),
        "push must never be reported as registered against a dead producer: {status}"
    );
    let rows = intent_rows(&status);
    assert!(
        !rows.is_empty(),
        "the unrestored intent must stay visible in status: {status}"
    );
    assert!(
        rows.iter()
            .all(|row| row.get("has_member").and_then(Value::as_bool) == Some(false)),
        "an unrestored intent row must report that it has no member: {status}"
    );

    // Fail closed: a pull-only attach must not silently inherit a station provisioned for push.
    let refused = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "attach",
            "--session",
            session,
        ],
        Duration::from_secs(10),
    );
    refused.assert_failure("pull attach over an unrecoverable push intent");
    assert_text_contains_any(
        &format!("{} {}", refused.stdout, refused.stderr),
        &["copilot detach", "copilot resume"],
        "the refusal must name the documented recovery path",
    );

    // The documented recovery path, then every message the crash spanned, exactly once each.
    let detached = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "copilot",
            "detach",
            "--session",
            session,
        ],
        Duration::from_secs(10),
    );
    detached.assert_success("copilot detach after the producer crash");

    env.attach(session, address);
    let redelivered = wait_for_message(&env, session, address, before_body);
    assert_eq!(
        message_id(&redelivered),
        before_id,
        "the delivered-but-unacked message must be the same message, redelivered: {redelivered}"
    );
    assert_eq!(
        ack_message(&env, session, address, before_id)
            .get("delivery_outcome")
            .and_then(Value::as_str),
        Some("marked")
    );
    let after = wait_for_message(&env, session, address, after_body);
    let after_id = message_id(&after);
    assert_ne!(after_id, before_id);
    assert_eq!(
        ack_message(&env, session, address, after_id)
            .get("delivery_outcome")
            .and_then(Value::as_str),
        Some("marked")
    );
    let drained = env.run_with_session(
        session,
        [
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "250",
            "--hang-ms",
            "1000",
        ],
        Duration::from_secs(5),
    );
    assert_eq!(
        drained.code,
        Some(2),
        "both messages were consumed exactly once; nothing may redeliver: stdout={} stderr={}",
        drained.stdout,
        drained.stderr
    );

    // The manifest itself survived the crash and the withdrawal: recovery never deletes evidence.
    assert!(
        seeded.store.load(&seeded.intent.id()).is_ok(),
        "the durable manifest must survive a producer crash and an operator detach"
    );
}

#[test]
fn station_intent_a_busy_station_defers_the_successor_handoff_until_the_waiter_is_gone() {
    // Pull-waiter precedence under a real process boundary: while a live `telex wait` process owns
    // the station, the handoff must *wait* (a deferred outcome on a fixed cadence) rather than
    // fail, back off, or force the conflict -- and it must complete on its own once the waiter is
    // gone, with no manual resume. The waiter is killed outright rather than asked to stop, so the
    // successor recovers from a crashed holder, not a cooperative one.
    let env = ProcessEnv::new("station-intent-busy");
    let session = "station-intent-busy-session";
    let address = "addr:station-intent-busy";
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let mut attach = env.command_with_session(session);
    configure_copilot_home(&mut attach, &copilot_runtime_home(&env));
    attach.args([
        "--json",
        "--address",
        address,
        "attach",
        "--session",
        session,
        "--description",
        "station intent busy handoff",
    ]);
    run_command_with_capture(attach, &env.root, Duration::from_secs(10))
        .assert_success("attach the station under test");

    let seeded = runtime.block_on(seed_station_intent(
        &env,
        session,
        address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));

    // A real blocking waiter, with `wait.pid` as the readiness barrier and the daemon's own
    // `live_waiters` projection as the second: the pass under test must run while the station is
    // demonstrably busy, and neither check is a sleep.
    let out_dir = env.root.join("busy-wait");
    let mut wait_cmd = env.command_with_session(session);
    wait_cmd
        .args([
            "--json",
            "--address",
            address,
            "wait",
            "--session",
            session,
            "--timeout-ms",
            "60000",
            "--out-dir",
            out_dir.to_str().expect("out dir is utf8"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let waiter = wait_cmd.spawn().expect("spawn the busy waiter");
    wait_until_path_exists(&out_dir.join("wait.pid"), Duration::from_secs(10));
    let waiter_pid: u32 = std::fs::read_to_string(out_dir.join("wait.pid"))
        .expect("wait.pid written")
        .trim()
        .parse()
        .expect("wait.pid parses");
    wait_until_daemon_lists_waiter(&env, waiter_pid, Duration::from_secs(10));

    let busy = reconcile_report(&env, session, Some(&station_intent_store_key(&env)));
    assert_eq!(
        report_count(&busy, "deferred_pull_waiter"),
        1,
        "a live pull waiter must defer the handoff: {busy}"
    );
    assert_eq!(
        report_count(&busy, "restored"),
        0,
        "a deferred handoff must not arm push behind a live waiter: {busy}"
    );
    assert_eq!(
        report_count(&busy, "failed"),
        0,
        "a busy station is a waiting outcome, never a failure that earns a backoff ladder: {busy}"
    );

    let busy_status = station_status(&env, session, address);
    assert_eq!(
        busy_status.get("push_registered").and_then(Value::as_bool),
        Some(false),
        "push must not be armed while the station is busy with a pull waiter: {busy_status}"
    );
    assert!(
        intent_rows(&busy_status)
            .iter()
            .any(|row| row.get("state").and_then(Value::as_str) == Some("deferred_pull_waiter")),
        "status must surface the deferred handoff by name: {busy_status}"
    );

    // The busy holder dies without cleaning up.
    terminate_pid(waiter_pid);
    let (_, waiter_timed_out) = wait_status_with_timeout(waiter, Duration::from_secs(10));
    assert!(!waiter_timed_out, "the killed waiter must be reaped");

    // No manual resume anywhere: the handoff completes on the daemon's own cadence.
    assert!(
        wait_until_push_restored(&env, session, address, Duration::from_secs(45)).is_some(),
        "the deferred handoff must complete once the station is free"
    );
    let restored_status = station_status(&env, session, address);
    assert_eq!(
        restored_status
            .get("live_intent_missing_member")
            .and_then(Value::as_bool),
        Some(false),
        "a completed handoff must not leave a live intent without a member: {restored_status}"
    );
    assert_ne!(
        seeded
            .store
            .load(&seeded.intent.id())
            .expect("the manifest survives a deferred handoff")
            .state,
        telex::daemon_ipc::IntentRecoveryState::Revoked,
        "deferring a handoff must never consume the durable record"
    );
}

#[test]
fn station_intent_a_partial_multi_store_drain_reports_each_store_and_restores_only_the_provable_one(
) {
    // One daemon, two SQLite stores, one intent each: the recoverable one and one whose producer
    // has died. The drain report must describe *both* -- a partial hand-off is the normal case, and
    // reporting only the good half is what would let an operator upgrade into a silently dead
    // station. The successor must then restore exactly the provable one and leave the other's
    // durable record intact for the operator.
    let env = ProcessEnv::new("station-intent-multi");
    let live_session = "station-intent-multi-live-session";
    let live_address = "addr:station-intent-multi-live";
    let dead_session = "station-intent-multi-dead-session";
    let dead_address = "addr:station-intent-multi-dead";
    let second_db = env.root.join("db-second.sqlite");
    let second_store_key = format!("sqlite:{}", second_db.display());
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("test runtime");

    let mut first = env.command_with_session(live_session);
    configure_copilot_home(&mut first, &copilot_runtime_home(&env));
    first.args([
        "--json",
        "--address",
        live_address,
        "attach",
        "--session",
        live_session,
    ]);
    run_command_with_capture(first, &env.root, Duration::from_secs(10))
        .assert_success("attach the station in the first store");

    // The same daemon, a second store: only `TELEX_DB` differs, so the daemon opens a second
    // backend under one intent scope.
    let mut second = env.command_with_session(dead_session);
    configure_copilot_home(&mut second, &copilot_runtime_home(&env));
    second.env("TELEX_DB", &second_db).args([
        "--json",
        "--address",
        dead_address,
        "attach",
        "--session",
        dead_session,
    ]);
    run_command_with_capture(second, &env.root, Duration::from_secs(10))
        .assert_success("attach the station in the second store");

    let live = runtime.block_on(seed_station_intent(
        &env,
        live_session,
        live_address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));
    let dead = runtime.block_on(seed_station_intent_in_store(
        &env,
        &second_store_key,
        dead_session,
        dead_address,
        telex::intent_test_support::ProducerBehavior::Healthy,
    ));
    // The second store's producer dies, exactly as a closed session would leave it.
    dead._producer.kill();

    // One pass over the whole scope, so both stores are attempted and the split is observed rather
    // than assumed.
    let pass = reconcile_report(&env, live_session, None);
    assert_eq!(
        report_count(&pass, "restored"),
        1,
        "exactly the provable store may be restored: {pass}"
    );
    assert_eq!(
        report_count(&pass, "failed"),
        1,
        "the store whose producer died must be attempted and recorded as failed: {pass}"
    );

    // A scoped pass must stay inside its own store: the dead binding is not re-attempted here.
    let scoped = reconcile_report(&env, live_session, Some(&station_intent_store_key(&env)));
    assert_eq!(
        report_count(&scoped, "failed"),
        0,
        "a pass scoped to the healthy store must not touch the other store: {scoped}"
    );

    let mut stop = env.command_with_session(live_session);
    configure_copilot_home(&mut stop, &copilot_runtime_home(&env));
    stop.args(["--json", "daemon", "stop", "--drain"]);
    let stop = run_command_with_capture(stop, &env.root, Duration::from_secs(15));
    stop.assert_success("daemon stop --drain across two stores");
    let drained = stop.json("daemon stop --drain across two stores");
    assert_eq!(
        drained
            .pointer("/station_intents/recoverable")
            .and_then(Value::as_u64),
        Some(1),
        "the drain report must name the store a successor can restore: {drained}"
    );
    assert_eq!(
        drained
            .pointer("/station_intents/degraded")
            .and_then(Value::as_u64),
        Some(1),
        "and must name the store it cannot, rather than reporting only the good half: {drained}"
    );
    assert_eq!(
        drained
            .pointer("/station_intents/observed_count")
            .and_then(Value::as_u64),
        Some(2),
        "both stores' intents are in one scope and both must be counted: {drained}"
    );
    assert!(env.wait_until_not_running(Duration::from_secs(5)));

    spawn_daemon_via_side_station(&env, "station-intent-multi");
    assert!(
        wait_until_push_restored(&env, live_session, live_address, Duration::from_secs(45))
            .is_some(),
        "the successor must restore the store it can prove"
    );

    // The second store is queried through the same daemon by pointing the client at that store.
    let dead_status = {
        let mut cmd = env.command_with_session(dead_session);
        cmd.env("TELEX_DB", &second_db)
            .args(["--json", "--address", dead_address, "status"]);
        let out = run_command_with_capture(cmd, &env.root, Duration::from_secs(10));
        out.assert_success("second-store station status");
        out.json("second-store station status")
    };
    assert_ne!(
        dead_status.get("push_registered").and_then(Value::as_bool),
        Some(true),
        "a store whose producer died must not come back armed: {dead_status}"
    );
    assert!(
        intent_rows(&dead_status)
            .iter()
            .all(|row| row.get("has_member").and_then(Value::as_bool) == Some(false)),
        "the unrestored store's intent must report no member: {dead_status}"
    );
    assert!(
        dead.store.load(&dead.intent.id()).is_ok(),
        "a partial drain must leave the unrestored store's manifest intact for the operator"
    );
    assert!(
        live.store.load(&live.intent.id()).is_ok(),
        "and must leave the restored store's manifest intact too"
    );
}
