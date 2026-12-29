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
    ACTIVE_SEGMENT_NAME, CallStats, EventAttribution, HOOK_ATTRIBUTION_SEGMENT_NAME, HookOutcome,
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
fn routing_hook_skips_unexecuted_shell_branches_and_isolates_hook_segment() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");

    let run_hook_with_outcome = |cmd: &str, mut payload: serde_json::Value| -> TestResult {
        payload["hookEventName"] = json!("PostToolUse");
        payload["toolCall"]["name"] = json!("run_command");
        payload["toolCall"]["args"] = json!({"CommandLine": cmd});
        payload["modelName"] = json!("gemini-4-neon-xhigh");
        payload["conversationId"] = json!("conv-shell-branch-test");
        payload["cwd"] = json!(ws.path());
        let mut child = Command::new(bin)
            .arg("routing-hook")
            .current_dir(ws.path())
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env("GEMINI_HOME", home.path().join(".gemini"))
            .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env_remove("ANTIGRAVITY_APP_DATA_DIR")
            .env_remove("TRACEPARENT")
            .env_remove("traceparent")
            .env_remove("BAGGAGE")
            .env_remove("baggage")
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
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&out.stdout)?,
            json!({})
        );
        Ok(())
    };
    let run_hook = |cmd: &str| run_hook_with_outcome(cmd, json!({}));

    // Unexecuted / masked / commented / early-exit branches must NOT emit hook_attribution markers:
    for blocked_cmd in [
        "agy-fast-mcp --cli search --help",
        "agy-fast-mcp --cli search --help>usage.txt",
        "agy-fast-mcp --cli pack -h",
        "agy-fast-mcp --cli search $'--help'",
        "agy-fast-mcp --cli search -$'h'",
        "agy-fast-mcp --cli search $\"--help\"",
        "agy-fast-mcp --cli search $FLAG",
        "agy-fast-mcp --cli search \"$FLAG\"",
        "agy-fast-mcp --cli search -\"$H\"",
        "agy-fast-mcp --cli search --\"$FLAG\"=x",
        "agy-fast-mcp --cli search --text $QUERY",
        "agy-fast-mcp --cli search --text=$QUERY",
        "agy-fast-mcp --cli search --text \"$@\"",
        "agy-fast-mcp --cli search --text=\"$@\"",
        "agy-fast-mcp --cli search --text \"${ARR[@]}\"",
        "agy-fast-mcp --cli search --text \"${!ref}\"",
        "agy-fast-mcp --cli search --text=\"${!ref}\"",
        "agy-fast-mcp --cli search --text \"${(@)ARR}\"",
        "agy-fast-mcp --cli search --text \"${(@s: :)VAR}\"",
        "agy-fast-mcp --cli search --text \"${=VAR}\"",
        "agy-fast-mcp --cli search --text \"${^=VAR}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$@}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$*}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+${ARR[@]}}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$^=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${VAR:+$~=OTHER}\"",
        "agy-fast-mcp --cli search --text \"${A:^B}\"",
        "agy-fast-mcp --cli search \"a${A:^B}\"",
        "agy-fast-mcp --cli search --text \"${A:^^B}\"",
        "agy-fast-mcp --cli search --text \"$=VAR\"",
        "agy-fast-mcp --cli search \"$=VAR\"",
        "agy-fast-mcp --cli search --text \"$^=VAR\"",
        "agy-fast-mcp --cli search --text \"$~=VAR\"",
        "agy-fast-mcp --cli search $=VAR",
        "agy-fast-mcp --cli search --text \"$QUERY\"",
        "agy-fast-mcp --cli search --text=\"$QUERY\"",
        "agy-fast-mcp --cli search --text \"${QUERY}\"",
        "agy-fast-mcp --cli search --text \"${USER:-a@b.com}\"",
        "agy-fast-mcp --cli search --text \"${PATH_VAR:-$DEFAULT}\"",
        "echo \"${x:-a}\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text \"$\\\n@\"",
        "agy-fast-mcp --cli search --text \"$\\\n=VAR\"",
        "agy-fast-mcp --cli search \"$\\\nFLAG\"",
        "agy-fast-mcp --cli search --text \"$\\\n(echo x)\"",
        "echo \"a\\\nexit 0\n\" && agy-fast-mcp --cli search --text x",
        "echo \"a\\`\"\" # \" && agy-fast-mcp --cli search --text x",
        "echo \"\\$(exit 0)\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli check \"echo $@\"",
        "agy-fast-mcp --cli check \"echo $HOME\"",
        "agy-fast-mcp --cli search --text -- $'--help'",
        "agy-fast-mcp --cli search --text -- \"$FLAG\"",
        "agy-fast-mcp --cli search --max-results \"$N\" --help",
        "agy-fast-mcp --cli search --max-results \"$N\" $'--help'",
        "agy-fast-mcp --cli search --type \"$T\" --help",
        r"agy-fast-mcp --cli search \--help",
        r"agy-fast-mcp --cli search -\-help",
        r"agy-fast-mcp --cli search -\h",
        r"agy-fast-mcp --cli search --h\elp",
        r"agy-fast-mcp --cli outline dir\ --help",
        r"agy-fast-mcp --cli search --text \> -- --help",
        r"agy-fast-mcp --cli search --text \%FLAG%",
        r"agy-fast-mcp --cli search \%FLAG%",
        "agy-fast-mcp --cli search ^--help",
        "agy-fast-mcp --cli search --^help",
        "agy-fast-mcp --cli search ^*.rs",
        "agy-fast-mcp --cli search *^.",
        "agy-fast-mcp --cli search --text ^*.rs",
        "agy-fast-mcp --cli search --regex ^foo",
        "agy-fast-mcp --cli search {--help,x}",
        "agy-fast-mcp --cli search --text {x,--help}",
        "agy-fast-mcp --cli search --*",
        "agy-fast-mcp --cli search -*",
        "agy-fast-mcp --cli search -[h]",
        "agy-fast-mcp --cli search *",
        "agy-fast-mcp --cli search --text foo* --text --help",
        "agy-fast-mcp --cli search --text foo* -- --help",
        "agy-fast-mcp --cli search [.-]-help",
        "agy-fast-mcp --cli search [.-]h",
        "agy-fast-mcp --cli search [/-]-help",
        r"agy-fast-mcp --cli search [\-]-help",
        "agy-fast-mcp --cli search [.-]*",
        "agy-fast-mcp --cli search [[:punct:]]-help",
        "agy-fast-mcp --cli search [.[:-]-help",
        "agy-fast-mcp --cli search [.[:-]h",
        "agy-fast-mcp --cli search [.[=-]-help",
        "agy-fast-mcp --cli search [.[.-]-help",
        "agy-fast-mcp --cli search ''[.-]-help",
        "agy-fast-mcp --cli search []-]-help",
        "agy-fast-mcp --cli search **/-help",
        "agy-fast-mcp --cli search **/*",
        "agy-fast-mcp --cli search **''/--help",
        "agy-fast-mcp --cli search *''*/--help",
        "agy-fast-mcp --cli search **\"\"/--help",
        "agy-fast-mcp --cli search --text **''/*",
        "agy-fast-mcp --cli search --text **\"$EMPTY\"/*",
        "agy-fast-mcp --cli search .#--help",
        "agy-fast-mcp --cli search a#--help",
        "agy-fast-mcp --cli search %FLAG%",
        "agy-fast-mcp --cli search --text %FLAG%",
        "agy-fast-mcp --cli search \"%FLAG%\"",
        "agy-fast-mcp --cli search --text \"%QUERY%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:~0,6%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:a=b%\"",
        "agy-fast-mcp --cli search \"%FLAG: =%\"",
        "agy-fast-mcp --cli search --text \"%FLAG:y= --help %\"",
        "agy-fast-mcp --cli search \"%FLAG:~+0%\"",
        "agy-fast-mcp --cli search \"%FLAG:~0x0%\"",
        "agy-fast-mcp --cli search \"%FLAG:~%\"",
        "agy-fast-mcp --cli search %FLAG:~%",
        "agy-fast-mcp --cli search %FLAG:x=\"y\"%",
        "agy-fast-mcp --cli search %FLAG:\"\"=%",
        "agy-fast-mcp --cli search %FLAG-%",
        "agy-fast-mcp --cli search %A+B%",
        "agy-fast-mcp --cli search --text \"%ProgramFiles(x86)%\"",
        "agy-fast-mcp --cli search --git \"log --format=%H %s\"",
        "agy-fast-mcp --cli search --git \"log --format=%h:%s\"",
        "agy-fast-mcp --cli search --text 'LIKE %foo%'",
        "agy-fast-mcp --cli search --text 'foo --help '",
        "echo 'a\"' && agy-fast-mcp --cli search --text x && echo '\"b'",
        "agy-fast-mcp --cli search --text 'a''--help'",
        "agy-fast-mcp --cli search --text \"a\"\"b\"",
        "agy-fast-mcp --cli search --text \"foo\"--help",
        "agy-fast-mcp --cli search --text 'foo'--help",
        "agy-fast-mcp --cli search --text foo,--help",
        "agy-fast-mcp --cli search --text foo,\"--help\"",
        "agy-fast-mcp --cli search --text foo=--help",
        "agy-fast-mcp --cli search --text 'foo,--help,bar'",
        "agy-fast-mcp --cli search --text 'foo,\"--help\",bar'",
        "agy-fast-mcp --cli search --text 'foo,\"\"--help,bar'",
        "agy-fast-mcp --cli search --text 'foo,\"\"-h,bar'",
        "agy-fast-mcp --cli search --text 'foo=\"\"--help=bar'",
        "agy-fast-mcp --cli search --text 'foo=--help=bar'",
        "agy-fast-mcp --cli search --text --text=--help",
        "agy-fast-mcp --cli search --path --text=--help",
        "agy-fast-mcp --cli outline --cwd --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text --text=--text --text --help",
        "agy-fast-mcp --cli search \"!FLAG!\"",
        "agy-fast-mcp --cli search --text \"!FLAG!\"",
        "agy-fast-mcp --cli search --text '!FLAG!'",
        "echo \"a\u{201D}; exit 0; echo \u{201C}b\" && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text \"a\u{201D} --help \u{201C}b\"",
        "agy-fast-mcp --cli search --text=\"a\u{201D} --help \u{201C}b\"",
        "agy-fast-mcp --cli search --text 'a\u{2019}\u{00A0}--help\u{00A0}\u{2018}b'",
        "echo 'a\u{2019}\u{00A0}#x\u{2028}exit\u{00A0}0\u{2028}echo\u{00A0}\u{2018}b' && agy-fast-mcp --cli search --text x",
        "bye 0 && agy-fast-mcp --cli search --text x",
        "logout 0 && agy-fast-mcp --cli search --text x",
        "unsetopt exec && agy-fast-mcp --cli search --text x",
        "emulate zsh -c \"exit 0\" && agy-fast-mcp --cli search --text x",
        "hash -p /usr/bin/true agy-fast-mcp && agy-fast-mcp --cli search --text x",
        "hash agy-fast-mcp=/usr/bin/true && agy-fast-mcp --cli search --text x",
        "iex \"exit 0\" && agy-fast-mcp --cli search --text x",
        "Microsoft.PowerShell.Utility\\Invoke-Expression \"exit 0\" && agy-fast-mcp --cli search --text x",
        "Set-Alias agy-fast-mcp echo && agy-fast-mcp --cli search --text x",
        "Set-Item Function:agy-fast-mcp \"\" && agy-fast-mcp --cli search --text x",
        "npx -y a=b/agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text= -- --help",
        "agy-fast-mcp --cli search --text= --text --help",
        "agy-fast-mcp --cli search --text= foo",
        "agy-fast-mcp --cli search --text= --text=--help",
        "agy-fast-mcp --cli search --text= --text=\"--help\"",
        "agy-fast-mcp --cli search --text= --text=-h",
        "agy-fast-mcp --cli outline --cwd= -- --help",
        "agy-fast-mcp --cli outline --cwd= --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text== --text=--help",
        "agy-fast-mcp --cli search '--text=' --text=--help",
        "agy-fast-mcp --cli search --text = --text=--help",
        "agy-fast-mcp --cli search --text , --text=--help",
        "agy-fast-mcp --cli search --text '=' --text=--help",
        "agy-fast-mcp --cli search --text ',' --text=--help",
        "agy-fast-mcp --cli outline --cwd = --mode=--help src/lib.rs",
        "agy-fast-mcp --cli search --text foo* --text=--help",
        "agy-fast-mcp --cli search --text ==\"val\"",
        "agy-fast-mcp --cli search --text .=\"val\"",
        "npx -y agy-fast-mcp --cli search --text=\"x&ver\"",
        "npx -y agy-fast-mcp --cli search --text=\"x||ver\"",
        "npx -p \"x&ver\" agy-fast-mcp --cli search --text a",
        "npx -y agy-fast-mcp --cli search \"^--help\"",
        "agy-fast-mcp --cli search \"^--help\"",
        "agy-fast-mcp --cli search \"^-h\"",
        "agy-fast-mcp --cli search --text=\"foo,--help\"",
        "agy-fast-mcp --cli search --text=\"foo=--help\"",
        "agy-fast-mcp --cli search --text=\"foo;--help\"",
        "agy-fast-mcp --cli search --text = \"--text=--help\"",
        "agy-fast-mcp --cli search --text , \"--text=--help\"",
        "agy-fast-mcp --cli outline --cwd = \"--mode=--help\" src/lib.rs",
        "agy-fast-mcp --cli search --text \"=\" --text=--help",
        "agy-fast-mcp --cli search --text \"=\" -- --help",
        "agy-fast-mcp --cli search --text \",\" -- --help",
        "agy-fast-mcp --cli search --text \";\" -- --help",
        "agy-fast-mcp --cli search --text=\"a,--text\" --text=--help",
        "agy-fast-mcp --cli search --text=\"a,--text\" -- --help",
        "agy-fast-mcp --cli search --text \"foo,--help\"",
        "npx -p \"a,--version\" agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text=\"\" -- --help",
        "agy-fast-mcp --cli search --text='' -- --help",
        "agy-fast-mcp --cli search --text .\"--help\"",
        "agy-fast-mcp --cli search --text .'--help'",
        "agy-fast-mcp --cli search --text .\"-h\"",
        "agy-fast-mcp --cli outline --cwd .\"--help\" src/lib.rs",
        "env -u .\"--help\" agy-fast-mcp --cli search --text x",
        "npx -p .\"--help\" agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search '\"--help\"'",
        "agy-fast-mcp --cli search '\"\"--help'",
        "agy-fast-mcp --cli search '\"-h\"'",
        "agy-fast-mcp --cli search '\"--text\"' -- --help",
        "agy-fast-mcp --cli outline '\"--help\"'",
        "agy-fast-mcp --cli search --text \"\" -- --help",
        "agy-fast-mcp --cli search --text '' -- --help",
        "agy-fast-mcp --cli search --text \"\" --text --help",
        "agy-fast-mcp --cli search --text '' --text --help",
        "agy-fast-mcp --cli outline --cwd \"\" -- --help",
        "cd\"\" sub && agy-fast-mcp --cli search --text x",
        "\u{00A0}agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text a,b --path --help",
        "agy-fast-mcp --cli outline --skeleton=--help src/lib.rs",
        "agy-fast-mcp --cli outline --skeleton=\"--help\" src/lib.rs",
        "agy-fast-mcp --cli search --text=foo,--help",
        "agy-fast-mcp --cli search --text=foo=--help",
        "env -u a,--help agy-fast-mcp --cli search --text x",
        "npx -p pkg,--help agy-fast-mcp --cli search --text x",
        "npx -p pkg=--help agy-fast-mcp --cli search --text x",
        "echo=1 agy-fast-mcp --cli search --text x",
        "true=1 agy-fast-mcp --cli search --text x",
        "rem+foo && agy-fast-mcp --cli search --text x",
        "rem:foo && agy-fast-mcp --cli search --text x",
        r"rem\foo && agy-fast-mcp --cli search --text x",
        "exit+0 && agy-fast-mcp --cli search --text x",
        "exit:0 && agy-fast-mcp --cli search --text x",
        r"exit\b && agy-fast-mcp --cli search --text x",
        "repeat 1 exit 0 && agy-fast-mcp --cli search --text x",
        "noglob exit 0 && agy-fast-mcp --cli search --text x",
        "set -n && agy-fast-mcp --cli search --text x",
        "time -f fmt exit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text x # --help",
        "agy-fast-mcp --cli search @args",
        "agy-fast-mcp --cli search --%",
        "echo a --% && agy-fast-mcp --cli search --text x",
        "exit=0 true && agy-fast-mcp --cli search --text x",
        "exit,0 && agy-fast-mcp --cli search --text x",
        "exit/b 0 && agy-fast-mcp --cli search --text x",
        "rem. && agy-fast-mcp --cli search --text x",
        "alias agy-fast-mcp=true && agy-fast-mcp --cli search --text x",
        ">&2exit 0 && agy-fast-mcp --cli search --text x",
        ">>&2exit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search >&2--help",
        r#"echo "${x:+"a && agy-fast-mcp --cli search --text x"}" "#,
        r#"echo "${x:-'a'}" && agy-fast-mcp --cli search --text x"#,
        r#"echo "${x" && agy-fast-mcp --cli search --text x"#,
        r#"echo ^" && exit 0 && echo ^" && agy-fast-mcp --cli search --text x"#,
        r#"echo ^^^" && exit 0 && echo ^^^" && agy-fast-mcp --cli search --text x"#,
        r#"echo \^" && exit 0 && echo \^" && agy-fast-mcp --cli search --text x"#,
        r#"echo \" && agy-fast-mcp --cli search --text x && echo \""#,
        r#"echo "a\" && exit 0 && echo " && agy-fast-mcp --cli search --text x"#,
        r"echo foo\&\& exit 0 && agy-fast-mcp --cli search --text x",
        "echo a &>out exit 0 && agy-fast-mcp --cli search --text x",
        "echo a <# && agy-fast-mcp --cli search --text x #>",
        r"echo $'a\' && agy-fast-mcp --cli search --text x'",
        r"echo $'a\' && exit 0 #' && agy-fast-mcp --cli search --text x",
        "env -u $VAR agy-fast-mcp --cli search --text x",
        "env FOO=$BAR agy-fast-mcp --cli search --text x",
        "npx -p $PKG agy-fast-mcp --cli search --text x",
        "{exit,true} 0 && agy-fast-mcp --cli search --text x",
        "e^xit 0 && agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text",
        "true || agy-fast-mcp --cli search --text x",
        "agy-fast-mcp --cli search --text x || true",
        "if false; then agy-fast-mcp --cli search --text x; fi",
        "agy-fast-mcp --cli search --text x; true",
        "# && agy-fast-mcp --cli search --text x",
        "echo ok # && agy-fast-mcp --cli search --text x",
        "exit 0 && agy-fast-mcp --cli search --text x",
        "'exit' 0 && agy-fast-mcp --cli search --text x",
        r#""exec" true && agy-fast-mcp --cli search --text x"#,
        r#""command" "--" exit 0 && agy-fast-mcp --cli search --text x"#,
        "FOO=1 'builtin' 'exit' 0 && agy-fast-mcp --cli search --text x",
        r"e\xit 0 && agy-fast-mcp --cli search --text x",
        "exit>out 0 && agy-fast-mcp --cli search --text x",
        "time exit 0 && agy-fast-mcp --cli search --text x",
        "env --help agy-fast-mcp --cli search --text x",
        "env -- -u FOO agy-fast-mcp --cli search --text x",
        "npx --version agy-fast-mcp --cli search --text x",
        "npx -- -p foo agy-fast-mcp --cli search --text x",
        "node --version mcp-server.mjs --cli search --text x",
        "node -- --no-warnings mcp-server.mjs --cli search --text x",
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
        run_hook_with_outcome(blocked_cmd, json!({"toolResponse":{"exitCode":0}}))?;
        assert!(
            read_events(&paths).hook_attributions.is_empty(),
            "{blocked_cmd}"
        );
    }
    run_hook_with_outcome(
        "false && agy-fast-mcp --cli search --text x",
        json!({"toolResponse": {"exitCode": 1}}),
    )?;
    for invalid_cli_cmd in [
        "agy-fast-mcp --cli search --max-chars nope --text x",
        "agy-fast-mcp --cli search --max-chars=nope --text x",
        "agy-fast-mcp --cli search --type regex --text x",
        "agy-fast-mcp --cli search --file a.json --file b.json",
        "agy-fast-mcp --cli search --json '{bad'",
        "agy-fast-mcp --cli search --json '{}' --text x",
        "agy-fast-mcp --cli search",
        "agy-fast-mcp --cli search --stdin",
        "agy-fast-mcp --cli outline",
        "agy-fast-mcp --cli slice --path src src/lib.rs:1-5",
        "agy-fast-mcp --cli pack --pack q extra",
        "agy-fast-mcp --cli edit --path a.rs --old x",
        "agy-fast-mcp --cli check --timeout nope \"echo ok\"",
    ] {
        run_hook(invalid_cli_cmd)?;
        assert!(
            read_events(&paths).hook_attributions.is_empty(),
            "{invalid_cli_cmd}"
        );
    }

    let read_before = read_events(&paths);
    assert_eq!(read_before.hook_attributions.len(), 0);
    assert_eq!(read_before.events.len(), 0);

    // Successful literal && chains and trailing comments emit only hook markers.
    run_hook("cd sub && agy-fast-mcp --cli search --text x")?;
    run_hook("env -i FOO=1 agy-fast-mcp --cli search --text x")?;
    run_hook("npx -y agy-fast-mcp --cli search --text x")?;
    run_hook("node -- mcp-server.mjs --cli search --text x")?;
    run_hook_with_outcome(
        r#""agy-fast-mcp" --cli search --text exit"#,
        json!({"toolResponse": {"exitCode": 0}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text null-exit",
        json!({"toolResponse": {"exitCode": null, "result": {"exit_code": null}}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text float-zero",
        json!({"toolResponse": {"exitCode": 0.0}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text empty-error",
        json!({"error": "", "toolResponse": {"error": "   "}}),
    )?;
    run_hook_with_outcome(
        "agy-fast-mcp --cli search --text null-error",
        json!({"error": null, "toolResponse": {"error": false}}),
    )?;
    run_hook("agy-fast-mcp --cli search --text \"#foo\" # trailing comment")?;
    run_hook("agy-fast-mcp --cli search -- --help")?;
    run_hook("agy-fast-mcp --cli search --text=--help")?;
    run_hook("agy-fast-mcp --cli search --text '$--help'")?;
    run_hook("agy-fast-mcp --cli search --git \"log --format=%s\"")?;
    run_hook("agy-fast-mcp --cli search --text \"100% done\"")?;
    run_hook("agy-fast-mcp --cli search --regex \"^foo\"")?;
    run_hook("agy-fast-mcp --cli search --regex \"foo$\"")?;
    run_hook(r"agy-fast-mcp --cli outline src\lib.rs")?;
    run_hook(r"agy-fast-mcp --cli search --path=src\lib.rs --text foo")?;
    run_hook("agy-fast-mcp --cli search --glob *.rs --path src")?;
    run_hook("agy-fast-mcp --cli search --glob **/*.rs")?;
    run_hook("agy-fast-mcp --cli outline src/*.rs")?;
    run_hook("agy-fast-mcp --cli outline src/*")?;
    run_hook(
        "agy-fast-mcp --cli search --json '{\"queries\":[{\"type\":\"text\",\"pattern\":\"x\"}]}'",
    )?;
    run_hook("agy-fast-mcp --cli slice src/lib.rs::foo,bar")?;
    run_hook("agy-fast-mcp --cli search --text \"foo, --help\"")?;
    run_hook("agy-fast-mcp --cli pack needle")?;
    let read_after = read_events(&paths);
    assert_eq!(read_after.events.len(), 0);
    assert_eq!(read_after.hook_attributions.len(), 27);
    assert_eq!(
        read_after
            .hook_attributions
            .iter()
            .filter(|ev| ev.observed_tool.as_deref() == Some("read_slices"))
            .count(),
        2
    );
    let failed_outcomes = [
        json!({"status": "denied"}),
        json!({"toolCall": {"status": "FAILED"}}),
        json!({"toolResponse": {"status": "failed"}}),
        json!({"toolResult": {"isError": true}}),
        json!({"toolResponse": {"success": false}}),
        json!({"toolResponse": {"result": {"ok": false}}}),
        json!({"toolResponse": {"exitCode": 1}}),
        json!({"toolResult": {"exit_code": "1"}}),
        json!({"toolResponse": {"result": {"exitCode": 1}}}),
        json!({"error": "exit status 1"}),
        json!({"toolResponse": {"error": "exit status 1"}}),
        json!({"toolResult": {"error": {"message": "command failed"}}}),
        json!({"toolResponse": {"error": true}}),
    ];
    for outcome in &failed_outcomes {
        run_hook_with_outcome("agy-fast-mcp --cli search --text x", outcome.clone())?;
    }
    let observations = read_events(&paths);
    let failures = &observations.hook_attributions[read_after.hook_attributions.len()..];
    assert_eq!(failures.len(), failed_outcomes.len());
    for event in failures {
        assert_eq!(event.observed_outcome, Some(HookOutcome::Failed));
        assert!(!event.ok);
    }
    assert_eq!(observations.events.len(), 0);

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
fn routing_hook_keeps_counting_rg_error_field_searches_for_reminders() -> TestResult {
    let dir = tempfile::tempdir()?;
    let ws = tempfile::tempdir()?;
    let home = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let conv = "conv-rg-error-field-reminder";

    let run_payload =
        |payload: serde_json::Value| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let mut child = Command::new(bin)
                .arg("routing-hook")
                .current_dir(ws.path())
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env("GEMINI_HOME", home.path().join(".gemini"))
                .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
                .env("AGY_FAST_AUTO_UPDATE", "off")
                .env("AGY_FAST_ROUTING_REMINDERS", "on")
                .env("AGY_FAST_TELEMETRY", "1")
                .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
                .env("AGY_FAST_TEST_MODE", "0")
                .env_remove("ANTIGRAVITY_APP_DATA_DIR")
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            if let Some(mut stdin) = child.stdin.take() {
                stdin.write_all(payload.to_string().as_bytes())?;
            }
            let out = child.wait_with_output()?;
            assert!(out.status.success());
            Ok(serde_json::from_slice(&out.stdout)?)
        };

    for _ in 0..3 {
        let resp = run_payload(json!({
            "hookEventName": "PostToolUse",
            "conversationId": conv,
            "cwd": ws.path(),
            "error": "exit status 1",
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "rg needle src" }
            }
        }))?;
        assert_eq!(resp, json!({}));
    }

    assert_eq!(read_events(&paths).hook_attributions.len(), 0);

    let pre = run_payload(json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv,
        "cwd": ws.path(),
        "invocationNum": 1
    }))?;
    let msg = pre
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(serde_json::Value::as_str);
    assert!(
        msg.is_some_and(|text| text.contains("batch_search") && text.contains("3 shell searches")),
        "expected routing reminder after 3 rg exit-1 searches, got {pre}"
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
fn attribution_streams_reject_misplaced_records_and_only_prune_current_files() -> TestResult {
    let dir = tempfile::tempdir()?;
    let paths = make_paths(dir.path());
    let default_policy = RotationPolicy::default();
    for name in [
        ACTIVE_SEGMENT_NAME,
        HOOK_ATTRIBUTION_SEGMENT_NAME,
        "events.1700000000.abcdef.jsonl",
        "hook-attributions.1700000000.abcdef.jsonl",
    ] {
        assert!(is_telemetry_segment_name(name), "{name}");
    }
    for non_segment in [".rotate.lock", ".rotate-hook-attr.lock"] {
        assert!(!is_telemetry_segment_name(non_segment), "{non_segment}");
    }
    let ignored = [
        "notes.txt",
        "events.jsonl.bak",
        "hook-attributions.jsonl.bak",
    ];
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

    for name in ignored {
        assert!(!is_telemetry_segment_name(name), "{name}");
        std::fs::write(paths.telemetry_dir.join(name), &normal_line)?;
    }

    let marker = TelemetryEvent::hook_attribution(
        dir.path(),
        "quick_outline",
        TelemetrySurface::Mcp,
        &EventAttribution {
            model: Some("gemini-4-hydrogen-high".to_owned()),
            ..EventAttribution::default()
        },
    );
    let line = serialize_event_bounded(&marker).ok_or("serialize marker")?;
    let small_policy = RotationPolicy {
        max_segment_bytes: u64::try_from(line.len())?,
        max_segments: 4,
        max_age_ms: 86_400_000,
    };
    for _ in 0..3 {
        assert!(append_hook_attribution_strict(&paths, &line, small_policy));
    }
    let rotated = std::fs::read_dir(&paths.telemetry_dir)?
        .filter_map(Result::ok)
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name != HOOK_ATTRIBUTION_SEGMENT_NAME
                && name.starts_with("hook-attributions.")
                && is_telemetry_segment_name(&name)
        })
        .count();
    assert_eq!(rotated, 3);

    assert!(append_line_strict(&paths, &line, default_policy));
    assert!(append_hook_attribution_strict(
        &paths,
        &normal_line,
        default_policy
    ));
    let read = read_events(&paths);
    assert_eq!(read.read_errors, 0);
    assert_eq!(read.corrupt_lines, 2);
    assert_eq!(read.events, [normal]);
    assert_eq!(read.hook_attributions, vec![marker; 3]);

    let pruned = prune_telemetry(&paths, None, true);
    assert_eq!(pruned.remaining_files, 0);
    assert_eq!(pruned.removed_files, 5);
    let after_prune = read_events(&paths);
    assert_eq!(after_prune.files_read, 0);
    assert_eq!(after_prune.events.len(), 0);
    assert_eq!(after_prune.hook_attributions.len(), 0);
    for name in ignored {
        assert_eq!(
            std::fs::read_to_string(paths.telemetry_dir.join(name))?,
            normal_line
        );
    }
    Ok(())
}
