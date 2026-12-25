//! Verified append-only incremental transcript parsing and per-tick cross-window sharing.
//!
//! Live dashboard watchers poll every few seconds while 1–6 active Antigravity transcripts grow
//! by a few kilobytes per turn. Re-parsing multi-megabyte JSONL files from byte 0 on every tick
//! (and once per cached time window) wastes significant CPU and I/O.
//!
//! This module maintains a strictly bounded, LRU + idle-evicted incremental state for recently
//! active transcripts only:
//! - Before seeking to `committed_offset`, every reuse verifies that the prior read was settled
//!   (`read_ns - mtime_ns >= RACY_WINDOW`), regular-file metadata, monotonic length
//!   (`file_len >= prev.file_len`, rejecting truncation and same-size `mtime` changes), platform
//!   file identity `(dev, ino)` on Unix, and SHA-256 digests of both the header window
//!   (`0..min(offset, 8 KiB)`) and the tail window (`offset - 8 KiB..offset`). Unsettled retries,
//!   truncation, replacement, rotation, same-size in-place rewrites with a changed `mtime`, and
//!   edits in either 8 KiB window fail closed to a full byte-0 parse. (O(delta) verification
//!   assumes append-only JSONL writers; simultaneous mutation strictly inside the unsampled
//!   interior `8 KiB..offset - 8 KiB` combined with file growth is not scanned.)
//! - Complete newline-terminated lines advance `committed_offset`. An incomplete trailing line
//!   without `\n` is applied transiently without mutating committed state so mid-write flushes
//!   never corrupt or drop a step.
//! - Settled historical transcripts older than [`ACTIVE_FILE_WINDOW_NS`] are never retained in
//!   the incremental cache, keeping steady-state memory overhead at zero when sessions are idle.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::transcript::AnalyzedFileOutcome;

mod state;

pub(crate) use state::{
    IncrementalFileState, IncrementalLoadOptions, load_or_update_transcript_file,
};

pub(super) const FINGERPRINT_WINDOW_BYTES: u64 = 8 * 1024;
/// A file read less than this long after its mtime may have been read while a writer was still
/// filling it, yet carry the length and mtime of the finished write (observed on Windows). Such a
/// read stays unsettled and forces a full byte-0 parse on retry until a read occurs at least
/// `RACY_WINDOW` after the mtime. 2 s also covers the coarsest common mtime granularity (FAT).
pub(crate) const RACY_WINDOW: Duration = Duration::from_secs(2);
/// Only transcripts modified within 15 minutes of the refresh clock are kept in incremental state.
const ACTIVE_FILE_WINDOW_NS: u128 = 15 * 60 * 1_000_000_000;
/// Evict active entries untouched for 2 minutes so idle sessions release parsed step memory.
const IDLE_EVICT_AFTER: Duration = Duration::from_secs(120);
const MAX_INCREMENTAL_FILES: usize = 16;
pub(super) const MAX_ENTRY_ESTIMATED_BYTES: usize = 4 * 1024 * 1024;
const MAX_INCREMENTAL_TOTAL_BYTES: usize = 16 * 1024 * 1024;
const MAX_TICK_STATE_BYTES: usize = 32 * 1024 * 1024;

#[cfg(unix)]
pub(crate) fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
pub(crate) const fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Diagnostic counters for verifying incremental reuse and cross-window parse sharing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalParseStats {
    pub incremental_hits: u64,
    pub full_parses: u64,
    pub bytes_read_incremental: u64,
    pub bytes_read_full: u64,
    pub tick_shared_hits: u64,
}

/// Strictly bounded LRU + idle-evicting cache of active transcript incremental states.
#[derive(Debug, Default)]
pub struct IncrementalTranscriptCache {
    entries: HashMap<PathBuf, Arc<IncrementalFileState>>,
    total_estimated_bytes: usize,
    stats: IncrementalParseStats,
}

impl IncrementalTranscriptCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn stats(&self) -> IncrementalParseStats {
        self.stats
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[must_use]
    pub fn should_track(&self, path: &Path, mtime_ns: u128, now_ns: u128) -> bool {
        self.entries.contains_key(path)
            || mtime_ns == 0
            || now_ns.saturating_sub(mtime_ns) <= ACTIVE_FILE_WINDOW_NS
    }

    pub(crate) fn take(&mut self, path: &Path) -> Option<Arc<IncrementalFileState>> {
        let removed = self.entries.remove(path)?;
        self.total_estimated_bytes = self
            .total_estimated_bytes
            .saturating_sub(removed.effective_estimated_bytes());
        Some(removed)
    }

    pub fn remove(&mut self, path: &Path) {
        let _ = self.take(path);
    }

    pub(crate) fn put(&mut self, path: PathBuf, state: Arc<IncrementalFileState>) {
        let entry_bytes = state.effective_estimated_bytes();
        if entry_bytes > MAX_ENTRY_ESTIMATED_BYTES {
            self.remove(&path);
            return;
        }
        if let Some(old) = self.entries.remove(&path) {
            self.total_estimated_bytes = self
                .total_estimated_bytes
                .saturating_sub(old.effective_estimated_bytes());
        }
        self.total_estimated_bytes = self.total_estimated_bytes.saturating_add(entry_bytes);
        self.entries.insert(path, state);
        self.enforce_bounds();
    }

    pub(crate) fn record_load(&mut self, used_incremental: bool, bytes_read: u64) {
        if used_incremental {
            self.stats.incremental_hits = self.stats.incremental_hits.saturating_add(1);
            self.stats.bytes_read_incremental =
                self.stats.bytes_read_incremental.saturating_add(bytes_read);
        } else {
            self.stats.full_parses = self.stats.full_parses.saturating_add(1);
            self.stats.bytes_read_full = self.stats.bytes_read_full.saturating_add(bytes_read);
        }
    }

    pub(crate) fn record_tick_shared_hit(&mut self) {
        self.stats.tick_shared_hits = self.stats.tick_shared_hits.saturating_add(1);
    }

    pub fn evict_idle(&mut self) {
        self.evict_idle_after(IDLE_EVICT_AFTER);
    }

    pub(crate) fn evict_idle_after(&mut self, max_idle: Duration) {
        let now = Instant::now();
        self.entries
            .retain(|_, entry| now.saturating_duration_since(entry.last_touched) <= max_idle);
        self.total_estimated_bytes = self
            .entries
            .values()
            .map(|e| e.effective_estimated_bytes())
            .sum();
    }

    fn enforce_bounds(&mut self) {
        while self.entries.len() > MAX_INCREMENTAL_FILES
            || self.total_estimated_bytes > MAX_INCREMENTAL_TOTAL_BYTES
        {
            let Some(victim) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_touched)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            self.remove(&victim);
        }
    }
}

/// Ephemeral per-watcher-tick parse cache shared across all cached time windows so an active
/// transcript updated during a tick is read and JSON-parsed once rather than N times.
#[derive(Debug, Default)]
pub(crate) struct TickParsedCache {
    by_file: HashMap<TickFileKey, TickFileEntry>,
    retained_state_bytes: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct TickFileKey {
    pub(crate) path: PathBuf,
    pub(crate) file_len: u64,
    pub(crate) mtime_ns: u128,
    pub(crate) file_id: (u64, u64),
}

#[derive(Debug)]
pub(crate) struct TickLookupHit {
    pub(crate) outcome: AnalyzedFileOutcome,
    pub(crate) read_ns: u128,
    pub(crate) settled: bool,
}

#[derive(Debug)]
struct TickFileEntry {
    /// Timestamp captured immediately before reading disk, preserved so later windows in the same
    /// tick never upgrade an unsettled (`< RACY_WINDOW`) read into a permanently settled entry.
    read_ns: u128,
    settled: bool,
    state: Arc<IncrementalFileState>,
    /// Cached full-session analysis when a window already covered every step of `state`.
    full_outcome: Option<AnalyzedFileOutcome>,
    /// Exact window-keyed analysis results `(since_ms, until_ms) -> outcome` for partial windows.
    by_window: HashMap<(Option<i64>, Option<i64>), AnalyzedFileOutcome>,
}

impl TickParsedCache {
    pub(crate) fn clear(&mut self) {
        self.by_file.clear();
        self.retained_state_bytes = 0;
    }

    pub(crate) const fn has_state_budget(&self) -> bool {
        self.retained_state_bytes < MAX_TICK_STATE_BYTES
    }

    pub(crate) fn lookup(
        &mut self,
        key: &TickFileKey,
        file_str: &str,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    ) -> Option<TickLookupHit> {
        let entry = self.by_file.get_mut(key)?;
        let read_ns = entry.read_ns;
        let settled = entry.settled;
        let covers_all = entry.state.window_covers_all_steps(since_ms, until_ms);
        if covers_all && let Some(full) = &entry.full_outcome {
            return Some(TickLookupHit {
                outcome: full.clone(),
                read_ns,
                settled,
            });
        }
        if let Some(exact) = entry.by_window.get(&(since_ms, until_ms)) {
            return Some(TickLookupHit {
                outcome: exact.clone(),
                read_ns,
                settled,
            });
        }
        let computed = entry.state.analyze_for_window(file_str, since_ms, until_ms);
        if covers_all {
            entry.full_outcome = Some(computed.clone());
        } else {
            entry
                .by_window
                .insert((since_ms, until_ms), computed.clone());
        }
        Some(TickLookupHit {
            outcome: computed,
            read_ns,
            settled,
        })
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "per-tick cache entry records key, read metadata, window bounds, state, and outcome"
    )]
    pub(crate) fn insert(
        &mut self,
        key: TickFileKey,
        read_ns: u128,
        settled: bool,
        since_ms: Option<i64>,
        until_ms: Option<i64>,
        state: Arc<IncrementalFileState>,
        outcome: &AnalyzedFileOutcome,
    ) {
        let covers_all = state.window_covers_all_steps(since_ms, until_ms);
        let entry = match self.by_file.entry(key) {
            std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
            std::collections::hash_map::Entry::Vacant(v) => {
                let st_bytes = state.effective_estimated_bytes();
                if self.retained_state_bytes.saturating_add(st_bytes) > MAX_TICK_STATE_BYTES {
                    return;
                }
                self.retained_state_bytes = self.retained_state_bytes.saturating_add(st_bytes);
                v.insert(TickFileEntry {
                    read_ns,
                    settled,
                    state,
                    full_outcome: None,
                    by_window: HashMap::new(),
                })
            }
        };
        entry.read_ns = entry.read_ns.min(read_ns);
        entry.settled &= settled;
        if covers_all {
            if entry.full_outcome.is_none() {
                entry.full_outcome = Some(outcome.clone());
            }
        } else {
            entry
                .by_window
                .entry((since_ms, until_ms))
                .or_insert_with(|| outcome.clone());
        }
    }
}

/// Convenience helper for testing equivalence against `load_single_analyzed_file`.
#[cfg(test)]
pub(crate) fn analyze_via_incremental(
    cache: &mut IncrementalTranscriptCache,
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> (AnalyzedFileOutcome, bool, u64) {
    let path = PathBuf::from(file);
    let existing = cache.take(&path);
    let out = load_or_update_transcript_file(
        file,
        existing,
        IncrementalLoadOptions {
            since_ms,
            until_ms,
            track_for_incremental: true,
            keep_state_if_parsed: true,
            read_ns: None,
        },
    );
    cache.record_load(out.used_incremental, out.bytes_read);
    if let Some(st) = out.state {
        cache.put(path, st);
    }
    (out.outcome, out.used_incremental, out.bytes_read)
}

#[cfg(test)]
mod tests;
