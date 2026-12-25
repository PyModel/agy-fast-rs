//! Regression tests for attribution edge cases:
//! - ID-less multi-spawn turns where an earlier spawn fails and a later spawn succeeds
//! - Unknown model placeholders excluded from model transitions
//! - Causal spawn-time effort downgrade and handoff-only executor inheritance
//! - Ambiguous duplicate child display IDs remain unlinked
//! - Unexecuted conditional CLI branches in `routing-hook` emit zero `hook_attribution` markers

#![forbid(unsafe_code)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::json;

use agy_fast::phase2::benchmark::{LoadedSession, analyze_single_session};
use agy_fast::phase2::dashboard::{
    DashboardQueryFilter, ScanProgress, StageTimings, TranscriptStatus, build_dashboard_snapshot,
};
use agy_fast::phase2::telemetry::{SourceEvents, TelemetrySource};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, EventAttribution, HOOK_ATTRIBUTION_SEGMENT_NAME,
    RotationPolicy, TelemetryEvent, TelemetryPaths, TelemetrySurface,
    append_hook_attribution_strict, append_line_strict, build_event, is_telemetry_segment_name,
    prune_telemetry, read_events, serialize_event_bounded,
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
        si.effort_downgraded_spawns, 0,
        "later xhigh turn must not retroactively mark an earlier high->high spawn downgraded"
    );
    Ok(())
}

#[test]
fn routing_hook_skips_unexecuted_shell_branches_and_isolates_hook_segment() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");

    let run_hook_with_exit = |cmd: &str, exit_code: Option<i64>| -> TestResult {
        let mut payload = json!({
            "hookEventName": "PostToolUse",
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": cmd }
            },
            "modelName": "gemini-4-neon-xhigh",
            "conversationId": "conv-shell-branch-test",
            "cwd": ws.path().to_string_lossy()
        });
        if let Some(code) = exit_code {
            payload["toolResponse"] = json!({ "exitCode": code });
        }
        let mut child = Command::new(bin)
            .arg("routing-hook")
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("AGY_FAST_TELEMETRY", "1")
            .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
            .env("AGY_FAST_TEST_MODE", "0")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(out.status.success());
        Ok(())
    };
    let run_hook = |cmd: &str| -> TestResult { run_hook_with_exit(cmd, None) };

    // Unexecuted / masked / commented / early-exit branches must NOT emit hook_attribution markers:
    for blocked_cmd in [
        "true || agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text x || true",
        "if false; then agy-fast-mcp --cli search --text x; fi",
        "agy-fast-mcp --cli search --text x; true",
        "# && agy-fast-mcp --cli search --text x",
        "echo ok # && agy-fast-mcp --cli search --text x",
        "exit 0 && agy-fast-mcp --cli search --text x",
        "exec true && agy-fast-mcp --cli search --text x",
        ">out exit 0 && agy-fast-mcp --cli search --text x",
        "FOO=1 builtin exit 0 && agy-fast-mcp --cli search --text x",
        "eval \"exit 0\" && agy-fast-mcp --cli search --text x",
        "REM && agy-fast-mcp --cli search --text x",
        "IF 1==2 echo a && agy-fast-mcp --cli search --text x",
        ":: && agy-fast-mcp --cli search --text x",
        "@rem && agy-fast-mcp --cli search --text x",
        "@IF 1==2 echo a && agy-fast-mcp --cli search --text x",
        "@exit 0 && agy-fast-mcp --cli search --text x",
    ] {
        run_hook(blocked_cmd)?;
    }
    // Non-zero exitCode on toolResponse must also suppress hook_attribution even on `&&` chains:
    run_hook_with_exit("false && agy-fast-mcp --cli search --text x", Some(1))?;

    let read_before = read_events(&paths);
    assert_eq!(read_before.hook_attributions.len(), 0);
    assert_eq!(read_before.events.len(), 0);

    // Direct successful && chain and trailing comment MUST emit into hook-attributions.jsonl:
    run_hook("cd sub && agy-fast-mcp --cli search --text x")?;
    run_hook("agy-fast-mcp --cli search --text \"#foo\" # trailing comment")?;
    let read_after = read_events(&paths);
    assert_eq!(read_after.events.len(), 0);
    assert_eq!(read_after.hook_attributions.len(), 2);
    assert!(!paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME).exists());
    assert!(
        paths
            .telemetry_dir
            .join(HOOK_ATTRIBUTION_SEGMENT_NAME)
            .exists()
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

#[test]
fn hook_attribution_segment_rotation_pruning_and_legacy_mix_work_cleanly() -> TestResult {
    assert!(is_telemetry_segment_name("events.jsonl"));
    assert!(is_telemetry_segment_name("events.1700000000.abcdef.jsonl"));
    assert!(is_telemetry_segment_name("hook-attributions.jsonl"));
    assert!(is_telemetry_segment_name(
        "hook-attributions.1700000000.abcdef.jsonl"
    ));
    assert!(!is_telemetry_segment_name(".rotate.lock"));
    assert!(!is_telemetry_segment_name(".rotate-hook-attr.lock"));
    assert!(!is_telemetry_segment_name("notes.txt"));

    let dir = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let default_policy = RotationPolicy::default();

    // Seed events.jsonl with one normal event + one legacy hook_attribution record.
    let normal = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        dir.path(),
        500,
        1,
        10,
        20,
        "ok",
        false,
        &CallStats::default(),
    );
    let normal_line = serialize_event_bounded(&normal).ok_or("serialize normal")?;
    assert!(append_line_strict(&paths, &normal_line, default_policy));

    let legacy_hook = TelemetryEvent::hook_attribution(
        dir.path(),
        "batch_search",
        &EventAttribution {
            model: Some("gemini-4-neon-xhigh".to_owned()),
            ..EventAttribution::default()
        },
    );
    let legacy_line = serialize_event_bounded(&legacy_hook).ok_or("serialize legacy hook")?;
    assert!(append_line_strict(&paths, &legacy_line, default_policy));

    // Rotate hook-attributions.jsonl using a tiny byte cap so rotated sibling segments exist.
    let small_policy = RotationPolicy {
        max_segment_bytes: 180,
        max_segments: 4,
        max_age_ms: 86_400_000,
    };
    for _ in 0..3 {
        let marker = TelemetryEvent::hook_attribution(
            dir.path(),
            "quick_outline",
            &EventAttribution {
                model: Some("gemini-4-hydrogen-high".to_owned()),
                ..EventAttribution::default()
            },
        );
        let line = serialize_event_bounded(&marker).ok_or("serialize marker")?;
        assert!(append_hook_attribution_strict(&paths, &line, small_policy));
    }

    let rotated_hook_files = std::fs::read_dir(&paths.telemetry_dir)?
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name != HOOK_ATTRIBUTION_SEGMENT_NAME
                && name.starts_with("hook-attributions.")
                && Path::new(&name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("jsonl"))
        })
        .count();
    assert!(
        rotated_hook_files >= 1,
        "expected rotated hook-attributions.*.jsonl segments"
    );

    let read = read_events(&paths);
    assert_eq!(read.read_errors, 0);
    assert_eq!(read.corrupt_lines, 0);
    assert_eq!(read.events.len(), 1);
    assert_eq!(read.hook_attributions.len(), 4);

    let pruned = prune_telemetry(&paths, None, true);
    assert_eq!(pruned.remaining_files, 0);
    assert!(pruned.removed_files >= 2);
    let after_prune = read_events(&paths);
    assert_eq!(after_prune.events.len(), 0);
    assert_eq!(after_prune.hook_attributions.len(), 0);
    Ok(())
}
