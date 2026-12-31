//! Unified span-aware transcript corpus cache for fast multi-window dashboard refreshes.
//!
//! Stores each transcript file once keyed by path + `(len, mtime_ns, dev/ino)` and records its
//! whole-file fixed timestamp span `[min_ts, max_ts]` plus bounded straddling slices. Any query
//! window covering or disjoint from a settled file's span reuses its `Arc<AnalyzedSession>` or
//! `Empty` outcome directly across `1d`, `7d`, `30d`, `all`, custom ranges, and minute rollovers.
//!
//! For recently active transcripts growing on disk, pairs the span cache with a bounded, verified
//! append-only [`IncrementalTranscriptCache`] so each watcher poll reads and parses only newly
//! appended tail bytes, while binding published cache entries to the exact opened-handle metadata
//! read by the worker.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, IncrementalFileState, IncrementalLoadOptions,
    IncrementalLoadOutput, IncrementalParseStats, IncrementalTranscriptCache,
    SkippedTranscriptFile, file_identity, load_or_update_transcript_file,
};
pub(crate) use crate::phase2::benchmark::{
    RACY_WINDOW, age_at_least_ns, age_within_ns, system_time_to_epoch_ns,
};

use super::DashboardTimeWindow;
use super::ledger_types::ScanProgress;

mod discovery;
mod entry;
use discovery::{CorpusDiscoveryCache, DiscoveredCorpus};
use entry::{CachedOutcome, CachedTranscriptEntry, ParsedRecord};

const PARSE_BATCH_SIZE: usize = 256;
/// Cap cold-scan parse workers so multi-dozen-MB transcripts do not fragment heap arenas.
const MAX_PARSE_WORKERS: usize = 6;

enum ParseSlot {
    Cached {
        idx: usize,
        path: PathBuf,
        file_len: u64,
        mtime_ns: Option<i128>,
        file_id: (u64, u64),
        parsed: ParsedRecord,
        state: Option<Arc<IncrementalFileState>>,
        track_for_incremental: bool,
        used_incremental: bool,
        bytes_read: u64,
    },
    Skipped {
        path: PathBuf,
        skipped: SkippedTranscriptFile,
        used_incremental: bool,
        bytes_read: u64,
    },
}

struct ParseCandidate {
    idx: usize,
    path: PathBuf,
    file_str: String,
    file_len: u64,
    existing_inc: Option<Arc<IncrementalFileState>>,
    track_for_incremental: bool,
}

enum ProbedFile {
    Ready {
        path: PathBuf,
        file_str: String,
        file_len: u64,
        mtime_ns: Option<i128>,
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

/// Stateful mtime + size + span + append-only incremental cache avoiding re-parsing unchanged
/// Antigravity transcripts across all active dashboard windows.
///
/// Files read less than `RACY_WINDOW` after their mtime stay unsettled and are parsed again on
/// the next refresh (while sharing one parse across sibling windows within the same watcher batch).
/// Transient read failures (`Skipped`) are never cached so subsequent refreshes retry them.
#[derive(Debug, Default)]
pub struct TranscriptCorpusCache {
    entries: HashMap<PathBuf, CachedTranscriptEntry>,
    incremental: IncrementalTranscriptCache,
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

    /// An empty cache to use instead of this one, which a panic may have left half changed. The new
    /// generation makes every window read its transcripts again.
    pub(crate) fn rebuilt(&self) -> Self {
        Self {
            corpus_generation: self.corpus_generation.saturating_add(1),
            ..Self::default()
        }
    }

    pub(crate) const fn generation(&self) -> u64 {
        self.corpus_generation
    }

    #[must_use]
    pub const fn incremental_stats(&self) -> IncrementalParseStats {
        self.incremental.stats()
    }

    #[cfg(test)]
    fn incremental_steps_buf_ptr_and_spare(&self, path: &Path) -> Option<(usize, bool)> {
        self.incremental.steps_buf_ptr_and_spare(path)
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

    /// Discover and stat all files once, invalidating and re-probing before any parse if a
    /// cached `brain/` listing turned stale (deleted, replaced, or redirected).
    fn discover_and_probe(&mut self, roots: &[PathBuf], now_ns: u128) -> ProbedCorpus {
        let discovered = self.discovery.discover(roots, now_ns);
        let probed = self.probe_discovered(&discovered);
        if probed.discovery_stale {
            self.discovery.invalidate();
            let fresh = self.discovery.discover(roots, now_ns);
            let mut retry = self.probe_discovered(&fresh);
            retry.evicted |= probed.evicted;
            return retry;
        }
        probed
    }

    fn has_dirty_files(&self, probed: &ProbedCorpus) -> bool {
        probed.evicted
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
                    entry.matches_meta(*file_len, *mtime_ns, *file_id) && entry.is_settled()
                }),
            })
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
        self.incremental.evict_idle();
        let probe_now_ns = now_ns();
        let probed = self.discover_and_probe(roots, probe_now_ns);
        self.last_walk_skipped.clone_from(&probed.walk_skipped);
        let result = self.materialize_window(
            &probed,
            window,
            None,
            progress_cb,
            true,
            probe_now_ns,
            now_ns,
        );
        self.had_parse_skipped = result.skipped_files.len() > probed.walk_skipped.len();
        result
    }

    /// Refresh a batch of active dashboard windows in one shared pass:
    /// - ONE directory discovery (with automatic `discovery_stale` invalidation and retry)
    /// - ONE `fs::metadata` stat pass across all discovered files
    /// - ONE parse per modified or unsettled file (using verified tail-only incremental reads for
    ///   growing active files), shared across all windows via a batch epoch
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
        self.incremental.evict_idle();
        let probe_now_ns = now_ns();
        let probed = self.discover_and_probe(roots, probe_now_ns);
        let any_file_dirty = self.has_dirty_files(&probed);

        if !any_file_dirty
            && windows
                .iter()
                .all(|(_, win_gen)| *win_gen == self.corpus_generation)
        {
            return vec![None; windows.len()];
        }

        self.last_walk_skipped.clone_from(&probed.walk_skipped);
        let epoch = self.next_refresh_epoch();
        let mut batch_changed = probed.evicted;
        let mut any_parse_skipped = false;
        let mut materialized_any = false;
        let mut out = Vec::with_capacity(windows.len());
        for &(window, win_gen) in windows {
            if !any_file_dirty && win_gen == self.corpus_generation {
                out.push(None);
                continue;
            }
            let gen_before_win = self.corpus_generation;
            let mut result = self.materialize_window(
                &probed,
                window,
                Some(epoch),
                None,
                true,
                probe_now_ns,
                now_ns,
            );
            let this_changed = result.changed;
            if batch_changed || win_gen != gen_before_win {
                result.changed = true;
            }
            batch_changed |= this_changed;
            materialized_any = true;
            any_parse_skipped |= result.skipped_files.len() > probed.walk_skipped.len();
            out.push(Some((result, self.corpus_generation)));
        }
        if materialized_any {
            self.had_parse_skipped = any_parse_skipped;
        }
        out
    }

    #[cfg(test)]
    fn refresh_from_discovered(
        &mut self,
        discovered: &DiscoveredCorpus,
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> (CorpusRefreshResult, bool) {
        self.incremental.evict_idle();
        let probe_now_ns = now_ns();
        let probed = self.probe_discovered(discovered);
        let discovery_stale = probed.discovery_stale;
        self.last_walk_skipped.clone_from(&probed.walk_skipped);
        let result = self.materialize_window(
            &probed,
            window,
            None,
            progress_cb,
            build_sessions_if_unchanged,
            probe_now_ns,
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
                self.incremental.remove(&path);
                rejected_escaped |= self.entries.remove(&path).is_some();
                continue;
            }
            let file_len = meta.len();
            let mtime_ns = meta.modified().ok().map(system_time_to_epoch_ns);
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
                self.incremental.remove(&path);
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
        let incremental = &mut self.incremental;
        self.entries.retain(|k, _| {
            let keep = k
                .to_str()
                .is_some_and(|s| files.binary_search_by(|f| f.as_str().cmp(s)).is_ok());
            if !keep {
                incremental.remove(k);
            }
            keep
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

    #[expect(
        clippy::too_many_arguments,
        reason = "internal window materialization keeps single-pass probe/epoch/clock parameters explicit"
    )]
    #[inline(never)]
    fn materialize_window(
        &mut self,
        probed: &ProbedCorpus,
        window: DashboardTimeWindow,
        reuse_epoch: Option<u64>,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
        build_sessions_if_unchanged: bool,
        probe_now_ns: u128,
        now_ns: &(dyn Fn() -> u128 + Sync),
    ) -> CorpusRefreshResult {
        let total_files = probed.total_files;
        let mut resolved: Vec<Option<CachedOutcome>> = vec![None; probed.files.len()];
        let mut in_memory_reanalyze: Vec<(usize, PathBuf, String, Arc<IncrementalFileState>)> =
            Vec::new();
        let mut to_parse: Vec<ParseCandidate> = Vec::new();
        let mut files_cached = 0usize;

        for (idx, pf) in probed.files.iter().enumerate() {
            match pf {
                ProbedFile::Unreadable { path, file_str } => {
                    self.incremental.remove(path);
                    to_parse.push(ParseCandidate {
                        idx,
                        path: path.clone(),
                        file_str: file_str.clone(),
                        file_len: 0,
                        existing_inc: None,
                        track_for_incremental: false,
                    });
                }
                ProbedFile::Ready {
                    path,
                    file_str,
                    file_len,
                    mtime_ns,
                    file_id,
                } => {
                    let matching_hit = self
                        .entries
                        .get(path)
                        .filter(|hit| hit.matches_meta(*file_len, *mtime_ns, *file_id));
                    if let Some(outcome) =
                        matching_hit.and_then(|hit| hit.resolve_for_window(window, reuse_epoch))
                    {
                        files_cached += 1;
                        resolved[idx] = Some(outcome);
                    } else if matching_hit.is_some_and(CachedTranscriptEntry::is_settled)
                        && let Some(inc) = self
                            .incremental
                            .get_settled_complete_touched(path, *file_len, *mtime_ns, *file_id)
                    {
                        in_memory_reanalyze.push((idx, path.clone(), file_str.clone(), inc));
                    } else {
                        let track_for_incremental =
                            self.incremental.should_track(path, *mtime_ns, probe_now_ns);
                        let existing_inc = self.incremental.take(path);
                        to_parse.push(ParseCandidate {
                            idx,
                            path: path.clone(),
                            file_str: file_str.clone(),
                            file_len: *file_len,
                            existing_inc,
                            track_for_incremental,
                        });
                    }
                }
            }
        }

        let files_parsed = to_parse.len() + in_memory_reanalyze.len();
        let (mut large, small): (Vec<_>, Vec<_>) =
            to_parse.into_iter().partition(|c| c.file_len >= 262_144);
        large.extend(small);
        let mut to_parse = large;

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

        // Re-slice settled active transcripts directly from retained incremental state without
        // re-opening disk or running 16 KiB SHA-256 verification for straddling windows.
        for (idx, path, file_str, inc) in in_memory_reanalyze {
            let analyzed =
                inc.analyze_for_window_with_span(&file_str, window.since_ms, window.until_ms);
            match analyzed.outcome {
                AnalyzedFileOutcome::Skipped(skipped) => {
                    self.incremental.remove(&path);
                    if self.entries.remove(&path).is_some() {
                        any_cached_update = true;
                        self.corpus_generation = self.corpus_generation.saturating_add(1);
                    }
                    fresh_skipped.push(skipped);
                }
                other => {
                    let outcome = match other {
                        AnalyzedFileOutcome::Session(s) => CachedOutcome::Session(Arc::from(s)),
                        AnalyzedFileOutcome::Empty | AnalyzedFileOutcome::Skipped(_) => {
                            CachedOutcome::Empty
                        }
                    };
                    let parsed = ParsedRecord {
                        outcome,
                        file_span_ms: analyzed.file_span_ms,
                        kept_min_ts_ms: analyzed.kept_min_ts_ms,
                        covers_whole_file: analyzed.covers_whole_file,
                        fast_skipped_before_since: analyzed.fast_skipped_before_since,
                        settled: true,
                    };
                    let prev_outcome = self
                        .entries
                        .get(&path)
                        .and_then(|old| old.resolve_for_window_unchecked(window));
                    let same = prev_outcome.as_ref() == Some(&parsed.outcome);
                    any_cached_update |= !same;
                    if !same {
                        self.corpus_generation = self.corpus_generation.saturating_add(1);
                    }
                    resolved[idx] = Some(parsed.outcome.clone());
                    if let Some(existing) = self.entries.get_mut(&path) {
                        existing.record_parse(window, parsed, write_epoch);
                    }
                }
            }
            parsed_so_far += 1;
            scanned_files += 1;
        }
        if to_parse.is_empty()
            && parsed_so_far > 0
            && let Some(cb) = progress_cb
        {
            cb(ScanProgress {
                phase: "ready".to_owned(),
                scanned_files,
                total_files,
                files_cached,
                files_parsed: parsed_so_far,
                bytes_parsed,
                done: true,
            });
        }

        while !to_parse.is_empty() {
            let chunk_len = to_parse.len().min(PARSE_BATCH_SIZE);
            // Move each `ParseCandidate` out of `chunk` via uncontended per-slot `Mutex<Option<_>>`
            // so `existing_inc` enters workers with `Arc::strong_count == 1` (`Arc::try_unwrap`
            // mutates in place with zero cloning) and discarded states drop immediately.
            let chunk: Vec<Mutex<Option<ParseCandidate>>> = to_parse
                .drain(..chunk_len)
                .map(|c| Mutex::new(Some(c)))
                .collect();
            let worker_count = workers.min(chunk.len());
            let next_idx = AtomicUsize::new(0);
            // Bound in-flight `IncrementalFileState` objects to ~2× worker count by draining live
            // on the owner thread instead of buffering an entire 256-file chunk in a `Vec`.
            let (tx, rx) = mpsc::sync_channel::<ParseSlot>(worker_count.saturating_mul(2).max(2));
            let chunk_ref = &chunk;

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    let tx = tx.clone();
                    let next_idx = &next_idx;
                    scope.spawn(move || {
                        loop {
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some(slot) = chunk_ref.get(i) else {
                                break;
                            };
                            let Some(mut cand) = slot.lock().ok().and_then(|mut g| g.take()) else {
                                continue;
                            };
                            let existing_inc = cand.existing_inc.take();
                            let read_ns = now_ns();
                            let out = load_or_update_transcript_file(
                                &cand.file_str,
                                existing_inc,
                                IncrementalLoadOptions {
                                    since_ms: window.since_ms,
                                    until_ms: window.until_ms,
                                    keep_state_if_parsed: cand.track_for_incremental,
                                    read_ns: Some(read_ns),
                                },
                            );
                            let slot_val = build_parse_slot(cand, out);
                            if tx.send(slot_val).is_err() {
                                break;
                            }
                        }
                    });
                }
                drop(tx);

                for slot in rx {
                    match slot {
                        ParseSlot::Cached {
                            idx,
                            path,
                            file_len,
                            mtime_ns,
                            file_id,
                            parsed,
                            state,
                            track_for_incremental,
                            used_incremental,
                            bytes_read,
                        } => {
                            self.incremental.record_load(used_incremental, bytes_read);
                            if let Some(st) = state
                                && track_for_incremental
                            {
                                self.incremental.put(path.clone(), st);
                            }
                            bytes_parsed = bytes_parsed.saturating_add(bytes_read);
                            resolved[idx] = Some(parsed.outcome.clone());
                            // Only preserve previously learned span/slices when actual opened-handle
                            // metadata matches AND the previous read was trustworthy (settled or
                            // same batch epoch), so a torn read or concurrent replacement is always
                            // isolated cleanly under the exact version the worker read.
                            // Bump corpus_generation whenever either this window's outcome changed
                            // OR the entry was replaced due to new file metadata / unsettled re-read,
                            // so sibling active windows re-check on the next watcher batch even if
                            // this window saw an identical outcome.
                            match self.entries.entry(path) {
                                Entry::Occupied(mut occ) => {
                                    let old = occ.get_mut();
                                    let same = old.resolve_for_window_unchecked(window).as_ref()
                                        == Some(&parsed.outcome);
                                    let can_merge = old.matches_meta(file_len, mtime_ns, file_id)
                                        && old.can_trust(reuse_epoch);
                                    any_cached_update |= !same;
                                    if !same || !can_merge {
                                        self.corpus_generation =
                                            self.corpus_generation.saturating_add(1);
                                    }
                                    if can_merge {
                                        old.record_parse(window, parsed, write_epoch);
                                    } else {
                                        let mut fresh =
                                            CachedTranscriptEntry::new(file_len, mtime_ns, file_id);
                                        fresh.record_parse(window, parsed, write_epoch);
                                        *old = fresh;
                                    }
                                }
                                Entry::Vacant(vac) => {
                                    any_cached_update = true;
                                    self.corpus_generation =
                                        self.corpus_generation.saturating_add(1);
                                    let mut fresh =
                                        CachedTranscriptEntry::new(file_len, mtime_ns, file_id);
                                    fresh.record_parse(window, parsed, write_epoch);
                                    vac.insert(fresh);
                                }
                            }
                        }
                        ParseSlot::Skipped {
                            path,
                            skipped,
                            used_incremental,
                            bytes_read,
                        } => {
                            self.incremental.record_load(used_incremental, bytes_read);
                            self.incremental.remove(&path);
                            bytes_parsed = bytes_parsed.saturating_add(bytes_read);
                            if self.entries.remove(&path).is_some() {
                                any_cached_update = true;
                                self.corpus_generation = self.corpus_generation.saturating_add(1);
                            }
                            fresh_skipped.push(skipped);
                        }
                    }
                    parsed_so_far += 1;
                    scanned_files += 1;
                }
            });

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

fn build_parse_slot(cand: ParseCandidate, out: IncrementalLoadOutput) -> ParseSlot {
    match out.analyzed.outcome {
        AnalyzedFileOutcome::Skipped(skipped) => ParseSlot::Skipped {
            path: cand.path,
            skipped,
            used_incremental: out.used_incremental,
            bytes_read: out.bytes_read,
        },
        other => {
            let outcome = match other {
                AnalyzedFileOutcome::Session(s) => CachedOutcome::Session(Arc::from(s)),
                AnalyzedFileOutcome::Empty | AnalyzedFileOutcome::Skipped(_) => {
                    CachedOutcome::Empty
                }
            };
            ParseSlot::Cached {
                idx: cand.idx,
                path: cand.path,
                file_len: out.file_len,
                mtime_ns: out.mtime_ns,
                file_id: out.file_id,
                parsed: ParsedRecord {
                    outcome,
                    file_span_ms: out.analyzed.file_span_ms,
                    kept_min_ts_ms: out.analyzed.kept_min_ts_ms,
                    covers_whole_file: out.analyzed.covers_whole_file,
                    fast_skipped_before_since: out.analyzed.fast_skipped_before_since,
                    settled: out.settled,
                },
                state: out.state,
                track_for_incremental: cand.track_for_incremental,
                used_incremental: out.used_incremental,
                bytes_read: out.bytes_read,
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
mod incremental_tests;
#[cfg(test)]
mod tests;
