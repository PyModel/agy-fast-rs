//! Verified append-only incremental transcript parsing for active live sessions.
//!
//! Live dashboard watchers poll every few seconds while 1–6 active Antigravity transcripts grow
//! by a few kilobytes per turn. Re-parsing multi-megabyte JSONL files from byte 0 on every tick
//! wastes significant CPU and I/O.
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
//! - Settled historical transcripts older than [`ACTIVE_FILE_WINDOW`] are never retained in
//!   the incremental cache, keeping steady-state memory overhead at zero when sessions are idle.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod state;

pub(crate) use state::{
    IncrementalFileState, IncrementalLoadOptions, IncrementalLoadOutput,
    load_or_update_transcript_file,
};

pub(super) const FINGERPRINT_WINDOW_BYTES: u64 = 8 * 1024;
/// A file read less than this long after its mtime may have been read while a writer was still
/// filling it, yet carry the length and mtime of the finished write (observed on Windows). Such a
/// read stays unsettled and forces a full byte-0 parse on retry until a read occurs at least
/// `RACY_WINDOW` after the mtime. 2 s also covers the coarsest common mtime granularity (FAT).
pub(crate) const RACY_WINDOW: Duration = Duration::from_secs(2);
/// Only transcripts modified within 15 minutes of the refresh clock are kept in incremental state.
const ACTIVE_FILE_WINDOW: Duration = Duration::from_secs(15 * 60);
/// Evict active entries untouched for 2 minutes so idle sessions release parsed step memory.
const IDLE_EVICT_AFTER: Duration = Duration::from_secs(120);
const MAX_INCREMENTAL_FILES: usize = 16;
pub(super) const MAX_ENTRY_ESTIMATED_BYTES: usize = 4 * 1024 * 1024;
const MAX_INCREMENTAL_TOTAL_BYTES: usize = 16 * 1024 * 1024;

#[cfg(unix)]
pub(crate) fn file_identity(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(not(unix))]
pub(crate) const fn file_identity(_meta: &fs::Metadata) -> (u64, u64) {
    (0, 0)
}

/// Convert [`SystemTime`] to signed nanoseconds since [`UNIX_EPOCH`], preserving distinct
/// pre-1970 timestamps instead of collapsing them to `0`.
pub(crate) fn system_time_to_epoch_ns(t: SystemTime) -> i128 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i128::try_from(d.as_nanos()).unwrap_or(i128::MAX),
        Err(err) => i128::try_from(err.duration().as_nanos()).map_or(i128::MIN, |n| -n),
    }
}

/// Returns `true` only when `mtime_ns` is present and at least `min_age` earlier than `now_ns`.
pub(crate) fn age_at_least_ns(now_ns: u128, mtime_ns: Option<i128>, min_age: Duration) -> bool {
    mtime_ns.is_some_and(|mtime| {
        i128::try_from(now_ns)
            .ok()
            .and_then(|now| now.checked_sub(mtime))
            .is_some_and(|age| age >= i128::try_from(min_age.as_nanos()).unwrap_or(i128::MAX))
    })
}

/// Returns `true` when `mtime_ns` is missing, in the future, or within `max_age` of `now_ns`.
pub(crate) fn age_within_ns(now_ns: u128, mtime_ns: Option<i128>, max_age: Duration) -> bool {
    mtime_ns.is_none_or(|mtime| {
        i128::try_from(now_ns)
            .ok()
            .and_then(|now| now.checked_sub(mtime))
            .is_none_or(|age| age <= i128::try_from(max_age.as_nanos()).unwrap_or(i128::MAX))
    })
}

/// Diagnostic counters for verifying incremental tail-only transcript reuse.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalParseStats {
    pub incremental_hits: u64,
    pub full_parses: u64,
    pub bytes_read_incremental: u64,
    pub bytes_read_full: u64,
}

#[derive(Debug)]
struct IncrementalCacheEntry {
    state: Arc<IncrementalFileState>,
    last_touched: Instant,
}

/// Strictly bounded LRU + idle-evicting cache of active transcript incremental states.
#[derive(Debug, Default)]
pub struct IncrementalTranscriptCache {
    entries: HashMap<PathBuf, IncrementalCacheEntry>,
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

    #[cfg(test)]
    pub(crate) fn steps_buf_ptr_and_spare(&self, path: &Path) -> Option<(usize, bool)> {
        self.entries
            .get(path)
            .map(|e| e.state.steps_buf_ptr_and_spare())
    }

    #[must_use]
    pub fn should_track(&self, path: &Path, mtime_ns: Option<i128>, now_ns: u128) -> bool {
        self.entries.contains_key(path) || age_within_ns(now_ns, mtime_ns, ACTIVE_FILE_WINDOW)
    }

    pub(crate) fn take(&mut self, path: &Path) -> Option<Arc<IncrementalFileState>> {
        let removed = self.entries.remove(path)?;
        self.total_estimated_bytes = self
            .total_estimated_bytes
            .saturating_sub(removed.state.effective_estimated_bytes());
        Some(removed.state)
    }

    /// Borrow a settled, complete (`!has_dropped_steps`) incremental state matching exact file
    /// metadata without cloning or touching disk, refreshing its LRU timestamp in place.
    pub(crate) fn get_settled_complete_touched(
        &mut self,
        path: &Path,
        file_len: u64,
        mtime_ns: Option<i128>,
        file_id: (u64, u64),
    ) -> Option<Arc<IncrementalFileState>> {
        let entry = self.entries.get_mut(path)?;
        if !entry.state.is_settled()
            || entry.state.has_dropped_steps()
            || !entry.state.matches_meta(file_len, mtime_ns, file_id)
        {
            return None;
        }
        entry.last_touched = Instant::now();
        Some(Arc::clone(&entry.state))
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
                .saturating_sub(old.state.effective_estimated_bytes());
        }
        self.total_estimated_bytes = self.total_estimated_bytes.saturating_add(entry_bytes);
        self.entries.insert(
            path,
            IncrementalCacheEntry {
                state,
                last_touched: Instant::now(),
            },
        );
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
            .map(|e| e.state.effective_estimated_bytes())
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

/// Convenience helper for testing equivalence against `load_single_analyzed_file`.
#[cfg(test)]
pub(crate) fn analyze_via_incremental(
    cache: &mut IncrementalTranscriptCache,
    file: &str,
    since_ms: Option<i64>,
    until_ms: Option<i64>,
) -> (super::transcript::AnalyzedFileOutcome, bool, u64) {
    let path = PathBuf::from(file);
    let existing = cache.take(&path);
    let out = load_or_update_transcript_file(
        file,
        existing,
        IncrementalLoadOptions {
            since_ms,
            until_ms,
            keep_state_if_parsed: true,
            read_ns: None,
        },
    );
    cache.record_load(out.used_incremental, out.bytes_read);
    if let Some(st) = out.state {
        cache.put(path, st);
    }
    (out.analyzed.outcome, out.used_incremental, out.bytes_read)
}

#[cfg(test)]
mod tests;
