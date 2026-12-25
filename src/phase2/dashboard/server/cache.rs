//! Window cache keys, cached snapshots, and serialized JSON cache entries for [`super::DashboardServer`].

#![forbid(unsafe_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::phase2::benchmark::{AnalyzedSession, SkippedTranscriptFile};

use super::super::DashboardTimeWindow;
use super::super::ledger::{CorpusRefreshResult, ScanProgress, TranscriptCorpusCache};

/// Logical cache slot key for a dashboard time window.
///
/// Relative windows (`?days=N`) share one slot per `(days, until_ms)` regardless of
/// minute-bucket rollover so rolling refreshes reuse the same [`TranscriptCorpusCache`]
/// monotonically instead of allocating duplicate caches and evicting sibling windows.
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

#[derive(Debug, Clone)]
pub(super) struct CachedWindowSnapshot {
    pub(super) window: DashboardTimeWindow,
    pub(super) sessions: Vec<Arc<AnalyzedSession>>,
    pub(super) skipped_files: Vec<SkippedTranscriptFile>,
    pub(super) progress: ScanProgress,
    pub(super) walk_ms: f64,
    pub(super) parse_ms: f64,
    pub(super) last_used: Arc<AtomicU64>,
}

pub(super) struct WindowCacheEntry {
    pub(super) window: DashboardTimeWindow,
    pub(super) cache: TranscriptCorpusCache,
    pub(super) last_used: Arc<AtomicU64>,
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

pub(super) struct CachedSerializedJson {
    pub(super) key: SnapshotCacheKey,
    pub(super) json: String,
    pub(super) last_used: AtomicU64,
}

pub(super) fn cache_entry_for(
    caches: &mut Vec<(WindowCacheKey, WindowCacheEntry)>,
    key: WindowCacheKey,
    window: DashboardTimeWindow,
    seq: u64,
) -> &mut WindowCacheEntry {
    let pos = if let Some(p) = caches.iter().position(|(k, _)| *k == key) {
        p
    } else {
        caches.push((
            key,
            WindowCacheEntry {
                window,
                cache: TranscriptCorpusCache::new(),
                last_used: Arc::new(AtomicU64::new(seq)),
            },
        ));
        caches.len() - 1
    };
    let entry = &mut caches[pos].1;
    entry.window = window;
    entry.last_used.store(seq, Ordering::Relaxed);
    entry
}

pub(super) fn snap_from_refresh(
    window: DashboardTimeWindow,
    result: CorpusRefreshResult,
    last_used: Arc<AtomicU64>,
) -> Arc<CachedWindowSnapshot> {
    Arc::new(CachedWindowSnapshot {
        window,
        sessions: result.sessions,
        skipped_files: result.skipped_files,
        progress: result.progress,
        walk_ms: result.walk_ms,
        parse_ms: result.parse_ms,
        last_used,
    })
}

pub(super) fn upsert_window(
    list: &mut Vec<(WindowCacheKey, Arc<CachedWindowSnapshot>)>,
    key: WindowCacheKey,
    snap: Arc<CachedWindowSnapshot>,
) {
    if let Some((_, existing)) = list.iter_mut().find(|(k, _)| *k == key) {
        *existing = snap;
    } else {
        list.push((key, snap));
    }
}

pub(super) fn find_window(
    list: &[(WindowCacheKey, Arc<CachedWindowSnapshot>)],
    key: WindowCacheKey,
) -> Option<Arc<CachedWindowSnapshot>> {
    list.iter()
        .find(|(k, _)| *k == key)
        .map(|(_, snap)| Arc::clone(snap))
}
