//! Port of `src/benchmark-core.ts`.
//!
//! Offline Antigravity transcript JSONL parsing, tool/CLI call classification,
//! logical-op packing metrics, cache-miss attribution, diagnostics, and markdown formatters.

#![forbid(unsafe_code)]

mod analyze;
mod analyze_helpers;
mod cache_misses;
mod cli_hook;
mod cli_ops;
mod cli_parse;
mod discover;
mod incremental;
mod ledger;
mod markdown;
mod session_identity;
mod shell;
mod transcript;
mod transcript_slim;
mod types;

pub use analyze::{analyze_single_session, analyze_transcript_sessions};
pub use analyze_helpers::{evaluate_benchmark_diagnostics, format_diagnostics_markdown};
pub(crate) use cli_parse::{
    EnvHomeOverride, EnvVarState, HookDirOperand, extract_guaranteed_agy_fast_cli_invocation,
};
pub use discover::collect_transcript_files;
pub(crate) use discover::{collect_transcript_files_with_real_paths, is_brain_child_dir_skipped};
pub(crate) use incremental::{
    IncrementalFileState, IncrementalLoadOptions, IncrementalLoadOutput, RACY_WINDOW,
    age_at_least_ns, age_within_ns, file_identity, load_or_update_transcript_file,
    system_time_to_epoch_ns,
};
pub use incremental::{IncrementalParseStats, IncrementalTranscriptCache};
pub use ledger::{
    AGY_FAST_TOOL_ORDER, AnalyzedSession, ModelTransitionRecord, SessionBenchAccum,
    SubagentSpawnRecord, TurnTokenRecord, build_usage_split_from_analyzed,
    build_usage_split_from_benches, build_usage_split_from_refs, classify_transcript_surface,
    filter_session_bench_for_model, intern_model_str, merge_session_bench, redact_session_id,
};
pub use markdown::{format_compare_markdown, format_metrics_markdown, format_usage_split_markdown};
pub use session_identity::{classify_session_kind, filter_steps_by_time, session_uses_agy_fast};
pub(crate) use shell::count_readonly_searches;

#[must_use]
pub(crate) fn is_agy_fast_cli_command(cmd: &str) -> bool {
    cli_parse::extract_agy_fast_cli_invocation(cmd).is_some()
}

pub use transcript::{
    AnalyzedFileOutcome, analyze_paths, analyze_paths_by_usage, load_sessions_from_files,
    load_single_analyzed_file, load_transcript_jsonl, load_transcript_jsonl_file,
    parse_transcript_jsonl, parse_transcript_jsonl_file,
};
pub use types::{
    AnalyzeOptions, BenchmarkDiagnostic, BenchmarkMetrics, CacheMissAttribution, CompareLabels,
    LoadedSession, SessionIdentity, SessionKind, SkippedTranscriptFile, TranscriptMedia,
    TranscriptStep, TranscriptToolCall, UsageSplitBucket, UsageSplitByKind, UsageSplitMetrics,
    parse_time_ms,
};

#[cfg(test)]
mod tests {
    use std::fs;

    use super::analyze_helpers::round2;
    use super::cli_ops::count_cli_logical_ops;
    use super::cli_parse::extract_agy_fast_cli_invocation;
    use super::markdown::format_delta;
    use super::shell::{count_readonly_searches, is_readonly_search_shell};
    use super::transcript::load_transcript_jsonl_file_detailed;
    use super::types::{MAX_TRANSCRIPT_LINE_BYTES, value_to_non_neg_f64};
    use super::*;

    #[test]
    fn analyzes_basic_jsonl_session() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = dir.path().join("transcript.jsonl");
        let content = [
            r#"{"step_index":0,"type":"SYSTEM_MESSAGE","content":"[agy-fast startup snapshot]","created_at":"2026-11-19T10:00:00.000Z"}"#,
            r#"{"step_index":1,"type":"USER_INPUT","content":"<USER_REQUEST>hi</USER_REQUEST>","created_at":"2026-11-19T10:00:01.000Z"}"#,
            r#"{"step_index":2,"type":"PLANNER_RESPONSE","created_at":"2026-11-19T10:00:02.000Z","input_tokens":5000,"cache_read_tokens":15000,"output_tokens":300,"tool_calls":[{"id":"c1","name":"mcp_agy-fast_fast_batch_search","args":{"queries":[{"type":"text","pattern":"foo"},{"type":"text","pattern":"bar"}]}}]}"#,
            r#"{"step_index":3,"type":"GENERIC","tool_call_id":"c1","created_at":"2026-11-19T10:00:05.000Z","content":"ok"}"#,
        ]
        .join("\n");
        fs::write(&file, content).map_err(|e| e.to_string())?;

        let mut opts = AnalyzeOptions::default();
        let metrics = analyze_paths(&[dir.path().to_string_lossy().into_owned()], &mut opts)?;
        assert_eq!(metrics.sessions, 1);
        assert_eq!(metrics.sessions_with_agy_fast, 1);
        assert_eq!(metrics.sessions_with_snapshot, 1);
        assert_eq!(metrics.agy_eager_calls, 1);
        assert_eq!(metrics.agy_fast_logical_ops, 2);
        assert_eq!(metrics.total_logical_ops, 2);
        assert!(format_metrics_markdown(&metrics).contains("# agy-fast Transcript Benchmark"));

        let split =
            analyze_paths_by_usage(&[dir.path().to_string_lossy().into_owned()], &mut opts)?;
        assert_eq!(split.with_agy_fast.sessions, 1);
        assert_eq!(split.without_agy_fast.sessions, 0);
        assert!(format_usage_split_markdown(&split).contains("# agy-fast Usage Split Benchmark"));
        assert!(
            format_compare_markdown(&metrics, &metrics, &CompareLabels::default()).contains("0.0%")
        );
        Ok(())
    }

    #[test]
    fn readonly_shell_and_cli_detection() {
        assert!(is_readonly_search_shell(
            "rg foo src/ | head -n 20 2>/dev/null"
        ));
        assert!(!is_readonly_search_shell("sed -i 's/a/b/' file.txt"));
        assert!(!is_readonly_search_shell("rg foo > out.txt"));
        for (script, searches) in [
            ("rg foo src/ | head -n 20 2>/dev/null", 1),
            ("cd src && rg foo | sort |\n uniq", 1),
            ("rg a; rg b", 2),
            ("rg a | head || rg b | head", 2),
            ("echo x | cat a", 1),
            ("rg a; cargo test", 0),
            ("echo only", 0),
            ("", 0),
        ] {
            assert_eq!(count_readonly_searches(script), searches, "{script:?}");
        }

        let inv =
            extract_agy_fast_cli_invocation("agy-fast-mcp --cli search --text foo --text bar");
        assert!(inv.is_some());
        if let Some(i) = inv {
            assert_eq!(i.tool, "batch_search");
            assert_eq!(count_cli_logical_ops(&i, None), 2);
        }
    }

    #[test]
    fn cli_pack_counts_one_query_and_help_is_not_a_tool_call() {
        let pack = extract_agy_fast_cli_invocation("agy-fast-mcp --cli pack one two --path src");
        assert_eq!(pack.as_ref().map(|inv| inv.tool), Some("read_slices"));
        assert_eq!(
            pack.as_ref().map(|inv| count_cli_logical_ops(inv, None)),
            Some(1)
        );
        let slice =
            extract_agy_fast_cli_invocation("agy-fast-mcp --cli slice --pack query --path src");
        assert_eq!(
            slice.as_ref().map(|inv| count_cli_logical_ops(inv, None)),
            Some(1)
        );
        let named = extract_agy_fast_cli_invocation(
            "agy-fast-mcp --cli slice file.rs:1-2 --delta --session demo",
        );
        assert_eq!(
            named.as_ref().map(|inv| count_cli_logical_ops(inv, None)),
            Some(1)
        );
        for command in [
            "env --help agy-fast-mcp --cli search --text x",
            "npx --version agy-fast-mcp --cli search --text x",
            "npx -v agy-fast-mcp --cli search --text x",
            "npx -h agy-fast-mcp --cli search --text x",
            "node --help mcp-server.mjs --cli search --text x",
        ] {
            assert!(
                extract_agy_fast_cli_invocation(command).is_none(),
                "{command}"
            );
        }
        for query in ["'a>b'", r"a\>b"] {
            let cmd = format!("agy-fast-mcp --cli search --text {query} 2>log");
            let parsed = extract_agy_fast_cli_invocation(&cmd);
            assert_eq!(
                parsed.map(|inv| inv.args),
                Some(vec!["--text".to_string(), "a>b".to_string()])
            );
        }
        for args in [
            "--help",
            "-h",
            "--help>usage.txt",
            "-h>> usage",
            "--help&>file",
        ] {
            assert!(
                extract_agy_fast_cli_invocation(&format!("agy-fast-mcp --cli search {args}"))
                    .is_none()
            );
        }
    }

    #[test]
    fn skips_oversized_jsonl_line_without_aborting_file() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let file = dir.path().join("oversized.jsonl");
        let oversized = "x".repeat(MAX_TRANSCRIPT_LINE_BYTES + 128);
        let valid = r#"{"step_index":0,"type":"PLANNER_RESPONSE","model":"gemini-4-neon-xhigh","input_tokens":10}"#;
        fs::write(&file, format!("{oversized}\n{valid}\n")).map_err(|e| e.to_string())?;

        let (session, malformed) =
            load_transcript_jsonl_file_detailed(&file).map_err(|e| e.to_string())?;
        assert_eq!(malformed, 1);
        assert_eq!(session.steps.len(), 1);
        assert_eq!(session.identity.startup_model, None);
        Ok(())
    }

    #[test]
    fn guards_non_finite_and_extreme_metric_floats() {
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!(1e20))).to_bits(),
            1e15_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!("NaN"))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!("inf"))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(
            value_to_non_neg_f64(Some(&serde_json::json!(-5.0))).to_bits(),
            0.0_f64.to_bits()
        );
        assert_eq!(round2(f64::NAN).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round2(f64::INFINITY).to_bits(), 0.0_f64.to_bits());
        assert_eq!(round2(f64::MAX).to_bits(), 0.0_f64.to_bits());
        assert!((round2(1.236) - 1.24).abs() < 1e-12);
        assert_eq!(format_delta(f64::NAN, 10.0), "n/a");
        assert_eq!(format_delta(10.0, f64::INFINITY), "n/a");
        assert_eq!(format_delta(f64::MIN_POSITIVE, f64::MAX), "n/a");
    }

    #[cfg(unix)]
    #[test]
    fn walk_confines_symlinks_to_input_root() -> Result<(), String> {
        let outer = tempfile::tempdir().map_err(|e| e.to_string())?;
        let root = outer.path().join("root");
        let sub = root.join("sub");
        let outside = outer.path().join("outside");
        fs::create_dir_all(&sub).map_err(|e| e.to_string())?;
        fs::create_dir_all(&outside).map_err(|e| e.to_string())?;

        let inside_file = sub.join("transcript.jsonl");
        let outside_file = outside.join("secret.jsonl");
        fs::write(&inside_file, "{}\n").map_err(|e| e.to_string())?;
        fs::write(&outside_file, "{}\n").map_err(|e| e.to_string())?;

        std::os::unix::fs::symlink(&outside_file, root.join("escape.jsonl"))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&outside, root.join("escape_dir")).map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(root.join("missing.jsonl"), root.join("broken.jsonl"))
            .map_err(|e| e.to_string())?;
        std::os::unix::fs::symlink(&inside_file, root.join("inside_link.jsonl"))
            .map_err(|e| e.to_string())?;

        let mut skipped = Vec::new();
        let found = collect_transcript_files(&[root.to_string_lossy().into_owned()], &mut skipped);
        assert_eq!(found.len(), 1);
        assert!(!found.iter().any(|p| p.contains("escape")));
        assert!(!found.iter().any(|p| p.contains("secret")));
        Ok(())
    }
}
