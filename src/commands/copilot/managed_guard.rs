//! Volatile readiness, not authority to start a guard. The owner-private
//! locator is useless without both the exact live guard and its kernel event.
use super::{
    capture_producer_peer, read_bridge_registry, DaemonPin, MemberStatus, StationIntentV1,
};
use crate::platform_fs as fs;
use crate::session_watch::capture_process_start_time;
use crate::station_intent::{IntentId, STATION_INTENT_MAX_BYTES};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::PathBuf;
use windows_sys::Win32::Foundation::{GetLastError, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{
    CreateEventW, OpenEventW, ResetEvent, WaitForSingleObject, SYNCHRONIZATION_SYNCHRONIZE,
};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Locator {
    guard: (u32, u64),
    host: (u32, u64),
    scope: String,
    nonce: [u8; 16],
}

fn identity(pid: u32) -> Result<(u32, u64)> {
    Ok((
        pid,
        capture_process_start_time(pid).context("guard process identity unavailable")?,
    ))
}

fn locator_path(id: &IntentId) -> Result<PathBuf> {
    // DaemonPaths::current and IntentStore::open can create or repair directories.
    let home = std::fs::canonicalize(crate::config::telex_home()?)?;
    let run = fs::open_owner_private_dir(&crate::daemon::resolved_runtime_dir()?)?;
    let scope = fs::sha256_hex(&serde_json::to_vec(&home)?);
    Ok(run.join(format!("guard-v3-{}-{id}.ready", &scope[..16])))
}

impl Locator {
    fn event_name(&self, intent: &StationIntentV1, instance: &str, epoch: i64) -> Result<Vec<u16>> {
        ensure!(
            intent.is_armed()
                && intent.state == crate::daemon_ipc::IntentRecoveryState::Live
                && intent.singleton_hash == self.scope
                && identity(self.host.0)? == self.host,
            "guard host or authorization changed"
        );
        let registry =
            read_bridge_registry(&intent.session_id)?.context("guard bridge not registered")?;
        let producer = &intent.producer;
        ensure!(
            registry.lifecycle_pid == Some(self.host.0)
                && registry.pid == Some(producer.pid)
                && registry.protocol == Some(producer.protocol.max)
                && capture_producer_peer(producer.pid)?
                    == (producer.start_time, producer.exe_path.clone()),
            "guard bridge changed"
        );
        // Bind only authorization, not mutable reconciliation evidence or CC watermarks.
        let input = serde_json::to_vec(&(
            self,
            instance,
            epoch,
            &intent.store_key,
            &intent.session_id,
            &intent.address,
            intent.created_at_ms,
            intent.generation,
            &intent.armed,
            &intent.handler,
            producer,
            &intent.daemon_compat,
            &intent.delivery_mode,
            registry.secret.context("bridge credential missing")?,
        ))?;
        Ok(
            format!("Global\\TelexGuard-v3-{}\0", fs::sha256_hex(&input))
                .encode_utf16()
                .collect(),
        )
    }
}

pub(super) struct Ready {
    path: PathBuf,
    event: OwnedHandle,
}

impl Ready {
    pub(super) fn publish(
        pin: &DaemonPin,
        member: &MemberStatus,
        intent: &StationIntentV1,
        host: u32,
    ) -> Result<Self> {
        ensure!(
            pin.instance() == member.owner_instance_id
                && member.store_key == intent.store_key
                && member.session_id == intent.session_id
                && member.address == intent.address,
            "guard member changed"
        );
        let path = locator_path(&intent.id())?;
        let mut nonce = [0; 16];
        getrandom::getrandom(&mut nonce)
            .map_err(|e| anyhow::anyhow!("guard witness nonce: {e}"))?;
        let locator = Locator {
            guard: identity(std::process::id())?,
            host: identity(host)?,
            scope: intent.singleton_hash.clone(),
            nonce,
        };
        let name = locator.event_name(intent, pin.instance(), member.lease_epoch)?;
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
        fs::write_owner_only_file_atomic(&path, &serde_json::to_vec(&locator)?)?;
        Ok(Self { path, event })
    }
}

impl Drop for Ready {
    fn drop(&mut self) {
        // A verifier may still hold a reference to this event. Revoke it
        // before deleting its locator or releasing the binding's watch lock.
        if unsafe { ResetEvent(self.event.as_raw_handle() as _) } == 0 {
            eprintln!(
                "Cannot reset guard readiness: {}",
                std::io::Error::last_os_error()
            );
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
    let id = IntentId::derive(store_key, session, address);
    let path = locator_path(&id)?;
    let locator: Locator = serde_json::from_slice(&fs::read_owner_only_file(&path, 1024)?)?;
    ensure!(
        locator.scope.len() == 12 && locator.scope.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid guard scope"
    );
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
    let name = locator.event_name(&intent, instance, lease_epoch)?;
    // SAFETY: open only an existing manual-reset event with wait-only access.
    let raw = unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, 0, name.as_ptr()) };
    if raw == 0 {
        return Err(std::io::Error::last_os_error()).context("no matching live managed guard");
    }
    let event = unsafe { OwnedHandle::from_raw_handle(raw as _) };
    ensure!(
        identity(locator.guard.0)? == locator.guard
            && unsafe { WaitForSingleObject(event.as_raw_handle() as _, 0) } == WAIT_OBJECT_0,
        "managed guard exited or suspended"
    );
    Ok(())
}
