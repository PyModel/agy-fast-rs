//! Shared atomic directory-swap helpers used by both the installer and the native updater.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

/// Reads one chunk from `reader` into `buf`, retrying on `io::ErrorKind::Interrupted`.
pub(crate) fn read_retry_eintr(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

use crate::phase2::installer::PLUGIN_NAME;
use crate::utils::fs_utils::random_hex_bytes;

#[cfg(windows)]
const WINDOWS_LOCK_RETRY_MS: &[u64] = &[25, 50, 100, 200, 400, 800];

pub(crate) fn is_locked_err(err: &io::Error) -> bool {
    #[cfg(windows)]
    {
        err.raw_os_error().is_some_and(|c| matches!(c, 5 | 32 | 33))
    }
    #[cfg(unix)]
    {
        err.raw_os_error().is_some_and(|c| {
            c == rustix::io::Errno::BUSY.raw_os_error()
                || c == rustix::io::Errno::TXTBSY.raw_os_error()
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = err;
        false
    }
}

/// Retries `fs::rename` briefly on Windows transient access/sharing errors (e.g. antivirus scans
/// or just-exited hook/MCP process handle teardown), while failing promptly when a live process
/// holds the directory open.
pub(crate) fn rename_with_lock_retry(src: &Path, dst: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        let mut last_err = match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) if is_locked_err(&err) => err,
            Err(err) => return Err(err),
        };
        for &delay_ms in WINDOWS_LOCK_RETRY_MS {
            std::thread::sleep(std::time::Duration::from_millis(delay_ms));
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) if is_locked_err(&err) => last_err = err,
                Err(err) => return Err(err),
            }
        }
        Err(last_err)
    }
    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}

pub(crate) fn parent_or_dot(p: &Path) -> &Path {
    p.parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn backup_path_for(dst: &Path) -> PathBuf {
    let base = dst
        .file_name()
        .map_or_else(|| PLUGIN_NAME.into(), |n| n.to_string_lossy().into_owned());
    parent_or_dot(dst).join(format!(
        ".{base}.agy-backup-{}-{}",
        std::process::id(),
        random_hex_bytes(8)
    ))
}
