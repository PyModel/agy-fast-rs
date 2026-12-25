//! Incremental mtime/size transcript corpus cache for fast warm dashboard refreshes.

#![forbid(unsafe_code)]

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, IncrementalFileState, IncrementalLoadOptions,
    IncrementalTranscriptCache, RACY_WINDOW, SkippedTranscriptFile, TickFileKey, TickParsedCache,
    collect_transcript_files_with_real_paths, file_identity, is_brain_child_dir_skipped,
    load_or_update_transcript_file,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    file_len: u64,
    mtime_ns: u128,
    file_id: (u64, u64),
}

#[derive(Debug, Clone, PartialEq)]
enum CachedOutcome {
    Session(Box<AnalyzedSession>),
    Empty,
}

/// Shared incremental and per-tick caches borrowed across cached dashboard windows during a refresh.
pub(crate) struct SharedRefreshCaches<'a> {
    pub(crate) incremental: &'a mut IncrementalTranscriptCache,
    pub(crate) tick: Option<&'a mut TickParsedCache>,
}

struct ParseJob {
    cand: ParseCandidate,
    existing: Option<Arc<IncrementalFileState>>,
    track_for_incremental: bool,
}

struct ParseWorkerResult {
    cand: ParseCandidate,
    read_ns: u128,
    settled: bool,
    track_for_incremental: bool,
    used_incremental: bool,
    bytes_read: u64,
    state: Option<Arc<IncrementalFileState>>,
    outcome: AnalyzedFileOutcome,
}

struct ParseCandidate {
    path: PathBuf,
    file_str: String,
    stamp: FileStamp,
}

#[derive(Debug, Clone)]
struct CachedTranscriptEntry {
    stamp: FileStamp,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    /// True only when the file was read at least `RACY_WINDOW` after its mtime.
    settled: bool,
    outcome: CachedOutcome,
}

struct OutcomeRecordMeta {
    path: PathBuf,
    stamp: FileStamp,
    read_ns: u128,
    read_settled: bool,
}

fn record_analyzed_outcome(
    entries: &mut HashMap<PathBuf, CachedTranscriptEntry>,
    fresh_skipped: &mut Vec<SkippedTranscriptFile>,
    any_cached_update: &mut bool,
    meta: OutcomeRecordMeta,
    window: DashboardTimeWindow,
    outcome: AnalyzedFileOutcome,
) {
    let cached_outcome = match outcome {
        AnalyzedFileOutcome::Skipped(sk) => {
            if entries.remove(&meta.path).is_some() {
                *any_cached_update = true;
            }
            fresh_skipped.push(sk);
            return;
        }
        AnalyzedFileOutcome::Session(s) => CachedOutcome::Session(s),
        AnalyzedFileOutcome::Empty => CachedOutcome::Empty,
    };
    let entry = CachedTranscriptEntry {
        stamp: meta.stamp,
        since_ms: window.since_ms,
        until_ms: window.until_ms,
        settled: meta.read_settled
            && meta.stamp.mtime_ns > 0
            && meta
                .read_ns
                .checked_sub(meta.stamp.mtime_ns)
                .is_some_and(|age| age >= RACY_WINDOW.as_nanos()),
        outcome: cached_outcome,
    };
    let same = entries
        .get(&meta.path)
        .is_some_and(|old| old.outcome == entry.outcome);
    *any_cached_update |= !same;
    entries.insert(meta.path, entry);
}

fn matches_expected_canonical(path: &Path, expected_real: &Path) -> bool {
    fs::canonicalize(path).is_ok_and(|canon| canon == expected_real)
}

/// Result returned from an incremental corpus scan/refresh pass.
#[derive(Debug, Clone)]
pub struct CorpusRefreshResult {
    pub sessions: Vec<AnalyzedSession>,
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
    incremental: IncrementalTranscriptCache,
}

impl TranscriptCorpusCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn incremental_stats(&self) -> crate::phase2::benchmark::IncrementalParseStats {
        self.incremental.stats()
    }

    #[inline(never)]
    pub fn refresh_corpus(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
    ) -> CorpusRefreshResult {
        self.refresh_corpus_with_clock(roots, window, progress_cb, &system_now_ns, None)
    }

    #[inline(never)]
    pub(crate) fn refresh_corpus_shared(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        external_incremental: Option<&mut IncrementalTranscriptCache>,
    ) -> CorpusRefreshResult {
        self.refresh_corpus_with_clock(
            roots,
            window,
            progress_cb,
            &system_now_ns,
            external_incremental,
        )
    }

    /// `now_ns` reads the wall clock (nanoseconds since the Unix epoch) just
    /// before each file is parsed; tests pass a fixed clock.
    fn refresh_corpus_with_clock(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        now_ns: &(dyn Fn() -> u128 + Sync),
        mut external_incremental: Option<&mut IncrementalTranscriptCache>,
    ) -> CorpusRefreshResult {
        let discovered = self.discovery.discover(roots, now_ns());
        let shared = external_incremental
            .as_deref_mut()
            .map(|incremental| SharedRefreshCaches {
                incremental,
                tick: None,
            });
        let (result, discovery_stale) = self.refresh_from_discovered_shared(
            &discovered,
            window,
            progress_cb,
            true,
            now_ns,
            shared,
        );
        if discovery_stale {
            self.discovery.invalidate();
            let fresh = self.discovery.discover(roots, now_ns());
            let shared_retry = external_incremental.map(|incremental| SharedRefreshCaches {
                incremental,
                tick: None,
            });
            let (mut retry, _) = self.refresh_from_discovered_shared(
                &fresh,
                window,
                progress_cb,
                true,
                now_ns,
                shared_retry,
            );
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
    #[cfg(test)]
    #[inline(never)]
    pub(crate) fn refresh_from_discovered(
        &mut self,
        discovered: &DiscoveredCorpus,
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> (CorpusRefreshResult, bool) {
        self.refresh_from_discovered_shared(
            discovered,
            window,
            progress_cb,
            build_sessions_if_unchanged,
            now_ns,
            None,
        )
    }

    /// Refresh this window from a pre-discovered file listing, optionally sharing incremental
    /// append-only parse state and an ephemeral per-tick parsed snapshot cache across windows.
    #[inline(never)]
    pub(crate) fn refresh_from_discovered_shared(
        &mut self,
        discovered: &DiscoveredCorpus,
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
        shared: Option<SharedRefreshCaches<'_>>,
    ) -> (CorpusRefreshResult, bool) {
        let walk_ms = discovered.walk_ms;
        let files = &discovered.files;
        let walk_skipped = discovered.skipped.clone();
        let (inc, mut tick_cache) = match shared {
            Some(s) => (s.incremental, s.tick),
            None => (&mut self.incremental, None),
        };

        let total_files = files.len();
        let mut to_parse: Vec<ParseCandidate> = Vec::new();
        let mut files_cached = 0usize;
        let mut shared_parsed_count = 0usize;
        let mut discovery_stale = false;
        let mut rejected_escaped = false;
        let mut any_cached_update = false;
        let mut fresh_skipped: Vec<SkippedTranscriptFile> = Vec::new();

        for (idx, file) in files.iter().enumerate() {
            let path = PathBuf::from(file);
            let expected_real = discovered.expected_real.get(idx);
            let meta = match fs::metadata(&path) {
                Ok(m) => m,
                Err(err) => {
                    inc.remove(&path);
                    if discovered.used_cache && err.kind() == ErrorKind::NotFound {
                        discovery_stale = true;
                        continue;
                    }
                    to_parse.push(ParseCandidate {
                        path,
                        file_str: file.clone(),
                        stamp: FileStamp {
                            file_len: 0,
                            mtime_ns: 0,
                            file_id: (0, 0),
                        },
                    });
                    continue;
                }
            };
            // Never pass a non-regular file (such as a FIFO) to blocking `File::open`.
            if !meta.is_file() {
                discovery_stale = true;
                inc.remove(&path);
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }
            let stamp = FileStamp {
                file_len: meta.len(),
                mtime_ns: meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map_or(0, |d| d.as_nanos()),
                file_id: file_identity(&meta),
            };

            // On non-Unix platforms without `(dev, ino)` identity, verify the cached canonical
            // target even when length and mtime match so a redirected link cannot escape or alias.
            if cfg!(not(unix))
                && discovered.used_cache
                && expected_real.is_some_and(|exp| !matches_expected_canonical(&path, exp))
            {
                discovery_stale = true;
                inc.remove(&path);
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }

            if let Some(hit) = self.entries.get(&path)
                && hit.settled
                && hit.stamp == stamp
                && hit.since_ms == window.since_ms
                && hit.until_ms == window.until_ms
            {
                files_cached += 1;
            } else {
                if discovered.used_cache
                    && expected_real.is_some_and(|exp| !matches_expected_canonical(&path, exp))
                {
                    discovery_stale = true;
                    inc.remove(&path);
                    rejected_escaped |= self.entries.remove(&path).is_some();
                    continue;
                }
                if let Some(tc) = tick_cache.as_deref_mut()
                    && let Some(shared_hit) = tc.lookup(
                        &TickFileKey {
                            path: path.clone(),
                            file_len: stamp.file_len,
                            mtime_ns: stamp.mtime_ns,
                            file_id: stamp.file_id,
                        },
                        file,
                        window.since_ms,
                        window.until_ms,
                    )
                {
                    inc.record_tick_shared_hit();
                    shared_parsed_count += 1;
                    record_analyzed_outcome(
                        &mut self.entries,
                        &mut fresh_skipped,
                        &mut any_cached_update,
                        OutcomeRecordMeta {
                            path,
                            stamp,
                            read_ns: shared_hit.read_ns,
                            read_settled: shared_hit.settled,
                        },
                        window,
                        shared_hit.outcome,
                    );
                    continue;
                }
                to_parse.push(ParseCandidate {
                    path,
                    file_str: file.clone(),
                    stamp,
                });
            }
        }

        let prev_len = self.entries.len();
        self.entries.retain(|k, _| {
            let present = k
                .to_str()
                .is_some_and(|s| files.binary_search_by(|f| f.as_str().cmp(s)).is_ok());
            if !present {
                inc.remove(k);
            }
            present
        });
        let evicted = rejected_escaped || self.entries.len() != prev_len;
        let files_parsed = to_parse.len() + shared_parsed_count;
        let (mut large, small): (Vec<_>, Vec<_>) = to_parse
            .into_iter()
            .partition(|c| c.stamp.file_len >= 262_144);
        large.extend(small);
        let to_parse = large;

        let parse_start = Instant::now();
        let mut bytes_parsed = 0u64;
        let mut scanned_files = files_cached + shared_parsed_count;

        if let Some(cb) = progress_cb {
            cb(ScanProgress {
                phase: if to_parse.is_empty() {
                    "ready".to_owned()
                } else {
                    "scanning".to_owned()
                },
                scanned_files,
                total_files,
                files_cached,
                files_parsed: shared_parsed_count,
                bytes_parsed: 0,
                done: to_parse.is_empty(),
            });
        }

        let workers =
            std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, MAX_PARSE_WORKERS));
        let mut parsed_so_far = shared_parsed_count;
        let mut remaining_parse = to_parse.into_iter();

        loop {
            let clock_now = now_ns();
            let chunk: Vec<ParseJob> = remaining_parse
                .by_ref()
                .take(PARSE_BATCH_SIZE)
                .map(|cand| {
                    let existing = inc.take(&cand.path);
                    let track_for_incremental = existing.is_some()
                        || inc.should_track(&cand.path, cand.stamp.mtime_ns, clock_now);
                    ParseJob {
                        cand,
                        existing,
                        track_for_incremental,
                    }
                })
                .collect();
            if chunk.is_empty() {
                break;
            }
            let chunk_len = chunk.len();
            let mut chunk_slots: Vec<Mutex<Option<ParseJob>>> =
                chunk.into_iter().map(|job| Mutex::new(Some(job))).collect();
            let next_idx = AtomicUsize::new(0);
            let worker_count = workers.min(chunk_len);
            let tick_budget_open =
                AtomicBool::new(tick_cache.as_ref().is_some_and(|tc| tc.has_state_budget()));
            let (tx, rx) = mpsc::sync_channel::<ParseWorkerResult>(worker_count);
            let mut chunk_bytes = 0u64;

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    let tx = tx.clone();
                    let chunk_slots_ref = &chunk_slots;
                    let next_idx_ref = &next_idx;
                    let tick_budget_ref = &tick_budget_open;
                    scope.spawn(move || {
                        loop {
                            let i = next_idx_ref.fetch_add(1, Ordering::Relaxed);
                            let Some(job_slot) = chunk_slots_ref.get(i) else {
                                break;
                            };
                            let Some(job) = job_slot.lock().ok().and_then(|mut g| g.take()) else {
                                continue;
                            };
                            let read_ns = now_ns();
                            let keep_state = job.track_for_incremental
                                || tick_budget_ref.load(Ordering::Relaxed);
                            let out = load_or_update_transcript_file(
                                &job.cand.file_str,
                                job.existing,
                                IncrementalLoadOptions {
                                    since_ms: window.since_ms,
                                    until_ms: window.until_ms,
                                    track_for_incremental: job.track_for_incremental,
                                    keep_state_if_parsed: keep_state,
                                    read_ns: Some(read_ns),
                                },
                            );
                            let worker_res = ParseWorkerResult {
                                cand: job.cand,
                                read_ns,
                                settled: out.settled,
                                track_for_incremental: job.track_for_incremental,
                                used_incremental: out.used_incremental,
                                bytes_read: out.bytes_read,
                                state: out.state,
                                outcome: out.outcome,
                            };
                            if tx.send(worker_res).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(tx);

                // Drain worker results as they finish so incremental (16 MiB) and tick-cache
                // (32 MiB) budgets apply live instead of buffering up to 256 states per chunk.
                for res in rx {
                    chunk_bytes = chunk_bytes.saturating_add(res.bytes_read);
                    inc.record_load(res.used_incremental, res.bytes_read);
                    if let Some(tc) = tick_cache.as_deref_mut() {
                        if let Some(ref st) = res.state {
                            tc.insert(
                                TickFileKey {
                                    path: res.cand.path.clone(),
                                    file_len: res.cand.stamp.file_len,
                                    mtime_ns: res.cand.stamp.mtime_ns,
                                    file_id: res.cand.stamp.file_id,
                                },
                                res.read_ns,
                                res.settled,
                                window.since_ms,
                                window.until_ms,
                                Arc::clone(st),
                                &res.outcome,
                            );
                        }
                        if !tc.has_state_budget() {
                            tick_budget_open.store(false, Ordering::Relaxed);
                        }
                    }
                    if res.track_for_incremental
                        && let Some(st) = res.state
                    {
                        inc.put(res.cand.path.clone(), st);
                    }
                    record_analyzed_outcome(
                        &mut self.entries,
                        &mut fresh_skipped,
                        &mut any_cached_update,
                        OutcomeRecordMeta {
                            path: res.cand.path,
                            stamp: res.cand.stamp,
                            read_ns: res.read_ns,
                            read_settled: res.settled,
                        },
                        window,
                        res.outcome,
                    );
                }
            });
            chunk_slots.clear();

            parsed_so_far += chunk_len;
            scanned_files += chunk_len;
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
        inc.evict_idle();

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
                    sessions.push((**s).clone());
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
