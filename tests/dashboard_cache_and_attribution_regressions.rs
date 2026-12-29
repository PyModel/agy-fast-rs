//! Regression tests for live v0.12.0 dashboard memory/interning, hook attribution hardening,
//! and CLI Markdown attribution rendering (`D2`–`D4`).

#![forbid(unsafe_code)]

use std::fs::{self, File};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use agy_fast::phase2::benchmark::{
    AnalyzedFileOutcome, ParseTimeFilterOptions, TurnTokenRecord, intern_model_str,
    load_single_analyzed_file, load_transcript_jsonl_file, parse_time_filter, parse_time_ms,
};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, ScanProgress, StageTimings, TranscriptStatus, build_dashboard_snapshot,
};
use agy_fast::phase2::telemetry::cli::format_summary_markdown;
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, aggregate_events,
};
use agy_fast::utils::telemetry::{
    CallStats, EventAttribution, ReadEventsResult, TelemetryEvent, TelemetryPaths,
    TelemetrySurface, build_event,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn d2_turn_token_record_interns_model_strings_and_preserves_wire_json() -> TestResult {
    let a = intern_model_str("gemini-4-neon-xhigh");
    let b = intern_model_str("gemini-4-neon-xhigh");
    assert!(
        Arc::ptr_eq(&a, &b),
        "identical model names must share one Arc<str> allocation"
    );

    let rec = TurnTokenRecord {
        ts_ms: Some(1_797_681_600_000),
        model: Arc::clone(&a),
        input_tokens: 1200,
        cache_read_tokens: 4800,
        output_tokens: 150,
        estimated_thinking_tokens: 0,
        context_tokens: 6000,
        agy_fast_calls: 2,
        agy_fast_logical_ops: 6,
        total_logical_ops: 6,
        cache_miss: false,
        agy_fast_tool_calls: [2, 0, 0, 0, 0],
        mid_turn_model_switch: false,
    };

    let json = serde_json::to_string(&rec)?;
    assert!(
        json.contains(r#""model":"gemini-4-neon-xhigh""#),
        "JSON wire format must remain a plain string: {json}"
    );
    let decoded: TurnTokenRecord = serde_json::from_str(&json)?;
    assert_eq!(decoded, rec);
    assert!(
        Arc::ptr_eq(&decoded.model, &a),
        "deserialized TurnTokenRecord should reuse the interned Arc<str>"
    );
    Ok(())
}

#[test]
fn d3_hook_attributions_sanitize_models_canonicalize_case_and_allowlist_tools() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = dir.path();

    let mut direct_upper = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        ws,
        1_200,
        2,
        100,
        50,
        "ok",
        false,
        &CallStats::default(),
    );
    direct_upper.model = Some("Gemini-4-Neon-XHigh".to_owned());
    direct_upper.effort = Some("xhigh".to_owned());

    let mut direct_lower = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        ws,
        1_000,
        1,
        80,
        40,
        "ok",
        false,
        &CallStats::default(),
    );
    direct_lower.model = Some("gemini-4-neon-xhigh".to_owned());
    direct_lower.effort = Some("xhigh".to_owned());

    let make_hook = |tool: Option<&str>, model: Option<&str>| -> TelemetryEvent {
        let mut ev = TelemetryEvent::hook_attribution(
            ws,
            "batch_search",
            TelemetrySurface::Mcp,
            &EventAttribution::default(),
        );
        ev.observed_tool = tool.map(str::to_owned);
        ev.model = model.map(str::to_owned);
        ev
    };

    let synthetic_key = ["sk-", "proj-", "0123456789abcdef01234567"].concat();
    let synthetic_bearer = ["Bearer ", "eyJhbGciOiJIUzI1NiJ9", ".payload.sig"].concat();
    let hook_attributions = vec![
        // Valid mixed-case canonical models + CLI alias -> must merge cleanly.
        make_hook(Some("batch_search"), Some("Gemini-4-Neon-XHigh")),
        make_hook(Some("search"), Some("gemini-4-neon-xhigh")),
        // Spoofed/untrusted observed_tool -> must map to "unknown", never leak raw tool string.
        make_hook(
            Some("evil_secret_tool_token"),
            Some("gemini-4-hydrogen-high"),
        ),
        // Placeholders, control-char-only, and secret-bearing model strings -> must be rejected.
        make_hook(Some("batch_search"), Some("unknown")),
        make_hook(Some("batch_search"), Some("(unknown)")),
        make_hook(Some("batch_search"), Some("\x07\x1b")),
        make_hook(Some("batch_search"), Some(&synthetic_key)),
        make_hook(Some("batch_search"), Some(&synthetic_bearer)),
    ];

    let read = ReadEventsResult {
        events: vec![direct_upper, direct_lower],
        hook_attributions,
        ..ReadEventsResult::default()
    };

    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.attribution.attributed_calls, 2);
    assert_eq!(
        summary.attribution.by_model.len(),
        1,
        "mixed-case direct models must merge into one canonical lowercase row: {:?}",
        summary.attribution.by_model
    );
    assert_eq!(summary.attribution.by_model[0].model, "gemini-4-neon-xhigh");
    assert_eq!(summary.attribution.by_model[0].calls, 2);

    assert_eq!(
        summary.attribution.hook_attributed_calls, 3,
        "placeholders and secret-bearing hook models must be rejected: {:?}",
        summary.attribution.by_hook_tool
    );
    assert_eq!(summary.attribution.by_hook_tool.len(), 2);

    let batch_row = summary
        .attribution
        .by_hook_tool
        .iter()
        .find(|r| r.tool == "batch_search")
        .ok_or("missing merged batch_search hook row")?;
    assert_eq!(batch_row.model, "gemini-4-neon-xhigh");
    assert_eq!(batch_row.calls, 2);

    let unknown_tool_row = summary
        .attribution
        .by_hook_tool
        .iter()
        .find(|r| r.tool == "unknown")
        .ok_or("untrusted observed_tool must map to unknown")?;
    assert_eq!(unknown_tool_row.model, "gemini-4-hydrogen-high");
    assert_eq!(unknown_tool_row.calls, 1);

    let json = serde_json::to_string(&summary)?;
    assert!(!json.contains("evil_secret_tool_token"));
    assert!(!json.contains(&synthetic_key));
    assert!(!json.contains(&synthetic_bearer));

    // CLI tool alias filter ("search") must match canonicalized "batch_search" consistently.
    let alias_filtered = aggregate_events(
        &read,
        &TelemetryFilter {
            tool: Some("search".to_owned()),
            ..TelemetryFilter::default()
        },
    );
    assert_eq!(alias_filtered.attribution.attributed_calls, 2);
    assert_eq!(alias_filtered.attribution.hook_attributed_calls, 2);
    assert_eq!(alias_filtered.attribution.by_hook_tool.len(), 1);
    assert_eq!(
        alias_filtered.attribution.by_hook_tool[0].tool,
        "batch_search"
    );

    // Verify full 30-check dashboard conservation holds on the sanitized read.
    let telem = dir.path().join("telemetry");
    let store = SourceEvents {
        source: TelemetrySource {
            label: "test".to_owned(),
            paths: TelemetryPaths {
                cache_dir: dir.path().to_path_buf(),
                strict_dirs: vec![dir.path().to_path_buf(), telem.clone()],
                telemetry_dir: telem,
            },
        },
        read,
    };
    let snap = build_dashboard_snapshot(
        &[store],
        true,
        "test",
        &[],
        &[],
        &DashboardQueryFilter::default(),
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(
        snap.conservation.ok && snap.conservation.drift_count == 0,
        "conservation drift: {:?}",
        snap.conservation.checks
    );
    Ok(())
}

#[test]
fn d4_telemetry_summary_markdown_renders_attribution_only_when_present() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = dir.path();

    // 1) Zero attribution -> output omits ## Attribution cleanly.
    let plain = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        ws,
        900,
        2,
        100,
        50,
        "ok",
        false,
        &CallStats::default(),
    );
    let plain_summary = aggregate_events(
        &ReadEventsResult {
            events: vec![plain],
            ..ReadEventsResult::default()
        },
        &TelemetryFilter::default(),
    );
    let plain_md = format_summary_markdown(&plain_summary, true, "/tmp/telem", &[], &[]);
    assert!(
        !plain_md.contains("## Attribution"),
        "zero-attribution summary should omit attribution section:\n{plain_md}"
    );

    // 2) Direct + hook attribution -> renders concise ## Attribution block.
    let mut attributed = build_event(
        TelemetrySurface::Hook,
        "session_start",
        ws,
        500,
        1,
        10,
        20,
        "ok",
        false,
        &CallStats::default(),
    );
    attributed.model = Some("gemini-4-neon-xhigh".to_owned());
    attributed.effort = Some("xhigh".to_owned());
    attributed.session_key = Some("0123456789abcdef".to_owned());
    attributed.trace_id = Some("0123456789abcdef0123456789abcdef".to_owned());

    let hook = TelemetryEvent::hook_attribution(
        ws,
        "quick_outline",
        TelemetrySurface::Mcp,
        &EventAttribution {
            model: Some("gemini-4`backtick".to_owned()),
            ..EventAttribution::default()
        },
    );

    let rich_summary = aggregate_events(
        &ReadEventsResult {
            events: vec![attributed],
            hook_attributions: vec![hook],
            ..ReadEventsResult::default()
        },
        &TelemetryFilter::default(),
    );
    let rich_md = format_summary_markdown(&rich_summary, true, "/tmp/telem", &[], &[]);
    assert!(
        rich_md.contains("## Attribution"),
        "expected ## Attribution heading:\n{rich_md}"
    );
    assert!(rich_md.contains("1 attributed / 0 unattributed (1 traced, 1 session-correlated)"));
    assert!(rich_md.contains("`gemini-4-neon-xhigh` (1)"));
    assert!(rich_md.contains("`xhigh` (1)"));
    assert!(
        rich_md.contains("`quick_outline` / ``gemini-4`backtick`` (1)"),
        "backtick-bearing model label must use escaped CommonMark code span:\n{rich_md}"
    );
    Ok(())
}

#[test]
fn parse_time_ms_accepts_absolute_iso_and_rejects_relative_filters() {
    let utc = parse_time_ms(Some("2026-06-15T12:00:00.000Z"));
    assert!(utc.is_some());
    assert_eq!(parse_time_ms(Some("2026-06-15T14:00:00+02:00")), utc);
    assert_eq!(parse_time_ms(Some("2026-06-15 12:00:00Z")), utc);
    assert_eq!(
        parse_time_ms(Some("2026-06-15")),
        parse_time_ms(Some("2026-06-15T00:00:00Z"))
    );

    for rel in ["now", "today", "yesterday", "1d", "7d", "2h", "30m", "1w"] {
        assert_eq!(
            parse_time_ms(Some(rel)),
            None,
            "transcript timestamp parser must reject relative filter {rel:?}"
        );
        assert!(
            parse_time_filter(rel, ParseTimeFilterOptions::default()).is_some(),
            "CLI time-filter parser must still accept {rel:?}"
        );
    }
}

#[test]
fn may_reach_window_handles_spaced_escaped_and_nested_timestamps_without_false_skip() -> TestResult
{
    let dir = tempfile::tempdir()?;
    // 2020-01-01T00:00:00Z -> strictly before since_ms = 2026-12-20T00:00:00Z.
    #[expect(
        clippy::duration_suboptimal_units,
        reason = "Unix epoch timestamp in seconds for 2020-01-01T00:00:00Z"
    )]
    let old_mtime = UNIX_EPOCH + Duration::from_secs(1_577_836_800);
    let since_ms = parse_time_ms(Some("2026-12-20T00:00:00Z")).ok_or("parse since_ms")?;

    let write_old = |name: &str, body: &str| -> Result<String, Box<dyn std::error::Error>> {
        let p = dir.path().join(name);
        fs::write(&p, body)?;
        File::options()
            .write(true)
            .open(&p)?
            .set_modified(old_mtime)?;
        Ok(p.to_string_lossy().into_owned())
    };

    // 1) Spaced `"created_at": "..."` in the tail after an older compact step must NOT be skipped.
    let spaced = write_old(
        "spaced.jsonl",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:00:00Z\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\": \"2026-12-20T12:00:00Z\",\"input_tokens\":50,\"cache_read_tokens\":0,\"output_tokens\":5}\n",
    )?;
    match load_single_analyzed_file(&spaced, Some(since_ms), None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 1);
            assert_eq!(sess.turns[0].input_tokens, 50);
        }
        other => return Err(format!("expected spaced timestamp session, got {other:?}").into()),
    }

    // 2) JSON-escaped `"created_at":"2026-12-20T12:00:00\u005a"` must defer to full parser.
    let escaped = write_old(
        "escaped.jsonl",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:00:00Z\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2026-12-20T12:00:00\\u005a\",\"input_tokens\":75,\"cache_read_tokens\":0,\"output_tokens\":5}\n",
    )?;
    match load_single_analyzed_file(&escaped, Some(since_ms), None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 1);
            assert_eq!(sess.turns[0].input_tokens, 75);
        }
        other => return Err(format!("expected escaped timestamp session, got {other:?}").into()),
    }

    // 3) JSON-escaped key `"created\u005fat"` in the tail must defer to full parser.
    let escaped_key = write_old(
        "escaped-key.jsonl",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:00:00Z\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created\\u005fat\":\"2026-12-20T12:00:00Z\",\"input_tokens\":88,\"cache_read_tokens\":0,\"output_tokens\":5}\n",
    )?;
    match load_single_analyzed_file(&escaped_key, Some(since_ms), None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 1);
            assert_eq!(sess.turns[0].input_tokens, 88);
        }
        other => return Err(format!("expected escaped-key session, got {other:?}").into()),
    }

    // 4) Nested escaped `\"created_at\": \"2026-...\"` inside content on an old step stays Empty.
    let nested = write_old(
        "nested.jsonl",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:00:00Z\",\"content\":\"log \\\"created_at\\\": \\\"2026-12-20T12:00:00Z\\\"\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n",
    )?;
    assert!(matches!(
        load_single_analyzed_file(&nested, Some(since_ms), None),
        AnalyzedFileOutcome::Empty
    ));

    // 5) Nested JSON object `content: {"created_at": "2026-..."}` on an old step stays Empty.
    let nested_obj_old = write_old(
        "nested-obj-old.jsonl",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:00:00Z\",\"content\":{\"created_at\":\"2026-12-20T12:00:00Z\"},\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}\n",
    )?;
    assert!(matches!(
        load_single_analyzed_file(&nested_obj_old, Some(since_ms), None),
        AnalyzedFileOutcome::Empty
    ));

    // 6) Large (>64 KiB) file with recent top-level steps and nested old object in content must NOT skip.
    let pad = "x".repeat(70 * 1024);
    let nested_obj_recent_body = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2026-12-20T12:00:00Z\",\"input_tokens\":40,\"cache_read_tokens\":0,\"output_tokens\":4}}\n\
         {{\"step_index\":1,\"type\":\"GENERIC\",\"created_at\":\"2026-12-20T12:01:00Z\",\"content\":{{\"created_at\":\"2020-01-01T00:00:00Z\",\"pad\":\"{pad}\"}}}}\n\
         {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2026-12-20T12:05:00Z\",\"input_tokens\":60,\"cache_read_tokens\":0,\"output_tokens\":6}}\n"
    );
    let nested_obj_recent = write_old("nested-obj-recent.jsonl", &nested_obj_recent_body)?;
    match load_single_analyzed_file(&nested_obj_recent, Some(since_ms), None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 2);
            assert_eq!(sess.turns[0].input_tokens, 40);
            assert_eq!(sess.turns[1].input_tokens, 60);
        }
        other => {
            return Err(format!("expected nested-obj-recent session, got {other:?}").into());
        }
    }

    // 7) Large (>64 KiB) file with a malformed final tail line defers conservatively to full parser.
    let malformed_tail_body = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2026-12-20T12:00:00Z\",\"input_tokens\":42,\"cache_read_tokens\":0,\"output_tokens\":4}}\n\
         {{\"step_index\":1,\"type\":\"GENERIC\",\"created_at\":\"2020-01-01T00:00:00Z\",\"content\":\"{pad}\"}}\n\
         {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2020-01-01T00:01:00Z\"\n"
    );
    let malformed_tail = write_old("malformed-tail.jsonl", &malformed_tail_body)?;
    match load_single_analyzed_file(&malformed_tail, Some(since_ms), None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 1);
            assert_eq!(sess.turns[0].input_tokens, 42);
        }
        other => return Err(format!("expected malformed-tail session, got {other:?}").into()),
    }

    // 8) Earlier-than-64KiB relative `"created_at": "1d"` + old tail matches direct full parse
    //    (Empty under bounded since_ms, undated Session under unbounded window).
    let rel_body = format!(
        "{{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\": \"1d\",\"input_tokens\":90,\"cache_read_tokens\":0,\"output_tokens\":5}}\n\
         {{\"step_index\":1,\"type\":\"GENERIC\",\"created_at\":\"2020-01-01T00:00:00Z\",\"content\":\"{pad}\"}}\n\
         {{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-pro\",\"created_at\":\"2020-01-01T00:01:00Z\",\"input_tokens\":10,\"cache_read_tokens\":0,\"output_tokens\":1}}\n"
    );
    let rel_path = write_old("relative-before-tail.jsonl", &rel_body)?;
    assert!(matches!(
        load_single_analyzed_file(&rel_path, Some(since_ms), None),
        AnalyzedFileOutcome::Empty
    ));
    let full_filtered = load_transcript_jsonl_file(std::path::Path::new(&rel_path))?
        .filter_by_time(Some(since_ms), None);
    assert!(full_filtered.steps.is_empty());
    match load_single_analyzed_file(&rel_path, None, None) {
        AnalyzedFileOutcome::Session(sess) => {
            assert_eq!(sess.turns.len(), 2);
            assert_eq!(sess.turns[0].ts_ms, None);
        }
        other => return Err(format!("expected unbounded session, got {other:?}").into()),
    }
    Ok(())
}
