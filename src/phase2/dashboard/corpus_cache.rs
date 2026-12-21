//! Incremental mtime/size transcript corpus cache for fast warm dashboard refreshes.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Instant, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, SkippedTranscriptFile, collect_transcript_files,
    load_single_analyzed_file,
};

use super::DashboardTimeWindow;
use super::ledger_types::ScanProgress;

const PARSE_BATCH_SIZE: usize = 256;

#[derive(Debug, Clone)]
enum CachedOutcome {
    Session(Box<AnalyzedSession>),
    Empty,
}

enum ParseSlot {
    Cached(PathBuf, CachedTranscriptEntry),
    Skipped(PathBuf, SkippedTranscriptFile),
}

#[derive(Debug, Clone)]
struct CachedTranscriptEntry {
    file_len: u64,
    mtime_ns: u128,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
    outcome: CachedOutcome,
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

/// Stateful mtime + size cache avoiding re-parsing unchanged Antigravity transcripts.
///
/// Transient read failures (`Skipped`) are never cached so subsequent refreshes retry them.
#[derive(Debug, Default)]
pub struct TranscriptCorpusCache {
    entries: HashMap<PathBuf, CachedTranscriptEntry>,
    last_skipped: Vec<SkippedTranscriptFile>,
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
        let walk_start = Instant::now();
        let root_strs: Vec<String> = roots
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        let mut walk_skipped = Vec::new();
        let files = if root_strs.is_empty() {
            Vec::new()
        } else {
            collect_transcript_files(&root_strs, &mut walk_skipped)
        };
        let walk_ms = duration_ms(walk_start);

        let total_files = files.len();
        let mut to_parse: Vec<(PathBuf, String, u64, u128)> = Vec::new();
        let mut files_cached = 0usize;

        for file in &files {
            let path = PathBuf::from(file);
            let Ok(meta) = fs::metadata(&path) else {
                to_parse.push((path, file.clone(), 0, 0));
                continue;
            };
            let file_len = meta.len();
            let mtime_ns = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());

            if let Some(hit) = self.entries.get(&path)
                && hit.file_len == file_len
                && hit.mtime_ns == mtime_ns
                && hit.since_ms == window.since_ms
                && hit.until_ms == window.until_ms
            {
                files_cached += 1;
            } else {
                to_parse.push((path, file.clone(), file_len, mtime_ns));
            }
        }

        let prev_len = self.entries.len();
        self.entries.retain(|k, _| {
            k.to_str()
                .is_some_and(|s| files.binary_search_by(|f| f.as_str().cmp(s)).is_ok())
        });
        let evicted = self.entries.len() != prev_len;
        let files_parsed = to_parse.len();
        let (mut large, small): (Vec<_>, Vec<_>) = to_parse
            .into_iter()
            .partition(|(_, _, len, _)| *len >= 262_144);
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

        let workers = std::thread::available_parallelism().map_or(4, |n| n.get().clamp(2, 16));
        let mut parsed_so_far = 0usize;

        for chunk in to_parse.chunks(PARSE_BATCH_SIZE) {
            let chunk_bytes: u64 = chunk.iter().map(|(_, _, len, _)| *len).sum();
            let next_idx = AtomicUsize::new(0);
            let results = Mutex::new(Vec::with_capacity(chunk.len()));
            let worker_count = workers.min(chunk.len());

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| {
                        loop {
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some((path, file_str, file_len, mtime_ns)) = chunk.get(i) else {
                                break;
                            };
                            let slot_val = match load_single_analyzed_file(
                                file_str,
                                window.since_ms,
                                window.until_ms,
                            ) {
                                AnalyzedFileOutcome::Skipped(sk) => {
                                    ParseSlot::Skipped(path.clone(), sk)
                                }
                                other => {
                                    let outcome = match other {
                                        AnalyzedFileOutcome::Session(s) => {
                                            CachedOutcome::Session(s)
                                        }
                                        AnalyzedFileOutcome::Empty
                                        | AnalyzedFileOutcome::Skipped(_) => CachedOutcome::Empty,
                                    };
                                    ParseSlot::Cached(
                                        path.clone(),
                                        CachedTranscriptEntry {
                                            file_len: *file_len,
                                            mtime_ns: *mtime_ns,
                                            since_ms: window.since_ms,
                                            until_ms: window.until_ms,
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
                            self.entries.insert(path, entry);
                            any_cached_update = true;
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
        let mut sessions = Vec::new();
        let mut skipped_files = walk_skipped;
        skipped_files.extend(fresh_skipped);
        skipped_files.sort_unstable_by(|a, b| {
            a.path
                .cmp(&b.path)
                .then_with(|| a.code.cmp(&b.code))
                .then_with(|| a.reason.cmp(&b.reason))
        });
        for file in &files {
            if let Some(entry) = self.entries.get(std::path::Path::new(file))
                && let CachedOutcome::Session(s) = &entry.outcome
            {
                sessions.push((**s).clone());
            }
        }
        let changed = evicted || any_cached_update || skipped_files != self.last_skipped;
        self.last_skipped.clone_from(&skipped_files);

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
            walk_ms,
            parse_ms,
            changed,
        }
    }
}

fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
}
