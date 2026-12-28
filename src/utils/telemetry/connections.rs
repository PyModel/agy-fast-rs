//! Per-stdio-server leases. No paths, process IDs, prompts or host identifiers in a lease.
use std::fs;
use std::io::{ErrorKind, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;
use tempfile::NamedTempFile;

use super::{TelemetryPaths, writer};
use crate::utils::fs_utils::{
    create_strict_dir_0700, is_owned_by_current_user, random_hex_bytes, verify_real_dir_owned,
};

const DIR: &str = "connections";
const MAX_ENTRIES: usize = 512;
pub(super) const PULSE: Duration = Duration::from_secs(30);
const EXPIRES: Duration = Duration::from_secs(120);
const IDLE: Duration = Duration::from_secs(300);
const RETAIN: Duration = Duration::from_secs(86_400);

// Length encodes the whole state. A reader needs only no-follow metadata, never a partial write.
const LOADED: u64 = 0;
const READY: u64 = 1;
const USED: u64 = 2;
const IDLE_AFTER_USE: u64 = 3;

/// Only the background writer touches the file. Its weak reference does not keep a server alive.
#[derive(Debug)]
pub(super) struct Lease {
    id: String,
    started: Instant,
    // LOADED, READY or USED plus the elapsed seconds of the last reply.
    activity: AtomicU64,
    file: OnceLock<NamedTempFile>,
}

pub(crate) fn report_unavailable() {
    let _ = std::io::stderr().write_all(b"agy-fast: MCP connection telemetry unavailable\n");
}

impl Lease {
    pub(super) fn register(&self, paths: &TelemetryPaths) -> bool {
        let Some(file) = self.create_file(paths) else {
            report_unavailable();
            return false;
        };
        let _ = self.file.set(file);
        self.refresh();
        true
    }

    fn create_file(&self, paths: &TelemetryPaths) -> Option<NamedTempFile> {
        let root = create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs)?;
        let dir = create_strict_dir_0700(&root.join(DIR), &[root])?;
        // Reap abandoned leases on the writer path only. Never mutate a store on inspection.
        let mut counts = ConnectionSummary::default();
        let entries = counts.scan(paths, true);
        if counts.truncated || entries >= MAX_ENTRIES {
            return None;
        }
        tempfile::Builder::new()
            .prefix(&self.id)
            .rand_bytes(0)
            .suffix(".live")
            .tempfile_in(&dir)
            .ok()
    }

    fn state_at(&self, elapsed: u64) -> u64 {
        match self.activity.load(Ordering::Relaxed) {
            LOADED => LOADED,
            READY => READY,
            last if elapsed.saturating_sub(last - USED) >= IDLE.as_secs() => IDLE_AFTER_USE,
            _ => USED,
        }
    }

    pub(super) fn refresh(&self) {
        let Some(file) = self.file.get() else { return };
        let state = self.state_at(self.started.elapsed().as_secs());
        let file = file.as_file();
        if file.metadata().is_ok_and(|meta| meta.len() == state) {
            let _ = file.set_modified(SystemTime::now());
        } else {
            let _ = file.set_len(state);
        }
    }
}

/// A guard belongs to one server, including all concurrent requests on that server.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    lease: Arc<Lease>,
    sequence: AtomicU64,
}

impl ConnectionGuard {
    pub(crate) fn new(paths: &TelemetryPaths) -> Self {
        let lease = Arc::new(Lease {
            id: random_hex_bytes(16),
            started: Instant::now(),
            activity: AtomicU64::new(LOADED),
            file: OnceLock::new(),
        });
        if !writer::track_connection(Arc::downgrade(&lease), Some(paths.clone())) {
            report_unavailable();
        }
        Self {
            lease,
            sequence: AtomicU64::new(0),
        }
    }

    pub(crate) fn id(&self) -> &str {
        &self.lease.id
    }

    pub(crate) fn mark_ready(&self) {
        if self.lease.activity.fetch_max(READY, Ordering::Relaxed) == LOADED {
            let _ = writer::track_connection(Arc::downgrade(&self.lease), None);
        }
    }

    pub(crate) fn next_sequence(&self) -> u64 {
        let now = USED + self.lease.started.elapsed().as_secs();
        let last = self.lease.activity.fetch_max(now, Ordering::Relaxed);
        if last < USED || now.saturating_sub(last) >= IDLE.as_secs() {
            let _ = writer::track_connection(Arc::downgrade(&self.lease), None);
        }
        self.sequence.fetch_add(1, Ordering::Relaxed) + 1
    }
}

/// Disjoint current states across discovered stores, independent of the selected event window.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConnectionSummary {
    pub loaded: usize,
    pub ready: usize,
    pub used: usize,
    pub idle: usize,
    pub stale: usize,
    pub read_errors: usize,
    pub truncated: bool,
}

impl ConnectionSummary {
    #[must_use]
    pub fn collect<'a>(paths: impl IntoIterator<Item = &'a TelemetryPaths>) -> Self {
        let mut counts = Self::default();
        for store in paths {
            counts.scan(store, false);
        }
        counts
    }

    fn scan(&mut self, paths: &TelemetryPaths, reap: bool) -> usize {
        let mut remaining = 0;
        let dir = paths.telemetry_dir.join(DIR);
        if fs::symlink_metadata(&paths.telemetry_dir)
            .is_err_and(|e| e.kind() == ErrorKind::NotFound)
        {
            return 0;
        }
        if !verify_real_dir_owned(&paths.telemetry_dir) {
            self.read_errors += 1;
            return 0;
        }
        if fs::symlink_metadata(&dir).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            return 0;
        }
        if !verify_real_dir_owned(&dir) {
            self.read_errors += 1;
            return 0;
        }
        let Ok(entries) = fs::read_dir(dir) else {
            self.read_errors += 1;
            return 0;
        };
        for (index, entry) in entries.take(MAX_ENTRIES + 1).enumerate() {
            if index == MAX_ENTRIES {
                self.truncated = true;
                break;
            }
            remaining += 1;
            let Ok(entry) = entry else {
                self.read_errors += 1;
                continue;
            };
            if !entry
                .file_name()
                .to_str()
                .and_then(|s| s.strip_suffix(".live"))
                .is_some_and(|id| {
                    id.len() == 32
                        && id
                            .bytes()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                })
            {
                continue;
            }
            let meta = match entry.metadata() {
                Ok(meta)
                    if meta.is_file()
                        && is_owned_by_current_user(&meta)
                        && meta.len() <= IDLE_AFTER_USE =>
                {
                    meta
                }
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                _ => {
                    self.read_errors += 1;
                    continue;
                }
            };
            let Some(age) = meta.modified().ok().and_then(|t| t.elapsed().ok()) else {
                self.read_errors += 1;
                continue;
            };
            if age >= EXPIRES {
                self.stale += 1;
                if reap && age >= RETAIN && fs::remove_file(entry.path()).is_ok() {
                    remaining -= 1;
                }
                continue;
            }
            match meta.len() {
                LOADED => self.loaded += 1,
                READY => self.ready += 1,
                USED => self.used += 1,
                IDLE_AFTER_USE => self.idle += 1,
                _ => self.read_errors += 1,
            }
        }
        remaining
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn paths(root: &std::path::Path) -> TelemetryPaths {
        TelemetryPaths {
            cache_dir: root.to_owned(),
            telemetry_dir: root.join("store"),
            strict_dirs: vec![root.to_owned()],
        }
    }

    #[test]
    fn server_leases_have_disjoint_states_without_recording_calls() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let counts = || {
            writer::flush_background(Duration::from_secs(5));
            ConnectionSummary::collect([&paths])
        };
        let guard = ConnectionGuard::new(&paths);
        assert_eq!(counts().loaded, 1);
        guard.mark_ready();
        assert_eq!(counts().ready, 1);
        assert_eq!(guard.next_sequence(), 1);
        guard.mark_ready();
        assert_eq!(counts().used, 1);
        let last = guard.lease.activity.load(Ordering::Relaxed) - USED;
        assert_eq!(guard.lease.state_at(last + IDLE.as_secs() - 1), USED);
        assert_eq!(guard.lease.state_at(last + IDLE.as_secs()), IDLE_AFTER_USE);
        assert_eq!(super::super::read_events(&paths).files_read, 0);
        drop(guard);
        assert_eq!(counts(), ConnectionSummary::default());
        Ok(())
    }

    #[test]
    fn full_directory_stays_bounded_and_only_writers_reclaim_expired_leases() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let dir = paths.telemetry_dir.join(DIR);
        fs::create_dir_all(&dir)?;
        for n in 0..MAX_ENTRIES {
            fs::File::create(dir.join(format!("{n:032x}.live")))?;
        }
        let first = dir.join(format!("{:032x}.live", 0));
        let lease = Lease {
            id: random_hex_bytes(16),
            started: Instant::now(),
            activity: AtomicU64::new(LOADED),
            file: OnceLock::new(),
        };
        assert!(lease.create_file(&paths).is_none());
        let file = fs::OpenOptions::new().write(true).open(&first)?;
        file.set_modified(SystemTime::now() - EXPIRES - Duration::from_secs(1))?;
        assert_eq!(ConnectionSummary::collect([&paths]).stale, 1);
        assert!(lease.create_file(&paths).is_none());
        file.set_modified(SystemTime::now() - RETAIN - Duration::from_secs(1))?;
        drop(file);
        assert_eq!(ConnectionSummary::collect([&paths]).stale, 1);
        assert!(first.exists());
        let _replacement = lease
            .create_file(&paths)
            .ok_or("failed to reclaim stale lease")?;
        assert!(!first.exists());
        let counts = ConnectionSummary::collect([&paths]);
        assert_eq!(counts.loaded, MAX_ENTRIES);
        assert!(!counts.truncated);
        fs::write(dir.join("note.txt"), "ignore me")?;
        assert!(ConnectionSummary::collect([&paths]).truncated);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn connection_directory_must_not_be_a_symlink() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        fs::create_dir(&paths.telemetry_dir)?;
        let target = home.path().join("target");
        fs::create_dir(&target)?;
        std::os::unix::fs::symlink(&target, paths.telemetry_dir.join(DIR))?;
        let _guard = ConnectionGuard::new(&paths);
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(ConnectionSummary::collect([&paths]).read_errors, 1);
        assert_eq!(fs::read_dir(target)?.count(), 0);
        Ok(())
    }
}
