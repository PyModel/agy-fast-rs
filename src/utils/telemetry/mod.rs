//! Zero-network local telemetry flight recorder for `agy-fast-rs`.
//!
//! Captures speed, token/byte compression savings, cache hit rates, batching efficiency,
//! and structured error diagnostics across MCP, `--cli`, and `session-start` invocations
//! with strict `0o700` local-only storage, secret redaction, bounded disk rotation, and
//! strictly fail-open execution.

pub mod attribution;
mod compact;
mod config;
pub mod connections;
mod diagnostics;
mod event;
mod ledger;
mod recorder;
pub mod redact;
mod stats;
pub mod storage;
mod warning;
pub mod writer;

pub use attribution::{
    EventAttribution, ParsedModelId, ReasoningEffort, TraceContext, canonical_model_label,
    hash_session_key, model_matches_filter, parse_model_id, parse_traceparent, sanitize_model_name,
};
pub use compact::prune_legacy_telemetry;
pub(crate) use config::Consent;
pub use config::{
    flush_on_shutdown, is_telemetry_enabled, parse_telemetry_bool_value, parse_telemetry_flag_str,
};
pub use event::{
    GAP_MARKER_TOOL, HOOK_ATTRIBUTION_TOOL, HookOutcome, TELEMETRY_SCHEMA_VERSION,
    TelemetryCacheKind, TelemetryEvent, TelemetrySurface, build_event, estimate_json_map_bytes,
    estimate_tokens_from_bytes, extract_batch_size,
};
pub(crate) use event::{default_batch_size, is_false, is_zero_u32, valid_session_key};
pub use redact::{classify_error, hash_workspace, sanitize_diagnostic_summary};
pub(crate) use redact::{key_follows, scrub_command_output, scrub_secrets};
pub use stats::{
    CallStats, SyncCallStatsGuard, current_call_stats, record_cache_event, record_checks_failed,
    record_concurrency_saved_us, record_corrupted_args, record_drift_recovered,
    record_emitted_bytes, record_raw_bytes, record_raw_bytes_at_least, record_rollback_triggered,
    record_spilled_bytes, record_verify_us, record_wire_clamped, scope_call_stats,
    scope_optional_call_stats, with_sync_call_stats,
};
pub(crate) use stats::{
    record_answer_bytes, record_batch_size, record_check_failures, record_edit_failure,
    record_external_input, record_search_failure, record_unanswered,
};
pub use storage::{
    ACTIVE_SEGMENT_NAME, DEFAULT_MAX_AGE_MS, DEFAULT_MAX_SEGMENT_BYTES, DEFAULT_MAX_SEGMENTS,
    HOOK_ATTRIBUTION_SEGMENT_NAME, MAX_EVENT_LINE_BYTES, PruneReport, ReadEventsResult,
    RotationPolicy, TelemetryPaths, append_hook_attribution_strict, append_line_strict,
    is_telemetry_segment_name, prune_telemetry, read_events, resolve_telemetry_paths,
    serialize_event_bounded,
};
pub use writer::{
    close_background, dropped_event_count, enqueue_mcp_event, flush_background, write_oneshot_event,
};
