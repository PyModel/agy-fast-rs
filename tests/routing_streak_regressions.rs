//! End-to-end regression tests for:
//! - S1: `hook_attribution` emits `ok: true` on `HookOutcome::Unknown` (while preserving
//!   `observed_outcome: "unknown"`, `Failed -> ok: false`, and backward-compatible reads of
//!   existing v3 `unknown` + `ok: false` disk rows).
//! - S2: Antigravity CLI 1.6.5 `PostToolUse` protojson shape (`stepIdx`, optional top-level
//!   `error` on failure, omitted tool result/status).
//! - P0-3: Chained read-only shell searches and bounded transcript-tail `read_file` (3+) /
//!   `edit_file` (2+) streak nudges inside `PreInvocation` without extra `hooks.json` matchers.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::phase2::telemetry::{TelemetryFilter, aggregate_events};
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, HookOutcome, TELEMETRY_SCHEMA_VERSION,
    TelemetryPaths, read_events,
};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn agy(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
        "AGY_FAST_INVOKED_AS",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn hook(cmd: Command, payload: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let mut cmd = cmd;
    let mut child = cmd
        .arg("routing-hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(
        out.status.success(),
        "routing-hook failed: {:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn injected_text(resp: &Value) -> Result<Option<String>, Box<dyn std::error::Error>> {
    if *resp == json!({}) {
        return Ok(None);
    }
    let text = resp
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .ok_or("expected injectSteps[0].systemMessage.systemMessage")?;
    assert_eq!(
        resp.as_object().map(serde_json::Map::len),
        Some(1),
        "strict hook schema allows injectSteps only: {resp}"
    );
    Ok(Some(text.to_owned()))
}

fn state_dir(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("routing")
}

fn planner_line(tools: &[&str]) -> String {
    let calls: Vec<Value> = tools
        .iter()
        .map(|name| json!({"name": name, "args": {"Path": "src/lib.rs"}}))
        .collect();
    json!({"type": "PLANNER_RESPONSE", "tool_calls": calls}).to_string()
}

fn write_skills(dir: &Path, count: usize, desc_bytes: usize) -> std::io::Result<()> {
    for i in 0..count {
        let skill = dir.join(format!("skill-{i:03}"));
        fs::create_dir_all(&skill)?;
        fs::write(
            skill.join("SKILL.md"),
            format!(
                "---\nname: skill-{i:03}\ndescription: {}\n---\n",
                "d".repeat(desc_bytes)
            ),
        )?;
    }
    Ok(())
}

#[test]
fn s1_and_s2_unknown_hook_outcomes_emit_ok_true_and_read_legacy_rows_cleanly() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let store = home.join("telemetry-store");
    let paths = TelemetryPaths {
        cache_dir: home.clone(),
        telemetry_dir: store.clone(),
        strict_dirs: vec![home.clone(), store.clone()],
    };
    let conv = "c0ffee00-0000-4000-8000-00000000a001";

    let run = |payload: Value| -> TestResult {
        let mut cmd = agy(&home);
        cmd.env("AGY_FAST_TELEMETRY_DIR", &store);
        let resp = hook(cmd, &payload)?;
        assert_eq!(resp, json!({}));
        Ok(())
    };

    // 1. Exact Antigravity CLI 1.6.5 PostToolUse shape (no toolResult/status/error on success).
    run(json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "modelName": "gemini-4-neon-xhigh",
        "stepIdx": 5,
        "toolCall": {
            "id": "toolu_01",
            "name": "mcp_agy-fast_fast_batch_search",
            "args": {"queries": [{"type": "text", "pattern": "foo"}]}
        }
    }))?;

    // 2. Antigravity CLI 1.6.5 PostToolUse failure shape (top-level `error`).
    run(json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "modelName": "gemini-4-neon-xhigh",
        "stepIdx": 6,
        "error": "exit status 1",
        "toolCall": {
            "id": "toolu_02",
            "name": "run_command",
            "args": {"CommandLine": "agy-fast-mcp --cli search --text foo"}
        }
    }))?;

    // 3. Explicit success outcome wrapper.
    run(json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "modelName": "gemini-4-neon-xhigh",
        "toolCall": {
            "id": "toolu_03",
            "name": "mcp_agy-fast_fast_read_slices",
            "args": {}
        },
        "toolResult": {"exitCode": 0}
    }))?;

    // Append a pre-fix v3 row (`observed_outcome: "unknown"`, `ok: false`) directly to the segment
    // to verify backward-compatible deserialization with zero corrupt lines.
    let seg_path = store.join(HOOK_ATTRIBUTION_SEGMENT_NAME);
    let legacy_unknown = json!({
        "v": TELEMETRY_SCHEMA_VERSION,
        "ts_ms": 1_700_000_000_000u64,
        "surface": "hook",
        "tool": "hook_attribution",
        "ws": "ws:0123456789ab",
        "total_us": 0,
        "ok": false,
        "model": "gemini-4-neon-xhigh",
        "effort": "xhigh",
        "observed_tool": "quick_outline",
        "observed_surface": "mcp",
        "observed_outcome": "unknown"
    });
    fs::OpenOptions::new()
        .append(true)
        .open(&seg_path)?
        .write_all(format!("{legacy_unknown}\n").as_bytes())?;

    let raw_rows: Vec<Value> = fs::read_to_string(&seg_path)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(raw_rows.len(), 4);
    assert_eq!(raw_rows[0]["observed_outcome"], "unknown");
    assert_eq!(raw_rows[0]["ok"], true);
    assert_eq!(raw_rows[1]["observed_outcome"], "failed");
    assert_eq!(raw_rows[1]["ok"], false);
    assert_eq!(raw_rows[2]["observed_outcome"], "success");
    assert_eq!(raw_rows[2]["ok"], true);
    assert_eq!(raw_rows[3]["observed_outcome"], "unknown");
    assert_eq!(raw_rows[3]["ok"], false);

    let read = read_events(&paths);
    assert_eq!(read.corrupt_lines, 0, "legacy + new unknown rows must load");
    assert_eq!(read.hook_attributions.len(), 4);
    assert_eq!(
        read.hook_attributions[0].observed_outcome,
        Some(HookOutcome::Unknown)
    );
    assert!(read.hook_attributions[0].ok);
    assert_eq!(
        read.hook_attributions[1].observed_outcome,
        Some(HookOutcome::Failed)
    );
    assert!(!read.hook_attributions[1].ok);
    assert_eq!(
        read.hook_attributions[2].observed_outcome,
        Some(HookOutcome::Success)
    );
    assert!(read.hook_attributions[2].ok);
    assert_eq!(
        read.hook_attributions[3].observed_outcome,
        Some(HookOutcome::Unknown)
    );
    assert!(!read.hook_attributions[3].ok);

    let summary = aggregate_events(&read, &TelemetryFilter::default());
    assert_eq!(summary.calls, 0);
    assert_eq!(summary.errors, 0);
    let h = &summary.attribution.session_health;
    assert_eq!((h.hook_success, h.hook_failed, h.hook_unknown), (1, 1, 2));
    assert_eq!(summary.attribution.hook_attributed_calls, 3);
    Ok(())
}

#[test]
fn p0_3_read_and_edit_streaks_trigger_respect_cooldown_and_cap_without_new_hooks() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let conv_read = "c0ffee00-0000-4000-8000-00000000b001";
    let read_tx = home.join("read_streak.jsonl");

    let pre = |conv: &str, tx: &Path| {
        json!({
            "hookEventName": "PreInvocation",
            "conversationId": conv,
            "cwd": home.to_string_lossy(),
            "transcriptPath": tx.to_string_lossy(),
            "invocationNum": 3,
        })
    };

    // 2 reads stay below threshold (3) and create no state dir.
    let two_reads = format!(
        "{}\n{}\n{}\n",
        json!({"type": "USER_INPUT", "content": "inspect"}),
        planner_line(&["read_file"]),
        planner_line(&["read_file"]),
    );
    fs::write(&read_tx, &two_reads)?;
    assert_eq!(
        injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?,
        None
    );
    assert!(
        !state_dir(&home).exists(),
        "no state written below threshold"
    );

    // 3rd consecutive read triggers a compact single-line read_slices/quick_outline nudge even on
    // a fresh session with no prior PostToolUse state file.
    let three_reads = format!("{two_reads}{}\n", planner_line(&["read_file"]));
    fs::write(&read_tx, &three_reads)?;
    let msg1 = injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?
        .ok_or("expected read streak nudge")?;
    assert!(msg1.contains("3 consecutive `read_file`"), "{msg1}");
    assert!(
        msg1.contains("read_slices") && msg1.contains("quick_outline"),
        "{msg1}"
    );
    assert!(!msg1.contains('\n') && msg1.len() < 400, "{msg1}");

    // Same unchanged transcript does not re-trigger.
    assert_eq!(
        injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?,
        None
    );

    // 1 more read stays quiet (doubled threshold is 6).
    let plus_one = format!("{three_reads}{}\n", planner_line(&["read_file"]));
    fs::write(&read_tx, &plus_one)?;
    assert_eq!(
        injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?,
        None
    );

    // 6 consecutive reads after the anchor trigger the 2nd reminder.
    let plus_six = format!(
        "{three_reads}{}",
        format!("{}\n", planner_line(&["read_file"])).repeat(6)
    );
    fs::write(&read_tx, &plus_six)?;
    let msg2 = injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?
        .ok_or("expected 2nd read streak nudge after 6 more reads")?;
    assert!(msg2.contains("6 consecutive `read_file`"), "{msg2}");

    // 8 consecutive edits trigger the 3rd (final) reminder (2 << 2 = 8).
    let plus_eight_edits = format!(
        "{plus_six}{}",
        format!("{}\n", planner_line(&["edit_file"])).repeat(8)
    );
    fs::write(&read_tx, &plus_eight_edits)?;
    let msg3 = injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?
        .ok_or("expected 3rd nudge for 8 edits")?;
    assert!(msg3.contains("8 consecutive `edit_file`"), "{msg3}");
    assert!(msg3.contains("apply_edits"), "{msg3}");

    // 4th reminder is capped (MAX_REMINDERS == 3).
    let capped = format!(
        "{plus_eight_edits}{}",
        format!("{}\n", planner_line(&["edit_file"])).repeat(20)
    );
    fs::write(&read_tx, &capped)?;
    assert_eq!(
        injected_text(&hook(agy(&home), &pre(conv_read, &read_tx))?)?,
        None
    );

    // Verify telemetry recorded exactly 3 routing_reminder events.
    let telem = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("telemetry")
        .join(ACTIVE_SEGMENT_NAME);
    let events: Vec<Value> = fs::read_to_string(&telem)?
        .lines()
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?;
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| e["tool"] == "routing_reminder"));
    Ok(())
}

#[test]
fn p0_3_edit_streak_guards_plan_mode_cli_only_off_switch_and_symlinks() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let edit_tx = home.join("edit_streak.jsonl");
    let two_edits = format!(
        "{}\n{}\n",
        planner_line(&["edit_file"]),
        planner_line(&["edit_file"]),
    );
    fs::write(&edit_tx, &two_edits)?;

    // Off switch suppresses streak nudges and writes no state.
    let mut off_cmd = agy(&home);
    off_cmd.env("AGY_FAST_ROUTING_REMINDERS", "off");
    let off_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": "c0ffee00-0000-4000-8000-00000000b002",
        "cwd": home.to_string_lossy(),
        "transcriptPath": edit_tx.to_string_lossy(),
    });
    assert_eq!(injected_text(&hook(off_cmd, &off_payload)?)?, None);
    assert!(!state_dir(&home).exists());

    // Plan mode with only read-only MCP approvals allows read nudges but skips edit nudges.
    let gemini = home.join("plan-gemini");
    let cli_dir = gemini.join("antigravity-cli");
    let conv_plan = "c0ffee00-0000-4000-8000-00000000b003";
    let plan_logs = cli_dir
        .join("brain")
        .join(conv_plan)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&plan_logs)?;
    fs::write(
        cli_dir.join("settings.json"),
        json!({
            "permissions": {
                "allow": [
                    "mcp(agy-fast_fast/batch_search)",
                    "mcp(agy-fast_fast/read_slices)",
                    "mcp(agy-fast_fast/quick_outline)"
                ]
            }
        })
        .to_string(),
    )?;
    let plan_tx = plan_logs.join("transcript_full.jsonl");
    fs::write(&plan_tx, &two_edits)?;
    let plan_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_plan,
        "cwd": home.to_string_lossy(),
        "lastUserInput": "/plan check edits",
        "transcriptPath": plan_tx.to_string_lossy(),
    });
    assert_eq!(
        injected_text(&hook(agy(&home), &plan_payload)?)?,
        None,
        "plan mode without apply_edits approval must not suggest apply_edits"
    );

    // Same read-only-approved plan mode DOES allow a read streak nudge.
    let plan_read_conv = "c0ffee00-0000-4000-8000-00000000b007";
    let plan_read_logs = cli_dir
        .join("brain")
        .join(plan_read_conv)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&plan_read_logs)?;
    let plan_read_tx = plan_read_logs.join("transcript_full.jsonl");
    fs::write(
        &plan_read_tx,
        format!("{}\n", planner_line(&["read_file"])).repeat(3),
    )?;
    let plan_read_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": plan_read_conv,
        "cwd": home.to_string_lossy(),
        "lastUserInput": "/plan inspect files",
        "transcriptPath": plan_read_tx.to_string_lossy(),
    });
    let plan_read_msg = injected_text(&hook(agy(&home), &plan_read_payload)?)?
        .ok_or("read-only approved plan mode should allow read streak nudge")?;
    assert!(plan_read_msg.contains("read_slices"), "{plan_read_msg}");

    // Same-turn 2x edit_file triggers, while a trailing agy-fast call suppresses it.
    let same_turn_tx = home.join("same_turn_edit.jsonl");
    fs::write(
        &same_turn_tx,
        format!("{}\n", planner_line(&["edit_file", "edit_file"])),
    )?;
    let same_turn_msg = injected_text(&hook(
        agy(&home),
        &json!({
            "hookEventName": "PreInvocation",
            "conversationId": "c0ffee00-0000-4000-8000-00000000b008",
            "cwd": home.to_string_lossy(),
            "transcriptPath": same_turn_tx.to_string_lossy(),
        }),
    )?)?
    .ok_or("expected same-turn edit streak nudge")?;
    assert!(same_turn_msg.contains("apply_edits"), "{same_turn_msg}");

    let broken_tx = home.join("broken_streak.jsonl");
    fs::write(
        &broken_tx,
        format!(
            "{}\n{}\n{}\n",
            planner_line(&["edit_file"]),
            planner_line(&["edit_file"]),
            planner_line(&["mcp_agy-fast_fast_batch_search"]),
        ),
    )?;
    assert_eq!(
        injected_text(&hook(
            agy(&home),
            &json!({
                "hookEventName": "PreInvocation",
                "conversationId": "c0ffee00-0000-4000-8000-00000000b009",
                "cwd": home.to_string_lossy(),
                "transcriptPath": broken_tx.to_string_lossy(),
            }),
        )?)?,
        None
    );

    // CLI session lacking MCP gets CLI-only `--cli edit` nudge with no MCP tool names.
    let crowded = home.join("crowded-gemini");
    write_skills(&crowded.join("antigravity-cli").join("skills"), 60, 1_000)?;
    let conv_cli = "c0ffee00-0000-4000-8000-00000000b004";
    let cli_logs = crowded
        .join("antigravity-cli")
        .join("brain")
        .join(conv_cli)
        .join(".system_generated")
        .join("logs");
    fs::create_dir_all(&cli_logs)?;
    let cli_tx = cli_logs.join("transcript_full.jsonl");
    fs::write(&cli_tx, &two_edits)?;
    let mut cli_cmd = agy(&home);
    cli_cmd.env("ANTIGRAVITY_LS_VERSION", "cli-1.6.1");
    let cli_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_cli,
        "cwd": home.to_string_lossy(),
        "transcriptPath": cli_tx.to_string_lossy(),
    });
    let cli_msg = injected_text(&hook(cli_cmd, &cli_payload)?)?
        .ok_or("expected CLI-only edit streak nudge")?;
    assert!(cli_msg.contains("--cli edit"), "{cli_msg}");
    assert!(!cli_msg.contains("apply_edits"), "{cli_msg}");
    assert!(cli_msg.len() < 400, "{cli_msg}");

    // Missing transcript fails open cleanly.
    let missing = json!({
        "hookEventName": "PreInvocation",
        "conversationId": "c0ffee00-0000-4000-8000-00000000b005",
        "cwd": home.to_string_lossy(),
        "transcriptPath": home.join("does-not-exist.jsonl").to_string_lossy(),
    });
    assert_eq!(injected_text(&hook(agy(&home), &missing)?)?, None);

    // Symlinked transcript fails open (nofollow).
    #[cfg(unix)]
    {
        let link = home.join("symlink_tx.jsonl");
        std::os::unix::fs::symlink(&edit_tx, &link)?;
        let link_payload = json!({
            "hookEventName": "PreInvocation",
            "conversationId": "c0ffee00-0000-4000-8000-00000000b006",
            "cwd": home.to_string_lossy(),
            "transcriptPath": link.to_string_lossy(),
        });
        assert_eq!(injected_text(&hook(agy(&home), &link_payload)?)?, None);
    }

    Ok(())
}
