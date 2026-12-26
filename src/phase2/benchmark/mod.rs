//! Port of `src/benchmark.ts` and `src/utils/benchmark-cli-helpers.ts`.
//!
//! Offline transcript benchmark CLI, time-window parsing, local Antigravity brain directory
//! discovery, zero-session hints, and skipped-file warnings.

#![forbid(unsafe_code)]

mod cli;
pub mod core;
pub mod stress;
pub mod suggest;
mod time_filter;

pub use self::cli::run_benchmark_cli;
pub use self::core::{
    AGY_FAST_TOOL_ORDER, AnalyzeOptions, AnalyzedFileOutcome, AnalyzedSession, BenchmarkDiagnostic,
    BenchmarkMetrics, CacheMissAttribution, CompareLabels, IncrementalParseStats,
    IncrementalTranscriptCache, LoadedSession, ModelTransitionRecord, SessionBenchAccum,
    SessionKind, SkippedTranscriptFile, SubagentSpawnRecord, TranscriptStep, TranscriptToolCall,
    TurnTokenRecord, UsageSplitBucket, UsageSplitMetrics, analyze_paths, analyze_paths_by_usage,
    analyze_single_session, analyze_transcript_sessions, build_usage_split_from_analyzed,
    build_usage_split_from_benches, build_usage_split_from_refs, classify_session_kind,
    classify_transcript_surface, collect_transcript_files, evaluate_benchmark_diagnostics,
    filter_session_bench_for_model, filter_steps_by_time, format_compare_markdown,
    format_diagnostics_markdown, format_metrics_markdown, format_usage_split_markdown,
    intern_model_str, load_sessions_from_files, load_single_analyzed_file, load_transcript_jsonl,
    load_transcript_jsonl_file, merge_session_bench, parse_time_ms, parse_transcript_jsonl,
    parse_transcript_jsonl_file, redact_session_id, session_uses_agy_fast,
};
pub(crate) use self::core::{
    IncrementalFileState, IncrementalLoadOptions, IncrementalLoadOutput, RACY_WINDOW,
    age_at_least_ns, age_within_ns, collect_transcript_files_with_real_paths, file_identity,
    is_brain_child_dir_skipped, load_or_update_transcript_file, system_time_to_epoch_ns,
};
pub(crate) use self::time_filter::parse_iso_timestamp_ms;
pub use self::time_filter::{
    AnalyzeZeroSessionHintOptions, EnvMap, MAX_DAYS_VALUE, MAX_RELATIVE_TIME_VALUE,
    ParseTimeFilterOptions, SurfaceBrainDirsResult, SurfacesZeroSessionHintOptions,
    discover_local_brain_dirs, expand_home_path, format_analyze_zero_session_hint,
    format_skipped_files_warning, format_surfaces_zero_session_hint, has_unsafe_control_chars,
    is_permission_denied_skipped, parse_positive_int, parse_time_filter,
    resolve_surface_brain_dirs,
};

#[cfg(test)]
mod tests {
    use jiff::Timestamp;
    use jiff::civil::DateTime;
    use jiff::tz::TimeZone;

    use super::*;

    #[test]
    fn parse_time_filter_handles_relative_and_iso() {
        let now = 1_700_000_000_000i64;
        assert_eq!(
            parse_time_filter(
                "now",
                ParseTimeFilterOptions {
                    end_of_day_if_date_only: false,
                    now_ms: Some(now),
                }
            ),
            Some(now)
        );
        assert_eq!(
            parse_time_filter(
                "7d",
                ParseTimeFilterOptions {
                    end_of_day_if_date_only: false,
                    now_ms: Some(now),
                }
            ),
            Some(now - 7 * 86_400_000)
        );
        assert!(
            parse_time_filter(
                "2026-02-30",
                ParseTimeFilterOptions {
                    end_of_day_if_date_only: false,
                    now_ms: Some(now),
                }
            )
            .is_none()
        );
        let start = parse_time_filter(
            "2026-11-19",
            ParseTimeFilterOptions {
                end_of_day_if_date_only: false,
                now_ms: Some(now),
            },
        );
        let end = parse_time_filter(
            "2026-11-19",
            ParseTimeFilterOptions {
                end_of_day_if_date_only: true,
                now_ms: Some(now),
            },
        );
        assert!(start.is_some() && end.is_some() && end > start);
    }

    #[test]
    fn zero_session_and_skipped_warnings() {
        let targets = vec!["/tmp/a".to_string()];
        let hint = format_analyze_zero_session_hint(&AnalyzeZeroSessionHintOptions {
            targets: &targets,
            is_local: false,
            has_time_filter: true,
        });
        assert!(hint.contains("/tmp/a"));
        assert!(hint.contains("Active time filter"));

        let skipped = vec![SkippedTranscriptFile {
            path: "/tmp/blocked.jsonl".to_string(),
            reason: "EACCES: permission denied".to_string(),
            code: Some("EACCES".to_string()),
        }];
        let warn = format_skipped_files_warning(&skipped);
        assert!(warn.as_deref().is_some_and(|w| w.contains("EACCES")));
    }

    #[test]
    fn dst_spring_forward_and_fall_back_match_js_compatible() {
        let Ok(tz) = TimeZone::get("America/New_York") else {
            return;
        };
        let Ok(gap) = DateTime::new(2026, 3, 8, 2, 30, 0, 0) else {
            return;
        };
        let Ok(fold) = DateTime::new(2026, 11, 1, 1, 30, 0, 0) else {
            return;
        };
        let gap_ms = tz.to_timestamp(gap).ok().map(Timestamp::as_millisecond);
        let fold_ms = tz.to_timestamp(fold).ok().map(Timestamp::as_millisecond);
        let want_gap = "2026-03-08T07:30:00Z"
            .parse::<Timestamp>()
            .ok()
            .map(Timestamp::as_millisecond);
        let want_fold = "2026-11-01T05:30:00Z"
            .parse::<Timestamp>()
            .ok()
            .map(Timestamp::as_millisecond);
        assert_eq!(gap_ms, want_gap);
        assert_eq!(fold_ms, want_fold);

        // Exercise agy-fast's own parse_time_filter across both DST boundary dates.
        let spring_start = parse_time_filter("2026-03-08", ParseTimeFilterOptions::default());
        let spring_end = parse_time_filter(
            "2026-03-08",
            ParseTimeFilterOptions {
                end_of_day_if_date_only: true,
                now_ms: None,
            },
        );
        assert!(spring_start.is_some());
        assert!(spring_end > spring_start);
        let fall_start = parse_time_filter("2026-11-01", ParseTimeFilterOptions::default());
        let fall_end = parse_time_filter(
            "2026-11-01",
            ParseTimeFilterOptions {
                end_of_day_if_date_only: true,
                now_ms: None,
            },
        );
        assert!(fall_start.is_some());
        assert!(fall_end > fall_start);
    }
}
