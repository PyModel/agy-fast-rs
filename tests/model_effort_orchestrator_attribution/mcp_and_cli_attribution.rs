use std::collections::HashMap;
use std::fs;
use std::time::Duration;

use serde_json::{Value, json};

use agy_fast::phase2::telemetry::{TelemetryFilter, aggregate_events};
use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
use agy_fast::utils::telemetry::TelemetrySurface::{Cli, Mcp};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, HOOK_ATTRIBUTION_TOOL, HookOutcome,
    TraceContext, flush_background, hash_session_key, read_events,
};

use super::{TestResult, make_paths, run_bin_with_stdin};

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
