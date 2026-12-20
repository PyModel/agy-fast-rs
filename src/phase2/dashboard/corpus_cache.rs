//! Incremental mtime/size transcript corpus cache for fast warm dashboard refreshes.

#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};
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
    Skipped(SkippedTranscriptFile),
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
#[derive(Debug, Default)]
pub struct TranscriptCorpusCache {
    entries: HashMap<PathBuf, CachedTranscriptEntry>,
}

impl TranscriptCorpusCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn refresh_corpus(
        &mut self,
        roots: &[PathBuf],
        window: DashboardTimeWindow,
        progress_cb: Option<&dyn Fn(ScanProgress)>,
    ) -> CorpusRefreshResult {
        let walk_start = Instant::now();
        let root_strs: Vec<String> = roots
            .iter()
            .filter(|p| p.exists())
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
        let mut present: BTreeSet<PathBuf> = BTreeSet::new();
        let mut to_parse: Vec<(PathBuf, String, u64, u128)> = Vec::new();
        let mut files_cached = 0usize;

        for file in &files {
            let path = PathBuf::from(file);
            present.insert(path.clone());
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
        self.entries.retain(|k, _| present.contains(k));
        let evicted = self.entries.len() != prev_len;
        let files_parsed = to_parse.len();
        let changed = evicted || files_parsed > 0;
        to_parse.sort_by_key(|a| std::cmp::Reverse(a.2));

        let parse_start = Instant::now();
        let mut bytes_parsed = 0u64;
        let mut scanned_files = files_cached;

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
            let slots: Vec<Mutex<Option<(PathBuf, CachedTranscriptEntry)>>> =
                (0..chunk.len()).map(|_| Mutex::new(None)).collect();
            let worker_count = workers.min(chunk.len());

            std::thread::scope(|scope| {
                for _ in 0..worker_count {
                    scope.spawn(|| {
                        loop {
                            let i = next_idx.fetch_add(1, Ordering::Relaxed);
                            let Some((path, file_str, file_len, mtime_ns)) = chunk.get(i) else {
                                break;
                            };
                            let outcome = match load_single_analyzed_file(
                                file_str,
                                window.since_ms,
                                window.until_ms,
                            ) {
                                AnalyzedFileOutcome::Session(s) => CachedOutcome::Session(s),
                                AnalyzedFileOutcome::Empty => CachedOutcome::Empty,
                                AnalyzedFileOutcome::Skipped(sk) => CachedOutcome::Skipped(sk),
                            };
                            if let Some(slot) = slots.get(i)
                                && let Ok(mut guard) = slot.lock()
                            {
                                *guard = Some((
                                    path.clone(),
                                    CachedTranscriptEntry {
                                        file_len: *file_len,
                                        mtime_ns: *mtime_ns,
                                        since_ms: window.since_ms,
                                        until_ms: window.until_ms,
                                        outcome,
                                    },
                                ));
                            }
                        }
                    });
                }
            });

            for slot in slots {
                if let Ok(Some((path, entry))) = slot.into_inner() {
                    self.entries.insert(path, entry);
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
        for file in &files {
            if let Some(entry) = self.entries.get(std::path::Path::new(file)) {
                match &entry.outcome {
                    CachedOutcome::Session(s) => sessions.push((**s).clone()),
                    CachedOutcome::Skipped(sk) => skipped_files.push(sk.clone()),
                    CachedOutcome::Empty => {}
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
