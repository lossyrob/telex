//! Shared owner-private filesystem and process-identity primitives.
//!
//! These were previously private inside `daemon::platform`. They are promoted here verbatim so a
//! second authority-bearing consumer — the durable station-intent store (ADR 0052) — inherits the
//! *same* fail-closed owner-private checks the daemon cap file and endpoint already rely on,
//! rather than growing a parallel, weaker implementation. `daemon::platform` re-exports every
//! promoted function, so daemon behavior is byte-for-byte unchanged.
//!
//! The strict owner-private APIs retain three rules:
//!
//! 1. **Fail closed.** Anything that cannot be positively verified is an error, never a silent
//!    "assume fine". There are no broad catches and no permissive fallbacks.
//! 2. **Check the open handle, not the path.** Every read-side check is made against the handle the
//!    read will use, so no path can be swapped between the check and the read.
//! 3. **Both platforms, same posture.** Windows gets a real DACL/owner/reparse-point check
//!    (`validate_owner_private_file_security`), not just "the file lives in a directory we trust".
//!
//! External producer APIs are separate: Windows trusts profile access policy instead of imposing
//! Telex's private-state policy on another application's files. Unix producer checks stay strict.

use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

pub type Result<T> = std::result::Result<T, FsError>;

/// Error surface of the shared primitives. Mirrors the two `DaemonError` variants these functions
/// used to produce so `daemon::platform`'s re-exports keep their exact error text.
#[derive(Debug)]
pub enum FsError {
    Io {
        action: &'static str,
        source: std::io::Error,
    },
    Unsupported {
        capability: &'static str,
        message: String,
    },
}

impl std::fmt::Display for FsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FsError::Io { action, source } => write!(f, "{action}: {source}"),
            FsError::Unsupported {
                capability,
                message,
            } => write!(f, "{capability} is unsupported on this platform: {message}"),
        }
    }
}

impl std::error::Error for FsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            FsError::Io { source, .. } => Some(source),
            FsError::Unsupported { .. } => None,
        }
    }
}

pub(crate) fn io_err(action: &'static str, source: std::io::Error) -> FsError {
    FsError::Io { action, source }
}

fn unsupported(capability: &'static str, message: impl Into<String>) -> FsError {
    FsError::Unsupported {
        capability: capability_static(capability),
        message: message.into(),
    }
}

/// `capability` is already `'static`; this exists only so callers read symmetrically.
const fn capability_static(capability: &'static str) -> &'static str {
    capability
}

/// Metadata captured from the same open handle the content was read through, so an age or size
/// decision can never be made against a different file than the one that was read.
#[derive(Debug, Clone, Copy)]
pub struct OwnerOnlyFileMeta {
    pub len: u64,
    /// Modification time in unix epoch milliseconds, or `None` when the platform cannot report one.
    pub modified_ms: Option<i64>,
}

/// A held, owner-private OS advisory lock. Dropping it releases the lock; the
/// lock file itself deliberately remains in place so no process can replace its
/// inode while another process is using it as the lock authority.
#[derive(Debug)]
#[allow(dead_code)]
pub struct OwnerPrivateAdvisoryLock(std::fs::File);

/// Acquire a non-blocking exclusive advisory lock on an owner-private file.
///
/// The file is created once with the platform's strict owner-only descriptor
/// and is never deleted, renamed, or replaced by this primitive. The backing
/// filesystem must be positively identified as local before the advisory lock
/// is trusted; network and otherwise unknown filesystems fail closed.
///
/// A contended lock is returned as an I/O error with `ErrorKind::WouldBlock`.
/// The caller owns any retry budget. OS process death releases the held lock.
pub fn try_acquire_owner_private_advisory_lock(path: &Path) -> Result<OwnerPrivateAdvisoryLock> {
    match path_present(path) {
        Ok(false) => match write_owner_only_file_exact(path, b"") {
            Ok(()) => {}
            Err(FsError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        },
        Ok(true) => {}
        Err(error) => return Err(error),
    }

    // Lock contents are deliberately ignored. Accepting a small, owner-private legacy lock file
    // lets an upgrade replace its old create-new protocol with the OS lock without deleting it.
    let (file, _) = imp::open_owner_only_file(path, 4096)?;
    imp::validate_local_advisory_filesystem(&file, path)?;
    imp::try_lock_exclusive(&file)?;
    Ok(OwnerPrivateAdvisoryLock(file))
}

/// Require a filesystem that this build recognizes as local enough for
/// owner-private advisory-lock authority. This does not acquire a lock.
pub fn require_supported_local_filesystem(path: &Path) -> Result<()> {
    #[cfg(windows)]
    {
        imp::validate_local_advisory_path(path)
    }
    #[cfg(not(windows))]
    {
        let file = std::fs::File::open(path)
            .map_err(|e| io_err("opening local filesystem for validation", e))?;
        imp::validate_local_advisory_filesystem(&file, path)
    }
}

/// Read an owner-private file fail-closed, per-file, on both platforms.
///
/// Rejects (never "warns and continues"): a non-regular file, a symlink or reparse point, a file
/// larger than `max_bytes`, a foreign owner, and — on Unix — any group/world permission bit. On
/// Windows the file's own owner SID and DACL are validated (see
/// `validate_owner_private_file_security`), so a credential file living *outside* the intent scope
/// is still checkable rather than trusted because of where it happens to sit.
pub fn read_owner_only_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    read_owner_only_file_with_meta(path, max_bytes).map(|(bytes, _)| bytes)
}

/// `read_owner_only_file` plus the handle's own metadata (size, mtime) for age-bounded reads.
pub fn read_owner_only_file_with_meta(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, OwnerOnlyFileMeta)> {
    imp::read_owner_only_file_with_meta(path, max_bytes)
}

/// Run every owner-private security and shape check and return the handle's metadata **without
/// reading the contents**.
///
/// This exists so an age-bounded credential read can decide "too old" before the secret is ever
/// brought into memory: a stale credential must produce no read, no connection, and no probe.
pub fn stat_owner_only_file(path: &Path, max_bytes: u64) -> Result<OwnerOnlyFileMeta> {
    imp::open_owner_only_file(path, max_bytes).map(|(_, meta)| meta)
}

/// Read external producer state using one handle for shape, size, age and contents.
///
/// Windows producer files inherit the host profile's policy without owner/DACL inspection.
/// Unix retains owner-private checks. Callers still prove containment and verify the endpoint
/// peer before sending credentials; this API does not authenticate a producer by itself.
pub fn read_producer_file_with_meta(
    path: &Path,
    max_bytes: u64,
) -> Result<(Vec<u8>, OwnerOnlyFileMeta)> {
    let (file, meta) = open_producer_file(path, max_bytes)?;
    use std::io::Read;
    let mut bytes = Vec::with_capacity(meta.len as usize);
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| io_err("reading producer file", error))?;
    if bytes.len() as u64 > max_bytes {
        return Err(FsError::Unsupported {
            capability: "producer file read",
            message: format!("{} grew past the {max_bytes} byte cap", path.display()),
        });
    }
    Ok((bytes, meta))
}

pub fn read_producer_file(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    read_producer_file_with_meta(path, max_bytes).map(|(bytes, _)| bytes)
}

pub fn stat_producer_file(path: &Path, max_bytes: u64) -> Result<OwnerOnlyFileMeta> {
    open_producer_file(path, max_bytes).map(|(_, meta)| meta)
}

fn open_producer_file(path: &Path, max_bytes: u64) -> Result<(std::fs::File, OwnerOnlyFileMeta)> {
    #[cfg(windows)]
    {
        imp::open_checked_file(path, max_bytes, false)
    }
    #[cfg(not(windows))]
    {
        imp::open_owner_only_file(path, max_bytes)
    }
}

/// Write `bytes` to a fresh owner-only file and atomically move it into place.
///
/// `CREATE_NEW` semantics on a randomized sibling temp name plus `rename` means a reader never sees
/// a partial manifest and an attacker cannot pre-create the target to capture the write.
///
/// The retry loop exists for Windows: replacing a file another handle has open without
/// `FILE_SHARE_DELETE` fails with `ERROR_ACCESS_DENIED` (`PermissionDenied`), not
/// `AlreadyExists`, so the fallback branch never ran and a concurrent reader turned an ordinary
/// write into a hard error. Telex's own readers now open with `FILE_SHARE_DELETE`; the retry
/// covers everything else (antivirus, an indexer, an older telex process).
pub fn write_owner_only_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    const RENAME_ATTEMPTS: u32 = 10;
    const RENAME_RETRY: std::time::Duration = std::time::Duration::from_millis(20);
    let tmp = sibling_tmp_path(path);
    write_owner_only_file_exact(&tmp, bytes)?;
    let mut last: Option<std::io::Error> = None;
    for attempt in 0..RENAME_ATTEMPTS {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if let Err(e) = std::fs::remove_file(path) {
                    let _ = std::fs::remove_file(&tmp);
                    return Err(io_err("replacing owner-only file", e));
                }
                last = Some(e);
            }
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => last = Some(e),
            Err(e) => {
                let _ = std::fs::remove_file(&tmp);
                return Err(io_err("installing owner-only file", e));
            }
        }
        if attempt + 1 < RENAME_ATTEMPTS {
            std::thread::sleep(RENAME_RETRY);
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(io_err(
        "installing owner-only file",
        last.unwrap_or_else(|| std::io::Error::other("rename did not complete")),
    ))
}

/// Replace an existing record atomically, never unlinking the original on failure.
pub(crate) fn replace_owner_only_file_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let tmp = sibling_tmp_path(path);
    write_owner_only_file_exact(&tmp, bytes)?;
    #[cfg(windows)]
    let replace = || {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            MoveFileExW, MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH,
        };
        let source: Vec<_> = tmp.as_os_str().encode_wide().chain(Some(0)).collect();
        let target: Vec<_> = path.as_os_str().encode_wide().chain(Some(0)).collect();
        let result = unsafe {
            MoveFileExW(
                source.as_ptr(),
                target.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if result == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(())
        }
    };
    #[cfg(not(windows))]
    let replace = || std::fs::rename(&tmp, path);
    let mut result = replace();
    for _ in 1..10 {
        if !result
            .as_ref()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::PermissionDenied)
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
        result = replace();
    }
    if let Err(error) = result {
        let cleanup = std::fs::remove_file(&tmp);
        return Err(io_err(
            "atomically replacing existing owner-only file",
            match cleanup {
                Ok(()) => error,
                Err(cleanup) => {
                    std::io::Error::other(format!("{error}; temporary cleanup failed: {cleanup}"))
                }
            },
        ));
    }
    Ok(())
}

fn sibling_tmp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("owner-only");
    path.with_file_name(format!(
        "{file_name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

/// Does this path exist — with "could not tell" kept as its own answer.
///
/// [`Path::exists`] collapses *every* failure into `false`: an ACL that denies metadata, a
/// directory the process may not traverse, a volume that went away, a name the platform rejects.
/// That is precisely rule 1 of this module inverted — it turns "unverifiable" into a confident
/// negative — and every authority-bearing decision that asks "is there a record here?" is a
/// decision where the confident negative is the *unsafe* direction: an existing record that cannot
/// be stat'd reads as no record at all, and the caller then does whatever it does when a binding is
/// genuinely new.
///
/// So `Ok(false)` here is only ever a **positive** `NotFound` from the platform. Anything else is
/// `Err`, and the caller decides which of its typed failure states that is. Callers that legitimately
/// want a best-effort answer say so explicitly at the call site (`matches!(.., Ok(false))`,
/// `unwrap_or(true)`) rather than inheriting it from the probe.
pub fn path_present(path: &Path) -> Result<bool> {
    #[cfg(test)]
    if let Some(error) = stat_faults::injected(path) {
        return Err(io_err("checking whether a path exists", error));
    }
    match path.try_exists() {
        Ok(present) => Ok(present),
        // `ENOTDIR`: a component of the path is not a directory, so nothing can exist at this path
        // — a *proof* of absence exactly like `NotFound`, not an inability to tell. The two
        // platforms simply disagree about which they report: asking Windows about
        // `some-file\child` answers `Ok(false)`, while Unix raises `ENOTDIR`. Without this, a run
        // directory with debris where a scope belongs read as "undecidable" on Unix and as "empty"
        // on Windows, and the same registration was refused on one platform and admitted on the
        // other.
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => Ok(false),
        Err(e) => Err(io_err("checking whether a path exists", e)),
    }
}

/// Test seam for the one condition a test cannot portably *produce*: a filesystem that answers
/// "I cannot tell you whether this exists".
///
/// Every real way to induce it is platform-specific and flaky in CI — a Unix `chmod 000` on the
/// parent directory is a no-op when the suite runs as root and has no Windows equivalent, a Windows
/// deny-ACE has no Unix equivalent, and a path the platform rejects outright is a different error on
/// each. The behavior under test is not "how does this platform deny metadata"; it is "what does
/// telex do when the answer is an error", so the error is injected at the single function that asks.
///
/// **Isolation.** The registry is global (not thread-local) because it has to survive a
/// multi-threaded runtime, and `cargo test` runs the whole module in one process with many tests in
/// flight at once. Three things keep one test's fault out of its neighbours':
///
/// 1. It applies to **one exact path**. Any other path — including a sibling under the same
///    directory — is answered by the real filesystem.
/// 2. Guards are **individually identified**, so overlapping guards stack instead of clobbering
///    each other. Keying by path alone meant a second guard for the same path silently replaced the
///    first, and whichever dropped first removed the fault both were relying on.
/// 3. A guard removes **only its own** entry on drop, including when the drop happens while a
///    panic unwinds, so a failing test cannot leave a fault armed for whatever runs next.
#[cfg(test)]
pub(crate) mod stat_faults {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Mutex, OnceLock};

    struct Fault {
        /// Identifies the guard that installed this fault, so drop removes exactly one entry.
        id: u64,
        kind: std::io::ErrorKind,
        /// Probes to answer truthfully before the fault starts applying. Exists because some rules
        /// probe the same path twice — an entry check and a re-check after a failed load — and the
        /// second one is a distinct decision that has to be pinned on its own.
        skip: usize,
    }

    fn registry() -> &'static Mutex<HashMap<PathBuf, Vec<Fault>>> {
        static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Vec<Fault>>>> = OnceLock::new();
        REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
    }

    fn next_id() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    /// While this guard is alive, [`super::path_present`] fails for this exact path instead of
    /// answering. Dropping it restores the real filesystem.
    #[must_use = "the fault is only active while the guard is alive"]
    #[derive(Debug)]
    pub(crate) struct Unstatable {
        path: PathBuf,
        id: u64,
    }

    impl Unstatable {
        /// The common shape: an existing path whose metadata the platform refuses to hand over.
        pub(crate) fn new(path: impl Into<PathBuf>) -> Self {
            Self::install(path, std::io::ErrorKind::PermissionDenied, 0)
        }

        /// The same, but only from the `skip + 1`-th probe of this path onward.
        pub(crate) fn after(path: impl Into<PathBuf>, skip: usize) -> Self {
            Self::install(path, std::io::ErrorKind::PermissionDenied, skip)
        }

        fn install(path: impl Into<PathBuf>, kind: std::io::ErrorKind, skip: usize) -> Self {
            let path = path.into();
            let id = next_id();
            registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .entry(path.clone())
                .or_default()
                .push(Fault { id, kind, skip });
            Self { path, id }
        }
    }

    impl Drop for Unstatable {
        fn drop(&mut self) {
            // `unwrap_or_else(into_inner)`: a test panicking while holding this lock must not
            // poison the seam for every test that runs afterwards.
            let mut registry = registry()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(faults) = registry.get_mut(&self.path) {
                faults.retain(|fault| fault.id != self.id);
                if faults.is_empty() {
                    registry.remove(&self.path);
                }
            }
        }
    }

    pub(super) fn injected(path: &Path) -> Option<std::io::Error> {
        let mut registry = registry()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        // Innermost guard wins, so a nested fault shadows the outer one for as long as it lives.
        let fault = registry.get_mut(path)?.last_mut()?;
        if fault.skip > 0 {
            fault.skip -= 1;
            return None;
        }
        Some(std::io::Error::new(
            fault.kind,
            format!("injected stat fault for {}", path.display()),
        ))
    }
}

/// Resolve `path` and prove it is strictly contained under `root`.
///
/// Containment is decided on canonicalized paths (never a string prefix), `..` is rejected in the
/// input, and every component of the **caller's literal path** at or below `root` is checked for a
/// symlink/reparse point, so a link planted inside the root cannot redirect a read out of it — and
/// a link is refused even when its target happens to land back inside the root.
pub fn contained_under(root: &Path, path: &Path) -> Result<PathBuf> {
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(unsupported(
            "owner-private path containment",
            format!("{} contains a parent-directory component", path.display()),
        ));
    }
    let canonical_root = std::fs::canonicalize(root)
        .map_err(|e| io_err("canonicalizing owner-private containment root", e))?;
    let canonical_path = std::fs::canonicalize(path)
        .map_err(|e| io_err("canonicalizing owner-private contained path", e))?;
    if !canonical_path.starts_with(&canonical_root) || canonical_path == canonical_root {
        return Err(unsupported(
            "owner-private path containment",
            format!(
                "{} does not resolve strictly under {}",
                path.display(),
                root.display()
            ),
        ));
    }
    // Walk root -> path and reject any link on the chain.
    //
    // The walk is over the **caller's literal path**, not the canonicalized one. Walking the
    // canonical path was a no-op check: `canonicalize` resolves every link away, so the chain it
    // produces is symlink-free by construction and this loop could never fire — `contained_under`
    // accepted a symlink placed directly inside the root as long as its target also landed inside
    // the root. Canonicalization proves *where the path ends up*; only the literal chain can prove
    // *how it got there*.
    //
    // Only the segment at or below the root is telex's to police, and "at the root" is decided by
    // resolving each prefix rather than by string matching, so a caller that spells the root
    // differently (a manifest supplies these paths verbatim) is still covered. The root's own
    // ancestors are the operator's business — `/tmp` and `/var` are symlinks on macOS — and the
    // root itself was already resolved above.
    let mut walked = PathBuf::new();
    let mut below_root = false;
    for component in path.components() {
        walked.push(component);
        if !below_root {
            below_root = std::fs::canonicalize(&walked)
                .map(|resolved| resolved == canonical_root)
                .unwrap_or(false);
            continue;
        }
        let meta = std::fs::symlink_metadata(&walked)
            .map_err(|e| io_err("checking owner-private containment chain", e))?;
        if meta.file_type().is_symlink() {
            return Err(unsupported(
                "owner-private path containment",
                format!("{} traverses a symlink", walked.display()),
            ));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & imp::FILE_ATTRIBUTE_REPARSE_POINT_BIT != 0 {
                return Err(unsupported(
                    "owner-private path containment",
                    format!("{} traverses a reparse point", walked.display()),
                ));
            }
        }
    }
    if !below_root {
        // The literal chain never passed through the root, so nothing on it was checked. The
        // resolved path is inside the root, which means it got there through a link above or at
        // the root — exactly the redirection this function exists to refuse.
        return Err(unsupported(
            "owner-private path containment",
            format!(
                "{} reaches {} only by traversing a link",
                path.display(),
                root.display()
            ),
        ));
    }
    Ok(canonical_path)
}

/// Create (or repair) an owner-private directory and return its canonical path.
pub fn ensure_owner_private_dir(path: &Path) -> Result<PathBuf> {
    imp::ensure_owner_private_dir(path)
}

/// Create a private directory if absent; refuse rather than repair an existing ACL.
#[cfg(windows)]
pub(crate) fn open_or_create_owner_private_dir(path: &Path) -> Result<PathBuf> {
    imp::open_or_create_owner_private_dir(path)
}

#[cfg(windows)]
pub(crate) fn open_owner_private_dir(path: &Path) -> Result<PathBuf> {
    imp::open_owner_private_dir(path)
}

/// Windows SIDs this process token may stamp as an object's owner.
///
/// Elevated tokens commonly use `Administrators` as their default owner even
/// though the token user remains the interactive account. Authority checks
/// must accept exactly the token user, token default owner, and owner-capable
/// non-deny-only groups, while continuing to reject every foreign SID.
#[cfg(windows)]
pub(crate) fn windows_self_owner_sid_strings() -> Result<Vec<String>> {
    imp::self_owner_sids().map(<[String]>::to_vec)
}

#[cfg(windows)]
pub(crate) fn windows_account_sid(name: &str) -> Result<String> {
    imp::account_sid(name)
}

#[cfg(windows)]
pub(crate) use imp::task_security_matches;

/// Ensure an external producer directory exists and return its canonical path.
///
/// Windows inherits the surrounding profile's policy without owner/ACL checks or repair.
/// Redirected producer roots are supported; credential containment is checked separately.
/// Unix continues to require the existing owner-private directory policy.
pub fn ensure_producer_root(path: &Path) -> Result<PathBuf> {
    #[cfg(windows)]
    {
        std::fs::create_dir_all(path).map_err(|error| io_err("creating producer root", error))?;
        std::fs::canonicalize(path).map_err(|error| io_err("canonicalizing producer root", error))
    }
    #[cfg(not(windows))]
    {
        imp::ensure_owner_private_producer_root(path)
    }
}

/// Create a brand-new owner-only file containing `bytes` followed by a newline.
///
/// Preserved verbatim from `daemon::platform` — the daemon cap file's on-disk shape depends on the
/// trailing newline, so the exact-bytes writer is a separate function.
pub fn write_owner_only_file(path: &Path, bytes: &[u8]) -> Result<()> {
    imp::write_owner_only_file(path, bytes, true)
}

/// Create a brand-new owner-only file containing exactly `bytes`.
pub fn write_owner_only_file_exact(path: &Path, bytes: &[u8]) -> Result<()> {
    imp::write_owner_only_file(path, bytes, false)
}

/// Absolute, canonical executable path of a live process. Fails closed when it cannot be resolved.
pub fn process_exe_path(pid: u32) -> Result<PathBuf> {
    imp::process_exe_path(pid)
}

/// `(dev, ino)` of the executable file the kernel mapped as the main image of a live process.
///
/// macOS has no `/proc/<pid>/exe`. `proc_pidpath` returns a path, and re-opening a path cannot
/// tell a running image from a file later renamed over it. This instead asks the kernel, through
/// `proc_pidinfo(PROC_PIDREGIONPATHINFO)`, for the vnode behind the process's lowest-addressed
/// file-backed mapping and requires that mapping to be the read-execute, offset-zero image header
/// the kernel maps at exec. The identity is read from the mapped vnode itself, so it is unchanged
/// by a rename, replacement, or unlink of the path the image was started from.
///
/// It needs no privilege or entitlement for a process of the same user, and fails closed (typed
/// `Unsupported`) for another user's process, an exited process, or any address space whose first
/// file-backed mapping is not an image header. The widened `dev` matches `MetadataExt::dev`.
///
/// Callers that name the process by PID must separately bind that PID to one process instance.
#[cfg(target_os = "macos")]
pub fn process_main_image_file_identity(pid: u32) -> Result<(u64, u64)> {
    imp::process_main_image_file_identity(pid)
}

/// Stable machine identity, hashed before it is returned so no raw machine identifier is ever
/// persisted into an intent manifest, status projection, or event log.
pub fn host_id() -> Result<String> {
    imp::raw_host_id().map(|raw| hashed_identity("host", &raw))
}

/// Boot-session identity, hashed like `host_id`. Distinguishes a reused `(pid, start_time)` pair
/// across a reboot — the Linux boot-relative start-time reproducibility hole.
///
/// Resolved once per process. The value is compared for *exact equality* across processes (the
/// attaching CLI writes it into a station intent, the daemon recomputes it), and a disagreement
/// terminates every intent as `foreign_host_or_boot`, so a single stable answer per process is
/// part of the contract rather than an optimization.
pub fn boot_id() -> Result<String> {
    static CACHE: OnceLock<std::result::Result<String, String>> = OnceLock::new();
    match CACHE.get_or_init(|| {
        imp::raw_boot_id(None)
            .map(|raw| hashed_identity("boot", &raw))
            .map_err(|e| e.to_string())
    }) {
        Ok(id) => Ok(id.clone()),
        Err(message) => Err(FsError::Unsupported {
            capability: "boot session identity",
            message: message.clone(),
        }),
    }
}

/// [`boot_id`] with the per-process memoization bypassed.
///
/// `#[doc(hidden)]`: a test seam, not API. Every consumer wants the cached value; a test that
/// asserts "two independent processes agree" must not be able to satisfy itself from a `OnceLock`
/// that was populated once, because that asserts nothing about the resolver at all. This calls the
/// platform resolver each time, which on Windows means exercising the persistence and read-back
/// path on every call.
#[doc(hidden)]
pub fn boot_id_uncached() -> Result<String> {
    imp::raw_boot_id(None).map(|raw| hashed_identity("boot", &raw))
}

/// The test-only scope handed to the platform resolver: an isolated storage namespace, and
/// optionally an observation point inside the cold-start path to synchronize on.
///
/// Private, with private fields, and it appears in no public signature. That is the enforcement:
/// the production resolvers ([`boot_id`], [`boot_id_uncached`]) pass `None`, so there is no value
/// of this type in existence on the production path and therefore no way for the barrier hook to
/// be reached without a caller that first named — and had validated — a test namespace.
#[cfg_attr(not(windows), allow(dead_code))]
struct TestBootIdScope<'a> {
    namespace: &'a str,
    /// Invoked at most once, and only when the pre-lock read found the record missing or invalid:
    /// after that observation, before the mint lock is acquired and the record re-checked. That is
    /// the exact instant a lost-update race is decided, so a test that parks every participant here
    /// makes the race happen by construction rather than by scheduling luck.
    at_cold_start: Option<&'a dyn Fn()>,
}

/// [`boot_id_uncached`] resolved inside an isolated, test-only storage namespace.
///
/// `#[doc(hidden)]`: a test seam, not API, and deliberately **not** an environment variable. The
/// production resolver reads exactly one location (`HKCU\Software\telex` on Windows, the kernel on
/// Unix) and nothing a parent process sets can repoint it — that environment-independence is the
/// whole reason the identity lives in the registry rather than under `%LOCALAPPDATA%`, because two
/// processes that disagree turn every station intent into `foreign_host_or_boot`.
///
/// A cold-start test still has to be able to *delete* the record before racing several processes at
/// it, and doing that to the real per-user record would knock over any daemon running on the
/// developer's machine. So the namespace is passed explicitly by the caller: the library never
/// reads it from the environment, and the concurrency test propagates its own variable to its own
/// child test binaries.
///
/// `namespace` is validated (ASCII alphanumeric, `-`, `_`; 1..=48 bytes) so it can never escape the
/// test container into the production key, and the result carries the same 32-character contract as
/// [`boot_id`].
#[doc(hidden)]
pub fn boot_id_uncached_in_test_namespace(namespace: &str) -> Result<String> {
    validate_test_boot_id_namespace(namespace)?;
    imp::raw_boot_id(Some(TestBootIdScope {
        namespace,
        at_cold_start: None,
    }))
    .map(|raw| hashed_identity("boot", &raw))
}

/// [`boot_id_uncached_in_test_namespace`], with `at_cold_start` invoked at the instant the caller
/// has observed a missing or invalid record and has not yet taken the mint lock.
///
/// `#[doc(hidden)]`: the determinism seam for the cross-process cold-start regression. Without it
/// the test asserts on a race it merely *hopes* occurred — a launch barrier releases twelve
/// processes together, but nothing stops the first one from finishing its whole mint before the
/// twelfth has read the key, in which case the eleven others take the uncontended
/// already-a-record path and a resolver with no serialization at all still passes. Parking every
/// participant here and releasing them together makes "all twelve saw an empty record" a
/// precondition of the assertion rather than a hope.
///
/// It cannot be reached from [`boot_id`] or [`boot_id_uncached`]: the hook travels only inside
/// [`TestBootIdScope`], which the production resolvers never construct, and reaching it at all
/// requires a validated test namespace, so the parked window can never be opened over the real
/// per-user record.
///
/// On hosts whose boot identity comes from the kernel (Linux, macOS) there is no record and no
/// mint, so the resolver has no such instant and the hook is never invoked. That is the parity
/// statement, not an omission: there is no race to make deterministic there.
#[doc(hidden)]
pub fn boot_id_uncached_in_test_namespace_at_cold_start(
    namespace: &str,
    at_cold_start: &dyn Fn(),
) -> Result<String> {
    validate_test_boot_id_namespace(namespace)?;
    imp::raw_boot_id(Some(TestBootIdScope {
        namespace,
        at_cold_start: Some(at_cold_start),
    }))
    .map(|raw| hashed_identity("boot", &raw))
}

/// Delete the persisted record of a test namespace, so the next resolution in it is a cold start.
///
/// `#[doc(hidden)]`: the other half of [`boot_id_uncached_in_test_namespace`]. It can only ever
/// address the validated test container, never the production record. On platforms whose boot
/// identity comes from the kernel (Linux, macOS) nothing is persisted, so this is a no-op — which
/// is the parity statement: there is no mint to race there.
///
/// Deliberately per-namespace, with no "remove every test namespace" companion. A sweep is
/// unscoped by definition, and `cargo test` runs test binaries — and developers run several
/// checkouts — concurrently: one run's cleanup would delete a namespace another run was mid-race
/// in, turning an unrelated suite red for reasons invisible in its own output. Each run owns
/// exactly the namespace it named, and removes exactly that, including on panic.
#[doc(hidden)]
pub fn clear_test_boot_id_namespace(namespace: &str) -> Result<()> {
    validate_test_boot_id_namespace(namespace)?;
    imp::clear_boot_id_namespace(namespace)
}

fn validate_test_boot_id_namespace(namespace: &str) -> Result<()> {
    let acceptable = (1..=48).contains(&namespace.len())
        && namespace
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if !acceptable {
        return Err(FsError::Unsupported {
            capability: "boot session identity",
            message: format!(
                "{namespace:?} is not a usable boot-identity test namespace; it must be 1..=48 \
                 bytes of ASCII alphanumerics, '-', or '_'"
            ),
        });
    }
    Ok(())
}

fn hashed_identity(domain: &str, raw: &str) -> String {
    let mut material = Vec::with_capacity(domain.len() + raw.len() + 1);
    material.extend_from_slice(domain.as_bytes());
    material.push(0x1f);
    material.extend_from_slice(raw.as_bytes());
    sha256_hex(&material)[..32].to_string()
}

// ---------------------------------------------------------------------------------------------
// SHA-256
// ---------------------------------------------------------------------------------------------

/// SHA-256 as lowercase hex.
///
/// Implemented here rather than pulled from `sha2` because `sha2` is only in the dependency graph
/// behind the optional `self-update` feature, and intent identity must be identical in every
/// feature combination (including `--no-default-features --features sqlite`). Adding a mandatory
/// crypto dependency for one hash would be a larger change than 60 lines of a fully specified
/// algorithm, and the identity must never differ between builds.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha256(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    let mut padded = bytes.to_vec();
    padded.push(0x80);
    while padded.len() % 64 != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for (i, word) in chunk.as_chunks::<4>().0.iter().enumerate() {
            w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
            (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

fn system_time_to_ms(time: std::time::SystemTime) -> Option<i64> {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
}

// ---------------------------------------------------------------------------------------------
// Unix
// ---------------------------------------------------------------------------------------------

#[cfg(unix)]
mod imp {
    use super::{io_err, system_time_to_ms, FsError, OwnerOnlyFileMeta, Result};
    use std::io::Read;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    use std::path::{Path, PathBuf};

    pub(super) fn ensure_owner_private_dir(path: &Path) -> Result<PathBuf> {
        match std::fs::symlink_metadata(path) {
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let mut builder = std::fs::DirBuilder::new();
                builder.recursive(true).mode(0o700);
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
                    return Err(io_err("creating owner-private daemon directory", error));
                }
            }
            Err(error) => {
                return Err(io_err("checking owner-private daemon directory", error));
            }
        }
        let link_meta = std::fs::symlink_metadata(path)
            .map_err(|e| io_err("checking owner-private daemon directory", e))?;
        if link_meta.file_type().is_symlink() {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is a symlink", path.display()),
            });
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| io_err("setting owner-private daemon directory permissions", e))?;
        let meta = std::fs::metadata(path)
            .map_err(|e| io_err("checking owner-private daemon directory", e))?;
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!(
                    "{} is owned by uid {}, expected uid {}",
                    path.display(),
                    meta.uid(),
                    uid
                ),
            });
        }
        if meta.mode() & 0o077 != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is group/world accessible", path.display()),
            });
        }
        std::fs::canonicalize(path).map_err(|e| io_err("canonicalizing daemon directory", e))
    }

    /// On Unix the owner-private rule is `chmod 0700` plus a uid check, and POSIX permissions are
    /// not inherited by children, so hardening a shared directory cannot strip access from files
    /// already inside it. The producer-root rule is therefore identical to the plain one here; the
    /// two only diverge on Windows.
    pub(super) fn ensure_owner_private_producer_root(path: &Path) -> Result<PathBuf> {
        ensure_owner_private_dir(path)
    }

    pub(super) fn write_owner_only_file(
        path: &Path,
        bytes: &[u8],
        trailing_newline: bool,
    ) -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .map_err(|e| io_err("creating owner-only daemon capability file", e))?;
        use std::io::Write;
        file.write_all(bytes)
            .map_err(|e| io_err("writing daemon capability file", e))?;
        if trailing_newline {
            file.write_all(b"\n")
                .map_err(|e| io_err("writing daemon capability file", e))?;
        }
        file.sync_all()
            .map_err(|e| io_err("syncing daemon capability file", e))?;
        Ok(())
    }

    pub(super) fn open_owner_only_file(
        path: &Path,
        max_bytes: u64,
    ) -> Result<(std::fs::File, OwnerOnlyFileMeta)> {
        // O_NOFOLLOW: a symlink at the final component fails the open outright, so the checks below
        // and the read that follows are guaranteed to be about the same inode.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(path)
            .map_err(|e| io_err("opening owner-only file", e))?;
        let meta = file
            .metadata()
            .map_err(|e| io_err("inspecting owner-only file", e))?;
        if !meta.file_type().is_file() {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} is not a regular file", path.display()),
            });
        }
        let uid = unsafe { libc::geteuid() };
        if meta.uid() != uid {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!(
                    "{} is owned by uid {}, expected uid {}",
                    path.display(),
                    meta.uid(),
                    uid
                ),
            });
        }
        if meta.mode() & 0o077 != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} is group/world accessible", path.display()),
            });
        }
        if meta.len() > max_bytes {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!(
                    "{} is {} bytes, over the {max_bytes} byte cap",
                    path.display(),
                    meta.len()
                ),
            });
        }
        let modified_ms = meta.modified().ok().and_then(system_time_to_ms);
        Ok((
            file,
            OwnerOnlyFileMeta {
                len: meta.len(),
                modified_ms,
            },
        ))
    }

    pub(super) fn try_lock_exclusive(file: &std::fs::File) -> Result<()> {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if matches!(error.raw_os_error(), Some(libc::EWOULDBLOCK)) {
            return Err(io_err(
                "acquiring owner-private advisory lock",
                std::io::Error::from(std::io::ErrorKind::WouldBlock),
            ));
        }
        Err(io_err("acquiring owner-private advisory lock", error))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn validate_local_advisory_filesystem(
        file: &std::fs::File,
        path: &Path,
    ) -> Result<()> {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } != 0 {
            return Err(io_err(
                "checking advisory-lock filesystem",
                std::io::Error::last_os_error(),
            ));
        }
        // Only filesystems with local kernel lock semantics are trusted. In particular this
        // rejects NFS, CIFS/SMB, 9p, FUSE, and every unknown network-like filesystem.
        const LOCAL_TYPES: &[libc::c_long] = &[
            0x0000_ef53,                     // ext2/3/4
            0x0102_1994,                     // tmpfs
            0x5846_5342,                     // xfs
            0x794c_7630,                     // overlayfs (CI containers)
            0x9123_683e_u64 as libc::c_long, // btrfs
            0x2fc1_2fc1,                     // zfs
        ];
        if !LOCAL_TYPES.contains(&stat.f_type) {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!(
                    "{} is on filesystem type {:#x}, whose local advisory-lock semantics cannot be proven",
                    path.display(),
                    stat.f_type
                ),
            });
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    pub(super) fn validate_local_advisory_filesystem(
        file: &std::fs::File,
        path: &Path,
    ) -> Result<()> {
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } != 0 {
            return Err(io_err(
                "checking advisory-lock filesystem",
                std::io::Error::last_os_error(),
            ));
        }
        let type_len = stat
            .f_fstypename
            .iter()
            .position(|&byte| byte == 0)
            .ok_or_else(|| FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!("{} has an unterminated filesystem type", path.display()),
            })?;
        let type_bytes = stat.f_fstypename[..type_len]
            .iter()
            .map(|&byte| byte as u8)
            .collect::<Vec<_>>();
        let filesystem_type =
            std::str::from_utf8(&type_bytes).map_err(|_| FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!("{} has a non-UTF-8 filesystem type", path.display()),
            })?;
        validate_macos_advisory_filesystem_attributes(path, stat.f_flags, filesystem_type)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn validate_macos_advisory_filesystem_attributes(
        path: &Path,
        flags: u32,
        filesystem_type: &str,
    ) -> Result<()> {
        if flags & libc::MNT_LOCAL as u32 == 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!(
                    "{} is on non-local filesystem type {filesystem_type}",
                    path.display()
                ),
            });
        }
        if flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!(
                    "{} is on filesystem type {filesystem_type}, which ignores ownership",
                    path.display()
                ),
            });
        }
        // APFS and HFS+ provide local kernel flock semantics and enforce Unix ownership/mode bits.
        // Every other type remains unsupported even when it advertises MNT_LOCAL.
        if !matches!(filesystem_type, "apfs" | "hfs") {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!(
                    "{} is on filesystem type {filesystem_type}, whose local advisory-lock semantics cannot be proven",
                    path.display()
                ),
            });
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn validate_local_advisory_filesystem(
        _file: &std::fs::File,
        _path: &Path,
    ) -> Result<()> {
        Err(FsError::Unsupported {
            capability: "owner-private advisory lock",
            message:
                "local advisory-lock filesystem validation is not implemented on this Unix platform"
                    .into(),
        })
    }

    pub(super) fn read_owner_only_file_with_meta(
        path: &Path,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, OwnerOnlyFileMeta)> {
        let (file, meta) = open_owner_only_file(path, max_bytes)?;
        let mut buf = Vec::with_capacity(meta.len as usize);
        file.take(max_bytes + 1)
            .read_to_end(&mut buf)
            .map_err(|e| io_err("reading owner-only file", e))?;
        if buf.len() as u64 > max_bytes {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} grew past the {max_bytes} byte cap", path.display()),
            });
        }
        Ok((buf, meta))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn process_exe_path(pid: u32) -> Result<PathBuf> {
        std::fs::canonicalize(format!("/proc/{pid}/exe")).map_err(|e| FsError::Unsupported {
            capability: "process executable resolution",
            message: format!("cannot verify /proc/{pid}/exe: {e}"),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn process_exe_path(pid: u32) -> Result<PathBuf> {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let bytes = unsafe {
            libc::proc_pidpath(
                pid as libc::c_int,
                buffer.as_mut_ptr() as *mut libc::c_void,
                buffer.len() as u32,
            )
        };
        if bytes <= 0 {
            return Err(FsError::Unsupported {
                capability: "process executable resolution",
                message: format!(
                    "cannot resolve executable path for pid {pid}: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        buffer.truncate(bytes as usize);
        if buffer.last() == Some(&0) {
            buffer.pop();
        }
        let path = PathBuf::from(OsString::from_vec(buffer));
        std::fs::canonicalize(&path).map_err(|e| FsError::Unsupported {
            capability: "process executable resolution",
            message: format!("cannot canonicalize {} for pid {pid}: {e}", path.display()),
        })
    }

    /// `struct proc_regioninfo` from `<sys/proc_info.h>`. The `libc` crate
    /// exposes `vnode_info_path` but not the region flavors, so the fixed
    /// prefix is declared here and size-checked against the Darwin ABI.
    #[cfg(target_os = "macos")]
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct ProcRegionInfo {
        pri_protection: u32,
        pri_max_protection: u32,
        pri_inheritance: u32,
        pri_flags: u32,
        pri_offset: u64,
        pri_behavior: u32,
        pri_user_wired_count: u32,
        pri_user_tag: u32,
        pri_pages_resident: u32,
        pri_pages_shared_now_private: u32,
        pri_pages_swapped_out: u32,
        pri_pages_dirtied: u32,
        pri_ref_count: u32,
        pri_shadow_depth: u32,
        pri_share_mode: u32,
        pri_private_pages_resident: u32,
        pri_shared_pages_resident: u32,
        pri_obj_id: u32,
        pri_depth: u32,
        pri_address: u64,
        pri_size: u64,
    }

    /// `struct proc_regionwithpathinfo` from `<sys/proc_info.h>`.
    #[cfg(target_os = "macos")]
    #[repr(C)]
    struct ProcRegionWithPathInfo {
        prp_prinfo: ProcRegionInfo,
        prp_vip: libc::vnode_info_path,
    }

    #[cfg(target_os = "macos")]
    const _: () = {
        assert!(std::mem::size_of::<ProcRegionInfo>() == 96);
        assert!(std::mem::size_of::<ProcRegionWithPathInfo>() == 1272);
    };

    /// `PROC_PIDREGIONPATHINFO` from `<sys/proc_info.h>`.
    #[cfg(target_os = "macos")]
    const PROC_PIDREGIONPATHINFO: libc::c_int = 8;

    /// Upper bound on address-space regions examined before the walk is
    /// declared indeterminate. The main image is mapped by the kernel at exec
    /// and is found within the first few regions of an ordinary process.
    #[cfg(target_os = "macos")]
    const MAIN_IMAGE_REGION_WALK_LIMIT: usize = 4096;

    /// What one region of the walk contributes to the main-image decision.
    #[cfg(target_os = "macos")]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) struct MappedFileRegion {
        pub protection: u32,
        pub offset: u64,
        pub vnode_type: i32,
        pub dev: u32,
        pub ino: u64,
    }

    /// Decide the main-image identity from the lowest-addressed file-backed
    /// region of a process. That region must be the Mach-O header mapping the
    /// kernel creates at exec: a regular file, mapped from file offset zero,
    /// readable and executable and not writable. Anything else is
    /// indeterminate and refused rather than skipped, so a later mapping can
    /// never stand in for the main image.
    #[cfg(target_os = "macos")]
    pub(super) fn main_image_identity_from_first_file_region(
        region: MappedFileRegion,
    ) -> std::result::Result<(u64, u64), &'static str> {
        const VREG: i32 = 1;
        if region.vnode_type != VREG {
            return Err("lowest file-backed mapping is not a regular file");
        }
        if region.offset != 0 {
            return Err("lowest file-backed mapping does not start at the image header");
        }
        let prot = region.protection as libc::c_int;
        if prot & libc::PROT_READ == 0
            || prot & libc::PROT_EXEC == 0
            || prot & libc::PROT_WRITE != 0
        {
            return Err("lowest file-backed mapping is not a read-execute image mapping");
        }
        if region.ino == 0 {
            return Err("lowest file-backed mapping has no file identity");
        }
        // `st_dev` is a signed 32-bit `dev_t`; widen it exactly as
        // `MetadataExt::dev` does so both sides of a comparison agree.
        Ok((region.dev as i32 as u64, region.ino))
    }

    #[cfg(target_os = "macos")]
    pub(super) fn process_main_image_file_identity(pid: u32) -> Result<(u64, u64)> {
        const CAPABILITY: &str = "running peer executable file identity";
        let unsupported = |message: String| FsError::Unsupported {
            capability: CAPABILITY,
            message,
        };
        let pid_c = libc::c_int::try_from(pid)
            .ok()
            .filter(|pid| *pid > 0)
            .ok_or_else(|| unsupported(format!("pid {pid} is not addressable")))?;
        let size = std::mem::size_of::<ProcRegionWithPathInfo>() as libc::c_int;
        let mut address: u64 = 0;
        for _ in 0..MAIN_IMAGE_REGION_WALK_LIMIT {
            let mut info: ProcRegionWithPathInfo = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is a writable buffer of exactly the size passed.
            // The kernel fills the region at or above `address` and reports
            // the vnode it holds for that mapping, not a path lookup.
            let bytes = unsafe {
                libc::proc_pidinfo(
                    pid_c,
                    PROC_PIDREGIONPATHINFO,
                    address,
                    &mut info as *mut _ as *mut libc::c_void,
                    size,
                )
            };
            if bytes != size {
                return Err(unsupported(format!(
                    "cannot read mapped regions of pid {pid} at {address:#x}: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let region = &info.prp_prinfo;
            let stat = &info.prp_vip.vip_vi.vi_stat;
            let file_backed =
                info.prp_vip.vip_vi.vi_type != 0 || stat.vst_ino != 0 || stat.vst_dev != 0;
            if file_backed {
                return main_image_identity_from_first_file_region(MappedFileRegion {
                    protection: region.pri_protection,
                    offset: region.pri_offset,
                    vnode_type: info.prp_vip.vip_vi.vi_type,
                    dev: stat.vst_dev,
                    ino: stat.vst_ino,
                })
                .map_err(|reason| unsupported(format!("pid {pid}: {reason}")));
            }
            let next = region
                .pri_address
                .checked_add(region.pri_size)
                .filter(|next| *next > address && region.pri_size != 0)
                .ok_or_else(|| {
                    unsupported(format!("mapped regions of pid {pid} do not advance"))
                })?;
            address = next;
        }
        Err(unsupported(format!(
            "pid {pid} has no file-backed mapping in its first {MAIN_IMAGE_REGION_WALK_LIMIT} regions"
        )))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn process_exe_path(_pid: u32) -> Result<PathBuf> {
        Err(FsError::Unsupported {
            capability: "process executable resolution",
            message: "process executable resolution is only wired for Linux and macOS".into(),
        })
    }

    #[cfg(target_os = "linux")]
    pub(super) fn raw_host_id() -> Result<String> {
        for candidate in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
            if let Ok(raw) = std::fs::read_to_string(candidate) {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    return Ok(trimmed.to_string());
                }
            }
        }
        Err(FsError::Unsupported {
            capability: "stable host identity",
            message: "neither /etc/machine-id nor /var/lib/dbus/machine-id is readable".into(),
        })
    }

    #[cfg(target_os = "macos")]
    pub(super) fn raw_host_id() -> Result<String> {
        sysctl_string("kern.uuid").ok_or(FsError::Unsupported {
            capability: "stable host identity",
            message: "sysctl kern.uuid is unavailable".into(),
        })
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn raw_host_id() -> Result<String> {
        Err(FsError::Unsupported {
            capability: "stable host identity",
            message: "host identity is only wired for Linux and macOS".into(),
        })
    }

    /// Linux takes the boot identity straight from the kernel, so there is nothing to mint, nothing
    /// to persist, and therefore no first-writer race for a test scope to isolate or synchronize.
    /// Every process on the host reads the same bytes; the parameter exists only so the
    /// cross-platform seam has one shape.
    #[cfg(target_os = "linux")]
    pub(super) fn raw_boot_id(_scope: Option<super::TestBootIdScope<'_>>) -> Result<String> {
        let raw = std::fs::read_to_string("/proc/sys/kernel/random/boot_id").map_err(|e| {
            FsError::Unsupported {
                capability: "boot session identity",
                message: format!("cannot read /proc/sys/kernel/random/boot_id: {e}"),
            }
        })?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(FsError::Unsupported {
                capability: "boot session identity",
                message: "/proc/sys/kernel/random/boot_id is empty".into(),
            });
        }
        Ok(trimmed.to_string())
    }

    /// macOS derives the identity from `kern.boottime`, which the kernel fixes at boot and every
    /// process reads identically. Same as Linux: no mint, no persistence, no race.
    #[cfg(target_os = "macos")]
    pub(super) fn raw_boot_id(_scope: Option<super::TestBootIdScope<'_>>) -> Result<String> {
        let mut boottime: libc::timeval = unsafe { std::mem::zeroed() };
        let mut size = std::mem::size_of::<libc::timeval>();
        let name = std::ffi::CString::new("kern.boottime").expect("static sysctl name");
        let rc = unsafe {
            libc::sysctlbyname(
                name.as_ptr(),
                &mut boottime as *mut _ as *mut libc::c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || boottime.tv_sec == 0 {
            return Err(FsError::Unsupported {
                capability: "boot session identity",
                message: "sysctl kern.boottime is unavailable".into(),
            });
        }
        Ok(format!("{}.{}", boottime.tv_sec, boottime.tv_usec))
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    pub(super) fn raw_boot_id(_scope: Option<super::TestBootIdScope<'_>>) -> Result<String> {
        Err(FsError::Unsupported {
            capability: "boot session identity",
            message: "boot identity is only wired for Linux and macOS".into(),
        })
    }

    /// Nothing is persisted on Unix — the identity is kernel state — so there is no test record to
    /// remove and no cold start to arrange.
    pub(super) fn clear_boot_id_namespace(_namespace: &str) -> Result<()> {
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn sysctl_string(name: &str) -> Option<String> {
        let cname = std::ffi::CString::new(name).ok()?;
        let mut buf = vec![0u8; 256];
        let mut size = buf.len();
        let rc = unsafe {
            libc::sysctlbyname(
                cname.as_ptr(),
                buf.as_mut_ptr() as *mut libc::c_void,
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size == 0 {
            return None;
        }
        buf.truncate(size);
        while buf.last() == Some(&0) {
            buf.pop();
        }
        String::from_utf8(buf).ok().filter(|s| !s.is_empty())
    }
}

// ---------------------------------------------------------------------------------------------
// Windows
// ---------------------------------------------------------------------------------------------

#[cfg(windows)]
mod imp {
    use super::{io_err, system_time_to_ms, FsError, OwnerOnlyFileMeta, Result};
    use std::ffi::{c_void, OsStr, OsString};
    use std::io::Read;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::fs::MetadataExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle};
    use std::path::{Component, Path, PathBuf, Prefix};
    use std::sync::OnceLock;
    use windows_sys::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ALREADY_EXISTS, ERROR_FILE_NOT_FOUND, HANDLE,
        INVALID_HANDLE_VALUE, PSID, WAIT_ABANDONED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        ConvertStringSidToSidW, GetNamedSecurityInfoW, GetSecurityInfo, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        AclSizeInformation, EqualSid, GetAce, GetAclInformation, GetSecurityDescriptorControl,
        GetSecurityDescriptorDacl, GetSecurityDescriptorOwner, GetTokenInformation, TokenGroups,
        TokenOwner, TokenUser, ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION,
        DACL_SECURITY_INFORMATION, OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        SECURITY_ATTRIBUTES, SE_DACL_PRESENT, TOKEN_GROUPS, TOKEN_INFORMATION_CLASS, TOKEN_OWNER,
        TOKEN_QUERY, TOKEN_USER,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, GetDriveTypeW, LockFileEx, CREATE_NEW,
        FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, OPEN_EXISTING,
    };
    use windows_sys::Win32::System::Registry::{
        RegDeleteKeyExW, RegDeleteTreeW, RegGetValueW, RegSetKeyValueW, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, REG_SZ, RRF_RT_REG_SZ,
    };
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;
    use windows_sys::Win32::System::Threading::{
        CreateMutexW, GetCurrentProcess, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW,
        ReleaseMutex, WaitForSingleObject, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;

    pub(super) const FILE_ATTRIBUTE_REPARSE_POINT_BIT: u32 = FILE_ATTRIBUTE_REPARSE_POINT;

    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    const ACCESS_DENIED_ACE_TYPE: u8 = 1;

    /// `SE_GROUP_OWNER` / `SE_GROUP_USE_FOR_DENY_ONLY` from `winnt.h`. `windows-sys` 0.52 binds the
    /// `TOKEN_GROUPS` struct but not these attribute bits, and they are fixed ABI values.
    const SE_GROUP_OWNER: u32 = 0x0000_0008;
    const SE_GROUP_USE_FOR_DENY_ONLY: u32 = 0x0000_0010;
    const DRIVE_FIXED: u32 = 3;

    /// Whether an ACE trustee is one telex considers safe on an owner-private object.
    ///
    /// The set matches the enforced runtime notion of a strict owner-private descriptor: the
    /// current user, `SYSTEM`, local `Administrators`, and the per-logon-session SID
    /// (`S-1-5-5-X-Y`, which Windows puts in a token's default DACL and which is scoped to this
    /// logon). Everything else — notably `Everyone` (`S-1-1-0`), `Authenticated Users`
    /// (`S-1-5-11`), `Users` (`S-1-5-32-545`), and the broad AppContainer groups
    /// `ALL APPLICATION PACKAGES` (`S-1-15-2-1`) / `ALL RESTRICTED APPLICATION PACKAGES`
    /// (`S-1-15-2-2`) — is refused, so a broadened DACL fails closed rather than being quietly
    /// accepted.
    ///
    /// External producer files use a separate reader; this allowlist remains strict for files
    /// and directories owned by Telex itself.
    fn ace_trustee_is_allowlisted(
        sid: PSID,
        self_sids: &[String],
        system: PSID,
        admins: PSID,
    ) -> (bool, bool) {
        let text = sid_to_string(sid);
        let is_self = text
            .as_deref()
            .is_some_and(|text| self_sids.iter().any(|known| known == text));
        if is_self {
            return (true, true);
        }
        let privileged = unsafe { EqualSid(sid, system) != 0 || EqualSid(sid, admins) != 0 };
        if privileged {
            return (true, false);
        }
        match text {
            Some(text) => (text.starts_with("S-1-5-5-"), false),
            None => (false, false),
        }
    }

    pub(super) fn account_sid(name: &str) -> Result<String> {
        use super::unsupported;
        use windows_sys::Win32::Security::{LookupAccountNameW, SidTypeUser};
        if name.is_empty() || name.contains('\0') {
            return Err(unsupported("account identity", "invalid account name"));
        }
        let name = wide_null(OsStr::new(name));
        let mut sid = [0u32; 17]; // SECURITY_MAX_SID_SIZE is 68 bytes.
        let mut domain = [0u16; 256];
        let mut sid_len = std::mem::size_of_val(&sid) as u32;
        let mut domain_len = domain.len() as u32;
        let mut kind = 0;
        // SAFETY: both output buffers are aligned and sized in the units
        // required by LookupAccountNameW. Only a resolved user SID is valid.
        let ok = unsafe {
            LookupAccountNameW(
                std::ptr::null(),
                name.as_ptr(),
                sid.as_mut_ptr().cast(),
                &mut sid_len,
                domain.as_mut_ptr(),
                &mut domain_len,
                &mut kind,
            )
        };
        if ok == 0 {
            return Err(io_err(
                "resolving scheduled task user",
                std::io::Error::last_os_error(),
            ));
        }
        if kind != SidTypeUser {
            return Err(unsupported("account identity", "expected a user account"));
        }
        sid_to_string(sid.as_mut_ptr().cast()).ok_or_else(|| {
            io_err(
                "formatting scheduled task SID",
                std::io::Error::last_os_error(),
            )
        })
    }

    fn sid_to_string(sid: PSID) -> Option<String> {
        let mut raw: *mut u16 = std::ptr::null_mut();
        let ok = unsafe { ConvertSidToStringSidW(sid, &mut raw) };
        if ok == 0 || raw.is_null() {
            return None;
        }
        let text = unsafe { wide_ptr_to_string(raw) };
        unsafe {
            LocalFree(raw as *mut c_void);
        }
        Some(text)
    }

    /// The SIDs this process may legitimately be the **owner** of an object as.
    ///
    /// This is deliberately not "the token user SID". Windows does not stamp the *user* on objects
    /// a process creates; it stamps the token's **default owner**, and on an elevated
    /// administrator token that is `BUILTIN\Administrators` (S-1-5-32-544), not the user. Every
    /// GitHub Actions Windows runner is such a token, which is why a directory the process had
    /// just created with `create_dir_all` — and a credential file it had just written — were both
    /// refused as "not owned by the current SID". That is the check misreading its own artifacts,
    /// not a real foreign owner.
    ///
    /// The set is therefore taken from the token itself, which is the only authority on the
    /// question:
    ///
    /// * `TokenUser` — the user this process runs as.
    /// * `TokenOwner` — the SID Windows actually stamps on objects this process creates.
    /// * every `TokenGroups` entry carrying `SE_GROUP_OWNER` — Windows' own definition of "a SID
    ///   this token is allowed to assign as an object's owner". Deny-only groups are skipped: on a
    ///   filtered (non-elevated) token `BUILTIN\Administrators` is present but marked
    ///   `SE_GROUP_USE_FOR_DENY_ONLY`, and such a token may *not* own objects as Administrators.
    ///
    /// This does not loosen the posture. A standard user's token yields exactly `{user SID}`, so
    /// the rule is byte-for-byte what it was. An administrator's token additionally admits
    /// `Administrators` — a principal the DACL allowlist (`ace_trustee_is_allowlisted`) already
    /// trusts unconditionally, and one that can take ownership of any object on the machine
    /// regardless. Anything the token does not name is still refused, so a genuinely foreign owner
    /// still fails closed.
    ///
    /// Cached: a process token's identity does not change for the life of the process, and this is
    /// consulted on every owner-private read.
    pub(super) fn self_owner_sids() -> Result<&'static [String]> {
        static CACHE: OnceLock<Vec<String>> = OnceLock::new();
        if let Some(cached) = CACHE.get() {
            return Ok(cached.as_slice());
        }
        let computed = read_self_owner_sids()?;
        Ok(CACHE.get_or_init(|| computed).as_slice())
    }

    fn read_self_owner_sids() -> Result<Vec<String>> {
        let token = current_process_token()?;
        let mut sids: Vec<String> = Vec::new();

        let user = token_information(token.0, TokenUser, "reading token user information")?;
        let token_user = unsafe { &*(user.as_ptr() as *const TOKEN_USER) };
        push_sid(&mut sids, token_user.User.Sid);

        let owner = token_information(token.0, TokenOwner, "reading token owner information")?;
        let token_owner = unsafe { &*(owner.as_ptr() as *const TOKEN_OWNER) };
        push_sid(&mut sids, token_owner.Owner);

        let groups = token_information(token.0, TokenGroups, "reading token groups")?;
        let token_groups = unsafe { &*(groups.as_ptr() as *const TOKEN_GROUPS) };
        let entries = unsafe {
            std::slice::from_raw_parts(
                token_groups.Groups.as_ptr(),
                token_groups.GroupCount as usize,
            )
        };
        for entry in entries {
            if entry.Attributes & SE_GROUP_USE_FOR_DENY_ONLY != 0 {
                continue;
            }
            if entry.Attributes & SE_GROUP_OWNER == 0 {
                continue;
            }
            push_sid(&mut sids, entry.Sid);
        }

        if sids.is_empty() {
            // Fail closed: with no known self SID every owner comparison would be a guess.
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: "the process token named no SID it can own objects as".into(),
            });
        }
        Ok(sids)
    }

    fn push_sid(into: &mut Vec<String>, sid: PSID) {
        if sid.is_null() {
            return;
        }
        if let Some(text) = sid_to_string(sid) {
            if !into.contains(&text) {
                into.push(text);
            }
        }
    }

    /// `GetTokenInformation` with the standard size-then-read dance.
    ///
    /// The buffer is a `Vec<u64>` rather than a `Vec<u8>` so the returned bytes are guaranteed
    /// pointer-aligned: every structure read out of it (`TOKEN_USER`, `TOKEN_OWNER`,
    /// `TOKEN_GROUPS`) starts with a `PSID`, and reading those through a byte-aligned pointer is
    /// undefined behavior.
    fn token_information(
        token: HANDLE,
        class: TOKEN_INFORMATION_CLASS,
        action: &'static str,
    ) -> Result<Vec<u64>> {
        let mut needed = 0u32;
        unsafe {
            GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut needed);
        }
        if needed == 0 {
            return Err(io_err(action, std::io::Error::last_os_error()));
        }
        let mut buf = vec![0u64; needed as usize / std::mem::size_of::<u64>() + 1];
        let ok = unsafe {
            GetTokenInformation(
                token,
                class,
                buf.as_mut_ptr() as *mut c_void,
                needed,
                &mut needed,
            )
        };
        if ok == 0 {
            return Err(io_err(action, std::io::Error::last_os_error()));
        }
        Ok(buf)
    }

    /// Is `owner` a SID this process is allowed to own objects as? See [`self_owner_sids`].
    fn owner_is_self(owner: PSID, self_sids: &[String]) -> bool {
        if owner.is_null() {
            return false;
        }
        match sid_to_string(owner) {
            Some(text) => self_sids.contains(&text),
            None => false,
        }
    }

    /// Owner rejection text that names the SID actually found, so a real foreign-owner refusal is
    /// diagnosable instead of reading as "the check is broken".
    fn foreign_owner_message(path: &Path, owner: PSID) -> String {
        let found = sid_to_string(owner).unwrap_or_else(|| "an unreadable SID".to_string());
        format!(
            "{} is owned by {found}, which is not a SID this process can own objects as",
            path.display()
        )
    }

    /// The owner SID a path actually carries, as a string. Test-only: the enforced paths compare
    /// the raw `PSID` they already hold rather than round-tripping through a `String`.
    #[cfg(test)]
    fn owner_sid_of_path(path: &Path) -> Result<String> {
        let mut sd: *mut c_void = std::ptr::null_mut();
        let mut owner: PSID = std::ptr::null_mut();
        let wide = wide_null(path.as_os_str());
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!(
                    "cannot read owner for {}: {}",
                    path.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                ),
            });
        }
        let _sd_guard = LocalAllocGuard(sd);
        sid_to_string(owner).ok_or_else(|| FsError::Unsupported {
            capability: "owner-private daemon directory",
            message: format!("owner SID for {} is unreadable", path.display()),
        })
    }

    pub(super) fn ensure_owner_private_dir(path: &Path) -> Result<PathBuf> {
        if !path.exists() {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| io_err("creating daemon directory parent", e))?;
            }
            create_owner_only_dir(path)?;
        }
        validate_owner_private_dir_shape(path)?;
        set_owner_only_dir_security(path)?;
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| io_err("canonicalizing daemon directory", e))?;
        validate_owner_private_dir_shape(&canonical)?;
        set_owner_only_dir_security(&canonical)?;
        validate_owner_private_dir_security(&canonical, true)?;
        Ok(canonical)
    }

    pub(super) fn open_or_create_owner_private_dir(path: &Path) -> Result<PathBuf> {
        let parent = path.parent().ok_or_else(|| {
            super::unsupported("owner-private directory", "a directory parent is required")
        })?;
        validate_local_advisory_path(parent)?;
        if !super::path_present(path)? {
            create_owner_only_dir(path)?;
        }
        open_owner_private_dir(path)
    }

    pub(super) fn open_owner_private_dir(path: &Path) -> Result<PathBuf> {
        validate_local_advisory_path(path)?;
        validate_owner_private_dir_shape(path)?;
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| io_err("canonicalizing owner-private directory", e))?;
        validate_owner_private_dir_shape(&canonical)?;
        validate_owner_private_dir_security(&canonical, true)?;
        Ok(canonical)
    }

    pub(super) fn write_owner_only_file(
        path: &Path,
        bytes: &[u8],
        trailing_newline: bool,
    ) -> Result<()> {
        use std::io::Write;
        let sa = owner_only_security_attributes()?;
        let wide = wide_null(path.as_os_str());
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_WRITE,
                0,
                &sa.attrs,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io_err(
                "creating owner-only daemon capability file",
                std::io::Error::last_os_error(),
            ));
        }
        let mut file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        file.write_all(bytes)
            .map_err(|e| io_err("writing daemon capability file", e))?;
        if trailing_newline {
            file.write_all(b"\n")
                .map_err(|e| io_err("writing daemon capability file", e))?;
        }
        file.sync_all()
            .map_err(|e| io_err("syncing daemon capability file", e))?;
        Ok(())
    }

    pub(super) fn open_owner_only_file(
        path: &Path,
        max_bytes: u64,
    ) -> Result<(std::fs::File, OwnerOnlyFileMeta)> {
        open_checked_file(path, max_bytes, true)
    }

    pub(super) fn open_checked_file(
        path: &Path,
        max_bytes: u64,
        owner_private: bool,
    ) -> Result<(std::fs::File, OwnerOnlyFileMeta)> {
        let capability = if owner_private {
            "owner-only file read"
        } else {
            "producer file read"
        };
        let wide = wide_null(path.as_os_str());
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself rather than its target, so a reparse
        // point is *detected* below instead of silently followed.
        //
        // `FILE_SHARE_DELETE | FILE_SHARE_WRITE` alongside `FILE_SHARE_READ`: without
        // `FILE_SHARE_DELETE`, a concurrent `rename`-into-place over a file this handle has open
        // fails with `ERROR_ACCESS_DENIED` on Windows. The colliding pairs are real and
        // cross-process — the daemon scans every manifest in the scope while a CLI `attach` or
        // `finalize` rewrites one, and vice versa — so the missing share flag turned an ordinary
        // race into a hard error on the attach path and a dropped evidence write on the daemon
        // path. Shape/size are validated on this handle; strict callers additionally validate
        // ownership/DACL, while producer callers use the host profile's policy.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                0,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io_err(
                "opening owner-only file",
                std::io::Error::last_os_error(),
            ));
        }
        let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
        let meta = file
            .metadata()
            .map_err(|e| io_err("inspecting owner-only file", e))?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(FsError::Unsupported {
                capability,
                message: format!("{} is a reparse point", path.display()),
            });
        }
        if !meta.is_file() {
            return Err(FsError::Unsupported {
                capability,
                message: format!("{} is not a regular file", path.display()),
            });
        }
        if meta.len() > max_bytes {
            return Err(FsError::Unsupported {
                capability,
                message: format!(
                    "{} is {} bytes, over the {max_bytes} byte cap",
                    path.display(),
                    meta.len()
                ),
            });
        }
        if owner_private {
            validate_owner_private_file_security(file.as_raw_handle() as HANDLE, path)?;
        }
        let modified_ms = meta.modified().ok().and_then(system_time_to_ms);
        Ok((
            file,
            OwnerOnlyFileMeta {
                len: meta.len(),
                modified_ms,
            },
        ))
    }

    pub(super) fn try_lock_exclusive(file: &std::fs::File) -> Result<()> {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let ok = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if ok != 0 {
            return Ok(());
        }
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() == Some(33) {
            return Err(io_err(
                "acquiring owner-private advisory lock",
                std::io::Error::from(std::io::ErrorKind::WouldBlock),
            ));
        }
        Err(io_err("acquiring owner-private advisory lock", error))
    }

    pub(super) fn validate_local_advisory_filesystem(
        _file: &std::fs::File,
        path: &Path,
    ) -> Result<()> {
        validate_local_advisory_path(path)
    }

    pub(super) fn validate_local_advisory_path(path: &Path) -> Result<()> {
        if path.components().any(|component| {
            matches!(
                component,
                Component::Prefix(prefix)
                    if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
            )
        }) {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!("{} is a UNC path", path.display()),
            });
        }
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| io_err("canonicalizing advisory-lock path", e))?;
        let root = canonical
            .ancestors()
            .last()
            .ok_or_else(|| FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!("cannot determine volume root for {}", path.display()),
            })?;
        let wide = wide_null(root.as_os_str());
        let drive_type = unsafe { GetDriveTypeW(wide.as_ptr()) };
        validate_windows_drive_type(path, drive_type)
    }

    fn validate_windows_drive_type(path: &Path, drive_type: u32) -> Result<()> {
        if drive_type != DRIVE_FIXED {
            return Err(FsError::Unsupported {
                capability: "owner-private advisory lock",
                message: format!(
                    "{} is not on a fixed local volume (GetDriveTypeW={drive_type})",
                    path.display()
                ),
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn test_validate_windows_drive_type(path: &Path, drive_type: u32) -> Result<()> {
        validate_windows_drive_type(path, drive_type)
    }

    pub(super) fn read_owner_only_file_with_meta(
        path: &Path,
        max_bytes: u64,
    ) -> Result<(Vec<u8>, OwnerOnlyFileMeta)> {
        let (file, meta) = open_owner_only_file(path, max_bytes)?;
        let mut buf = Vec::with_capacity(meta.len as usize);
        file.take(max_bytes + 1)
            .read_to_end(&mut buf)
            .map_err(|e| io_err("reading owner-only file", e))?;
        if buf.len() as u64 > max_bytes {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} grew past the {max_bytes} byte cap", path.display()),
            });
        }
        Ok((buf, meta))
    }

    /// Per-file Windows owner/DACL validator, modelled on `validate_owner_private_dir_security`.
    ///
    /// Unlike the directory validator this does **not** require a protected (non-inheritable) DACL:
    /// a credential file written by an unrelated same-user producer legitimately carries the
    /// process token's normal current-user/SYSTEM/Administrators inherited DACL. What it does
    /// require is that every ACE names a principal in that allowlist, so `Everyone`,
    /// `Authenticated Users`, `Users`, or any foreign SID makes the read fail closed.
    pub(super) fn validate_owner_private_file_security(handle: HANDLE, path: &Path) -> Result<()> {
        let mut sd: *mut c_void = std::ptr::null_mut();
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let rc = unsafe {
            GetSecurityInfo(
                handle,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!(
                    "cannot read security descriptor for {}: {}",
                    path.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                ),
            });
        }
        let _sd_guard = LocalAllocGuard(sd);

        let self_sids = self_owner_sids()?;
        let system_sid = sid_from_string("S-1-5-18")?;
        let admins_sid = sid_from_string("S-1-5-32-544")?;

        if !owner_is_self(owner, self_sids) {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: foreign_owner_message(path, owner),
            });
        }

        let mut control = 0u16;
        let mut revision = 0u32;
        let ok = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) };
        if ok == 0 || control & SE_DACL_PRESENT == 0 || dacl.is_null() {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} has no DACL", path.display()),
            });
        }

        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        let ok = unsafe {
            GetAclInformation(
                dacl,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok == 0 || info.AceCount == 0 {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!("{} has an empty or unreadable DACL", path.display()),
            });
        }

        let mut grants_self = false;
        for idx in 0..info.AceCount {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            let ok = unsafe { GetAce(dacl, idx, &mut ace_ptr) };
            if ok == 0 || ace_ptr.is_null() {
                return Err(io_err(
                    "reading owner-only file ACE",
                    std::io::Error::last_os_error(),
                ));
            }
            let header = unsafe { &*(ace_ptr as *const windows_sys::Win32::Security::ACE_HEADER) };
            match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE => {
                    let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
                    let sid = (&ace.SidStart as *const u32).cast::<c_void>() as PSID;
                    let (allowed, is_self) =
                        ace_trustee_is_allowlisted(sid, self_sids, system_sid.0, admins_sid.0);
                    if !allowed {
                        return Err(FsError::Unsupported {
                            capability: "owner-only file read",
                            message: format!(
                                "{} grants access to a principal outside the owner allowlist",
                                path.display()
                            ),
                        });
                    }
                    grants_self |= is_self;
                }
                ACCESS_DENIED_ACE_TYPE => {
                    return Err(FsError::Unsupported {
                        capability: "owner-only file read",
                        message: format!("{} contains a deny ACE", path.display()),
                    });
                }
                other => {
                    return Err(FsError::Unsupported {
                        capability: "owner-only file read",
                        message: format!(
                            "{} contains unsupported ACE type {other}",
                            path.display()
                        ),
                    });
                }
            }
        }
        if !grants_self {
            return Err(FsError::Unsupported {
                capability: "owner-only file read",
                message: format!(
                    "{} grants no access to any SID this process owns objects as",
                    path.display()
                ),
            });
        }
        Ok(())
    }

    fn create_owner_only_dir(path: &Path) -> Result<()> {
        let sa = owner_only_security_attributes()?;
        let wide = wide_null(path.as_os_str());
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &sa.attrs) };
        if ok == 0 {
            let err = unsafe { GetLastError() };
            if err == ERROR_ALREADY_EXISTS {
                return Ok(());
            }
            return Err(io_err(
                "creating owner-private daemon directory",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(())
    }

    fn set_owner_only_dir_security(path: &Path) -> Result<()> {
        let sa = owner_only_security_attributes()?;
        let mut dacl_present = 0;
        let mut dacl_defaulted = 0;
        let mut dacl = std::ptr::null_mut();
        let ok = unsafe {
            GetSecurityDescriptorDacl(
                sa.descriptor,
                &mut dacl_present,
                &mut dacl,
                &mut dacl_defaulted,
            )
        };
        if ok == 0 || dacl_present == 0 || dacl.is_null() {
            return Err(io_err(
                "reading owner-private daemon directory DACL",
                std::io::Error::last_os_error(),
            ));
        }
        let mut owner_defaulted = 0;
        let mut owner = std::ptr::null_mut();
        let ok =
            unsafe { GetSecurityDescriptorOwner(sa.descriptor, &mut owner, &mut owner_defaulted) };
        if ok == 0 || owner.is_null() {
            return Err(io_err(
                "reading owner-private daemon directory owner",
                std::io::Error::last_os_error(),
            ));
        }
        let wide = wide_null(path.as_os_str());
        let rc = unsafe {
            SetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                owner,
                std::ptr::null_mut(),
                dacl,
                std::ptr::null_mut(),
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!(
                    "setting DACL for {} failed: {}",
                    path.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                ),
            });
        }
        Ok(())
    }

    fn validate_owner_private_dir_shape(path: &Path) -> Result<()> {
        if path.components().any(|component| {
            matches!(
                component,
                Component::Prefix(prefix)
                    if matches!(prefix.kind(), Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _))
            )
        }) {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is not a local path", path.display()),
            });
        }
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| io_err("checking owner-private daemon directory", e))?;
        if !meta.is_dir() {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is not a directory", path.display()),
            });
        }
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is a reparse point", path.display()),
            });
        }
        Ok(())
    }

    /// Validate a directory's owner and DACL.
    ///
    /// `require_protected` distinguishes the two callers: a directory telex owns outright must
    /// carry an explicit, non-inheriting (`SE_DACL_PROTECTED`) owner-only DACL, while a producer
    /// root telex merely shares only has to be *safe* — owner is the current user and every
    /// allowed ACE names the current user, `SYSTEM`, or local `Administrators`. Both reject
    /// `Everyone`, `Authenticated Users`, `Users`, any foreign SID, and any deny ACE.
    fn validate_owner_private_dir_security(path: &Path, require_protected: bool) -> Result<()> {
        let mut sd: *mut c_void = std::ptr::null_mut();
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let wide = wide_null(path.as_os_str());
        let rc = unsafe {
            GetNamedSecurityInfoW(
                wide.as_ptr(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!(
                    "cannot read security descriptor for {}: {}",
                    path.display(),
                    std::io::Error::from_raw_os_error(rc as i32)
                ),
            });
        }
        let _sd_guard = LocalAllocGuard(sd);

        let self_sids = self_owner_sids()?;
        let system_sid = sid_from_string("S-1-5-18")?;
        let admins_sid = sid_from_string("S-1-5-32-544")?;

        if !owner_is_self(owner, self_sids) {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: foreign_owner_message(path, owner),
            });
        }

        let mut control = 0u16;
        let mut revision = 0u32;
        let ok = unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) };
        if ok == 0
            || control & SE_DACL_PRESENT == 0
            || (require_protected && control & windows_sys::Win32::Security::SE_DACL_PROTECTED == 0)
        {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} does not have a protected explicit DACL", path.display()),
            });
        }
        if dacl.is_null() {
            return Err(FsError::Unsupported {
                capability: "owner-private daemon directory",
                message: format!("{} is missing a DACL", path.display()),
            });
        }

        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        let ok = unsafe {
            GetAclInformation(
                dacl,
                &mut info as *mut _ as *mut c_void,
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        if ok == 0 || info.AceCount == 0 {
            return Err(io_err(
                "reading daemon directory ACL",
                std::io::Error::last_os_error(),
            ));
        }

        for idx in 0..info.AceCount {
            let mut ace_ptr: *mut c_void = std::ptr::null_mut();
            let ok = unsafe { GetAce(dacl, idx, &mut ace_ptr) };
            if ok == 0 || ace_ptr.is_null() {
                return Err(io_err(
                    "reading daemon directory ACE",
                    std::io::Error::last_os_error(),
                ));
            }

            let header = unsafe { &*(ace_ptr as *const windows_sys::Win32::Security::ACE_HEADER) };
            match header.AceType {
                ACCESS_ALLOWED_ACE_TYPE => {
                    let ace = unsafe { &*(ace_ptr as *const ACCESS_ALLOWED_ACE) };
                    let sid = (&ace.SidStart as *const u32).cast::<c_void>() as PSID;
                    let (allowed, _) =
                        ace_trustee_is_allowlisted(sid, self_sids, system_sid.0, admins_sid.0);
                    if !allowed {
                        return Err(FsError::Unsupported {
                            capability: "owner-private daemon directory",
                            message: format!("{} grants access to a non-owner SID", path.display()),
                        });
                    }
                }
                ACCESS_DENIED_ACE_TYPE => {
                    return Err(FsError::Unsupported {
                        capability: "owner-private daemon directory",
                        message: format!("{} contains a deny ACE", path.display()),
                    });
                }
                other => {
                    return Err(FsError::Unsupported {
                        capability: "owner-private daemon directory",
                        message: format!(
                            "{} contains unsupported ACE type {other}",
                            path.display()
                        ),
                    });
                }
            }
        }

        Ok(())
    }

    pub(super) fn process_exe_path(pid: u32) -> Result<PathBuf> {
        let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
        if process == 0 {
            return Err(FsError::Unsupported {
                capability: "process executable resolution",
                message: format!(
                    "cannot open process {pid}: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        let process = Handle(process);
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let ok = unsafe { QueryFullProcessImageNameW(process.0, 0, buf.as_mut_ptr(), &mut len) };
        if ok == 0 {
            return Err(FsError::Unsupported {
                capability: "process executable resolution",
                message: format!(
                    "cannot resolve executable for pid {pid}: {}",
                    std::io::Error::last_os_error()
                ),
            });
        }
        let raw = PathBuf::from(OsString::from_wide(&buf[..len as usize]));
        std::fs::canonicalize(&raw).map_err(|e| FsError::Unsupported {
            capability: "process executable resolution",
            message: format!("cannot canonicalize {} for pid {pid}: {e}", raw.display()),
        })
    }

    pub(super) fn raw_host_id() -> Result<String> {
        let subkey = wide_null(OsStr::new(r"SOFTWARE\Microsoft\Cryptography"));
        let value = wide_null(OsStr::new("MachineGuid"));
        let mut buf = vec![0u16; 128];
        let mut size = (buf.len() * 2) as u32;
        let rc = unsafe {
            RegGetValueW(
                HKEY_LOCAL_MACHINE,
                subkey.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size,
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "stable host identity",
                message: format!(
                    "cannot read HKLM\\SOFTWARE\\Microsoft\\Cryptography\\MachineGuid: {}",
                    std::io::Error::from_raw_os_error(rc as i32)
                ),
            });
        }
        let chars = (size as usize / 2).min(buf.len());
        let mut text = String::from_utf16_lossy(&buf[..chars]);
        text.retain(|c| c != '\0');
        let text = text.trim().to_string();
        if text.is_empty() {
            return Err(FsError::Unsupported {
                capability: "stable host identity",
                message: "MachineGuid is empty".into(),
            });
        }
        Ok(text)
    }

    pub(super) fn raw_boot_id(scope: Option<super::TestBootIdScope<'_>>) -> Result<String> {
        // Windows has no kernel-provided boot identifier, and the obvious derivation
        // (`SystemTime::now() - GetTickCount64()`) is **not stable within one boot**:
        // `GetTickCount64` advances in ~15.6 ms steps while the wall clock does not, so the
        // derived instant jitters across a second boundary a few percent of the time, and any
        // wall-clock step (NTP resync, VM resume, manual change) shifts it outright. Two processes
        // computing it independently — the attaching CLI and the daemon — then disagree, every
        // intent terminates as `foreign_host_or_boot`, and the anti-downgrade guard turns that
        // into a hard refusal of an unrelated `telex attach`.
        //
        // So the identifier is *minted once per boot and persisted*, and the derived instant is
        // used only to decide whether the persisted record still belongs to this boot. Two
        // independent checks have to agree for that:
        //
        // * monotonic uptime must not have gone backwards (a reboot resets it to ~0), and
        // * the derived boot instant must still match within `BOOT_INSTANT_TOLERANCE_MS`, which
        //   absorbs both the tick granularity and an ordinary NTP correction.
        //
        // Persisting is only half the answer, though: the **first** mint of a boot is a
        // read-modify-write across processes, and an unserialized one loses. Cold start is exactly
        // when several telex processes appear at once — a `telex copilot attach` that spawns the
        // daemon, a watcher, a console — and with a plain read/mint/overwrite each of them sees an
        // absent record, mints its own, and overwrites whatever the others wrote. The read-back
        // does not save it: writer A can write and read back its own value *before* writer B
        // overwrites the key, so A returns `A`, B returns `B`, and every process started after
        // them returns `B`. A's station intent is then permanently `foreign_host_or_boot` — the
        // precise failure the persisted record exists to prevent, reintroduced by the race.
        //
        // So the mint is serialized on a user-scoped named mutex and re-checked under it: the
        // first writer of a boot wins, and everyone else adopts the record it left rather than
        // minting a competing one. The uncontended path (a record already exists) never touches
        // the lock. See `BootIdMintLock`.
        const BOOT_INSTANT_TOLERANCE_MS: i64 = 60_000;

        let namespace = scope.as_ref().map(|scope| scope.namespace);
        let key = boot_id_key(namespace);

        let sample_clock = || -> Result<(u64, i64)> {
            let uptime_ms = unsafe { GetTickCount64() };
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .map_err(|_| FsError::Unsupported {
                    capability: "boot session identity",
                    message: "system clock is before the unix epoch".into(),
                })?;
            if uptime_ms == 0 || now_ms < uptime_ms {
                return Err(FsError::Unsupported {
                    capability: "boot session identity",
                    message: "system uptime is unavailable".into(),
                });
            }
            Ok((uptime_ms, (now_ms - uptime_ms) as i64))
        };

        let read_valid = |uptime_ms: u64, boot_instant_ms: i64| -> Option<String> {
            let record: BootIdRecord = serde_json::from_str(&read_boot_id_record(&key)?).ok()?;
            // Monotonic uptime, with the same tolerance as the instant check: a reboot resets
            // uptime to ~0 against a stored value of hours or days, so the slack costs nothing —
            // and without it two processes sampling `GetTickCount64` milliseconds apart disagree
            // about whose record is newer and each mint their own id, which is the disagreement
            // this whole mechanism exists to remove.
            let uptime_monotonic =
                uptime_ms.saturating_add(BOOT_INSTANT_TOLERANCE_MS as u64) >= record.uptime_ms;
            let same_instant =
                (boot_instant_ms - record.boot_instant_ms).abs() <= BOOT_INSTANT_TOLERANCE_MS;
            (uptime_monotonic && same_instant && !record.id.is_empty()).then_some(record.id)
        };

        let (uptime_ms, boot_instant_ms) = sample_clock()?;
        if let Some(id) = read_valid(uptime_ms, boot_instant_ms) {
            return Ok(id);
        }

        // No usable record: this process is a candidate first writer. Everything from here — the
        // re-check, the mint, the write, the read-back — happens under the lock, so exactly one
        // process per boot can reach the mint with the key still empty. A lock that cannot be
        // taken is a hard failure, not a licence to race: see `BootIdMintLock`.
        //
        // The observation above is the instant a lost-update race is decided, so it is also where
        // the cross-process regression test parks every participant before releasing them into the
        // lock together. `at_cold_start` is `None` on every production path — it can only travel
        // inside a `TestBootIdScope`, which `boot_id`/`boot_id_uncached` never construct.
        if let Some(at_cold_start) = scope.as_ref().and_then(|scope| scope.at_cold_start) {
            at_cold_start();
        }

        let _mint = BootIdMintLock::acquire(namespace)?;

        // Re-sample rather than reuse the pre-lock reading: the wait is bounded but not
        // instantaneous, and the record we are about to judge may have been written during it.
        let (uptime_ms, boot_instant_ms) = sample_clock()?;
        if let Some(id) = read_valid(uptime_ms, boot_instant_ms) {
            return Ok(id);
        }

        let mut bytes = [0u8; 16];
        getrandom::getrandom(&mut bytes).map_err(|e| FsError::Unsupported {
            capability: "boot session identity",
            message: format!("generating a boot session id: {e}"),
        })?;
        let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        let record = BootIdRecord {
            id: id.clone(),
            boot_instant_ms,
            uptime_ms,
        };
        let encoded = serde_json::to_string(&record).map_err(|e| FsError::Unsupported {
            capability: "boot session identity",
            message: format!("serializing the boot session id: {e}"),
        })?;
        // Fail **explicitly** when the record cannot be persisted or read back, rather than
        // returning a per-process value. See `resolve_minted_boot_id`. The read-back still matters
        // under the lock: it is what proves the write actually landed in the key the next process
        // will read.
        resolve_minted_boot_id(
            write_boot_id_record(&key, &encoded),
            read_valid(uptime_ms, boot_instant_ms),
        )
    }

    /// Decide the outcome of a mint: persisted and read back, or an explicit failure.
    ///
    /// Extracted so the failure branch is reachable from a test on any host — denying a write to
    /// `HKCU\Software\telex` for real would mean changing the machine the suite runs on, so the
    /// decision is tested rather than the ACL.
    ///
    /// The tempting degradation this replaces — "keep a usable id for *this* process" — is not a
    /// degradation at all. The value is compared for **exact equality** across processes: the
    /// attaching CLI writes it into a station intent, the daemon recomputes it. A per-process id
    /// therefore makes every intent `foreign_host_or_boot` the instant anyone else reads it, which
    /// is terminal; GC then removes the record as a foreign identity with a dead producer; and the
    /// anti-downgrade guard turns the same condition into a hard refusal of an unrelated
    /// `telex attach`. Silently minting an identity that is *guaranteed* to disagree is strictly
    /// worse than saying so — an explicit error surfaces at `copilot attach`, naming the cause,
    /// instead of as an unexplained recovery failure hours later. `boot_id()` memoizes the error
    /// too, so the answer is at least consistent for the life of the process.
    fn resolve_minted_boot_id(written: Result<()>, read_back: Option<String>) -> Result<String> {
        written?;
        // Re-read rather than trusting our own write: two processes minting at the same instant
        // both write, and the read-back is what makes them converge on one value instead of each
        // keeping its own — which is precisely the cross-process disagreement being removed. A
        // read-back that does not come back is the same failure as a write that did not land.
        read_back.ok_or(FsError::Unsupported {
            capability: "boot session identity",
            message: "the persisted boot session id could not be read back".into(),
        })
    }

    #[derive(serde::Serialize, serde::Deserialize)]
    struct BootIdRecord {
        id: String,
        boot_instant_ms: i64,
        uptime_ms: u64,
    }

    /// Where the per-boot identifier is persisted: `HKCU\Software\telex`.
    ///
    /// The per-user registry rather than a file under `%LOCALAPPDATA%` **because it is
    /// environment-independent**. Two processes must agree on this value or every station intent
    /// fails closed as `foreign_host_or_boot`, and any file location is reachable only through an
    /// environment variable that a parent process (or telex's own test harness) can repoint,
    /// which would reintroduce the disagreement by a different route.
    const BOOT_ID_KEY: &str = "Software\\telex";
    const BOOT_ID_VALUE: &str = "BootSessionId";

    /// Container for the isolated namespaces the concurrency test resolves in. Production never
    /// writes here, and a test namespace can never address `BOOT_ID_KEY` itself: the namespace is
    /// validated to ASCII alphanumerics, `-`, and `_` before it reaches this function, so it can
    /// contribute neither a `\` nor a `..` to the path.
    const BOOT_ID_TEST_KEY: &str = "Software\\telex\\TestBootSessions";

    fn boot_id_key(namespace: Option<&str>) -> String {
        match namespace {
            None => BOOT_ID_KEY.to_string(),
            Some(namespace) => format!("{BOOT_ID_TEST_KEY}\\{namespace}"),
        }
    }

    /// Serializes the **first** mint of a boot across processes of one user.
    ///
    /// A named mutex, not a registry convention, because the registry has no atomic
    /// compare-and-set on a value: `RegSetKeyValueW` is an unconditional overwrite, so
    /// read/mint/write is a lost-update race no ordering of those three calls can close.
    ///
    /// The lock has to cover exactly the set of processes that can write the record, and that set
    /// is defined by `HKCU`: one per *user*, shared by every Terminal Services session that user is
    /// logged into. So the name is `Global\` — the machine-wide object namespace — with the token
    /// user's SID appended. Two users never contend (different SIDs, different `HKCU` hives, so
    /// blocking each other would be pure interference), while the console session and a concurrent
    /// RDP session of the *same* user do contend, which is correct: they share one `HKCU`, so
    /// cold-starting together is exactly the lost update this exists to prevent. Elevated and
    /// non-elevated processes of one user share the SID too, so a UAC split token also serializes.
    ///
    /// `Local\` — the per-session namespace — was the earlier scope and is wrong for this reason:
    /// it is narrower than the resource it guards. Two logon sessions of one user would serialize
    /// on two different objects while writing the same key.
    ///
    /// `Global\` costs nothing here. `SeCreateGlobalPrivilege` — which an ordinary interactive user
    /// does not hold — gates only *section* (file-mapping) and *symbolic link* objects in that
    /// namespace; events, semaphores and mutexes are exempt, so a standard non-elevated user in an
    /// RDP session creates this mutex successfully. Should some hardened configuration refuse it
    /// anyway, `CreateMutexW` fails and the mint fails with it — closed, not unserialized.
    ///
    /// The mutex is created with the same owner-only descriptor as every other object telex
    /// creates, so it cannot be squatted: another user's process that guesses the name gets
    /// `ERROR_ACCESS_DENIED` from `CreateMutexW`, and telex's own mint fails closed rather than
    /// proceeding unserialized if someone squats the name first.
    ///
    /// Every failure here is fatal to the mint. The alternative — "the lock did not work, mint
    /// anyway" — is precisely the unserialized write this exists to remove, and it produces an
    /// identity guaranteed to disagree with the one another process persisted, which is terminal
    /// for every station intent that carries it. An error naming the lock is strictly better.
    ///
    /// `WAIT_ABANDONED` counts as acquired: it means a previous holder died mid-mint, and the
    /// caller re-reads and re-validates the record under the lock before doing anything with it,
    /// so a partially finished mint is judged on its merits like any other stored record.
    struct BootIdMintLock(Handle);

    /// The mint lock's object name: machine-wide namespace, user-scoped identity, test namespace
    /// suffix when there is one.
    ///
    /// Extracted so the scope is assertable — `the_mint_lock_is_global_and_user_scoped` pins both
    /// halves, because either one silently narrowing (back to `Local\`, or dropping the SID)
    /// reintroduces a lost-update window that no in-process test can observe.
    fn mint_lock_name(namespace: Option<&str>) -> Result<String> {
        let sid = current_user_sid()?;
        Ok(match namespace {
            None => format!("Global\\telex-boot-session-mint-{sid}"),
            Some(namespace) => format!("Global\\telex-boot-session-mint-{sid}-{namespace}"),
        })
    }

    impl BootIdMintLock {
        /// How long to wait for another process's mint. A mint is a few registry calls, so this is
        /// orders of magnitude more than it needs; it exists so a wedged holder surfaces as a named
        /// error instead of hanging `telex copilot attach` forever.
        const TIMEOUT_MS: u32 = 30_000;

        fn acquire(namespace: Option<&str>) -> Result<Self> {
            let name = mint_lock_name(namespace)?;
            let sa = owner_only_security_attributes()?;
            let wide = wide_null(OsStr::new(&name));
            // `bInitialOwner = FALSE`: take ownership only through the wait below, so the
            // created-vs-opened distinction never has to be interpreted.
            let raw = unsafe { CreateMutexW(&sa.attrs, 0, wide.as_ptr()) };
            if raw == 0 {
                return Err(FsError::Unsupported {
                    capability: "boot session identity",
                    message: format!(
                        "cannot open the boot session mint lock: {}",
                        std::io::Error::last_os_error()
                    ),
                });
            }
            let handle = Handle(raw);
            match unsafe { WaitForSingleObject(handle.0, Self::TIMEOUT_MS) } {
                WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(Self(handle)),
                WAIT_TIMEOUT => Err(FsError::Unsupported {
                    capability: "boot session identity",
                    message: format!(
                        "another process held the boot session mint lock for more than {} ms",
                        Self::TIMEOUT_MS
                    ),
                }),
                _ => Err(FsError::Unsupported {
                    capability: "boot session identity",
                    message: format!(
                        "waiting for the boot session mint lock: {}",
                        std::io::Error::last_os_error()
                    ),
                }),
            }
        }
    }

    impl Drop for BootIdMintLock {
        fn drop(&mut self) {
            unsafe {
                ReleaseMutex(self.0 .0);
            }
        }
    }

    /// Remove a test namespace's persisted record so the next resolution in it is a cold start.
    ///
    /// Only reachable through `platform_fs::clear_test_boot_id_namespace`, which validates the
    /// namespace, so this addresses a subkey of `BOOT_ID_TEST_KEY` and never the production record.
    ///
    /// Scoped to the one namespace, never the whole container: `cargo test` runs test binaries
    /// concurrently and developers run several checkouts at once, so a container-wide sweep would
    /// delete a namespace another run was mid-race in. The container key itself is removed
    /// best-effort afterwards, which is safe precisely because `RegDeleteKeyExW` refuses a key that
    /// still has subkeys — a concurrent run's namespace keeps it alive.
    pub(super) fn clear_boot_id_namespace(namespace: &str) -> Result<()> {
        let key = boot_id_key(Some(namespace));
        debug_assert_ne!(key, BOOT_ID_KEY);
        let wide = wide_null(OsStr::new(&key));
        // `RegDeleteTreeW` clears the values and subkeys; the now-empty key itself is removed
        // best-effort so a long-lived profile does not accumulate one per test run.
        let rc = unsafe { RegDeleteTreeW(HKEY_CURRENT_USER, wide.as_ptr()) };
        if rc != 0 && rc != ERROR_FILE_NOT_FOUND {
            return Err(FsError::Unsupported {
                capability: "boot session identity",
                message: format!(
                    "clearing the boot session test namespace failed with status {rc}"
                ),
            });
        }
        let container = wide_null(OsStr::new(BOOT_ID_TEST_KEY));
        unsafe {
            RegDeleteKeyExW(HKEY_CURRENT_USER, wide.as_ptr(), 0, 0);
            RegDeleteKeyExW(HKEY_CURRENT_USER, container.as_ptr(), 0, 0);
        }
        Ok(())
    }

    fn read_boot_id_record(key: &str) -> Option<String> {
        let key = wide_null(std::ffi::OsStr::new(key));
        let value = wide_null(std::ffi::OsStr::new(BOOT_ID_VALUE));
        let mut size: u32 = 0;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut size,
            )
        };
        if rc != 0 || size == 0 {
            return None;
        }
        let mut buf = vec![0u16; (size as usize).div_ceil(2)];
        let mut size_out = size;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr() as *mut c_void,
                &mut size_out,
            )
        };
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    fn write_boot_id_record(key: &str, json: &str) -> Result<()> {
        let key = wide_null(std::ffi::OsStr::new(key));
        let value = wide_null(std::ffi::OsStr::new(BOOT_ID_VALUE));
        let data = wide_null(std::ffi::OsStr::new(json));
        let bytes = (data.len() * 2) as u32;
        let rc = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                value.as_ptr(),
                REG_SZ,
                data.as_ptr() as *const c_void,
                bytes,
            )
        };
        if rc != 0 {
            return Err(FsError::Unsupported {
                capability: "boot session identity",
                message: format!("persisting the boot session id failed with status {rc}"),
            });
        }
        Ok(())
    }

    fn current_user_sid() -> Result<String> {
        let token = current_process_token()?;
        sid_string_from_token(token.0)
    }

    fn current_process_token() -> Result<Handle> {
        let mut token = 0isize;
        let ok = unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) };
        if ok == 0 {
            return Err(io_err(
                "opening process token",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(Handle(token))
    }

    fn sid_string_from_token(token: HANDLE) -> Result<String> {
        let buf = token_information(token, TokenUser, "reading token user information")?;
        let token_user = unsafe { &*(buf.as_ptr() as *const TOKEN_USER) };
        sid_to_string(token_user.User.Sid)
            .ok_or_else(|| io_err("converting SID to string", std::io::Error::last_os_error()))
    }

    struct OwnedSid(PSID);

    impl Drop for OwnedSid {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    fn sid_from_string(sid: &str) -> Result<OwnedSid> {
        let wide = wide_null(OsStr::new(sid));
        let mut raw: PSID = std::ptr::null_mut();
        let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut raw) };
        if ok == 0 || raw.is_null() {
            return Err(io_err(
                "converting SID string",
                std::io::Error::last_os_error(),
            ));
        }
        Ok(OwnedSid(raw))
    }

    struct LocalAllocGuard(*mut c_void);

    /// Scheduler SDDL is a serialization, not an identity. Windows may add
    /// SE_DACL_AUTO_INHERITED, reorder ACEs or use aliases for well-known SIDs.
    pub(crate) fn task_security_matches(sddl: &[u16], user: &str) -> Result<bool> {
        use windows_sys::Win32::Security::{
            ACE_HEADER, SE_DACL_AUTO_INHERIT_REQ, SE_DACL_DEFAULTED, SE_DACL_PROTECTED,
        };
        use windows_sys::Win32::Storage::FileSystem::FILE_ALL_ACCESS;

        if sddl.contains(&0) || user.contains('\0') {
            return Ok(false);
        }
        let wide: Vec<_> = sddl.iter().copied().chain([0]).collect();
        let expected = [
            sid_from_string(user)?,
            sid_from_string("S-1-5-18")?,
            sid_from_string("S-1-5-32-544")?,
        ];
        let mut sd = std::ptr::null_mut();
        // SAFETY: Windows parses the terminated SDDL and owns the layout of
        // the resulting descriptor. All borrowed SIDs and ACEs are used only
        // while that allocation and the three owned trustee SIDs are live.
        unsafe {
            if ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut sd,
                std::ptr::null_mut(),
            ) == 0
            {
                return Err(io_err(
                    "decoding scheduled task security",
                    std::io::Error::last_os_error(),
                ));
            }
            let _guard = LocalAllocGuard(sd);
            let (mut control, mut revision, mut present, mut defaulted) = (0, 0, 0, 0);
            let mut owner = std::ptr::null_mut();
            let mut dacl = std::ptr::null_mut();
            if GetSecurityDescriptorOwner(sd, &mut owner, &mut defaulted) == 0
                || owner.is_null()
                || EqualSid(owner, expected[0].0) == 0
                || GetSecurityDescriptorControl(sd, &mut control, &mut revision) == 0
                || control & SE_DACL_PROTECTED == 0
                || control & (SE_DACL_AUTO_INHERIT_REQ | SE_DACL_DEFAULTED) != 0
                || GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted) == 0
                || present == 0
                || dacl.is_null()
                || usize::from((*dacl).AceCount) != expected.len()
            {
                return Ok(false);
            }
            let mut seen = [false; 3];
            for index in 0..u32::from((*dacl).AceCount) {
                let mut raw = std::ptr::null_mut();
                if GetAce(dacl, index, &mut raw) == 0 || raw.is_null() {
                    return Ok(false);
                }
                let header = &*raw.cast::<ACE_HEADER>();
                if header.AceType != ACCESS_ALLOWED_ACE_TYPE || header.AceFlags != 0 {
                    return Ok(false);
                }
                let ace = &*raw.cast::<ACCESS_ALLOWED_ACE>();
                let sid = std::ptr::addr_of!(ace.SidStart).cast_mut().cast();
                let Some(slot) = expected
                    .iter()
                    .position(|trustee| EqualSid(sid, trustee.0) != 0)
                else {
                    return Ok(false);
                };
                if seen[slot] || ace.Mask != FILE_ALL_ACCESS {
                    return Ok(false);
                }
                seen[slot] = true;
            }
            Ok(true)
        }
    }

    impl Drop for LocalAllocGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    LocalFree(self.0);
                }
            }
        }
    }

    struct OwnerOnlySecurityAttributes {
        attrs: SECURITY_ATTRIBUTES,
        descriptor: *mut c_void,
    }

    impl Drop for OwnerOnlySecurityAttributes {
        fn drop(&mut self) {
            if !self.descriptor.is_null() {
                unsafe {
                    LocalFree(self.descriptor);
                }
            }
        }
    }

    fn owner_only_security_attributes() -> Result<OwnerOnlySecurityAttributes> {
        let sid = current_user_sid()?;
        let sddl = format!("O:{sid}G:{sid}D:P(A;;GA;;;{sid})");
        let wide = wide_null(OsStr::new(&sddl));
        let mut descriptor: *mut c_void = std::ptr::null_mut();
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(FsError::Unsupported {
                capability: "owner-only Windows security descriptor",
                message: std::io::Error::last_os_error().to_string(),
            });
        }
        Ok(OwnerOnlySecurityAttributes {
            attrs: SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: descriptor,
                bInheritHandle: 0,
            },
            descriptor,
        })
    }

    struct Handle(HANDLE);

    impl Drop for Handle {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }

    fn wide_null(s: &OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    unsafe fn wide_ptr_to_string(ptr: *const u16) -> String {
        let mut len = 0usize;
        while *ptr.add(len) != 0 {
            len += 1;
        }
        String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len))
    }

    #[cfg(test)]
    mod boot_id_tests {
        use super::*;

        /// The owner rule admits exactly what this process's token says it may own — and nothing
        /// else.
        ///
        /// The regression: the rule compared an object's owner against `TokenUser` alone. Windows
        /// does not stamp the user on objects a process creates; it stamps the token's *default
        /// owner*, which on an elevated administrator token (every GitHub Actions Windows runner,
        /// and any developer running from an elevated shell) is `BUILTIN\Administrators`. So a
        /// directory the process had just created and a credential file it had just written were
        /// both refused as foreign-owned, and `telex copilot attach` could not secure its own
        /// bridge producer root.
        ///
        /// Both halves are asserted together on purpose. The first alone would be satisfied by
        /// deleting the owner check; the second alone would be satisfied by keeping the broken one.
        #[test]
        fn the_owner_rule_admits_this_processs_own_objects_and_no_foreign_sid() {
            let dir = std::env::temp_dir().join(format!(
                "telex-owner-rule-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let file = dir.join("registry.json");
            std::fs::write(&file, b"{}").expect("write");

            let selves = self_owner_sids().expect("token owner SIDs");
            assert!(
                selves.contains(&current_user_sid().expect("token user SID")),
                "the token user is always a SID this process may own objects as"
            );

            // Whatever SID Windows stamped on the two objects this process just created has to be
            // admissible, or the rule rejects its own artifacts.
            for made_here in [dir.as_path(), file.as_path()] {
                let owner = owner_sid_of_path(made_here).expect("owner SID");
                assert!(
                    selves.contains(&owner),
                    "{} was created by this process and is owned by {owner}, which the owner rule \
                     refused; on an elevated token that SID is BUILTIN\\Administrators",
                    made_here.display()
                );
            }

            // Not a blanket accept. None of these can ever carry `SE_GROUP_OWNER`, so they must
            // stay outside the set on every host, elevated or not.
            for foreign in [
                "S-1-1-0",                                        // Everyone
                "S-1-5-11",                                       // Authenticated Users
                "S-1-5-21-1111111111-2222222222-3333333333-1001", // a foreign user
            ] {
                assert!(
                    !selves.iter().any(|known| known == foreign),
                    "{foreign} must never be treated as a SID this process owns objects as"
                );
                let sid = sid_from_string(foreign).expect("parse SID");
                assert!(
                    !owner_is_self(sid.0, selves),
                    "an object owned by {foreign} must still fail closed"
                );
            }

            let _ = std::fs::remove_dir_all(&dir);
        }

        /// A filtered (non-elevated) token carries `BUILTIN\Administrators` as
        /// `SE_GROUP_USE_FOR_DENY_ONLY`, and such a token may not own objects as Administrators.
        /// Admitting a deny-only group would be a real widening, so the deny-only filter is pinned
        /// against the token this test actually runs under.
        #[test]
        fn a_deny_only_group_is_never_a_self_owner() {
            let token = current_process_token().expect("process token");
            let groups =
                token_information(token.0, TokenGroups, "reading token groups").expect("groups");
            let token_groups = unsafe { &*(groups.as_ptr() as *const TOKEN_GROUPS) };
            let entries = unsafe {
                std::slice::from_raw_parts(
                    token_groups.Groups.as_ptr(),
                    token_groups.GroupCount as usize,
                )
            };
            let selves = self_owner_sids().expect("token owner SIDs");
            for entry in entries {
                if entry.Attributes & SE_GROUP_USE_FOR_DENY_ONLY == 0 {
                    continue;
                }
                let Some(text) = sid_to_string(entry.Sid) else {
                    continue;
                };
                assert!(
                    !selves.contains(&text),
                    "{text} is deny-only on this token and must not be an admissible owner"
                );
            }
        }

        /// The test container is a container: it can never resolve to the production record, and the
        /// production record never gains a namespace suffix.
        #[test]
        fn a_test_namespace_is_contained_and_distinct_from_the_production_record() {
            assert_eq!(boot_id_key(None), BOOT_ID_KEY);
            let scoped = boot_id_key(Some("ns"));
            assert_eq!(scoped, format!("{BOOT_ID_TEST_KEY}\\ns"));
            assert_ne!(scoped, BOOT_ID_KEY);
            assert!(
                scoped.starts_with(&format!("{BOOT_ID_KEY}\\")),
                "the container stays under the product's own key, got {scoped}"
            );
        }

        /// The mint lock's scope: machine-wide namespace, per-user identity.
        ///
        /// Both halves matter and neither is observable from a passing functional test, because a
        /// too-narrow lock only loses when two logon sessions of one user cold-start together.
        /// `Global\` because the record it guards is `HKCU` — one hive per *user*, shared across
        /// every Terminal Services session that user is signed into, so a `Local\` (per-session)
        /// object is narrower than the resource. The SID because two users must **not** contend:
        /// they have different hives, and blocking each other would be interference, not safety.
        #[test]
        fn the_mint_lock_is_global_and_user_scoped() {
            let sid = current_user_sid().expect("the token user SID");
            let production = mint_lock_name(None).expect("the production mint lock name");
            assert!(
                production.starts_with("Global\\"),
                "the mint lock must live in the machine-wide namespace so two logon sessions of \
                 one user serialize on the same object, got {production}"
            );
            assert!(
                production.contains(&sid),
                "the mint lock must be scoped to the token user, so users with different HKCU \
                 hives never block each other, got {production}"
            );

            let scoped = mint_lock_name(Some("ns")).expect("a namespaced mint lock name");
            assert!(scoped.starts_with("Global\\"), "got {scoped}");
            assert!(scoped.contains(&sid), "got {scoped}");
            assert_ne!(
                scoped, production,
                "a test namespace must never contend with the production mint"
            );
            assert!(scoped.ends_with("-ns"), "got {scoped}");
        }

        /// `Global\` is reachable without `SeCreateGlobalPrivilege`.
        ///
        /// The privilege — which an ordinary interactive user does not hold — gates *section* and
        /// *symbolic link* objects in the global namespace, not mutexes. This asserts that on the
        /// host actually running the suite, so the scope widening above cannot turn the mint into a
        /// hard failure for exactly the non-elevated, RDP-session users it is meant to protect. A
        /// failure here is the fail-closed path working as designed and reported as such.
        #[test]
        fn the_global_mint_lock_is_creatable_without_extra_privilege() {
            let namespace = format!("unit-global-{}", std::process::id());
            let held = BootIdMintLock::acquire(Some(&namespace)).unwrap_or_else(|e| {
                panic!(
                    "creating the Global\\ mint lock failed on this host ({e}); the boot identity \
                     mint fails closed rather than racing, but every cold start on this host now \
                     errors"
                )
            });
            drop(held);
        }

        /// The mint lock actually excludes a second holder.
        ///
        /// Asserted across threads because a Windows mutex is owned by a *thread*: a second
        /// acquisition on the same thread would be granted by recursion and prove nothing. This is
        /// the in-process half of the guarantee; the cross-process half — several processes
        /// cold-starting at once and resolving one identity — is
        /// `tests/boot_identity.rs::a_concurrent_cold_start_resolves_exactly_one_boot_identity`.
        #[test]
        fn the_mint_lock_excludes_a_second_holder() {
            let namespace = format!("unit-lock-{}", std::process::id());
            let held = BootIdMintLock::acquire(Some(&namespace)).expect("first holder");
            let (tx, rx) = std::sync::mpsc::channel();
            let contender = std::thread::spawn(move || {
                let _second = BootIdMintLock::acquire(Some(&namespace)).expect("second holder");
                let _ = tx.send(());
            });
            assert!(
                rx.recv_timeout(std::time::Duration::from_millis(250))
                    .is_err(),
                "a second holder was admitted while the mint lock was held, so two processes can \
                 mint competing boot identities at once"
            );
            drop(held);
            rx.recv_timeout(std::time::Duration::from_secs(30))
                .expect("the contender must be admitted once the lock is released");
            contender.join().expect("contender thread");
        }

        /// A host where the per-boot record cannot be persisted, or cannot be read back, must
        /// produce an **explicit** failure rather than a per-process value.
        ///
        /// Denying a write to `HKCU\Software\telex` for real would mean mutating the machine the
        /// suite runs on, so the decision is driven directly. The regression this pins is the old
        /// `if write_boot_id_record(&encoded).is_err() { return Ok(id) }`: every process then
        /// minted its own identity, every station intent written by one and read by another
        /// terminated as `foreign_host_or_boot`, GC removed those records as foreign identities
        /// with dead producers, and the anti-downgrade guard turned the same condition into a hard
        /// refusal of unrelated attaches — all with no error anywhere naming the cause.
        #[test]
        fn a_boot_id_that_cannot_be_persisted_fails_explicitly() {
            let denied = || {
                Err(FsError::Unsupported {
                    capability: "boot session identity",
                    message: "persisting the boot session id failed with status 5".into(),
                })
            };
            let err = resolve_minted_boot_id(denied(), Some("would-have-been-used".to_string()))
                .expect_err("a denied persist must not yield a usable per-process identity");
            let message = err.to_string();
            assert!(
                message.contains("persisting the boot session id"),
                "the failure must name its cause, got {message}"
            );

            let err = resolve_minted_boot_id(Ok(()), None)
                .expect_err("a write that cannot be read back is the same failure");
            assert!(
                err.to_string().contains("could not be read back"),
                "got {err}"
            );

            // The success path is unchanged: the value that comes back is the *persisted* one, not
            // the one this process happened to mint.
            assert_eq!(
                resolve_minted_boot_id(Ok(()), Some("persisted".to_string()))
                    .expect("a persisted, readable identity resolves"),
                "persisted"
            );
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Other platforms
// ---------------------------------------------------------------------------------------------

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::{FsError, OwnerOnlyFileMeta, Result};
    use std::path::{Path, PathBuf};

    pub(super) fn ensure_owner_private_dir(_path: &Path) -> Result<PathBuf> {
        Err(FsError::Unsupported {
            capability: "owner-private daemon directory",
            message: "no owner-only permission implementation for this platform".into(),
        })
    }

    pub(super) fn ensure_owner_private_producer_root(_path: &Path) -> Result<PathBuf> {
        Err(FsError::Unsupported {
            capability: "owner-private producer root",
            message: "no owner-only permission implementation for this platform".into(),
        })
    }

    pub(super) fn write_owner_only_file(
        _path: &Path,
        _bytes: &[u8],
        _trailing_newline: bool,
    ) -> Result<()> {
        Err(FsError::Unsupported {
            capability: "owner-only daemon capability file",
            message: "no owner-only permission implementation for this platform".into(),
        })
    }

    pub(super) fn open_owner_only_file(
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<(std::fs::File, OwnerOnlyFileMeta)> {
        Err(FsError::Unsupported {
            capability: "owner-only file read",
            message: "no owner-only permission implementation for this platform".into(),
        })
    }

    pub(super) fn try_lock_exclusive(_file: &std::fs::File) -> Result<()> {
        Err(FsError::Unsupported {
            capability: "owner-private advisory lock",
            message: "no advisory lock implementation for this platform".into(),
        })
    }

    pub(super) fn validate_local_advisory_filesystem(
        _file: &std::fs::File,
        _path: &Path,
    ) -> Result<()> {
        Err(FsError::Unsupported {
            capability: "owner-private advisory lock",
            message: "no local filesystem validation for this platform".into(),
        })
    }

    pub(super) fn read_owner_only_file_with_meta(
        _path: &Path,
        _max_bytes: u64,
    ) -> Result<(Vec<u8>, OwnerOnlyFileMeta)> {
        Err(FsError::Unsupported {
            capability: "owner-only file read",
            message: "no owner-only permission implementation for this platform".into(),
        })
    }

    pub(super) fn process_exe_path(_pid: u32) -> Result<PathBuf> {
        Err(FsError::Unsupported {
            capability: "process executable resolution",
            message: "no process identity implementation for this platform".into(),
        })
    }

    pub(super) fn raw_host_id() -> Result<String> {
        Err(FsError::Unsupported {
            capability: "stable host identity",
            message: "no host identity implementation for this platform".into(),
        })
    }

    pub(super) fn raw_boot_id(_scope: Option<super::TestBootIdScope<'_>>) -> Result<String> {
        Err(FsError::Unsupported {
            capability: "boot session identity",
            message: "no boot identity implementation for this platform".into(),
        })
    }

    pub(super) fn clear_boot_id_namespace(_namespace: &str) -> Result<()> {
        Err(FsError::Unsupported {
            capability: "boot session identity",
            message: "no boot identity implementation for this platform".into(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    const MAIN_IMAGE_SLEEPER_ENV: &str = "TELEX_TEST_MAIN_IMAGE_SLEEPER";

    /// Subprocess role for the main-image identity tests: a copy of this test
    /// binary that stays alive so its mapped image can be inspected.
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "subprocess role used by the main-image identity regression"]
    fn macos_main_image_sleeper_fixture() {
        if std::env::var_os(MAIN_IMAGE_SLEEPER_ENV).is_some() {
            std::thread::sleep(std::time::Duration::from_secs(120));
        }
    }

    #[cfg(target_os = "macos")]
    fn path_dev_ino(path: &Path) -> (u64, u64) {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(path).expect("stat image path");
        (meta.dev(), meta.ino())
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_main_image_identity_is_the_mapped_file_not_the_path() {
        struct Kill(std::process::Child);
        impl Drop for Kill {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }

        let own = std::env::current_exe().expect("current exe");
        assert_eq!(
            process_main_image_file_identity(std::process::id()).expect("own main image"),
            path_dev_ino(&own),
            "a process's own main image is the file it was started from"
        );

        let dir = std::env::temp_dir().join(format!(
            "telex-main-image-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create image dir");
        let image = dir.join("image");
        std::fs::copy(&own, &image).expect("stage image copy");
        let started = path_dev_ino(&image);
        let child = Kill(
            std::process::Command::new(&image)
                .args([
                    "--exact",
                    "platform_fs::tests::macos_main_image_sleeper_fixture",
                    "--ignored",
                ])
                .env(MAIN_IMAGE_SLEEPER_ENV, "1")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .expect("spawn image copy"),
        );
        let pid = child.0.id();
        assert_eq!(
            process_main_image_file_identity(pid).expect("child main image"),
            started
        );
        assert_ne!(started, path_dev_ino(&own), "the copy is a distinct file");

        // Replace the path with a different file. A pathname lookup now
        // names the replacement; the running image is still the original.
        let displaced = dir.join("displaced");
        std::fs::rename(&image, &displaced).expect("displace running image");
        std::fs::copy(&own, &image).expect("install replacement at the same path");
        let replacement = path_dev_ino(&image);
        assert_ne!(replacement, started);
        assert_eq!(
            process_main_image_file_identity(pid).expect("child main image after replacement"),
            started,
            "replacing the path must not change the running image identity"
        );

        // Unlink the running image entirely. The path-based resolver fails,
        // the mapped identity is unchanged.
        std::fs::remove_file(&displaced).expect("unlink running image");
        assert_eq!(
            process_main_image_file_identity(pid).expect("child main image after unlink"),
            started
        );

        drop(child);
        assert!(
            matches!(
                process_main_image_file_identity(pid),
                Err(FsError::Unsupported {
                    capability: "running peer executable file identity",
                    ..
                })
            ),
            "an exited process must fail closed"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_main_image_identity_fails_closed_when_indeterminate() {
        for pid in [0, 1, u32::MAX] {
            assert!(
                matches!(
                    process_main_image_file_identity(pid),
                    Err(FsError::Unsupported {
                        capability: "running peer executable file identity",
                        ..
                    })
                ),
                "pid {pid} must not yield an identity"
            );
        }

        let header = imp::MappedFileRegion {
            protection: (libc::PROT_READ | libc::PROT_EXEC) as u32,
            offset: 0,
            vnode_type: 1,
            dev: 0x0100_0011,
            ino: 42,
        };
        assert_eq!(
            imp::main_image_identity_from_first_file_region(header),
            Ok((0x0100_0011, 42))
        );
        // A negative `dev_t` widens exactly as `MetadataExt::dev` does.
        assert_eq!(
            imp::main_image_identity_from_first_file_region(imp::MappedFileRegion {
                dev: 0xffff_fff0,
                ..header
            }),
            Ok((-16i32 as u64, 42))
        );
        for refused in [
            imp::MappedFileRegion {
                protection: libc::PROT_READ as u32,
                ..header
            },
            imp::MappedFileRegion {
                protection: (libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC) as u32,
                ..header
            },
            imp::MappedFileRegion {
                offset: 0x4000,
                ..header
            },
            imp::MappedFileRegion {
                vnode_type: 2,
                ..header
            },
            imp::MappedFileRegion { ino: 0, ..header },
        ] {
            assert!(
                imp::main_image_identity_from_first_file_region(refused).is_err(),
                "{refused:?} must not be accepted as a main image"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_advisory_filesystem_validation_accepts_only_known_local_owner_enforcing_types() {
        let path = Path::new("/private/tmp/telex.intent.lock");
        let local = libc::MNT_LOCAL as u32;

        assert!(imp::validate_macos_advisory_filesystem_attributes(path, local, "apfs").is_ok());
        assert!(imp::validate_macos_advisory_filesystem_attributes(path, local, "hfs").is_ok());
        assert!(imp::validate_macos_advisory_filesystem_attributes(path, 0, "apfs").is_err());
        assert!(imp::validate_macos_advisory_filesystem_attributes(
            path,
            local | libc::MNT_IGNORE_OWNERSHIP as u32,
            "apfs"
        )
        .is_err());
        assert!(
            imp::validate_macos_advisory_filesystem_attributes(path, local, "unknown").is_err()
        );
    }

    #[cfg(windows)]
    #[test]
    fn advisory_lock_filesystem_validation_rejects_unc_before_opening_it() {
        let result =
            require_supported_local_filesystem(Path::new(r"\\untrusted-server\share\intent.lock"));
        assert!(
            matches!(result, Err(FsError::Unsupported { .. })),
            "a UNC/SMB lock path must fail closed before a lock is trusted: {result:?}"
        );
    }

    #[cfg(windows)]
    #[test]
    fn advisory_lock_filesystem_validation_accepts_only_fixed_volumes() {
        let path = Path::new(r"C:\owner-private\intent.lock");
        assert!(imp::test_validate_windows_drive_type(path, 3).is_ok());
        for unsupported in [0, 1, 2, 4, 5, 6] {
            assert!(
                imp::test_validate_windows_drive_type(path, unsupported).is_err(),
                "GetDriveTypeW={unsupported} must fail closed"
            );
        }
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "telex-platform-fs-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    /// Write a file the way the real producer does on this platform.
    ///
    /// The bridge extension creates its registry file with mode `0600` (`extension.mjs` passes
    /// `{ mode: 0o600 }` and then `chmod`s it), because the Unix half of the owner-only read
    /// rejects any group or world bit. A bare `std::fs::write` here would produce `0644` under the
    /// default umask and model a producer telex does not have — the assertion would then be about
    /// the test's own sloppiness rather than about hardening. On Windows the process token's
    /// ordinary DACL is already the shape the read accepts, so there is nothing to adjust.
    fn write_producer_file(path: &Path, bytes: &[u8]) {
        std::fs::write(path, bytes).expect("write producer file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
                .expect("owner-only producer file");
        }
    }

    /// The existence probe's whole contract: `Ok(false)` is a proof of absence and nothing else.
    ///
    /// `Path::exists()` collapses every failure into that same `false`, which is why every
    /// authority-bearing existence check in telex goes through `path_present` instead. The fault is
    /// injected because the real causes (a deny-ACE, an untraversable parent, a mount that went
    /// away) are each platform-specific and none of them is what is being tested — the contract is.
    #[test]
    fn path_present_reports_absence_only_when_it_can_prove_it() {
        let dir = temp_dir("path-present");
        let present = dir.join("here.json");
        std::fs::write(&present, b"{}").expect("write");
        let absent = dir.join("not-here.json");

        assert!(path_present(&present).expect("present"));
        assert!(!path_present(&absent).expect("absent"));

        // The condition `exists()` cannot report: the platform refused to answer.
        let fault = stat_faults::Unstatable::new(&present);
        assert!(
            path_present(&present).is_err(),
            "an undecidable answer is an error, never a confident 'no'"
        );
        drop(fault);
        assert!(
            path_present(&present).expect("restored"),
            "and the fault is scoped: dropping the guard restores the real filesystem"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The seam is shared process-wide state, so its scoping is a property the suite depends on:
    /// `cargo test` runs every one of these in one process with many in flight at once, and a fault
    /// that escaped its guard would surface as an unrelated test failing somewhere else entirely.
    ///
    /// Three escapes are ruled out here — a fault reaching a *different* path, a fault reaching a
    /// *different thread's* probe of a different path, and one guard's drop disarming another
    /// guard's fault on the same path.
    #[test]
    fn an_injected_stat_fault_reaches_nothing_but_its_own_path() {
        let dir = temp_dir("fault-isolation");
        let faulted = dir.join("faulted.json");
        let neighbour = dir.join("neighbour.json");
        std::fs::write(&faulted, b"{}").expect("write faulted");
        std::fs::write(&neighbour, b"{}").expect("write neighbour");

        let outer = stat_faults::Unstatable::new(&faulted);
        assert!(path_present(&faulted).is_err(), "the faulted path fails");
        assert!(
            path_present(&neighbour).expect("a sibling is answered by the real filesystem"),
            "a fault must not spread to another path in the same directory"
        );

        // Concurrent probes on other threads see the real filesystem for their own paths, and the
        // fault for the faulted one. This is the shape the daemon suite actually runs in.
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    for _ in 0..50 {
                        assert!(
                            path_present(&neighbour).expect("neighbour stays statable"),
                            "a concurrent probe of an unfaulted path must not inherit the fault"
                        );
                        assert!(path_present(&faulted).is_err());
                    }
                });
            }
        });

        // Overlapping guards on the same path are independent: dropping the inner one must not
        // disarm the outer one's fault.
        {
            let _inner = stat_faults::Unstatable::new(&faulted);
            assert!(path_present(&faulted).is_err());
        }
        assert!(
            path_present(&faulted).is_err(),
            "an inner guard's drop must not disarm the guard that outlives it"
        );

        drop(outer);
        assert!(
            path_present(&faulted).expect("restored"),
            "the last guard's drop restores the real filesystem"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_hex(b"The quick brown fox jumps over the lazy dog"),
            "d7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592"
        );
    }

    #[test]
    fn owner_only_round_trip_and_size_cap() {
        let dir = temp_dir("roundtrip");
        let scope = ensure_owner_private_dir(&dir).expect("scope");
        let path = scope.join("payload.json");
        write_owner_only_file_atomic(&path, b"{\"a\":1}").expect("write");
        let (bytes, meta) = read_owner_only_file_with_meta(&path, 4096).expect("read");
        assert_eq!(bytes, b"{\"a\":1}");
        assert_eq!(meta.len, 7);
        assert!(meta.modified_ms.is_some());

        // Over-cap reads fail closed rather than truncating.
        assert!(read_owner_only_file(&path, 3).is_err());

        // Atomic rewrite replaces in place and leaves no temp files behind.
        write_owner_only_file_atomic(&path, b"{\"a\":2}").expect("rewrite");
        assert_eq!(
            read_owner_only_file(&path, 4096).expect("reread"),
            b"{\"a\":2}"
        );
        let leftovers = std::fs::read_dir(&scope)
            .expect("scan")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .count();
        assert_eq!(leftovers, 0, "atomic write left a temp file behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn concurrent_owner_private_directory_creation_is_idempotent() {
        let base =
            std::fs::canonicalize(temp_dir("concurrent-create")).expect("canonical existing base");
        let dir = base.join("scope");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads = (0..8)
            .map(|_| {
                let dir = dir.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    ensure_owner_private_dir(&dir)
                })
            })
            .collect::<Vec<_>>();

        for thread in threads {
            assert_eq!(thread.join().expect("creator thread").expect("scope"), dir);
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn read_rejects_a_directory() {
        let dir = temp_dir("dir-reject");
        let scope = ensure_owner_private_dir(&dir).expect("scope");
        let nested = scope.join("nested");
        std::fs::create_dir(&nested).expect("nested");
        assert!(read_owner_only_file(&nested, 4096).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn containment_accepts_inside_and_rejects_escape() {
        let dir = temp_dir("containment");
        let root = ensure_owner_private_dir(&dir).expect("root");
        let inside = root.join("inside.json");
        write_owner_only_file_atomic(&inside, b"{}").expect("write inside");
        assert!(contained_under(&root, &inside).is_ok());

        let outside_dir = temp_dir("containment-outside");
        let outside = outside_dir.join("outside.json");
        std::fs::write(&outside, b"{}").expect("write outside");
        assert!(contained_under(&root, &outside).is_err());

        // A `..` component is refused before any filesystem access.
        assert!(contained_under(&root, &root.join("..").join("escape.json")).is_err());

        // The root itself is not "strictly under" the root.
        assert!(contained_under(&root, &root).is_err());

        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }

    #[cfg(unix)]
    #[test]
    fn unix_read_rejects_group_readable_and_symlinks() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("unix-perms");
        let scope = ensure_owner_private_dir(&dir).expect("scope");
        let path = scope.join("secret.json");
        write_owner_only_file_atomic(&path, b"{}").expect("write");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).expect("relax");
        assert!(
            read_owner_only_file(&path, 4096).is_err(),
            "a group-readable credential file must fail closed"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("restore");
        assert!(read_owner_only_file(&path, 4096).is_ok());

        let link = scope.join("link.json");
        std::os::unix::fs::symlink(&path, &link).expect("symlink");
        assert!(
            read_owner_only_file(&link, 4096).is_err(),
            "a symlinked credential path must fail closed"
        );
        assert!(contained_under(&scope, &link).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_read_accepts_a_normal_same_user_file_outside_any_scope() {
        // The producer writes its credential file with the process token's ordinary DACL, outside
        // the intent scope. That safe shape must be accepted; anything broader must not.
        let dir = temp_dir("win-outside");
        let path = dir.join("registry.json");
        std::fs::write(&path, b"{\"secret\":\"x\"}").expect("write");
        let read = read_owner_only_file(&path, 4096);
        assert!(read.is_ok(), "unexpected rejection: {read:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_read_rejects_a_world_accessible_file() {
        let dir = temp_dir("win-broad");
        let path = dir.join("broad.json");
        std::fs::write(&path, b"{}").expect("write");
        // Grant Everyone read via icacls; if the grant does not take, skip rather than assert a
        // false negative (some CI images disallow the change).
        let granted = std::process::Command::new("icacls")
            .arg(&path)
            .arg("/grant")
            .arg("*S-1-1-0:(R)")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if granted {
            assert!(
                read_owner_only_file(&path, 4096).is_err(),
                "a world-readable credential file must fail closed"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn producer_root_never_strips_an_existing_producer_file() {
        let dir = temp_dir("producer-root");
        let existing = dir.join("registry.json");
        write_producer_file(&existing, b"{\"secret\":\"x\"}");
        let root = ensure_producer_root(&dir).expect("prepare producer root");
        assert!(root.is_absolute());
        assert_eq!(
            std::fs::read_to_string(&existing).expect("the producer's own file stays readable"),
            "{\"secret\":\"x\"}"
        );
        let later = dir.join("later.json");
        write_producer_file(&later, b"{}");
        assert!(read_producer_file(&later, 4096).is_ok());
        // Idempotent.
        assert!(ensure_producer_root(&dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn producer_root_creation_supports_normal_producer_writes() {
        let base = temp_dir("producer-root-fresh");
        let root = base.join("nested").join("telex-bridge");
        assert!(!root.exists());
        let secured = ensure_producer_root(&root).expect("create producer root");
        assert!(secured.exists());
        let file = secured.join("registry.json");
        write_producer_file(&file, b"{}");
        assert!(read_producer_file(&file, 4096).is_ok());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(windows)]
    #[test]
    fn windows_producer_reads_inherited_profile_access_without_relaxing_private_reads() {
        let parent = temp_dir("producer-inheritance");
        let sid = &windows_self_owner_sid_strings().unwrap()[0];
        let grant = std::process::Command::new("icacls")
            .arg(&parent)
            .arg("/grant")
            .arg(format!("*{sid}:(OI)(CI)(F)"))
            .arg("*S-1-1-0:(OI)(CI)(RX)")
            .output()
            .expect("grant fixture inheritance");
        assert!(
            grant.status.success(),
            "fixture ACL setup failed: {:?}",
            grant
        );
        let root = ensure_producer_root(&parent.join("bridge")).unwrap();
        let path = root.join("registry.json");
        std::fs::write(&path, b"{\"secret\":\"fixture\"}").unwrap();
        let (bytes, meta) = read_producer_file_with_meta(&path, 64 * 1024).unwrap();
        assert_eq!(bytes, b"{\"secret\":\"fixture\"}");
        assert_eq!(stat_producer_file(&path, 64 * 1024).unwrap().len, meta.len);
        assert!(
            read_owner_only_file(&path, 64 * 1024).is_err(),
            "daemon-owned reader must still reject foreign-readable files"
        );
        assert!(read_producer_file(&path, 2).is_err());
        assert!(read_producer_file(&root, 64 * 1024).is_err());
        std::fs::remove_dir_all(parent).unwrap();
    }

    #[test]
    fn process_identity_primitives_resolve_or_fail_closed() {
        let exe = process_exe_path(std::process::id()).expect("own exe path");
        assert!(exe.is_absolute());
        let expected = std::fs::canonicalize(std::env::current_exe().expect("current exe"))
            .expect("canonical current exe");
        assert_eq!(exe, expected);

        // A pid that cannot exist must fail closed, never return a value.
        assert!(process_exe_path(0).is_err());

        let host = host_id().expect("host id");
        let boot = boot_id().expect("boot id");
        assert_eq!(host.len(), 32);
        assert_eq!(boot.len(), 32);
        assert_ne!(host, boot);
        // Stable within a boot.
        assert_eq!(host, host_id().expect("host id again"));
        assert_eq!(boot, boot_id().expect("boot id again"));
    }

    /// The boot identity is compared for *exact equality* across two independent processes (the
    /// attaching CLI and the daemon), and a mismatch terminates every intent as
    /// `foreign_host_or_boot` — which the anti-downgrade guard then turns into a hard refusal of
    /// an unrelated `telex attach`. On Windows it used to be derived as
    /// `SystemTime::now() - GetTickCount64()`, which jitters across a second boundary a few
    /// percent of the time and shifts outright on any clock step; it is now minted once and
    /// persisted.
    ///
    /// Hammering the **uncached** resolver is what makes that stability a checked property rather
    /// than a claim in a comment. The previous version of this test called `boot_id()`, which is
    /// memoized in a `OnceLock`: after the first call it compared a clone of a cached `String` to
    /// itself two hundred times, so it would have passed unchanged against the jittering
    /// implementation it exists to rule out. Each iteration here re-enters the platform resolver,
    /// which on Windows means a full registry read-back (and, on the first call of the boot, a
    /// mint plus persist plus read-back).
    #[test]
    fn boot_identity_is_stable_across_repeated_independent_resolutions() {
        let first = boot_id_uncached().expect("boot id");
        assert_eq!(first.len(), 32);
        for _ in 0..200 {
            assert_eq!(
                first,
                boot_id_uncached().expect("boot id again"),
                "the boot identity must not jitter: two processes resolving it independently \
                 must agree, or every station intent fails closed"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        // And the cached accessor must agree with the resolver it caches.
        assert_eq!(first, boot_id().expect("cached boot id"));
    }
}
