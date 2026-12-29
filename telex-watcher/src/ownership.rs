use std::fs::{File, OpenOptions};
use std::path::{Path, PathBuf};

/// An OS-held lock on the registry file itself, not a pathname-derived sidecar.
/// Aliases and hard links therefore contend for the same physical resource.
pub(crate) struct Ownership {
    _file: File,
    pub path: PathBuf,
}

impl Ownership {
    pub(crate) fn acquire_existing(path: &Path, identity: &str) -> anyhow::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            match lock(&file, Mode::Exclusive) {
                Ok(()) => break,
                // A momentary shared inspection can race the last admission check.
                Err(e) if conflict(&e) && std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
                Err(e) => return Err(lock_error(e)),
            }
        }
        let path = std::fs::canonicalize(path)?;
        anyhow::ensure!(
            file_identity(&file)? == identity && physical_identity(&path)? == identity,
            "managed registry changed"
        );
        Ok(Self { _file: file, path })
    }

    pub fn acquire(path: &Path) -> anyhow::Result<Self> {
        let path = if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()?.join(path)
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        lock(&file, Mode::Exclusive).map_err(lock_error)?;
        let path = std::fs::canonicalize(path)?;
        Ok(Self { _file: file, path })
    }
}

enum Mode {
    Exclusive,
    SharedProbe,
}

/// A momentary observation, never a launch permit. Use the same physical
/// lock as the owner without creating a file or opening SQLite.
pub(crate) fn probe_unowned(path: &Path, expected_identity: &str) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if file_identity(&file)? != expected_identity {
        return Err(std::io::Error::other("registry changed during inspection"));
    }
    lock(&file, Mode::SharedProbe).map_err(|e| {
        if conflict(&e) {
            std::io::Error::from(std::io::ErrorKind::WouldBlock)
        } else {
            e
        }
    })
}

fn conflict(error: &std::io::Error) -> bool {
    #[cfg(target_os = "macos")]
    return matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EACCES));
    #[cfg(windows)]
    return error.raw_os_error()
        == Some(windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION as i32);
    #[cfg(all(unix, not(target_os = "macos")))]
    return error.kind() == std::io::ErrorKind::WouldBlock;
}

fn lock_error(error: std::io::Error) -> anyhow::Error {
    if !conflict(&error) {
        return error.into();
    }
    anyhow::Error::new(error).context("registry-already-owned")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn lock(file: &File, mode: Mode) -> std::io::Result<()> {
    match mode {
        Mode::Exclusive => fs2::FileExt::try_lock_exclusive(file),
        Mode::SharedProbe => fs2::FileExt::try_lock_shared(file),
    }
}

#[cfg(target_os = "macos")]
fn lock(file: &File, mode: Mode) -> std::io::Result<()> {
    telex::watcher_installation::lock_registry(file, matches!(mode, Mode::Exclusive))
}

/// Metadata-only endpoint identity. This neither opens SQLite nor takes an
/// ownership lock, and path aliases and hard links identify the same file.
pub(crate) fn physical_identity(path: &Path) -> std::io::Result<String> {
    let canonical = std::fs::canonicalize(path)?;
    physical_identity_canonical(&canonical)
}

#[cfg(unix)]
fn physical_identity_canonical(path: &Path) -> std::io::Result<String> {
    unix_identity(&std::fs::metadata(path)?)
}

#[cfg(unix)]
fn file_identity(file: &File) -> std::io::Result<String> {
    unix_identity(&file.metadata()?)
}

#[cfg(unix)]
fn unix_identity(metadata: &std::fs::Metadata) -> std::io::Result<String> {
    use std::os::unix::fs::MetadataExt;
    if !metadata.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "registry is not a regular file",
        ));
    }
    Ok(format!("unix:{}:{}", metadata.dev(), metadata.ino()))
}

#[cfg(windows)]
fn physical_identity_canonical(path: &Path) -> std::io::Result<String> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    // Like the store identity helper, query the open handle, not path text.
    // Read attributes suffices even while the owner holds its registry lock.
    let file = OpenOptions::new()
        .read(true)
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
        .open(path)?;
    file_identity(&file)
}

#[cfg(windows)]
fn file_identity(file: &File) -> std::io::Result<String> {
    telex::watcher_installation::registry_file_identity(file)
}

#[cfg(windows)]
fn lock(file: &File, mode: Mode) -> std::io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        LockFileEx, LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY,
    };
    use windows_sys::Win32::System::IO::OVERLAPPED;
    // Outside SQLite's locking bytes, without extending the file. The kernel
    // releases this byte-range lock on process death, including PID reuse.
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    overlapped.Anonymous.Anonymous.Offset = 0xffff_fffe;
    overlapped.Anonymous.Anonymous.OffsetHigh = 0x7fff_ffff;
    let flags = match mode {
        Mode::Exclusive => LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
        Mode::SharedProbe => LOCKFILE_FAIL_IMMEDIATELY,
    };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as isize,
            flags,
            0,
            1,
            0,
            &mut overlapped,
        )
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::{lock, physical_identity, probe_unowned, File, Mode, Ownership};

    #[test]
    fn registry_owner_and_shared_probes_contend_until_last_close() {
        use std::os::fd::AsRawFd;

        struct Fixture(std::path::PathBuf);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let root = std::env::temp_dir().join(format!("watcher-lock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&root).unwrap();
        let fixture = Fixture(root);
        let path = fixture.0.join("registry.sqlite");
        let alias = fixture.0.join("alias.sqlite");
        let owner = Ownership::acquire(&path).unwrap();
        let identity = physical_identity(&path).unwrap();
        std::fs::hard_link(&path, &alias).unwrap();

        // Check the byte used by older Watchers independently of the shared helper.
        let reader = File::open(&alias).unwrap();
        let mut query = libc::flock {
            l_start: i64::MAX - 1,
            l_len: 1,
            l_pid: 0,
            l_type: libc::F_RDLCK,
            l_whence: libc::SEEK_SET as libc::c_short,
        };
        // SAFETY: the descriptor is live and query is writable for the entire call.
        assert_eq!(
            unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_OFD_GETLK, &mut query) },
            0
        );
        assert_eq!(query.l_type, libc::F_WRLCK);
        assert_eq!((query.l_start, query.l_len), (i64::MAX - 1, 1));
        drop(reader);

        let db = rusqlite::Connection::open(&path).unwrap();
        db.busy_timeout(std::time::Duration::ZERO).unwrap();
        db.execute_batch("CREATE TABLE writes (n INTEGER); INSERT INTO writes VALUES (1);")
            .unwrap();
        drop(db);

        // Closing SQLite and the original owner must leave the duplicated OFD locked.
        let duplicate = owner._file.try_clone().unwrap();
        drop(owner);
        assert_eq!(
            probe_unowned(&alias, &identity).unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let assert_busy = || {
            let error = Ownership::acquire(&alias).err().unwrap();
            assert_eq!(error.to_string(), "registry-already-owned");
        };
        assert_busy();
        drop(duplicate);
        probe_unowned(&alias, &identity).unwrap();

        // Hold one probe across a second, independently opened inspection.
        let shared = File::open(&path).unwrap();
        lock(&shared, Mode::SharedProbe).unwrap();
        probe_unowned(&alias, &identity).unwrap();
        assert_busy();
        drop(shared);
        Ownership::acquire(&alias).unwrap();
    }

    #[test]
    fn only_lock_conflicts_are_classified_as_already_owned() {
        for code in [
            libc::EAGAIN,
            libc::EACCES,
            libc::EINVAL,
            libc::ENOTSUP,
            libc::EIO,
        ] {
            let error = super::lock_error(std::io::Error::from_raw_os_error(code));
            assert_eq!(
                error
                    .downcast_ref::<std::io::Error>()
                    .unwrap()
                    .raw_os_error(),
                Some(code)
            );
            assert_eq!(
                error.to_string() == "registry-already-owned",
                matches!(code, libc::EAGAIN | libc::EACCES)
            );
        }
    }
}
