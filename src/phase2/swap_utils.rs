//! Shared atomic directory-swap helpers used by both the installer and the native updater.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use crate::phase2::installer::PLUGIN_NAME;
use crate::utils::fs_utils::random_hex_bytes;

#[cfg(windows)]
const WINDOWS_LOCK_RETRY_MS: &[u64] = &[25, 50, 100, 200, 400, 800];

/// Reads one chunk from `reader` into `buf`, retrying on `io::ErrorKind::Interrupted`.
pub(crate) fn read_retry_eintr(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<usize> {
    loop {
        match reader.read(buf) {
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            other => return other,
        }
    }
}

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

/// The directory in a stage that holds the new plugin. No bundle has an entry with this name.
pub(crate) const STAGED_PLUGIN: &str = "plugin";

/// A new plugin directory on the volume of its target, which a rename can move into place.
///
/// The files are one level down. A running `agy` loads every directory in its plugins directory
/// that has a `plugin.json`, also a hidden one, when an install makes it look there again. A stage
/// with the files at its top became a second MCP server that stayed after the stage was gone.
pub(crate) struct Stage {
    holder: tempfile::TempDir,
    dir: PathBuf,
}

impl Stage {
    pub(crate) fn beside(dst: &Path) -> io::Result<Self> {
        let base = dst
            .file_name()
            .map_or_else(|| PLUGIN_NAME.into(), |n| n.to_string_lossy().into_owned());
        let holder = tempfile::Builder::new()
            .prefix(&format!(".{base}.agy-stage-"))
            .tempdir_in(parent_or_dot(dst))?;
        let dir = holder.path().join(STAGED_PLUGIN);
        std::fs::create_dir(&dir)?;
        Ok(Self { holder, dir })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.dir
    }

    /// Leaves the files on disk and returns where they are.
    pub(crate) fn keep(self) -> PathBuf {
        let _ = self.holder.keep();
        self.dir
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stage_shows_no_plugin_beside_the_target() -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dst = tmp.path().join("agy-fast");
        let stage = Stage::beside(&dst)?;
        std::fs::write(stage.path().join("plugin.json"), "{}")?;
        for entry in std::fs::read_dir(tmp.path())? {
            assert!(!entry?.path().join("plugin.json").exists());
        }
        rename_with_lock_retry(stage.path(), &dst)?;
        drop(stage);
        assert!(dst.join("plugin.json").exists());
        assert_eq!(std::fs::read_dir(tmp.path())?.count(), 1, "nothing is left");

        let kept = Stage::beside(&dst)?.keep();
        assert!(kept.is_dir() && kept.ends_with(STAGED_PLUGIN));
        Ok(())
    }

    /// Returns each result once, and then the end of the file.
    struct Scripted(std::vec::IntoIter<io::Result<&'static [u8]>>);

    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let data = self.0.next().unwrap_or(Ok(b""))?;
            buf[..data.len()].copy_from_slice(data);
            Ok(data.len())
        }
    }

    #[test]
    fn read_retry_eintr_retries_only_an_interrupted_read() -> io::Result<()> {
        let interrupted = || Err(io::Error::from(io::ErrorKind::Interrupted));
        let mut reader = Scripted(
            vec![
                interrupted(),
                interrupted(),
                Ok(b"abc".as_slice()),
                Err(io::Error::from(io::ErrorKind::ConnectionReset)),
                Ok(b"later".as_slice()),
            ]
            .into_iter(),
        );
        let mut buf = [0u8; 8];
        assert_eq!(read_retry_eintr(&mut reader, &mut buf)?, 3);
        assert_eq!(&buf[..3], b"abc");
        assert_eq!(
            read_retry_eintr(&mut reader, &mut buf).map_err(|e| e.kind()),
            Err(io::ErrorKind::ConnectionReset)
        );
        assert_eq!(read_retry_eintr(&mut reader, &mut buf)?, 5);
        assert_eq!(read_retry_eintr(&mut reader, &mut buf)?, 0);
        Ok(())
    }
}
