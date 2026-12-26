//! Per-file span-aware transcript cache entry and bounded straddling-window slice state machine.

#![forbid(unsafe_code)]

use std::sync::Arc;

use crate::phase2::benchmark::AnalyzedSession;

use super::super::DashboardTimeWindow;

/// Bounded per-file cache of window-specific slices for straddling or undated-step transcripts.
const MAX_ENTRY_SLICES: usize = 4;

#[derive(Debug, Clone, PartialEq)]
pub(super) enum CachedOutcome {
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
pub(super) struct ParsedRecord {
    pub(super) outcome: CachedOutcome,
    pub(super) file_span_ms: Option<(i64, i64)>,
    pub(super) kept_min_ts_ms: Option<i64>,
    pub(super) covers_whole_file: bool,
    pub(super) fast_skipped_before_since: bool,
    pub(super) settled: bool,
}

#[derive(Debug, Clone)]
pub(super) struct CachedTranscriptEntry {
    file_len: u64,
    mtime_ns: Option<i128>,
    file_id: (u64, u64),
    /// True only when the file was read at least `RACY_WINDOW` after its mtime.
    settled: bool,
    /// Epoch of the latest parse that populated this entry, allowing multiple windows in one
    /// watcher tick to share a single parse of an actively written (`!settled`) file.
    last_parsed_epoch: u64,
    /// Earliest `since_ms` for which a bounded scan or `may_reach_window_handle` proved this file
    /// yields `Empty` for any window with `req_since >= fast_empty_since_ms`.
    fast_empty_since_ms: Option<i64>,
    /// Whole-file `[min_ts, max_ts]` across all valid steps when every step has an absolute timestamp.
    file_span_ms: Option<(i64, i64)>,
    /// Whole-file outcome (zero valid steps dropped). `Some(Empty)` means zero `PLANNER_RESPONSE`
    /// steps exist for any window; `Some(Session)` is reusable for any window covering
    /// `file_span_ms`, or for unbounded `(None, None)` when `file_span_ms` is `None`.
    full_outcome: Option<CachedOutcome>,
    /// Window-specific slices for straddling or undated-step transcripts (empty for >99% of files).
    slices: Vec<WindowSliceEntry>,
}

impl CachedTranscriptEntry {
    pub(super) fn new(file_len: u64, mtime_ns: Option<i128>, file_id: (u64, u64)) -> Self {
        Self {
            file_len,
            mtime_ns,
            file_id,
            settled: false,
            last_parsed_epoch: 0,
            fast_empty_since_ms: None,
            file_span_ms: None,
            full_outcome: None,
            slices: Vec::new(),
        }
    }

    pub(super) const fn is_settled(&self) -> bool {
        self.settled
    }

    pub(super) fn matches_meta(
        &self,
        file_len: u64,
        mtime_ns: Option<i128>,
        file_id: (u64, u64),
    ) -> bool {
        self.file_len == file_len && self.mtime_ns == mtime_ns && self.file_id == file_id
    }

    pub(super) fn can_trust(&self, reuse_epoch: Option<u64>) -> bool {
        self.settled || reuse_epoch.is_some_and(|epoch| epoch == self.last_parsed_epoch)
    }

    pub(super) fn resolve_for_window(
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
    pub(super) fn resolve_for_window_unchecked(
        &self,
        window: DashboardTimeWindow,
    ) -> Option<CachedOutcome> {
        if matches!(self.full_outcome, Some(CachedOutcome::Empty)) {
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

    pub(super) fn record_parse(
        &mut self,
        window: DashboardTimeWindow,
        parsed: ParsedRecord,
        epoch: u64,
    ) {
        if parsed.settled && !self.settled {
            // A settled read supersedes any state learned from an earlier unsettled read.
            self.fast_empty_since_ms = None;
            self.file_span_ms = None;
            self.full_outcome = None;
            self.slices.clear();
        }
        self.settled = parsed.settled;
        self.last_parsed_epoch = epoch;

        if parsed.covers_whole_file {
            self.file_span_ms = parsed.file_span_ms.or(self.file_span_ms);
            if matches!(parsed.outcome, CachedOutcome::Empty) {
                self.fast_empty_since_ms = None;
                self.full_outcome = Some(CachedOutcome::Empty);
                self.slices.clear();
                return;
            }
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
