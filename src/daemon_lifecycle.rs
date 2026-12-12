//! Windows daemon self-reports, not readiness or process-exit authority.

use super::{push_recent_error_to_queue, DaemonPaths, RecentErrorStatus};
use crate::{model::now_ms, platform_fs};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};

const HISTORY_LIMIT: usize = 64 * 1024;
const QUEUE_LIMIT: usize = 8;
const ERROR_KIND: &str = "LifecycleHistory";
const DIRECTORY: &str = "telex-daemon-lifecycle";

/// Query the daemon itself, not the client launching or inspecting it. Windows exposes
/// the immediate job; a negative limit flag cannot rule out a containing ancestor job.
pub(super) fn host_contained() -> Option<bool> {
    use windows_sys::Win32::System::JobObjects::{
        IsProcessInJob, JobObjectExtendedLimitInformation, QueryInformationJobObject,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut in_job = 0;
    // Both output buffers are initialized and live for the duration of their calls.
    unsafe {
        if IsProcessInJob(GetCurrentProcess(), 0, &mut in_job) == 0 {
            return None;
        }
        if in_job == 0 {
            return Some(false);
        }
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
        if QueryInformationJobObject(
            0,
            JobObjectExtendedLimitInformation,
            &mut info as *mut _ as *mut std::ffi::c_void,
            std::mem::size_of_val(&info) as u32,
            std::ptr::null_mut(),
        ) == 0
        {
            return None;
        }
        (info.BasicLimitInformation.LimitFlags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE != 0)
            .then_some(true)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Observation {
    EndpointPublished,
    AuthenticatedDrainRequested,
    ExitIntent,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    at_ms: i64,
    singleton_hash: String,
    instance_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_pid: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    server_start_time: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_id: Option<String>,
    observation: Observation,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    daemon_host_contained: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous_without_recorded_exit: Option<PreviousInstance>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviousInstance {
    instance_id: String,
    last_observation_ms: i64,
}

pub(super) struct History {
    events: mpsc::SyncSender<(i64, Observation)>,
    dropped: Arc<AtomicBool>,
}

impl History {
    pub(super) fn start(
        paths: &DaemonPaths,
        instance_id: &str,
        server_pid: Option<u32>,
        server_start_time: Option<u64>,
        errors: Arc<Mutex<VecDeque<RecentErrorStatus>>>,
    ) -> io::Result<Self> {
        let run_dir = paths.run_dir.clone();
        let singleton_hash = paths.singleton_hash.clone();
        let instance_id = instance_id.to_owned();
        let (events, receiver) = mpsc::sync_channel(QUEUE_LIMIT);
        let dropped = Arc::new(AtomicBool::new(false));
        let worker_dropped = dropped.clone();
        // A detached OS thread, not a Tokio blocking task that could outlive runtime shutdown.
        drop(
            std::thread::Builder::new()
                .name("telex-lifecycle-history".into())
                .spawn(move || {
                    let result = HistoryFiles::open(&run_dir, &singleton_hash).and_then(|files| {
                        let identity = Record {
                            at_ms: 0,
                            singleton_hash,
                            instance_id,
                            server_pid,
                            server_start_time,
                            build_id: (env!("TELEX_SOURCE_REVISION") != "unknown")
                                .then(|| env!("TELEX_SOURCE_REVISION").to_owned()),
                            observation: Observation::EndpointPublished,
                            daemon_host_contained: host_contained(),
                            previous_without_recorded_exit: None,
                        };
                        files.run(identity, receiver, || {
                            if worker_dropped.swap(false, Ordering::Relaxed) {
                                push_recent_error_to_queue(
                                    &errors,
                                    ERROR_KIND,
                                    "diagnostic queue full",
                                    &[],
                                );
                            }
                        })
                    });
                    if let Err(reason) = result {
                        push_recent_error_to_queue(&errors, ERROR_KIND, reason, &[]);
                    }
                })?,
        );
        Ok(Self { events, dropped })
    }

    pub(super) fn record(&self, observation: Observation) {
        // Disconnection follows worker shutdown; neither a dropped event nor a stopped
        // writer changes the daemon's readiness, acknowledgment, or exit.
        if let Err(mpsc::TrySendError::Full(_)) = self.events.try_send((now_ms(), observation)) {
            self.dropped.store(true, Ordering::Relaxed);
        }
    }
}

struct HistoryFiles {
    singleton_hash: String,
    lock: PathBuf,
    history: PathBuf,
    stage: PathBuf,
}

type WriteResult<T> = Result<T, &'static str>;

impl HistoryFiles {
    fn open(run_dir: &Path, singleton_hash: &str) -> WriteResult<Self> {
        let parent = run_dir.parent().ok_or("no separate diagnostic directory")?;
        // Windows ACL repair on the run directory can wait on child-file oplocks.
        // Keep diagnostic files outside that directory, including with a custom run root.
        let dir = platform_fs::open_or_create_owner_private_dir(&parent.join(DIRECTORY))
            .map_err(|_| "private diagnostic directory unavailable")?;
        if dir
            .file_name()
            .zip(run_dir.file_name())
            .is_some_and(|(diagnostics, run)| diagnostics.eq_ignore_ascii_case(run))
        {
            return Err("diagnostic directory would overlap the daemon run directory");
        }
        Ok(Self::in_dir(&dir, singleton_hash))
    }

    fn in_dir(dir: &Path, singleton_hash: &str) -> Self {
        let stem = format!("daemon-{singleton_hash}.lifecycle");
        Self {
            singleton_hash: singleton_hash.to_owned(),
            lock: dir.join(format!("{stem}.lock")),
            history: dir.join(format!("{stem}.ndjson")),
            stage: dir.join(format!("{stem}.stage")),
        }
    }

    fn run(
        &self,
        mut record: Record,
        receiver: mpsc::Receiver<(i64, Observation)>,
        report_dropped: impl Fn(),
    ) -> WriteResult<()> {
        let _lock = platform_fs::try_acquire_owner_private_advisory_lock(&self.lock)
            .map_err(|_| "diagnostic lock unavailable")?;
        for (at_ms, observation) in receiver {
            report_dropped();
            record.at_ms = at_ms;
            record.observation = observation;
            self.append(&record)?;
        }
        Ok(())
    }

    fn append(&self, record: &Record) -> WriteResult<()> {
        match std::fs::symlink_metadata(&self.stage) {
            Ok(_) => return Err("diagnostic stage already exists; left unchanged"),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(_) => return Err("diagnostic stage presence unverifiable"),
        }

        let bytes = match std::fs::symlink_metadata(&self.history) {
            Ok(_) => {
                let bytes = platform_fs::read_owner_only_file(&self.history, HISTORY_LIMIT as u64)
                    .map_err(|_| "diagnostic history unreadable or unsafe; left unchanged")?;
                if !bytes.ends_with(b"\n") {
                    return Err("diagnostic history incomplete; left unchanged");
                }
                bytes
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(_) => return Err("diagnostic history presence unverifiable"),
        };

        let mut previous = None;
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            let old = serde_json::from_slice::<Record>(line)
                .map_err(|_| "diagnostic history malformed; left unchanged")?;
            if old.singleton_hash != self.singleton_hash
                || !valid_instance(&old.instance_id)
                || old.at_ms < 0
                || old
                    .previous_without_recorded_exit
                    .as_ref()
                    .is_some_and(|p| !valid_instance(&p.instance_id) || p.last_observation_ms < 0)
                || old.server_pid == Some(0)
                || old.server_start_time == Some(0)
                || old
                    .build_id
                    .as_deref()
                    .is_some_and(|id| !valid_build_id(id))
            {
                return Err("diagnostic history attribution invalid; left unchanged");
            }
            previous = Some(old);
        }
        let mut record = record.clone();
        if matches!(record.observation, Observation::EndpointPublished) {
            record.previous_without_recorded_exit = previous
                .filter(|old| {
                    old.instance_id != record.instance_id
                        && !matches!(old.observation, Observation::ExitIntent)
                })
                .map(|old| PreviousInstance {
                    instance_id: old.instance_id,
                    last_observation_ms: old.at_ms,
                });
        }
        let mut next = serde_json::to_vec(&record).map_err(|_| "diagnostic record invalid")?;
        next.push(b'\n');
        if next.len() > HISTORY_LIMIT {
            return Err("diagnostic record too large");
        }
        let mut evict = 0;
        for line in bytes.split_inclusive(|&byte| byte == b'\n') {
            if bytes.len() - evict + next.len() <= HISTORY_LIMIT {
                break;
            }
            evict += line.len();
        }

        let mut replacement = bytes;
        replacement.drain(..evict);
        replacement.extend(next);
        platform_fs::write_owner_only_file_exact(&self.stage, &replacement)
            .map_err(|_| "diagnostic stage write failed; preserved any evidence")?;
        // One same-directory replacement attempt. Never delete either path on failure.
        std::fs::rename(&self.stage, &self.history)
            .map_err(|_| "diagnostic replacement failed; left history and stage in place")
    }
}

fn valid_instance(instance_id: &str) -> bool {
    instance_id
        .strip_prefix("inst-")
        .is_some_and(|suffix| suffix.len() == 64 && is_lower_hex(suffix))
}

fn valid_build_id(build_id: &str) -> bool {
    matches!(build_id.len(), 40 | 64) && is_lower_hex(build_id)
}

fn is_lower_hex(value: &str) -> bool {
    value
        .bytes()
        .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::random_token;
    use std::fs::{self, OpenOptions};
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    struct Scratch(PathBuf);

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture() -> (Scratch, HistoryFiles, Record) {
        let path = std::env::temp_dir().join(random_token("telex-history-test").unwrap());
        fs::create_dir(&path).unwrap();
        let cleanup = Scratch(path.clone());
        let dir = platform_fs::ensure_owner_private_dir(&path).unwrap();
        let files = HistoryFiles::in_dir(&dir, "000000000001");
        let record = Record {
            at_ms: 1,
            singleton_hash: files.singleton_hash.clone(),
            instance_id: random_token("inst").unwrap(),
            server_pid: Some(53),
            server_start_time: Some(123_456_789),
            build_id: Some("a".repeat(40)),
            observation: Observation::EndpointPublished,
            daemon_host_contained: None,
            previous_without_recorded_exit: None,
        };
        (cleanup, files, record)
    }

    #[test]
    fn lifecycle_history_retains_whole_rows_within_the_byte_bound() {
        let (_scratch, files, mut record) = fixture();
        let mut line = serde_json::to_vec(&record).unwrap();
        line.push(b'\n');
        let count = HISTORY_LIMIT / line.len();
        let original = line.repeat(count);
        platform_fs::write_owner_only_file_exact(&files.history, &original).unwrap();
        record.at_ms = 2;
        files.append(&record).unwrap();
        let written =
            platform_fs::read_owner_only_file(&files.history, HISTORY_LIMIT as u64).unwrap();
        let mut expected = original[line.len()..].to_vec();
        expected.extend(serde_json::to_vec(&record).unwrap());
        expected.push(b'\n');
        assert_eq!(written, expected);
        assert!(!files.stage.exists());
    }

    #[test]
    fn lifecycle_history_leaves_invalid_or_oversized_history_unchanged() {
        for bytes in [
            b"partial".to_vec(),
            b"{\"observation\":\"exited\"}\n".to_vec(),
            vec![b'\n'; HISTORY_LIMIT + 1],
        ] {
            let (_scratch, files, record) = fixture();
            platform_fs::write_owner_only_file_exact(&files.history, &bytes).unwrap();
            assert!(files.append(&record).is_err());
            assert_eq!(fs::read(&files.history).unwrap(), bytes);
            assert!(!files.stage.exists());
        }
    }

    #[test]
    fn lifecycle_history_rejects_an_invalid_prior_build_identifier() {
        let (_scratch, files, mut record) = fixture();
        record.build_id = Some("custom-build-label".to_owned());
        let mut bytes = serde_json::to_vec(&record).unwrap();
        bytes.push(b'\n');
        platform_fs::write_owner_only_file_exact(&files.history, &bytes).unwrap();
        record.build_id = None;
        assert_eq!(
            files.append(&record),
            Err("diagnostic history attribution invalid; left unchanged")
        );
        assert_eq!(fs::read(&files.history).unwrap(), bytes);
        assert!(!files.stage.exists());
    }

    #[test]
    fn lifecycle_history_refuses_existing_directory_without_repairing_it() {
        let (scratch, _, _) = fixture();
        let run = scratch.0.join("run");
        let dir = scratch.0.join(DIRECTORY);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("unrelated"), b"keep").unwrap();
        for _ in 0..2 {
            assert_eq!(
                HistoryFiles::open(&run, "000000000001").err(),
                Some("private diagnostic directory unavailable")
            );
        }
        assert_eq!(fs::read(dir.join("unrelated")).unwrap(), b"keep");
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn lifecycle_history_preserves_prior_history_and_stage_on_replace_failure() {
        let (_scratch, files, mut record) = fixture();
        files.append(&record).unwrap();
        let previous = fs::read(&files.history).unwrap();
        let held = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&files.history)
            .unwrap();
        record.at_ms = 2;
        assert_eq!(
            files.append(&record),
            Err("diagnostic replacement failed; left history and stage in place")
        );
        drop(held);
        let stage = fs::read(&files.stage).unwrap();
        assert!(stage.starts_with(&previous));
        assert!(stage.len() > previous.len());
        record.at_ms = 3;
        assert_eq!(
            files.append(&record),
            Err("diagnostic stage already exists; left unchanged")
        );
        assert_eq!(fs::read(&files.history).unwrap(), previous);
        assert_eq!(fs::read(&files.stage).unwrap(), stage);
    }
}
