use serde_json::json;

use agy_fast::phase2::benchmark::{LoadedSession, analyze_single_session};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, ScanProgress, StageTimings, TranscriptStatus, build_dashboard_snapshot,
};
use agy_fast::phase2::telemetry::{SourceEvents, TelemetrySource};

use super::{TestResult, make_paths};

#[test]
fn idless_multi_spawn_failure_does_not_misattribute_second_child() -> TestResult {
    let session = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-4-neon-xhigh",
            "tool_calls": [
                { "name": "invoke_subagent", "args": { "TypeName": "\"first\"", "Model": "\"pro\"" } },
                { "name": "invoke_subagent", "args": { "TypeName": "\"second\"", "Model": "\"inherit\"" } }
            ]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1,
            "type": "GENERIC",
            "content": "Error: first subagent failed"
        }))?,
        serde_json::from_value(json!({
            "step_index": 2,
            "type": "GENERIC",
            "content": "Created the following subagent:\n{\"conversationId\":\"22222222-1111-4111-8111-222222222222\"}"
        }))?,
    ]);

    let analyzed = analyze_single_session(&session, "CLI", "parent-multi");
    assert_eq!(analyzed.spawns.len(), 1);
    assert_eq!(analyzed.spawns[0].target, "second");
    assert_eq!(
        analyzed.spawns[0].requested_model.as_deref(),
        Some("inherit")
    );
    assert_eq!(
        analyzed.spawns[0].child_session_id,
        "22222222-1111-4111-8111-222222222222"
    );
    Ok(())
}

#[test]
fn explicit_results_are_reserved_and_ambiguous_ids_stay_unlinked() -> TestResult {
    let call = json!({"name": "invoke_subagent", "args": {"TypeName": "first"}});
    let named = json!({"name": "invoke_subagent", "id": "c2", "args": {"TypeName": "second"}});
    let result = json!({
        "step_index": 1, "type": "GENERIC", "tool_call_id": "c2",
        "content": "Created the following subagent:\n{\"conversationId\":\"child-1234\"}"
    });
    let failure = json!({"step_index": 2, "type": "GENERIC", "content": "Error: denied"});
    for (first, second_result, expected) in [
        (&call, &failure, 1),
        (&named, &failure, 0),
        (&call, &result, 0),
    ] {
        let session = LoadedSession::new(vec![
            serde_json::from_value(json!({
                "step_index": 0, "type": "PLANNER_RESPONSE", "model": "z-high",
                "tool_calls": [first, named]
            }))?,
            serde_json::from_value(result.clone())?,
            serde_json::from_value(second_result.clone())?,
        ]);
        let analyzed = analyze_single_session(&session, "CLI", "parent");
        assert_eq!(analyzed.spawns.len(), expected);
        if let Some(spawn) = analyzed.spawns.first() {
            assert_eq!(spawn.target, "second");
        }
    }
    Ok(())
}

#[test]
fn oversized_planner_indices_cannot_wrap_to_a_result() -> TestResult {
    let session = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": i64::MAX, "type": "PLANNER_RESPONSE", "model": "z-high",
            "tool_calls": [{"name":"invoke_subagent"}]
        }))?,
        serde_json::from_value(json!({
            "step_index": i64::MIN, "type": "GENERIC",
            "content": "Created the following subagent:\n{\"conversationId\":\"child-1234\"}"
        }))?,
    ]);
    let analyzed = analyze_single_session(&session, "CLI", "parent");
    assert_eq!(analyzed.spawns.len(), 0);
    Ok(())
}

#[test]
fn call_id_pairing_prevents_parallel_same_turn_read_file_and_swarm_mismatches() -> TestResult {
    let paired_session = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh",
            "tool_calls": [
                { "id": "c-read", "name": "read_file", "args": { "Path": "x.json" } },
                { "id": "c-sub", "name": "invoke_subagent", "args": { "TypeName": "\"research\"" } },
                { "id": "c-swarm", "name": "swarm", "args": { "action": "\"add\"", "name": "\"w1\"" } }
            ]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1, "type": "GENERIC", "tool_call_id": "c-read",
            "content": "{\"status\":\"added\",\"conversation_id\":\"ffffffff-1111-4111-8111-111111111111\"}"
        }))?,
        serde_json::from_value(json!({
            "step_index": 2, "type": "GENERIC", "tool_call_id": "c-sub",
            "content": "Error: subagent denied"
        }))?,
        serde_json::from_value(json!({
            "step_index": 3, "type": "GENERIC", "tool_call_id": "c-swarm",
            "content": "{\"status\":\"added\",\"conversation_id\":\"eeeeeeee-2222-4222-8222-222222222222\"}"
        }))?,
    ]);
    let paired = analyze_single_session(&paired_session, "CLI", "parent-call-id");
    assert_eq!(paired.spawns.len(), 1);
    assert_eq!(paired.spawns[0].tool, "swarm");
    assert_eq!(
        paired.spawns[0].child_session_id,
        "eeeeeeee-2222-4222-8222-222222222222"
    );
    Ok(())
}

#[test]
fn unknown_model_placeholders_do_not_create_model_transitions() -> TestResult {
    let session = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh",
            "input_tokens": 5000, "cache_read_tokens": 15000, "output_tokens": 100
        }))?,
        serde_json::from_value(json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "model": "(unknown)",
            "input_tokens": 19000, "cache_read_tokens": 1000, "output_tokens": 50
        }))?,
        serde_json::from_value(json!({
            "step_index": 2, "type": "PLANNER_RESPONSE", "model": "unknown",
            "input_tokens": 19000, "cache_read_tokens": 1000, "output_tokens": 50
        }))?,
        serde_json::from_value(json!({
            "step_index": 3, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh",
            "input_tokens": 19000, "cache_read_tokens": 1000, "output_tokens": 100
        }))?,
    ]);

    let analyzed = analyze_single_session(&session, "CLI", "unknown-mid");
    assert_eq!(analyzed.bench.mid_turn_model_switches, 0);
    assert_eq!(analyzed.bench.cross_family_mid_turn_switches, 0);
    assert_eq!(analyzed.model_transitions.len(), 0);
    assert_eq!(analyzed.bench.cache_miss.model_switch, 0);
    assert_eq!(analyzed.bench.cache_miss.orchestrator_handoff, 0);
    Ok(())
}

#[test]
fn later_parent_upgrade_never_retroactively_downgrades_earlier_spawn_and_duplicate_child_ids_stay_unlinked()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let child_early_id = "aaaaaaaa-1111-4111-8111-aaaaaaaaaaaa";
    let dup_child_id = "bbbbbbbb-2222-4222-8222-bbbbbbbbbbbb";

    // Parent starts on high, spawns child_early (high), later switches mid-turn to xhigh
    // and spawns dup_child (whose ID collides across two distinct transcripts).
    let parent_loaded = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-hydrogen-high",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "TypeName": "\"early\"", "Model": "\"inherit\"" } }]
        }))?,
        serde_json::from_value(json!({
            "step_index": 1, "type": "GENERIC",
            "content": format!("Created the following subagent:\n{{\"conversationId\":\"{child_early_id}\"}}")
        }))?,
        serde_json::from_value(json!({
            "step_index": 2, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "TypeName": "\"late\"", "Model": "\"inherit\"" } }]
        }))?,
        serde_json::from_value(json!({
            "step_index": 3, "type": "GENERIC",
            "content": format!("Created the following subagent:\n{{\"conversationId\":\"{dup_child_id}\"}}")
        }))?,
    ]);
    let child_early = LoadedSession::new(vec![serde_json::from_value(json!({
        "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-hydrogen-high"
    }))?]);
    let dup_a = LoadedSession::new(vec![serde_json::from_value(json!({
        "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh"
    }))?]);
    let dup_b = LoadedSession::new(vec![serde_json::from_value(json!({
        "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-carbon-low"
    }))?]);

    let sessions = vec![
        analyze_single_session(&parent_loaded, "CLI", "parent-causal"),
        analyze_single_session(&child_early, "CLI", child_early_id),
        analyze_single_session(&dup_a, "CLI", dup_child_id),
        analyze_single_session(&dup_b, "App", dup_child_id),
    ];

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

    assert!(snap.conservation.ok && snap.conservation.drift_count == 0);
    let si = &snap.transcripts.subagent_inheritance;
    assert_eq!(si.total_spawns, 2);
    assert_eq!(
        si.linked_spawns, 1,
        "ambiguous duplicate child ID stays unlinked"
    );
    assert_eq!(si.unlinked_spawns, 1);
    assert_eq!(
        si.orchestrator_parent_spawns, 0,
        "a later handoff cannot change the only linked spawn"
    );
    assert_eq!(
        si.effort_downgraded_spawns, 0,
        "later xhigh turn must not retroactively mark an earlier high->high spawn downgraded"
    );
    Ok(())
}

#[test]
fn unknown_model_turn_does_not_inherit_prior_handoff_or_effort_and_case_only_model_is_no_switch()
-> TestResult {
    let dir = tempfile::tempdir()?;
    let child_id = "cccccccc-3333-4333-8333-cccccccccccc";
    let parent_loaded = LoadedSession::new(vec![
        serde_json::from_value(json!({
            "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-neon-xhigh",
            "input_tokens": 5000, "cache_read_tokens": 15000, "output_tokens": 100
        }))?,
        serde_json::from_value(json!({
            "step_index": 1, "type": "PLANNER_RESPONSE", "model": "Gemini-4-Hydrogen-High",
            "input_tokens": 18000, "cache_read_tokens": 2000, "output_tokens": 100
        }))?,
        serde_json::from_value(json!({
            "step_index": 2, "type": "PLANNER_RESPONSE", "model": "gemini-4-hydrogen-high",
            "input_tokens": 18000, "cache_read_tokens": 2000, "output_tokens": 100
        }))?,
        serde_json::from_value(json!({
            "step_index": 3, "type": "USER_INPUT"
        }))?,
        serde_json::from_value(json!({
            "step_index": 4, "type": "PLANNER_RESPONSE", "model": "(unknown)",
            "tool_calls": [{ "name": "invoke_subagent", "args": { "TypeName": "\"unknown-turn\"", "Model": "\"inherit\"" } }]
        }))?,
        serde_json::from_value(json!({
            "step_index": 5, "type": "GENERIC",
            "content": format!("Created the following subagent:\n{{\"conversationId\":\"{child_id}\"}}")
        }))?,
    ]);
    let child_loaded = LoadedSession::new(vec![serde_json::from_value(json!({
        "step_index": 0, "type": "PLANNER_RESPONSE", "model": "gemini-4-hydrogen-high"
    }))?]);

    let parent = analyze_single_session(&parent_loaded, "CLI", "parent-unknown-after-handoff");
    // Only neon-xhigh -> Hydrogen-High counts as a switch; case-only change must NOT.
    assert_eq!(parent.bench.mid_turn_model_switches, 1);
    assert_eq!(parent.bench.cache_miss.model_switch, 1);
    assert_eq!(parent.spawns.len(), 1);
    assert!(!parent.spawns[0].from_mid_turn_handoff);
    assert_eq!(parent.spawns[0].parent_max_effort_rank_at_spawn, None);

    let sessions = vec![
        parent,
        analyze_single_session(&child_loaded, "CLI", child_id),
    ];
    let snap = build_dashboard_snapshot(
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
    assert!(snap.conservation.ok && snap.conservation.drift_count == 0);
    let si = &snap.transcripts.subagent_inheritance;
    assert_eq!(si.total_spawns, 1);
    assert_eq!(si.linked_spawns, 1);
    assert_eq!(si.executor_step_inherited_spawns, 0);
    assert_eq!(si.effort_downgraded_spawns, 0);
    Ok(())
}
