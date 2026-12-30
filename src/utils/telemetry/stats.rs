//! Per-invocation lock-free metrics accumulator and async/sync scope propagation.

use std::cell::RefCell;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use super::event::TelemetryCacheKind;

/// Lock-free per-invocation metrics accumulator populated by inner tool helpers without
/// altering public tool signatures.
#[derive(Debug, Default)]
pub struct CallStats {
    pub(super) decoded_batch_size: AtomicU32,
    pub(super) unanswered: AtomicU32,
    pub(super) search_failure: std::sync::OnceLock<(&'static str, &'static str)>,
    pub(super) check_failure: std::sync::OnceLock<(&'static str, Option<String>)>,
    pub(super) answer_bytes: std::sync::OnceLock<u64>,
    pub(super) edit_failure: std::sync::OnceLock<&'static str>,
    pub(super) external_input_bytes: AtomicU64,
    pub raw_bytes: AtomicU64,
    pub emitted_bytes: AtomicU64,
    pub spilled_bytes: AtomicU64,
    pub file_index_hits: AtomicU32,
    pub file_index_misses: AtomicU32,
    pub trigram_hits: AtomicU32,
    pub trigram_misses: AtomicU32,
    pub skeleton_hits: AtomicU32,
    pub skeleton_misses: AtomicU32,
    pub concurrency_saved_us: AtomicU64,
    pub verify_us: AtomicU64,
    pub drift_recovered: AtomicU32,
    pub rollback_triggered: AtomicBool,
    pub checks_failed: AtomicU32,
    pub corrupted_args: AtomicBool,
    pub wire_clamped: AtomicBool,
}

tokio::task_local! {
    static ASYNC_CALL_STATS: Arc<CallStats>;
}

thread_local! {
    static SYNC_CALL_STATS: RefCell<Option<Arc<CallStats>>> = const { RefCell::new(None) };
}

/// RAII guard binding an `Arc<CallStats>` to the current synchronous/blocking thread.
pub struct SyncCallStatsGuard {
    prev: Option<Arc<CallStats>>,
}

impl SyncCallStatsGuard {
    #[must_use]
    pub fn enter(stats: Arc<CallStats>) -> Self {
        let prev = SYNC_CALL_STATS.with(|slot| slot.borrow_mut().replace(stats));
        Self { prev }
    }
}

impl Drop for SyncCallStatsGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        let _ = SYNC_CALL_STATS.try_with(|slot| {
            *slot.borrow_mut() = prev;
        });
    }
}

/// Run an async future with an active per-call [`CallStats`] scope.
pub async fn scope_call_stats<F: Future>(stats: Arc<CallStats>, fut: F) -> F::Output {
    ASYNC_CALL_STATS.scope(stats, fut).await
}

/// Run an async future inside the caller's active [`CallStats`] scope when present.
pub async fn scope_optional_call_stats<F: Future>(
    stats: Option<Arc<CallStats>>,
    fut: F,
) -> F::Output {
    match stats {
        Some(s) => scope_call_stats(s, fut).await,
        None => fut.await,
    }
}

/// Run a synchronous closure with `stats` bound on the current thread when present.
pub fn with_sync_call_stats<R>(stats: Option<Arc<CallStats>>, f: impl FnOnce() -> R) -> R {
    let _guard = stats.map(SyncCallStatsGuard::enter);
    f()
}

/// Clone the active [`CallStats`] from either the current Tokio task or sync thread.
#[must_use]
pub fn current_call_stats() -> Option<Arc<CallStats>> {
    if let Ok(stats) = ASYNC_CALL_STATS.try_with(Arc::clone) {
        return Some(stats);
    }
    SYNC_CALL_STATS
        .try_with(|slot| slot.borrow().as_ref().map(Arc::clone))
        .ok()
        .flatten()
}

#[inline]
pub fn record_raw_bytes(bytes: u64) {
    if bytes > 0
        && let Some(stats) = current_call_stats()
    {
        stats.raw_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

/// Record a pre-truncation total raw byte floor without double-counting nested helpers.
#[inline]
pub fn record_raw_bytes_at_least(bytes: u64) {
    if bytes > 0
        && let Some(stats) = current_call_stats()
    {
        stats.raw_bytes.fetch_max(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_emitted_bytes(bytes: u64) {
    if bytes > 0
        && let Some(stats) = current_call_stats()
    {
        stats.emitted_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_spilled_bytes(bytes: u64) {
    if bytes > 0
        && let Some(stats) = current_call_stats()
    {
        stats.spilled_bytes.fetch_add(bytes, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_cache_event(kind: TelemetryCacheKind, hit: bool) {
    if let Some(stats) = current_call_stats() {
        let counter = match (kind, hit) {
            (TelemetryCacheKind::FileIndex, true) => &stats.file_index_hits,
            (TelemetryCacheKind::FileIndex, false) => &stats.file_index_misses,
            (TelemetryCacheKind::Trigram, true) => &stats.trigram_hits,
            (TelemetryCacheKind::Trigram, false) => &stats.trigram_misses,
            (TelemetryCacheKind::Skeleton, true) => &stats.skeleton_hits,
            (TelemetryCacheKind::Skeleton, false) => &stats.skeleton_misses,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_concurrency_saved_us(us: u64) {
    if us > 0
        && let Some(stats) = current_call_stats()
    {
        stats.concurrency_saved_us.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_verify_us(us: u64) {
    if us > 0
        && let Some(stats) = current_call_stats()
    {
        stats.verify_us.fetch_add(us, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_drift_recovered(count: u32) {
    if count > 0
        && let Some(stats) = current_call_stats()
    {
        stats.drift_recovered.fetch_add(count, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_rollback_triggered() {
    if let Some(stats) = current_call_stats() {
        stats.rollback_triggered.store(true, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_checks_failed(count: u32) {
    if count > 0
        && let Some(stats) = current_call_stats()
    {
        stats.checks_failed.fetch_add(count, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_corrupted_args() {
    if let Some(stats) = current_call_stats() {
        stats.corrupted_args.store(true, Ordering::Relaxed);
    }
}

#[inline]
pub fn record_wire_clamped() {
    if let Some(stats) = current_call_stats() {
        stats.wire_clamped.store(true, Ordering::Relaxed);
    }
}

/// Count the input actually consumed, including a BOM or whitespace removed by the parser.
pub(crate) fn record_external_input(bytes: usize) {
    if let Some(stats) = current_call_stats() {
        stats
            .external_input_bytes
            .fetch_add(u64::try_from(bytes).unwrap_or(u64::MAX), Ordering::Relaxed);
    }
}

/// Use the tool's decoded arguments. Re-parsing JSON strings here would duplicate both
/// the allocation and the tool-specific rules for shorthand, aliases and validation.
pub(crate) fn record_batch_size(size: usize) {
    if let Some(stats) = current_call_stats() {
        stats
            .decoded_batch_size
            .store(u32::try_from(size).unwrap_or(u32::MAX), Ordering::Relaxed);
    }
}

pub(crate) fn record_unanswered(count: usize) {
    if let Some(stats) = current_call_stats() {
        stats
            .unanswered
            .store(u32::try_from(count).unwrap_or(u32::MAX), Ordering::Relaxed);
    }
}

// The CLI fails when every query fails at runtime. MCP returns per-query
// diagnostics. Neither surface's status alone identifies a schema rejection.
pub(crate) fn record_search_failure(all_rejected: bool, reason: &'static str) {
    if let Some(stats) = current_call_stats() {
        let code = if all_rejected {
            "protocol_error"
        } else {
            "tool_error"
        };
        let _ = stats.search_failure.set((code, reason));
    }
}

pub(crate) fn record_answer_bytes(bytes: usize) {
    if let Some(stats) = current_call_stats() {
        let _ = stats
            .answer_bytes
            .set(u64::try_from(bytes).unwrap_or(u64::MAX));
    }
}

pub(crate) fn record_edit_failure(code: &'static str) {
    if let Some(stats) = current_call_stats() {
        let _ = stats.edit_failure.set(code);
    }
}

pub(crate) fn record_check_failures(
    count: usize,
    timed_out: bool,
    unavailable: bool,
    summary: Option<String>,
) {
    if count == 0 {
        return;
    }
    record_checks_failed(u32::try_from(count).unwrap_or(u32::MAX));
    if let Some(stats) = current_call_stats() {
        let code = if timed_out {
            "timeout"
        } else if unavailable {
            "tool_error"
        } else {
            "non_zero_exit"
        };
        let _ = stats.check_failure.set((code, summary));
    }
}
