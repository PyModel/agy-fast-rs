//! Window cache keys, cached snapshots, view store, and serialized JSON cache for [`super::DashboardServer`].

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::phase2::benchmark::{AnalyzedSession, SkippedTranscriptFile};

use super::super::DashboardTimeWindow;
use super::super::ledger::{CorpusRefreshResult, ScanProgress};

/// Logical cache slot key for a dashboard time window.
///
/// Relative windows (`?days=N`) share one slot per `(days, until_ms)` regardless of
/// minute-bucket rollover so rolling refreshes update in place without evicting sibling windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum WindowCacheKey {
    RelativeDays {
        days: u64,
        until_ms: Option<i64>,
    },
    FixedBounds {
        since_ms: Option<i64>,
        until_ms: Option<i64>,
    },
}

impl WindowCacheKey {
    pub(super) const fn from_window(window: DashboardTimeWindow) -> Self {
        match window.days {
            Some(days) => Self::RelativeDays {
                days,
                until_ms: window.until_ms,
            },
            None => Self::FixedBounds {
                since_ms: window.since_ms,
                until_ms: window.until_ms,
            },
        }
    }
}

#[derive(Debug)]
pub(super) struct CachedWindowSnapshot {
    pub(super) window: DashboardTimeWindow,
    pub(super) sessions: Vec<Arc<AnalyzedSession>>,
    pub(super) skipped_files: Vec<SkippedTranscriptFile>,
    pub(super) progress: ScanProgress,
    pub(super) walk_ms: f64,
    pub(super) parse_ms: f64,
    pub(super) corpus_gen: AtomicU64,
    pub(super) last_used: AtomicU64,
}

pub(super) fn snap_from_refresh(
    window: DashboardTimeWindow,
    result: CorpusRefreshResult,
    corpus_gen: u64,
    last_used: u64,
) -> Arc<CachedWindowSnapshot> {
    Arc::new(CachedWindowSnapshot {
        window,
        sessions: result.sessions,
        skipped_files: result.skipped_files,
        progress: result.progress,
        walk_ms: result.walk_ms,
        parse_ms: result.parse_ms,
        corpus_gen: AtomicU64::new(corpus_gen),
        last_used: AtomicU64::new(last_used),
    })
}

/// Fast equality check between a previously published window view and a freshly materialized
/// `(sessions, skipped_files)` pair, short-circuiting via `Arc::ptr_eq` when shared sessions
/// were reused directly from [`super::super::ledger::TranscriptCorpusCache`].
pub(super) fn window_snapshot_unchanged(
    prev: &CachedWindowSnapshot,
    sessions: &[Arc<AnalyzedSession>],
    skipped_files: &[SkippedTranscriptFile],
) -> bool {
    if prev.sessions.len() != sessions.len() || prev.skipped_files != skipped_files {
        return false;
    }
    prev.sessions
        .iter()
        .zip(sessions.iter())
        .all(|(a, b)| Arc::ptr_eq(a, b) || **a == **b)
}

/// Bounded LRU store of active materialized dashboard window views (`Arc<CachedWindowSnapshot>`).
///
/// Owns its capacity limit and pinned `initial_key` so callers cannot pass inconsistent eviction
/// bounds. All views share `Arc<AnalyzedSession>` instances backed by the server's single
/// [`super::super::ledger::TranscriptCorpusCache`], so evicting a view drops only its pointer list
/// while preserving parsed file entries in the shared corpus cache.
#[derive(Debug)]
pub(super) struct WindowViewStore {
    initial_key: WindowCacheKey,
    max_windows: usize,
    views: Vec<(WindowCacheKey, Arc<CachedWindowSnapshot>)>,
}

impl WindowViewStore {
    pub(super) fn new(initial_key: WindowCacheKey, max_windows: usize) -> Self {
        Self {
            initial_key,
            max_windows,
            views: Vec::with_capacity(max_windows),
        }
    }

    pub(super) fn get(&self, key: WindowCacheKey) -> Option<Arc<CachedWindowSnapshot>> {
        self.views
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, snap)| Arc::clone(snap))
    }

    pub(super) fn active_views(&self) -> Vec<(WindowCacheKey, Arc<CachedWindowSnapshot>)> {
        self.views
            .iter()
            .map(|(k, snap)| (*k, Arc::clone(snap)))
            .collect()
    }

    #[cfg(test)]
    pub(super) const fn len(&self) -> usize {
        self.views.len()
    }

    /// Insert or replace `key`, evicting the least-recently-used non-initial view when full.
    /// Returns `true` if another window view was evicted.
    pub(super) fn upsert(&mut self, key: WindowCacheKey, snap: Arc<CachedWindowSnapshot>) -> bool {
        if let Some((_, existing)) = self.views.iter_mut().find(|(k, _)| *k == key) {
            *existing = snap;
            return false;
        }
        let mut evicted = false;
        while self.views.len() >= self.max_windows {
            let Some(idx) = self
                .views
                .iter()
                .enumerate()
                .filter(|(_, (k, _))| *k != key)
                .min_by_key(|(_, (k, s))| {
                    (*k == self.initial_key, s.last_used.load(Ordering::Relaxed))
                })
                .map(|(i, _)| i)
            else {
                break;
            };
            self.views.swap_remove(idx);
            evicted = true;
        }
        self.views.push((key, snap));
        evicted
    }

    /// Replace an existing slot only if it still holds the exact `prev_snap` instance the watcher
    /// scanned against and its sessions or skipped files actually changed. Returns `true` when updated.
    pub(super) fn replace_if_current(
        &mut self,
        key: WindowCacheKey,
        prev_snap: &Arc<CachedWindowSnapshot>,
        snap: Arc<CachedWindowSnapshot>,
    ) -> bool {
        let Some((_, existing)) = self.views.iter_mut().find(|(k, _)| *k == key) else {
            return false;
        };
        if !Arc::ptr_eq(existing, prev_snap)
            || window_snapshot_unchanged(existing, &snap.sessions, &snap.skipped_files)
        {
            return false;
        }
        *existing = snap;
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SnapshotVersions {
    pub(super) telemetry: u64,
    pub(super) transcript: u64,
    pub(super) transcript_ready: bool,
}

impl SnapshotVersions {
    pub(super) fn to_sse_json(self) -> String {
        format!(
            "{{\"telemetryVersion\":{},\"transcriptVersion\":{},\"transcriptReady\":{}}}",
            self.telemetry, self.transcript, self.transcript_ready
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SnapshotCacheKey {
    pub(super) window_key: WindowCacheKey,
    pub(super) since_ms: Option<i64>,
    pub(super) until_ms: Option<i64>,
    pub(super) versions: SnapshotVersions,
}

struct CachedSerializedJson {
    key: SnapshotCacheKey,
    json: Arc<str>,
    last_used: AtomicU64,
}

/// Bounded LRU cache of zero-copy (`Arc<str>`) serialized unfiltered `/api/v2/snapshot` JSON payloads.
pub(super) struct SnapshotJsonCache {
    initial_key: WindowCacheKey,
    max_windows: usize,
    entries: Vec<CachedSerializedJson>,
}

impl SnapshotJsonCache {
    pub(super) fn new(initial_key: WindowCacheKey, max_windows: usize) -> Self {
        Self {
            initial_key,
            max_windows,
            entries: Vec::with_capacity(max_windows),
        }
    }

    pub(super) fn get(&self, key: SnapshotCacheKey, access_seq: u64) -> Option<Arc<str>> {
        let hit = self.entries.iter().find(|entry| entry.key == key)?;
        hit.last_used.store(access_seq, Ordering::Relaxed);
        Some(Arc::clone(&hit.json))
    }

    pub(super) fn insert(&mut self, key: SnapshotCacheKey, json: Arc<str>, access_seq: u64) {
        self.entries
            .retain(|e| e.key.window_key != key.window_key && e.key.versions == key.versions);
        while self.entries.len() >= self.max_windows {
            let Some((idx, _)) = self.entries.iter().enumerate().min_by_key(|(_, e)| {
                (
                    e.key.window_key == self.initial_key,
                    e.last_used.load(Ordering::Relaxed),
                )
            }) else {
                break;
            };
            self.entries.swap_remove(idx);
        }
        self.entries.push(CachedSerializedJson {
            key,
            json,
            last_used: AtomicU64::new(access_seq),
        });
    }
}
