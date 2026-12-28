//! Property-based conservation, `SlimGenericStep` differential exactness, and
//! CLI/API cross-reconciliation tests for `agy-fast dashboard`.

#![forbid(unsafe_code)]

use std::fs;
use std::path::Path;
use std::process::Command;

use proptest::prelude::*;
use serde_json::{Value, json};

use agy_fast::phase2::benchmark::{
    AnalyzeOptions, AnalyzedSession, BenchmarkMetrics, LoadedSession, SessionKind,
    UsageSplitMetrics, analyze_paths, analyze_single_session, analyze_transcript_sessions,
    load_transcript_jsonl_file,
};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, DashboardSnapshot, DashboardTimeWindow, ScanProgress, StageTimings,
    TranscriptStatus, build_dashboard_snapshot,
};
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, aggregate_events,
};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent,
    TelemetryPaths, TelemetrySurface,
};

fn make_source_events(dir: &Path, label: &str, events: Vec<TelemetryEvent>) -> SourceEvents {
    let telem_dir = dir.join("telemetry");
    SourceEvents {
        source: TelemetrySource {
            label: label.to_owned(),
            paths: TelemetryPaths {
                cache_dir: dir.to_path_buf(),
                telemetry_dir: telem_dir.clone(),
                strict_dirs: vec![dir.to_path_buf(), telem_dir],
            },
        },
        read: ReadEventsResult {
            events,
            corrupt_lines: 0,
            unsupported_lines: 0,
            files_read: 1,
            total_bytes: 512,
            read_errors: 0,
            gap_markers: Vec::new(),
            hook_attributions: Vec::new(),
        },
    }
}

type TurnSpec<'a> = (Option<i64>, &'a str, u64, u64, u64, bool);

fn build_synthetic_session(
    idx: usize,
    kind: SessionKind,
    surface: &str,
    turns_spec: &[TurnSpec<'_>],
) -> AnalyzedSession {
    let mut steps = Vec::new();
    match kind {
        SessionKind::Main => {
            steps.push(json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "content": "hello",
                "created_at": "2026-12-18T10:00:00.000Z"
            }));
        }
        SessionKind::Subagent => {
            steps.push(json!({
                "step_index": 0,
                "type": "SYSTEM_MESSAGE",
                "content": "[Message] sender=parent-123",
                "created_at": "2026-12-18T10:00:00.000Z"
            }));
        }
        SessionKind::Swarm => {
            steps.push(json!({
                "step_index": 0,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-12-18T10:00:00.000Z",
                "input_tokens": 100,
                "cache_read_tokens": 50,
                "output_tokens": 20,
                "tool_calls": [{ "id": "sw0", "name": "read_board", "args": {} }]
            }));
        }
    }

    for (t_idx, &(ts_ms, model, in_tok, cache_tok, out_tok, use_fast)) in
        turns_spec.iter().enumerate()
    {
        let created_at = ts_ms.and_then(|ms| {
            jiff::Timestamp::from_millisecond(ms)
                .ok()
                .map(|t| t.to_string())
        });
        let tool_calls = if use_fast {
            json!([{
                "id": format!("c{t_idx}"),
                "name": "mcp_agy-fast_fast_batch_search",
                "args": { "queries": [{ "type": "text", "pattern": "a" }, { "type": "text", "pattern": "b" }] }
            }])
        } else {
            json!([{
                "id": format!("c{t_idx}"),
                "name": "read_file",
                "args": { "Path": "src/lib.rs" }
            }])
        };
        let mut obj = json!({
            "step_index": t_idx + 1,
            "type": "PLANNER_RESPONSE",
            "model": model,
            "input_tokens": in_tok,
            "cache_read_tokens": cache_tok,
            "output_tokens": out_tok,
            "tool_calls": tool_calls
        });
        if let Some(ts_str) = created_at
            && let Some(map) = obj.as_object_mut()
        {
            map.insert("created_at".to_owned(), Value::String(ts_str));
        }
        steps.push(obj);
    }

    let parsed_steps: Vec<_> = steps
        .into_iter()
        .filter_map(|v| serde_json::from_value(v).ok())
        .collect();
    let loaded = LoadedSession::new(parsed_steps);
    analyze_single_session(&loaded, surface, &format!("sess-{idx}"))
}

fn assert_snapshot_conservation(snap: &DashboardSnapshot) -> Result<(), TestCaseError> {
    prop_assert!(
        snap.conservation.ok && snap.conservation.drift_count == 0,
        "conservation failed: {:?}",
        snap.conservation.checks
    );
    let t = &snap.transcripts.totals;
    prop_assert_eq!(
        t.total_tokens,
        t.input_tokens
            .saturating_add(t.cache_read_tokens)
            .saturating_add(t.output_tokens)
    );
    prop_assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .fold(0u64, |a, m| a.saturating_add(m.input_tokens)),
        t.input_tokens
    );
    prop_assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .fold(0u64, |a, m| a.saturating_add(m.cache_read_tokens)),
        t.cache_read_tokens
    );
    prop_assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .fold(0u64, |a, m| a.saturating_add(m.output_tokens)),
        t.output_tokens
    );
    prop_assert_eq!(
        snap.transcripts
            .by_model
            .iter()
            .fold(0u64, |a, m| a.saturating_add(m.estimated_thinking_tokens)),
        t.estimated_thinking_tokens
    );
    prop_assert_eq!(
        snap.transcripts
            .by_surface
            .iter()
            .fold(0u64, |a, s| a.saturating_add(s.sessions)),
        t.sessions
    );
    prop_assert_eq!(
        snap.transcripts
            .by_session_kind
            .iter()
            .fold(0u64, |a, k| a.saturating_add(k.sessions)),
        t.sessions
    );
    prop_assert_eq!(
        snap.transcripts
            .sessions
            .iter()
            .fold(0u64, |a, s| a.saturating_add(s.total_tokens)),
        t.total_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.total_tokens)),
        t.total_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.input_tokens)),
        t.input_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.cache_read_tokens)),
        t.cache_read_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.output_tokens)),
        t.output_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.estimated_thinking_tokens)),
        t.estimated_thinking_tokens
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.telemetry_calls)),
        snap.telemetry.summary.calls
    );
    prop_assert_eq!(
        snap.time_series
            .iter()
            .fold(0u64, |a, b| a.saturating_add(b.telemetry_tokens_saved)),
        snap.telemetry.summary.tokens_saved
    );
    prop_assert_eq!(
        snap.savings.measured_direct.tokens_saved,
        snap.telemetry.summary.tokens_saved
    );
    for b in &snap.time_series {
        prop_assert_eq!(
            b.by_surface
                .values()
                .fold(0u64, |a, &v| a.saturating_add(v)),
            b.total_tokens
        );
        prop_assert_eq!(
            b.by_tool_saved
                .values()
                .fold(0u64, |a, &v| a.saturating_add(v)),
            b.telemetry_tokens_saved
        );
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    #[test]
    fn prop_dashboard_zero_integer_drift_across_all_filters(
        session_defs in prop::collection::vec(
            (
                0u8..3u8,
                0u8..3u8,
                prop::collection::vec(
                    (
                        prop::option::of(1_797_000_000_000i64..1_797_500_000_000i64),
                        0u8..3u8,
                        0u64..50_000u64,
                        0u64..200_000u64,
                        0u64..5_000u64,
                        any::<bool>(),
                    ),
                    1..6
                ),
            ),
            1..8
        ),
        telem_defs in prop::collection::vec(
            (
                1_797_000_000_000u64..1_797_500_000_000u64,
                0u8..3u8,
                0u8..4u8,
                1u32..8u32,
                0u64..20_000u64,
                0u64..4_000u64,
                any::<bool>(),
            ),
            0..12
        ),
    ) {
        let models = ["model-a", "model-b", "model-c"];
        let surfaces = ["Desktop 2.0", "CLI", "ACP"];
        let tools = ["batch_search", "apply_edits", "quick_outline", "run_checks"];
        let t_surfaces = [TelemetrySurface::Mcp, TelemetrySurface::Cli, TelemetrySurface::Hook];

        let sessions: Vec<AnalyzedSession> = session_defs
            .iter()
            .enumerate()
            .map(|(i, (k_idx, s_idx, raw_turns))| {
                let kind = match k_idx {
                    0 => SessionKind::Main,
                    1 => SessionKind::Subagent,
                    _ => SessionKind::Swarm,
                };
                let surface = surfaces[usize::from(*s_idx) % surfaces.len()];
                let turns: Vec<_> = raw_turns
                    .iter()
                    .map(|(ts, m_idx, inp, cache, out, fast)| {
                        (*ts, models[usize::from(*m_idx) % models.len()], *inp, *cache, *out, *fast)
                    })
                    .collect();
                build_synthetic_session(i, kind, surface, &turns)
            })
            .collect();

        let events: Vec<TelemetryEvent> = telem_defs
            .iter()
            .map(|(ts, surf_i, tool_i, batch, raw_b, emit_b, ok)| {
                let raw_bytes = (*raw_b).max(*emit_b);
                let emitted_bytes = *emit_b;
                let saved_bytes = raw_bytes.saturating_sub(emitted_bytes);
                TelemetryEvent {
                    v: TELEMETRY_SCHEMA_VERSION,
                    ts_ms: *ts,
                    surface: t_surfaces[usize::from(*surf_i) % t_surfaces.len()],
                    tool: tools[usize::from(*tool_i) % tools.len()].to_owned(),
                    ws: "ws:0123456789ab".to_owned(),
                    total_us: 1_000,
                    verify_us: 0,
                    batch_size: *batch,
                    round_trips_saved: batch.saturating_sub(1),
                    input_bytes: 100,
                    raw_bytes,
                    emitted_bytes,
                    spilled_bytes: 0,
                    tokens_in: 25,
                    tokens_out: emitted_bytes.div_ceil(4),
                    tokens_saved: saved_bytes.div_ceil(4),
                    file_index_hits: 0,
                    file_index_misses: 0,
                    trigram_hits: 0,
                    trigram_misses: 0,
                    skeleton_hits: 0,
                    skeleton_misses: 0,
                    concurrency_saved_us: 0,
                    wire_clamped: false,
                    drift_recovered: 0,
                    rollback_triggered: false,
                    checks_failed: 0,
                    ok: *ok,
                    error_code: (!ok).then(|| "tool_error".to_owned()),
                    error_summary: (!ok).then(|| "err".to_owned()),
                    dropped: 0,
                    model: None,
                    effort: None,
                    session_key: None,
                    root_session_key: None,
                    trace_id: None,
                    observed_tool: None,
                    observed_surface: None,
                    observed_outcome: None,
                    source_index: 0,
                    instance_id: None,
                    sequence: None,
                    request_key: None,
                }
            })
            .collect();

        let stores = vec![make_source_events(Path::new("/tmp/telem"), "test", events)];
        let filters = [
            DashboardQueryFilter::default(),
            DashboardQueryFilter {
                window: DashboardTimeWindow {
                    since_ms: Some(1_797_100_000_000),
                    until_ms: Some(1_797_400_000_000),
                    days: None,
                },
                model: Some("model-a".to_owned()),
                ..DashboardQueryFilter::default()
            },
            DashboardQueryFilter {
                host_surface: Some("CLI".to_owned()),
                session_kind: Some(SessionKind::Main),
                tool: Some("batch_search".to_owned()),
                telemetry_surface: Some(TelemetrySurface::Mcp),
                ..DashboardQueryFilter::default()
            },
        ];

        for filter in &filters {
            let snap = build_dashboard_snapshot(
                &stores,
                true,
                "/tmp/telem",
                &sessions,
                &[],
                filter,
                StageTimings::default(),
                TranscriptStatus::Ready,
                ScanProgress { done: true, ..ScanProgress::default() },
            );
            assert_snapshot_conservation(&snap)?;

            let tf = TelemetryFilter {
                since_ms: filter.window.since_ms.and_then(|v| u64::try_from(v.max(0)).ok()),
                until_ms: filter.window.until_ms.and_then(|v| u64::try_from(v.max(0)).ok()),
                tool: filter.tool.clone(),
                surface: filter.telemetry_surface,
                workspace: None,
            };
            let direct_telem = aggregate_events(&stores[0].read, &tf);
            prop_assert_eq!(snap.telemetry.summary.calls, direct_telem.calls);
            prop_assert_eq!(snap.telemetry.summary.tokens_saved, direct_telem.tokens_saved);
            prop_assert_eq!(snap.telemetry.summary.round_trips_saved, direct_telem.round_trips_saved);
        }
    }
}

#[test]
fn slim_generic_step_matches_full_parse_bit_for_bit() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("transcript.jsonl");
    let big_body = "output line ".repeat(400);
    let lines = [
        json!({
            "step_index": 0,
            "type": "SYSTEM_MESSAGE",
            "content": "[agy-fast startup snapshot]",
            "created_at": "2026-12-19T10:00:00.000Z"
        })
        .to_string(),
        json!({
            "step_index": 1,
            "type": "USER_INPUT",
            "content": "inspect repo",
            "created_at": "2026-12-19T10:00:01.000Z"
        })
        .to_string(),
        json!({
            "step_index": 2,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T10:00:02.000Z",
            "input_tokens": 12000,
            "cache_read_tokens": 8000,
            "output_tokens": 450,
            "tool_calls": [{ "id": "rf1", "name": "read_file", "args": { "Path": "a.rs" } }]
        })
        .to_string(),
        json!({
            "step_index": 3,
            "type": "GENERIC",
            "tool_call_id": "rf1",
            "created_at": "2026-12-19T10:00:03.000Z",
            "content": big_body,
            "media": [{ "mime_type": "image/png", "uri": "mem://1" }]
        })
        .to_string(),
        json!({
            "step_index": 4,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T10:00:05.000Z",
            "input_tokens": 14000,
            "cache_read_tokens": 18000,
            "output_tokens": 600,
            "tool_calls": [{
                "id": "af1",
                "name": "mcp_agy-fast_fast_batch_search",
                "args": { "queries": [{ "type": "text", "pattern": "x" }, { "type": "text", "pattern": "y" }] }
            }]
        })
        .to_string(),
        json!({
            "step_index": 5,
            "type": "GENERIC",
            "tool_call_id": "af1",
            "created_at": "2026-12-19T10:00:06.000Z",
            "content": "matches\n... [Full output saved: /tmp/spill.txt]"
        })
        .to_string(),
        "{malformed-line".to_owned(),
    ];
    fs::write(&file, lines.join("\n"))?;

    let full_session = load_transcript_jsonl_file(&file)?;
    let full_metrics = analyze_transcript_sessions(&[full_session]);
    let mut opts = AnalyzeOptions::default();
    let slim_metrics = analyze_paths(&[dir.path().to_string_lossy().into_owned()], &mut opts)?;

    assert_eq!(slim_metrics, full_metrics);
    assert_eq!(slim_metrics.agy_spill_calls, 1);
    assert_eq!(slim_metrics.media_loaded_count, 1);
    assert_eq!(slim_metrics.tool_media_count, 1);
    Ok(())
}

#[test]
fn cli_and_dashboard_json_reconcile_with_zero_drift() -> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let telem_dir = cache.path().join("telemetry");
    fs::create_dir_all(&telem_dir)?;

    let ev = TelemetryEvent {
        v: TELEMETRY_SCHEMA_VERSION,
        ts_ms: 1_797_700_000_000,
        surface: TelemetrySurface::Mcp,
        tool: "batch_search".to_owned(),
        ws: "ws:abcdef012345".to_owned(),
        total_us: 3_500,
        verify_us: 0,
        batch_size: 4,
        round_trips_saved: 3,
        input_bytes: 200,
        raw_bytes: 16_000,
        emitted_bytes: 2_000,
        spilled_bytes: 0,
        tokens_in: 50,
        tokens_out: 500,
        tokens_saved: 3_500,
        file_index_hits: 3,
        file_index_misses: 1,
        trigram_hits: 0,
        trigram_misses: 0,
        skeleton_hits: 0,
        skeleton_misses: 0,
        concurrency_saved_us: 4_000,
        wire_clamped: false,
        drift_recovered: 0,
        rollback_triggered: false,
        checks_failed: 0,
        ok: true,
        error_code: None,
        error_summary: None,
        dropped: 0,
        model: None,
        effort: None,
        session_key: None,
        root_session_key: None,
        trace_id: None,
        observed_tool: None,
        observed_surface: None,
        observed_outcome: None,
        source_index: 0,
        instance_id: None,
        sequence: None,
        request_key: None,
    };
    fs::write(
        telem_dir.join(ACTIVE_SEGMENT_NAME),
        format!("{}\n", serde_json::to_string(&ev)?),
    )?;

    let brain_session = home
        .path()
        .join(".gemini/antigravity/brain/11111111-2222-3333-4444-555555555555");
    fs::create_dir_all(&brain_session)?;
    let transcript = [
        json!({ "step_index": 0, "type": "USER_INPUT", "content": "work", "created_at": "2026-12-19T12:00:00Z" }).to_string(),
        json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T12:00:01Z",
            "input_tokens": 5000,
            "cache_read_tokens": 15000,
            "output_tokens": 400,
            "tool_calls": [{
                "id": "t1",
                "name": "mcp_agy-fast_fast_batch_search",
                "args": { "queries": [{ "type": "text", "pattern": "a" }, { "type": "text", "pattern": "b" }] }
            }]
        }).to_string(),
    ]
    .join("\n");
    fs::write(brain_session.join("transcript.jsonl"), transcript)?;

    let base = || {
        let mut c = Command::new(bin);
        c.env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
            .env("AGY_FAST_TELEMETRY", "1")
            .env_remove("GEMINI_HOME")
            .env_remove("ANTIGRAVITY_APP_DATA_DIR");
        c
    };

    let telem_out = base().args(["telemetry", "summary", "--json"]).output()?;
    assert!(telem_out.status.success());
    let telem_json: Value = serde_json::from_slice(&telem_out.stdout)?;

    let bench_out = base()
        .args(["benchmark", "analyze", "--local", "--json"])
        .output()?;
    assert!(bench_out.status.success());
    let bench_metrics: BenchmarkMetrics = serde_json::from_slice(&bench_out.stdout)?;

    let split_out = base()
        .args(["benchmark", "analyze", "--local", "--split-usage", "--json"])
        .output()?;
    assert!(split_out.status.success());
    let split_metrics: UsageSplitMetrics = serde_json::from_slice(&split_out.stdout)?;

    let dash_out = base().args(["dashboard", "--json"]).output()?;
    assert!(
        dash_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&dash_out.stderr)
    );
    let dash: DashboardSnapshot = serde_json::from_slice(&dash_out.stdout)?;

    assert!(dash.conservation.ok, "{:?}", dash.conservation.checks);
    assert_eq!(dash.conservation.drift_count, 0);
    assert_eq!(
        dash.telemetry.summary.calls,
        telem_json
            .pointer("/summary/calls")
            .and_then(Value::as_u64)
            .unwrap_or(99)
    );
    assert_eq!(
        dash.telemetry.summary.tokens_saved,
        telem_json
            .pointer("/summary/tokensSaved")
            .and_then(Value::as_u64)
            .unwrap_or(99)
    );
    assert_eq!(
        dash.savings.measured_direct.tokens_saved,
        dash.telemetry.summary.tokens_saved
    );
    assert_eq!(dash.transcripts.metrics, bench_metrics);
    assert_eq!(dash.transcripts.usage_split, split_metrics);
    assert_eq!(
        dash.transcripts.totals.input_tokens,
        bench_metrics.total_input_tokens
    );
    assert_eq!(
        dash.transcripts.totals.cache_read_tokens,
        bench_metrics.total_cache_read_tokens
    );
    assert_eq!(
        dash.transcripts.totals.output_tokens,
        bench_metrics.total_output_tokens
    );
    assert_eq!(
        dash.transcripts.totals.estimated_thinking_tokens,
        bench_metrics.total_estimated_thinking_tokens
    );
    Ok(())
}

#[test]
fn windowed_parser_preserves_spill_state_across_excluded_steps()
-> Result<(), Box<dyn std::error::Error>> {
    use agy_fast::phase2::benchmark::{AnalyzedFileOutcome, load_single_analyzed_file};

    let dir = tempfile::tempdir()?;
    let path = dir.path().join("transcript.jsonl");
    let lines = [
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T10:00:00Z",
            "input_tokens": 1000,
            "cache_read_tokens": 0,
            "output_tokens": 50,
            "tool_calls": [{
                "id": "fast-1",
                "name": "mcp_agy-fast_fast_batch_search",
                "args": { "queries": [{ "type": "text", "pattern": "foo" }] }
            }]
        })
        .to_string(),
        // Excluded by `until` bound; must not reset `last_planner_had_agy_fast`.
        json!({
            "step_index": 1,
            "type": "USER_INPUT",
            "content": "later input",
            "created_at": "2026-12-20T10:00:00Z"
        })
        .to_string(),
        json!({
            "step_index": 2,
            "type": "GENERIC",
            "tool_call_id": "fast-1",
            "created_at": "2026-12-19T10:00:02Z",
            "content": "ok\n... [Full output saved: /tmp/spill.txt (12.0 KB)]"
        })
        .to_string(),
    ]
    .join("\n");
    fs::write(&path, lines)?;

    let until_ms = jiff::Timestamp::from_millisecond(
        "2026-12-19T23:59:59Z"
            .parse::<jiff::Timestamp>()?
            .as_millisecond(),
    )?
    .as_millisecond();
    let outcome = load_single_analyzed_file(&path.to_string_lossy(), None, Some(until_ms));
    let AnalyzedFileOutcome::Session(sess) = outcome else {
        return Err("expected analyzed session".into());
    };
    assert_eq!(sess.bench.agy_spill_calls, 1);
    Ok(())
}

#[test]
fn model_filter_aligns_metrics_usage_split_and_savings() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let mut mixed = build_synthetic_session(
        1,
        SessionKind::Main,
        "Desktop 2.0",
        &[
            (Some(1_797_700_000_000), "model-a", 1000, 10_000, 100, true),
            (Some(1_797_700_010_000), "model-b", 2000, 20_000, 200, false),
        ],
    );
    mixed.session_id = "mixed-1".to_owned();

    let unrelated: TelemetryEvent = serde_json::from_value(json!({
        "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": 1_797_700_000_000_u64,
        "surface": "mcp", "tool": "batch_search", "model": "model-a",
        "ws": "ws:0123456789ab", "total_us": 1_000, "ok": true,
        "batch_size": 4, "round_trips_saved": 3
    }))?;
    let src = make_source_events(dir.path(), "s1", vec![unrelated]);
    let filter_b = DashboardQueryFilter {
        window: DashboardTimeWindow::default(),
        model: Some("model-b".to_owned()),
        ..DashboardQueryFilter::default()
    };
    let snap_b = build_dashboard_snapshot(
        &[src],
        true,
        "",
        &[mixed],
        &[],
        &filter_b,
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(snap_b.conservation.ok, "{:?}", snap_b.conservation.checks);
    assert_eq!(snap_b.conservation.drift_count, 0);
    assert_eq!(snap_b.transcripts.totals.llm_turns, 1);
    assert_eq!(snap_b.transcripts.totals.input_tokens, 2000);
    assert_eq!(snap_b.transcripts.metrics.llm_turns, 1);
    assert_eq!(snap_b.transcripts.metrics.tool_turns, 1);
    assert_eq!(snap_b.transcripts.metrics.total_tool_calls, 1);
    assert_eq!(snap_b.transcripts.metrics.total_input_tokens, 2000);
    assert_eq!(snap_b.transcripts.usage_split.with_agy_fast.sessions, 0);
    assert_eq!(snap_b.transcripts.usage_split.without_agy_fast.sessions, 1);
    assert_eq!(
        snap_b
            .transcripts
            .usage_split
            .without_agy_fast
            .total_input_tokens,
        2000
    );
    assert!(
        !snap_b.transcripts.sessions[0].uses_agy_fast,
        "model-b view must not inherit uses_agy_fast from model-a turns"
    );
    assert_eq!(snap_b.savings.measured_direct.round_trips_saved, 3);
    assert_eq!(snap_b.savings.modeled_turn_elimination.with_sessions, 0);
    assert_eq!(snap_b.savings.modeled_turn_elimination.without_sessions, 1);
    assert_eq!(
        snap_b
            .savings
            .modeled_turn_elimination
            .avoided_turns_estimate,
        0
    );
    Ok(())
}

#[test]
fn modeled_savings_require_comparable_transcript_cohorts() -> Result<(), Box<dyn std::error::Error>>
{
    let with = build_synthetic_session(
        1,
        SessionKind::Main,
        "CLI",
        &[(None, "model-a", 100, 900, 50, true)],
    );
    let estimate = |sessions: &[AnalyzedSession]| {
        build_dashboard_snapshot(
            &[],
            true,
            "",
            sessions,
            &[],
            &DashboardQueryFilter::default(),
            StageTimings::default(),
            TranscriptStatus::Ready,
            ScanProgress::default(),
        )
        .savings
        .modeled_turn_elimination
    };
    let single = estimate(std::slice::from_ref(&with));
    assert_eq!(single.basis, "insufficient_data");
    assert_eq!(single.avoided_turns_estimate, 0);
    for (ops, basis, turns) in [
        (0, "insufficient_data", 0),
        (1, "with_vs_without_cohort", 1),
        (2, "with_vs_without_cohort", 0),
        (3, "with_vs_without_cohort", 0),
    ] {
        let reads = vec![json!({"name":"read_file","args":{}}); ops];
        let step = serde_json::from_value(json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "model": "model-a",
            "input_tokens": 200, "output_tokens": 20, "tool_calls": reads
        }))?;
        let without = analyze_single_session(&LoadedSession::new(vec![step]), "CLI", "sess-2");
        let result = estimate(&[with.clone(), without]);
        assert_eq!(result.basis, basis, "{ops} operations");
        assert_eq!(result.avoided_turns_estimate, turns);
        assert_eq!(result.uncached_input_tokens_floor, turns * 100);
        assert_eq!(result.total_context_tokens_ceiling, turns * 1_000);
    }
    Ok(())
}

#[test]
fn incomplete_telemetry_retains_counts_without_tuning_from_partial_data()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let event: TelemetryEvent = serde_json::from_value(json!({
        "v": TELEMETRY_SCHEMA_VERSION, "ts_ms": 1_797_700_000_000_u64,
        "surface": "mcp", "tool": "batch_search", "ws": "ws:0123456789ab",
        "total_us": 1_000, "ok": true, "batch_size": 1
    }))?;
    let healthy = make_source_events(dir.path(), "healthy", vec![event; 5]);
    let mut unreadable = make_source_events(dir.path(), "unreadable", vec![]);
    unreadable.read.read_errors = 2;
    let snapshot = |stores: &[SourceEvents]| {
        build_dashboard_snapshot(
            stores,
            true,
            "",
            &[],
            &[],
            &DashboardQueryFilter::default(),
            StageTimings::default(),
            TranscriptStatus::Ready,
            ScanProgress::default(),
        )
    };
    let complete = snapshot(std::slice::from_ref(&healthy));
    assert!(
        complete
            .recommendations
            .iter()
            .any(|rec| rec.id == "telemetry-low-batch-search")
    );
    let partial = snapshot(&[healthy, unreadable]);
    assert_eq!(partial.telemetry.telemetry_read_errors, 2);
    assert_eq!(partial.telemetry.sources[0].read_errors, 0);
    assert_eq!(partial.telemetry.sources[1].read_errors, 2);
    assert_eq!(partial.telemetry.summary.calls, 5);
    assert!(
        partial
            .recommendations
            .iter()
            .all(|rec| !rec.id.starts_with("telemetry-"))
    );
    Ok(())
}
