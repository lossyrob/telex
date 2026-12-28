//! Volatile readiness, not authority to start a guard. The owner-private
//! locator is useless without both the exact live guard and its kernel event.
use super::{
    capture_producer_peer, read_bridge_registry, DaemonPin, MemberStatus, StationIntentV1,
};
use crate::daemon::managed::succession::{
    guard_paths, verify_guard_operation, verify_guard_supervisor,
};
use crate::daemon::DaemonPaths;
use crate::platform_fs as fs;
use crate::session_watch::capture_process_start_time;
use crate::station_intent::{IntentId, STATION_INTENT_MAX_BYTES};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, ResetEvent, SetEvent, WaitForSingleObject,
    SYNCHRONIZATION_SYNCHRONIZE,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    guard: (u32, u64),
    host: (u32, u64),
    supervisor: (u32, u64),
    scope: String,
    nonce: [u8; 16],
}

fn identity(pid: u32) -> Result<(u32, u64)> {
    Ok((
        pid,
        capture_process_start_time(pid).context("guard process identity unavailable")?,
    ))
}

fn locator_path(paths: &DaemonPaths, id: &IntentId) -> PathBuf {
    paths
        .run_dir
        .join(format!("guard-v3-{}-{id}.ready", paths.singleton_hash))
}

impl Locator {
    fn fingerprint(&self, intent: &StationIntentV1, instance: &str, epoch: i64) -> Result<String> {
        ensure!(
            intent.is_armed()
                && intent.state == crate::daemon_ipc::IntentRecoveryState::Live
                && intent.singleton_hash == self.scope
                && identity(self.host.0)? == self.host,
            "guard host or authorization changed"
        );
        verify_guard_supervisor(self.supervisor)?;
        // Bind only authorization, not mutable reconciliation evidence or CC watermarks.
        let input = serde_json::to_vec(&(
            self.guard,
            self.host,
            self.supervisor,
            &self.scope,
            instance,
            epoch,
            &intent.store_key,
            &intent.session_id,
            &intent.address,
            intent.created_at_ms,
            intent.generation,
            &intent.armed,
            &intent.handler,
            &intent.producer,
            &intent.daemon_compat,
            &intent.delivery_mode,
        ))?;
        Ok(fs::sha256_hex(&input))
    }

    fn event_key(&self, fingerprint: &str, credential: &str) -> Result<String> {
        Ok(fs::sha256_hex(&serde_json::to_vec(&(
            self.nonce,
            fingerprint,
            credential,
        ))?))
    }
}

fn event_name(key: &str, operation: Option<&str>) -> Vec<u16> {
    let phase = operation.map_or_else(|| "ready".to_string(), |op| fs::sha256_hex(op.as_bytes()));
    format!("Global\\TelexGuard-v3-{key}-{phase}\0")
        .encode_utf16()
        .collect()
}

pub(super) struct Witness {
    path: PathBuf,
    key: String,
    ready: Signal,
    suspended: Option<Signal>,
}

impl Witness {
    pub(super) fn publish(
        pin: &DaemonPin,
        member: &MemberStatus,
        intent: &StationIntentV1,
        host: u32,
        credential: &str,
    ) -> Result<Option<Self>> {
        ensure!(
            pin.instance() == member.owner_instance_id
                && member.store_key == intent.store_key
                && member.session_id == intent.session_id
                && member.address == intent.address,
            "guard member changed"
        );
        let path = locator_path(&guard_paths()?, &intent.id());
        let mut nonce = [0; 16];
        getrandom::getrandom(&mut nonce)
            .map_err(|e| anyhow::anyhow!("guard witness nonce: {e}"))?;
        let locator = Locator {
            guard: identity(std::process::id())?,
            host: identity(host)?,
            supervisor: pin.guard_supervisor(),
            scope: intent.singleton_hash.clone(),
            nonce,
        };
        let fingerprint = locator.fingerprint(intent, pin.instance(), member.lease_epoch)?;
        let key = locator.event_key(&fingerprint, credential)?;
        let bytes = serde_json::to_vec(&locator)?;
        let event = match Signal::create(&key, None) {
            Ok(event) => event,
            Err(error) => {
                eprintln!("Cannot publish guard readiness event: {error}");
                return Ok(None);
            }
        };
        if let Err(error) = observe(&key, None) {
            eprintln!("Cannot inspect guard readiness event: {error}");
            return Ok(None);
        }
        if let Err(error) = fs::write_owner_only_file_atomic(&path, &bytes) {
            eprintln!("Cannot publish private guard locator: {error}");
            return Ok(None);
        }
        Ok(Some(Self {
            path,
            key,
            ready: event,
            suspended: None,
        }))
    }

    pub(super) fn unconfirmed(&self) -> Result<()> {
        // A delayed verifier may retain the event. Reset it rather than
        // close and recreate the name while another handle is outstanding.
        self.ready.reset()?;
        #[cfg(all(debug_assertions, feature = "sqlite"))]
        eprintln!("Guard witness: Ready reset after unanswered poll");
        Ok(())
    }

    pub(super) fn confirm(&self) -> Result<()> {
        ensure!(self.suspended.is_none(), "guard still suspended");
        if unsafe { SetEvent(self.ready.0.as_raw_handle() as _) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    pub(super) fn suspend(&mut self, operation: &str) -> Result<()> {
        // Publish before revoking Ready. Final checks look for Ready first
        // and then this exact operation, so there is no gap between signals.
        self.suspended = Some(Signal::create(&self.key, Some(operation))?);
        self.ready.reset()
    }
}

struct Signal(OwnedHandle);

impl Signal {
    fn reset(&self) -> Result<()> {
        if unsafe { ResetEvent(self.0.as_raw_handle() as _) } == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(())
    }

    fn create(key: &str, operation: Option<&str>) -> Result<Self> {
        let name = event_name(key, operation);
        // SAFETY: NUL-terminated name, non-inheritable handle, default token DACL.
        // The Global namespace spans the user's interactive and task logons.
        let raw = unsafe { CreateEventW(std::ptr::null(), 1, 1, name.as_ptr()) };
        if raw == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        // SAFETY: CreateEventW returned a new owned handle, even on collision.
        let existing = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        let event = unsafe { OwnedHandle::from_raw_handle(raw as _) };
        ensure!(!existing, "guard event already exists");
        Ok(Self(event))
    }
}

impl Drop for Signal {
    fn drop(&mut self) {
        if let Err(error) = self.reset() {
            eprintln!("Cannot reset guard signal: {error}");
        }
    }
}

impl Drop for Witness {
    fn drop(&mut self) {
        self.suspended = None;
        if let Err(error) = self.ready.reset() {
            eprintln!("Cannot revoke guard readiness: {error}");
        }
        if let Err(error) = std::fs::remove_file(&self.path) {
            eprintln!("Cannot remove guard readiness locator: {error}");
        }
    }
}

/// Caller independently checks daemon admission, member and durable lease.
/// Never take controller or intent locks, mint boot identity, or connect.
pub(crate) fn verify_managed_guard(
    instance: &str,
    store_key: &str,
    session: &str,
    address: &str,
    lease_epoch: i64,
) -> Result<()> {
    capture_managed_guard(instance, store_key, session, address, lease_epoch).map(drop)
}

pub(crate) fn capture_managed_guard(
    instance: &str,
    store_key: &str,
    session: &str,
    address: &str,
    lease_epoch: i64,
) -> Result<String> {
    check(instance, store_key, session, address, lease_epoch, None)
}

#[allow(dead_code)] // The separately gated drain consumer lands next.
pub(crate) fn verify_guard_continuity(
    instance: &str,
    store_key: &str,
    session: &str,
    address: &str,
    lease_epoch: i64,
    operation: &str,
) -> Result<String> {
    check(
        instance,
        store_key,
        session,
        address,
        lease_epoch,
        Some(operation),
    )
}

fn check(
    instance: &str,
    store_key: &str,
    session: &str,
    address: &str,
    lease_epoch: i64,
    operation: Option<&str>,
) -> Result<String> {
    let id = IntentId::derive(store_key, session, address);
    let paths = guard_paths()?;
    let path = locator_path(&paths, &id);
    let locator: Locator = serde_json::from_slice(&fs::read_owner_only_file(&path, 1024)?)?;
    ensure!(locator.scope == paths.singleton_hash, "invalid guard scope");
    let root = fs::open_owner_private_dir(&path.with_file_name("intents").join(&locator.scope))?;
    let intent: StationIntentV1 = serde_json::from_slice(&fs::read_owner_only_file(
        &root.join(id.file_name()),
        STATION_INTENT_MAX_BYTES,
    )?)?;
    intent.validate()?;
    ensure!(
        intent.store_key == store_key && intent.session_id == session && intent.address == address,
        "different guard binding"
    );
    let cap: crate::daemon::CapFile =
        serde_json::from_slice(&fs::read_owner_only_file(&paths.cap_path, 4096)?)?;
    let pid = cap.server_pid.context("missing daemon process")?;
    ensure!(
        cap.singleton_hash == locator.scope
            && cap.instance_id == instance
            && Some(identity(pid)?.1) == cap.server_start_time,
        "guard daemon changed"
    );
    let registry = read_bridge_registry(session)?.context("guard bridge not registered")?;
    let producer = &intent.producer;
    ensure!(
        registry.lifecycle_pid == Some(locator.host.0)
            && registry.pid == Some(producer.pid)
            && registry.protocol == Some(producer.protocol.max)
            && capture_producer_peer(producer.pid)?
                == (producer.start_time, producer.exe_path.clone()),
        "guard bridge changed"
    );
    let credential = fs::sha256_hex(
        registry
            .secret
            .context("bridge credential missing")?
            .as_bytes(),
    );
    let fingerprint = locator.fingerprint(&intent, instance, lease_epoch)?;
    let key = locator.event_key(&fingerprint, &credential)?;
    if let Some(operation) = operation {
        verify_guard_operation(&paths, instance, operation)?;
    }
    ensure!(
        identity(locator.guard.0)? == locator.guard,
        "managed guard process changed"
    );
    let ready = observe(&key, None)?;
    if ready != Observation::Signalled {
        let suspended = operation.map(|op| observe(&key, Some(op))).transpose()?;
        if suspended != Some(Observation::Signalled) {
            #[cfg(all(debug_assertions, feature = "sqlite"))]
            anyhow::bail!(
                "no matching live managed guard: ready={ready:?}, suspension={suspended:?}"
            );
            #[cfg(not(all(debug_assertions, feature = "sqlite")))]
            anyhow::bail!("no matching live managed guard");
        }
    }
    ensure!(
        identity(locator.guard.0)? == locator.guard,
        "managed guard exited during verification"
    );
    Ok(fingerprint)
}

#[derive(Debug, PartialEq, Eq)]
enum Observation {
    Absent,
    Reset,
    Signalled,
}

fn observe(key: &str, operation: Option<&str>) -> Result<Observation> {
    let name = event_name(key, operation);
    // SAFETY: open only an existing manual-reset event with wait-only access.
    let raw = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if raw == 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(Observation::Absent);
        }
        return Err(error).context("cannot open guard event for observation");
    }
    let event = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    match unsafe { WaitForSingleObject(event.as_raw_handle() as _, 0) } {
        WAIT_OBJECT_0 => Ok(Observation::Signalled),
        windows_sys::Win32::Foundation::WAIT_TIMEOUT => Ok(Observation::Reset),
        _ => Err(std::io::Error::last_os_error().into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retained_reader_tracks_retry_and_cannot_keep_a_retired_witness_ready() {
        let key = format!("retained-reader-{}", std::process::id());
        let path = std::env::temp_dir().join(format!("{key}.ready"));
        fs::write_owner_only_file_exact(&path, b"fixture").unwrap();
        let mut witness = Witness {
            ready: Signal::create(&key, None).unwrap(),
            suspended: None,
            path,
            key: key.clone(),
        };
        let name = event_name(&key, None);
        let raw = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
        assert_ne!(raw, 0);
        let reader = unsafe { OwnedHandle::from_raw_handle(raw as _) };
        let ready =
            || unsafe { WaitForSingleObject(reader.as_raw_handle() as _, 0) == WAIT_OBJECT_0 };
        assert!(ready());
        witness.unconfirmed().unwrap();
        assert!(!ready());
        witness.confirm().unwrap();
        assert!(ready());
        witness.suspend("planned").unwrap();
        assert!(!ready());
        assert!(witness.confirm().is_err());
        assert_eq!(
            observe(&key, Some("planned")).unwrap(),
            Observation::Signalled
        );
        drop(witness);
        assert!(!ready());
        assert_eq!(observe(&key, Some("planned")).unwrap(), Observation::Absent);
    }
}
