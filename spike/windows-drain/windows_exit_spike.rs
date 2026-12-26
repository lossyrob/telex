// Standalone Windows/NTFS experiment; no Telex installation or credentials.
#![cfg(windows)]

use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Path, PathBuf};
use std::process::{self, Child, Command, Stdio};
use std::ptr;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

type Handle = *mut c_void;
const WAIT_MS: u32 = 10_000;
const CLEANUP_MS: u32 = 3_000;
const ERROR_IO_PENDING: i32 = 997;
const ERROR_IO_INCOMPLETE: i32 = 996;
const ERROR_OPERATION_ABORTED: i32 = 995;
const ERROR_NOT_FOUND: i32 = 1168;

#[repr(C)]
#[derive(Default)]
struct Overlapped {
    internal: usize,
    internal_high: usize,
    offset: u32,
    offset_high: u32,
    event: Handle,
}

#[repr(C)]
#[derive(Default)]
struct BasicLimits {
    process_time: i64,
    job_time: i64,
    flags: u32,
    min_working_set: usize,
    max_working_set: usize,
    active_processes: u32,
    affinity: usize,
    priority: u32,
    scheduling: u32,
}

#[repr(C)]
#[derive(Default)]
struct ExtendedLimits {
    basic: BasicLimits,
    io_counters: [u64; 6],
    process_memory: usize,
    job_memory: usize,
    peak_process_memory: usize,
    peak_job_memory: usize,
}

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(attr: Handle, manual: i32, initial: i32, name: *const u16) -> Handle;
    fn WaitForSingleObject(handle: Handle, ms: u32) -> u32;
    fn DeviceIoControl(
        file: Handle,
        code: u32,
        input: Handle,
        n_in: u32,
        output: Handle,
        n_out: u32,
        bytes: *mut u32,
        overlapped: *mut Overlapped,
    ) -> i32;
    fn GetOverlappedResult(file: Handle, ov: *mut Overlapped, bytes: *mut u32, wait: i32) -> i32;
    fn CancelIoEx(file: Handle, ov: *mut Overlapped) -> i32;
    fn CreateJobObjectW(attr: Handle, name: *const u16) -> Handle;
    fn SetInformationJobObject(job: Handle, class: i32, info: *const c_void, size: u32) -> i32;
    fn AssignProcessToJobObject(job: Handle, process: Handle) -> i32;
}

fn require(condition: bool, message: &str) -> io::Result<()> {
    if condition {
        Ok(())
    } else {
        Err(io::Error::other(message))
    }
}

fn signaled(handle: Handle, ms: u32) -> io::Result<bool> {
    match unsafe { WaitForSingleObject(handle, ms) } {
        0 => Ok(true),
        258 => Ok(false),
        u32::MAX => Err(io::Error::last_os_error()),
        result => Err(io::Error::other(format!(
            "unexpected wait result: {result}"
        ))),
    }
}

fn wait(handle: Handle, ms: u32, message: &str) -> io::Result<()> {
    if signaled(handle, ms)? {
        Ok(())
    } else {
        Err(io::Error::new(io::ErrorKind::TimedOut, message))
    }
}

fn owned(raw: Handle) -> io::Result<OwnedHandle> {
    if raw.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { OwnedHandle::from_raw_handle(raw) })
    }
}

fn cleanup_or_abort(result: io::Result<()>) {
    if let Err(error) = result {
        eprintln!("fixture cleanup failed: {error}; aborting without freeing pending I/O");
        // Do not unwind through storage the kernel may still reference. Process
        // teardown closes the fixture job, which contains only our own child.
        process::abort();
    }
}

struct Oplock {
    file: File,
    event: OwnedHandle,
    ov: Box<Overlapped>,
    pending: bool,
}

impl Oplock {
    fn request(path: &Path) -> io::Result<Self> {
        let event = owned(unsafe { CreateEventW(ptr::null_mut(), 1, 0, ptr::null()) })?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(0x4000_0000) // FILE_FLAG_OVERLAPPED
            .open(path)?;
        let mut lock = Self {
            ov: Box::new(Overlapped {
                event: event.as_raw_handle(),
                ..Default::default()
            }),
            file,
            event,
            pending: false,
        };
        let ok = unsafe {
            DeviceIoControl(
                lock.file.as_raw_handle(),
                0x90000, // FSCTL_REQUEST_OPLOCK_LEVEL_1
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                0,
                ptr::null_mut(),
                &mut *lock.ov,
            )
        };
        let error = io::Error::last_os_error();
        lock.pending = ok == 0 && error.raw_os_error() == Some(ERROR_IO_PENDING);
        require(
            lock.pending,
            &format!("oplock not granted: returned {ok}, {error}"),
        )?;
        Ok(lock)
    }

    fn observe_break(&mut self, ms: u32) -> io::Result<()> {
        wait(
            self.event.as_raw_handle(),
            ms,
            "kernel oplock break timed out",
        )?;
        self.complete()
    }

    fn complete(&mut self) -> io::Result<()> {
        let mut bytes = 0;
        let ok =
            unsafe { GetOverlappedResult(self.file.as_raw_handle(), &mut *self.ov, &mut bytes, 0) };
        if ok != 0 {
            self.pending = false;
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_IO_INCOMPLETE) {
            self.pending = false;
        }
        Err(error)
    }

    fn cancel(&mut self) -> io::Result<()> {
        if !self.pending {
            return Ok(());
        }
        let ok = unsafe { CancelIoEx(self.file.as_raw_handle(), &mut *self.ov) };
        let cancel_error = (ok == 0).then(io::Error::last_os_error);
        wait(
            self.event.as_raw_handle(),
            CLEANUP_MS,
            "oplock cancellation timed out",
        )?;
        // CancelIoEx is only a request. Keep the file, event, and boxed
        // OVERLAPPED alive until GetOverlappedResult confirms completion.
        match self.complete() {
            Ok(()) => {}
            Err(error) if error.raw_os_error() == Some(ERROR_OPERATION_ABORTED) => {}
            Err(error) => return Err(error),
        }
        if let Some(error) = cancel_error {
            if error.raw_os_error() != Some(ERROR_NOT_FOUND) {
                return Err(error);
            }
        }
        Ok(())
    }
}

impl Drop for Oplock {
    fn drop(&mut self) {
        cleanup_or_abort(self.cancel());
    }
}

struct FixtureChild {
    child: Child,
    _job: OwnedHandle,
}

impl FixtureChild {
    fn spawn(dir: &Path, kind: &str, ignore_exit: bool) -> io::Result<Self> {
        let job = owned(unsafe { CreateJobObjectW(ptr::null_mut(), ptr::null()) })?;
        let limits = ExtendedLimits {
            basic: BasicLimits {
                flags: 0x2000, // JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
                ..Default::default()
            },
            ..Default::default()
        };
        if unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                9, // JobObjectExtendedLimitInformation
                &limits as *const _ as *const c_void,
                std::mem::size_of::<ExtendedLimits>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let child = Command::new(std::env::current_exe()?)
            .arg("child")
            .arg(dir)
            .arg(kind)
            .arg(if ignore_exit { "ignore-exit" } else { "exit" })
            .stdin(Stdio::piped())
            .spawn()?;
        let fixture = Self { child, _job: job };
        // The child waits on stdin before starting any filesystem operation.
        if unsafe {
            AssignProcessToJobObject(fixture._job.as_raw_handle(), fixture.child.as_raw_handle())
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(fixture)
    }

    fn send(&mut self, byte: u8) -> io::Result<()> {
        self.child
            .stdin
            .as_mut()
            .ok_or_else(|| io::Error::other("fixture stdin missing"))?
            .write_all(&[byte])
    }

    fn cleanup(&mut self) -> io::Result<()> {
        if self.child.try_wait()?.is_none() {
            if let Err(error) = self.child.kill() {
                if self.child.try_wait()?.is_none() {
                    return Err(error);
                }
            }
            wait(
                self.child.as_raw_handle(),
                CLEANUP_MS,
                "fixture child termination timed out",
            )?;
        }
        require(
            self.child.try_wait()?.is_some(),
            "fixture child was not reaped",
        )?;
        drop(self.child.stdin.take());
        Ok(())
    }
}

impl Drop for FixtureChild {
    fn drop(&mut self) {
        cleanup_or_abort(self.cleanup());
    }
}

struct FixtureDir(PathBuf);

impl FixtureDir {
    fn create(path: PathBuf) -> io::Result<Self> {
        fs::create_dir(&path)?;
        Ok(Self(path))
    }

    fn cleanup(&self) -> io::Result<()> {
        // Only fixed filenames created by this fixture, never recursive removal.
        for name in ["history", "stage", "completed"] {
            let path = self.0.join(name);
            if path.try_exists()? {
                fs::remove_file(path)?;
            }
        }
        fs::remove_dir(&self.0)
    }
}

impl Drop for FixtureDir {
    fn drop(&mut self) {
        cleanup_or_abort(self.cleanup());
    }
}

fn action(dir: &Path, kind: &str) -> io::Result<()> {
    if kind == "open-write" {
        OpenOptions::new()
            .append(true)
            .open(dir.join("history"))?
            .write_all(b"new\n")?;
    } else {
        fs::rename(dir.join("stage"), dir.join("history"))?;
    }
    fs::write(dir.join("completed"), b"completed")
}

fn child(dir: &Path, kind: String, ignore_exit: bool) -> io::Result<()> {
    let mut byte = [0];
    io::stdin().read_exact(&mut byte)?;
    require(byte == *b"s", "unexpected fixture start command")?;
    let dir = dir.to_owned();
    thread::spawn(move || {
        if let Err(error) = action(&dir, &kind) {
            eprintln!("fixture diagnostics worker failed: {error}");
            process::exit(3);
        }
    });
    io::stdin().read_exact(&mut byte)?;
    require(byte == *b"x", "unexpected fixture exit command")?;
    if ignore_exit {
        thread::sleep(Duration::from_secs(60));
    }
    process::exit(42);
}

fn wait_file(path: &Path) -> io::Result<()> {
    let start = Instant::now();
    while !path.try_exists()? {
        if start.elapsed() >= Duration::from_secs(5) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "fixture I/O completion timed out",
            ));
        }
        thread::sleep(Duration::from_millis(2));
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq)]
enum Fault {
    None,
    NoBreak,
    AfterBreak,
    IgnoreExit,
}

fn trial(path: PathBuf, kind: &str, mode: &str, fault: Fault) -> io::Result<u128> {
    let dir = FixtureDir::create(path)?;
    for (name, data) in [("history", b"old\n"), ("stage", b"new\n")] {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dir.0.join(name))?
            .write_all(data)?;
    }
    // Declaration order makes every return/unwind release the oplock before
    // terminating/reaping the child, then remove the fixture directory.
    let mut proc = FixtureChild::spawn(&dir.0, kind, fault == Fault::IgnoreExit)?;
    let target = if kind == "open-write" {
        "history"
    } else {
        "stage"
    };
    let mut held = if mode == "baseline" {
        None
    } else {
        Some(Oplock::request(&dir.0.join(target))?)
    };
    if fault == Fault::NoBreak {
        return held.as_mut().unwrap().observe_break(100).map(|()| 0);
    }
    proc.send(b's')?;
    let done = dir.0.join("completed");
    if let Some(lock) = held.as_mut() {
        lock.observe_break(WAIT_MS)?;
        thread::sleep(Duration::from_millis(200));
        require(
            !done.try_exists()? && proc.child.try_wait()?.is_none(),
            "fixture writer was not live and blocked",
        )?;
        if fault == Fault::AfterBreak {
            return Err(io::Error::other("injected failure after oplock break"));
        }
        if mode == "release-control" {
            drop(held.take());
        }
    }
    if mode != "held-at-exit" {
        wait_file(&done)?;
        let expected: &[u8] = if kind == "open-write" {
            b"old\nnew\n"
        } else {
            b"new\n"
        };
        require(
            fs::read(dir.0.join("history"))? == expected,
            "fixture content mismatch",
        )?;
    }
    let start = Instant::now();
    proc.send(b'x')?;
    wait(
        proc.child.as_raw_handle(),
        if fault == Fault::IgnoreExit {
            250
        } else {
            WAIT_MS
        },
        "fixture child exit timed out",
    )?;
    let micros = start.elapsed().as_micros();
    let unfinished = !done.try_exists()?;
    // A forced termination must never count as a successful measured exit.
    let status = proc
        .child
        .try_wait()?
        .ok_or_else(|| io::Error::other("exit not observed"))?;
    require(
        status.code() == Some(42),
        "fixture child did not exit with code 42",
    )?;
    require(
        unfinished == (mode == "held-at-exit"),
        "fixture exit/I/O mismatch",
    )?;
    drop(held.take());
    Ok(micros)
}

fn run(self_test: bool) -> io::Result<()> {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    let root = FixtureDir::create(
        std::env::temp_dir().join(format!("telex-windows-drain-{}-{stamp}", process::id())),
    )?;
    if self_test {
        for (name, fault, expected_kind, expected_message) in [
            (
                "no-break",
                Fault::NoBreak,
                io::ErrorKind::TimedOut,
                "kernel oplock break timed out",
            ),
            (
                "after-break",
                Fault::AfterBreak,
                io::ErrorKind::Other,
                "injected failure after oplock break",
            ),
            (
                "exit-timeout",
                Fault::IgnoreExit,
                io::ErrorKind::TimedOut,
                "fixture child exit timed out",
            ),
        ] {
            let path = root.0.join(name);
            match trial(path.clone(), "open-write", "held-at-exit", fault) {
                Err(error)
                    if error.kind() == expected_kind && error.to_string() == expected_message => {}
                Err(error) => {
                    return Err(io::Error::other(format!(
                        "{name}: unexpected failure: {error}"
                    )))
                }
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "{name}: expected failure did not occur"
                    )))
                }
            }
            require(!path.try_exists()?, "failure fixture was not removed")?;
            println!(
                "failure-path {name} expected_error=true child_reaped=true fixture_removed=true"
            );
        }
        println!("self-test passed=3");
        return Ok(());
    }
    for kind in ["open-write", "replace"] {
        for (mode, count) in [
            ("baseline", 3),
            ("release-control", 3),
            ("held-at-exit", 12),
        ] {
            let mut times = Vec::new();
            for i in 0..count {
                let path = root.0.join(format!("{kind}-{mode}-{i}"));
                let micros = trial(path, kind, mode, Fault::None)?;
                println!(
                    "kind={kind} mode={mode} signaled=true us={micros} io_unfinished={}",
                    mode == "held-at-exit",
                );
                times.push(micros);
            }
            times.sort_unstable();
            println!(
                "summary {kind} {mode} n={count} min_us={} median_us={} max_us={}",
                times[0],
                times[times.len() / 2],
                times.last().unwrap(),
            );
        }
    }
    println!("passed held=24 controls=12");
    Ok(())
}

fn main() -> io::Result<()> {
    let args: Vec<_> = std::env::args_os().collect();
    if args.len() == 5 && args[1] == "child" {
        let kind = args[3]
            .to_str()
            .ok_or_else(|| io::Error::other("invalid fixture operation"))?;
        require(
            ["open-write", "replace"].contains(&kind),
            "invalid fixture operation",
        )?;
        require(
            args[4] == "exit" || args[4] == "ignore-exit",
            "invalid fixture exit mode",
        )?;
        return child(
            Path::new(&args[2]),
            kind.to_owned(),
            args[4] == "ignore-exit",
        );
    }
    require(
        args.len() == 1 || (args.len() == 2 && args[1] == "--self-test"),
        "usage: windows_exit_spike [--self-test]",
    )?;
    run(args.len() == 2)
}
