//! Unified span-aware transcript corpus cache for fast multi-window dashboard refreshes.
//!
//! Stores each transcript file once keyed by path + `(len, mtime_ns, dev/ino)` and records its
//! whole-file fixed timestamp span `[min_ts, max_ts]` plus bounded straddling slices. Any query
//! window covering or disjoint from a settled file's span reuses its `Arc<AnalyzedSession>` or
//! `Empty` outcome directly across `1d`, `7d`, `30d`, `all`, custom ranges, and minute rollovers.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedFileWithSpan, AnalyzedSession, SkippedTranscriptFile,
    load_single_analyzed_file_with_span,
};

use super::DashboardTimeWindow;
use super::ledger_types::ScanProgress;

mod discovery;
pub(crate) use discovery::{CorpusDiscoveryCache, DiscoveredCorpus};

const PARSE_BATCH_SIZE: usize = 256;
/// Cap cold-scan parse workers so multi-dozen-MB transcripts do not fragment heap arenas.
const MAX_PARSE_WORKERS: usize = 6;
/// Bounded per-file cache of window-specific slices for straddling or undated-step transcripts.
const MAX_ENTRY_SLICES: usize = 4;

/// A file read less than this long after its mtime may have been read while a
/// writer was still filling it, yet carry the length and mtime of the finished
/// write (observed on Windows). Such a read is cached but parsed again on the
/// next refresh, until a read happens this long after the mtime. An mtime later
/// than the read is never trusted. 2 s also covers the coarsest common mtime
/// granularity (FAT).
pub(super) const RACY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
enum CachedOutcome {
    Session(Arc<AnalyzedSession>),
    Empty,
}

#[derive(Debug, Clone)]
struct WindowSliceEntry {
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    /// Minimum fixed timestamp across kept steps when bounded and all kept steps are fixed-dated.
    kept_min_ts_ms: Option<i64>,
    outcome: CachedOutcome,
}

#[derive(Debug, Clone)]
struct ParsedRecord {
    outcome: CachedOutcome,
    file_span_ms: Option<(i64, i64)>,
    kept_min_ts_ms: Option<i64>,
    covers_whole_file: bool,
    fast_skipped_before_since: bool,
    clock_dependent: bool,
    settled: bool,
}

#[derive(Debug, Clone)]
struct CachedTranscriptEntry {
    file_len: u64,
    mtime_ns: u128,
    file_id: (u64, u64),
    /// True only when the file was read at least `RACY_WINDOW` after its mtime.
    settled: bool,
    /// Epoch of the latest parse that populated this entry, allowing multiple windows in one
    /// watcher tick to share a single parse of an actively written (`!settled`) file.
    last_parsed_epoch: u64,
    /// True when any step carried a clock-dependent relative timestamp (`"now"`, `"today"`, `"1d"`).
    clock_dependent: bool,
    /// True when a full-file read proved zero `PLANNER_RESPONSE` steps exist for any window.
    always_empty: bool,
    /// Earliest `since_ms` for which a bounded scan or `may_reach_window` proved this file yields
    /// `Empty` for any window with `req_since >= fast_empty_since_ms`.
    fast_empty_since_ms: Option<i64>,
    /// Whole-file `[min_ts, max_ts]` across all valid steps when every step has a fixed timestamp.
    file_span_ms: Option<(i64, i64)>,
    /// Whole-file outcome (zero valid steps dropped). Reusable for any window covering
    /// `file_span_ms`, or for unbounded `(None, None)` when `file_span_ms` is `None`.
    full_outcome: Option<CachedOutcome>,
    /// Window-specific slices for straddling or undated-step transcripts (empty for >99% of files).
    slices: Vec<WindowSliceEntry>,
}

impl CachedTranscriptEntry {
    fn new(file_len: u64, mtime_ns: u128, file_id: (u64, u64)) -> Self {
        Self {
            file_len,
            mtime_ns,
            file_id,
            settled: false,
            last_parsed_epoch: 0,
            clock_dependent: false,
            always_empty: false,
            fast_empty_since_ms: None,
            file_span_ms: None,
            full_outcome: None,
            slices: Vec::new(),
        }
    }

    fn matches_meta(&self, file_len: u64, mtime_ns: u128, file_id: (u64, u64)) -> bool {
        self.file_len == file_len && self.mtime_ns == mtime_ns && self.file_id == file_id
    }

    fn can_trust(&self, reuse_epoch: Option<u64>) -> bool {
        self.settled || reuse_epoch.is_some_and(|epoch| epoch == self.last_parsed_epoch)
    }

    fn resolve_for_window(
        &self,
        window: DashboardTimeWindow,
        reuse_epoch: Option<u64>,
    ) -> Option<CachedOutcome> {
        if !self.can_trust(reuse_epoch) {
            return None;
        }
        self.resolve_for_window_unchecked(window)
    }

    /// Resolve the cached outcome for `window` ignoring `settled` (used both after `can_trust`
    /// and to check whether re-parsing an unsettled file actually changed its outcome).
    fn resolve_for_window_unchecked(&self, window: DashboardTimeWindow) -> Option<CachedOutcome> {
        if self.clock_dependent {
            return None;
        }
        if self.always_empty {
            return Some(CachedOutcome::Empty);
        }
        if let Some(empty_since) = self.fast_empty_since_ms
            && window.since_ms.is_some_and(|s| s >= empty_since)
        {
            return Some(CachedOutcome::Empty);
        }
        if let Some((min_ts, max_ts)) = self.file_span_ms {
            if window.since_ms.is_some_and(|s| s > max_ts)
                || window.until_ms.is_some_and(|u| u < min_ts)
            {
                return Some(CachedOutcome::Empty);
            }
            if window.since_ms.is_none_or(|s| s <= min_ts)
                && window.until_ms.is_none_or(|u| max_ts <= u)
                && let Some(full) = &self.full_outcome
            {
                return Some(full.clone());
            }
        } else if window.since_ms.is_none()
            && window.until_ms.is_none()
            && let Some(full) = &self.full_outcome
        {
            return Some(full.clone());
        }

        for slice in &self.slices {
            if slice.since_ms == window.since_ms && slice.until_ms == window.until_ms {
                return Some(slice.outcome.clone());
            }
        }
        for slice in &self.slices {
            if slice.until_ms != window.until_ms {
                continue;
            }
            if let (Some(old_since), Some(new_since)) = (slice.since_ms, window.since_ms)
                && new_since >= old_since
            {
                match &slice.outcome {
                    CachedOutcome::Empty => return Some(CachedOutcome::Empty),
                    CachedOutcome::Session(_)
                        if slice.kept_min_ts_ms.is_some_and(|m| m >= new_since) =>
                    {
                        return Some(slice.outcome.clone());
                    }
                    CachedOutcome::Session(_) => {}
                }
            }
        }
        None
    }

    fn record_parse(&mut self, window: DashboardTimeWindow, parsed: ParsedRecord, epoch: u64) {
        if parsed.settled && !self.settled {
            // A settled read supersedes any state learned from an earlier unsettled read.
            self.always_empty = false;
            self.fast_empty_since_ms = None;
            self.file_span_ms = None;
            self.full_outcome = None;
            self.slices.clear();
        }
        self.settled = parsed.settled;
        self.last_parsed_epoch = epoch;
        if parsed.clock_dependent {
            self.clock_dependent = true;
            self.always_empty = false;
            self.fast_empty_since_ms = None;
            self.file_span_ms = None;
            self.full_outcome = None;
            self.slices.clear();
            return;
        }
        self.clock_dependent = false;

        if parsed.covers_whole_file {
            if matches!(parsed.outcome, CachedOutcome::Empty) {
                self.always_empty = true;
                self.fast_empty_since_ms = None;
                self.file_span_ms = parsed.file_span_ms.or(self.file_span_ms);
                self.full_outcome = None;
                self.slices.clear();
                return;
            }
            self.file_span_ms = parsed.file_span_ms.or(self.file_span_ms);
            self.full_outcome = Some(parsed.outcome);
            // Drop any previously cached slices that are now redundant under `file_span_ms`.
            if let Some((min_ts, max_ts)) = self.file_span_ms {
                self.slices.retain(|s| {
                    let disjoint = s.since_ms.is_some_and(|lo| lo > max_ts)
                        || s.until_ms.is_some_and(|hi| hi < min_ts);
                    let covering = s.since_ms.is_none_or(|lo| lo <= min_ts)
                        && s.until_ms.is_none_or(|hi| max_ts <= hi);
                    !disjoint && !covering
                });
            }
            return;
        }

        if parsed.fast_skipped_before_since {
            if let Some(since) = window.since_ms {
                self.fast_empty_since_ms =
                    Some(self.fast_empty_since_ms.map_or(since, |cur| cur.min(since)));
            }
            return;
        }

        self.file_span_ms = parsed.file_span_ms.or(self.file_span_ms);
        if matches!(parsed.outcome, CachedOutcome::Empty)
            && window.until_ms.is_none()
            && let Some(since) = window.since_ms
        {
            self.fast_empty_since_ms =
                Some(self.fast_empty_since_ms.map_or(since, |cur| cur.min(since)));
        }
        if self.resolve_for_window_unchecked(window).as_ref() != Some(&parsed.outcome) {
            self.upsert_slice(WindowSliceEntry {
                since_ms: window.since_ms,
                until_ms: window.until_ms,
                kept_min_ts_ms: parsed.kept_min_ts_ms,
                outcome: parsed.outcome,
            });
        }
    }

    fn upsert_slice(&mut self, slice: WindowSliceEntry) {
        if let Some(existing) = self
            .slices
            .iter_mut()
            .find(|s| s.since_ms == slice.since_ms && s.until_ms == slice.until_ms)
        {
            *existing = slice;
            return;
        }
        if self.slices.len() >= MAX_ENTRY_SLICES {
            self.slices.remove(0);
        }
        self.slices.push(slice);
    }
}

enum ParseSlot {
    Cached {
        idx: usize,
        path: PathBuf,
        file_len: u64,
        mtime_ns: u128,
        file_id: (u64, u64),
        parsed: ParsedRecord,
    },
    Skipped {
        path: PathBuf,
        skipped: SkippedTranscriptFile,
    },
}

struct ParseCandidate {
    idx: usize,
    path: PathBuf,
    file_str: String,
    file_len: u64,
    mtime_ns: u128,
    file_id: (u64, u64),
}

enum ProbedFile {
    Ready {
        path: PathBuf,
        file_str: String,
        file_len: u64,
        mtime_ns: u128,
        file_id: (u64, u64),
    },
    Unreadable {
        path: PathBuf,
        file_str: String,
    },
}

struct ProbedCorpus {
    files: Vec<ProbedFile>,
    total_files: usize,
    walk_skipped: Vec<SkippedTranscriptFile>,
    walk_ms: f64,
    discovery_stale: bool,
    evicted: bool,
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

/// Stateful mtime + size + span cache avoiding re-parsing unchanged Antigravity transcripts
/// across all active dashboard windows.
///
/// Files read less than `RACY_WINDOW` after their mtime are parsed again on the next refresh
/// (while sharing one parse across sibling windows within the same watcher batch).
/// Transient read failures (`Skipped`) are never cached so subsequent refreshes retry them.
#[derive(Debug, Default)]
pub struct TranscriptCorpusCache {
    entries: HashMap<PathBuf, CachedTranscriptEntry>,
    last_skipped: Vec<SkippedTranscriptFile>,
    last_walk_skipped: Vec<SkippedTranscriptFile>,
    had_parse_skipped: bool,
    discovery: CorpusDiscoveryCache,
    refresh_epoch: u64,
    corpus_generation: u64,
}

impl TranscriptCorpusCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.corpus_generation
    }

    fn next_refresh_epoch(&mut self) -> u64 {
        self.refresh_epoch = self.refresh_epoch.wrapping_add(1).max(1);
        self.refresh_epoch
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

    /// Refresh a batch of active dashboard windows in one shared pass:
    /// - ONE directory discovery (with automatic `discovery_stale` invalidation and retry)
    /// - ONE `fs::metadata` stat pass across all discovered files
    /// - ONE parse per modified or unsettled file, shared across all windows via a batch epoch
    ///
    /// Returns a `Vec<Option<(CorpusRefreshResult, u64)>>` parallel to `windows`, pairing each
    /// materialized window with `self.corpus_generation` captured right after that window ran
    /// (so an earlier window is never stamped with a later sibling's generation bump). Entries are
    /// `None` when no file metadata/state changed and the window already matches `self.generation()`.
    #[inline(never)]
    pub(crate) fn refresh_windows_batch(
        &mut self,
        roots: &[PathBuf],
        windows: &[(DashboardTimeWindow, u64)],
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> Vec<Option<(CorpusRefreshResult, u64)>> {
        if windows.is_empty() {
            return Vec::new();
        }
        let discovered = self.discovery.discover(roots, now_ns());
        let mut probed = self.probe_discovered(&discovered);
        if probed.discovery_stale {
            self.discovery.invalidate();
            let fresh = self.discovery.discover(roots, now_ns());
            let mut retry = self.probe_discovered(&fresh);
            retry.evicted |= probed.evicted;
            probed = retry;
        }

        let any_file_dirty = probed.evicted
            || self.had_parse_skipped
            || probed.walk_skipped != self.last_walk_skipped
            || probed.files.iter().any(|pf| match pf {
                ProbedFile::Unreadable { .. } => true,
                ProbedFile::Ready {
                    path,
                    file_len,
                    mtime_ns,
                    file_id,
                    ..
                } => !self.entries.get(path).is_some_and(|entry| {
                    entry.matches_meta(*file_len, *mtime_ns, *file_id)
                        && entry.settled
                        && !entry.clock_dependent
                }),
            });

        if !any_file_dirty
            && windows
                .iter()
                .all(|(_, win_gen)| *win_gen == self.corpus_generation)
        {
            return vec![None; windows.len()];
        }

        self.last_walk_skipped.clone_from(&probed.walk_skipped);
        let epoch = self.next_refresh_epoch();
        let mut any_parse_skipped = false;
        let mut materialized_any = false;
        let mut out = Vec::with_capacity(windows.len());
        for &(window, win_gen) in windows {
            if !any_file_dirty && win_gen == self.corpus_generation {
                out.push(None);
                continue;
            }
            let result = self.materialize_window(&probed, window, Some(epoch), None, true, now_ns);
            materialized_any = true;
            any_parse_skipped |= result.skipped_files.len() > probed.walk_skipped.len();
            out.push(Some((result, self.corpus_generation)));
        }
        if materialized_any {
            self.had_parse_skipped = any_parse_skipped;
        }
        out
    }

    /// Refresh one window from a pre-discovered file listing.
    ///
    /// When `build_sessions_if_unchanged` is `false` and nothing changed, `sessions` is returned
    /// empty so idle callers avoid cloning `Arc<AnalyzedSession>` vectors.
    /// The returned boolean is `true` when a cached listing contained a deleted or redirected file
    /// and should be invalidated.
    #[inline(never)]
    pub(crate) fn refresh_from_discovered(
        &mut self,
        discovered: &DiscoveredCorpus,
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> (CorpusRefreshResult, bool) {
        let probed = self.probe_discovered(discovered);
        let discovery_stale = probed.discovery_stale;
        self.last_walk_skipped.clone_from(&probed.walk_skipped);
        let result = self.materialize_window(
            &probed,
            window,
            None,
            progress_cb,
            build_sessions_if_unchanged,
            now_ns,
        );
        self.had_parse_skipped |= result.skipped_files.len() > probed.walk_skipped.len();
        (result, discovery_stale)
    }

    fn probe_discovered(&mut self, discovered: &DiscoveredCorpus) -> ProbedCorpus {
        let files = &discovered.files;
        let mut probed_files = Vec::with_capacity(files.len());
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
                    probed_files.push(ProbedFile::Unreadable {
                        path,
                        file_str: file.clone(),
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

            let meta_matches_cached = self
                .entries
                .get(&path)
                .is_some_and(|hit| hit.matches_meta(file_len, mtime_ns, file_id));

            // On non-Unix platforms without `(dev, ino)` identity, verify the cached canonical
            // target even when length and mtime match so a redirected link cannot escape or alias.
            // On Unix, verify whenever metadata/inode changed or the path is not yet cached.
            if discovered.used_cache
                && (cfg!(not(unix)) || !meta_matches_cached)
                && expected_real.is_some_and(|exp| !matches_expected_canonical(&path, exp))
            {
                discovery_stale = true;
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }

            probed_files.push(ProbedFile::Ready {
                path,
                file_str: file.clone(),
                file_len,
                mtime_ns,
                file_id,
            });
        }

        let prev_len = self.entries.len();
        self.entries.retain(|k, _| {
            k.to_str()
                .is_some_and(|s| files.binary_search_by(|f| f.as_str().cmp(s)).is_ok())
        });
        let evicted = rejected_escaped || self.entries.len() != prev_len;
        if evicted {
            self.corpus_generation = self.corpus_generation.saturating_add(1);
        }

        ProbedCorpus {
            files: probed_files,
            total_files: files.len(),
            walk_skipped: discovered.skipped.clone(),
            walk_ms: discovered.walk_ms,
            discovery_stale,
            evicted,
        }
    }

    #[inline(never)]
    fn materialize_window(
        &mut self,
        probed: &ProbedCorpus,
        window: DashboardTimeWindow,
        reuse_epoch: Option<u64>,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> CorpusRefreshResult {
        let total_files = probed.total_files;
        let mut resolved: Vec<Option<CachedOutcome>> = vec![None; probed.files.len()];
        let mut to_parse: Vec<ParseCandidate> = Vec::new();
        let mut files_cached = 0usize;

        for (idx, pf) in probed.files.iter().enumerate() {
            match pf {
                ProbedFile::Unreadable { path, file_str } => {
                    to_parse.push(ParseCandidate {
                        idx,
                        path: path.clone(),
                        file_str: file_str.clone(),
                        file_len: 0,
                        mtime_ns: 0,
                        file_id: (0, 0),
                    });
                }
                ProbedFile::Ready {
                    path,
                    file_str,
                    file_len,
                    mtime_ns,
                    file_id,
                } => {
                    if let Some(hit) = self.entries.get(path)
                        && hit.matches_meta(*file_len, *mtime_ns, *file_id)
                        && let Some(outcome) = hit.resolve_for_window(window, reuse_epoch)
                    {
                        files_cached += 1;
                        resolved[idx] = Some(outcome);
                    } else {
                        to_parse.push(ParseCandidate {
                            idx,
                            path: path.clone(),
                            file_str: file_str.clone(),
                            file_len: *file_len,
                            mtime_ns: *mtime_ns,
                            file_id: *file_id,
                        });
                    }
                }
            }
        }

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
        let write_epoch = reuse_epoch.unwrap_or(0);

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
                            let analyzed = load_single_analyzed_file_with_span(
                                &cand.file_str,
                                window.since_ms,
                                window.until_ms,
                            );
                            let slot_val = build_parse_slot(cand, analyzed, read_ns);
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
                        ParseSlot::Cached {
                            idx,
                            path,
                            file_len,
                            mtime_ns,
                            file_id,
                            parsed,
                        } => {
                            let prev_outcome = self
                                .entries
                                .get(&path)
                                .and_then(|old| old.resolve_for_window_unchecked(window));
                            let same = prev_outcome.as_ref() == Some(&parsed.outcome);
                            // Only preserve previously learned span/slices when physical metadata
                            // matches AND the previous read was trustworthy (settled or same batch
                            // epoch), so a torn read on an unsettled file is always discarded cleanly.
                            let can_merge = self.entries.get(&path).is_some_and(|old| {
                                old.matches_meta(file_len, mtime_ns, file_id)
                                    && old.can_trust(reuse_epoch)
                            });
                            any_cached_update |= !same;
                            // Bump corpus_generation whenever either this window's outcome changed
                            // OR the entry was replaced due to new file metadata / unsettled re-read,
                            // so sibling active windows re-check on the next watcher batch even if
                            // this window saw an identical outcome.
                            if !same || !can_merge {
                                self.corpus_generation = self.corpus_generation.saturating_add(1);
                            }
                            resolved[idx] = Some(parsed.outcome.clone());

                            if can_merge && let Some(existing) = self.entries.get_mut(&path) {
                                existing.record_parse(window, parsed, write_epoch);
                            } else {
                                let mut fresh =
                                    CachedTranscriptEntry::new(file_len, mtime_ns, file_id);
                                fresh.record_parse(window, parsed, write_epoch);
                                self.entries.insert(path, fresh);
                            }
                        }
                        ParseSlot::Skipped { path, skipped } => {
                            if self.entries.remove(&path).is_some() {
                                any_cached_update = true;
                                self.corpus_generation = self.corpus_generation.saturating_add(1);
                            }
                            fresh_skipped.push(skipped);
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
        let mut skipped_files = probed.walk_skipped.clone();
        skipped_files.extend(fresh_skipped);
        skipped_files.sort_unstable_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.reason.cmp(&b.reason))
        });
        let skipped_changed = skipped_files != self.last_skipped;
        if skipped_changed {
            self.last_skipped.clone_from(&skipped_files);
            self.corpus_generation = self.corpus_generation.saturating_add(1);
        }
        let changed = probed.evicted || any_cached_update || skipped_changed;

        let mut sessions = Vec::new();
        if changed || build_sessions_if_unchanged {
            for item in resolved {
                if let Some(CachedOutcome::Session(s)) = item {
                    sessions.push(s);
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
        CorpusRefreshResult {
            sessions,
            skipped_files,
            progress,
            walk_ms: probed.walk_ms,
            parse_ms,
            changed,
        }
    }
}

fn build_parse_slot(
    cand: &ParseCandidate,
    analyzed: AnalyzedFileWithSpan,
    read_ns: u128,
) -> ParseSlot {
    match analyzed.outcome {
        AnalyzedFileOutcome::Skipped(skipped) => ParseSlot::Skipped {
            path: cand.path.clone(),
            skipped,
        },
        other => {
            let outcome = match other {
                AnalyzedFileOutcome::Session(s) => CachedOutcome::Session(Arc::from(s)),
                AnalyzedFileOutcome::Empty | AnalyzedFileOutcome::Skipped(_) => {
                    CachedOutcome::Empty
                }
            };
            let settled = read_ns
                .checked_sub(cand.mtime_ns)
                .is_some_and(|age| age >= RACY_WINDOW.as_nanos());
            ParseSlot::Cached {
                idx: cand.idx,
                path: cand.path.clone(),
                file_len: cand.file_len,
                mtime_ns: cand.mtime_ns,
                file_id: cand.file_id,
                parsed: ParsedRecord {
                    outcome,
                    file_span_ms: analyzed.file_span_ms,
                    kept_min_ts_ms: analyzed.kept_min_ts_ms,
                    covers_whole_file: analyzed.covers_whole_file,
                    fast_skipped_before_since: analyzed.fast_skipped_before_since,
                    clock_dependent: analyzed.clock_dependent,
                    settled,
                },
            }
        }
    }
}

pub(crate) fn system_now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

pub(super) fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests;
