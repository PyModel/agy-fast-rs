//! Strict `0o700` directory creation and ownership verification with TOCTOU-safe healing.

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use super::{is_owned_by_current_user, normalize_lexical, random_hex_bytes, verify_real_dir_owned};

#[cfg(unix)]
fn parent_dir_trusted_for_heal(path: &Path) -> Option<rustix::fd::OwnedFd> {
    use rustix::fs::{Mode, OFlags};

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let parent_fd = rustix::fs::open(
        parent,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let st = rustix::fs::fstat(&parent_fd).ok()?;
    let euid = rustix::process::geteuid().as_raw();
    let mode = st.st_mode;
    // Allow EACCES healing only when the parent cannot be mutated by other non-root users:
    // either owned by current user with no group/other write bits, or a sticky directory
    // (such as /tmp, 0o1777) owned by root or the current user.
    let trusted = (st.st_uid == euid && (mode & 0o022) == 0)
        || ((st.st_uid == euid || st.st_uid == 0) && (mode & 0o1000) != 0);
    trusted.then_some(parent_fd)
}

#[cfg(unix)]
fn heal_unreadable_owned_dir_nofollow(parent_fd: &rustix::fd::OwnedFd, path: &Path) -> bool {
    use rustix::fs::{Mode, OFlags};

    let Some(name) = path.file_name() else {
        return false;
    };
    #[cfg(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "ios",
    ))]
    {
        let _ = OFlags::empty();
        rustix::fs::chmodat(
            parent_fd,
            name,
            Mode::RWXU,
            rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
        )
        .is_ok()
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;

        let Ok(path_fd) = rustix::fs::openat(
            parent_fd,
            name,
            OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        ) else {
            return false;
        };
        let Ok(st) = rustix::fs::fstat(&path_fd) else {
            return false;
        };
        let is_dir = (st.st_mode & rustix::fs::FileType::Directory.as_raw_mode())
            == rustix::fs::FileType::Directory.as_raw_mode();
        if !is_dir || st.st_uid != rustix::process::geteuid().as_raw() {
            return false;
        }
        rustix::fs::chmod(format!("/proc/self/fd/{}", path_fd.as_raw_fd()), Mode::RWXU).is_ok()
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "ios",
        target_os = "linux",
    )))]
    {
        let _ = (parent_fd, name, OFlags::empty());
        rustix::fs::chmod(path, Mode::RWXU).is_ok()
    }
}

#[cfg(unix)]
fn verify_and_chmod_dir_0700(path: &Path) -> bool {
    use rustix::fs::{Mode, OFlags};

    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match rustix::fs::open(path, flags, Mode::empty()) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::ACCESS) => {
            // Heal a user-owned non-symlink directory missing read permission (e.g., 0o300)
            // only inside a trusted parent directory, using no-follow chmod before re-opening.
            let Some(parent_fd) = parent_dir_trusted_for_heal(path) else {
                return false;
            };
            let Ok(meta) = std::fs::symlink_metadata(path) else {
                return false;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() || !is_owned_by_current_user(&meta) {
                return false;
            }
            if !heal_unreadable_owned_dir_nofollow(&parent_fd, path) {
                return false;
            }
            let Ok(reopened) = rustix::fs::open(path, flags, Mode::empty()) else {
                return false;
            };
            reopened
        }
        Err(_) => return false,
    };
    let Ok(stat) = rustix::fs::fstat(&fd) else {
        return false;
    };
    if stat.st_uid != rustix::process::geteuid().as_raw() {
        return false;
    }
    rustix::fs::fchmod(&fd, Mode::RWXU).is_ok()
}

/// Verifies existing `strict_ancestors` are non-symlink owned directories before creating
/// missing components of `target_dir` step-wise with mode `0o700` on Unix. Fails closed on
/// permission or symlink errors and returns the canonicalized directory path.
pub(crate) fn create_strict_dir_0700(
    target_dir: &Path,
    strict_ancestors: &[PathBuf],
) -> Option<PathBuf> {
    let target_norm = normalize_lexical(target_dir);
    let strict_set: HashSet<PathBuf> = strict_ancestors
        .iter()
        .map(|p| normalize_lexical(p))
        .collect();

    // First verify every already-existing strict ancestor before mutating the filesystem.
    for anc in &strict_set {
        match std::fs::symlink_metadata(anc) {
            Ok(meta) => {
                if meta.file_type().is_symlink()
                    || !meta.is_dir()
                    || !is_owned_by_current_user(&meta)
                {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    let mut cur = PathBuf::new();
    let mut inside_strict = false;
    for comp in target_norm.components() {
        cur.push(comp.as_os_str());
        // A canonical Windows drive prefix alone is not a directory. Inspect it
        // together with its root separator, then check every child as usual.
        if matches!(comp, std::path::Component::Prefix(_)) && target_norm.has_root() {
            continue;
        }
        if strict_set.contains(&cur) || cur == target_norm {
            inside_strict = true;
        }
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) => {
                if inside_strict
                    && (meta.file_type().is_symlink()
                        || !meta.is_dir()
                        || !is_owned_by_current_user(&meta))
                {
                    return None;
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::DirBuilderExt;
                    let mut builder = std::fs::DirBuilder::new();
                    builder.mode(0o700);
                    match builder.create(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => return None,
                    }
                }
                #[cfg(not(unix))]
                {
                    match std::fs::create_dir(&cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => return None,
                    }
                }
                #[cfg(unix)]
                {
                    if inside_strict {
                        if !verify_and_chmod_dir_0700(&cur) {
                            return None;
                        }
                    } else if !verify_real_dir_owned(&cur) {
                        return None;
                    }
                }
                #[cfg(not(unix))]
                if !verify_real_dir_owned(&cur) {
                    return None;
                }
                inside_strict = true;
            }
            Err(_) => return None,
        }
    }

    #[cfg(unix)]
    if !verify_and_chmod_dir_0700(&target_norm) {
        return None;
    }
    #[cfg(not(unix))]
    if !verify_real_dir_owned(&target_norm) {
        return None;
    }
    std::fs::canonicalize(&target_norm)
        .ok()
        .filter(|p| verify_real_dir_owned(p))
}

#[test]
fn strict_directory_accepts_its_own_canonical_path() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("cache");
    let path = create_strict_dir_0700(&dir, std::slice::from_ref(&dir))
        .ok_or_else(|| std::io::Error::other("initial directory creation failed"))?;
    assert_eq!(
        create_strict_dir_0700(&path, std::slice::from_ref(&path)).as_ref(),
        Some(&path)
    );
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn heals_0300_dir_in_trusted_parent_and_rejects_world_writable_parent()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;

        let trusted_parent = tmp.path().join("trusted");
        std::fs::create_dir(&trusted_parent)?;
        std::fs::set_permissions(&trusted_parent, std::fs::Permissions::from_mode(0o700))?;
        let trusted_child = trusted_parent.join("cache");
        std::fs::create_dir(&trusted_child)?;
        std::fs::set_permissions(&trusted_child, std::fs::Permissions::from_mode(0o300))?;
        let healed = create_strict_dir_0700(&trusted_child, std::slice::from_ref(&trusted_child));
        assert!(healed.is_some(), "expected trusted 0o300 child to heal");
        assert_eq!(
            std::fs::symlink_metadata(&trusted_child)?
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let untrusted_parent = tmp.path().join("world_writable");
        std::fs::create_dir(&untrusted_parent)?;
        std::fs::set_permissions(&untrusted_parent, std::fs::Permissions::from_mode(0o777))?;
        let untrusted_child = untrusted_parent.join("cache");
        std::fs::create_dir(&untrusted_child)?;
        std::fs::set_permissions(&untrusted_child, std::fs::Permissions::from_mode(0o300))?;
        // The refusal below is about the EACCES heal path. Root (or any process with
        // CAP_DAC_OVERRIDE) can read a 0o300 directory, gets no EACCES, and never
        // reaches that path, so the case cannot be set up there.
        if std::fs::read_dir(&untrusted_child).is_ok() {
            eprintln!(
                "skipping the world-writable case: this process bypasses directory permissions"
            );
            std::fs::set_permissions(&untrusted_child, std::fs::Permissions::from_mode(0o700))?;
            return Ok(());
        }
        let rejected =
            create_strict_dir_0700(&untrusted_child, std::slice::from_ref(&untrusted_child));
        assert!(
            rejected.is_none(),
            "must refuse EACCES heal inside non-sticky world-writable parent"
        );
        // Restore permissions so tempdir cleanup succeeds.
        std::fs::set_permissions(&untrusted_child, std::fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn open_append_nofollow_rejects_fifo_without_blocking_and_symlink()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let target = tmp.path().join("target.txt");
        std::fs::write(&target, b"ok")?;
        let link = tmp.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(open_append_nofollow(&link).is_err(), "must reject symlink");

        let fifo = tmp.path().join("pipe");
        let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
        assert!(status.success(), "mkfifo failed");
        assert!(
            open_append_nofollow(&fifo).is_err(),
            "must reject readerless FIFO without blocking"
        );
        assert!(
            write_regular_file_nofollow(&link, b"nope").is_err(),
            "write_regular_file_nofollow must reject symlink"
        );
        assert!(
            write_regular_file_nofollow(&fifo, b"nope").is_err(),
            "write_regular_file_nofollow must reject readerless FIFO without blocking"
        );
        write_regular_file_nofollow(&target, b"updated")?;
        assert_eq!(std::fs::read(&target)?, b"updated");
        Ok(())
    }
}

/// Opens `path` for appending and reading, creating it `0o600` on Unix, without following a
/// symlink, and refuses anything but a regular file owned by the current user. Read access lets a
/// caller inspect the tail of the same file it appends to.
pub(crate) fn open_append_nofollow(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    let file = {
        use rustix::fs::{Mode, OFlags};

        let flags = OFlags::RDWR
            | OFlags::APPEND
            | OFlags::CREATE
            | OFlags::NOFOLLOW
            | OFlags::NONBLOCK
            | OFlags::CLOEXEC;
        let fd =
            rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR).map_err(std::io::Error::from)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let file = {
        match std::fs::symlink_metadata(path) {
            Ok(lmeta) => {
                if lmeta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to follow symlink",
                    ));
                }
                if !lmeta.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "not a user-owned regular file",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() || !is_owned_by_current_user(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "not a user-owned regular file",
        ));
    }
    Ok(file)
}

/// Atomically writes `payload` to `dir.join(file_name)` using a private `0o600` sibling temp
/// file (`O_NOFOLLOW | O_CLOEXEC` on Unix), `sync_all()`, and atomic rename (with Windows
/// replacement fallback). Cleans up the temp file on any error.
pub(crate) fn write_private_file_atomic(
    dir: &Path,
    file_name: &str,
    payload: &[u8],
) -> std::io::Result<()> {
    let final_path = dir.join(file_name);
    let tmp_path = dir.join(format!(".{file_name}.{}.tmp", random_hex_bytes(8)));
    let mut file = {
        #[cfg(unix)]
        {
            use rustix::fs::{Mode, OFlags};
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let fd = rustix::fs::open(&tmp_path, flags, Mode::RUSR | Mode::WUSR)
                .map_err(std::io::Error::from)?;
            std::fs::File::from(fd)
        }
        #[cfg(not(unix))]
        {
            std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp_path)?
        }
    };
    if let Err(err) = file
        .write_all(payload)
        .and_then(|()| file.flush())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(file);
    match std::fs::rename(&tmp_path, &final_path) {
        Ok(()) => Ok(()),
        Err(err) => {
            #[cfg(windows)]
            {
                let _ = std::fs::remove_file(&final_path);
                if std::fs::rename(&tmp_path, &final_path).is_ok() {
                    return Ok(());
                }
            }
            let _ = std::fs::remove_file(&tmp_path);
            Err(err)
        }
    }
}

/// Replaces `path` with `content`, creating it `0o600` on Unix without following a symlink,
/// and refuses anything other than a regular file owned by the current user before truncating.
pub(crate) fn write_regular_file_nofollow(path: &Path, content: &[u8]) -> std::io::Result<()> {
    use std::io::Write;

    #[cfg(unix)]
    let mut file = {
        use rustix::fs::{Mode, OFlags};

        let flags =
            OFlags::WRONLY | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        let fd =
            rustix::fs::open(path, flags, Mode::RUSR | Mode::WUSR).map_err(std::io::Error::from)?;
        std::fs::File::from(fd)
    };
    #[cfg(not(unix))]
    let mut file = {
        match std::fs::symlink_metadata(path) {
            Ok(lmeta) => {
                if lmeta.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "refusing to follow symlink",
                    ));
                }
                if !lmeta.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        "not a user-owned regular file",
                    ));
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(path)?
    };
    let meta = file.metadata()?;
    if !meta.is_file() || !is_owned_by_current_user(&meta) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "not a user-owned regular file",
        ));
    }
    file.set_len(0)?;
    file.write_all(content)?;
    Ok(())
}

#[cfg(windows)]
pub(crate) type HeldFileLock = std::fs::File;

#[cfg(unix)]
pub(crate) struct HeldFileLock(std::fs::File);

#[cfg(unix)]
impl Drop for HeldFileLock {
    fn drop(&mut self) {
        // A concurrent fork can retain a duplicate until exec. Release at the end of the operation.
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

// Keep the returned file open for the duration of the operation. Never unlink a live lock.
#[cfg(unix)]
pub(crate) fn try_file_lock(
    lock_path: &Path,
    exclusive: bool,
) -> std::io::Result<Option<HeldFileLock>> {
    try_file_lock_at(rustix::fs::CWD, lock_path, exclusive)
}

#[cfg(unix)]
pub(crate) fn try_file_lock_at(
    dir: impl std::os::fd::AsFd,
    name: &Path,
    exclusive: bool,
) -> std::io::Result<Option<HeldFileLock>> {
    use rustix::fs::{FlockOperation, Mode, OFlags, flock, openat};
    use rustix::io::Errno;
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let fd = match openat(&dir, name, flags | OFlags::CREATE, Mode::RUSR | Mode::WUSR) {
        // A concurrent creator on macOS can leave the lock present but return ENOENT.
        // Only adopt an existing file, with the same no-follow and ownership checks.
        Err(Errno::NOENT) => openat(&dir, name, flags, Mode::empty())?,
        result => result?,
    };
    let file = std::fs::File::from(fd);
    let meta = file.metadata()?;
    if !meta.is_file() || !is_owned_by_current_user(&meta) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    let op = if exclusive {
        FlockOperation::NonBlockingLockExclusive
    } else {
        FlockOperation::NonBlockingLockShared
    };
    match flock(&file, op) {
        Ok(()) => Ok(Some(HeldFileLock(file))),
        Err(Errno::WOULDBLOCK) => Ok(None),
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
pub(crate) fn try_file_lock(
    lock_path: &Path,
    exclusive: bool,
) -> std::io::Result<Option<HeldFileLock>> {
    use std::os::windows::fs::OpenOptionsExt;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const ERROR_SHARING_VIOLATION: i32 = 32;
    let share = if exclusive {
        0
    } else {
        FILE_SHARE_READ | FILE_SHARE_WRITE
    };
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(share)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    match opts.open(lock_path) {
        Ok(file) => {
            let meta = file.metadata()?;
            if !meta.file_type().is_file() {
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(Some(file))
        }
        Err(err) if err.raw_os_error() == Some(ERROR_SHARING_VIOLATION) => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
#[test]
fn lock_release_does_not_wait_for_an_inherited_descriptor() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let path = tmp.path().join("lock");
    let held =
        try_file_lock(&path, true)?.ok_or_else(|| std::io::Error::other("missing first lock"))?;
    let inherited = held.0.try_clone()?;
    assert!(try_file_lock(&path, true)?.is_none());
    drop(held);
    assert!(try_file_lock(&path, true)?.is_some());
    drop(inherited);
    Ok(())
}

#[cfg(unix)]
#[test]
fn file_lock_refuses_a_link_and_a_fifo() -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let target = tmp.path().join("target");
    std::fs::write(&target, b"kept")?;
    let link = tmp.path().join("link.lock");
    std::os::unix::fs::symlink(&target, &link)?;
    // A lock must not create the file that a dangling link names either.
    let dangling = tmp.path().join("dangling.lock");
    std::os::unix::fs::symlink(tmp.path().join("made"), &dangling)?;
    let fifo = tmp.path().join("fifo.lock");
    let status = std::process::Command::new("mkfifo").arg(&fifo).status()?;
    assert!(status.success(), "mkfifo failed");

    for path in [&link, &dangling, &fifo] {
        for exclusive in [true, false] {
            assert!(
                try_file_lock(path, exclusive).is_err(),
                "must refuse {}",
                path.display()
            );
        }
    }
    // The lock itself refuses a FIFO, before the platform decides whether one can be locked.
    for exclusive in [true, false] {
        let refused = try_file_lock(&fifo, exclusive).map(|_| ());
        assert_eq!(
            refused.map_err(|e| e.kind()),
            Err(std::io::ErrorKind::PermissionDenied)
        );
    }
    assert_eq!(std::fs::read(&target)?, b"kept");
    assert!(!tmp.path().join("made").exists());
    Ok(())
}

#[test]
fn file_lock_refuses_a_directory() -> std::io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().join("dir.lock");
    std::fs::create_dir(&dir)?;
    for exclusive in [true, false] {
        assert!(try_file_lock(&dir, exclusive).is_err());
    }
    assert!(dir.is_dir());
    Ok(())
}
