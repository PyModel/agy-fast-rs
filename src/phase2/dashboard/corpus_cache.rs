//! Incremental mtime/size transcript corpus cache for fast warm dashboard refreshes.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, SkippedTranscriptFile,
    collect_transcript_files_with_real_paths, is_brain_child_dir_skipped,
    load_single_analyzed_file_with_min_step_ts,
};
use crate::utils::fs_utils::resolve_path;

use super::DashboardTimeWindow;
use super::ledger_types::ScanProgress;

const PARSE_BATCH_SIZE: usize = 256;
/// Cap cold-scan parse workers so multi-dozen-MB transcripts do not fragment heap arenas.
const MAX_PARSE_WORKERS: usize = 6;
/// Periodic safety resync for cached `brain/` root listings.
const BRAIN_FULL_WALK_INTERVAL: Duration = Duration::from_secs(60);
/// Newly created session subdirectories without a transcript yet are probed until this age.
const PENDING_SESSION_WINDOW: Duration = Duration::from_secs(300);

/// A file read less than this long after its mtime may have been read while a
/// writer was still filling it, yet carry the length and mtime of the finished
/// write (observed on Windows). Such a read is cached but parsed again on the
/// next refresh, until a read happens this long after the mtime. An mtime later
/// than the read is never trusted. 2 s also covers the coarsest common mtime
/// granularity (FAT).
const RACY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
enum CachedOutcome {
    Session(Arc<AnalyzedSession>),
    Empty,
}

enum ParseSlot {
    Cached(PathBuf, CachedTranscriptEntry),
    Skipped(PathBuf, SkippedTranscriptFile),
}

struct ParseCandidate {
    path: PathBuf,
    file_str: String,
    file_len: u64,
    mtime_ns: u128,
    file_id: (u64, u64),
}

#[derive(Debug, Clone)]
struct CachedTranscriptEntry {
    file_len: u64,
    mtime_ns: u128,
    file_id: (u64, u64),
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    /// Minimum fixed (non-clock-dependent) `created_at` ms across every step kept in `outcome`
    /// when parsed under a bounded window. `None` for unbounded scans, `Empty`, relative
    /// timestamps, or if any kept step lacked a valid fixed timestamp.
    min_step_ts_ms: Option<i64>,
    /// True when any step in the transcript carried a clock-dependent relative timestamp
    /// (e.g. `"1d"`, `"today"`), which disqualifies monotonic reuse when `since_ms` advances.
    clock_dependent: bool,
    /// True only when the file was read at least `RACY_WINDOW` after its mtime.
    settled: bool,
    outcome: CachedOutcome,
}

fn can_reuse_entry_for_window(hit: &CachedTranscriptEntry, window: DashboardTimeWindow) -> bool {
    if !hit.settled || hit.clock_dependent || hit.until_ms != window.until_ms {
        return false;
    }
    if hit.since_ms == window.since_ms {
        return true;
    }
    // Monotonic narrowing: when a bounded window's `since_ms` advances (e.g., rolling `?days=N`
    // minute rollover) with identical `until_ms`, any non-clock-dependent `Empty` file stays
    // `Empty` and any `Session` whose earliest fixed step timestamp is already `>= new_since`
    // yields bit-for-bit identical analysis.
    if let (Some(old_since), Some(new_since)) = (hit.since_ms, window.since_ms)
        && new_since >= old_since
    {
        return match &hit.outcome {
            CachedOutcome::Empty => true,
            CachedOutcome::Session(_) => hit.min_step_ts_ms.is_some_and(|m| m >= new_since),
        };
    }
    false
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
const fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

fn matches_expected_canonical(path: &Path, expected_real: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|canon| canon == expected_real)
}

/// Result returned from an incremental corpus scan/refresh pass.
#[derive(Debug, Clone)]
pub struct CorpusRefreshResult {
    pub sessions: Vec<Arc<AnalyzedSession>>,
    pub skipped_files: Vec<SkippedTranscriptFile>,
    pub progress: ScanProgress,
    pub walk_ms: f64,
    pub parse_ms: f64,
    pub changed: bool,
}

#[derive(Debug, Clone)]
struct CachedBrainRoot {
    dir_mtime_ns: u128,
    settled: bool,
    files: Vec<(String, PathBuf)>,
    walk_skipped: Vec<SkippedTranscriptFile>,
    probe_skipped: HashMap<PathBuf, Vec<SkippedTranscriptFile>>,
    pending_session_dirs: Vec<PathBuf>,
    last_full_walk: Instant,
}

/// Result of discovering transcript files across configured roots.
#[derive(Debug, Clone)]
pub(crate) struct DiscoveredCorpus {
    pub files: Vec<String>,
    pub expected_real: Vec<PathBuf>,
    pub skipped: Vec<SkippedTranscriptFile>,
    pub walk_ms: f64,
    pub used_cache: bool,
}

/// Caches `brain/` directory listings keyed by root directory mtime so live refreshes avoid
/// walking thousands of unchanged session folders every few seconds.
#[derive(Debug, Default)]
pub(crate) struct CorpusDiscoveryCache {
    brain_roots: HashMap<PathBuf, CachedBrainRoot>,
}

impl CorpusDiscoveryCache {
    pub(crate) fn invalidate(&mut self) {
        self.brain_roots.clear();
    }

    pub(crate) fn discover(&mut self, roots: &[PathBuf], now_ns: u128) -> DiscoveredCorpus {
        let walk_start = Instant::now();
        if roots.is_empty() {
            return DiscoveredCorpus {
                files: Vec::new(),
                expected_real: Vec::new(),
                skipped: Vec::new(),
                walk_ms: duration_ms(walk_start),
                used_cache: false,
            };
        }

        let mut seen_real_files: HashSet<PathBuf> = HashSet::new();
        let mut seen_skipped: HashSet<(String, Option<String>, String)> = HashSet::new();
        let mut file_pairs: Vec<(String, PathBuf)> = Vec::new();
        let mut skipped: Vec<SkippedTranscriptFile> = Vec::new();
        let mut used_cache = false;

        for root in roots {
            let (root_files, root_skipped, hit) = if root.file_name() == Some(OsStr::new("brain")) {
                self.discover_brain_root(root, now_ns)
            } else {
                let mut root_skipped = Vec::new();
                let root_str = root.to_string_lossy().into_owned();
                let found =
                    collect_transcript_files_with_real_paths(&[root_str], &mut root_skipped);
                (found, root_skipped, false)
            };
            used_cache |= hit;
            for (file, real_path) in root_files {
                if seen_real_files.insert(real_path.clone()) {
                    file_pairs.push((file, real_path));
                }
            }
            for sk in root_skipped {
                if seen_skipped.insert((sk.path.clone(), sk.code.clone(), sk.reason.clone())) {
                    skipped.push(sk);
                }
            }
        }

        file_pairs.sort_by(|a, b| a.0.cmp(&b.0));
        let (files, expected_real): (Vec<String>, Vec<PathBuf>) = file_pairs.into_iter().unzip();
        DiscoveredCorpus {
            files,
            expected_real,
            skipped,
            walk_ms: duration_ms(walk_start),
            used_cache,
        }
    }

    fn discover_brain_root(
        &mut self,
        root: &Path,
        now_ns: u128,
    ) -> (Vec<(String, PathBuf)>, Vec<SkippedTranscriptFile>, bool) {
        let resolved_root = resolve_path(&root.to_string_lossy(), None);
        let Ok(meta) = fs::metadata(&resolved_root) else {
            self.brain_roots.remove(&resolved_root);
            let mut skipped = Vec::new();
            let root_str = resolved_root.to_string_lossy().into_owned();
            let found = collect_transcript_files_with_real_paths(&[root_str], &mut skipped);
            return (found, skipped, false);
        };
        if !meta.is_dir() {
            self.brain_roots.remove(&resolved_root);
            let mut skipped = Vec::new();
            let root_str = resolved_root.to_string_lossy().into_owned();
            let found = collect_transcript_files_with_real_paths(&[root_str], &mut skipped);
            return (found, skipped, false);
        }

        let dir_mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_nanos());

        if let Some(cached) = self.brain_roots.get_mut(&resolved_root)
            && cached.settled
            && dir_mtime_ns > 0
            && cached.dir_mtime_ns == dir_mtime_ns
            && cached.last_full_walk.elapsed() < BRAIN_FULL_WALK_INTERVAL
        {
            if !cached.pending_session_dirs.is_empty() {
                let mut seen_real: HashSet<PathBuf> =
                    cached.files.iter().map(|(_, rp)| rp.clone()).collect();
                let mut still_pending = Vec::new();
                let mut added_any = false;
                for pdir in cached.pending_session_dirs.drain(..) {
                    let pdir_str = pdir.to_string_lossy().into_owned();
                    let mut probe_skipped = Vec::new();
                    let found =
                        collect_transcript_files_with_real_paths(&[pdir_str], &mut probe_skipped);
                    // Replace any prior full-walk errors under `pdir` with this probe's current errors.
                    cached
                        .walk_skipped
                        .retain(|sk| !Path::new(&sk.path).starts_with(&pdir));
                    let had_probe_error = !probe_skipped.is_empty();
                    if had_probe_error {
                        cached.probe_skipped.insert(pdir.clone(), probe_skipped);
                    } else {
                        cached.probe_skipped.remove(&pdir);
                    }
                    for (file, real_path) in &found {
                        if seen_real.insert(real_path.clone()) {
                            cached.files.push((file.clone(), real_path.clone()));
                            added_any = true;
                        }
                    }
                    if (found.is_empty() || had_probe_error) && is_recent_dir(&pdir, now_ns) {
                        still_pending.push(pdir);
                    }
                }
                if added_any {
                    cached.files.sort_by(|a, b| a.0.cmp(&b.0));
                }
                cached.pending_session_dirs = still_pending;
            }
            let mut combined_skipped = cached.walk_skipped.clone();
            for list in cached.probe_skipped.values() {
                for sk in list {
                    if !combined_skipped.contains(sk) {
                        combined_skipped.push(sk.clone());
                    }
                }
            }
            return (cached.files.clone(), combined_skipped, true);
        }

        let mut root_skipped = Vec::new();
        let root_str = resolved_root.to_string_lossy().into_owned();
        let root_files = collect_transcript_files_with_real_paths(&[root_str], &mut root_skipped);
        let pending_session_dirs =
            collect_pending_session_dirs(&resolved_root, &root_files, now_ns);
        let settled = dir_mtime_ns > 0
            && now_ns
                .checked_sub(dir_mtime_ns)
                .is_some_and(|age| age >= RACY_WINDOW.as_nanos());
        self.brain_roots.insert(
            resolved_root,
            CachedBrainRoot {
                dir_mtime_ns,
                settled,
                files: root_files.clone(),
                walk_skipped: root_skipped.clone(),
                probe_skipped: HashMap::new(),
                pending_session_dirs,
                last_full_walk: Instant::now(),
            },
        );
        (root_files, root_skipped, false)
    }
}

fn is_recent_dir(dir: &Path, now_ns: u128) -> bool {
    let Ok(meta) = fs::metadata(dir) else {
        return false;
    };
    if !meta.is_dir() {
        return false;
    }
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    now_ns
        .checked_sub(mtime_ns)
        .is_none_or(|age| age <= PENDING_SESSION_WINDOW.as_nanos())
}

fn collect_pending_session_dirs(
    root: &Path,
    found_files: &[(String, PathBuf)],
    now_ns: u128,
) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let represented: HashSet<std::ffi::OsString> = found_files
        .iter()
        .filter_map(|(f, _)| {
            Path::new(f)
                .strip_prefix(root)
                .ok()
                .and_then(|rel| rel.components().next())
                .map(|c| c.as_os_str().to_os_string())
        })
        .collect();
    let root_canon = fs::canonicalize(root).ok();
    let mut dir_entries: Vec<(std::ffi::OsString, PathBuf)> = Vec::new();
    let mut has_system_generated_child = false;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let os_name = entry.file_name();
        let path = entry.path();
        if ft.is_dir() {
            if os_name == OsStr::new(".system_generated") {
                has_system_generated_child = true;
            }
            dir_entries.push((os_name, path));
        } else if ft.is_symlink()
            && os_name == OsStr::new(".system_generated")
            && let Some(ref rc) = root_canon
            && fs::canonicalize(&path).is_ok_and(|real| {
                real.starts_with(rc) && fs::metadata(&real).is_ok_and(|m| m.is_dir())
            })
        {
            has_system_generated_child = true;
            dir_entries.push((os_name, path));
        }
    }
    let mut pending = Vec::new();
    for (os_name, path) in dir_entries {
        let name = os_name.to_string_lossy();
        if is_brain_child_dir_skipped(&name)
            || (has_system_generated_child && name != ".system_generated")
            || represented.contains(&os_name)
        {
            continue;
        }
        if is_recent_dir(&path, now_ns) {
            pending.push(path);
        }
    }
    pending
}

/// Stateful mtime + size cache avoiding re-parsing unchanged Antigravity transcripts.
///
/// Files read less than `RACY_WINDOW` after their mtime are parsed again on the next refresh.
/// Transient read failures (`Skipped`) are never cached so subsequent refreshes retry them.
#[derive(Debug, Default)]
pub struct TranscriptCorpusCache {
    entries: HashMap<PathBuf, CachedTranscriptEntry>,
    last_skipped: Vec<SkippedTranscriptFile>,
    discovery: CorpusDiscoveryCache,
}

impl TranscriptCorpusCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[inline(never)]
    pub fn refresh_corpus(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
    ) -> CorpusRefreshResult {
        self.refresh_corpus_with_clock(roots, window, progress_cb, &system_now_ns)
    }

    /// `now_ns` reads the wall clock (nanoseconds since the Unix epoch) just
    /// before each file is parsed; tests pass a fixed clock.
    fn refresh_corpus_with_clock(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> CorpusRefreshResult {
        let discovered = self.discovery.discover(roots, now_ns());
        let (result, discovery_stale) =
            self.refresh_from_discovered(&discovered, window, progress_cb, true, now_ns);
        if discovery_stale {
            self.discovery.invalidate();
            let fresh = self.discovery.discover(roots, now_ns());
            let (mut retry, _) =
                self.refresh_from_discovered(&fresh, window, progress_cb, true, now_ns);
            retry.changed |= result.changed;
            return retry;
        }
        result
    }

    /// Refresh this window from a pre-discovered file listing.
    ///
    /// When `build_sessions_if_unchanged` is `false` and nothing changed, `sessions` is returned
    /// empty so idle watcher polls avoid deep-cloning every cached `AnalyzedSession`.
    /// The returned boolean is `true` when a cached listing contained a deleted file and should
    /// be invalidated.
    #[inline(never)]
    pub(crate) fn refresh_from_discovered(
        &mut self,
        discovered: &DiscoveredCorpus,
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> (CorpusRefreshResult, bool) {
        let walk_ms = discovered.walk_ms;
        let files = &discovered.files;
        let walk_skipped = discovered.skipped.clone();

        let total_files = files.len();
        let mut to_parse: Vec<ParseCandidate> = Vec::new();
        let mut files_cached = 0usize;
        let mut discovery_stale = false;
        let mut rejected_escaped = false;

        for (idx, file) in files.iter().enumerate() {
            let path = PathBuf::from(file);
            let expected_real = discovered.expected_real.get(idx);
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(err) => {
                    if discovered.used_cache && err.kind() == ErrorKind::NotFound {
                        discovery_stale = true;
                        continue;
                    }
                    to_parse.push(ParseCandidate {
                        path,
                        file_str: file.clone(),
                        file_len: 0,
                        mtime_ns: 0,
                        file_id: (0, 0),
                    });
                    continue;
                }
            };
            // Never pass a non-regular file (such as a FIFO) to blocking `File::open`.
            if !meta.is_file() {
                discovery_stale = true;
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }
            let file_len = meta.len();
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            let file_id = file_identity(&meta);

            // On non-Unix platforms without `(dev, ino)` identity, verify the cached canonical
            // target even when length and mtime match so a redirected link cannot escape or alias.
            if cfg!(not(unix))
                && discovered.used_cache
                && expected_real.is_some_and(|exp| !matches_expected_canonical(&path, exp))
            {
                discovery_stale = true;
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }

            if let Some(hit) = self.entries.get(&path)
                && hit.file_len == file_len
                && hit.mtime_ns == mtime_ns
                && hit.file_id == file_id
                && can_reuse_entry_for_window(hit, window)
            {
                files_cached += 1;
            } else {
                if discovered.used_cache
                    && expected_real.is_some_and(|exp| !matches_expected_canonical(&path, exp))
                {
                    discovery_stale = true;
                    rejected_escaped |= self.entries.remove(&path).is_some();
                    continue;
                }
                to_parse.push(ParseCandidate {
                    path,
                    file_str: file.clone(),
                    file_len,
                    mtime_ns,
                    file_id,
                });
            }
        }

        let prev_len = self.entries.len();
        self.entries.retain(|k, _| {
            k.to_str()
                .is_some_and(|s| files.binary_search_by(|f| f.as_str().cmp(s)).is_ok())
        });
        let evicted = rejected_escaped || self.entries.len() != prev_len;
        let files_parsed = to_parse.len();
        let (mut large, small): (Vec<_>, Vec<_>) =
            to_parse.into_iter().partition(|c| c.file_len >= 262_144);
        large.extend(small);
        let to_parse = large;

        let parse_start = Instant::now();
        let mut bytes_parsed = 0u64;
        let mut scanned_files = files_cached;
        let mut any_cached_update = false;
        let mut fresh_skipped: Vec<SkippedTranscriptFile> = Vec::new();

        if let Some(cb) = progress_cb {
            cb(ScanProgress {
                phase: if files_parsed > 0 {
                    "scanning".to_owned()
                } else {
                    "ready".to_owned()
                },
                scanned_files,
                total_files,
                files_cached,
                files_parsed: 0,
                bytes_parsed: 0,
                done: files_parsed == 0,
            });
        }

        let workers =
            std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, MAX_PARSE_WORKERS));
        let mut parsed_so_far = 0usize;

        for chunk in to_parse.chunks(PARSE_BATCH_SIZE) {
            let chunk_bytes: u64 = chunk.iter().map(|c| c.file_len).sum();
            let next_idx = AtomicUsize::new(0);
            let results = Mutex::new(Vec::with_capacity(chunk.len()));
            let worker_count = workers.min(chunk.len());

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| {
                        loop {
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some(cand) = chunk.get(i) else {
                                break;
                            };
                            let read_ns = now_ns();
                            let (analyzed, min_step_ts_ms, clock_dependent) =
                                load_single_analyzed_file_with_min_step_ts(
                                    &cand.file_str,
                                    window.since_ms,
                                    window.until_ms,
                                );
                            let slot_val = match analyzed {
                                AnalyzedFileOutcome::Skipped(sk) => {
                                    ParseSlot::Skipped(cand.path.clone(), sk)
                                }
                                other => {
                                    let outcome = match other {
                                        AnalyzedFileOutcome::Session(s) => {
                                            CachedOutcome::Session(Arc::from(s))
                                        }
                                        AnalyzedFileOutcome::Empty
                                        | AnalyzedFileOutcome::Skipped(_) => CachedOutcome::Empty,
                                    };
                                    ParseSlot::Cached(
                                        cand.path.clone(),
                                        CachedTranscriptEntry {
                                            file_len: cand.file_len,
                                            mtime_ns: cand.mtime_ns,
                                            file_id: cand.file_id,
                                            settled: read_ns
                                                .checked_sub(cand.mtime_ns)
                                                .is_some_and(|age| age >= RACY_WINDOW.as_nanos()),
                                            since_ms: window.since_ms,
                                            until_ms: window.until_ms,
                                            min_step_ts_ms,
                                            clock_dependent,
                                            outcome,
                                        },
                                    )
                                }
                            };
                            if let Ok(mut guard) = results.lock() {
                                guard.push(slot_val);
                            }
                        }
                    });
                }
            });

            if let Ok(slots) = results.into_inner() {
                for slot in slots {
                    match slot {
                        ParseSlot::Cached(path, entry) => {
                            let same = self
                                .entries
                                .get(&path)
                                .is_some_and(|old| old.outcome == entry.outcome);
                            any_cached_update |= !same;
                            self.entries.insert(path, entry);
                        }
                        ParseSlot::Skipped(path, sk) => {
                            if self.entries.remove(&path).is_some() {
                                any_cached_update = true;
                            }
                            fresh_skipped.push(sk);
                        }
                    }
                }
            }
            parsed_so_far += chunk.len();
            scanned_files += chunk.len();
            bytes_parsed = bytes_parsed.saturating_add(chunk_bytes);

            if let Some(cb) = progress_cb {
                cb(ScanProgress {
                    phase: if scanned_files >= total_files {
                        "ready".to_owned()
                    } else {
                        "scanning".to_owned()
                    },
                    scanned_files,
                    total_files,
                    files_cached,
                    files_parsed: parsed_so_far,
                    bytes_parsed,
                    done: scanned_files >= total_files,
                });
            }
        }

        let parse_ms = duration_ms(parse_start);
        let mut skipped_files = walk_skipped;
        skipped_files.extend(fresh_skipped);
        skipped_files.sort_unstable_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.reason.cmp(&b.reason))
        });
        let changed = evicted || any_cached_update || skipped_files != self.last_skipped;
        self.last_skipped.clone_from(&skipped_files);

        let mut sessions = Vec::new();
        if changed || build_sessions_if_unchanged {
            for file in files {
                if let Some(entry) = self.entries.get(std::path::Path::new(file))
                    && let CachedOutcome::Session(s) = &entry.outcome
                {
                    sessions.push(Arc::clone(s));
                }
            }
        }

        let progress = ScanProgress {
            phase: "ready".to_owned(),
            scanned_files: total_files,
            total_files,
            files_cached,
            files_parsed,
            bytes_parsed,
            done: true,
        };
        (
            CorpusRefreshResult {
                sessions,
                skipped_files,
                progress,
                walk_ms,
                parse_ms,
                changed,
            },
            discovery_stale,
        )
    }
}

pub(crate) fn system_now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests;
