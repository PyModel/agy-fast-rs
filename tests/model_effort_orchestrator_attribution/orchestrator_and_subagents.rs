use std::fs;

use serde_json::{Value, json};

use agy_fast::phase2::benchmark::{
    AnalyzedFileOutcome, analyze_single_session, load_single_analyzed_file,
    load_transcript_jsonl_file,
};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, DashboardSnapshot, ScanProgress, StageTimings, TranscriptStatus,
    build_dashboard_snapshot, render_offline_export_html,
};
use agy_fast::phase2::telemetry::{SourceEvents, TelemetrySource};

use super::urls::{ALLOWED_ISSUE_ORIGIN, assert_only_allowed_https_urls};
use super::{TestResult, make_paths};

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
