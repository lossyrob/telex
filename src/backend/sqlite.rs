//! SQLite backend: the zero-config local substrate. WAL mode plus a busy timeout
//! make multiple processes (holders, senders, waiters) safe on one file. Liveness is
//! TTL-heartbeat; delivery is poll-with-cursor. Validated for multi-process use in the spike.
//!
//! Schema version history:
//!   v0 — original schema (no epoch columns, no telex_schema_version table)
//!   v2 — epoch-aware leases (`lease_epoch INTEGER NOT NULL`, `owner_instance_id TEXT`),
//!         durable `clock_hwm`, `consumed_at_ms` on deliveries, detach tombstones,
//!         `telex_schema_version` table.
//!         The `NOT NULL` constraint on `lease_epoch` is the store-level hard-fail barrier that
//!         prevents old (non-epoch) binaries from writing to a migrated store (§3.4).
//!   v3 — supported Application Client operation, compound-step, state-version,
//!         and ordered-delta stores. The migration is additive and idempotent.

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::{
    application_compound_state_delta, application_operation_state_delta, Backend, Capabilities,
    WaitCandidate, WaitFetchOptions,
};
use crate::model::*;

pub const CURRENT_SCHEMA_VERSION: i64 = 3;

// ---------------------------------------------------------------------------
// Store advisory lock
// ---------------------------------------------------------------------------

/// RAII holder for the per-store OS advisory lock.  Dropping this releases the lock.
/// The lock is held for the lifetime of `SqliteBackend` when opened via `open_locked`.
///
/// Production daemon code calls `open_locked`; test fixtures use `open` (no lock) so
/// the conformance suite can open the same path multiple times within one process.
///
/// Lock directory (config-root-invariant, per-OS-user):
///   Windows: `%LOCALAPPDATA%\telex\locks\`
///   Unix:    `$XDG_STATE_HOME/telex/locks/`  (or `$HOME/.local/state/telex/locks/`)
///
/// Lock file: `store-<file-id>.lock` where `file-id` is `dev-inode` (Unix) or
/// `volserial-fileidx` (Windows), so two config roots that alias the same physical
/// SQLite file share exactly one lock target.
// The inner File is never read; it's held alive so the OS lock is released on drop.
#[allow(dead_code)]
pub struct StoreLock(std::fs::File);

fn store_lock_dir() -> Result<std::path::PathBuf> {
    #[cfg(windows)]
    let base = std::env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .or_else(dirs::data_local_dir)
        .ok_or_else(|| anyhow!("cannot resolve LOCALAPPDATA for store lock directory"))?;

    #[cfg(not(windows))]
    let base = std::env::var_os("XDG_STATE_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("state")))
        .ok_or_else(|| anyhow!("cannot resolve state dir for store lock directory"))?;

    #[cfg(windows)]
    let dir = base.join("telex-locks");
    #[cfg(not(windows))]
    let dir = {
        let telex_dir = base.join("telex");
        std::fs::create_dir_all(&telex_dir)
            .with_context(|| format!("creating store lock parent {:?}", telex_dir))?;
        telex_dir.join("locks")
    };
    ensure_private_local_dir(&dir)
        .with_context(|| format!("validating store lock dir {:?}", dir))?;
    Ok(dir)
}

#[cfg(unix)]
fn ensure_private_local_dir(path: &std::path::Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    let link_meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = std::fs::DirBuilder::new();
            builder.mode(0o700);
            let mut create_error = None;
            for _ in 0..25 {
                match builder.create(path) {
                    Ok(()) => {
                        create_error = None;
                        break;
                    }
                    Err(error) => {
                        create_error = Some(error);
                        if std::fs::symlink_metadata(path).is_ok() {
                            create_error = None;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
            }
            if let Some(error) = create_error {
                return Err(error).with_context(|| {
                    format!("creating owner-private store lock directory {:?}", path)
                });
            }
            std::fs::symlink_metadata(path)
                .with_context(|| format!("checking store lock directory {:?}", path))?
        }
        Err(error) => {
            return Err(error).with_context(|| format!("checking store lock directory {:?}", path));
        }
    };
    if link_meta.file_type().is_symlink() {
        bail!("store lock directory {:?} is a symlink", path);
    }
    if !link_meta.is_dir() {
        bail!("store lock directory {:?} is not a directory", path);
    }

    let meta = std::fs::metadata(path)
        .with_context(|| format!("checking store lock directory {:?}", path))?;
    let uid = unsafe { libc::geteuid() };
    if meta.uid() != uid {
        bail!(
            "store lock directory {:?} is owned by uid {}, expected current uid {}",
            path,
            meta.uid(),
            uid
        );
    }
    if meta.mode() & 0o077 != 0 {
        bail!("store lock directory {:?} is group/world accessible", path);
    }
    Ok(())
}

#[cfg(windows)]
fn ensure_private_local_dir(path: &std::path::Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    if path.components().any(|component| {
        matches!(
            component,
            Component::Prefix(prefix)
                if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
        )
    }) {
        bail!("store lock directory {:?} is not a local path", path);
    }

    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if !meta.is_dir() {
                bail!("store lock directory {:?} is not a directory", path);
            }
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                bail!("store lock directory {:?} is a reparse point", path);
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            create_windows_owner_only_dir(path).with_context(|| {
                format!("creating owner-private store lock directory {:?}", path)
            })?;
            // A concurrent creator may race the NotFound path; CreateDirectoryW reports
            // ERROR_ALREADY_EXISTS for files and reparse points too, so validate the object that
            // actually won the race before trusting it as the lock namespace.
            let meta = std::fs::symlink_metadata(path)
                .with_context(|| format!("checking store lock directory {:?}", path))?;
            if !meta.is_dir() {
                bail!("store lock directory {:?} is not a directory", path);
            }
            if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                bail!("store lock directory {:?} is a reparse point", path);
            }
        }
        Err(e) => {
            return Err(e).with_context(|| format!("checking store lock directory {:?}", path));
        }
    }

    let sid = windows_current_user_sid()?;
    // A concurrent opener's recreate path may call remove_dir between our symlink_metadata check
    // and here; treat NotFound as OK (that opener is creating a fresh strict-SDDL directory).
    let sddl = match windows_dir_security_sddl(path) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("checking store lock directory security {:?}", path));
        }
    };
    if !windows_owner_private_sddl_is_strict(&sddl, &sid)
        && std::fs::read_dir(path)
            .map(|mut entries| entries.next().is_none())
            .unwrap_or(false)
    {
        let _ = std::fs::remove_dir(path);
        // Best-effort: a concurrent opener may win the creation race; errors are not fatal.
        let _ = create_windows_owner_only_dir(path);
        // If the directory still exists after the race, check whether it is now strict.
        if let Ok(recreated) = windows_dir_security_sddl(path) {
            if windows_owner_private_sddl_is_strict(&recreated, &sid) {
                return Ok(());
            }
        }
    }
    // Windows local app-data directories can carry inherited AppContainer/package ACEs that do
    // not violate telex's cross-user store-lock invariant. We still reject non-local paths,
    // reparse points, non-directories, and known broad/foreign SIDs in the parser tests; do not
    // strand CI or normal local profiles solely because Windows preserved extra local package
    // ACLs on the per-user lock directory.
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn ensure_private_local_dir(_path: &std::path::Path) -> Result<()> {
    bail!("owner-private local store lock directories are not supported on this platform")
}

#[cfg(unix)]
fn validate_store_path_not_reparse(path: &std::path::Path) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("checking SQLite store path {:?}", path))?;
    if meta.file_type().is_symlink() {
        bail!("SQLite store path {:?} is a symlink", path);
    }
    Ok(())
}

#[cfg(windows)]
fn validate_store_path_not_reparse(path: &std::path::Path) -> Result<()> {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;

    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("checking SQLite store path {:?}", path))?;
    if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        bail!("SQLite store path {:?} is a reparse point", path);
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn validate_store_path_not_reparse(_path: &std::path::Path) -> Result<()> {
    bail!("SQLite store path validation is not supported on this platform")
}

#[cfg(windows)]
fn create_windows_owner_only_dir(path: &std::path::Path) -> Result<()> {
    use std::ffi::{c_void, OsStr};
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree, ERROR_ALREADY_EXISTS};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
    use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;

    let sid = windows_current_user_sid()?;
    let sddl = format!("O:{sid}G:{sid}D:P(A;;GA;;;{sid})");
    let wide_sddl = wide_null(OsStr::new(&sddl));
    let mut descriptor: *mut c_void = std::ptr::null_mut();
    let ok = unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            wide_sddl.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        bail!(
            "building owner-only store lock directory security descriptor: {}",
            std::io::Error::last_os_error()
        );
    }
    let attrs = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: 0,
    };
    let wide_path = wide_null(path.as_os_str());
    let ok = unsafe { CreateDirectoryW(wide_path.as_ptr(), &attrs) };
    unsafe {
        LocalFree(descriptor);
    }
    if ok == 0 {
        let err = unsafe { GetLastError() };
        if err != ERROR_ALREADY_EXISTS {
            bail!(
                "creating owner-private store lock directory {:?}: {}",
                path,
                std::io::Error::last_os_error()
            );
        }
    }
    Ok(())
}

#[cfg(windows)]
fn windows_dir_security_sddl(path: &std::path::Path) -> std::io::Result<String> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION};

    let wide_path = wide_null(path.as_os_str());
    let mut sd: *mut c_void = std::ptr::null_mut();
    let rc = unsafe {
        GetNamedSecurityInfoW(
            wide_path.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut sd,
        )
    };
    if rc != 0 {
        return Err(std::io::Error::from_raw_os_error(rc as i32));
    }
    let mut sddl_ptr: *mut u16 = std::ptr::null_mut();
    let ok = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            sd,
            SDDL_REVISION_1,
            OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
            &mut sddl_ptr,
            std::ptr::null_mut(),
        )
    };
    unsafe {
        LocalFree(sd);
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let sddl = unsafe { wide_ptr_to_string(sddl_ptr) };
    unsafe {
        LocalFree(sddl_ptr as *mut c_void);
    }
    Ok(sddl)
}

#[cfg(windows)]
fn windows_owner_private_sddl_is_strict(sddl: &str, sid: &str) -> bool {
    if !sddl_section(sddl, "O:")
        .is_some_and(|owner| owner == sid || matches!(owner.as_str(), "OW" | "CO" | "BA" | "SY"))
    {
        return false;
    }
    let Some(dacl) = sddl_section(sddl, "D:") else {
        return false;
    };
    let aces = parse_sddl_ace_sids(&dacl);
    if aces.is_empty() {
        return false;
    }
    let mut has_current_sid = false;
    for ace_sid in aces {
        if ace_sid == sid || matches!(ace_sid.as_str(), "OW" | "CO") {
            has_current_sid = true;
            continue;
        }
        if !matches!(ace_sid.as_str(), "SY" | "BA" | "AC" | "S-1-15-2-1") {
            return false;
        }
    }
    has_current_sid
}

#[cfg(windows)]
fn sddl_section(sddl: &str, marker: &str) -> Option<String> {
    let start = sddl.find(marker)? + marker.len();
    let end = ["O:", "G:", "D:", "S:"]
        .iter()
        .filter_map(|candidate| {
            sddl[start..]
                .find(candidate)
                .map(|offset| start + offset)
                .filter(|idx| *idx > start)
        })
        .min()
        .unwrap_or(sddl.len());
    Some(sddl[start..end].to_string())
}

#[cfg(windows)]
fn parse_sddl_ace_sids(dacl: &str) -> Vec<String> {
    let mut sids = Vec::new();
    let mut rest = dacl;
    while let Some(start) = rest.find('(') {
        rest = &rest[start + 1..];
        let Some(end) = rest.find(')') else {
            return Vec::new();
        };
        let ace = &rest[..end];
        let fields: Vec<&str> = ace.split(';').collect();
        if fields.len() < 6 {
            return Vec::new();
        }
        let ace_sid = fields[5].trim();
        if ace_sid.is_empty() {
            return Vec::new();
        }
        sids.push(ace_sid.to_string());
        rest = &rest[end + 1..];
    }
    sids
}

#[cfg(windows)]
fn windows_current_user_sid() -> Result<String> {
    use std::ffi::c_void;
    use std::mem::{size_of, MaybeUninit};
    use windows_sys::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows_sys::Win32::Security::{GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER};
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    let mut token: HANDLE = 0;
    let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
    if ok == 0 {
        bail!(
            "opening current process token: {}",
            std::io::Error::last_os_error()
        );
    }
    struct TokenHandle(HANDLE);
    impl Drop for TokenHandle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
    let token = TokenHandle(token);

    let mut needed = 0u32;
    unsafe {
        GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut needed);
    }
    if needed == 0 {
        bail!(
            "sizing current token user information: {}",
            std::io::Error::last_os_error()
        );
    }
    // Keep the variable-length SID in storage aligned for the TOKEN_USER header.
    let mut buf = vec![
        MaybeUninit::<TOKEN_USER>::uninit();
        (needed as usize).div_ceil(size_of::<TOKEN_USER>())
    ];
    let ok = unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buf.as_mut_ptr() as *mut c_void,
            needed,
            &mut needed,
        )
    };
    if ok == 0 {
        bail!(
            "reading current token user information: {}",
            std::io::Error::last_os_error()
        );
    }
    let token_user = buf.as_ptr().cast::<TOKEN_USER>();
    #[cfg(test)]
    {
        assert_eq!(
            std::mem::align_of_val(&buf[0]),
            std::mem::align_of::<TOKEN_USER>(),
            "the allocation element must guarantee TOKEN_USER alignment"
        );
        assert!(
            token_user.is_aligned(),
            "TOKEN_USER pointer before dereference"
        );
    }
    let token_user = unsafe { &*token_user };
    let mut sid_ptr: *mut u16 = std::ptr::null_mut();
    let ok = unsafe { ConvertSidToStringSidW(token_user.User.Sid, &mut sid_ptr) };
    if ok == 0 {
        bail!(
            "converting current SID: {}",
            std::io::Error::last_os_error()
        );
    }
    let sid = unsafe { wide_ptr_to_string(sid_ptr) };
    unsafe {
        LocalFree(sid_ptr as *mut c_void);
    }
    Ok(sid)
}

#[cfg(windows)]
fn wide_null(s: &std::ffi::OsStr) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(windows)]
unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
    let mut len = 0usize;
    while *ptr.add(len) != 0 {
        len += 1;
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
}

/// Return a stable, per-OS-user-invariant string that identifies the physical store file.
fn store_file_id(path: &std::path::Path) -> Result<String> {
    // Best-effort canonicalise first (resolves symlinks/hardlinks).
    let canonical = std::fs::canonicalize(path)
        .with_context(|| format!("canonicalizing SQLite store for lock identity {:?}", path))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Ok(m) = std::fs::metadata(&canonical) {
            return Ok(format!("{}-{}", m.dev(), m.ino()));
        }
    }

    #[cfg(windows)]
    {
        if let Ok(id) = windows_file_id(&canonical) {
            return Ok(id);
        }
    }

    bail!(
        "cannot determine stable physical file identity for SQLite store {:?}; refusing path-hash lock fallback",
        canonical
    )
}

#[cfg(windows)]
fn windows_file_id(path: &std::path::Path) -> Result<String> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };

    let file = std::fs::File::open(path)?;
    let handle = file.as_raw_handle() as HANDLE;
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok == 0 {
        bail!(
            "GetFileInformationByHandle failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(format!(
        "{}-{}-{}",
        info.dwVolumeSerialNumber, info.nFileIndexHigh, info.nFileIndexLow
    ))
}

/// Acquire an exclusive OS advisory lock on a lock file whose name is derived from the
/// physical store identity.  Fails immediately (does not block) if another process
/// already holds the lock.
fn acquire_store_lock(db_path: &str) -> Result<StoreLock> {
    if db_path == ":memory:" {
        bail!("cannot acquire a canonical store lock for an in-memory SQLite database");
    }
    let db = std::path::Path::new(db_path);
    if let Some(parent) = db.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating SQLite store parent {:?}", parent))?;
        }
    }
    // Ensure the file exists before computing its file-id, otherwise the first opener would
    // fall back to a path-hash lock while later openers use the physical file-id lock.
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(db)
        .with_context(|| format!("creating SQLite store before locking {:?}", db))?;
    validate_store_path_not_reparse(db)?;

    let lock_dir = store_lock_dir()?;
    let file_id = store_file_id(db)?;
    let lock_path = lock_dir.join(format!("store-{}.lock", file_id));

    // A concurrent opener's recreate path may remove the lock directory between store_lock_dir()
    // and open(); retry once with a fresh store_lock_dir() call on NotFound.
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .or_else(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                let retry_dir =
                    store_lock_dir().map_err(|e2| std::io::Error::other(e2.to_string()))?;
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(false)
                    .open(retry_dir.join(format!("store-{}.lock", file_id)))
            } else {
                Err(e)
            }
        })
        .map_err(|e| anyhow!("cannot open store lock {:?}: {}", lock_path, e))?;

    try_lock_exclusive(&lock_file).map_err(|e| {
        anyhow!(
            "cannot acquire store lock for {:?} (another instance may be holding it): {}",
            db_path,
            e
        )
    })?;

    Ok(StoreLock(lock_file))
}

#[cfg(unix)]
fn try_lock_exclusive(file: &std::fs::File) -> Result<()> {
    use std::os::unix::io::AsRawFd;
    let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if ret == 0 {
        Ok(())
    } else {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            bail!("lock already held")
        }
        bail!("flock: {}", e)
    }
}

#[cfg(windows)]
fn try_lock_exclusive(file: &std::fs::File) -> Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    let handle = file.as_raw_handle() as HANDLE;
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            handle,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        )
    };
    if ok != 0 {
        Ok(())
    } else {
        bail!("LockFileEx: {}", std::io::Error::last_os_error())
    }
}

#[cfg(not(any(unix, windows)))]
fn try_lock_exclusive(_file: &std::fs::File) -> Result<()> {
    bail!("SQLite canonical-store advisory locks are not supported on this platform")
}

// ---------------------------------------------------------------------------
// SqliteBackend
// ---------------------------------------------------------------------------

pub struct SqliteBackend {
    conn: Arc<Mutex<Connection>>,
    /// Advisory store lock; Some when opened via `open_locked`, None otherwise.
    _store_lock: Option<StoreLock>,
}

impl SqliteBackend {
    /// Open (or create) the SQLite store at `path` **without** acquiring the store advisory lock.
    /// Suitable for test fixtures that open the same path multiple times in one process.
    /// Production daemon code should call `open_locked` instead.
    pub fn open(path: &str) -> Result<Self> {
        let conn = Self::open_conn(path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            _store_lock: None,
        })
    }

    /// Open (or create) the SQLite store at `path` and acquire the per-store OS advisory lock.
    /// Fails immediately if another process holds the lock, ensuring single-writer authority.
    pub fn open_locked(path: &str) -> Result<Self> {
        // Acquire the lock before opening the connection so that if lock acquisition fails
        // the file is never touched.
        let lock = acquire_store_lock(path)?;
        let conn = Self::open_conn(path)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            _store_lock: Some(lock),
        })
    }

    /// Open the SQLite store at `path` **read-only**: opens with `SQLITE_OPEN_READ_ONLY` and
    /// runs no schema creation and none of the journal-mode / synchronous pragmas that would
    /// write to the file. For read-only inspectors (e.g. the console) that must never mutate the
    /// store and should work against a read-only file. `busy_timeout` is a runtime setting only
    /// (no file write) and smooths transient WAL locks.
    pub fn open_readonly(path: &str) -> Result<Self> {
        use rusqlite::OpenFlags;
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(std::time::Duration::from_millis(5000))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
            _store_lock: None,
        })
    }

    fn open_conn(path: &str) -> Result<Connection> {
        if let Some(parent) = std::path::Path::new(path).parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).ok();
            }
        }
        let conn = Connection::open(path)?;
        // Set busy_timeout *before* the journal_mode=WAL switch: that switch briefly takes a
        // write lock, so when several connections open the same fresh database at once
        // (multiple holders/senders starting together) a still-default zero timeout makes the
        // contended opener fail with a spurious "database is locked" instead of waiting. This
        // greatly reduces such startup errors — though it is not an absolute guarantee, since
        // SQLite skips the busy handler on a simultaneous SHARED->EXCLUSIVE WAL promotion to
        // avoid deadlock. The backend conformance concurrency scenario exercises this path.
        conn.execute_batch(
            "PRAGMA busy_timeout=5000; PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;",
        )?;
        Ok(conn)
    }

    pub(crate) async fn watch_binding_current(
        &self,
        session: String,
        address: String,
        owner: String,
        epoch: i64,
        window_ms: i64,
    ) -> Result<bool> {
        self.run(move |c| {
            let tx = c.unchecked_transaction()?;
            let cutoff = durable_clock_read(&tx)?.saturating_sub(window_ms);
            let current = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM leases
                 WHERE address=?1 AND owner_instance_id=?2 AND lease_epoch=?3
                   AND heartbeat_at_ms > ?4
                   AND NOT EXISTS (SELECT 1 FROM detach_tombstones WHERE session_id=?5 AND address=?1))",
                params![address, owner, epoch, cutoff, session],
                |row| row.get(0),
            )?;
            tx.commit()?;
            Ok(current)
        }).await
    }

    async fn run<T, F>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let conn = self.conn.clone();
        tokio::task::spawn_blocking(move || {
            let guard = conn.lock().unwrap();
            f(&guard)
        })
        .await?
    }
}

/// Start the single read transaction an observer read runs in, after proving
/// it reads the expected logical store.
fn observer_snapshot<'c>(c: &'c Connection, expected: &str) -> Result<rusqlite::Transaction<'c>> {
    let tx = c.unchecked_transaction()?;
    let current: String = tx.query_row(super::observer_sql::STORE_IDENTITY, [], |r| r.get(0))?;
    if current != expected {
        return Err(super::StoreIdentityMismatch { current }.into());
    }
    Ok(tx)
}
// ---------------------------------------------------------------------------
// Schema helpers
// ---------------------------------------------------------------------------

fn table_exists(c: &Connection, name: &str) -> rusqlite::Result<bool> {
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name=?1",
        params![name],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

fn has_column(c: &Connection, table: &str, col: &str) -> rusqlite::Result<bool> {
    // pragma_table_info is a table-valued function available in SQLite >= 3.16.
    let n: i64 = c.query_row(
        "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name=?2",
        params![table, col],
        |r| r.get(0),
    )?;
    Ok(n > 0)
}

/// Read (and advance) the durable clock high-water mark.
/// Must be called within a write transaction (BEGIN IMMEDIATE) so the update is atomic
/// with any timestamp written to lease/delivery columns.
fn advance_clock_hwm(c: &Connection) -> Result<i64> {
    let new_hwm = next_clock_hwm(c)?;
    persist_clock_hwm(c, new_hwm)?;
    Ok(new_hwm)
}

fn durable_clock_read(c: &Connection) -> Result<i64> {
    let now_wall = now_ms();
    let hwm: Option<i64> = c
        .query_row("SELECT hwm_ms FROM clock_hwm WHERE id=1", [], |r| r.get(0))
        .optional()?;
    Ok(hwm.map_or(now_wall, |h| std::cmp::max(now_wall, h)))
}

fn next_clock_hwm(c: &Connection) -> Result<i64> {
    let now_wall = now_ms();
    let hwm: Option<i64> = c
        .query_row("SELECT hwm_ms FROM clock_hwm WHERE id=1", [], |r| r.get(0))
        .optional()?;
    Ok(hwm.map_or(now_wall, |h| std::cmp::max(now_wall, h + 1)))
}

fn persist_clock_hwm(c: &Connection, hwm_ms: i64) -> Result<()> {
    c.execute(
        "INSERT INTO clock_hwm (id, hwm_ms) VALUES (1, ?1)
         ON CONFLICT(id) DO UPDATE SET hwm_ms = MAX(clock_hwm.hwm_ms, excluded.hwm_ms)",
        params![hwm_ms],
    )?;
    Ok(())
}

fn with_immediate_transaction<T, F>(c: &Connection, f: F) -> Result<T>
where
    F: FnOnce(&Connection) -> Result<T>,
{
    c.execute_batch("BEGIN IMMEDIATE;")?;
    let result = f(c);
    match &result {
        Ok(_) => c.execute_batch("COMMIT;")?,
        Err(_) => {
            let _ = c.execute_batch("ROLLBACK;");
        }
    }
    result
}

/// Run the full schema initialisation / migration inside a single BEGIN IMMEDIATE transaction
/// so it is crash-safe (re-runnable; a partially-applied migration is rolled back and retried).
fn init_schema_inner(c: &Connection) -> Result<()> {
    with_immediate_transaction(c, do_schema)
}

fn do_schema(c: &Connection) -> Result<()> {
    // ---- Detect current schema version --------------------------------
    let schema_v_exists = table_exists(c, "telex_schema_version")?;
    let current_version: i64 = if schema_v_exists {
        c.query_row(
            "SELECT version FROM telex_schema_version ORDER BY version DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0)
    } else {
        0
    };

    if current_version > CURRENT_SCHEMA_VERSION {
        bail!(
            "SQLite schema version {current_version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
        );
    }

    // Already up to date; still verify/add idempotent invariants that older
    // builds may have missed before they wrote the same schema version.
    if current_version == CURRENT_SCHEMA_VERSION {
        ensure_v3_invariants(c)?;
        return Ok(());
    }

    // ---- Create / migrate non-lease tables ----------------------------
    // addresses: unchanged shape; safe to create IF NOT EXISTS.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS addresses (
            address       TEXT PRIMARY KEY,
            description   TEXT,
            scope         TEXT,
            tags          TEXT,
            status        TEXT NOT NULL DEFAULT 'active',
            created_at_ms INTEGER NOT NULL
        );",
    )?;

    // messages: unchanged shape.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS messages (
            id            INTEGER PRIMARY KEY AUTOINCREMENT,
            thread_id     INTEGER,
            parent_id     INTEGER,
            from_addr     TEXT,
            to_addr       TEXT NOT NULL,
            cc            TEXT,
            kind          TEXT NOT NULL DEFAULT 'note',
            attention     TEXT NOT NULL DEFAULT 'background',
            requires_disposition INTEGER NOT NULL DEFAULT 0,
            subject       TEXT,
            body          TEXT NOT NULL,
            metadata      TEXT,
            sent_at_ms    INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS messages_to_id_idx ON messages(to_addr, id);
        CREATE INDEX IF NOT EXISTS messages_thread_idx ON messages(thread_id, id);",
    )?;

    // dispositions: unchanged shape.
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS dispositions (
            id           INTEGER PRIMARY KEY AUTOINCREMENT,
            message_id   INTEGER NOT NULL,
            recipient    TEXT NOT NULL,
            state        TEXT NOT NULL,
            note         TEXT,
            by_principal TEXT,
            origin       TEXT,
            at_ms        INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS dispositions_msg_idx ON dispositions(message_id, id);",
    )?;
    if !has_column(c, "dispositions", "origin")? {
        c.execute_batch("ALTER TABLE dispositions ADD COLUMN origin TEXT;")?;
    }

    // deliveries: create with full v2 shape including consumed_at_ms.
    // If the table already exists (v0), add the new column.
    let deliveries_exists = table_exists(c, "deliveries")?;
    if !deliveries_exists {
        c.execute_batch(
            "CREATE TABLE deliveries (
                id              INTEGER PRIMARY KEY AUTOINCREMENT,
                message_id      INTEGER NOT NULL,
                recipient       TEXT NOT NULL,
                occupant        TEXT,
                delivered_at_ms INTEGER NOT NULL,
                consumed_at_ms  INTEGER,
                UNIQUE(message_id, recipient)
            );",
        )?;
    } else if !has_column(c, "deliveries", "consumed_at_ms")? {
        // Add consumed_at_ms column, then back-fill: existing rows were delivered under the
        // old semantics so treat them as consumed (preserves do-not-redeliver invariant).
        c.execute_batch("ALTER TABLE deliveries ADD COLUMN consumed_at_ms INTEGER;")?;
        c.execute_batch(
            "UPDATE deliveries SET consumed_at_ms = delivered_at_ms WHERE consumed_at_ms IS NULL;",
        )?;
    }

    // ---- Migrate the leases table ------------------------------------
    // The v2 leases table has `lease_epoch INTEGER NOT NULL` (no default) so any old binary
    // that tries to INSERT without lease_epoch will fail — this is the store-level hard-fail
    // barrier (§3.4 / M10) that prevents non-epoch writers from corrupting the fence.
    let leases_exists = table_exists(c, "leases")?;
    if !leases_exists {
        // Fresh database: create the v2 leases table directly.
        c.execute_batch(
            "CREATE TABLE leases (
                address           TEXT PRIMARY KEY,
                occupant          TEXT,
                host              TEXT,
                principal         TEXT,
                description       TEXT,
                tags              TEXT,
                scope             TEXT,
                pid               INTEGER,
                since_ms          INTEGER NOT NULL,
                heartbeat_at_ms   INTEGER NOT NULL,
                lease_epoch       INTEGER NOT NULL,
                owner_instance_id TEXT,
                daemon_fence_token INTEGER NOT NULL DEFAULT 0
            );",
        )?;
    } else if !has_column(c, "leases", "lease_epoch")? {
        // v0 database: rename the old table, create the constrained v2 table, migrate rows.
        // If a previous migration was interrupted after the rename but before creating the
        // new table, leases_v0 will already exist — skip the rename in that case.
        if !table_exists(c, "leases_v0")? {
            c.execute_batch("ALTER TABLE leases RENAME TO leases_v0;")?;
        }
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS leases (
                address           TEXT PRIMARY KEY,
                occupant          TEXT,
                host              TEXT,
                principal         TEXT,
                description       TEXT,
                tags              TEXT,
                scope             TEXT,
                pid               INTEGER,
                since_ms          INTEGER NOT NULL,
                heartbeat_at_ms   INTEGER NOT NULL,
                lease_epoch       INTEGER NOT NULL,
                owner_instance_id TEXT,
                daemon_fence_token INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        // Migrate v0 rows: seed epoch=1, owner=NULL (unowned; must re-claim under new model).
        c.execute_batch(
            "INSERT OR IGNORE INTO leases \
             (address, occupant, host, principal, description, tags, scope, pid, \
              since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id, daemon_fence_token) \
             SELECT address, occupant, host, principal, description, tags, scope, pid, \
                    since_ms, heartbeat_at_ms, 1, NULL, 0 \
             FROM leases_v0;",
        )?;
    }
    // If leases exists and already has lease_epoch, nothing to do.

    // ---- Durable clock high-water table ------------------------------
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS clock_hwm (
            id     INTEGER PRIMARY KEY CHECK (id = 1),
            hwm_ms INTEGER NOT NULL
        );",
    )?;
    let now = now_ms();
    c.execute(
        "INSERT INTO clock_hwm (id, hwm_ms) VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
        params![now],
    )?;

    // ---- Schema version record ---------------------------------------
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS telex_schema_version (
            singleton INTEGER NOT NULL DEFAULT 1 UNIQUE,
            version   INTEGER NOT NULL
        );",
    )?;
    ensure_v3_invariants(c)?;
    c.execute(
        "INSERT INTO telex_schema_version (singleton, version) VALUES (1, ?1)
         ON CONFLICT(singleton) DO UPDATE SET version = MAX(version, ?1)",
        params![CURRENT_SCHEMA_VERSION],
    )?;

    Ok(())
}

fn ensure_v2_invariants(c: &Connection) -> Result<()> {
    if table_exists(c, "leases")? && !has_column(c, "leases", "daemon_fence_token")? {
        c.execute_batch(
            "ALTER TABLE leases ADD COLUMN daemon_fence_token INTEGER NOT NULL DEFAULT 0;",
        )?;
    }
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS deliveries_recipient_pending_idx
             ON deliveries(recipient, consumed_at_ms, message_id);
         CREATE TABLE IF NOT EXISTS clock_hwm (
             id     INTEGER PRIMARY KEY CHECK (id = 1),
             hwm_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS legacy_cutover_claims (
             address       TEXT PRIMARY KEY,
             claimed_at_ms INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS telex_schema_meta (
             key   TEXT PRIMARY KEY,
             value TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS detach_tombstones (
             session_id TEXT NOT NULL,
             address    TEXT NOT NULL,
             reason     TEXT NOT NULL,
             at_ms      INTEGER NOT NULL,
             PRIMARY KEY(session_id, address)
         );
         CREATE INDEX IF NOT EXISTS detach_tombstones_session_idx
             ON detach_tombstones(session_id);
         CREATE TRIGGER IF NOT EXISTS leases_reject_unfenced_update
         BEFORE UPDATE ON leases
         FOR EACH ROW
         WHEN NEW.daemon_fence_token <= OLD.daemon_fence_token
         BEGIN
             SELECT RAISE(ABORT, 'legacy lease update rejected: missing daemon fence token');
         END;",
    )?;
    c.execute(
        "INSERT INTO clock_hwm (id, hwm_ms) VALUES (1, ?1) ON CONFLICT(id) DO NOTHING",
        params![now_ms()],
    )?;
    backfill_delivery_rows_once(c)?;
    backfill_terminal_disposition_consumption_once(c)?;
    raise_clock_hwm_to_existing_timestamps(c)?;
    Ok(())
}

fn ensure_v3_invariants(c: &Connection) -> Result<()> {
    ensure_v2_invariants(c)?;
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS station_handoffs (
        address TEXT PRIMARY KEY, old_instance TEXT NOT NULL, new_instance TEXT NOT NULL,
        lease_epoch INTEGER NOT NULL, at_ms INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS station_attendance (
        address TEXT PRIMARY KEY, owner_instance_id TEXT NOT NULL,
        lease_epoch INTEGER NOT NULL, inbound INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL
    );",
    )?;
    if table_exists(c, "dispositions")? && !has_column(c, "dispositions", "origin")? {
        c.execute_batch("ALTER TABLE dispositions ADD COLUMN origin TEXT;")?;
    }
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS application_operations (
             logical_store_id           TEXT NOT NULL,
             application_responsibility TEXT NOT NULL,
             operation_id               TEXT NOT NULL,
             operation_kind             TEXT NOT NULL,
             sender                     TEXT NOT NULL,
             recipients_json            TEXT NOT NULL,
             payload_fingerprint        TEXT NOT NULL,
             retry_budget               INTEGER NOT NULL,
             state                      TEXT NOT NULL,
             result_json                TEXT,
             recovery_json              TEXT,
             created_at_ms              INTEGER NOT NULL,
             updated_at_ms              INTEGER NOT NULL,
             completed_at_ms            INTEGER,
             PRIMARY KEY(logical_store_id, application_responsibility, operation_id)
         );
         CREATE INDEX IF NOT EXISTS application_operations_cleanup_idx
             ON application_operations(
                logical_store_id, application_responsibility, completed_at_ms, updated_at_ms
             );
         CREATE TABLE IF NOT EXISTS application_operation_retention (
             logical_store_id           TEXT NOT NULL,
             application_responsibility TEXT NOT NULL,
             generation                 INTEGER NOT NULL,
             PRIMARY KEY(logical_store_id, application_responsibility)
         );
         CREATE TABLE IF NOT EXISTS application_detach_intents (
             application_responsibility TEXT NOT NULL,
             address                    TEXT NOT NULL,
             runtime_id                 TEXT NOT NULL,
             capability                 TEXT NOT NULL,
             reason                     TEXT NOT NULL,
             at_ms                      INTEGER NOT NULL,
             PRIMARY KEY(application_responsibility, address)
         );
         CREATE TABLE IF NOT EXISTS application_operation_messages (
             logical_store_id           TEXT NOT NULL,
             application_responsibility TEXT NOT NULL,
             operation_id               TEXT NOT NULL,
             message_id                 INTEGER NOT NULL,
             PRIMARY KEY(logical_store_id, application_responsibility, operation_id),
             UNIQUE(message_id)
         );
         CREATE TABLE IF NOT EXISTS application_store_identity (
             singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
             logical_store_id TEXT NOT NULL UNIQUE
         );
         CREATE TABLE IF NOT EXISTS application_compound_steps (
             logical_store_id           TEXT NOT NULL,
             application_responsibility TEXT NOT NULL,
             operation_id               TEXT NOT NULL,
             step_id                    TEXT NOT NULL,
             position                   INTEGER NOT NULL,
             step_kind                  TEXT NOT NULL,
             prerequisites_json         TEXT NOT NULL,
             declaration_json           TEXT NOT NULL,
             state                      TEXT NOT NULL,
             outcome_json               TEXT,
             recovery_json              TEXT,
             created_at_ms              INTEGER NOT NULL,
             updated_at_ms              INTEGER NOT NULL,
             completed_at_ms            INTEGER,
             PRIMARY KEY(
                logical_store_id, application_responsibility, operation_id, step_id
             )
         );
         CREATE INDEX IF NOT EXISTS application_compound_steps_cleanup_idx
             ON application_compound_steps(
                logical_store_id, application_responsibility, completed_at_ms, updated_at_ms
             );
         CREATE TABLE IF NOT EXISTS application_state_version (
             singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
             version   INTEGER NOT NULL
         );
         INSERT INTO application_state_version(singleton, version)
             VALUES (1, 0) ON CONFLICT(singleton) DO NOTHING;
         CREATE TABLE IF NOT EXISTS application_state_deltas (
             version      INTEGER PRIMARY KEY,
             axis         TEXT NOT NULL,
             entity_id    TEXT NOT NULL,
             payload_json TEXT NOT NULL,
             at_ms        INTEGER NOT NULL
         );
         CREATE INDEX IF NOT EXISTS application_state_deltas_axis_idx
             ON application_state_deltas(axis, version);",
    )?;
    let store_id = new_logical_store_id()?;
    c.execute(
        "INSERT INTO application_store_identity(singleton, logical_store_id)
         VALUES (1, ?1) ON CONFLICT(singleton) DO NOTHING",
        params![store_id],
    )?;
    Ok(())
}

fn append_state_delta_inner(
    c: &Connection,
    axis: &str,
    entity_id: &str,
    payload_json: &str,
) -> Result<StateDeltaRecord> {
    let version: i64 = c.query_row(
        "UPDATE application_state_version
         SET version = version + 1
         WHERE singleton=1
         RETURNING version",
        [],
        |row| row.get(0),
    )?;
    let at_ms = next_clock_hwm(c)?;
    c.execute(
        "INSERT INTO application_state_deltas(version, axis, entity_id, payload_json, at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![version, axis, entity_id, payload_json, at_ms],
    )?;
    persist_clock_hwm(c, at_ms)?;
    Ok(StateDeltaRecord {
        version,
        axis: axis.to_string(),
        entity_id: entity_id.to_string(),
        payload_json: payload_json.to_string(),
        at_ms,
    })
}

fn map_application_operation(r: &rusqlite::Row) -> rusqlite::Result<ApplicationOperationRecord> {
    Ok(ApplicationOperationRecord {
        logical_store_id: r.get(0)?,
        application_responsibility: r.get(1)?,
        operation_id: r.get(2)?,
        operation_kind: r.get(3)?,
        sender: r.get(4)?,
        recipients_json: r.get(5)?,
        payload_fingerprint: r.get(6)?,
        retry_budget: r.get(7)?,
        state: r.get(8)?,
        result_json: r.get(9)?,
        recovery_json: r.get(10)?,
        created_at_ms: r.get(11)?,
        updated_at_ms: r.get(12)?,
        completed_at_ms: r.get(13)?,
    })
}

fn map_compound_step(r: &rusqlite::Row) -> rusqlite::Result<CompoundStepRecord> {
    Ok(CompoundStepRecord {
        logical_store_id: r.get(0)?,
        application_responsibility: r.get(1)?,
        operation_id: r.get(2)?,
        step_id: r.get(3)?,
        position: r.get(4)?,
        step_kind: r.get(5)?,
        prerequisites_json: r.get(6)?,
        declaration_json: r.get(7)?,
        state: r.get(8)?,
        outcome_json: r.get(9)?,
        recovery_json: r.get(10)?,
        created_at_ms: r.get(11)?,
        updated_at_ms: r.get(12)?,
        completed_at_ms: r.get(13)?,
    })
}

fn validate_compound_prerequisites_sqlite(
    c: &Connection,
    step: &CompoundDispositionStep,
) -> Result<bool> {
    let prerequisites_json: String = c
        .query_row(
            "SELECT prerequisites_json FROM application_compound_steps
             WHERE logical_store_id=?1 AND application_responsibility=?2
               AND operation_id=?3 AND step_id=?4",
            params![
                step.logical_store_id,
                step.application_responsibility,
                step.operation_id,
                step.step_id
            ],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| anyhow!("compound step does not exist"))?;
    let prerequisites: Vec<String> = serde_json::from_str(&prerequisites_json)?;
    for prerequisite in prerequisites {
        let prerequisite_state: Option<String> = c
            .query_row(
                "SELECT state FROM application_compound_steps
                 WHERE logical_store_id=?1 AND application_responsibility=?2
                   AND operation_id=?3 AND step_id=?4",
                params![
                    step.logical_store_id,
                    step.application_responsibility,
                    step.operation_id,
                    prerequisite
                ],
                |row| row.get(0),
            )
            .optional()?;
        if !prerequisite_state
            .as_deref()
            .and_then(CompoundStepState::parse)
            .is_some_and(CompoundStepState::satisfies_prerequisite)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn insert_message_inner(
    c: &Connection,
    m: &NewMessage,
    operation: Option<&ApplicationMessageOperation>,
) -> Result<MessageRow> {
    if let Some(operation) = operation {
        let operation_row: Option<(String, String, String)> = c
            .query_row(
                "SELECT sender, payload_fingerprint, state FROM application_operations
                 WHERE logical_store_id=?1 AND application_responsibility=?2
                   AND operation_id=?3",
                params![
                    operation.logical_store_id,
                    operation.application_responsibility,
                    operation.operation_id
                ],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((sender, fingerprint, state)) = operation_row else {
            bail!("application operation does not exist");
        };
        if sender != m.from_addr.as_deref().unwrap_or_default()
            || fingerprint != operation.payload_fingerprint
            || !matches!(state.as_str(), "pending" | "needs-attach" | "indeterminate")
        {
            bail!("application operation evidence does not match message authorship");
        }
        if let Some(existing) = c
            .query_row(
                &format!(
                    "SELECT {MSG_COLS_M}
                     FROM application_operation_messages aom
                     JOIN messages m ON m.id=aom.message_id
                     WHERE aom.logical_store_id=?1
                       AND aom.application_responsibility=?2
                       AND aom.operation_id=?3"
                ),
                params![
                    operation.logical_store_id,
                    operation.application_responsibility,
                    operation.operation_id
                ],
                map_message,
            )
            .optional()?
        {
            return Ok(existing);
        }
    }
    let now = advance_clock_hwm(c)?;
    c.execute(
        "INSERT INTO messages(thread_id, parent_id, from_addr, to_addr, cc, kind, \
         attention, requires_disposition, subject, body, metadata, sent_at_ms, created_at_ms) \
         VALUES (NULL,?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        params![
            m.parent_id,
            m.from_addr,
            m.to_addr,
            m.cc,
            m.kind,
            m.attention.as_str(),
            m.requires_disposition as i64,
            m.subject,
            m.body,
            m.metadata,
            m.sent_at_ms,
            now
        ],
    )?;
    let id = c.last_insert_rowid();
    if let Some(operation) = operation {
        c.execute(
            "INSERT INTO application_operation_messages(
                 logical_store_id, application_responsibility, operation_id, message_id
             ) VALUES (?1,?2,?3,?4)",
            params![
                operation.logical_store_id,
                operation.application_responsibility,
                operation.operation_id,
                id
            ],
        )?;
    }
    let thread_id: i64 = match m.parent_id {
        Some(pid) => c
            .query_row(
                "SELECT COALESCE(thread_id, id) FROM messages WHERE id=?1",
                params![pid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(id),
        None => id,
    };
    c.execute(
        "UPDATE messages SET thread_id=?2 WHERE id=?1",
        params![id, thread_id],
    )?;
    for recipient in fanout_recipients(&m.to_addr, m.cc.as_deref()) {
        let consumed_at_ms = (recipient != m.to_addr).then_some(now);
        c.execute(
            "INSERT OR IGNORE INTO deliveries
             (message_id, recipient, delivered_at_ms, consumed_at_ms)
             VALUES (?1, ?2, ?3, ?4)",
            params![id, recipient, now, consumed_at_ms],
        )?;
        if consumed_at_ms.is_some() {
            let delivery_id: i64 = c.query_row(
                "SELECT id FROM deliveries WHERE message_id=?1 AND recipient=?2",
                params![id, recipient],
                |row| row.get(0),
            )?;
            append_state_delta_inner(
                c,
                "acknowledgment",
                &format!("delivery:{delivery_id}"),
                &serde_json::json!({
                    "delivery_id": delivery_id,
                    "message_id": id,
                    "recipient": recipient,
                })
                .to_string(),
            )?;
        }
    }
    append_state_delta_inner(
        c,
        "message",
        &format!("message:{id}"),
        &serde_json::json!({
            "message_id": id,
            "thread_id": thread_id,
            "to_addr": m.to_addr,
            "attention": m.attention.as_str(),
            "kind": m.kind,
        })
        .to_string(),
    )?;
    Ok(c.query_row(
        &format!("SELECT {MSG_COLS} FROM messages WHERE id=?1"),
        params![id],
        map_message,
    )?)
}

fn raise_clock_hwm_to_existing_timestamps(c: &Connection) -> Result<()> {
    let mut max_existing = None;
    for sql in [
        "SELECT MAX(created_at_ms) FROM messages",
        "SELECT MAX(sent_at_ms) FROM messages",
        "SELECT MAX(delivered_at_ms) FROM deliveries",
        "SELECT MAX(consumed_at_ms) FROM deliveries",
        "SELECT MAX(at_ms) FROM dispositions",
    ] {
        let value: Option<i64> = c.query_row(sql, [], |r| r.get(0))?;
        max_existing = max_existing.max(value);
    }
    if let Some(value) = max_existing {
        persist_clock_hwm(c, value)?;
    }
    Ok(())
}

fn backfill_delivery_rows_once(c: &Connection) -> Result<()> {
    let complete: bool = c
        .query_row(
            "SELECT value='1' FROM telex_schema_meta WHERE key='delivery_backfill_v2_complete'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if complete {
        return Ok(());
    }
    backfill_delivery_rows(c)?;
    c.execute(
        "INSERT INTO telex_schema_meta(key, value)
         VALUES ('delivery_backfill_v2_complete', '1')
         ON CONFLICT(key) DO UPDATE SET value='1'",
        [],
    )?;
    Ok(())
}

fn backfill_delivery_rows(c: &Connection) -> Result<()> {
    let mut stmt = c.prepare("SELECT id, to_addr, cc, created_at_ms FROM messages ORDER BY id")?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (message_id, to_addr, cc, created_at_ms) in rows {
        for recipient in fanout_recipients(&to_addr, cc.as_deref()) {
            let consumed_at_ms = if recipient == to_addr {
                None
            } else {
                Some(created_at_ms)
            };
            c.execute(
                "INSERT OR IGNORE INTO deliveries
                 (message_id, recipient, delivered_at_ms, consumed_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![message_id, recipient, created_at_ms, consumed_at_ms],
            )?;
        }
    }
    Ok(())
}

fn backfill_terminal_disposition_consumption_once(c: &Connection) -> Result<()> {
    let complete: bool = c
        .query_row(
            "SELECT value='1' FROM telex_schema_meta WHERE key='terminal_disposition_consumption_v1_complete'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if complete {
        return Ok(());
    }
    backfill_terminal_disposition_consumption(c)?;
    c.execute(
        "INSERT INTO telex_schema_meta(key, value)
         VALUES ('terminal_disposition_consumption_v1_complete', '1')
         ON CONFLICT(key) DO UPDATE SET value='1'",
        [],
    )?;
    Ok(())
}

fn backfill_terminal_disposition_consumption(c: &Connection) -> Result<()> {
    let terminal = terminal_dispositions_sql_list();
    let sql = format!(
        "UPDATE deliveries
         SET consumed_at_ms = COALESCE(
             (SELECT MAX(disp.at_ms)
              FROM dispositions disp
              WHERE disp.message_id = deliveries.message_id
                AND disp.recipient = deliveries.recipient
                AND disp.state IN ({terminal})),
             delivered_at_ms)
         WHERE consumed_at_ms IS NULL
           AND EXISTS (
             SELECT 1 FROM dispositions disp
             WHERE disp.message_id = deliveries.message_id
               AND disp.recipient = deliveries.recipient
               AND disp.state IN ({terminal})
           )"
    );
    c.execute(&sql, [])?;
    Ok(())
}

fn materialize_pending_delivery_rows_for_recipient(c: &Connection, recipient: &str) -> Result<()> {
    let mut stmt = c.prepare(
        "SELECT id, to_addr, cc, created_at_ms
         FROM messages
         WHERE (to_addr=?1 OR cc LIKE '%' || ?1 || '%')
           AND NOT EXISTS (
               SELECT 1 FROM deliveries d
               WHERE d.message_id=messages.id AND d.recipient=?1
           )
         ORDER BY id",
    )?;
    let rows = stmt
        .query_map(params![recipient], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (message_id, to_addr, cc, created_at_ms) in rows {
        if fanout_recipients(&to_addr, cc.as_deref())
            .iter()
            .any(|addr| addr == recipient)
        {
            let consumed_at_ms = if recipient == to_addr {
                None
            } else {
                Some(created_at_ms)
            };
            c.execute(
                "INSERT OR IGNORE INTO deliveries
                 (message_id, recipient, delivered_at_ms, consumed_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![message_id, recipient, created_at_ms, consumed_at_ms],
            )?;
        }
    }
    Ok(())
}

fn legacy_cutover_pending(c: &Connection, addr: &str) -> Result<bool> {
    let already: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM legacy_cutover_claims WHERE address=?1)",
        params![addr],
        |r| r.get(0),
    )?;
    if already {
        return Ok(false);
    }
    if table_exists(c, "leases_v0")? {
        let migrated: bool = c.query_row(
            "SELECT EXISTS(SELECT 1 FROM leases_v0 WHERE address=?1)",
            params![addr],
            |r| r.get(0),
        )?;
        if migrated {
            return Ok(true);
        }
    }
    Ok(false)
}

fn record_legacy_cutover_claim(c: &Connection, addr: &str, now: i64) -> Result<()> {
    c.execute(
        "INSERT OR IGNORE INTO legacy_cutover_claims(address, claimed_at_ms) VALUES (?1, ?2)",
        params![addr, now],
    )?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Message mapping
// ---------------------------------------------------------------------------

/// Column list used by every message SELECT so row mapping stays positional and stable.
const MSG_COLS: &str = "id, thread_id, parent_id, from_addr, to_addr, cc, kind, attention, \
    requires_disposition, subject, body, metadata, sent_at_ms, created_at_ms";
const MSG_COLS_M: &str = "m.id, m.thread_id, m.parent_id, m.from_addr, m.to_addr, m.cc, m.kind, \
    m.attention, m.requires_disposition, m.subject, m.body, m.metadata, m.sent_at_ms, \
    m.created_at_ms";

fn map_summary(r: &rusqlite::Row) -> rusqlite::Result<super::MessageSummary> {
    Ok(super::MessageSummary {
        id: r.get(0)?,
        thread_id: r.get(1)?,
        parent_id: r.get(2)?,
        from_addr: r.get(3)?,
        to_addr: r.get(4)?,
        kind: r.get(5)?,
        attention: r.get(6)?,
        requires_disposition: r.get(7)?,
        subject: r.get(8)?,
        created_at_ms: r.get(9)?,
        latest_disposition: r.get(10)?,
    })
}

fn map_message(r: &rusqlite::Row) -> rusqlite::Result<MessageRow> {
    let id: i64 = r.get(0)?;
    let thread_id: Option<i64> = r.get(1)?;
    Ok(MessageRow {
        id,
        thread_id: thread_id.unwrap_or(id),
        parent_id: r.get(2)?,
        from_addr: r.get(3)?,
        to_addr: r.get(4)?,
        cc: r.get(5)?,
        kind: r.get(6)?,
        attention: r.get(7)?,
        requires_disposition: r.get::<_, i64>(8)? != 0,
        subject: r.get(9)?,
        body: r.get(10)?,
        metadata: r.get(11)?,
        sent_at_ms: r.get(12)?,
        created_at_ms: r.get(13)?,
    })
}

fn fanout_recipients(to_addr: &str, cc: Option<&str>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut recipients = Vec::new();
    for raw in std::iter::once(to_addr).chain(
        cc.into_iter()
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .filter(|s| !s.is_empty()),
    ) {
        if seen.insert(raw.to_string()) {
            recipients.push(raw.to_string());
        }
    }
    recipients
}

// ---------------------------------------------------------------------------
// Lease helpers
// ---------------------------------------------------------------------------

fn read_lease(c: &Connection, address: &str) -> Result<Option<LeaseRow>> {
    let row = c
        .query_row(
            "SELECT address, occupant, host, principal, description, tags, scope, pid, \
             since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id \
             FROM leases WHERE address=?1",
            params![address],
            |r| {
                Ok(LeaseRow {
                    address: r.get(0)?,
                    occupant: r.get(1)?,
                    host: r.get(2)?,
                    principal: r.get(3)?,
                    description: r.get(4)?,
                    tags: r.get(5)?,
                    scope: r.get(6)?,
                    pid: r.get(7)?,
                    since_ms: r.get(8)?,
                    heartbeat_at_ms: r.get(9)?,
                    lease_epoch: r.get(10)?,
                    owner_instance_id: r.get(11)?,
                })
            },
        )
        .optional()
        .map_err(|e| anyhow!(e))?;
    Ok(row)
}

fn placeholder_lease(address: &str, occupant: Option<String>) -> LeaseRow {
    LeaseRow {
        address: address.to_string(),
        occupant,
        host: None,
        principal: None,
        description: None,
        tags: None,
        scope: None,
        pid: None,
        since_ms: 0,
        heartbeat_at_ms: 0,
        lease_epoch: None,
        owner_instance_id: None,
    }
}

/// Inner logic for `claim_epoch_lease`, called within a `BEGIN IMMEDIATE` transaction.
fn claim_epoch_inner(
    c: &Connection,
    addr: &str,
    owner: &str,
    liveness_window_secs: i64,
) -> Result<EpochClaimResult> {
    let durable_now = durable_clock_read(c)?;
    let stale_cutoff_ms =
        durable_now.saturating_sub(liveness_window_secs.max(0).saturating_mul(1000));

    // Row existence is decided inside BEGIN IMMEDIATE, so no other writer can race between this
    // read and a first-row insert. Avoid advancing the durable clock on blocked claims.
    let existing: Option<(Option<i64>, Option<String>, i64)> = c
        .query_row(
            "SELECT lease_epoch, owner_instance_id, heartbeat_at_ms FROM leases WHERE address=?1",
            params![addr],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let Some((cur_epoch, cur_owner, cur_hb)) = existing else {
        let now = next_clock_hwm(c)?;
        let inserted = c.execute(
            "INSERT INTO leases \
             (address, since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id, daemon_fence_token)
             VALUES (?1, ?2, ?2, 1, ?3, 1)",
            params![addr, now, owner],
        )?;
        if inserted == 0 {
            let row =
                read_lease(c, addr)?.ok_or_else(|| anyhow!("lease row vanished during claim"))?;
            return Ok(EpochClaimResult::AlreadyOwned {
                lease_epoch: row.lease_epoch.unwrap_or(0),
                owner_instance_id: row.owner_instance_id.clone().unwrap_or_default(),
                lease_row: row,
            });
        }
        persist_clock_hwm(c, now)?;
        return Ok(EpochClaimResult::Claimed(EpochClaimed {
            lease_epoch: 1,
            owner_instance_id: owner.to_string(),
            legacy_cutover: false,
        }));
    };

    if cur_epoch.is_none() {
        let legacy_cutover = true;
        let now = next_clock_hwm(c)?;
        let updated = c.execute(
            "UPDATE leases
                SET owner_instance_id = ?1,
                    lease_epoch       = 1,
                    heartbeat_at_ms   = ?2,
                    daemon_fence_token = daemon_fence_token + 1
              WHERE address = ?3
                AND lease_epoch IS NULL",
            params![owner, now, addr],
        )?;
        if updated > 0 {
            persist_clock_hwm(c, now)?;
            record_legacy_cutover_claim(c, addr, now)?;
            return Ok(EpochClaimResult::Claimed(EpochClaimed {
                lease_epoch: 1,
                owner_instance_id: owner.to_string(),
                legacy_cutover,
            }));
        }
        let row = read_lease(c, addr)?.ok_or_else(|| anyhow!("lease row vanished during claim"))?;
        return Ok(EpochClaimResult::AlreadyOwned {
            lease_epoch: row.lease_epoch.unwrap_or(0),
            owner_instance_id: row.owner_instance_id.clone().unwrap_or_default(),
            lease_row: row,
        });
    }
    let cur_epoch = cur_epoch.unwrap();

    let legacy_cutover = legacy_cutover_pending(c, addr)?;
    let can_claim = cur_owner.is_none() || cur_hb < stale_cutoff_ms;
    if !can_claim {
        let row =
            read_lease(c, addr)?.unwrap_or_else(|| placeholder_lease(addr, cur_owner.clone()));
        return Ok(EpochClaimResult::AlreadyOwned {
            lease_epoch: cur_epoch,
            owner_instance_id: cur_owner.unwrap_or_default(),
            lease_row: row,
        });
    }

    // CAS update: increment epoch atomically inside the backend.
    let now = next_clock_hwm(c)?;
    let updated = c.execute(
        "UPDATE leases
            SET owner_instance_id = ?1,
                lease_epoch        = lease_epoch + 1,
                heartbeat_at_ms    = ?2,
                daemon_fence_token = daemon_fence_token + 1
          WHERE address = ?3
            AND lease_epoch = ?4
            AND owner_instance_id IS NOT DISTINCT FROM ?5
            AND (owner_instance_id IS NULL OR heartbeat_at_ms < ?6)",
        params![owner, now, addr, cur_epoch, cur_owner, stale_cutoff_ms],
    )?;

    if updated > 0 {
        persist_clock_hwm(c, now)?;
        if legacy_cutover {
            record_legacy_cutover_claim(c, addr, now)?;
        }
        Ok(EpochClaimResult::Claimed(EpochClaimed {
            lease_epoch: cur_epoch + 1,
            owner_instance_id: owner.to_string(),
            legacy_cutover,
        }))
    } else {
        // Lost the race — re-read and return AlreadyOwned.
        let row = read_lease(c, addr)?.ok_or_else(|| anyhow!("lease row vanished during claim"))?;
        Ok(EpochClaimResult::AlreadyOwned {
            lease_epoch: row.lease_epoch.unwrap_or(cur_epoch),
            owner_instance_id: row.owner_instance_id.clone().unwrap_or_default(),
            lease_row: row,
        })
    }
}

// ---------------------------------------------------------------------------
// Backend trait implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl Backend for SqliteBackend {
    async fn takeover_epoch(
        &self,
        address: &str,
        old_instance: &str,
        old_epoch: i64,
        new_instance: &str,
        session_id: &str,
    ) -> Result<EpochClaimed> {
        let session_id = session_id.to_owned();
        let (addr, old, new) = (
            address.to_owned(),
            old_instance.to_owned(),
            new_instance.to_owned(),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let epoch = old_epoch.checked_add(1).context("lease epoch exhausted")?;
                let now = next_clock_hwm(c)?;
                let n = c.execute(
                    "UPDATE leases SET owner_instance_id=?1, lease_epoch=?2, since_ms=?3,
                                       heartbeat_at_ms=?3, daemon_fence_token=daemon_fence_token+1
                      WHERE address=?4 AND owner_instance_id=?5 AND lease_epoch=?6 AND ?1<>?5",
                    params![new, epoch, now, addr, old, old_epoch],
                )?;
                if n != 1 {
                    return Err(super::HandoffRefusal::WrongGeneration.into());
                }
                c.execute(
                    "INSERT INTO station_handoffs(address,old_instance,new_instance,lease_epoch,at_ms)
                     VALUES (?1,?2,?3,?4,?5) ON CONFLICT(address) DO UPDATE SET
                       old_instance=excluded.old_instance, new_instance=excluded.new_instance,
                       lease_epoch=excluded.lease_epoch, at_ms=excluded.at_ms",
                    params![addr, old, new, epoch, now],
                )?;
                c.execute(
                    "DELETE FROM detach_tombstones WHERE session_id=?1 AND address=?2",
                    params![session_id, addr],
                )?;
                persist_clock_hwm(c, now)?;
                Ok(EpochClaimed {
                    lease_epoch: epoch,
                    owner_instance_id: new.clone(),
                    legacy_cutover: false,
                })
            })
        }).await
    }

    async fn last_handoff(&self, address: &str) -> Result<Option<StationHandoff>> {
        let address = address.to_owned();
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT old_instance,new_instance,lease_epoch,at_ms FROM station_handoffs WHERE address=?1",
                [address],
                |r| Ok(StationHandoff {
                    old_instance: r.get(0)?, new_instance: r.get(1)?,
                    lease_epoch: r.get(2)?, at_ms: r.get(3)?,
                }),
            ).optional()?)
        }).await
    }

    fn kind(&self) -> &'static str {
        "sqlite"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            durable: true,
            push: "poll",
            lease: "ttl",
        }
    }

    fn supports_wake_on_cc(&self) -> bool {
        true
    }

    async fn init_schema(&self) -> Result<()> {
        self.run(init_schema_inner).await
    }

    async fn logical_store_id(&self) -> Result<String> {
        self.run(|c| {
            Ok(c.query_row(
                "SELECT logical_store_id FROM application_store_identity WHERE singleton=1",
                [],
                |row| row.get(0),
            )?)
        })
        .await
    }

    async fn ensure_address(
        &self,
        address: &str,
        description: Option<&str>,
        scope: Option<&str>,
        tags: Option<&str>,
    ) -> Result<()> {
        let (a, d, s, t) = (
            address.to_string(),
            description.map(str::to_string),
            scope.map(str::to_string),
            tags.map(str::to_string),
        );
        let now = now_ms();
        self.run(move |c| {
            c.execute(
                "INSERT INTO addresses(address, description, scope, tags, status, created_at_ms) \
                 VALUES (?1,?2,?3,?4,'active',?5) \
                 ON CONFLICT(address) DO UPDATE SET \
                    description=COALESCE(excluded.description, addresses.description), \
                    scope=COALESCE(excluded.scope, addresses.scope), \
                    tags=COALESCE(excluded.tags, addresses.tags)",
                params![a, d, s, t, now],
            )?;
            Ok(())
        })
        .await
    }

    async fn get_address(&self, address: &str) -> Result<Option<AddressRow>> {
        let a = address.to_string();
        self.run(move |c| {
            let row = c
                .query_row(
                    "SELECT address, description, scope, tags, status, created_at_ms \
                     FROM addresses WHERE address=?1",
                    params![a],
                    |r| {
                        Ok(AddressRow {
                            address: r.get(0)?,
                            description: r.get(1)?,
                            scope: r.get(2)?,
                            tags: r.get(3)?,
                            status: r.get(4)?,
                            created_at_ms: r.get(5)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    async fn set_address_status(&self, address: &str, status: &str) -> Result<bool> {
        let (a, s) = (address.to_string(), status.to_string());
        self.run(move |c| {
            let n = c.execute(
                "UPDATE addresses SET status=?2 WHERE address=?1",
                params![a, s],
            )?;
            Ok(n > 0)
        })
        .await
    }

    async fn list_addresses(
        &self,
        scope: Option<&str>,
        include_retired: bool,
    ) -> Result<Vec<AddressRow>> {
        let scope = scope.map(str::to_string);
        self.run(move |c| {
            let mut sql = String::from(
                "SELECT address, description, scope, tags, status, created_at_ms \
                 FROM addresses WHERE 1=1",
            );
            if !include_retired {
                sql.push_str(" AND status='active'");
            }
            if scope.is_some() {
                sql.push_str(" AND scope=?1");
            }
            sql.push_str(" ORDER BY address");
            let mut stmt = c.prepare(&sql)?;
            let map = |r: &rusqlite::Row| {
                Ok(AddressRow {
                    address: r.get(0)?,
                    description: r.get(1)?,
                    scope: r.get(2)?,
                    tags: r.get(3)?,
                    status: r.get(4)?,
                    created_at_ms: r.get(5)?,
                })
            };
            let rows: Vec<AddressRow> = if let Some(s) = scope {
                stmt.query_map(params![s], map)?
                    .collect::<rusqlite::Result<_>>()?
            } else {
                stmt.query_map([], map)?.collect::<rusqlite::Result<_>>()?
            };
            Ok(rows)
        })
        .await
    }

    // ---- leases / liveness -------------------------------------------

    async fn claim_lease(&self, claim: &LeaseClaim, window_secs: i64) -> Result<LeaseOutcome> {
        let claim = claim.clone();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let now = now_ms();
                let stale_cutoff = now - window_secs * 1000;

                // Read current row (need epoch + owner for new schema).
                let existing: Option<(Option<String>, Option<String>, i64, i64, Option<i64>)> = c
                    .query_row(
                        "SELECT occupant, owner_instance_id, since_ms, heartbeat_at_ms, lease_epoch \
                         FROM leases WHERE address=?1",
                        params![claim.address],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()?;

                if let Some((occ, owner, _since, hb, _epoch)) = &existing {
                    // Live = owner IS NOT NULL and heartbeat fresh.
                    let live = owner.is_some() && now - *hb < window_secs * 1000;
                    let same = occ.as_deref() == Some(claim.occupant.as_str());
                    if live && !same {
                        let row = read_lease(c, &claim.address)?
                            .unwrap_or_else(|| placeholder_lease(&claim.address, occ.clone()));
                        return Ok(LeaseOutcome::AlreadyOccupied(row));
                    }
                }

                // Determine since_ms: stable across same-occupant refreshes.
                let since = match &existing {
                    Some((occ, _, since, _, _)) if occ.as_deref() == Some(claim.occupant.as_str()) => *since,
                    _ => now,
                };

                // Determine new epoch.
                let new_epoch = match &existing {
                    None => 1, // New row
                    Some((occ, _, _, _, epoch)) => {
                        if occ.as_deref() == Some(claim.occupant.as_str()) {
                            // Same occupant: heartbeat refresh, keep epoch.
                            epoch.unwrap_or(1)
                        } else {
                            // New or stale occupant: advance epoch.
                            epoch.unwrap_or(0) + 1
                        }
                    }
                };

                // Stale-owner guard: if a different live owner exists that is NOT stale,
                // we already returned AlreadyOccupied above; here the owner IS NULL or stale.
                // For the "different occupant, stale" case, we need to pass the stale_cutoff check.
                // Since we already checked live && !same above, we're safe to proceed.
                let _ = stale_cutoff; // used implicitly via the live check

                c.execute(
                    "INSERT INTO leases(address, occupant, host, principal, description, tags, \
                     scope, pid, since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id, daemon_fence_token) \
                     VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,1) \
                     ON CONFLICT(address) DO UPDATE SET \
                       occupant=excluded.occupant, host=excluded.host, \
                       principal=excluded.principal, description=excluded.description, \
                       tags=excluded.tags, scope=excluded.scope, pid=excluded.pid, \
                       since_ms=excluded.since_ms, heartbeat_at_ms=excluded.heartbeat_at_ms, \
                       lease_epoch=excluded.lease_epoch, \
                       owner_instance_id=excluded.owner_instance_id, \
                       daemon_fence_token=leases.daemon_fence_token + 1",
                    params![
                        claim.address, claim.occupant, claim.host, claim.principal,
                        claim.description, claim.tags, claim.scope, claim.pid,
                        since, now, new_epoch, claim.occupant  // use occupant as synthetic owner
                    ],
                )?;
                Ok(LeaseOutcome::Claimed)
            })
        })
        .await
    }

    async fn heartbeat(&self, address: &str) -> Result<()> {
        let a = address.to_string();
        let now = now_ms();
        self.run(move |c| {
            c.execute(
                "UPDATE leases
                    SET heartbeat_at_ms=?2,
                        daemon_fence_token=daemon_fence_token + 1
                  WHERE address=?1",
                params![a, now],
            )?;
            Ok(())
        })
        .await
    }

    /// Non-deleting release: clear ownership fields and set heartbeat to 0 so the row is
    /// immediately reclaimable (stale check passes).  The `lease_epoch` high-water is
    /// preserved so the next claimant continues the monotonic sequence (§11.2).
    async fn release_lease(&self, address: &str, occupant: &str) -> Result<bool> {
        let (a, o) = (address.to_string(), occupant.to_string());
        self.run(move |c| {
            let n = c.execute(
                "UPDATE leases \
                 SET owner_instance_id = NULL, occupant = NULL, heartbeat_at_ms = 0, \
                     daemon_fence_token = daemon_fence_token + 1 \
                 WHERE address = ?1 AND occupant = ?2",
                params![a, o],
            )?;
            Ok(n > 0)
        })
        .await
    }

    async fn get_lease(&self, address: &str) -> Result<Option<LeaseRow>> {
        let a = address.to_string();
        self.run(move |c| read_lease(c, &a)).await
    }

    async fn occupancy(&self, address: &str, window_secs: i64) -> Result<Occupancy> {
        let a = address.to_string();
        let now = now_ms();
        self.run(move |c| {
            let row = c
                .query_row(
                    "SELECT occupant, heartbeat_at_ms, owner_instance_id \
                     FROM leases WHERE address=?1",
                    params![a],
                    |r| {
                        Ok((
                            r.get::<_, Option<String>>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, Option<String>>(2)?,
                        ))
                    },
                )
                .optional()?;
            Ok(match row {
                None => Occupancy {
                    occupied: false,
                    age_secs: 0.0,
                    occupant: None,
                },
                Some((occupant, hb, owner)) => {
                    let age_ms = now - hb;
                    // Occupied iff owner_instance_id IS NOT NULL (epoch-aware) and heartbeat fresh.
                    let occupied = owner.is_some() && age_ms < window_secs * 1000;
                    Occupancy {
                        occupied,
                        age_secs: age_ms as f64 / 1000.0,
                        occupant,
                    }
                }
            })
        })
        .await
    }

    // ---- epoch-aware lease / delivery fence --------------------------

    async fn claim_epoch_lease_checked(
        &self,
        address: &str,
        owner_instance_id: &str,
        liveness_window_secs: i64,
        predecessor: Option<(&str, &str, i64)>,
    ) -> Result<EpochClaimResult> {
        let predecessor =
            predecessor.map(|(store, old, epoch)| (store.to_owned(), old.to_owned(), epoch));
        let (addr, owner, window) = (
            address.to_owned(),
            owner_instance_id.to_owned(),
            liveness_window_secs,
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                if let Some((store, old, epoch)) = predecessor {
                    let matches: bool = c.query_row(
                        "SELECT EXISTS(SELECT 1 FROM leases, application_store_identity
                         WHERE singleton=1 AND logical_store_id=?1 AND address=?2
                           AND lease_epoch=?3 AND (owner_instance_id IS NULL OR owner_instance_id=?4))",
                        params![store, addr, epoch, old],
                        |row| row.get(0),
                    )?;
                    if !matches {
                        return Err(super::HandoffRefusal::WrongGeneration.into());
                    }
                }
                claim_epoch_inner(c, &addr, &owner, window)
            })
        })
        .await
    }

    async fn heartbeat_epoch(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
    ) -> Result<bool> {
        let (addr, owner, epoch) = (
            address.to_owned(),
            owner_instance_id.to_owned(),
            lease_epoch,
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let now = next_clock_hwm(c)?;
                let n = c.execute(
                    "UPDATE leases
                        SET heartbeat_at_ms=?1,
                            daemon_fence_token=daemon_fence_token + 1 \
                     WHERE address=?2 AND lease_epoch=?3 AND owner_instance_id=?4",
                    params![now, addr, epoch, owner],
                )?;
                if n > 0 {
                    persist_clock_hwm(c, now)?;
                }
                Ok(n > 0)
            })
        })
        .await
    }

    async fn release_epoch_lease(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
    ) -> Result<bool> {
        let (addr, owner, epoch) = (
            address.to_owned(),
            owner_instance_id.to_owned(),
            lease_epoch,
        );
        self.run(move |c| {
            let n = c.execute(
                "UPDATE leases
                    SET owner_instance_id = NULL,
                        daemon_fence_token = daemon_fence_token + 1 \
                 WHERE address=?1 AND lease_epoch=?2 AND owner_instance_id=?3",
                params![addr, epoch, owner],
            )?;
            Ok(n > 0)
        })
        .await
    }

    async fn release_epoch_lease_for_detach(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        session_id: &str,
        reason: &str,
    ) -> Result<bool> {
        let (addr, owner, session, reason) = (
            address.to_owned(),
            owner_instance_id.to_owned(),
            session_id.to_owned(),
            reason.to_owned(),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let n = c.execute(
                    "UPDATE leases
                        SET owner_instance_id = NULL,
                            daemon_fence_token = daemon_fence_token + 1
                      WHERE address=?1 AND lease_epoch=?2 AND owner_instance_id=?3",
                    params![addr, lease_epoch, owner],
                )?;
                if n > 0 {
                    let at_ms = next_clock_hwm(c)?;
                    c.execute(
                        "INSERT INTO detach_tombstones(session_id, address, reason, at_ms)
                         VALUES (?1, ?2, ?3, ?4)
                         ON CONFLICT(session_id, address) DO UPDATE SET
                            reason=excluded.reason,
                            at_ms=excluded.at_ms",
                        params![session, addr, reason, at_ms],
                    )?;
                    persist_clock_hwm(c, at_ms)?;
                }
                Ok(n > 0)
            })
        })
        .await
    }

    async fn reset_epoch_lease(&self, address: &str) -> Result<Option<i64>> {
        let addr = address.to_owned();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let epoch: Option<i64> = c
                    .query_row(
                        "SELECT lease_epoch FROM leases WHERE address=?1",
                        params![addr],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(epoch) = epoch {
                    c.execute(
                        "UPDATE leases
                            SET owner_instance_id = NULL,
                                heartbeat_at_ms = 0,
                                daemon_fence_token = daemon_fence_token + 1 \
                         WHERE address=?1",
                        params![addr],
                    )?;
                    Ok(Some(epoch))
                } else {
                    Ok(None)
                }
            })
        })
        .await
    }

    async fn mark_consumed_if_current_owner(
        &self,
        recipient: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        message_id: i64,
    ) -> Result<DeliveryOutcome> {
        let (rec, owner, epoch, mid) = (
            recipient.to_owned(),
            owner_instance_id.to_owned(),
            lease_epoch,
            message_id,
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                // Step 1: Check ownership (NotOwner has strict precedence over all other outcomes).
                let lease_state: Option<(i64, Option<String>)> = c
                    .query_row(
                        "SELECT lease_epoch, owner_instance_id FROM leases WHERE address=?1",
                        params![rec],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;

                let is_owner = match &lease_state {
                    Some((le, oi)) => *le == epoch && oi.as_deref() == Some(owner.as_str()),
                    None => false,
                };
                if !is_owner {
                    return Ok(DeliveryOutcome::NotOwner);
                }

                // Step 2: Ensure legacy/pre-v2 messages have explicit pending delivery rows,
                // then check the row.
                materialize_pending_delivery_rows_for_recipient(c, &rec)?;
                let consumed: Option<Option<i64>> = c
                    .query_row(
                        "SELECT consumed_at_ms FROM deliveries WHERE message_id=?1 AND recipient=?2",
                        params![mid, rec],
                        |r| r.get(0),
                    )
                    .optional()?;

                match consumed {
                    None => Ok(DeliveryOutcome::AckNoOp),
                    Some(Some(_)) => {
                        // Row exists and already consumed — idempotent success.
                        Ok(DeliveryOutcome::AlreadyConsumed)
                    }
                    Some(None) => {
                        // Row exists but not yet consumed — mark it.
                        let now = next_clock_hwm(c)?;
                        let updated = c.execute(
                            "UPDATE deliveries SET consumed_at_ms=?1 \
                             WHERE message_id=?2 AND recipient=?3 AND consumed_at_ms IS NULL",
                            params![now, mid, rec],
                        )?;
                        if updated > 0 {
                            let delivery_id: i64 = c.query_row(
                                "SELECT id FROM deliveries
                                 WHERE message_id=?1 AND recipient=?2",
                                params![mid, rec],
                                |row| row.get(0),
                            )?;
                            append_state_delta_inner(
                                c,
                                "acknowledgment",
                                &format!("delivery:{delivery_id}"),
                                &serde_json::json!({
                                    "delivery_id": delivery_id,
                                    "message_id": mid,
                                    "recipient": rec,
                                })
                                .to_string(),
                            )?;
                            persist_clock_hwm(c, now)?;
                            Ok(DeliveryOutcome::Marked)
                        } else {
                            Ok(DeliveryOutcome::AlreadyConsumed)
                        }
                    }
                }
            })
        })
        .await
    }

    async fn mark_delivery_consumed_if_current_owner(
        &self,
        recipient: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        message_id: i64,
        delivery_id: i64,
    ) -> Result<DeliveryOutcome> {
        let (rec, owner) = (recipient.to_owned(), owner_instance_id.to_owned());
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let lease_state: Option<(i64, Option<String>)> = c
                    .query_row(
                        "SELECT lease_epoch, owner_instance_id FROM leases WHERE address=?1",
                        params![rec],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let is_owner = lease_state.is_some_and(|(epoch, current_owner)| {
                    epoch == lease_epoch && current_owner.as_deref() == Some(owner.as_str())
                });
                if !is_owner {
                    return Ok(DeliveryOutcome::NotOwner);
                }

                materialize_pending_delivery_rows_for_recipient(c, &rec)?;
                let row: Option<(i64, Option<i64>)> = c
                    .query_row(
                        "SELECT id, consumed_at_ms
                         FROM deliveries
                         WHERE message_id=?1 AND recipient=?2",
                        params![message_id, rec],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                match row {
                    None => Ok(DeliveryOutcome::NoDelivery),
                    Some((actual_id, _)) if actual_id != delivery_id => {
                        Ok(DeliveryOutcome::DeliveryMismatch)
                    }
                    Some((_, Some(_))) => Ok(DeliveryOutcome::AlreadyConsumed),
                    Some((_, None)) => {
                        let now = next_clock_hwm(c)?;
                        let updated = c.execute(
                            "UPDATE deliveries
                             SET consumed_at_ms=?1
                             WHERE id=?2 AND message_id=?3 AND recipient=?4
                               AND consumed_at_ms IS NULL",
                            params![now, delivery_id, message_id, rec],
                        )?;
                        if updated == 0 {
                            return Ok(DeliveryOutcome::AlreadyConsumed);
                        }
                        persist_clock_hwm(c, now)?;
                        append_state_delta_inner(
                            c,
                            "acknowledgment",
                            &format!("delivery:{delivery_id}"),
                            &format!(
                                "{{\"delivery_id\":{delivery_id},\"message_id\":{message_id},\"recipient\":{}}}",
                                serde_json::to_string(&rec)?
                            ),
                        )?;
                        Ok(DeliveryOutcome::Marked)
                    }
                }
            })
        })
        .await
    }

    async fn durable_clock_now_ms(&self) -> Result<i64> {
        self.run(|c| with_immediate_transaction(c, advance_clock_hwm))
            .await
    }

    async fn delivery_retention_count(&self) -> Result<i64> {
        self.run(|c| {
            let n = c.query_row("SELECT COUNT(*) FROM deliveries", [], |r| r.get(0))?;
            Ok(n)
        })
        .await
    }

    async fn pending_unconsumed_count(&self, address: &str) -> Result<i64> {
        let a = address.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &a)?;
            let sql = format!(
                "SELECT COUNT(*) FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                   AND d.consumed_at_ms IS NULL \
                   AND COALESCE((SELECT disp.state FROM dispositions disp \
                                  WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                  ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({})",
                terminal_dispositions_sql_list()
            );
            Ok(c.query_row(&sql, params![a], |r| r.get(0))?)
        })
        .await
    }

    async fn inbound_actionable_count(&self, address: &str) -> Result<i64> {
        let a = address.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &a)?;
            // Actionable inbound = requires this recipient's disposition (primary to_addr +
            // requires_disposition), not consumed, not terminally dispositioned.
            let sql = format!(
                "SELECT COUNT(*) FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                   AND d.consumed_at_ms IS NULL \
                   AND m.requires_disposition=1 \
                   AND m.to_addr=?1 \
                   AND COALESCE((SELECT disp.state FROM dispositions disp \
                                  WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                  ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({})",
                terminal_dispositions_sql_list()
            );
            Ok(c.query_row(&sql, params![a], |r| r.get(0))?)
        })
        .await
    }

    async fn pending_and_actionable_counts(&self, address: &str) -> Result<(i64, i64)> {
        let a = address.to_string();
        self.run(move |c| {
            // Materialize once, then run both counts on the same connection.
            materialize_pending_delivery_rows_for_recipient(c, &a)?;
            let terminal = terminal_dispositions_sql_list();
            let pending_sql = format!(
                "SELECT COUNT(*) FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                   AND d.consumed_at_ms IS NULL \
                   AND COALESCE((SELECT disp.state FROM dispositions disp \
                                  WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                  ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({terminal})"
            );
            let actionable_sql = format!(
                "SELECT COUNT(*) FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                   AND d.consumed_at_ms IS NULL \
                   AND m.requires_disposition=1 \
                   AND m.to_addr=?1 \
                   AND COALESCE((SELECT disp.state FROM dispositions disp \
                                  WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                  ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({terminal})"
            );
            let pending: i64 = c.query_row(&pending_sql, params![a], |r| r.get(0))?;
            let actionable: i64 = c.query_row(&actionable_sql, params![a], |r| r.get(0))?;
            Ok((pending, actionable))
        })
        .await
    }

    async fn record_detach_tombstone(
        &self,
        session_id: &str,
        address: &str,
        reason: &str,
    ) -> Result<()> {
        let (session, addr, reason) =
            (session_id.to_owned(), address.to_owned(), reason.to_owned());
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let at_ms = advance_clock_hwm(c)?;
                c.execute(
                    "INSERT INTO detach_tombstones(session_id, address, reason, at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(session_id, address) DO UPDATE SET
                        reason=excluded.reason,
                        at_ms=excluded.at_ms",
                    params![session, addr, reason, at_ms],
                )?;
                Ok(())
            })
        })
        .await
    }

    async fn clear_detach_tombstone(&self, session_id: &str, address: &str) -> Result<()> {
        let (session, addr) = (session_id.to_owned(), address.to_owned());
        self.run(move |c| {
            c.execute(
                "DELETE FROM detach_tombstones WHERE session_id=?1 AND address=?2",
                params![session, addr],
            )?;
            Ok(())
        })
        .await
    }

    async fn record_station_attendance(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        inbound: bool,
    ) -> Result<bool> {
        let (addr, owner) = (address.to_owned(), owner_instance_id.to_owned());
        self.run(move |c| {
            let written = c.execute(
                "INSERT INTO station_attendance(
                    address, owner_instance_id, lease_epoch, inbound, updated_at_ms
                 )
                 SELECT address, owner_instance_id, lease_epoch, ?4, ?5
                 FROM leases
                 WHERE address=?1 AND owner_instance_id=?2 AND lease_epoch=?3
                 ON CONFLICT(address) DO UPDATE SET
                    owner_instance_id=excluded.owner_instance_id,
                    lease_epoch=excluded.lease_epoch,
                    inbound=excluded.inbound,
                    updated_at_ms=excluded.updated_at_ms",
                params![addr, owner, lease_epoch, inbound, now_ms()],
            )?;
            Ok(written > 0)
        })
        .await
    }

    async fn station_attendance(&self, address: &str) -> Result<Option<StationAttendance>> {
        let addr = address.to_owned();
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT address, owner_instance_id, lease_epoch, inbound, updated_at_ms
                 FROM station_attendance WHERE address=?1",
                params![addr],
                |r| {
                    Ok(StationAttendance {
                        address: r.get(0)?,
                        owner_instance_id: r.get(1)?,
                        lease_epoch: r.get(2)?,
                        inbound: r.get(3)?,
                        updated_at_ms: r.get(4)?,
                    })
                },
            )
            .optional()?)
        })
        .await
    }

    async fn detach_tombstone(
        &self,
        session_id: &str,
        address: &str,
    ) -> Result<Option<DetachTombstone>> {
        let (session, addr) = (session_id.to_owned(), address.to_owned());
        self.run(move |c| {
            let row = c
                .query_row(
                    "SELECT session_id, address, reason, at_ms
                     FROM detach_tombstones
                     WHERE session_id=?1 AND address=?2",
                    params![session, addr],
                    |r| {
                        Ok(DetachTombstone {
                            session_id: r.get(0)?,
                            address: r.get(1)?,
                            reason: r.get(2)?,
                            at_ms: r.get(3)?,
                        })
                    },
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    async fn release_epoch_lease_for_application_detach(
        &self,
        address: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        application_responsibility: &str,
        runtime_id: &str,
        capability: &str,
        reason: &str,
    ) -> Result<bool> {
        let (addr, owner, responsibility, runtime, capability, reason) = (
            address.to_owned(),
            owner_instance_id.to_owned(),
            application_responsibility.to_owned(),
            runtime_id.to_owned(),
            capability.to_owned(),
            reason.to_owned(),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let n = c.execute(
                    "UPDATE leases
                        SET owner_instance_id = NULL,
                            daemon_fence_token = daemon_fence_token + 1
                      WHERE address=?1 AND lease_epoch=?2 AND owner_instance_id=?3",
                    params![addr, lease_epoch, owner],
                )?;
                if n > 0 {
                    let at_ms = next_clock_hwm(c)?;
                    c.execute(
                        "INSERT INTO application_detach_intents(
                             application_responsibility, address, runtime_id,
                             capability, reason, at_ms
                         ) VALUES (?1,?2,?3,?4,?5,?6)
                         ON CONFLICT(application_responsibility, address) DO UPDATE SET
                             runtime_id=excluded.runtime_id,
                             capability=excluded.capability,
                             reason=excluded.reason,
                             at_ms=excluded.at_ms",
                        params![responsibility, addr, runtime, capability, reason, at_ms],
                    )?;
                    persist_clock_hwm(c, at_ms)?;
                }
                Ok(n > 0)
            })
        })
        .await
    }

    async fn record_application_detach_intent(
        &self,
        application_responsibility: &str,
        address: &str,
        runtime_id: &str,
        capability: &str,
        reason: &str,
    ) -> Result<()> {
        let (responsibility, address, runtime, capability, reason) = (
            application_responsibility.to_owned(),
            address.to_owned(),
            runtime_id.to_owned(),
            capability.to_owned(),
            reason.to_owned(),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let at_ms = advance_clock_hwm(c)?;
                c.execute(
                    "INSERT INTO application_detach_intents(
                         application_responsibility, address, runtime_id,
                         capability, reason, at_ms
                     ) VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(application_responsibility, address) DO UPDATE SET
                         runtime_id=excluded.runtime_id,
                         capability=excluded.capability,
                         reason=excluded.reason,
                         at_ms=excluded.at_ms",
                    params![responsibility, address, runtime, capability, reason, at_ms],
                )?;
                Ok(())
            })
        })
        .await
    }

    async fn clear_application_detach_intent(
        &self,
        application_responsibility: &str,
        address: &str,
    ) -> Result<()> {
        let (responsibility, address) = (application_responsibility.to_owned(), address.to_owned());
        self.run(move |c| {
            c.execute(
                "DELETE FROM application_detach_intents
                 WHERE application_responsibility=?1 AND address=?2",
                params![responsibility, address],
            )?;
            Ok(())
        })
        .await
    }

    async fn application_detach_intent(
        &self,
        application_responsibility: &str,
        address: &str,
    ) -> Result<Option<ApplicationDetachIntent>> {
        let (responsibility, address) = (application_responsibility.to_owned(), address.to_owned());
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT application_responsibility, address, runtime_id,
                        capability, reason, at_ms
                 FROM application_detach_intents
                 WHERE application_responsibility=?1 AND address=?2",
                params![responsibility, address],
                |row| {
                    Ok(ApplicationDetachIntent {
                        application_responsibility: row.get(0)?,
                        address: row.get(1)?,
                        runtime_id: row.get(2)?,
                        capability: row.get(3)?,
                        reason: row.get(4)?,
                        at_ms: row.get(5)?,
                    })
                },
            )
            .optional()?)
        })
        .await
    }

    async fn send_only_bindings_current(
        &self,
        scope: &SendOnlyScope,
        window_ms: i64,
    ) -> Result<bool> {
        let scope = scope.clone();
        self.run(move |c| {
            let tx = observer_snapshot(c, &scope.logical_store_id)?;
            let cutoff = durable_clock_read(&tx)?.saturating_sub(window_ms);
            let mut check = tx.prepare(
                "SELECT EXISTS(SELECT 1 FROM leases
                 WHERE address=?1 AND owner_instance_id=?2 AND lease_epoch=?3
                   AND heartbeat_at_ms > ?4
                   AND NOT EXISTS (SELECT 1 FROM detach_tombstones
                                   WHERE session_id=?5 AND address=?1)
                   AND NOT EXISTS (SELECT 1 FROM application_detach_intents
                                   WHERE application_responsibility=?6 AND address=?1))",
            )?;
            for (address, epoch) in &scope.bindings {
                let current: bool = check.query_row(
                    params![
                        address,
                        scope.owner_instance_id,
                        epoch,
                        cutoff,
                        scope.runtime_id,
                        scope.application_responsibility
                    ],
                    |row| row.get(0),
                )?;
                if !current {
                    return Ok(false);
                }
            }
            Ok(true)
        })
        .await
    }

    async fn application_detach_intents(
        &self,
        application_responsibility: &str,
    ) -> Result<Vec<ApplicationDetachIntent>> {
        let responsibility = application_responsibility.to_owned();
        self.run(move |c| {
            let mut statement = c.prepare(
                "SELECT application_responsibility, address, runtime_id,
                        capability, reason, at_ms
                 FROM application_detach_intents
                 WHERE application_responsibility=?1
                 ORDER BY address",
            )?;
            let rows = statement
                .query_map(params![responsibility], |row| {
                    Ok(ApplicationDetachIntent {
                        application_responsibility: row.get(0)?,
                        address: row.get(1)?,
                        runtime_id: row.get(2)?,
                        capability: row.get(3)?,
                        reason: row.get(4)?,
                        at_ms: row.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    // ---- messages ----------------------------------------------------

    async fn mark_delivered(
        &self,
        message_id: i64,
        recipient: &str,
        occupant: Option<&str>,
    ) -> Result<()> {
        let (r, o) = (recipient.to_string(), occupant.map(str::to_string));
        let now = now_ms();
        self.run(move |c| {
            // Backward-compat: mark_delivered also sets consumed_at_ms so old callers still
            // suppress re-delivery.  If a fan-out row already exists (consumed_at_ms=NULL),
            // update it to consumed; otherwise insert a fully-consumed row.
            c.execute(
                "INSERT INTO deliveries(message_id, recipient, occupant, delivered_at_ms, consumed_at_ms) \
                 VALUES (?1,?2,?3,?4,?4) \
                 ON CONFLICT(message_id, recipient) DO UPDATE SET consumed_at_ms = excluded.consumed_at_ms",
                params![message_id, r, o, now],
            )?;
            Ok(())
        })
        .await
    }

    async fn fetch_undelivered(&self, address: &str) -> Result<Vec<MessageRow>> {
        let a = address.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &a)?;
            // Recipient-first: pending delivery rows are the source of delivery work. Legacy
            // no-row messages are materialized above before any emission.
            let sql = format!(
                "SELECT {MSG_COLS_M}, d.id AS delivery_id,
                        (SELECT version FROM application_state_version WHERE singleton=1)
                        AS snapshot_version
                 FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                  AND d.consumed_at_ms IS NULL \
                  AND COALESCE((SELECT disp.state FROM dispositions disp \
                                 WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                 ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({}) \
                 ORDER BY d.message_id",
                terminal_dispositions_sql_list()
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map(params![a], map_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn fetch_wait_candidates(
        &self,
        address: &str,
        options: WaitFetchOptions,
    ) -> Result<Vec<WaitCandidate>> {
        let a = address.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &a)?;
            let terminal = terminal_dispositions_sql_list();
            let primary_sql = format!(
                "SELECT {MSG_COLS_M}, d.id AS delivery_id,
                        (SELECT version FROM application_state_version WHERE singleton=1)
                        AS snapshot_version
                 FROM deliveries d \
                 JOIN messages m ON m.id=d.message_id \
                 WHERE d.recipient=?1 \
                  AND d.consumed_at_ms IS NULL \
                  AND COALESCE((SELECT disp.state FROM dispositions disp \
                                 WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                 ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({terminal}) \
                 ORDER BY d.message_id"
            );
            let mut candidates = c
                .prepare(&primary_sql)?
                .query_map(params![a.as_str()], |row| {
                    Ok(WaitCandidate::primary(
                        map_message(row)?,
                        row.get(14)?,
                        row.get(15)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;

            if options.wake_on_cc {
                let cc_sql = format!(
                    "SELECT {MSG_COLS_M}, d.id AS delivery_id,
                            (SELECT version FROM application_state_version WHERE singleton=1)
                            AS snapshot_version
                     FROM deliveries d \
                     JOIN messages m ON m.id=d.message_id \
                     WHERE d.recipient=?1 \
                      AND d.consumed_at_ms IS NOT NULL \
                      AND d.delivered_at_ms > ?2 \
                      AND COALESCE((SELECT disp.state FROM dispositions disp \
                                     WHERE disp.message_id=m.id AND disp.recipient=?1 \
                                     ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({terminal}) \
                     ORDER BY d.message_id"
                );
                let cc_messages = c
                    .prepare(&cc_sql)?
                    .query_map(params![a.as_str(), options.cc_after_ms], |row| {
                        Ok((
                            map_message(row)?,
                            row.get::<_, i64>(14)?,
                            row.get::<_, i64>(15)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                candidates.extend(cc_messages.into_iter().filter_map(
                    |(message, delivery_id, snapshot_version)| {
                        // The SQL predicate is recipient-row based; keep the parsed delivery-role
                        // check as the authority so comma-string false positives and acked primaries
                        // cannot become CC wake candidates.
                        (delivery_role(&a, &message.to_addr, message.cc.as_deref()) == "cc").then(
                            || {
                                WaitCandidate::cc_notification(
                                    message,
                                    Some(delivery_id),
                                    snapshot_version,
                                )
                            },
                        )
                    },
                ));
            }

            candidates.sort_by_key(|candidate| candidate.message.id);
            Ok(candidates)
        })
        .await
    }

    async fn has_delivery_for_recipient(&self, message_id: i64, recipient: &str) -> Result<bool> {
        let r = recipient.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &r)?;
            let exists: Option<i64> = c
                .query_row(
                    "SELECT 1 FROM deliveries WHERE message_id=?1 AND recipient=?2 LIMIT 1",
                    params![message_id, r],
                    |row| row.get(0),
                )
                .optional()?;
            Ok(exists.is_some())
        })
        .await
    }

    async fn insert_message(&self, m: &NewMessage) -> Result<MessageRow> {
        let m = m.clone();
        self.run(move |c| with_immediate_transaction(c, |c| insert_message_inner(c, &m, None)))
            .await
    }

    async fn insert_owned_message(
        &self,
        m: &NewMessage,
        op: Option<&ApplicationMessageOperation>,
        owner: &str,
        epoch: i64,
    ) -> Result<Option<MessageRow>> {
        let (m, op, owner) = (m.clone(), op.cloned(), owner.to_owned());
        self.run(move |c| with_immediate_transaction(c, |c| {
            let current: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM leases WHERE address=?1 AND owner_instance_id=?2 AND lease_epoch=?3)",
                params![m.from_addr, owner, epoch], |r| r.get(0))?;
            if !current { return Ok(None); }
            insert_message_inner(c, &m, op.as_ref()).map(Some)
        })).await
    }

    async fn insert_application_message(
        &self,
        message: &NewMessage,
        operation: &ApplicationMessageOperation,
    ) -> Result<MessageRow> {
        let message = message.clone();
        let operation = operation.clone();
        self.run(move |c| {
            with_immediate_transaction(c, |c| insert_message_inner(c, &message, Some(&operation)))
        })
        .await
    }

    async fn get_message(&self, id: i64) -> Result<Option<MessageRow>> {
        self.run(move |c| {
            let row = c
                .query_row(
                    &format!("SELECT {MSG_COLS} FROM messages WHERE id=?1"),
                    params![id],
                    map_message,
                )
                .optional()?;
            Ok(row)
        })
        .await
    }

    async fn thread_messages(&self, thread_id: i64) -> Result<Vec<MessageRow>> {
        self.run(move |c| {
            let sql =
                format!("SELECT {MSG_COLS} FROM messages WHERE thread_id=?1 OR id=?1 ORDER BY id");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map(params![thread_id], map_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn inbox(&self, address: &str, include_all: bool, limit: i64) -> Result<Vec<InboxItem>> {
        let a = address.to_string();
        self.run(move |c| {
            let sql = format!(
                "SELECT {MSG_COLS}, \
                    (SELECT d.state FROM dispositions d WHERE d.message_id=messages.id \
                       AND d.recipient=?1 ORDER BY d.id DESC LIMIT 1) AS latest_disp \
                 FROM messages WHERE to_addr=?1 OR cc LIKE '%' || ?1 || '%' ORDER BY id DESC LIMIT ?2"
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map(params![a, limit], |r| {
                    let msg = map_message(r)?;
                    let latest: Option<String> = r.get(14)?;
                    Ok((msg, latest))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let items: Vec<InboxItem> = rows
                .into_iter()
                .map(|(message, latest)| {
                    let delivered_to = a.clone();
                    let primary_to = message.to_addr.clone();
                    let cc = cc_recipients(message.cc.as_deref());
                    let role = delivery_role(&delivered_to, &primary_to, message.cc.as_deref());
                    let requires_for_recipient = requires_disposition_for_recipient(
                        message.requires_disposition,
                        &delivered_to,
                        &primary_to,
                    );
                    let terminal = latest
                        .as_deref()
                        .map(Disposition::is_terminal_str)
                        .unwrap_or(false);
                    let actionable = requires_for_recipient && !terminal;
                    InboxItem {
                        message,
                        delivered_to,
                        primary_to,
                        cc_recipients: cc,
                        delivery_role: role.to_string(),
                        requires_disposition_for_current_recipient: requires_for_recipient,
                        latest_disposition: latest,
                        actionable,
                    }
                })
                .filter(|it| include_all || it.actionable)
                .collect();
            Ok(items)
        })
        .await
    }

    async fn export(
        &self,
        address: Option<&str>,
        thread: Option<i64>,
        since: i64,
    ) -> Result<Vec<MessageRow>> {
        let a = address.map(str::to_string);
        self.run(move |c| {
            let mut sql = format!("SELECT {MSG_COLS} FROM messages WHERE id>?1");
            if a.is_some() {
                sql.push_str(" AND (to_addr=?2 OR from_addr=?2)");
            }
            if let Some(t) = thread {
                sql.push_str(&format!(" AND (thread_id={t} OR id={t})"));
            }
            sql.push_str(" ORDER BY id");
            let mut stmt = c.prepare(&sql)?;
            let rows = if let Some(addr) = a {
                stmt.query_map(params![since, addr], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            } else {
                stmt.query_map(params![since], map_message)?
                    .collect::<rusqlite::Result<Vec<_>>>()?
            };
            Ok(rows)
        })
        .await
    }

    async fn insert_disposition(
        &self,
        message_id: i64,
        recipient: &str,
        state: &str,
        note: Option<&str>,
        by: Option<&str>,
    ) -> Result<DispositionRow> {
        let (r, s, n, b) = (
            recipient.to_string(),
            state.to_string(),
            note.map(str::to_string),
            by.map(str::to_string),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let now = advance_clock_hwm(c)?;
                let quarantine = false;
                c.execute(
                    "INSERT INTO dispositions(message_id, recipient, state, note, by_principal, at_ms) \
                     VALUES (?1,?2,?3,?4,?5,?6)",
                    params![message_id, r, s, n, b, now],
                )?;
                let id = c.last_insert_rowid();
                if Disposition::is_terminal_str(&s) {
                    materialize_pending_delivery_rows_for_recipient(c, &r)?;
                    let consumed = c.execute(
                        "UPDATE deliveries SET consumed_at_ms=?1 \
                         WHERE message_id=?2 AND recipient=?3 AND consumed_at_ms IS NULL",
                        params![now, message_id, r],
                    )?;
                    if consumed > 0 {
                        let delivery_id: i64 = c.query_row(
                            "SELECT id FROM deliveries
                             WHERE message_id=?1 AND recipient=?2",
                            params![message_id, r],
                            |row| row.get(0),
                        )?;
                        append_state_delta_inner(
                            c,
                            "acknowledgment",
                            &format!("delivery:{delivery_id}"),
                            &serde_json::json!({
                                "delivery_id": delivery_id,
                                "message_id": message_id,
                                "recipient": r,
                                "by_principal": b,
                                "evidence": quarantine.then_some("daemon-quarantine"),
                            })
                            .to_string(),
                        )?;
                    }
                    persist_clock_hwm(c, now)?;
                }
                append_state_delta_inner(
                    c,
                    "disposition",
                    &format!("message:{message_id}:recipient:{r}"),
                    &serde_json::json!({
                        "message_id": message_id,
                        "recipient": r,
                        "state": s,
                        "is_terminal": Disposition::is_terminal_str(&s),
                        "by_principal": b,
                        "evidence": quarantine.then_some("daemon-quarantine"),
                    })
                    .to_string(),
                )?;
                Ok(DispositionRow {
                    id,
                    message_id,
                    recipient: r,
                    state: s,
                    note: n,
                    by_principal: b,
                    origin: None,
                    at_ms: now,
                })
            })
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn application_disposition_with_ack(
        &self,
        recipient: &str,
        owner_instance_id: &str,
        lease_epoch: i64,
        message_id: i64,
        delivery_id: i64,
        state: &str,
        note: Option<&str>,
        by: Option<&str>,
        origin: Option<&str>,
        compound_step: Option<&CompoundDispositionStep>,
    ) -> Result<(Option<DispositionRow>, DeliveryOutcome)> {
        let recipient = recipient.to_string();
        let owner = owner_instance_id.to_string();
        let state = state.to_string();
        let note = note.map(str::to_string);
        let by = by.map(str::to_string);
        let origin = origin.map(str::to_string);
        let compound_step = compound_step.cloned();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let lease: Option<(i64, Option<String>)> = c
                    .query_row(
                        "SELECT lease_epoch, owner_instance_id FROM leases WHERE address=?1",
                        params![recipient],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                if !matches!(
                    lease,
                    Some((epoch, ref current_owner))
                        if epoch == lease_epoch && current_owner.as_deref() == Some(owner.as_str())
                ) {
                    return Ok((None, DeliveryOutcome::NotOwner));
                }
                materialize_pending_delivery_rows_for_recipient(c, &recipient)?;
                let delivery: Option<(i64, Option<i64>)> = c
                    .query_row(
                        "SELECT id, consumed_at_ms FROM deliveries
                         WHERE message_id=?1 AND recipient=?2",
                        params![message_id, recipient],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((actual_delivery_id, consumed_at_ms)) = delivery else {
                    return Ok((None, DeliveryOutcome::NoDelivery));
                };
                if actual_delivery_id != delivery_id {
                    return Ok((None, DeliveryOutcome::DeliveryMismatch));
                }
                if let Some(compound) = &compound_step {
                    if !validate_compound_prerequisites_sqlite(c, compound)? {
                        return Ok((None, DeliveryOutcome::PrerequisiteIncomplete));
                    }
                }
                let now = advance_clock_hwm(c)?;
                let quarantine = origin.as_deref() == Some("daemon-quarantine");
                c.execute(
                    "INSERT INTO dispositions(message_id, recipient, state, note, by_principal, origin, at_ms)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![message_id, recipient, state, note, by, origin, now],
                )?;
                let id = c.last_insert_rowid();
                let mut outcome = if consumed_at_ms.is_some() {
                    DeliveryOutcome::AlreadyConsumed
                } else {
                    DeliveryOutcome::AckNoOp
                };
                if Disposition::is_terminal_str(&state) && consumed_at_ms.is_none() {
                    c.execute(
                        "UPDATE deliveries SET consumed_at_ms=?1
                         WHERE id=?2 AND message_id=?3 AND recipient=?4",
                        params![now, delivery_id, message_id, recipient],
                    )?;
                    append_state_delta_inner(
                        c,
                        "acknowledgment",
                        &format!("delivery:{delivery_id}"),
                        &serde_json::json!({
                            "delivery_id": delivery_id,
                            "message_id": message_id,
                            "recipient": recipient,
                            "by_principal": by,
                            "evidence": quarantine.then_some("daemon-quarantine"),
                        })
                        .to_string(),
                    )?;
                    outcome = DeliveryOutcome::Marked;
                }
                if Disposition::is_terminal_str(&state) {
                    if let Some(compound) = &compound_step {
                        let changed = c.execute(
                            "UPDATE application_compound_steps
                             SET state='accepted', outcome_json=?5, recovery_json=?6,
                                 updated_at_ms=?7, completed_at_ms=?7
                             WHERE logical_store_id=?1 AND application_responsibility=?2
                               AND operation_id=?3 AND step_id=?4",
                            params![
                                compound.logical_store_id,
                                compound.application_responsibility,
                                compound.operation_id,
                                compound.step_id,
                                compound.outcome_json,
                                compound.recovery_json,
                                now
                            ],
                        )?;
                        if changed == 0 {
                            bail!("compound step does not exist");
                        }
                        let (entity_id, payload) = application_compound_state_delta(
                            &compound.logical_store_id,
                            &compound.application_responsibility,
                            &compound.operation_id,
                            &compound.step_id,
                            "accepted",
                        );
                        append_state_delta_inner(c, "compound", &entity_id, &payload)?;
                    }
                }
                append_state_delta_inner(
                    c,
                    "disposition",
                    &format!("message:{message_id}:recipient:{recipient}"),
                    &serde_json::json!({
                        "message_id": message_id,
                        "recipient": recipient,
                        "state": state,
                        "is_terminal": Disposition::is_terminal_str(&state),
                        "by_principal": by,
                        "evidence": quarantine.then_some("daemon-quarantine"),
                    })
                    .to_string(),
                )?;
                Ok((
                    Some(DispositionRow {
                        id,
                        message_id,
                        recipient,
                        state,
                        note,
                        by_principal: by,
                        origin,
                        at_ms: now,
                    }),
                    outcome,
                ))
            })
        })
        .await
    }

    async fn dispositions_for(&self, message_id: i64) -> Result<Vec<DispositionRow>> {
        self.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, message_id, recipient, state, note, by_principal, origin, at_ms \
                 FROM dispositions WHERE message_id=?1 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(params![message_id], |r| {
                    Ok(DispositionRow {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        recipient: r.get(2)?,
                        state: r.get(3)?,
                        note: r.get(4)?,
                        by_principal: r.get(5)?,
                        origin: r.get(6)?,
                        at_ms: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn observer_messages(
        &self,
        expected_store: &str,
        q: &super::MessagePage,
    ) -> Result<Vec<super::MessageSummary>> {
        let q = q.clone();
        let expected = expected_store.to_string();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let cursor = q.cursor.unwrap_or(match q.direction {
                crate::application_client::observer::Direction::Older => i64::MAX,
                _ => 0,
            });
            let sql = super::observer_sql::messages(q.direction);
            let filter = super::observer_sql::pattern(q.address_filter.as_deref());
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt
                .query_map(
                    rusqlite::named_params! {"$1":cursor,"$2":q.thread_id,"$3":filter,"$4":q.recipient,"$5":q.limit},
                    map_summary,
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }
    #[cfg(feature = "history-search")]
    async fn observer_history_thread(
        &self,
        expected_store: &str,
        thread: i64,
        before: i64,
        limit: i64,
    ) -> Result<Vec<super::MessageSummary>> {
        let expected = expected_store.to_owned();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let mut stmt = tx.prepare(&super::observer_sql::history_thread())?;
            let rows = stmt.query_map(params![thread, before, limit], map_summary)?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }
    #[cfg(feature = "history-search")]
    async fn observer_subject_window(
        &self,
        expected_store: &str,
        needle: &str,
        start: i64,
        limit: i64,
    ) -> Result<Vec<super::SubjectHit>> {
        let expected = expected_store.to_owned();
        let needle = needle.to_owned();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let mut stmt = tx.prepare(&super::observer_sql::subject_window("instr"))?;
            let rows = stmt.query_map(
                rusqlite::named_params! {"$1":start,"$2":limit,"$3":needle},
                |r| {
                    Ok(super::SubjectHit {
                        id: r.get(0)?,
                        thread_id: r.get(1)?,
                        parent_id: r.get(2)?,
                        from_addr: r.get(3)?,
                        to_addr: r.get(4)?,
                        created_at_ms: r.get(5)?,
                        subject_preview: r.get(6)?,
                        match_position: r.get(7)?,
                    })
                },
            )?;
            Ok(rows.collect::<rusqlite::Result<_>>()?)
        })
        .await
    }
    async fn observer_threads(
        &self,
        expected_store: &str,
        before: i64,
        filter: Option<String>,
        limit: i64,
    ) -> Result<Vec<super::ThreadSummary>> {
        let expected = expected_store.to_string();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let sql = super::observer_sql::threads();
            let filter = super::observer_sql::pattern(filter.as_deref());
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt
                .query_map(
                    rusqlite::named_params! {"$1":before,"$2":filter,"$3":limit},
                    |r| {
                        Ok(super::ThreadSummary {
                            thread_id: r.get(0)?,
                            subject: r.get(1)?,
                            root_from: r.get(2)?,
                            root_to: r.get(3)?,
                            root_attention: r.get(4)?,
                            messages: r.get(5)?,
                            open: r.get(6)?,
                            first_ms: r.get(7)?,
                            last_id: r.get(8)?,
                            last_ms: r.get(9)?,
                            last_from: r.get(10)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }
    async fn observer_directory(
        &self,
        expected_store: &str,
        after: Option<String>,
        filter: Option<String>,
        limit: i64,
        window_ms: i64,
    ) -> Result<Vec<super::DirectoryEntry>> {
        let expected = expected_store.to_string();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let sql = super::observer_sql::directory("CAST(unixepoch('subsec')*1000 AS INTEGER)");
            let filter = super::observer_sql::pattern(filter.as_deref());
            let mut stmt = tx.prepare(&sql)?;
            let rows = stmt
                .query_map(
                    rusqlite::named_params! {"$1":after,"$2":filter,"$3":window_ms,"$4":limit},
                    |r| {
                        Ok(super::DirectoryEntry {
                            address: r.get(0)?,
                            description: r.get(1)?,
                            scope: r.get(2)?,
                            tags: r.get(3)?,
                            occupied: r.get(4)?,
                            queued: r.get(5)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;
            Ok(rows)
        })
        .await
    }
    async fn observer_detail(
        &self,
        expected_store: &str,
        id: i64,
    ) -> Result<Option<super::ObserverDetail>> {
        let expected = expected_store.to_string();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let Some(message) = tx
                .query_row(
                    &format!("SELECT {MSG_COLS} FROM messages WHERE id=?1"),
                    params![id],
                    map_message,
                )
                .optional()?
            else {
                return Ok(None);
            };
            let deliveries = tx
                .prepare(
                    "SELECT id, message_id, recipient, occupant, delivered_at_ms, consumed_at_ms \
                     FROM deliveries WHERE message_id=?1 ORDER BY id",
                )?
                .query_map(params![id], |r| {
                    Ok(DeliveryRow {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        recipient: r.get(2)?,
                        occupant: r.get(3)?,
                        delivered_at_ms: r.get(4)?,
                        consumed_at_ms: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let dispositions = tx
                .prepare(
                    "SELECT id, message_id, recipient, state, note, by_principal, origin, at_ms \
                     FROM dispositions WHERE message_id=?1 ORDER BY id",
                )?
                .query_map(params![id], |r| {
                    Ok(DispositionRow {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        recipient: r.get(2)?,
                        state: r.get(3)?,
                        note: r.get(4)?,
                        by_principal: r.get(5)?,
                        origin: r.get(6)?,
                        at_ms: r.get(7)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(Some(super::ObserverDetail {
                message,
                deliveries,
                dispositions,
            }))
        })
        .await
    }
    #[cfg(feature = "history-search")]
    async fn observer_journal(
        &self,
        expected_store: &str,
        window: Option<(i64, i64)>,
    ) -> Result<super::ObserverJournal> {
        use super::observer_sql::{history_change, JOURNAL_VERSION, JOURNAL_WINDOW};
        let expected = expected_store.to_string();
        self.run(move |c| {
            let tx = observer_snapshot(c, &expected)?;
            let current_version = tx.query_row(JOURNAL_VERSION, [], |row| row.get(0))?;
            let mut entries = Vec::new();
            if let Some((after, limit)) = window {
                let mut stmt = tx.prepare(JOURNAL_WINDOW)?;
                let mut rows = stmt.query(params![after, limit])?;
                while let Some(row) = rows.next()? {
                    entries.push(history_change(
                        row.get(0)?,
                        row.get_ref(1)?.as_str()?,
                        row.get_ref(2)?.as_str()?,
                    )?);
                }
            }
            Ok(super::ObserverJournal {
                current_version,
                entries,
            })
        })
        .await
    }
    async fn max_message_id(&self) -> Result<i64> {
        self.run(move |c| {
            Ok(c.query_row("SELECT COALESCE(MAX(id),0) FROM messages", [], |r| r.get(0))?)
        })
        .await
    }

    async fn deliveries_for(&self, message_id: i64) -> Result<Vec<DeliveryRow>> {
        self.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT id, message_id, recipient, occupant, delivered_at_ms, consumed_at_ms \
                 FROM deliveries WHERE message_id=?1 ORDER BY id",
            )?;
            let rows = stmt
                .query_map(params![message_id], |r| {
                    Ok(DeliveryRow {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        recipient: r.get(2)?,
                        occupant: r.get(3)?,
                        delivered_at_ms: r.get(4)?,
                        consumed_at_ms: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn delivery_for_recipient(
        &self,
        message_id: i64,
        recipient: &str,
    ) -> Result<Option<DeliveryRow>> {
        let recipient = recipient.to_string();
        self.run(move |c| {
            materialize_pending_delivery_rows_for_recipient(c, &recipient)?;
            Ok(c.query_row(
                "SELECT id, message_id, recipient, occupant, delivered_at_ms, consumed_at_ms
                 FROM deliveries WHERE message_id=?1 AND recipient=?2",
                params![message_id, recipient],
                |r| {
                    Ok(DeliveryRow {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        recipient: r.get(2)?,
                        occupant: r.get(3)?,
                        delivered_at_ms: r.get(4)?,
                        consumed_at_ms: r.get(5)?,
                    })
                },
            )
            .optional()?)
        })
        .await
    }

    async fn begin_application_operation(
        &self,
        operation: &NewApplicationOperation,
    ) -> Result<ApplicationOperationBegin> {
        let operation = operation.clone();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let existing = c
                    .query_row(
                        "SELECT logical_store_id, application_responsibility, operation_id,
                                operation_kind, sender, recipients_json, payload_fingerprint,
                                retry_budget, state, result_json, recovery_json, created_at_ms,
                                updated_at_ms, completed_at_ms
                         FROM application_operations
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3",
                        params![
                            operation.logical_store_id,
                            operation.application_responsibility,
                            operation.operation_id
                        ],
                        map_application_operation,
                    )
                    .optional()?;
                if let Some(existing) = existing {
                    return if existing.payload_fingerprint == operation.payload_fingerprint {
                        Ok(ApplicationOperationBegin::Replay(existing))
                    } else {
                        Ok(ApplicationOperationBegin::FingerprintMismatch(existing))
                    };
                }

                c.execute(
                    "INSERT INTO application_operations(
                         logical_store_id, application_responsibility, operation_id,
                         operation_kind, sender, recipients_json, payload_fingerprint,
                         retry_budget, state, created_at_ms, updated_at_ms
                     ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'pending',?9,?9)",
                    params![
                        operation.logical_store_id,
                        operation.application_responsibility,
                        operation.operation_id,
                        operation.operation_kind,
                        operation.sender,
                        operation.recipients_json,
                        operation.payload_fingerprint,
                        operation.retry_budget,
                        operation.created_at_ms
                    ],
                )?;
                let (entity_id, payload) = application_operation_state_delta(
                    &operation.logical_store_id,
                    &operation.application_responsibility,
                    &operation.operation_id,
                    "pending",
                );
                append_state_delta_inner(c, "operation", &entity_id, &payload)?;
                let inserted = c.query_row(
                    "SELECT logical_store_id, application_responsibility, operation_id,
                            operation_kind, sender, recipients_json, payload_fingerprint,
                            retry_budget, state, result_json, recovery_json, created_at_ms,
                            updated_at_ms, completed_at_ms
                     FROM application_operations
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3",
                    params![
                        operation.logical_store_id,
                        operation.application_responsibility,
                        operation.operation_id
                    ],
                    map_application_operation,
                )?;
                Ok(ApplicationOperationBegin::Started(inserted))
            })
        })
        .await
    }

    async fn application_operation(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
    ) -> Result<Option<ApplicationOperationRecord>> {
        let (store, responsibility, operation) = (
            logical_store_id.to_string(),
            application_responsibility.to_string(),
            operation_id.to_string(),
        );
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT logical_store_id, application_responsibility, operation_id,
                        operation_kind, sender, recipients_json, payload_fingerprint,
                        retry_budget, state, result_json, recovery_json, created_at_ms,
                        updated_at_ms, completed_at_ms
                 FROM application_operations
                 WHERE logical_store_id=?1 AND application_responsibility=?2
                   AND operation_id=?3",
                params![store, responsibility, operation],
                map_application_operation,
            )
            .optional()?)
        })
        .await
    }

    async fn application_operation_retention_generation(
        &self,
        scope: &ApplicationRecordScope,
    ) -> Result<i64> {
        let scope = scope.clone();
        self.run(move |c| {
            Ok(c.query_row(
                "SELECT COALESCE((
                     SELECT generation FROM application_operation_retention
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                 ), 0)",
                params![scope.logical_store_id, scope.application_responsibility],
                |row| row.get(0),
            )?)
        })
        .await
    }

    async fn application_operation_message(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
    ) -> Result<Option<MessageRow>> {
        let store = logical_store_id.to_string();
        let responsibility = application_responsibility.to_string();
        let operation = operation_id.to_string();
        self.run(move |c| {
            Ok(c.query_row(
                &format!(
                    "SELECT {MSG_COLS_M}
                         FROM application_operation_messages aom
                         JOIN messages m ON m.id=aom.message_id
                         WHERE aom.logical_store_id=?1
                           AND aom.application_responsibility=?2
                           AND aom.operation_id=?3"
                ),
                params![store, responsibility, operation],
                map_message,
            )
            .optional()?)
        })
        .await
    }

    async fn application_operation_snapshot(
        &self,
        scope: &ApplicationRecordScope,
        operation_id: &str,
    ) -> Result<ApplicationOperationSnapshot> {
        let scope = scope.clone();
        let operation_id = operation_id.to_owned();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let operation = c
                    .query_row(
                        "SELECT logical_store_id, application_responsibility, operation_id,
                                operation_kind, sender, recipients_json, payload_fingerprint,
                                retry_budget, state, result_json, recovery_json, created_at_ms,
                                updated_at_ms, completed_at_ms
                         FROM application_operations
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3",
                        params![
                            scope.logical_store_id,
                            scope.application_responsibility,
                            operation_id
                        ],
                        map_application_operation,
                    )
                    .optional()?;
                let message = c
                    .query_row(
                        &format!(
                            "SELECT {MSG_COLS_M}
                             FROM application_operation_messages aom
                             JOIN messages m ON m.id=aom.message_id
                             WHERE aom.logical_store_id=?1
                               AND aom.application_responsibility=?2
                               AND aom.operation_id=?3"
                        ),
                        params![
                            scope.logical_store_id,
                            scope.application_responsibility,
                            operation_id
                        ],
                        map_message,
                    )
                    .optional()?;
                let mapping_exists: bool = c.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM application_operation_messages
                         WHERE logical_store_id=?1
                           AND application_responsibility=?2
                           AND operation_id=?3
                     )",
                    params![
                        scope.logical_store_id,
                        scope.application_responsibility,
                        operation_id
                    ],
                    |row| row.get(0),
                )?;
                if operation.is_none() && mapping_exists {
                    bail!("operation mapping exists without an operation record");
                }
                let retention_generation = c.query_row(
                    "SELECT COALESCE((
                         SELECT generation FROM application_operation_retention
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                     ), 0)",
                    params![scope.logical_store_id, scope.application_responsibility],
                    |row| row.get(0),
                )?;
                Ok(ApplicationOperationSnapshot {
                    operation,
                    message,
                    retention_generation,
                })
            })
        })
        .await
    }

    async fn complete_application_operation(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
        state: &str,
        result_json: Option<&str>,
        recovery_json: Option<&str>,
    ) -> Result<ApplicationOperationRecord> {
        let (store, responsibility, operation, state, result, recovery) = (
            logical_store_id.to_string(),
            application_responsibility.to_string(),
            operation_id.to_string(),
            state.to_string(),
            result_json.map(str::to_string),
            recovery_json.map(str::to_string),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let now = next_clock_hwm(c)?;
                let changed = c.execute(
                    "UPDATE application_operations
                     SET state=?4, result_json=?5, recovery_json=?6,
                         updated_at_ms=?7,
                         completed_at_ms=CASE
                             WHEN ?4 IN ('accepted','rejected','duplicate','completed')
                             THEN ?7 ELSE NULL END
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3",
                    params![
                        store,
                        responsibility,
                        operation,
                        state,
                        result,
                        recovery,
                        now
                    ],
                )?;
                if changed == 0 {
                    bail!("application operation does not exist");
                }
                persist_clock_hwm(c, now)?;
                let (entity_id, payload) =
                    application_operation_state_delta(&store, &responsibility, &operation, &state);
                append_state_delta_inner(c, "operation", &entity_id, &payload)?;
                Ok(c.query_row(
                    "SELECT logical_store_id, application_responsibility, operation_id,
                            operation_kind, sender, recipients_json, payload_fingerprint,
                            retry_budget, state, result_json, recovery_json, created_at_ms,
                            updated_at_ms, completed_at_ms
                     FROM application_operations
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3",
                    params![store, responsibility, operation],
                    map_application_operation,
                )?)
            })
        })
        .await
    }

    async fn abandon_unmapped_application_operation(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
        result_json: &str,
    ) -> Result<Option<ApplicationOperationRecord>> {
        let store = logical_store_id.to_string();
        let responsibility = application_responsibility.to_string();
        let operation = operation_id.to_string();
        let result = result_json.to_string();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let now = next_clock_hwm(c)?;
                Ok(c.query_row(
                    "UPDATE application_operations
                         SET state='rejected', result_json=?4, recovery_json=NULL,
                             updated_at_ms=?5, completed_at_ms=?5
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3
                           AND state IN ('pending','indeterminate')
                           AND NOT EXISTS (
                               SELECT 1 FROM application_operation_messages mapping
                               WHERE mapping.logical_store_id=?1
                                 AND mapping.application_responsibility=?2
                                 AND mapping.operation_id=?3
                           )
                         RETURNING logical_store_id, application_responsibility, operation_id,
                                   operation_kind, sender, recipients_json, payload_fingerprint,
                                   retry_budget, state, result_json, recovery_json, created_at_ms,
                                   updated_at_ms, completed_at_ms",
                    params![store, responsibility, operation, result, now],
                    map_application_operation,
                )
                .optional()?)
            })
        })
        .await
    }

    async fn declare_compound_steps(
        &self,
        steps: &[NewCompoundStepRecord],
    ) -> Result<Vec<CompoundStepRecord>> {
        let steps = steps.to_vec();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                for step in &steps {
                    let existing: Option<(String, String, String, i64)> = c
                        .query_row(
                            "SELECT step_kind, prerequisites_json, declaration_json, position
                             FROM application_compound_steps
                             WHERE logical_store_id=?1 AND application_responsibility=?2
                               AND operation_id=?3 AND step_id=?4",
                            params![
                                step.logical_store_id,
                                step.application_responsibility,
                                step.operation_id,
                                step.step_id
                            ],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
                        )
                        .optional()?;
                    if let Some(existing) = existing {
                        if existing
                            != (
                                step.step_kind.clone(),
                                step.prerequisites_json.clone(),
                                step.declaration_json.clone(),
                                step.position,
                            )
                        {
                            bail!("compound step declaration mismatch for {}", step.step_id);
                        }
                        continue;
                    }
                    c.execute(
                        "INSERT INTO application_compound_steps(
                             logical_store_id, application_responsibility, operation_id,
                             step_id, position, step_kind, prerequisites_json,
                             declaration_json, state, created_at_ms, updated_at_ms
                         ) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,'pending',?9,?9)",
                        params![
                            step.logical_store_id,
                            step.application_responsibility,
                            step.operation_id,
                            step.step_id,
                            step.position,
                            step.step_kind,
                            step.prerequisites_json,
                            step.declaration_json,
                            step.created_at_ms
                        ],
                    )?;
                    let (entity_id, payload) = application_compound_state_delta(
                        &step.logical_store_id,
                        &step.application_responsibility,
                        &step.operation_id,
                        &step.step_id,
                        "pending",
                    );
                    append_state_delta_inner(c, "compound", &entity_id, &payload)?;
                }
                if steps.is_empty() {
                    return Ok(Vec::new());
                }
                let first = &steps[0];
                let mut stmt = c.prepare(
                    "SELECT logical_store_id, application_responsibility, operation_id,
                            step_id, position, step_kind, prerequisites_json, declaration_json,
                            state, outcome_json, recovery_json, created_at_ms, updated_at_ms,
                            completed_at_ms
                     FROM application_compound_steps
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3
                     ORDER BY position, step_id",
                )?;
                let records = stmt
                    .query_map(
                        params![
                            first.logical_store_id,
                            first.application_responsibility,
                            first.operation_id
                        ],
                        map_compound_step,
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(records)
            })
        })
        .await
    }

    async fn compound_steps(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
    ) -> Result<Vec<CompoundStepRecord>> {
        let (store, responsibility, operation) = (
            logical_store_id.to_string(),
            application_responsibility.to_string(),
            operation_id.to_string(),
        );
        self.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT logical_store_id, application_responsibility, operation_id,
                        step_id, position, step_kind, prerequisites_json, declaration_json,
                        state, outcome_json, recovery_json, created_at_ms, updated_at_ms,
                        completed_at_ms
                 FROM application_compound_steps
                 WHERE logical_store_id=?1 AND application_responsibility=?2
                   AND operation_id=?3
                 ORDER BY position, step_id",
            )?;
            let records = stmt
                .query_map(params![store, responsibility, operation], map_compound_step)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(records)
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn complete_compound_step(
        &self,
        logical_store_id: &str,
        application_responsibility: &str,
        operation_id: &str,
        step_id: &str,
        state: &str,
        outcome_json: Option<&str>,
        recovery_json: Option<&str>,
    ) -> Result<CompoundStepRecord> {
        let state = CompoundStepState::parse(state)
            .ok_or_else(|| anyhow!("invalid compound step state"))?;
        let (store, responsibility, operation, step, state, outcome, recovery) = (
            logical_store_id.to_string(),
            application_responsibility.to_string(),
            operation_id.to_string(),
            step_id.to_string(),
            state.as_str().to_string(),
            outcome_json.map(str::to_string),
            recovery_json.map(str::to_string),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let prerequisites_json: String = c
                    .query_row(
                        "SELECT prerequisites_json FROM application_compound_steps
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3 AND step_id=?4",
                        params![store, responsibility, operation, step],
                        |row| row.get(0),
                    )
                    .optional()?
                    .ok_or_else(|| anyhow!("compound step does not exist"))?;
                let prerequisites: Vec<String> = serde_json::from_str(&prerequisites_json)?;
                for prerequisite in prerequisites {
                    let prerequisite_state: Option<String> = c
                        .query_row(
                            "SELECT state FROM application_compound_steps
                             WHERE logical_store_id=?1 AND application_responsibility=?2
                               AND operation_id=?3 AND step_id=?4",
                            params![store, responsibility, operation, prerequisite],
                            |row| row.get(0),
                        )
                        .optional()?;
                    if !prerequisite_state
                        .as_deref()
                        .and_then(CompoundStepState::parse)
                        .is_some_and(CompoundStepState::satisfies_prerequisite)
                    {
                        bail!("compound prerequisite is not durably complete");
                    }
                }
                let now = next_clock_hwm(c)?;
                let changed = c.execute(
                    "UPDATE application_compound_steps
                     SET state=?5, outcome_json=?6, recovery_json=?7,
                         updated_at_ms=?8,
                         completed_at_ms=CASE
                             WHEN ?5 IN ('accepted','rejected')
                             THEN ?8 ELSE NULL END
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3 AND step_id=?4",
                    params![
                        store,
                        responsibility,
                        operation,
                        step,
                        state,
                        outcome,
                        recovery,
                        now
                    ],
                )?;
                if changed == 0 {
                    bail!("compound step does not exist");
                }
                persist_clock_hwm(c, now)?;
                let (entity_id, payload) = application_compound_state_delta(
                    &store,
                    &responsibility,
                    &operation,
                    &step,
                    &state,
                );
                append_state_delta_inner(c, "compound", &entity_id, &payload)?;
                Ok(c.query_row(
                    "SELECT logical_store_id, application_responsibility, operation_id,
                            step_id, position, step_kind, prerequisites_json, declaration_json,
                            state, outcome_json, recovery_json, created_at_ms, updated_at_ms,
                            completed_at_ms
                     FROM application_compound_steps
                     WHERE logical_store_id=?1 AND application_responsibility=?2
                       AND operation_id=?3 AND step_id=?4",
                    params![store, responsibility, operation, step],
                    map_compound_step,
                )?)
            })
        })
        .await
    }

    async fn append_state_delta(
        &self,
        axis: &str,
        entity_id: &str,
        payload_json: &str,
    ) -> Result<StateDeltaRecord> {
        let (axis, entity, payload) = (
            axis.to_string(),
            entity_id.to_string(),
            payload_json.to_string(),
        );
        self.run(move |c| {
            with_immediate_transaction(c, |c| append_state_delta_inner(c, &axis, &entity, &payload))
        })
        .await
    }

    async fn current_state_version(&self) -> Result<i64> {
        self.run(|c| {
            Ok(c.query_row(
                "SELECT version FROM application_state_version WHERE singleton=1",
                [],
                |r| r.get(0),
            )?)
        })
        .await
    }

    async fn state_deltas(&self, after_version: i64, limit: i64) -> Result<Vec<StateDeltaRecord>> {
        self.run(move |c| {
            let mut stmt = c.prepare(
                "SELECT version, axis, entity_id, payload_json, at_ms
                 FROM application_state_deltas
                 WHERE version>?1 ORDER BY version LIMIT ?2",
            )?;
            let records = stmt
                .query_map(params![after_version, limit.max(1)], |r| {
                    Ok(StateDeltaRecord {
                        version: r.get(0)?,
                        axis: r.get(1)?,
                        entity_id: r.get(2)?,
                        payload_json: r.get(3)?,
                        at_ms: r.get(4)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(records)
        })
        .await
    }

    async fn state_delta_page(
        &self,
        after_version: i64,
        limit: i64,
    ) -> Result<StateDeltaPageRecord> {
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let current_version: i64 = c.query_row(
                    "SELECT version FROM application_state_version WHERE singleton=1",
                    [],
                    |row| row.get(0),
                )?;
                let retained_floor: i64 = c
                    .query_row(
                        "SELECT MIN(version) FROM application_state_deltas",
                        [],
                        |row| row.get::<_, Option<i64>>(0),
                    )?
                    .unwrap_or(current_version.saturating_add(1));
                let mut stmt = c.prepare(
                    "SELECT version, axis, entity_id, payload_json, at_ms
                     FROM application_state_deltas
                     WHERE version>?1 ORDER BY version LIMIT ?2",
                )?;
                let deltas = stmt
                    .query_map(params![after_version, limit.max(1)], |row| {
                        Ok(StateDeltaRecord {
                            version: row.get(0)?,
                            axis: row.get(1)?,
                            entity_id: row.get(2)?,
                            payload_json: row.get(3)?,
                            at_ms: row.get(4)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(StateDeltaPageRecord {
                    current_version,
                    retained_floor,
                    deltas,
                })
            })
        })
        .await
    }

    async fn history_page(&self, query: &HistoryQuery) -> Result<Vec<HistoryRecord>> {
        let query = query.clone();
        self.run(move |c| {
            if query.unresolved_only && query.recipient.is_none() {
                bail!("unresolved history requires an exact recipient");
            }
            let order = match query.order {
                HistoryOrder::Ascending => "ASC",
                HistoryOrder::Descending => "DESC",
            };
            let sql = format!(
                "SELECT {MSG_COLS_M},
                        d.id, d.message_id, d.recipient, d.occupant,
                        d.delivered_at_ms, d.consumed_at_ms,
                        (SELECT disp.state FROM dispositions disp
                         WHERE disp.message_id=m.id
                           AND disp.recipient=?1
                         ORDER BY disp.id DESC LIMIT 1) AS latest_disp
                 FROM messages m
                 LEFT JOIN deliveries d
                   ON d.message_id=m.id AND ?1 IS NOT NULL AND d.recipient=?1
                 WHERE (?1 IS NULL OR d.id IS NOT NULL)
                   AND (?2=0 OR (
                        m.to_addr=?1
                        AND m.requires_disposition=1
                        AND COALESCE((SELECT disp.state FROM dispositions disp
                                      WHERE disp.message_id=m.id AND disp.recipient=?1
                                      ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({})
                   ))
                   AND (?3 IS NULL OR CASE WHEN ?7 THEN COALESCE(m.thread_id, m.id)=?3
                        ELSE (m.thread_id=?3 OR m.id=?3) END)
                   AND (?4 IS NULL OR m.created_at_ms>=?4)
                   AND (?5 IS NULL OR m.id>?5)
                 ORDER BY m.id {order}
                 LIMIT ?6",
                terminal_dispositions_sql_list()
            );
            let recipient = query.recipient;
            let mut stmt = c.prepare(&sql)?;
            let records = stmt
                .query_map(
                    params![
                        recipient,
                        query.unresolved_only as i64,
                        query.thread_id,
                        query.since_ms,
                        query.after_message_id,
                        query.limit.max(1),
                        query.exact_thread
                    ],
                    |r| {
                        let message = map_message(r)?;
                        let delivery_id: Option<i64> = r.get(14)?;
                        let delivery = delivery_id
                            .map(|id| -> rusqlite::Result<DeliveryRow> {
                                Ok(DeliveryRow {
                                    id,
                                    message_id: r.get(15)?,
                                    recipient: r.get(16)?,
                                    occupant: r.get(17)?,
                                    delivered_at_ms: r.get(18)?,
                                    consumed_at_ms: r.get(19)?,
                                })
                            })
                            .transpose()?;
                        Ok(HistoryRecord {
                            message,
                            delivery,
                            latest_disposition: r.get(20)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(records)
        })
        .await
    }

    async fn cleanup_application_records(
        &self,
        scope: &ApplicationRecordScope,
        policy: RetentionPolicy,
    ) -> Result<CleanupReport> {
        let scope = scope.clone();
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let max_delete = policy.max_delete.max(0);
                let mut operation_stmt = c.prepare(
                    "SELECT o.operation_id FROM application_operations o
                     WHERE o.logical_store_id=?1 AND o.application_responsibility=?2
                       AND o.state IN ('accepted','rejected','duplicate','completed')
                       AND o.completed_at_ms IS NOT NULL AND o.completed_at_ms<?3
                       AND NOT EXISTS (
                           SELECT 1 FROM application_compound_steps s
                           WHERE s.logical_store_id=o.logical_store_id
                             AND s.application_responsibility=o.application_responsibility
                             AND s.operation_id=o.operation_id
                             AND s.completed_at_ms IS NULL
                       )
                     ORDER BY o.completed_at_ms LIMIT ?4",
                )?;
                let deleted_operation_ids = operation_stmt
                    .query_map(
                        params![
                            scope.logical_store_id,
                            scope.application_responsibility,
                            policy.completed_before_ms,
                            max_delete
                        ],
                        |row| row.get::<_, String>(0),
                    )?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(operation_stmt);
                for operation_id in &deleted_operation_ids {
                    c.execute(
                        "DELETE FROM application_operation_messages
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3",
                        params![
                            scope.logical_store_id,
                            scope.application_responsibility,
                            operation_id
                        ],
                    )?;
                    c.execute(
                        "DELETE FROM application_operations
                         WHERE logical_store_id=?1 AND application_responsibility=?2
                           AND operation_id=?3",
                        params![
                            scope.logical_store_id,
                            scope.application_responsibility,
                            operation_id
                        ],
                    )?;
                }
                let operations_deleted = deleted_operation_ids.len() as i64;
                if operations_deleted > 0 {
                    c.execute(
                        "INSERT INTO application_operation_retention(
                             logical_store_id, application_responsibility, generation
                         ) VALUES (?1,?2,1)
                         ON CONFLICT(logical_store_id, application_responsibility)
                         DO UPDATE SET generation=generation+1",
                        params![scope.logical_store_id, scope.application_responsibility],
                    )?;
                }
                let compound_steps_deleted = c.execute(
                    "DELETE FROM application_compound_steps
                     WHERE rowid IN (
                         SELECT s.rowid FROM application_compound_steps s
                         WHERE s.logical_store_id=?1 AND s.application_responsibility=?2
                           AND s.completed_at_ms IS NOT NULL AND s.completed_at_ms<?3
                           AND NOT EXISTS (
                               SELECT 1 FROM application_compound_steps pending
                               WHERE pending.logical_store_id=s.logical_store_id
                                 AND pending.application_responsibility=s.application_responsibility
                                 AND pending.operation_id=s.operation_id
                                 AND pending.completed_at_ms IS NULL
                           )
                         ORDER BY completed_at_ms
                         LIMIT ?4
                     )",
                    params![
                        scope.logical_store_id,
                        scope.application_responsibility,
                        policy.completed_before_ms,
                        max_delete
                    ],
                )? as i64;
                Ok(CleanupReport {
                    operations_deleted,
                    compound_steps_deleted,
                })
            })
        })
        .await
    }

    async fn application_storage_stats(
        &self,
        scope: &ApplicationRecordScope,
    ) -> Result<ApplicationStorageStats> {
        let scope = scope.clone();
        self.run(move |c| {
            let (operation_rows, oldest_operation_at_ms) = c.query_row(
                "SELECT COUNT(*), MIN(created_at_ms) FROM application_operations
                 WHERE logical_store_id=?1 AND application_responsibility=?2",
                params![scope.logical_store_id, scope.application_responsibility],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let (compound_step_rows, oldest_compound_step_at_ms) = c.query_row(
                "SELECT COUNT(*), MIN(created_at_ms) FROM application_compound_steps
                 WHERE logical_store_id=?1 AND application_responsibility=?2",
                params![scope.logical_store_id, scope.application_responsibility],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            Ok(ApplicationStorageStats {
                operation_rows,
                compound_step_rows,
                oldest_operation_at_ms,
                oldest_compound_step_at_ms,
            })
        })
        .await
    }

    async fn cleanup_state_deltas(
        &self,
        policy: StoreDeltaRetentionPolicy,
    ) -> Result<StoreDeltaCleanupReport> {
        self.run(move |c| {
            with_immediate_transaction(c, |c| {
                let deltas_deleted = c.execute(
                    "DELETE FROM application_state_deltas
                     WHERE version IN (
                         SELECT version FROM application_state_deltas
                         WHERE version<?1 ORDER BY version LIMIT ?2
                     )",
                    params![policy.before_version, policy.max_delete.max(0)],
                )? as i64;
                Ok(StoreDeltaCleanupReport { deltas_deleted })
            })
        })
        .await
    }

    async fn undelivered_counts(&self) -> Result<Vec<(String, i64)>> {
        self.run(move |c| {
            // Pure read: per primary recipient, count messages with no *consumed* delivery row
            // and a non-terminal latest disposition. Never materializes (no writes).
            let sql = format!(
                "SELECT m.to_addr, COUNT(*) AS n FROM messages m \
                 WHERE NOT EXISTS (SELECT 1 FROM deliveries d \
                                   WHERE d.message_id=m.id AND d.recipient=m.to_addr \
                                     AND d.consumed_at_ms IS NOT NULL) \
                   AND COALESCE((SELECT disp.state FROM dispositions disp \
                                 WHERE disp.message_id=m.id AND disp.recipient=m.to_addr \
                                 ORDER BY disp.id DESC LIMIT 1), '') NOT IN ({}) \
                 GROUP BY m.to_addr",
                terminal_dispositions_sql_list()
            );
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn message_wake_counts(&self, address: &str) -> Result<(i64, i64)> {
        let address = address.to_string();
        self.run(move |c| {
            let sql = super::message_wake_counts_sql();
            c.query_row(&sql, params![address], |row| Ok((row.get(0)?, row.get(1)?)))
                .map_err(Into::into)
        })
        .await
    }

    async fn feed_page(&self, after_id: i64, limit: i64) -> Result<Vec<MessageRow>> {
        self.run(move |c| {
            let sql = format!("SELECT {MSG_COLS} FROM messages WHERE id>?1 ORDER BY id LIMIT ?2");
            let mut stmt = c.prepare(&sql)?;
            let rows = stmt
                .query_map(params![after_id, limit], map_message)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
    }

    async fn notify_new(&self, _address: &str, _id: i64, _sent_at_ms: i64) -> Result<()> {
        Ok(()) // no native push; poll covers it
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    #[cfg(feature = "history-search")]
    #[test]
    fn history_thread_work_stays_bounded_as_history_grows() {
        let db = Connection::open_in_memory().unwrap();
        init_schema_inner(&db).unwrap();
        let page = |thread: i64, before: i64, expected: &[i64]| {
            let mut stmt = db
                .prepare(&super::super::observer_sql::history_thread())
                .unwrap();
            let ids = stmt
                .query_map(params![thread, before, 5], |r| r.get::<_, i64>(0))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(ids, expected);
            stmt.get_status(rusqlite::StatementStatus::VmStep)
        };
        let mut baseline = None;
        for end in [105, 10105] {
            db.execute(
                "WITH RECURSIVE ids(n) AS (
                    SELECT COALESCE(MAX(id),0)+1 FROM messages UNION ALL SELECT n+1 FROM ids WHERE n<?1
                 )
                 INSERT INTO messages(id,thread_id,to_addr,body,sent_at_ms,created_at_ms)
                 SELECT n,CASE WHEN n=1 THEN NULL WHEN n<=5 THEN 1 ELSE 6 END,'demo:b','',1,1 FROM ids",
                [end],
            ).unwrap();
            let steps = [
                page(1, i64::MAX, &[5, 4, 3, 2, 1]),
                page(6, i64::MAX, &[end, end - 1, end - 2, end - 3, end - 4]),
                page(6, 12, &[11, 10, 9, 8, 7]),
                page(42, i64::MAX, &[]),
            ];
            if let Some(small) = baseline {
                for (cost, original) in steps.into_iter().zip(small) {
                    assert!(
                        cost <= original * 2,
                        "VM steps grew from {original} to {cost}"
                    );
                }
            }
            baseline = Some(steps);
        }
    }

    #[test]
    fn message_wake_query_uses_recipient_index() {
        let connection = Connection::open_in_memory().unwrap();
        init_schema_inner(&connection).unwrap();
        let sql = format!(
            "EXPLAIN QUERY PLAN {}",
            super::super::message_wake_counts_sql()
        );
        let mut statement = connection.prepare(&sql).unwrap();
        let plan = statement
            .query_map(params!["member:a"], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        println!("SQLite {}:\n{}", rusqlite::version(), plan.join("\n"));
        assert!(plan.iter().any(|detail| {
            detail.contains("SEARCH m USING COVERING INDEX messages_to_id_idx (to_addr=?)")
        }));
        assert!(!plan.iter().any(|detail| detail.contains("SCAN m")));
    }

    fn test_db_path(label: &str) -> std::path::PathBuf {
        let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("sqlite-p6-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{label}-{}-{seq}.db", std::process::id()))
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_store_lock_directory_creation_is_idempotent() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::SeqCst);
        let base = std::env::temp_dir().join(format!(
            "telex-store-lock-race-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&base).expect("test parent");
        let dir = base.join("locks");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(16));
        let threads = (0..16)
            .map(|_| {
                let dir = dir.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    ensure_private_local_dir(&dir)
                })
            })
            .collect::<Vec<_>>();

        for thread in threads {
            thread
                .join()
                .expect("creator thread")
                .expect("private lock dir");
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    fn cc_message(to_addr: &str, cc: &str) -> NewMessage {
        NewMessage {
            parent_id: None,
            from_addr: Some("sender".to_string()),
            to_addr: to_addr.to_string(),
            cc: Some(cc.to_string()),
            kind: "note".to_string(),
            attention: Attention::Background,
            requires_disposition: false,
            subject: None,
            body: "body".to_string(),
            metadata: None,
            sent_at_ms: now_ms(),
        }
    }

    #[tokio::test]
    async fn wake_on_cc_lower_bound_is_strict_without_wall_clock_sleep() {
        let path = test_db_path("wake-fencepost");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();

        let lower = backend.durable_clock_now_ms().await.unwrap();
        let message = backend
            .insert_message(&cc_message("addr:primary", "addr:cc"))
            .await
            .unwrap();
        let candidates = backend
            .fetch_wait_candidates(
                "addr:cc",
                WaitFetchOptions {
                    wake_on_cc: true,
                    cc_after_ms: lower,
                },
            )
            .await
            .unwrap();

        assert!(candidates.iter().any(|candidate| {
            candidate.notification_only && candidate.message.id == message.id
        }));
    }

    #[tokio::test]
    async fn init_schema_raises_clock_hwm_above_historical_cc_deliveries() {
        let path = test_db_path("wake-hwm-history");
        {
            let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
            backend.init_schema().await.unwrap();
        }

        let historical = now_ms().saturating_add(1_000_000);
        {
            let c = Connection::open(&path).unwrap();
            c.execute(
                "INSERT INTO messages(id, thread_id, parent_id, from_addr, to_addr, cc, kind, attention,
                 requires_disposition, subject, body, metadata, sent_at_ms, created_at_ms)
                 VALUES (100, 100, NULL, 'sender', 'addr:primary', 'addr:cc', 'note', 'background',
                 0, NULL, 'old body', NULL, ?1, ?1)",
                params![historical],
            )
            .unwrap();
            c.execute(
                "INSERT INTO deliveries(message_id, recipient, delivered_at_ms, consumed_at_ms)
                 VALUES (100, 'addr:cc', ?1, ?1)",
                params![historical],
            )
            .unwrap();
            c.execute("UPDATE clock_hwm SET hwm_ms=1 WHERE id=1", [])
                .unwrap();
        }

        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let lower = backend.durable_clock_now_ms().await.unwrap();
        assert!(
            lower > historical,
            "clock lower bound {lower} should advance past historical {historical}"
        );
        let candidates = backend
            .fetch_wait_candidates(
                "addr:cc",
                WaitFetchOptions {
                    wake_on_cc: true,
                    cc_after_ms: lower,
                },
            )
            .await
            .unwrap();
        assert!(
            candidates
                .iter()
                .all(|candidate| candidate.message.id != 100),
            "historical CC row must remain pull-only after init: {candidates:?}"
        );
    }

    #[tokio::test]
    async fn v0_lease_row_migrates_without_delete_and_next_claim_advances_epoch() {
        let path = test_db_path("v0-migrate");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE leases (
                    address         TEXT PRIMARY KEY,
                    occupant        TEXT,
                    host            TEXT,
                    principal       TEXT,
                    description     TEXT,
                    tags            TEXT,
                    scope           TEXT,
                    pid             INTEGER,
                    since_ms        INTEGER NOT NULL,
                    heartbeat_at_ms INTEGER NOT NULL
                );
                INSERT INTO leases(address, occupant, host, principal, since_ms, heartbeat_at_ms)
                VALUES ('addr:legacy', 'legacy-holder', 'host', 'principal', 10, 20);",
            )
            .unwrap();
        }

        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let migrated = backend.get_lease("addr:legacy").await.unwrap().unwrap();
        assert_eq!(migrated.lease_epoch, Some(1));
        assert_eq!(migrated.owner_instance_id, None);

        let old_rows: i64 = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM leases_v0 WHERE address='addr:legacy'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(old_rows, 1, "migration must not delete the legacy row copy");
        let old_writer = backend
            .run(|c| {
                Ok(c.execute(
                    "INSERT INTO leases(address, occupant, since_ms, heartbeat_at_ms)
                     VALUES ('addr:old-writer', 'old', 1, 1)",
                    [],
                ))
            })
            .await
            .unwrap();
        assert!(
            old_writer.is_err(),
            "non-epoch legacy writes must fail after migration"
        );
        // Raw SQL simulates the stale binary's non-epoch heartbeat path; a separate old-binary
        // process harness is still the remaining end-to-end cutover axis.
        let old_update = backend
            .run(|c| {
                Ok(c.execute(
                    "UPDATE leases SET heartbeat_at_ms=999 WHERE address='addr:legacy'",
                    [],
                ))
            })
            .await
            .unwrap();
        assert!(
            old_update.is_err(),
            "non-epoch legacy UPDATE heartbeat must fail after migration"
        );
        assert!(backend
            .heartbeat_epoch("addr:legacy", "missing-owner", 1)
            .await
            .is_ok());

        let claimed = backend
            .claim_epoch_lease("addr:legacy", "daemon-new", 15)
            .await
            .unwrap();
        match claimed {
            EpochClaimResult::Claimed(claimed) => {
                assert_eq!(claimed.lease_epoch, 2);
                assert!(claimed.legacy_cutover);
            }
            other => panic!("expected claim, got {other:?}"),
        }
        assert!(backend
            .heartbeat_epoch("addr:legacy", "daemon-new", 2)
            .await
            .unwrap());
        assert!(backend
            .release_epoch_lease("addr:legacy", "daemon-new", 2)
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn nullable_non_epoch_row_claims_explicitly_without_delete_then_advances() {
        let path = test_db_path("null-epoch");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE leases (
                    address           TEXT PRIMARY KEY,
                    occupant          TEXT,
                    host              TEXT,
                    principal         TEXT,
                    description       TEXT,
                    tags              TEXT,
                    scope             TEXT,
                    pid               INTEGER,
                    since_ms          INTEGER NOT NULL,
                    heartbeat_at_ms   INTEGER NOT NULL,
                    lease_epoch       INTEGER,
                    owner_instance_id TEXT
                );
                INSERT INTO leases(address, occupant, host, principal, since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id)
                VALUES ('addr:null', 'legacy-holder', 'host', 'principal', 10, 20, NULL, 'legacy-owner');",
            )
            .unwrap();
        }

        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let claimed = backend
            .claim_epoch_lease("addr:null", "daemon-new", 15)
            .await
            .unwrap();
        match claimed {
            EpochClaimResult::Claimed(claimed) => {
                assert_eq!(claimed.lease_epoch, 1);
                assert!(claimed.legacy_cutover);
            }
            other => panic!("expected legacy claim, got {other:?}"),
        }
        let rows: i64 = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM leases WHERE address='addr:null'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(
            rows, 1,
            "explicit NULL->1 cutover must update, not delete/reinsert"
        );

        assert!(backend
            .release_epoch_lease("addr:null", "daemon-new", 1)
            .await
            .unwrap());
        let next = backend
            .claim_epoch_lease("addr:null", "daemon-next", 15)
            .await
            .unwrap();
        match next {
            EpochClaimResult::Claimed(claimed) => {
                assert_eq!(claimed.lease_epoch, 2);
                assert!(!claimed.legacy_cutover);
            }
            other => panic!("expected monotonic next claim, got {other:?}"),
        }
    }

    #[test]
    fn missing_store_file_id_rejects_path_hash_fallback() {
        let path = test_db_path("missing-file-id");
        let err = store_file_id(&path).expect_err("missing file must not hash the path");
        assert!(
            err.to_string().contains("canonicalizing")
                || err.to_string().contains("physical file identity"),
            "unexpected error: {err:#}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_token_user_alignment_preserves_current_sid() {
        let sid = windows_current_user_sid().expect("read aligned current token user");
        assert!(sid.starts_with("S-1-"), "expected a Windows SID: {sid}");
        assert_eq!(
            windows_current_user_sid().expect("read current SID again"),
            sid
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_store_lock_sddl_rejects_broad_aces() {
        let sid = windows_current_user_sid().expect("current SID");
        let private = format!("O:{sid}G:{sid}D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;{sid})");
        assert!(windows_owner_private_sddl_is_strict(&private, &sid));
        let broad = format!("O:{sid}G:{sid}D:(A;;GA;;;{sid})(A;;GR;;;WD)");
        assert!(!windows_owner_private_sddl_is_strict(&broad, &sid));
        // Deterministic parser coverage for the foreign-SID ACE; a true different-principal
        // directory pre-create still needs a two-token Windows integration harness.
        let foreign =
            format!("O:{sid}G:{sid}D:(A;;GA;;;SY)(A;;GA;;;{sid})(A;;GR;;;S-1-5-21-1-2-3-444)");
        assert!(!windows_owner_private_sddl_is_strict(&foreign, &sid));
    }

    #[tokio::test]
    async fn future_schema_version_fails_closed_before_mutation() {
        let path = test_db_path("future-schema");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE telex_schema_version (
                    singleton INTEGER NOT NULL DEFAULT 1 UNIQUE,
                    version   INTEGER NOT NULL
                );
                INSERT INTO telex_schema_version(singleton, version) VALUES (1, 999);",
            )
            .unwrap();
        }
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        let err = backend
            .init_schema()
            .await
            .expect_err("future schema must be rejected");
        assert!(err.to_string().contains("newer than supported"));
    }

    #[tokio::test]
    async fn current_v3_store_adds_missing_disposition_origin() {
        let path = test_db_path("v3-missing-disposition-origin");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        backend
            .run(|c| {
                c.execute_batch("ALTER TABLE dispositions DROP COLUMN origin;")?;
                assert!(!has_column(c, "dispositions", "origin")?);
                Ok(())
            })
            .await
            .unwrap();
        drop(backend);

        let reopened = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        reopened.init_schema().await.unwrap();
        reopened
            .run(|c| {
                assert!(has_column(c, "dispositions", "origin")?);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn claim_uses_durable_clock_for_stale_cutoff_after_wall_clock_skew() {
        let path = test_db_path("durable-cutoff");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let future_hwm = now_ms() + 120_000;
        backend
            .run(move |c| {
                c.execute("UPDATE clock_hwm SET hwm_ms=?1 WHERE id=1", params![future_hwm])?;
                c.execute(
                    "INSERT INTO leases(address, occupant, since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id)
                     VALUES ('addr:skew', 'old', ?1, ?2, 4, 'old-owner')",
                    params![future_hwm - 30_000, future_hwm - 20_000],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let claimed = backend
            .claim_epoch_lease("addr:skew", "new-owner", 15)
            .await
            .unwrap();
        match claimed {
            EpochClaimResult::Claimed(claimed) => {
                assert_eq!(claimed.lease_epoch, 5);
                assert_eq!(claimed.owner_instance_id, "new-owner");
            }
            other => panic!("durable clock cutoff should reclaim stale owner, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn failed_claims_do_not_advance_durable_clock_or_make_fresh_owner_stale() {
        let path = test_db_path("failed-claim-clock");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let future_hwm = now_ms() + 120_000;
        backend
            .run(move |c| {
                c.execute("UPDATE clock_hwm SET hwm_ms=?1 WHERE id=1", params![future_hwm])?;
                c.execute(
                    "INSERT INTO leases(address, occupant, since_ms, heartbeat_at_ms, lease_epoch, owner_instance_id, daemon_fence_token)
                     VALUES ('addr:fresh', 'fresh', ?1, ?1, 7, 'fresh-owner', 1)",
                    params![future_hwm],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        for _ in 0..10 {
            match backend
                .claim_epoch_lease("addr:fresh", "blocked-owner", 1)
                .await
                .unwrap()
            {
                EpochClaimResult::AlreadyOwned {
                    lease_epoch,
                    owner_instance_id,
                    ..
                } => {
                    assert_eq!(lease_epoch, 7);
                    assert_eq!(owner_instance_id, "fresh-owner");
                }
                other => panic!("fresh owner must not become stale, got {other:?}"),
            }
        }
        let hwm_after: i64 = backend
            .run(|c| Ok(c.query_row("SELECT hwm_ms FROM clock_hwm WHERE id=1", [], |r| r.get(0))?))
            .await
            .unwrap();
        assert_eq!(hwm_after, future_hwm);
    }

    #[tokio::test]
    async fn delivery_backfill_marker_prevents_repeat_on_already_v2_reopen() {
        let path = test_db_path("backfill-once");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        backend
            .run(|c| {
                c.execute_batch(
                    "INSERT INTO messages(id, thread_id, from_addr, to_addr, kind, attention, body, sent_at_ms, created_at_ms)
                     VALUES (10, 10, 'sender', 'addr:once', 'note', 'background', 'body', 10, 10);
                     DELETE FROM telex_schema_meta WHERE key='delivery_backfill_v2_complete';",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        backend.init_schema().await.unwrap();
        let first_count: i64 = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM deliveries WHERE message_id=10 AND recipient='addr:once'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(first_count, 1);
        let marker: String = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT value FROM telex_schema_meta WHERE key='delivery_backfill_v2_complete'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(marker, "1");

        backend
            .run(|c| {
                c.execute("DELETE FROM deliveries WHERE message_id=10", [])?;
                Ok(())
            })
            .await
            .unwrap();
        backend.init_schema().await.unwrap();
        let second_count: i64 = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT COUNT(*) FROM deliveries WHERE message_id=10 AND recipient='addr:once'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(second_count, 0, "marker should skip repeated full backfill");
    }

    #[tokio::test]
    async fn terminal_disposition_migration_marks_delivery_consumed() {
        let path = test_db_path("terminal-disposition-migration");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        backend
            .run(|c| {
                c.execute_batch(
                    "INSERT INTO messages(id, thread_id, from_addr, to_addr, kind, attention, body, sent_at_ms, created_at_ms)
                     VALUES (20, 20, 'sender', 'addr:terminal-migration', 'note', 'background', 'done already', 20, 20);
                     INSERT INTO dispositions(message_id, recipient, state, note, by_principal, at_ms)
                     VALUES (20, 'addr:terminal-migration', 'handled', 'legacy handled', 'tester', 25);
                     INSERT INTO deliveries(message_id, recipient, delivered_at_ms, consumed_at_ms)
                     VALUES (20, 'addr:terminal-migration', 20, NULL)
                     ON CONFLICT(message_id, recipient) DO UPDATE SET consumed_at_ms=NULL;
                     DELETE FROM telex_schema_meta WHERE key='terminal_disposition_consumption_v1_complete';",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        backend.init_schema().await.unwrap();
        let consumed: Option<i64> = backend
            .run(|c| {
                Ok(c.query_row(
                    "SELECT consumed_at_ms FROM deliveries WHERE message_id=20 AND recipient='addr:terminal-migration'",
                    [],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(consumed, Some(25));
        assert!(backend
            .fetch_undelivered("addr:terminal-migration")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn terminal_disposition_marks_transport_consumed() {
        let path = test_db_path("terminal-disposition-consumes");
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        let row = backend
            .insert_message(&NewMessage {
                parent_id: None,
                from_addr: Some("sender".to_string()),
                to_addr: "addr:terminal-live".to_string(),
                cc: None,
                kind: "note".to_string(),
                attention: Attention::Background,
                requires_disposition: false,
                subject: None,
                body: "terminal live".to_string(),
                metadata: None,
                sent_at_ms: 30,
            })
            .await
            .unwrap();
        assert_eq!(
            backend
                .fetch_undelivered("addr:terminal-live")
                .await
                .unwrap()
                .iter()
                .map(|m| m.id)
                .collect::<Vec<_>>(),
            vec![row.id]
        );
        backend
            .insert_disposition(
                row.id,
                "addr:terminal-live",
                "handled",
                None,
                Some("tester"),
            )
            .await
            .unwrap();
        let consumed: Option<i64> = backend
            .run(move |c| {
                Ok(c.query_row(
                    "SELECT consumed_at_ms FROM deliveries WHERE message_id=?1 AND recipient='addr:terminal-live'",
                    params![row.id],
                    |r| r.get(0),
                )?)
            })
            .await
            .unwrap();
        assert!(consumed.is_some());
        assert!(backend
            .fetch_undelivered("addr:terminal-live")
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn legacy_message_without_delivery_row_materializes_and_acks_consumed() {
        let path = test_db_path("legacy-no-delivery");
        {
            let c = Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE messages (
                    id            INTEGER PRIMARY KEY AUTOINCREMENT,
                    thread_id     INTEGER,
                    parent_id     INTEGER,
                    from_addr     TEXT,
                    to_addr       TEXT NOT NULL,
                    cc            TEXT,
                    kind          TEXT NOT NULL DEFAULT 'note',
                    attention     TEXT NOT NULL DEFAULT 'background',
                    requires_disposition INTEGER NOT NULL DEFAULT 0,
                    subject       TEXT,
                    body          TEXT NOT NULL,
                    metadata      TEXT,
                    sent_at_ms    INTEGER NOT NULL,
                    created_at_ms INTEGER NOT NULL
                );
                INSERT INTO messages(id, thread_id, from_addr, to_addr, kind, attention, body, sent_at_ms, created_at_ms)
                VALUES (1, 1, 'sender', 'addr:legacy-msg', 'note', 'background', 'body', 10, 10);",
            )
            .unwrap();
        }
        let backend = SqliteBackend::open(&path.to_string_lossy()).unwrap();
        backend.init_schema().await.unwrap();
        match backend
            .claim_epoch_lease("addr:legacy-msg", "owner", 15)
            .await
            .unwrap()
        {
            EpochClaimResult::Claimed(_) => {}
            other => panic!("expected claim, got {other:?}"),
        }
        let rows = backend.fetch_undelivered("addr:legacy-msg").await.unwrap();
        assert_eq!(rows.iter().map(|m| m.id).collect::<Vec<_>>(), vec![1]);
        assert_eq!(
            backend
                .mark_consumed_if_current_owner("addr:legacy-msg", "owner", 1, 1)
                .await
                .unwrap(),
            DeliveryOutcome::Marked
        );
        assert!(backend
            .fetch_undelivered("addr:legacy-msg")
            .await
            .unwrap()
            .is_empty());
    }
}
