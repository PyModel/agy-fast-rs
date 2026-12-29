//! Hold the verified directory throughout pruning. A path alone loses its identity on rename.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::super::storage::{
    self, SegmentMeta, SegmentStream, StreamLock, StreamLockAcquireError, TelemetryPaths,
};

pub(super) struct PruneDir {
    #[cfg(unix)]
    handle: File,
    #[cfg(unix)]
    leaf: PathBuf,
    #[cfg(windows)]
    path: PathBuf,
    #[cfg(windows)]
    _chain: Vec<File>,
}

impl PruneDir {
    pub(super) fn open(paths: &TelemetryPaths) -> io::Result<Option<Self>> {
        let leaf = paths.telemetry_dir.as_path();
        let mut required = paths.strict_dirs.iter().map(PathBuf::as_path);
        if !required.clone().all(|p| leaf.starts_with(p)) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = required.next().unwrap_or(leaf);
        let root = required.fold(root, |a, b| if a.starts_with(b) { b } else { a });
        let result = Self::open_chain(root, leaf);
        match result {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            other => other.map(Some),
        }
    }
}

#[cfg(unix)]
mod unix {
    use super::{
        Duration, File, Path, PathBuf, PruneDir, SegmentMeta, SegmentStream, StreamLock,
        StreamLockAcquireError, fs, io, storage,
    };
    use crate::utils::fs_utils::{is_owned_by_current_user, random_hex_bytes, try_file_lock_at};
    use rustix::fs::{
        AtFlags, Dir, Mode, OFlags, fchmod, open, openat, renameat, statat, unlinkat,
    };
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    fn owned_dir(file: File) -> io::Result<File> {
        if !is_owned_by_current_user(&file.metadata()?) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(file)
    }

    impl PruneDir {
        pub(super) fn open_chain(root: &Path, leaf: &Path) -> io::Result<Self> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            let mut handle = owned_dir(open(root, flags, Mode::empty())?.into())?;
            let rest = leaf
                .strip_prefix(root)
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            for component in rest.components() {
                let std::path::Component::Normal(part) = component else {
                    return Err(io::ErrorKind::InvalidInput.into());
                };
                handle = owned_dir(openat(&handle, part, flags, Mode::empty())?.into())?;
            }
            Ok(Self {
                handle,
                leaf: leaf.to_path_buf(),
            })
        }

        pub(in super::super) fn lock(
            &self,
            name: &str,
            wait: Duration,
        ) -> Result<StreamLock, StreamLockAcquireError> {
            let path = Path::new(name);
            StreamLock::acquire_with(
                wait,
                || try_file_lock_at(&self.handle, path, true),
                || {
                    matches!(
                        statat(&self.handle, path, AtFlags::SYMLINK_NOFOLLOW),
                        Err(rustix::io::Errno::NOENT)
                    )
                },
            )
        }

        pub(in super::super) fn list(
            &self,
            stream: SegmentStream,
        ) -> (Vec<(SegmentMeta, bool)>, usize) {
            let Ok(entries) = Dir::read_from(&self.handle) else {
                return (Vec::new(), 1);
            };
            let names = entries.map(|entry| {
                let entry = entry?;
                Ok(PathBuf::from(OsStr::from_bytes(
                    entry.file_name().to_bytes(),
                )))
            });
            storage::list_segments_from(names, Some(stream), |name| self.stat(name))
        }

        /// The metadata of a segment. A segment that its owner cannot read can still be
        /// listed and removed: its metadata then comes from the path, and counts only when
        /// it describes the file that the verified directory holds under that name.
        fn stat(&self, name: &Path) -> io::Result<fs::Metadata> {
            use std::os::unix::fs::MetadataExt;
            match self.read(name) {
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {}
                result => return result.map(|(_, meta)| meta),
            }
            let held = statat(&self.handle, name, AtFlags::SYMLINK_NOFOLLOW)?;
            let meta = fs::symlink_metadata(self.leaf.join(name))?;
            #[expect(
                clippy::useless_conversion,
                reason = "the width of st_ino and st_dev differs between platforms"
            )]
            let same = u64::try_from(held.st_ino).ok() == Some(meta.ino())
                && u64::try_from(held.st_dev).ok() == Some(meta.dev());
            if same {
                Ok(meta)
            } else {
                Err(io::ErrorKind::PermissionDenied.into())
            }
        }

        pub(in super::super) fn read(&self, name: &Path) -> io::Result<(File, fs::Metadata)> {
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = File::from(openat(&self.handle, name, flags, Mode::empty())?);
            let meta = file.metadata()?;
            if !meta.is_file() || !is_owned_by_current_user(&meta) {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            Ok((file, meta))
        }

        pub(in super::super) fn remove(&self, name: &Path) -> io::Result<()> {
            Ok(unlinkat(&self.handle, name, AtFlags::empty())?)
        }

        pub(in super::super) fn temporary(&self) -> io::Result<TempSegment<'_>> {
            let name = PathBuf::from(format!(".compact.{}.tmp", random_hex_bytes(16)));
            let flags =
                OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC | OFlags::NOFOLLOW;
            let file = File::from(openat(&self.handle, &name, flags, Mode::RUSR | Mode::WUSR)?);
            // The umask can take the owner's write bit, and the segment keeps this mode.
            if let Err(err) = fchmod(&file, Mode::RUSR | Mode::WUSR) {
                let _ = unlinkat(&self.handle, &name, AtFlags::empty());
                return Err(err.into());
            }
            Ok(TempSegment {
                dir: self,
                name: Some(name),
                file,
            })
        }
    }

    pub(in super::super) struct TempSegment<'a> {
        dir: &'a PruneDir,
        name: Option<PathBuf>,
        file: File,
    }

    impl TempSegment<'_> {
        pub(in super::super) fn as_file(&self) -> &File {
            &self.file
        }
        pub(in super::super) fn as_file_mut(&mut self) -> &mut File {
            &mut self.file
        }

        pub(in super::super) fn persist(mut self, target: &Path) -> io::Result<()> {
            let name = self.name.as_deref().ok_or(io::ErrorKind::InvalidInput)?;
            renameat(&self.dir.handle, name, &self.dir.handle, target)?;
            self.name = None;
            Ok(())
        }
    }

    impl Drop for TempSegment<'_> {
        fn drop(&mut self) {
            if let Some(name) = &self.name {
                let _ = self.dir.remove(name);
            }
        }
    }
}

#[cfg(windows)]
mod windows {
    use super::{
        Duration, File, Path, PruneDir, SegmentMeta, SegmentStream, StreamLock,
        StreamLockAcquireError, fs, io, storage,
    };
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    impl PruneDir {
        pub(super) fn open_chain(root: &Path, leaf: &Path) -> io::Result<Self> {
            const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
            let mut chain = Vec::new();
            let mut path = root.to_owned();
            let mut rest = leaf
                .strip_prefix(root)
                .map_err(|_| io::ErrorKind::InvalidInput)?
                .components();
            loop {
                // Omit FILE_SHARE_DELETE to prevent moving any verified directory until drop.
                let file = fs::OpenOptions::new()
                    .read(true)
                    .share_mode(3)
                    .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                    .open(&path)?;
                let meta = file.metadata()?;
                if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
                chain.push(file);
                match rest.next() {
                    None => {
                        return Ok(Self {
                            path,
                            _chain: chain,
                        });
                    }
                    Some(std::path::Component::Normal(part)) => path.push(part),
                    _ => return Err(io::ErrorKind::InvalidInput.into()),
                }
            }
        }

        pub(in super::super) fn lock(
            &self,
            name: &str,
            wait: Duration,
        ) -> Result<StreamLock, StreamLockAcquireError> {
            StreamLock::acquire_exclusive_detailed(&self.path, name, wait)
        }

        pub(in super::super) fn list(
            &self,
            stream: SegmentStream,
        ) -> (Vec<(SegmentMeta, bool)>, usize) {
            storage::list_verified_segments_checked(&self.path, Some(stream))
        }

        pub(in super::super) fn read(&self, path: &Path) -> io::Result<(File, fs::Metadata)> {
            if path.parent() != Some(self.path.as_path()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            crate::utils::fs_utils::open_regular_file_sync(path, true)
        }

        pub(in super::super) fn remove(&self, path: &Path) -> io::Result<()> {
            if path.parent() != Some(self.path.as_path()) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            fs::remove_file(path)
        }

        pub(in super::super) fn temporary(&self) -> io::Result<TempSegment> {
            let file = tempfile::Builder::new()
                .prefix(".compact.")
                .suffix(".tmp")
                .tempfile_in(&self.path)?;
            Ok(TempSegment(file))
        }
    }

    pub(in super::super) struct TempSegment(tempfile::NamedTempFile);

    impl TempSegment {
        pub(in super::super) fn as_file(&self) -> &File {
            self.0.as_file()
        }
        pub(in super::super) fn as_file_mut(&mut self) -> &mut File {
            self.0.as_file_mut()
        }
        pub(in super::super) fn persist(mut self, target: &Path) -> io::Result<()> {
            const RETRIES: usize = 5;
            for attempt in 0..=RETRIES {
                match self.0.persist(target) {
                    Ok(_) => return Ok(()),
                    Err(err)
                        if err.error.kind() == io::ErrorKind::PermissionDenied
                            && attempt < RETRIES =>
                    {
                        self.0 = err.file;
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(err) => return Err(err.error),
                }
            }
            Err(io::Error::other("unable to persist compacted segment"))
        }
    }
}
