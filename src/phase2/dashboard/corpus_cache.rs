//! Incremental mtime/size transcript corpus cache for fast warm dashboard refreshes.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::phase2::benchmark::{
    AnalyzedFileOutcome, AnalyzedSession, SkippedTranscriptFile, collect_transcript_files,
    load_single_analyzed_file,
};

use super::DashboardTimeWindow;
use super::ledger_types::ScanProgress;

const PARSE_BATCH_SIZE: usize = 256;

/// A file read less than this long after its mtime may have been read while a
/// writer was still filling it, yet carry the length and mtime of the finished
/// write (observed on Windows). Such a read is cached but parsed again on the
/// next refresh, until a read happens this long after the mtime. An mtime later
/// than the read is never trusted. 2 s also covers the coarsest common mtime
/// granularity (FAT).
const RACY_WINDOW: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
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
    /// True only when the file was read at least `RACY_WINDOW` after its mtime.
    settled: bool,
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
/// Files read less than `RACY_WINDOW` after their mtime are parsed again on the next refresh.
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
                && hit.settled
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
                            let read_ns = now_ns();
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
                                            settled: read_ns
                                                .checked_sub(*mtime_ns)
                                                .is_some_and(|age| age >= RACY_WINDOW.as_nanos()),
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

fn system_now_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos())
}

fn duration_ms(start: Instant) -> f64 {
    let raw = start.elapsed().as_secs_f64() * 1000.0;
    (raw * 10.0).round() / 10.0
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::{CorpusRefreshResult, DashboardTimeWindow, RACY_WINDOW, TranscriptCorpusCache};

    /// Fixed file mtime; every scan below states its own clock relative to it.
    const MTIME_SECS: u64 = 1_700_000_000;

    fn planner_line(input_tokens: u64) -> String {
        format!(
            "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\
             \"created_at\":\"2026-12-19T12:00:00Z\",\"input_tokens\":{input_tokens},\
             \"cache_read_tokens\":0,\"output_tokens\":1}}\n"
        )
    }

    fn write_at_fixed_mtime(path: &Path, body: &str) -> std::io::Result<()> {
        fs::write(path, body)?;
        File::options()
            .write(true)
            .open(path)?
            .set_modified(UNIX_EPOCH + Duration::from_secs(MTIME_SECS))
    }

    /// Scan with the clock at the fixed mtime plus `offset_ns` (negative: mtime in the future).
    fn refresh_at(
        cache: &mut TranscriptCorpusCache,
        roots: &[PathBuf],
        offset_ns: i128,
    ) -> CorpusRefreshResult {
        let mtime_ns = i128::from(MTIME_SECS) * 1_000_000_000;
        let now_ns = u128::try_from(mtime_ns + offset_ns).unwrap_or(0);
        cache.refresh_corpus_with_clock(roots, DashboardTimeWindow::default(), None, &|| now_ns)
    }

    fn one_transcript() -> std::io::Result<(tempfile::TempDir, PathBuf, Vec<PathBuf>)> {
        let dir = tempfile::tempdir()?;
        let sdir = dir.path().join("sess-a");
        fs::create_dir_all(&sdir)?;
        let path = sdir.join("transcript.jsonl");
        let roots = vec![dir.path().to_path_buf()];
        Ok((dir, path, roots))
    }

    fn racy_window_ns() -> i128 {
        i128::try_from(RACY_WINDOW.as_nanos()).unwrap_or(i128::MAX)
    }

    /// A refresh can read a file while a writer is still filling it, yet see
    /// the metadata the finished write leaves behind (seen on Windows CI). The
    /// cache must not trust that read: a later refresh has to parse the file
    /// again even though its length and mtime have not changed since.
    #[test]
    fn recently_modified_file_is_parsed_again_with_unchanged_metadata() -> std::io::Result<()> {
        let (_dir, path, roots) = one_transcript()?;
        let mut cache = TranscriptCorpusCache::new();
        let just_written = racy_window_ns() - 1;

        write_at_fixed_mtime(&path, &planner_line(100))?;
        let first = refresh_at(&mut cache, &roots, just_written);
        assert_eq!(first.sessions.len(), 1);

        // Same length, same mtime, different content: what a torn read leaves.
        write_at_fixed_mtime(&path, &planner_line(200))?;
        let second = refresh_at(&mut cache, &roots, just_written);
        let expected = refresh_at(&mut TranscriptCorpusCache::new(), &roots, just_written);
        assert_eq!(second.progress.files_parsed, 1);
        assert_eq!(second.sessions, expected.sessions);
        assert_ne!(second.sessions, first.sessions);
        assert!(second.changed);
        Ok(())
    }

    /// An mtime later than the scan clock (a write during a slow scan, or clock
    /// skew) is never proof that the file has been quiet.
    #[test]
    fn mtime_later_than_the_scan_clock_is_not_trusted() -> std::io::Result<()> {
        let (_dir, path, roots) = one_transcript()?;
        let mut cache = TranscriptCorpusCache::new();
        let far_future = -10 * racy_window_ns();

        write_at_fixed_mtime(&path, &planner_line(100))?;
        let first = refresh_at(&mut cache, &roots, far_future);
        write_at_fixed_mtime(&path, &planner_line(200))?;
        let second = refresh_at(&mut cache, &roots, far_future);
        assert_eq!(second.progress.files_parsed, 1);
        assert_ne!(second.sessions, first.sessions);
        Ok(())
    }

    /// A file read at least `RACY_WINDOW` after its mtime is trusted on length
    /// and mtime alone, and parsing a file again without a different result is
    /// not a change.
    #[test]
    fn settled_file_is_cached_and_reparse_without_new_content_is_not_a_change()
    -> std::io::Result<()> {
        let (_dir, path, roots) = one_transcript()?;
        let mut cache = TranscriptCorpusCache::new();
        let just_written = racy_window_ns() - 1;

        write_at_fixed_mtime(&path, &planner_line(100))?;
        let first = refresh_at(&mut cache, &roots, just_written);
        assert!(first.changed);
        let again = refresh_at(&mut cache, &roots, just_written);
        assert_eq!(again.progress.files_parsed, 1);
        assert!(!again.changed);

        let settled = refresh_at(&mut cache, &roots, racy_window_ns());
        assert_eq!(settled.progress.files_parsed, 1);
        assert!(!settled.changed);
        let cached = refresh_at(&mut cache, &roots, racy_window_ns());
        assert_eq!(cached.progress.files_parsed, 0);
        assert_eq!(cached.progress.files_cached, 1);
        assert!(!cached.changed);
        assert_eq!(cached.sessions, first.sessions);
        Ok(())
    }

    #[test]
    fn public_refresh_uses_the_system_clock() -> std::io::Result<()> {
        let (_dir, path, roots) = one_transcript()?;
        write_at_fixed_mtime(&path, &planner_line(100))?;
        let mut cache = TranscriptCorpusCache::new();
        let window = DashboardTimeWindow::default();
        assert!(SystemTime::now() > UNIX_EPOCH + Duration::from_secs(MTIME_SECS + 2));
        assert_eq!(
            cache
                .refresh_corpus(&roots, window, None)
                .progress
                .files_parsed,
            1
        );
        assert_eq!(
            cache
                .refresh_corpus(&roots, window, None)
                .progress
                .files_cached,
            1
        );
        Ok(())
    }
}
