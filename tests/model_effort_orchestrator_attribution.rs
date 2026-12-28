//! End-to-end, concurrency, differential, and property tests for deterministic
//! model, reasoning-effort, Orchestrator-handoff, subagent-inheritance, and W3C/SEP-414 attribution.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use proptest::prelude::*;
use serde_json::{Value, json};

#[path = "support/urls.rs"]
mod urls;
use urls::{ALLOWED_ISSUE_ORIGIN, assert_only_allowed_https_urls};

use agy_fast::phase2::benchmark::{
    AnalyzedFileOutcome, analyze_single_session, load_single_analyzed_file,
    load_transcript_jsonl_file,
};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, DashboardSnapshot, ScanProgress, StageTimings, TranscriptStatus,
    build_dashboard_snapshot, render_offline_export_html,
};
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, aggregate_events,
};
use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::utils::telemetry::TelemetrySurface::{Cli, Mcp};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, HOOK_ATTRIBUTION_TOOL, HookOutcome,
    ReasoningEffort, TelemetryPaths, TraceContext, flush_background, hash_session_key,
    parse_model_id, parse_traceparent, read_events,
};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_paths(dir: &Path) -> TelemetryPaths {
    let telem = dir.join("telemetry");
    TelemetryPaths {
        cache_dir: dir.to_path_buf(),
        strict_dirs: vec![dir.to_path_buf(), telem.clone()],
        telemetry_dir: telem,
    }
}

fn run_bin_with_stdin(
    args: &[&str],
    home: &Path,
    paths: &TelemetryPaths,
    extra_env: &[(&str, &str)],
    stdin_payload: Option<&str>,
) -> Result<std::process::Output, Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
        .env("AGY_FAST_TELEMETRY", "1")
        .env_remove("TRACEPARENT")
        .env_remove("traceparent")
        .env_remove("BAGGAGE")
        .env_remove("baggage")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    if let Some(body) = stdin_payload
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(body.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}

#[test]
fn parses_all_observed_antigravity_models_and_effort_levels() {
    let cases = [
        (
            "gemini-4-neon-xhigh",
            "gemini-4-neon",
            ReasoningEffort::Xhigh,
        ),
        ("gemini-4-neon-high", "gemini-4-neon", ReasoningEffort::High),
        (
            "gemini-4-neon-medium",
            "gemini-4-neon",
            ReasoningEffort::Medium,
        ),
        ("gemini-4-neon-low", "gemini-4-neon", ReasoningEffort::Low),
        (
            "gemini-4-hydrogen-tiered-xhigh",
            "gemini-4-hydrogen-tiered",
            ReasoningEffort::Xhigh,
        ),
        (
            "gemini-4-hydrogen-tiered-high",
            "gemini-4-hydrogen-tiered",
            ReasoningEffort::High,
        ),
        (
            "gemini-4-hydrogen-high",
            "gemini-4-hydrogen",
            ReasoningEffort::High,
        ),
        (
            "gemini-4-carbon-high",
            "gemini-4-carbon",
            ReasoningEffort::High,
        ),
        (
            "gemini-4-carbon-medium",
            "gemini-4-carbon",
            ReasoningEffort::Medium,
        ),
        (
            "gemini-4-helium-xhigh",
            "gemini-4-helium",
            ReasoningEffort::Xhigh,
        ),
        (
            "claude-sonnet-4-6-medium",
            "claude-sonnet-4-6",
            ReasoningEffort::Medium,
        ),
        (
            "claude-opus-4-6-thinking-max",
            "claude-opus-4-6-thinking",
            ReasoningEffort::Max,
        ),
        ("gpt-5.4-extra-high", "gpt-5.4", ReasoningEffort::Xhigh),
        ("Gemini Neon (XHigh)", "gemini-neon", ReasoningEffort::Xhigh),
        (
            "Orchestrator (Neon)",
            "orchestrator-neon",
            ReasoningEffort::Implicit,
        ),
        ("gemini-pro", "gemini-pro", ReasoningEffort::Implicit),
        ("(unknown)", "(unknown)", ReasoningEffort::Unknown),
        ("", "(unknown)", ReasoningEffort::Unknown),
    ];

    for (raw, want_family, want_effort) in cases {
        let parsed = parse_model_id(raw);
        assert_eq!(parsed.family, want_family, "family mismatch for {raw:?}");
        assert_eq!(parsed.effort, want_effort, "effort mismatch for {raw:?}");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_parse_model_id_is_total_and_never_panics(raw in "\\PC{0,160}") {
        let parsed = parse_model_id(&raw);
        prop_assert!(!parsed.family.is_empty());
        prop_assert!(!parsed.effort.as_str().is_empty());
    }

    #[test]
    fn prop_traceparent_accepts_valid_and_rejects_zero_or_ff(
        trace_id in "[0-9a-f]{32}",
        span_id in "[0-9a-f]{16}",
        flags in "[0-9a-f]{2}",
    ) {
        let valid = format!("00-{trace_id}-{span_id}-{flags}");
        let res = parse_traceparent(&valid);
        let all_zero_trace = trace_id.bytes().all(|b| b == b'0');
        let all_zero_span = span_id.bytes().all(|b| b == b'0');
        if all_zero_trace || all_zero_span {
            prop_assert!(res.is_none());
        } else {
            prop_assert_eq!(res, Some((trace_id.clone(), span_id.clone())));
        }
        let invalid_version = format!("ff-{trace_id}-{span_id}-{flags}");
        prop_assert!(parse_traceparent(&invalid_version).is_none());
    }

    #[test]
    fn prop_hash_session_key_is_16_hex_and_never_echoes_uuid(
        a in "[0-9a-f]{8}",
        b in "[0-9a-f]{4}",
        c in "[0-9a-f]{4}",
        d in "[0-9a-f]{4}",
        e in "[0-9a-f]{12}",
    ) {
        let uuid = format!("{a}-{b}-{c}-{d}-{e}");
        let key = hash_session_key(&uuid).ok_or_else(|| TestCaseError::fail("expected hash"))?;
        prop_assert_eq!(key.len(), 16);
        prop_assert!(key.bytes().all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase()));
        prop_assert_ne!(key.as_str(), uuid.as_str());
        prop_assert!(!key.contains(&e));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn mcp_sep414_concurrent_calls_isolate_trace_and_never_contaminate_unattributed() -> TestResult
{
    let ws = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let paths = make_paths(cache.path());
    fs::create_dir_all(&paths.telemetry_dir)?;
    fs::write(ws.path().join("alpha.rs"), "pub fn alpha_needle() {}\n")?;
    fs::write(ws.path().join("beta.rs"), "pub fn beta_needle() {}\n")?;
    fs::write(ws.path().join("gamma.rs"), "pub fn gamma_needle() {}\n")?;

    let mut env = HashMap::new();
    env.insert(
        "AGY_FAST_TELEMETRY_DIR".to_owned(),
        paths.telemetry_dir.to_string_lossy().into_owned(),
    );
    env.insert("AGY_FAST_TELEMETRY".to_owned(), "1".to_owned());

    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some(env),
        ..AgyFastServerOptions::default()
    })
    .map_err(std::io::Error::other)?;

    let cwd_str = ws.path().to_string_lossy().into_owned();
    let trace_a = "11111111111111111111111111111111";
    let trace_b = "22222222222222222222222222222222";
    let raw_uuid_a = "aaaaaaaa-1111-4111-8111-111111111111";
    let raw_uuid_b = "bbbbbbbb-2222-4222-8222-222222222222";
    let hash_a = hash_session_key(raw_uuid_a).ok_or("hash a")?;
    let hash_b = hash_session_key(raw_uuid_b).ok_or("hash b")?;

    // Pipeline initialize + 3 interleaved batch_search calls (A attributed, B attributed, C unattributed)
    // in a single JSON-RPC batch so they execute concurrently over one stdio pipe.
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "1.0" }
        }
    });
    let batch = json!([
        {
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd_str,
                    "queries": [{ "type": "text", "pattern": "alpha_needle" }]
                },
                "_meta": {
                    "traceparent": format!("00-{trace_a}-aaaaaaaaaaaaaaaa-01"),
                    "baggage": format!("gen_ai.request.model=gemini-4-neon-xhigh,gen_ai.conversation.id={raw_uuid_a}")
                }
            }
        },
        {
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd_str,
                    "queries": [{ "type": "text", "pattern": "beta_needle" }]
                },
                "_meta": {
                    "traceparent": format!("00-{trace_b}-bbbbbbbbbbbbbbbb-01"),
                    "baggage": format!("agy.model=gemini-4-hydrogen-high,agy.conversation_id={raw_uuid_b}")
                }
            }
        },
        {
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": {
                "name": "batch_search",
                "arguments": {
                    "cwd": cwd_str,
                    "queries": [{ "type": "text", "pattern": "gamma_needle" }]
                }
            }
        }
    ]);

    let reqs = format!(
        "{}\n{}\n",
        serde_json::to_string(&init)?,
        serde_json::to_string(&batch)?
    );
    let mut out = Vec::new();
    server.listen(reqs.as_bytes(), &mut out).await;
    flush_background(Duration::from_secs(5));

    let raw_jsonl = fs::read_to_string(paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME))?;
    assert!(
        !raw_jsonl.contains(raw_uuid_a) && !raw_jsonl.contains(raw_uuid_b),
        "raw session UUIDs must never be persisted to telemetry JSONL: {raw_jsonl}"
    );

    let read = read_events(&paths);
    assert_eq!(read.events.len(), 3, "expected 3 batch_search events");

    let ev_a = read
        .events
        .iter()
        .find(|e| e.trace_id.as_deref() == Some(trace_a))
        .ok_or("missing event A")?;
    assert_eq!(ev_a.model.as_deref(), Some("gemini-4-neon-xhigh"));
    assert_eq!(ev_a.effort.as_deref(), Some("xhigh"));
    assert_eq!(ev_a.session_key.as_deref(), Some(hash_a.as_str()));

    let ev_b = read
        .events
        .iter()
        .find(|e| e.trace_id.as_deref() == Some(trace_b))
        .ok_or("missing event B")?;
    assert_eq!(ev_b.model.as_deref(), Some("gemini-4-hydrogen-high"));
    assert_eq!(ev_b.effort.as_deref(), Some("high"));
    assert_eq!(ev_b.session_key.as_deref(), Some(hash_b.as_str()));

    let ev_c = read
        .events
        .iter()
        .find(|e| e.trace_id.is_none())
        .ok_or("missing unattributed event C")?;
    assert_eq!(ev_c.model, None, "unattributed call must not inherit model");
    assert_eq!(ev_c.effort, None);
    assert_eq!(ev_c.session_key, None);

    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.calls, 3);
    assert_eq!(summary.attribution.attributed_calls, 2);
    assert_eq!(summary.attribution.unattributed_calls, 1);
    assert_eq!(summary.attribution.traced_calls, 2);
    assert_eq!(summary.attribution.session_correlated_calls, 2);
    Ok(())
}

#[test]
fn cli_traceparent_and_hooks_attribute_without_double_counting() -> TestResult {
    let home = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let paths = make_paths(cache.path());
    fs::create_dir_all(&paths.telemetry_dir)?;
    fs::write(ws.path().join("demo.rs"), "pub fn needle_cli() {}\n")?;

    let raw_conv = "cccccccc-3333-4333-8333-333333333333";
    let raw_root = "dddddddd-4444-4444-8444-444444444444";
    let trace_cli = "33333333333333333333333333333333";

    // 1) --cli with TRACEPARENT + BAGGAGE -> attributed.
    let workspace = ws.path().to_string_lossy();
    let search = [
        "--cli",
        "search",
        "--path",
        &workspace,
        "--text",
        "needle_cli",
    ];
    let out_traced = run_bin_with_stdin(
        &search,
        home.path(),
        &paths,
        &[
            (
                "TRACEPARENT",
                &format!("00-{trace_cli}-cccccccccccccccc-01"),
            ),
            (
                "BAGGAGE",
                &format!("agy.model=gemini-4-carbon-high,agy.conversation_id={raw_conv}"),
            ),
        ],
        None,
    )?;
    assert!(out_traced.status.success());

    // 2) --cli without TRACEPARENT / BAGGAGE -> strictly unattributed.
    let out_plain = run_bin_with_stdin(&search, home.path(), &paths, &[], None)?;
    assert!(out_plain.status.success());

    // 3) session-start hook with modelName + conversationId + rootConversationId -> attributed.
    let ss_payload = json!({
        "modelName": "gemini-4-neon-xhigh",
        "conversationId": raw_conv,
        "rootConversationId": raw_root,
        "workspacePaths": [workspace]
    })
    .to_string();
    let out_ss = run_bin_with_stdin(
        &["session-start"],
        home.path(),
        &paths,
        &[],
        Some(&ss_payload),
    )?;
    assert!(out_ss.status.success());

    // 4) routing-hook PostToolUse on MCP eager, MCP lazy call_mcp_tool, --cli run_command,
    //    plus an unrelated MCP server searching for "agy-fast" (must NOT emit hook_attribution).
    let hook_payloads = [
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "mcp_agy-fast_fast_batch_search",
                "args": {}
            },
            "modelName": "gemini-4-neon-xhigh",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "call_mcp_tool",
                "args": { "ServerName": "agy-fast_fast", "ToolName": "apply_edits" }
            },
            "modelName": "gemini-4-hydrogen-high",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "cd sub && agy-fast-mcp --cli search --text foo" }
            },
            "modelName": "gemini-4-hydrogen-high",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "call_mcp_tool",
                "args": { "ServerName": "github", "ToolName": "search", "query": "agy-fast" }
            },
            "modelName": "gemini-4-neon-xhigh",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
        // Unrelated MCP server named "fast" calling a generic "search" tool must NOT match!
        json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "call_mcp_tool",
                "args": { "ServerName": "fast", "ToolName": "search" }
            },
            "modelName": "gemini-4-neon-xhigh",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
        // Denied/failed PostToolUse must NOT emit a phantom ok:true hook_attribution!
        json!({
            "hookEventName": "PostToolUse",
            "status": "denied",
            "toolCall": {
                "name": "mcp_agy-fast_fast_batch_search",
                "args": {}
            },
            "modelName": "gemini-4-neon-xhigh",
            "conversationId": raw_conv,
            "cwd": ws.path().to_string_lossy()
        }),
    ];
    for p in hook_payloads {
        let out_rh = run_bin_with_stdin(
            &["routing-hook"],
            home.path(),
            &paths,
            &[],
            Some(&p.to_string()),
        )?;
        assert!(out_rh.status.success());
    }

    let raw_jsonl = fs::read_to_string(paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME))?;
    assert!(
        !raw_jsonl.contains(raw_conv) && !raw_jsonl.contains(raw_root),
        "raw conversation IDs must be hashed before persistence"
    );
    assert!(
        !raw_jsonl.contains(HOOK_ATTRIBUTION_TOOL),
        "{ACTIVE_SEGMENT_NAME} must contain no hook_attribution lines"
    );
    let hook_jsonl = fs::read_to_string(paths.telemetry_dir.join(HOOK_ATTRIBUTION_SEGMENT_NAME))?;
    assert!(
        !hook_jsonl.contains(raw_conv) && !hook_jsonl.contains(raw_root),
        "{HOOK_ATTRIBUTION_SEGMENT_NAME} must never store raw conversation IDs"
    );

    let read = read_events(&paths);
    assert_eq!(read.corrupt_lines, 0);
    assert_eq!(
        read.events.len(),
        3,
        "hook_attribution must not inflate events"
    );
    let start = read
        .events
        .iter()
        .find(|e| e.tool == "session_start")
        .ok_or("missing session_start telemetry")?;
    assert!(start.ok, "session_start failed: {:?}", start.error_code);
    assert_eq!(start.error_code, None);
    assert!(start.emitted_bytes > 0);
    assert_eq!(start.model.as_deref(), Some("gemini-4-neon-xhigh"));
    assert_eq!(start.effort.as_deref(), Some("xhigh"));
    // First 16 hex digits of SHA-256("agy-fast:session:v1:" + id) for the two fixture IDs.
    assert_eq!(start.session_key.as_deref(), Some("a4d2d9f30d024551"));
    assert_eq!(start.root_session_key.as_deref(), Some("60033598bd88d6a8"));
    assert_eq!(start.trace_id, None);
    assert_eq!(read.hook_attributions.len(), 4);
    let denied = &read.hook_attributions[3];
    assert_eq!(denied.observed_outcome, Some(HookOutcome::Failed));
    assert!(!denied.ok);
    assert!(
        read.hook_attributions
            .iter()
            .all(|e| e.tool == HOOK_ATTRIBUTION_TOOL && e.observed_tool.is_some())
    );

    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.calls, 3);
    assert_eq!(summary.attribution.attributed_calls, 2);
    assert_eq!(summary.attribution.unattributed_calls, 1);
    assert_eq!(summary.attribution.traced_calls, 1);
    assert_eq!(summary.attribution.hook_attributed_calls, 3);
    let observations = &summary.attribution.by_hook_tool;
    assert_eq!(observations.iter().map(|h| h.calls).sum::<u64>(), 3);

    for (surface, expected, direct) in [(Mcp, 2, 0), (Cli, 1, 2)] {
        let scoped = aggregate_events(
            &read,
            &TelemetryFilter {
                surface: Some(surface),
                ..TelemetryFilter::default()
            },
        );
        assert_eq!(scoped.calls, direct);
        assert_eq!(scoped.attribution.hook_attributed_calls, expected);
        assert_eq!(scoped.attribution.hook_session_correlated_calls, expected);
    }
    // Ensure TraceContext handles percent-encoded baggage cleanly.
    let mut meta = serde_json::Map::new();
    meta.insert(
        "baggage".to_owned(),
        Value::String("agy.model=Gemini%20Neon%20(XHigh)".to_owned()),
    );
    let tc = TraceContext::from_mcp_meta(Some(&meta));
    assert_eq!(tc.model.as_deref(), Some("Gemini Neon (XHigh)"));
    Ok(())
}

#[test]
fn orchestrator_handoffs_subagent_tree_slim_differential_and_30_conservation_checks() -> TestResult
{
    let dir = tempfile::tempdir()?;
    let brain = dir.path().join(".gemini/antigravity-cli/brain");

    let parent_id = "11111111-aaaa-4aaa-8aaa-111111111111";
    let planner_child_id = "22222222-bbbb-4bbb-8bbb-222222222222";
    let executor_child_id = "33333333-cccc-4ccc-8ccc-333333333333";
    let alias_child_id = "44444444-dddd-4ddd-8ddd-444444444444";
    let swarm_child_id = "55555555-eeee-4eee-8eee-555555555555";

    let write_tx =
        |id: &str, lines: &[Value]| -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
            let p = brain
                .join(id)
                .join(".system_generated/logs/transcript.jsonl");
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent)?;
            }
            let body: Vec<String> = lines.iter().map(Value::to_string).collect();
            fs::write(&p, format!("{}\n", body.join("\n")))?;
            Ok(p)
        };

    // Parent Orchestrator session:
    // - Turn 0: gemini-4-neon-xhigh (batch_search + invoke_subagent inherit -> child_a)
    // - Turn 1: mid-turn handoff (NO USER_INPUT) to gemini-4-hydrogen-high -> orchestrator_handoff cache miss!
    //           (batch_search + apply_edits + invoke_subagent inherit -> child_b)
    // - USER_INPUT
    // - Turn 2: manual switch to gemini-4-carbon-high -> manual_model_switch cache miss!
    //           (invoke_subagent pro -> child_c, swarm add -> child_d, PLUS false-positive read_file & manage_subagents GENERICs)
    let parent_path = write_tx(
        parent_id,
        &[
            json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "content": "<USER_REQUEST>Build feature</USER_REQUEST>",
                "created_at": "2026-12-20T10:00:00Z"
            }),
            json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-neon-xhigh",
                "created_at": "2026-12-20T10:00:02Z",
                "input_tokens": 5000,
                "cache_read_tokens": 15000,
                "output_tokens": 300,
                "tool_calls": [
                    {
                        "name": "mcp_agy-fast_fast_batch_search",
                        "args": { "queries": [{ "type": "text", "pattern": "foo" }] }
                    },
                    {
                        "name": "invoke_subagent",
                        "args": { "TypeName": "\"research\"", "Model": "\"inherit\"", "Role": "\"Planner Researcher\"" }
                    },
                    {
                        "name": "exit_plan_mode",
                        "args": {}
                    }
                ]
            }),
            json!({
                "step_index": 2,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:03Z",
                "content": "ok"
            }),
            json!({
                "step_index": 3,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:04Z",
                "content": format!("Created At: 2026-12-20T10:00:03Z\nCompleted At: 2026-12-20T10:00:04Z\nCreated the following subagent:\n{{\n  \"conversationId\": \"{planner_child_id}\"\n}}")
            }),
            json!({
                "step_index": 4,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:04Z",
                "content": "Plan mode exited."
            }),
            json!({
                "step_index": 5,
                "type": "SYSTEM_MESSAGE",
                "created_at": "2026-12-20T10:00:05Z",
                "content": "Plan mode is off: executing plan."
            }),
            json!({
                "step_index": 6,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-hydrogen-high",
                "created_at": "2026-12-20T10:00:10Z",
                "input_tokens": 18000,
                "cache_read_tokens": 2000,
                "output_tokens": 400,
                "tool_calls": [
                    {
                        "name": "mcp_agy-fast_fast_batch_search",
                        "args": { "queries": [{ "type": "text", "pattern": "bar" }] }
                    },
                    {
                        "name": "mcp_agy-fast_fast_apply_edits",
                        "args": { "edits": [{ "path": "a.rs", "hunks": [{ "target": "x", "replacement": "y" }] }] }
                    },
                    {
                        "name": "invoke_subagent",
                        "args": { "TypeName": "\"research\"", "Model": "\"inherit\"" }
                    }
                ]
            }),
            json!({
                "step_index": 7,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:11Z",
                "content": "ok"
            }),
            json!({
                "step_index": 8,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:11Z",
                "content": "ok"
            }),
            json!({
                "step_index": 9,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:12Z",
                "content": format!("Created the following subagent:\n{{\n  \"conversationId\": \"{executor_child_id}\"\n}}")
            }),
            json!({
                "step_index": 10,
                "type": "USER_INPUT",
                "content": "Switch model manually",
                "created_at": "2026-12-20T10:00:20Z"
            }),
            json!({
                "step_index": 11,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-carbon-high",
                "created_at": "2026-12-20T10:00:22Z",
                "input_tokens": 19000,
                "cache_read_tokens": 1000,
                "output_tokens": 250,
                "tool_calls": [
                    {
                        "name": "read_file",
                        "args": { "Path": "notes.json" }
                    },
                    {
                        "name": "manage_subagents",
                        "args": { "Action": "list" }
                    },
                    {
                        "name": "invoke_subagent",
                        "args": { "TypeName": "\"research\"", "Model": "\"pro\"" }
                    },
                    {
                        "name": "swarm",
                        "args": { "action": "\"add\"", "name": "\"finder\"" }
                    }
                ]
            }),
            // False-positive read_file (even containing swarm-like JSON fragments) and
            // manage_subagents(list) GENERIC outputs must be ignored!
            json!({
                "step_index": 12,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:23Z",
                "content": "Showing lines 1-2 of 2\n1: {\"status\":\"added\",\"conversation_id\":\"99999999-9999-4999-8999-999999999999\"}"
            }),
            json!({
                "step_index": 13,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:24Z",
                "content": "You have 2 active subagent(s):\n[{\"role\":\"old\",\"conversationId\":\"88888888-8888-4888-8888-888888888888\"}]"
            }),
            json!({
                "step_index": 14,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:25Z",
                "content": format!("Created the following subagent:\n{{\n  \"conversationId\": \"{alias_child_id}\"\n}}")
            }),
            json!({
                "step_index": 15,
                "type": "GENERIC",
                "created_at": "2026-12-20T10:00:26Z",
                "content": format!("Created At: 2026-12-20T10:00:25Z\nCompleted At: 2026-12-20T10:00:26Z\n{{\"status\":\"added\",\"name\":\"finder\",\"model\":\"gemini-4-carbon-high\",\"conversation_id\":\"{swarm_child_id}\"}}")
            }),
            // Same-model Plan Mode transition stays classified as plan_mode_switch (not model_switch).
            json!({
                "step_index": 16,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-carbon-high",
                "created_at": "2026-12-20T10:00:30Z",
                "input_tokens": 2000,
                "cache_read_tokens": 18000,
                "output_tokens": 100,
                "tool_calls": [{ "name": "enter_plan_mode", "args": {} }]
            }),
            json!({
                "step_index": 17,
                "type": "PLANNER_RESPONSE",
                "model": "gemini-4-carbon-high",
                "created_at": "2026-12-20T10:00:35Z",
                "input_tokens": 19500,
                "cache_read_tokens": 500,
                "output_tokens": 100
            }),
        ],
    )?;

    let make_child = |id: &str,
                      model: &str,
                      is_swarm: bool|
     -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let user_text = if is_swarm {
            "You are a worker on a swarm board."
        } else {
            "<SUBAGENT_TASK>research</SUBAGENT_TASK>"
        };
        write_tx(
            id,
            &[
                json!({
                    "step_index": 0,
                    "type": "USER_INPUT",
                    "content": user_text,
                    "created_at": "2026-12-20T10:01:00Z"
                }),
                json!({
                    "step_index": 1,
                    "type": "PLANNER_RESPONSE",
                    "model": model,
                    "created_at": "2026-12-20T10:01:02Z",
                    "input_tokens": 1000,
                    "cache_read_tokens": 3000,
                    "output_tokens": 100
                }),
            ],
        )
    };

    let planner_child_path = make_child(planner_child_id, "gemini-4-neon-xhigh", false)?;
    let executor_child_path = make_child(executor_child_id, "gemini-4-hydrogen-high", false)?;
    let alias_child_path = make_child(alias_child_id, "gemini-4-hydrogen-tiered-xhigh", false)?;
    let swarm_child_path = make_child(swarm_child_id, "gemini-4-carbon-high", true)?;

    // Differential check: streaming load_single_analyzed_file (with SlimGenericStep) MUST match
    // full load_transcript_jsonl_file + analyze_single_session identically!
    let full_session = load_transcript_jsonl_file(&parent_path)?;
    let full_analyzed = analyze_single_session(&full_session, "CLI", parent_id);
    let slim_outcome = load_single_analyzed_file(&parent_path.to_string_lossy(), None, None);
    let AnalyzedFileOutcome::Session(slim_parent) = slim_outcome else {
        return Err("expected loaded parent session".into());
    };
    let slim_parent = *slim_parent;
    assert_eq!(slim_parent.startup_model, full_analyzed.startup_model);
    assert_eq!(
        slim_parent.spawns, full_analyzed.spawns,
        "SlimGenericStep must preserve exact spawn extraction"
    );
    assert_eq!(
        slim_parent.model_transitions,
        full_analyzed.model_transitions
    );
    assert_eq!(slim_parent.turns, full_analyzed.turns);
    assert_eq!(slim_parent.bench.cache_miss, full_analyzed.bench.cache_miss);

    let mut sessions = vec![slim_parent];
    for p in [
        planner_child_path,
        executor_child_path,
        alias_child_path,
        swarm_child_path,
    ] {
        let AnalyzedFileOutcome::Session(s) =
            load_single_analyzed_file(&p.to_string_lossy(), None, None)
        else {
            return Err("expected loaded child session".into());
        };
        sessions.push(*s);
    }

    let empty_store = SourceEvents {
        source: TelemetrySource {
            label: "test".to_owned(),
            paths: make_paths(dir.path()),
        },
        read: agy_fast::utils::telemetry::ReadEventsResult::default(),
    };
    let snap = build_dashboard_snapshot(
        &[empty_store],
        true,
        "test",
        &sessions,
        &[],
        &DashboardQueryFilter::default(),
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress {
            phase: "ready".to_owned(),
            scanned_files: sessions.len(),
            total_files: sessions.len(),
            files_cached: 0,
            files_parsed: sessions.len(),
            bytes_parsed: 0,
            done: true,
        },
    );

    assert!(
        snap.conservation.ok && snap.conservation.drift_count == 0,
        "conservation drift: {:?}",
        snap.conservation.checks
    );
    assert_eq!(snap.conservation.checks.len(), 30);

    // Exact Orchestrator vs manual cache-miss split (including exit_plan_mode handoff!)
    // plus same-model enter_plan_mode remaining in plan_mode_switch.
    let cm = &snap.transcripts.metrics.cache_miss_attribution;
    assert_eq!(cm.model_switch, 2);
    assert_eq!(cm.orchestrator_handoff, 1);
    assert_eq!(cm.manual_model_switch, 1);
    assert_eq!(cm.plan_mode_switch, 1);

    // Model-filtered Orchestrator view must align top_transitions with mid_turn_switches.
    let neon_snap = build_dashboard_snapshot(
        &[SourceEvents {
            source: TelemetrySource {
                label: "test".to_owned(),
                paths: make_paths(dir.path()),
            },
            read: agy_fast::utils::telemetry::ReadEventsResult::default(),
        }],
        true,
        "test",
        &sessions,
        &[],
        &DashboardQueryFilter {
            model: Some("gemini-4-neon-xhigh".to_owned()),
            ..DashboardQueryFilter::default()
        },
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress {
            phase: "ready".to_owned(),
            scanned_files: sessions.len(),
            total_files: sessions.len(),
            files_cached: 0,
            files_parsed: sessions.len(),
            bytes_parsed: 0,
            done: true,
        },
    );
    assert!(neon_snap.conservation.ok && neon_snap.conservation.drift_count == 0);
    assert_eq!(neon_snap.transcripts.orchestrator.sessions, 0);
    assert!(
        neon_snap
            .transcripts
            .orchestrator
            .top_transitions
            .is_empty()
    );

    let orch = &snap.transcripts.orchestrator;
    assert_eq!(orch.sessions, 1);
    assert_eq!(orch.cross_family_sessions, 1);
    assert_eq!(orch.mid_turn_switches, 1);
    assert_eq!(orch.cross_family_switches, 1);
    assert_eq!(orch.handoff_cache_misses, 1);
    assert_eq!(orch.manual_switch_cache_misses, 1);
    assert_eq!(orch.agy_fast_turns, 2);
    assert_eq!(orch.agy_fast_calls, 3);

    // Per-model batch_search attribution
    let neon = snap
        .transcripts
        .by_model
        .iter()
        .find(|m| m.model == "gemini-4-neon-xhigh")
        .ok_or("missing neon")?;
    assert_eq!(neon.family, "gemini-4-neon");
    assert_eq!(neon.effort, "xhigh");
    assert_eq!(neon.agy_fast_by_tool.get("batch_search").copied(), Some(1));

    let hydro = snap
        .transcripts
        .by_model
        .iter()
        .find(|m| m.model == "gemini-4-hydrogen-high")
        .ok_or("missing hydrogen")?;
    assert_eq!(hydro.family, "gemini-4-hydrogen");
    assert_eq!(hydro.effort, "high");
    assert_eq!(hydro.agy_fast_by_tool.get("batch_search").copied(), Some(1));
    assert_eq!(hydro.agy_fast_by_tool.get("apply_edits").copied(), Some(1));

    // Exact subagent & swarm inheritance tree (and zero false matches from read_file/manage_subagents)
    let si = &snap.transcripts.subagent_inheritance;
    assert_eq!(si.total_spawns, 4);
    assert_eq!(si.linked_spawns, 4);
    assert_eq!(si.unlinked_spawns, 0);
    assert_eq!(si.inherit_spawns, 3);
    assert_eq!(si.tier_alias_spawns, 1);
    assert_eq!(si.explicit_override_spawns, 0);
    // The first child predates the parent's first handoff. The other three follow it.
    assert_eq!(si.orchestrator_parent_spawns, 3);
    // Only Turn 1 (mid-turn handoff to gemini-4-hydrogen-high) counts as executor-step inheritance
    // and effort downgrade; Turn 2 (manual switch after USER_INPUT to carbon-high) must NOT.
    assert_eq!(si.executor_step_inherited_spawns, 1);
    assert_eq!(si.effort_downgraded_spawns, 1);
    assert_eq!(si.child_orchestrator_spawns, 0);

    // Offline export round-trip preserves all new fields with only the pinned issue origin.
    let html = render_offline_export_html(&snap)?;
    assert!(!html.contains("http://"));
    assert_only_allowed_https_urls(&html, "offline export HTML", &[ALLOWED_ISSUE_ORIGIN]);
    let marker = r#"<script id="agy-fast-snapshot" type="application/json">"#;
    let start = html.find(marker).ok_or("missing marker")? + marker.len();
    let end = html[start..].find("</script>").ok_or("missing end")? + start;
    let decoded: DashboardSnapshot = serde_json::from_str(&html[start..end])?;
    assert_eq!(decoded.conservation.checks.len(), 30);
    assert_eq!(decoded.transcripts.subagent_inheritance.linked_spawns, 4);
    assert_eq!(decoded.transcripts.orchestrator.handoff_cache_misses, 1);
    Ok(())
}
