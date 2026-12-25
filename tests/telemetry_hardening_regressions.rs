//! Regression tests for telemetry accuracy, cache propagation, spill isolation,
//! host compatibility notices, benchmark spill/corruption tracking, and snapshot quality
//! (`F1`–`F8`, `O1`–`O3`).

#![forbid(unsafe_code)]

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::Ordering;

use agy_fast::phase2::benchmark::suggest::generate_tuning_recommendations_with_telemetry;
use agy_fast::phase2::benchmark::{
    CompareLabels, LoadedSession, analyze_transcript_sessions, evaluate_benchmark_diagnostics,
    format_compare_markdown, format_metrics_markdown, parse_transcript_jsonl,
};
use agy_fast::phase2::telemetry::{
    TelemetryDecisionContext, TelemetryFilter, aggregate_events, evaluate_telemetry_decisions,
    evaluate_telemetry_decisions_with_context,
};
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::utils::host_compat::{
    HostSignals, format_session_start_compat_notice, resolve_host_compat,
};
use agy_fast::utils::snapshot::build_workspace_snapshot;
use agy_fast::utils::telemetry::{
    CallStats, ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetryPaths,
    TelemetrySurface, build_event, classify_error, read_events, scope_call_stats,
};
use serde_json::{Map, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn test_paths(cache_dir: &Path) -> TelemetryPaths {
    let telemetry_dir = cache_dir.join("telemetry");
    TelemetryPaths {
        cache_dir: cache_dir.to_path_buf(),
        strict_dirs: vec![cache_dir.to_path_buf(), telemetry_dir.clone()],
        telemetry_dir,
    }
}

fn sample_apply_edits_event(total_us: u64, verify_us: u64) -> TelemetryEvent {
    TelemetryEvent {
        v: TELEMETRY_SCHEMA_VERSION,
        ts_ms: 1_770_000_000_000,
        surface: TelemetrySurface::Mcp,
        tool: "apply_edits".to_owned(),
        ws: "ws:0123456789ab".to_owned(),
        total_us,
        verify_us,
        batch_size: 2,
        round_trips_saved: 1,
        input_bytes: 200,
        raw_bytes: 500,
        emitted_bytes: 250,
        spilled_bytes: 0,
        tokens_in: 50,
        tokens_out: 62,
        tokens_saved: 62,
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
    }
}

#[test]
fn f1_apply_edits_hunk_miss_ignores_closest_match_keywords_and_keeps_bullet() {
    let raw = concat!(
        "Atomic edit aborted (0 files modified):\n",
        "Retry the full corrected batch.\n",
        "- tests/symlink_suite.rs: hunk #1 target not found\n",
        "  Closest match near line 42 (lines 40-44):\n",
        "    41 | let brokenSymlink = path.join(\"link\");\n",
        "    42 | std::os::unix::fs::symlink(target, brokenSymlink)?;\n",
        "Example: {\"edits\":[{\"path\":\"a.rs\",\"hunks\":[{\"target\":\"x\",\"replacement\":\"y\"}]}]}\n",
    );
    let (code, summary) = classify_error("apply_edits", raw, true, false, false);
    assert_eq!(code.as_deref(), Some("hunk_miss"));
    let summary_str = summary.unwrap_or_default();
    assert!(
        summary_str.contains("Atomic edit aborted (0 files modified):"),
        "expected heading in summary: {summary_str}"
    );
    assert!(
        summary_str.contains("- tests/symlink_suite.rs: hunk #1 target not found"),
        "expected first failure bullet in summary: {summary_str}"
    );

    // Genuine symlink security rejections still classify as `symlink_blocked`.
    let real_symlink_err =
        "Edit aborted (0 files modified):\n- link.rs: refusing to follow symlink";
    let (sym_code, _) = classify_error("apply_edits", real_symlink_err, true, false, false);
    assert_eq!(sym_code.as_deref(), Some("symlink_blocked"));
}

#[tokio::test]
async fn f2_batch_search_and_apply_edits_rollback_propagate_call_stats() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/alpha.rs"),
        "pub fn unique_telemetry_marker() -> i32 {\n    let value = 41;\n    value + 1\n}\n",
    )?;

    // A directory changed this recently is read again instead of trusted.
    tokio::time::sleep(std::time::Duration::from_millis(400)).await;

    let mut search_args = Map::new();
    search_args.insert(
        "queries".to_owned(),
        json!([
            {"type": "text", "pattern": "unique_telemetry_marker"},
            {"type": "symbol", "pattern": "unique_telemetry_marker", "enclosing": true},
        ]),
    );

    let first_stats = Arc::new(CallStats::default());
    let first_res = scope_call_stats(
        Arc::clone(&first_stats),
        run_batch_search(&search_args, tmp.path()),
    )
    .await;
    assert!(
        !first_res.is_error,
        "first search failed: {}",
        first_res.text
    );
    assert!(
        first_stats.file_index_misses.load(Ordering::Relaxed) >= 1,
        "cold batch_search must record FileIndex cache miss, got {first_stats:?}"
    );
    assert!(
        first_stats.skeleton_misses.load(Ordering::Relaxed) >= 1,
        "cold symbol(enclosing) query must record Skeleton cache miss, got {first_stats:?}"
    );

    let second_stats = Arc::new(CallStats::default());
    let second_res = scope_call_stats(
        Arc::clone(&second_stats),
        run_batch_search(&search_args, tmp.path()),
    )
    .await;
    assert!(
        !second_res.is_error,
        "second search failed: {}",
        second_res.text
    );
    assert!(
        second_stats.file_index_hits.load(Ordering::Relaxed) >= 1,
        "warm batch_search must record FileIndex cache hit, got {second_stats:?}"
    );
    assert!(
        second_stats.skeleton_hits.load(Ordering::Relaxed) >= 1,
        "warm symbol(enclosing) query must record Skeleton cache hit, got {second_stats:?}"
    );

    // `apply_edits` with `rollback: true` spawns an inner task; CallStats must propagate
    // and capture inline `verify_us` + `raw_bytes`.
    let verify_cmd = if cfg!(windows) {
        "echo verify_ok"
    } else {
        "sleep 0.02 && echo verify_ok"
    };
    let mut edit_args = Map::new();
    edit_args.insert(
        "edits".to_owned(),
        json!([{
            "path": "src/alpha.rs",
            "hunks": [{"target": "value + 1", "replacement": "value + 2"}]
        }]),
    );
    edit_args.insert("rollback".to_owned(), json!(true));
    edit_args.insert("verify".to_owned(), json!(verify_cmd));

    let edit_stats = Arc::new(CallStats::default());
    let edit_res = scope_call_stats(
        Arc::clone(&edit_stats),
        run_apply_edits(&edit_args, tmp.path()),
    )
    .await;
    assert!(!edit_res.is_error, "apply_edits failed: {}", edit_res.text);
    assert!(
        edit_stats.verify_us.load(Ordering::Relaxed) > 0,
        "apply_edits(rollback=true, verify=...) must record verify_us: {edit_stats:?}"
    );
    assert!(
        edit_stats.raw_bytes.load(Ordering::Relaxed) > 0,
        "apply_edits(rollback=true) must record raw_bytes: {edit_stats:?}"
    );
    Ok(())
}

#[test]
fn f3_spilled_event_does_not_double_count_raw_bytes() {
    let stats = CallStats::default();
    stats.raw_bytes.store(20_000, Ordering::Relaxed);
    stats.spilled_bytes.store(20_000, Ordering::Relaxed);
    let output = "x".repeat(8_800);
    let ev = build_event(
        TelemetrySurface::Mcp,
        "run_checks",
        Path::new("."),
        50_000,
        2,
        120,
        u64::try_from(output.len()).unwrap_or(0),
        &output,
        false,
        &stats,
    );
    assert_eq!(ev.raw_bytes, 20_000);
    assert_eq!(ev.emitted_bytes, 8_800);
    assert_eq!(ev.spilled_bytes, 20_000);
    assert_eq!(ev.tokens_saved, (20_000 - 8_800) / 4);
}

#[test]
fn f4_doctor_live_probes_do_not_pollute_telemetry() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    let plugin = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-fast");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::create_dir_all(plugin.join("rules"))?;
    fs::create_dir_all(&cache)?;

    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let installed_bin = plugin.join("bin").join(bin_name);
    fs::copy(BIN, &installed_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&installed_bin, fs::Permissions::from_mode(0o755))?;
    }
    fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.7.0"}"#,
    )?;
    fs::write(
        plugin.join("mcp_config.json"),
        json!({
            "mcpServers": {
                "fast": {
                    "command": installed_bin.to_string_lossy(),
                    "args": []
                }
            }
        })
        .to_string(),
    )?;
    fs::write(
        plugin.join("hooks.json"),
        json!({
            "agy-fast-snapshot": {
                "SessionStart": [{
                    "type": "command",
                    "command": format!("\"{}\" session-start", installed_bin.to_string_lossy()),
                    "timeout": 5
                }]
            }
        })
        .to_string(),
    )?;
    fs::write(plugin.join("rules/AGENTS.md"), "# rules\n")?;

    let doc = Command::new(&installed_bin)
        .args(["doctor", "--json"])
        .current_dir(&home)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("AGY_FAST_CACHE_DIR", &cache)
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .output_busy_retry()?;
    assert!(
        doc.status.success() || !doc.stdout.is_empty(),
        "doctor failed: {doc:?}"
    );
    let doc_json: serde_json::Value = serde_json::from_slice(&doc.stdout)?;
    assert_eq!(
        doc_json.get("mcpError").and_then(serde_json::Value::as_str),
        None,
        "expected live MCP smoke probe to succeed: {doc_json}"
    );
    assert_eq!(
        doc_json
            .get("hookError")
            .and_then(serde_json::Value::as_str),
        None,
        "expected live session-start probe to succeed: {doc_json}"
    );
    assert_eq!(
        doc_json
            .get("hookProbeMode")
            .and_then(serde_json::Value::as_str),
        Some("executable"),
        "expected live executable hook probe: {doc_json}"
    );
    assert_eq!(
        doc_json
            .get("mcpTools")
            .and_then(serde_json::Value::as_array)
            .map(Vec::len),
        Some(5),
        "expected live MCP probe to enumerate all 5 tools: {doc_json}"
    );
    let read = read_events(&test_paths(&cache));
    assert_eq!(
        read.events.len(),
        0,
        "doctor live MCP / session-start probes must not emit telemetry events: {:?}",
        read.events
    );
    Ok(())
}

fn read_result(events: Vec<TelemetryEvent>) -> ReadEventsResult {
    ReadEventsResult {
        events,
        ..ReadEventsResult::default()
    }
}

#[test]
fn f6_verify_us_excluded_from_slow_apply_edits_recommendation() -> TestResult {
    // 6 calls taking 2.0s total where 1.99s is inline `verify` -> net 10ms -> NO slow alert.
    let verify_bound: Vec<TelemetryEvent> = (0..6)
        .map(|_| sample_apply_edits_event(2_000_000, 1_990_000))
        .collect();
    let summary_fast_net =
        aggregate_events(&read_result(verify_bound), &TelemetryFilter::default());
    let tool = summary_fast_net
        .by_tool
        .iter()
        .find(|t| t.tool == "apply_edits")
        .ok_or("apply_edits stats present")?;
    assert_eq!(tool.p95_us, 2_000_000);
    assert_eq!(tool.net_p95_us, 10_000);
    assert_eq!(tool.verify_us_total, 6 * 1_990_000);
    let recs = evaluate_telemetry_decisions(&summary_fast_net, Some(true), "");
    assert!(
        !recs.iter().any(|r| r.id == "telemetry-slow-apply_edits"),
        "verify-dominated apply_edits must not trigger slow alert: {recs:?}"
    );

    // 6 calls taking 900ms total with only 100ms verify -> net 800ms -> fires slow alert.
    let slow_net: Vec<TelemetryEvent> = (0..6)
        .map(|_| sample_apply_edits_event(900_000, 100_000))
        .collect();
    let summary_slow_net = aggregate_events(&read_result(slow_net), &TelemetryFilter::default());
    let slow_recs = evaluate_telemetry_decisions(&summary_slow_net, Some(true), "");
    let alert = slow_recs
        .iter()
        .find(|r| r.id == "telemetry-slow-apply_edits")
        .ok_or("expected net-slow alert")?;
    assert!(
        alert.evidence.contains("net p95 latency"),
        "expected net p95 wording: {}",
        alert.evidence
    );
    Ok(())
}

#[test]
fn f8_and_o2_benchmark_tracks_agy_spills_and_context_aware_corrupted_arg_suggestions() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    let transcript = tmp.path().join("session.jsonl");
    let lines = [
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "created_at": "2026-12-20T01:00:00.000Z",
            "tool_calls": [
                {
                    "id": "c1",
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "agy-fast_fast",
                        "ToolName": "batch_search",
                        "Arguments": {"queries": [{"type": "text", "pattern": "foo"}]}
                    }
                },
                {
                    "id": "c2",
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "agy-fast_fast",
                        "ToolName": "apply_edits",
                        "Arguments": {"edits": []}
                    }
                },
                {
                    "id": "c3",
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "agy-fast_fast",
                        "ToolName": "apply_edits",
                        "Arguments": {"edits": [true]}
                    }
                }
            ]
        })
        .to_string(),
        json!({
            "step_index": 1,
            "type": "GENERIC",
            "tool_call_id": "c1",
            "created_at": "2026-12-20T01:00:02.000Z",
            "content": "match line 1\n... [Full output saved: ~/.gemini/cache/agy-fast/spills/spill-1-batch_search.txt (24.0 KB)]"
        })
        .to_string(),
        json!({
            "step_index": 2,
            "type": "GENERIC",
            "tool_call_id": "c2",
            "created_at": "2026-12-20T01:00:02.100Z",
            "status": "ERROR",
            "content": "Validation failed: edits must be a non-empty array"
        })
        .to_string(),
        json!({
            "step_index": 3,
            "type": "GENERIC",
            "tool_call_id": "c3",
            "created_at": "2026-12-20T01:00:02.200Z",
            "status": "ERROR",
            "content": "Validation failed: edits corrupted to boolean/null"
        })
        .to_string(),
    ];
    let raw_jsonl = lines.join("\n");
    fs::write(&transcript, &raw_jsonl)?;

    let session = LoadedSession::new(parse_transcript_jsonl(&raw_jsonl));
    let metrics = analyze_transcript_sessions(&[session]);
    assert_eq!(metrics.mcp_spill_calls, 0);
    assert_eq!(metrics.agy_spill_calls, 1);
    assert_eq!(metrics.agy_corrupted_arg_calls, 2);

    let md = format_metrics_markdown(&metrics);
    assert!(
        md.contains("0 (agy:1)"),
        "expected agy private spill count in health cell:\n{md}"
    );
    let cmp = format_compare_markdown(
        &metrics,
        &metrics,
        &CompareLabels {
            title: None,
            before: None,
            after: None,
        },
    );
    assert!(
        cmp.contains("agy-fast private spills (Full output saved)"),
        "expected private spill row in compare markdown:\n{cmp}"
    );

    let diags = evaluate_benchmark_diagnostics(&metrics, None);
    assert!(
        diags.iter().any(|d| d.code == "corrupted-host-args"),
        "expected corrupted-host-args diagnostic: {diags:?}"
    );

    // Lazy without ACP risk -> recommend `--tool-loading eager`.
    let doctor_lazy_safe = json!({
        "toolLoading": {"effective": "lazy", "acpEagerRisk": false},
        "hostCompat": {"editsFormat": "array"},
        "spillCache": {"enabled": true},
        "swarmRules": {"enabled": true},
        "rulesProfile": {"effective": "default"}
    });
    let recs_safe = generate_tuning_recommendations_with_telemetry(
        Some(&metrics),
        Some(&doctor_lazy_safe),
        None,
    );
    let corr_safe = recs_safe
        .iter()
        .find(|r| r.id == "corrupted-host-args")
        .ok_or("missing corrupted-host-args recommendation")?;
    assert!(
        corr_safe.command.contains("--tool-loading eager"),
        "expected eager recommendation when acpEagerRisk=false: {corr_safe:?}"
    );

    // Lazy WITH ACP risk and editsFormat=string already active -> do NOT redundantly suggest --edits-format string.
    let doctor_string_active = json!({
        "toolLoading": {"effective": "lazy", "acpEagerRisk": true},
        "hostCompat": {"editsFormat": "string"},
        "spillCache": {"enabled": true},
        "swarmRules": {"enabled": true},
        "rulesProfile": {"effective": "default"}
    });
    let recs_active = generate_tuning_recommendations_with_telemetry(
        Some(&metrics),
        Some(&doctor_string_active),
        None,
    );
    let corr_active = recs_active
        .iter()
        .find(|r| r.id == "corrupted-host-args")
        .ok_or("missing corrupted-host-args recommendation")?;
    assert!(
        !corr_active.command.contains("--edits-format string"),
        "must not redundantly suggest --edits-format string when already active: {corr_active:?}"
    );
    assert_eq!(
        corr_active.severity, "info",
        "mitigated corrupted-host-args should lower severity to info: {corr_active:?}"
    );
    assert!(
        !corr_active
            .evidence
            .contains("switch apply_edits to string mode"),
        "mitigated corrupted-host-args must not contradict rationale in evidence: {corr_active:?}"
    );

    // Also verify TelemetryDecisionContext directly.
    let mut err_ev = sample_apply_edits_event(10_000, 0);
    err_ev.ok = false;
    err_ev.error_code = Some("corrupted_host_args".to_owned());
    let summary = aggregate_events(
        &read_result(vec![err_ev.clone(), err_ev]),
        &TelemetryFilter::default(),
    );
    let ctx_recs = evaluate_telemetry_decisions_with_context(
        &summary,
        &TelemetryDecisionContext {
            spill_enabled: Some(true),
            tool_loading: Some("lazy"),
            acp_eager_risk: Some(false),
            edits_format: Some("array"),
            target_flag: "",
        },
    );
    assert!(
        ctx_recs
            .iter()
            .any(|r| r.id == "telemetry-corrupted-host-args"
                && r.command.contains("--tool-loading eager")),
        "expected context-aware eager suggestion: {ctx_recs:?}"
    );
    Ok(())
}

#[test]
fn o1_host_compat_cli_1_6_emits_cli_fallback_notice() {
    let compat = resolve_host_compat(&HostSignals {
        client_name: Some("google-antigravity-cli".to_owned()),
        client_version: Some("1.6.1".to_owned()),
        env: Some(HashMap::new()),
        ..HostSignals::default()
    });
    assert!(
        compat
            .matched_rule_ids
            .iter()
            .any(|id| id == "agy-cli-1.6-mcp-tools-disabled"),
        "expected CLI 1.6+ rule match: {:?}",
        compat.matched_rule_ids
    );
    let notice = format_session_start_compat_notice(&compat).unwrap_or_default();
    assert!(
        notice.contains("agy-fast-mcp --cli"),
        "expected --cli fallback guidance in notice: {notice}"
    );
}

#[tokio::test]
async fn o3_snapshot_extracts_cargo_crate_name_skips_evals_and_target_variants() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("Cargo.toml"),
        "[package]\nname = \"demo-crate\"\nversion = \"0.1.0\"\n",
    )?;
    fs::create_dir_all(tmp.path().join("target-check"))?;
    fs::write(tmp.path().join("target-check/build.txt"), "noise\n")?;
    fs::create_dir_all(tmp.path().join("evals"))?;
    fs::write(
        tmp.path().join("evals/package.json"),
        r#"{"name":"eval-harness"}"#,
    )?;
    fs::create_dir_all(tmp.path().join("crates/core"))?;
    fs::write(tmp.path().join("crates/core/lib.rs"), "pub fn core() {}\n")?;

    let snap = build_workspace_snapshot(tmp.path(), 1500)
        .await
        .map_err(|e| format!("snapshot failed: {e}"))?;
    assert!(
        snap.contains("Cargo.toml (demo-crate)"),
        "expected Cargo.toml crate name in snapshot:\n{snap}"
    );
    assert!(
        !snap.contains("evals/package.json"),
        "evals/ manifest must be skipped:\n{snap}"
    );
    assert!(
        !snap.contains("target-check/"),
        "target-* build directory must be ignored in layout:\n{snap}"
    );
    Ok(())
}

#[test]
fn dashboard_recommendations_avoid_false_slow_and_contradictory_mitigated_alerts() -> TestResult {
    // F11: pre-v0.8.0 inline-verify apply_edits records (verify_us=0, !wire_clamped,
    // raw_bytes > emitted_bytes) must not trigger false slow-edit alerts, while genuinely slow
    // non-verify edits still alert.
    let mut legacy_verify: Vec<TelemetryEvent> = (0..6)
        .map(|_| {
            let mut ev = sample_apply_edits_event(3_500_000, 0);
            ev.raw_bytes = 12_000;
            ev.emitted_bytes = 420;
            ev.wire_clamped = false;
            ev
        })
        .collect();
    for _ in 0..10 {
        let mut fast = sample_apply_edits_event(12_000, 0);
        fast.raw_bytes = 320;
        fast.emitted_bytes = 320;
        legacy_verify.push(fast);
    }
    let summary_legacy = aggregate_events(&read_result(legacy_verify), &TelemetryFilter::default());
    let recs_legacy = evaluate_telemetry_decisions(&summary_legacy, Some(true), "");
    assert!(
        !recs_legacy
            .iter()
            .any(|r| r.id == "telemetry-slow-apply_edits"),
        "legacy pre-v0.8.0 inline-verify events must not trigger slow alert: {recs_legacy:?}"
    );

    // 4 legacy inline-verify events + 1 slow non-verify event -> only 1 alert sample (< 5) -> no alert.
    let mut sparse_after_exclusion: Vec<TelemetryEvent> = (0..4)
        .map(|_| {
            let mut ev = sample_apply_edits_event(3_500_000, 0);
            ev.raw_bytes = 12_000;
            ev.emitted_bytes = 420;
            ev.wire_clamped = false;
            ev
        })
        .collect();
    let mut single_slow = sample_apply_edits_event(900_000, 0);
    single_slow.raw_bytes = 320;
    single_slow.emitted_bytes = 320;
    sparse_after_exclusion.push(single_slow);
    let summary_sparse = aggregate_events(
        &read_result(sparse_after_exclusion),
        &TelemetryFilter::default(),
    );
    let recs_sparse = evaluate_telemetry_decisions(&summary_sparse, Some(true), "");
    assert!(
        !recs_sparse
            .iter()
            .any(|r| r.id == "telemetry-slow-apply_edits"),
        "fewer than 5 non-excluded alert samples must not fire slow alert: {recs_sparse:?}"
    );

    let slow_non_verify: Vec<TelemetryEvent> = (0..6)
        .map(|_| {
            let mut ev = sample_apply_edits_event(900_000, 0);
            ev.raw_bytes = 320;
            ev.emitted_bytes = 320;
            ev
        })
        .collect();
    let summary_non_verify =
        aggregate_events(&read_result(slow_non_verify), &TelemetryFilter::default());
    let recs_non_verify = evaluate_telemetry_decisions(&summary_non_verify, Some(true), "");
    assert!(
        recs_non_verify
            .iter()
            .any(|r| r.id == "telemetry-slow-apply_edits"),
        "genuinely slow non-verify apply_edits must still alert: {recs_non_verify:?}"
    );

    // F9b: fast warm MCP batch_search + slow cold --cli calls must not fire a false slow alert.
    let mut mixed_search: Vec<TelemetryEvent> = Vec::new();
    for _ in 0..10 {
        let mut ev = sample_apply_edits_event(45_000, 0);
        ev.tool = "batch_search".to_owned();
        ev.surface = TelemetrySurface::Mcp;
        mixed_search.push(ev);
    }
    for _ in 0..10 {
        let mut ev = sample_apply_edits_event(1_200_000, 0);
        ev.tool = "batch_search".to_owned();
        ev.surface = TelemetrySurface::Cli;
        mixed_search.push(ev);
    }
    let summary_mixed = aggregate_events(&read_result(mixed_search), &TelemetryFilter::default());
    let recs_mixed = evaluate_telemetry_decisions(&summary_mixed, Some(true), "");
    assert!(
        !recs_mixed
            .iter()
            .any(|r| r.id == "telemetry-slow-batch_search"),
        "fast MCP batch_search skewed only by cold CLI calls must not fire false alert: {recs_mixed:?}"
    );

    // F10: mitigated corrupted-host-args drops contradictory config directive and lowers severity.
    let mut corr_ev = sample_apply_edits_event(10_000, 0);
    corr_ev.ok = false;
    corr_ev.error_code = Some("corrupted_host_args".to_owned());
    let summary_corr = aggregate_events(
        &read_result(vec![corr_ev.clone(), corr_ev]),
        &TelemetryFilter::default(),
    );
    let recs_corr = evaluate_telemetry_decisions_with_context(
        &summary_corr,
        &TelemetryDecisionContext {
            spill_enabled: Some(true),
            tool_loading: Some("lazy"),
            acp_eager_risk: Some(true),
            edits_format: Some("string"),
            target_flag: "",
        },
    );
    let corr_rec = recs_corr
        .iter()
        .find(|r| r.id == "telemetry-corrupted-host-args")
        .ok_or("expected telemetry-corrupted-host-args")?;
    assert_eq!(
        corr_rec.severity, "info",
        "mitigated corrupted-host-args should be info: {corr_rec:?}"
    );

    // F9a: one-shot `--cli search` skips throwaway in-memory trigram indexing when disk cache is off.
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("sample.rs"), "pub fn needle_token() {}\n")?;
    let telem_dir = tmp.path().join("telem");
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .args(["--cli", "search", "--text", "needle_token"])
        .current_dir(tmp.path())
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env_remove("AGY_FAST_INDEX_DISK_CACHE")
        .output()?;
    assert!(out.status.success(), "cli search failed: {:?}", out.status);
    let raw_events = fs::read_to_string(telem_dir.join("events.jsonl"))?;
    let search_ev: serde_json::Value = raw_events
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .find(|v| v.get("tool").and_then(serde_json::Value::as_str) == Some("batch_search"))
        .ok_or("missing batch_search telemetry event")?;
    assert_eq!(
        search_ev
            .get("trigram_misses")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0),
        0,
        "one-shot --cli search must skip throwaway trigram indexing: {search_ev}"
    );
    Ok(())
}
