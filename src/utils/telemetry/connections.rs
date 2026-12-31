//! Per-stdio-server leases. No paths, process IDs, prompts or host identifiers in a marker.
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use serde::Serialize;

use super::{Consent, TelemetryEvent, TelemetryPaths, writer};
use crate::utils::fs_utils::{
    create_strict_dir_0700, fingerprint_from_meta, is_owned_by_current_user, random_hex_bytes,
    verify_real_dir_owned,
};

const DIR: &str = "connections";
const MAX_ENTRIES: usize = 512;
const MAX_DIR_SCAN: usize = MAX_ENTRIES * 4;
pub(super) const PULSE: Duration = Duration::from_secs(30);
const EXPIRES: Duration = Duration::from_secs(120);
const IDLE: Duration = Duration::from_secs(300);
const RETAIN: Duration = Duration::from_hours(24);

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
    paths: TelemetryPaths,
    consent: Consent,
    warned: AtomicBool,
}

pub(crate) fn report_unavailable() {
    let _ = std::io::stderr().write_all(b"agy-fast: MCP connection telemetry unavailable\n");
}

impl Lease {
    pub(super) fn new(paths: &TelemetryPaths, consent: Consent) -> Self {
        Self {
            id: random_hex_bytes(16),
            started: Instant::now(),
            activity: AtomicU64::new(LOADED),
            paths: paths.clone(),
            consent,
            warned: AtomicBool::new(false),
        }
    }

    fn warn_once(&self) {
        if !self.warned.swap(true, Ordering::Relaxed) {
            report_unavailable();
        }
    }

    fn create_file(&self) -> Option<Marker> {
        let paths = &self.paths;
        let root = create_strict_dir_0700(&paths.telemetry_dir, &paths.strict_dirs)?;
        let dir = create_strict_dir_0700(&root.join(DIR), &[root])?;
        let path = dir.join(format!("{}.live", self.id));
        if !fs::symlink_metadata(&path).is_err_and(|e| e.kind() == ErrorKind::NotFound) {
            return None;
        }
        // Reap abandoned leases on the writer path only. Never mutate a store on inspection.
        let mut counts = ConnectionSummary::default();
        let entries = counts.scan(paths, true);
        if counts.truncated || entries >= MAX_ENTRIES {
            return None;
        }
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(&path).ok()?;
        Some(Marker { file, path })
    }

    fn state_at(&self, elapsed: u64) -> u64 {
        match self.activity.load(Ordering::Relaxed) {
            LOADED => LOADED,
            READY => READY,
            last if elapsed.saturating_sub(last - USED) >= IDLE.as_secs() => IDLE_AFTER_USE,
            _ => USED,
        }
    }

    fn refresh(&self, marker: &mut Option<Marker>) {
        if !self.consent.is_granted() {
            // Dropping the marker removes its file.
            *marker = None;
            return;
        }
        let len = match marker.as_ref().map(Marker::current_len).transpose() {
            Ok(len) => len,
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(_) => {
                self.warn_once();
                return;
            }
        };
        if len.is_none() {
            *marker = None;
            *marker = self.create_file();
        }
        let Some(marker) = marker else {
            self.warn_once();
            return;
        };
        let state = self.state_at(self.started.elapsed().as_secs());
        let updated = if len.unwrap_or(LOADED) == state {
            marker.file.set_modified(SystemTime::now())
        } else {
            marker.file.set_len(state)
        };
        if updated.is_err() {
            self.warn_once();
        }
    }
}

struct Marker {
    file: fs::File,
    path: PathBuf,
}

impl Marker {
    fn current_len(&self) -> std::io::Result<u64> {
        let meta = fs::symlink_metadata(&self.path)?;
        if !meta.is_file()
            || !is_owned_by_current_user(&meta)
            || fingerprint_from_meta(&self.file.metadata()?) != fingerprint_from_meta(&meta)
        {
            return Err(ErrorKind::InvalidData.into());
        }
        Ok(meta.len())
    }
}

impl Drop for Marker {
    fn drop(&mut self) {
        if self.current_len().is_ok() {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Only initial registrations need a fallback. After that, the writer samples activity on each pulse.
#[derive(Default)]
pub(super) struct PendingLeases(Mutex<Vec<Weak<Lease>>>);

impl PendingLeases {
    // Cold registration only. Never hold this lock while creating or refreshing a marker.
    fn queue(&self) -> std::sync::MutexGuard<'_, Vec<Weak<Lease>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn push(&self, weak: Weak<Lease>) -> bool {
        let mut pending = self.queue();
        if pending.len() == MAX_ENTRIES {
            pending.retain(|w| w.strong_count() > 0);
            if pending.len() == MAX_ENTRIES {
                return false;
            }
        }
        pending.push(weak);
        true
    }

    fn take(&self) -> Vec<Weak<Lease>> {
        std::mem::take(&mut *self.queue())
    }
}

/// Only the writer owns markers. A failed registration stays eligible for the next pulse.
#[derive(Default)]
pub(super) struct Leases {
    active: Vec<(Weak<Lease>, Option<Marker>)>,
    pub(super) pending: Arc<PendingLeases>,
}

impl Leases {
    fn retire_closed(&mut self) {
        self.active.retain(|(weak, _)| weak.strong_count() > 0);
    }

    pub(super) fn drain_pending(&mut self) {
        for weak in self.pending.take() {
            self.track(weak);
        }
    }

    pub(super) fn flush(&mut self) {
        self.retire_closed();
        self.drain_pending();
    }

    pub(super) fn track(&mut self, weak: Weak<Lease>) {
        let Some(lease) = weak.upgrade() else { return };
        if let Some((_, marker)) = self.active.iter_mut().find(|(w, _)| w.ptr_eq(&weak)) {
            lease.refresh(marker);
            return;
        }
        self.retire_closed();
        if self.active.len() >= MAX_ENTRIES {
            lease.warn_once();
            return;
        }
        let mut marker = None;
        lease.refresh(&mut marker);
        self.active.push((weak, marker));
    }

    pub(super) fn pulse(&mut self) {
        self.active.retain_mut(|(weak, marker)| {
            let Some(lease) = weak.upgrade() else {
                return false;
            };
            lease.refresh(marker);
            true
        });
        self.drain_pending();
    }
}

/// A guard belongs to one server, including all concurrent requests on that server.
#[derive(Debug)]
pub(crate) struct ConnectionGuard {
    lease: Arc<Lease>,
    sequence: AtomicU64,
    /// False while the system refuses the writer thread. A later call then registers the server.
    is_registered: AtomicBool,
}

impl ConnectionGuard {
    pub(crate) fn new(paths: &TelemetryPaths, consent: Consent) -> Self {
        let lease = Arc::new(Lease::new(paths, consent));
        let is_registered = writer::register_connection(Arc::downgrade(&lease));
        if !is_registered {
            lease.warn_once();
        }
        Self {
            lease,
            sequence: AtomicU64::new(0),
            is_registered: AtomicBool::new(is_registered),
        }
    }

    fn refresh(&self) {
        let lease = Arc::downgrade(&self.lease);
        if self.is_registered.load(Ordering::Relaxed) {
            writer::refresh_connection(lease);
        } else if writer::register_connection(lease) {
            self.is_registered.store(true, Ordering::Relaxed);
        }
    }

    /// Queues the event of one reply of this server.
    pub(crate) fn record(&self, mut event: TelemetryEvent) {
        event.instance_id = Some(self.lease.id.clone());
        event.sequence = Some(self.next_sequence());
        writer::enqueue_event(event, self.lease.paths.clone(), self.lease.consent.clone());
    }

    pub(crate) fn mark_ready(&self) {
        if self.lease.activity.fetch_max(READY, Ordering::Relaxed) == LOADED {
            self.refresh();
        }
    }

    fn next_sequence(&self) -> u64 {
        let now = USED + self.lease.started.elapsed().as_secs();
        let last = self.lease.activity.fetch_max(now, Ordering::Relaxed);
        if last < USED
            || now.saturating_sub(last) >= IDLE.as_secs()
            || !self.is_registered.load(Ordering::Relaxed)
        {
            self.refresh();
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
        for (index, entry) in entries.take(MAX_DIR_SCAN + 1).enumerate() {
            if index == MAX_DIR_SCAN {
                self.truncated = true;
                break;
            }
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
            if remaining == MAX_ENTRIES {
                self.truncated = true;
                break;
            }
            remaining += 1;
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
            let Ok(modified) = meta.modified() else {
                self.read_errors += 1;
                continue;
            };
            // Allow one refresh interval of clock skew. A larger offset cannot establish liveness.
            let age = match modified.elapsed() {
                Ok(age) => age,
                Err(skew) if skew.duration() <= PULSE => Duration::ZERO,
                Err(_) => {
                    self.read_errors += 1;
                    continue;
                }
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
        let guard = ConnectionGuard::new(&paths, Consent::Granted);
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
    fn refresh_recovers_a_marker_reclaimed_by_another_server() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let guard = ConnectionGuard::new(&paths, Consent::Granted);
        writer::flush_background(Duration::from_secs(5));
        let marker = paths
            .telemetry_dir
            .join(DIR)
            .join(format!("{}.live", guard.lease.id));
        fs::OpenOptions::new()
            .write(true)
            .open(&marker)?
            .set_modified(SystemTime::now() - RETAIN - Duration::from_secs(1))?;
        assert_eq!(ConnectionSummary::collect([&paths]).stale, 1);
        let _other = ConnectionGuard::new(&paths, Consent::Granted);
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(ConnectionSummary::collect([&paths]).loaded, 1);
        assert!(!marker.try_exists()?);

        guard.mark_ready();
        writer::flush_background(Duration::from_secs(5));
        let counts = ConnectionSummary::collect([&paths]);
        assert_eq!(counts.ready, 1);
        assert_eq!(counts.loaded, 1);
        assert!(marker.is_file());
        Ok(())
    }

    #[test]
    fn refresh_retries_after_initial_registration_failure() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        fs::write(&paths.telemetry_dir, b"blocked")?;
        let guard = ConnectionGuard::new(&paths, Consent::Granted);
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(fs::read(&paths.telemetry_dir)?, b"blocked");
        fs::remove_file(&paths.telemetry_dir)?;
        guard.mark_ready();
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(ConnectionSummary::collect([&paths]).ready, 1);
        Ok(())
    }

    #[test]
    fn quiet_server_retries_failed_registration_and_missing_markers_on_pulse() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        fs::write(&paths.telemetry_dir, b"blocked")?;
        let lease = Arc::new(Lease::new(&paths, Consent::Granted));
        let mut leases = Leases::default();
        leases.track(Arc::downgrade(&lease));
        fs::remove_file(&paths.telemetry_dir)?;
        leases.pulse();
        assert_eq!(ConnectionSummary::collect([&paths]).loaded, 1);
        fs::remove_file(
            paths
                .telemetry_dir
                .join(DIR)
                .join(format!("{}.live", lease.id)),
        )?;
        leases.pulse();
        assert_eq!(ConnectionSummary::collect([&paths]).loaded, 1);
        drop(lease);
        leases.pulse();
        assert_eq!(
            ConnectionSummary::collect([&paths]),
            ConnectionSummary::default()
        );
        Ok(())
    }

    #[test]
    fn first_reply_can_register_without_an_initial_writer_message() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let guard = ConnectionGuard {
            lease: Arc::new(Lease::new(&paths, Consent::Granted)),
            sequence: AtomicU64::new(0),
            is_registered: AtomicBool::new(false),
        };
        guard.lease.activity.store(USED, Ordering::Relaxed);
        assert_eq!(guard.next_sequence(), 1);
        assert!(guard.is_registered.load(Ordering::Relaxed));
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(ConnectionSummary::collect([&paths]).used, 1);
        Ok(())
    }

    #[test]
    fn a_marker_goes_when_the_user_turns_telemetry_off() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let cache = home.path().to_string_lossy().into_owned();
        let env = std::collections::HashMap::from([
            ("AGY_FAST_CACHE_DIR".to_owned(), cache.clone()),
            ("HOME".to_owned(), cache.clone()),
            ("USERPROFILE".to_owned(), cache),
        ]);
        let lease = Arc::new(Lease::new(&paths, Consent::Saved(Some(Arc::new(env)))));
        let mut leases = Leases::default();
        leases.track(Arc::downgrade(&lease));
        for (saved, loaded) in [(true, 1), (false, 0), (true, 1)] {
            let config = format!("{{\"telemetry\":{saved}}}");
            fs::write(home.path().join("config.json"), config)?;
            leases.pulse();
            assert_eq!(ConnectionSummary::collect([&paths]).loaded, loaded);
        }
        Ok(())
    }

    #[test]
    fn refresh_and_shutdown_leave_a_replacement_file_alone() -> TestResult {
        let home = tempfile::tempdir()?;
        let paths = paths(home.path());
        let guard = ConnectionGuard::new(&paths, Consent::Granted);
        writer::flush_background(Duration::from_secs(5));
        let marker = paths
            .telemetry_dir
            .join(DIR)
            .join(format!("{}.live", guard.lease.id));
        fs::rename(&marker, home.path().join("old"))?;
        fs::write(&marker, b"replacement")?;
        guard.mark_ready();
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(fs::read(&marker)?, b"replacement");
        drop(guard);
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(fs::read(&marker)?, b"replacement");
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
        let lease = Lease::new(&paths, Consent::Granted);
        assert!(lease.create_file().is_none());
        let file = fs::OpenOptions::new().write(true).open(&first)?;
        file.set_modified(SystemTime::now() - EXPIRES - Duration::from_secs(1))?;
        assert_eq!(ConnectionSummary::collect([&paths]).stale, 1);
        assert!(lease.create_file().is_none());
        file.set_modified(SystemTime::now() - RETAIN - Duration::from_secs(1))?;
        drop(file);
        assert_eq!(ConnectionSummary::collect([&paths]).stale, 1);
        assert!(first.exists());
        let _replacement = lease.create_file().ok_or("failed to reclaim stale lease")?;
        assert!(!first.exists());
        let counts = ConnectionSummary::collect([&paths]);
        assert_eq!(counts.loaded, MAX_ENTRIES);
        assert!(!counts.truncated);
        fs::write(dir.join("note.txt"), "ignore me")?;
        assert!(!ConnectionSummary::collect([&paths]).truncated);
        fs::File::create(dir.join(format!("{MAX_ENTRIES:032x}.live")))?;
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
        let _guard = ConnectionGuard::new(&paths, Consent::Granted);
        writer::flush_background(Duration::from_secs(5));
        assert_eq!(ConnectionSummary::collect([&paths]).read_errors, 1);
        assert_eq!(fs::read_dir(target)?.count(), 0);
        Ok(())
    }
}
