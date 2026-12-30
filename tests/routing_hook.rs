//! The `routing-hook` command: `PostToolUse` counts shell searches per conversation and
//! `PreInvocation` reminds the model of agy-fast once a threshold is crossed.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use agy_fast::utils::telemetry::ACTIVE_SEGMENT_NAME;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const CONV: &str = "c0ffee00-0000-4000-8000-000000000001";

/// A temporary home whose path has no symlink, as the strict cache checks require. On Windows,
/// `canonicalize` gives a verbatim `\\?\` path, which no real home has.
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

fn hook_with(mut cmd: Command, stdin: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
    let mut child = cmd
        .arg("routing-hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(stdin)?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "routing-hook exited {:?}", out.status);
    Ok(String::from_utf8(out.stdout)?)
}

fn post(
    home: &Path,
    conv: &str,
    tool: &str,
    args: &Value,
) -> Result<String, Box<dyn std::error::Error>> {
    let payload = json!({
        "hookEventName": "PostToolUse",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "toolCall": { "id": "call_1", "name": tool, "args": args },
    });
    hook_with(agy(home), payload.to_string().as_bytes())
}

fn shell(home: &Path, command: &str) -> Result<String, Box<dyn std::error::Error>> {
    post(
        home,
        CONV,
        "run_command",
        &json!({ "CommandLine": command }),
    )
}

fn pre(home: &Path, conv: &str) -> Result<String, Box<dyn std::error::Error>> {
    let payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "invocationNum": 1,
    });
    hook_with(agy(home), payload.to_string().as_bytes())
}

/// `PreInvocation` as a host with its data in `<gemini>/<app>` sends it.
fn pre_from(
    home: &Path,
    gemini: &Path,
    app: &str,
    conv: &str,
) -> Result<String, Box<dyn std::error::Error>> {
    let logs = gemini
        .join(app)
        .join("brain")
        .join(conv)
        .join(".system_generated")
        .join("logs");
    let payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv,
        "cwd": home.to_string_lossy(),
        "transcriptPath": logs.join("transcript_full.jsonl").to_string_lossy(),
    });
    hook_with(agy(home), payload.to_string().as_bytes())
}

/// Writes `count` skills whose descriptions have `description_bytes` bytes each.
fn write_skills(dir: &Path, count: usize, description_bytes: usize) -> std::io::Result<()> {
    for i in 0..count {
        let skill = dir.join(format!("skill-{i:03}"));
        fs::create_dir_all(&skill)?;
        let text = "d".repeat(description_bytes);
        fs::write(
            skill.join("SKILL.md"),
            format!("---\nname: skill-{i:03}\ndescription: {text}\n---\n\n# Body\n"),
        )?;
    }
    Ok(())
}

/// The injected system message, or `None` when the hook printed `{}`.
fn reminder(out: &str) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let parsed: Value = serde_json::from_str(out.trim())?;
    if parsed == json!({}) {
        return Ok(None);
    }
    let text = parsed
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .ok_or("output is neither {} nor one injected system message")?;
    assert_eq!(
        parsed.as_object().map(serde_json::Map::len),
        Some(1),
        "strict hook schema allows injectSteps only: {parsed}"
    );
    Ok(Some(text.to_owned()))
}

fn state_dir(home: &Path) -> PathBuf {
    home.join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("routing")
}

/// `PreInvocation` for a transcript whose last finished turn read `cached` tokens from the cache.
fn pre_with_context(
    home: &Path,
    cached: u64,
    env: Option<(&str, &str)>,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    pre_with_users(home, cached, env, 2, &json!({}))
}

fn pre_with_users(
    home: &Path,
    cached: u64,
    env: Option<(&str, &str)>,
    users: usize,
    extra: &Value,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let transcript = home.join("transcript.jsonl");
    let turn =
        |n: u64| json!({"type": "PLANNER_RESPONSE", "input_tokens": 1_000, "cache_read_tokens": n});
    let result = json!({"type": "GENERIC", "content": "x".repeat(90_000)});
    fs::write(
        &transcript,
        format!(
            "{}{}\n{}\n{result}\n",
            "{\"type\":\"USER_INPUT\",\"content\":\"hi\"}\n".repeat(users),
            turn(1),
            turn(cached)
        ),
    )?;
    let mut payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": CONV,
        "transcriptPath": transcript.to_string_lossy(),
    });
    if let (Some(all), Some(extra)) = (payload.as_object_mut(), extra.as_object()) {
        all.extend(extra.clone());
    }
    let mut cmd = agy(home);
    if let Some((key, value)) = env {
        cmd.env(key, value);
    }
    reminder(&hook_with(cmd, payload.to_string().as_bytes())?)
}

#[test]
fn a_large_context_is_reported_once_until_it_was_compacted() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    assert_eq!(pre_with_context(&home, 178_000, None)?, None);
    assert!(
        !state_dir(&home).exists(),
        "a small context writes no state"
    );
    let off = Some(("AGY_FAST_ROUTING_REMINDERS", "off"));
    assert_eq!(pre_with_context(&home, 311_000, off)?, None);

    let notice = pre_with_context(&home, 311_000, None)?.ok_or("no notice")?;
    assert!(
        notice.contains("312k") && notice.contains("/compact"),
        "{notice}"
    );
    assert!(notice.len() < 400, "{}", notice.len());
    assert_eq!(pre_with_context(&home, 480_000, None)?, None, "only once");
    assert_eq!(pre_with_context(&home, 60_000, None)?, None);
    assert!(
        pre_with_context(&home, 320_000, None)?.is_some(),
        "due again after a compaction"
    );

    // The notice does not use up a search reminder.
    for _ in 0..3 {
        shell(&home, "rg -n a")?;
    }
    let search = pre_with_context(&home, 330_000, None)?.ok_or("no reminder")?;
    assert!(search.contains("3 shell searches"), "{search}");
    Ok(())
}

#[test]
fn the_context_notice_needs_a_person_and_a_readable_state() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let none = json!({});
    assert_eq!(
        pre_with_users(&home, 400_000, None, 1, &none)?,
        None,
        "a one-shot run"
    );
    let subagent = json!({"parentConversationId": "c0ffee00-0000-4000-8000-0000000000ff"});
    assert_eq!(pre_with_users(&home, 400_000, None, 3, &subagent)?, None);
    assert!(!state_dir(&home).exists(), "neither used up the notice");

    // The first search creates the state directory. A file over the size limit cannot be read.
    shell(&home, "rg -n a")?;
    fs::write(state_dir(&home).join(CONV), "s".repeat(64 * 1024 + 1))?;
    assert_eq!(pre_with_context(&home, 400_000, None)?, None);
    fs::remove_file(state_dir(&home).join(CONV))?;

    let stale = state_dir(&home).join("old");
    fs::write(&stale, "s")?;
    fs::File::options()
        .write(true)
        .open(&stale)?
        .set_modified(SystemTime::now() - Duration::from_hours(192))?;
    assert!(pre_with_context(&home, 400_000, None)?.is_some());
    assert!(!stale.exists(), "a notice that starts a file also prunes");
    Ok(())
}

#[test]
fn reminds_after_three_searches_then_doubles_the_threshold() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    for cmd in ["rg -n foo src", "grep -rn bar ."] {
        assert_eq!(reminder(&shell(&home, cmd)?)?, None);
    }
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "two searches stay below the threshold"
    );
    shell(&home, "cd src && git grep -n baz")?;
    let text = reminder(&pre(&home, CONV)?)?.ok_or("no reminder after three searches")?;
    assert!(text.contains("3 shell searches"), "{text}");
    assert!(text.contains("batch_search"), "{text}");
    assert!(text.contains("--cli search"), "{text}");
    assert!(text.len() < 400, "{} bytes: {text}", text.len());
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "one reminder per crossing"
    );

    for _ in 0..5 {
        shell(&home, "rg -n qux")?;
    }
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "the second threshold is 6"
    );
    shell(&home, "rg -n qux")?;
    let text = reminder(&pre(&home, CONV)?)?.ok_or("no reminder after six more searches")?;
    assert!(text.contains("6 shell searches"), "{text}");
    Ok(())
}

#[test]
fn searches_without_matches_still_count_toward_a_reminder() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let post_search = |outcome: Value| {
        let payload = json!({
            "hookEventName": "PostToolUse",
            "conversationId": CONV,
            "toolCall": {"name": "run_command", "args": {"CommandLine": "rg missing src"}},
            "toolResponse": outcome,
        });
        hook_with(agy(&home), payload.to_string().as_bytes())
    };
    for failure in [
        json!({"error": "permission denied"}),
        json!({"toolResult": {"result": {"status": "cancelled"}}}),
        json!({"toolResponse": {"exitCode": 2}}),
        json!({"toolResponse": {"success": false}}),
    ] {
        let mut payload = json!({
            "hookEventName": "PostToolUse",
            "conversationId": CONV,
            "toolCall": {"name": "run_command", "args": {"CommandLine": "rg missing src"}},
        });
        payload
            .as_object_mut()
            .ok_or("payload")?
            .extend(failure.as_object().ok_or("failure")?.clone());
        hook_with(agy(&home), payload.to_string().as_bytes())?;
    }
    post_search(json!({"status": "denied"}))?;
    post_search(json!({"isError": true}))?;
    post_search(json!({"exitCode": 1}))?;
    post_search(json!({"exit_code": 1}))?;
    assert_eq!(reminder(&pre(&home, CONV)?)?, None);
    post_search(json!({"exitCode": 1}))?;
    let text = reminder(&pre(&home, CONV)?)?.ok_or("no reminder after three no-match searches")?;
    assert!(text.contains("3 shell searches"), "{text}");
    Ok(())
}

#[test]
fn other_commands_do_not_count_and_agy_fast_use_resets_the_count() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    for cmd in [
        "cargo test --locked",
        "cargo fmt --all && grep -n x Cargo.toml",
        "rg -n foo | xargs sed -i s/a/b/",
    ] {
        shell(&home, cmd)?;
    }
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "builds and edits are not searches"
    );

    shell(&home, "rg -n a")?;
    shell(&home, "rg -n b")?;
    shell(&home, "agy-fast-mcp --cli search --text foo")?;
    shell(&home, "rg -n c")?;
    shell(&home, "rg -n d")?;
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "the --cli call resets the count"
    );

    post(
        &home,
        CONV,
        "mcp_tool",
        &json!({ "ServerName": "agy-fast_fast", "ToolName": "batch_search" }),
    )?;
    shell(&home, "rg -n e")?;
    shell(&home, "rg -n f")?;
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "an MCP call resets the count"
    );
    post(
        &home,
        CONV,
        "call_mcp_tool",
        &json!({ "ServerName": "agy-fast_fast", "ToolName": "read_slices" }),
    )?;
    shell(&home, "rg -n e2")?;
    shell(&home, "rg -n f2")?;
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "a call_mcp_tool call resets the count"
    );
    post(
        &home,
        CONV,
        "mcp_agy-fast_fast_batch_search",
        &json!({ "queries": [] }),
    )?;
    shell(&home, "rg -n e3")?;
    shell(&home, "rg -n f3")?;
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "an eager mcp_agy-fast_* call resets the count"
    );
    shell(&home, "rg -n g")?;
    assert!(reminder(&pre(&home, CONV)?)?.is_some());
    Ok(())
}

#[test]
fn chained_readonly_searches_count_while_writes_stay_excluded() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    for cmd in [
        "rg -n foo src > out.txt",
        "rg -n foo src | tee out.txt",
        "git status --short && rm -f tmp.txt",
    ] {
        shell(&home, cmd)?;
    }
    assert_eq!(
        reminder(&pre(&home, CONV)?)?,
        None,
        "mutating commands and write redirects stay excluded"
    );
    for cmd in [
        "rg -n a src; rg -n b src; rg -n c src",
        "git status --short && git log --oneline -5",
        "echo '--- a'\ncat a.txt | head -5\necho '--- b'\ncat b.txt | head -5",
    ] {
        shell(&home, cmd)?;
    }
    let text = reminder(&pre(&home, CONV)?)?.ok_or("no reminder after three chained searches")?;
    assert!(text.contains("3 shell searches"), "{text}");
    assert!(text.contains("batch_search"), "{text}");

    // One pipeline is still one search, whatever filters it.
    let other = "c0ffee00-0000-4000-8000-000000000099";
    for cmd in [
        "rg -n foo src | head -20 | wc -l",
        "cd src && rg -n bar | sort",
        "echo start; git log --oneline |\n head -5",
    ] {
        post(&home, other, "run_command", &json!({"CommandLine": cmd}))?;
    }
    let text = reminder(&pre(&home, other)?)?.ok_or("no reminder after three lone searches")?;
    assert!(text.contains("3 shell searches"), "{text}");
    Ok(())
}

#[test]
fn a_cli_session_whose_skills_hide_mcp_gets_the_shell_command_only() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let remind =
        |gemini: &Path, app: &str, conv: &str| -> Result<String, Box<dyn std::error::Error>> {
            for _ in 0..3 {
                post(
                    &home,
                    conv,
                    "run_command",
                    &json!({"CommandLine": "rg -n a"}),
                )?;
            }
            Ok(reminder(&pre_from(&home, gemini, app, conv)?)?.ok_or("no reminder")?)
        };

    // The host can run on another Gemini root than `~/.gemini`: its transcript path names it.
    let crowded = home.join("other-gemini");
    write_skills(&crowded.join("antigravity-cli").join("skills"), 60, 1_000)?;
    write_skills(&crowded.join("antigravity").join("skills"), 60, 1_000)?;
    let text = remind(
        &crowded,
        "antigravity-cli",
        "c0ffee00-0000-4000-8000-00000000000a",
    )?;
    assert!(text.contains("--cli search"), "{text}");
    assert!(
        !text.contains("batch_search"),
        "no MCP tool to call: {text}"
    );
    assert!(text.contains("3 shell searches"), "{text}");
    assert!(text.len() < 400, "{} bytes: {text}", text.len());

    let text = remind(
        &crowded,
        "antigravity",
        "c0ffee00-0000-4000-8000-00000000000b",
    )?;
    assert!(
        text.contains("`batch_search` call"),
        "Desktop keeps MCP: {text}"
    );

    let light = home.join("light-gemini");
    write_skills(&light.join("antigravity-cli").join("skills"), 200, 100)?;
    let text = remind(
        &light,
        "antigravity-cli",
        "c0ffee00-0000-4000-8000-00000000000c",
    )?;
    assert!(
        text.contains("`batch_search` call"),
        "many small skills fit: {text}"
    );
    Ok(())
}

#[test]
fn conversations_are_counted_apart() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let other = "c0ffee00-0000-4000-8000-000000000002";
    for _ in 0..3 {
        shell(&home, "rg -n foo")?;
    }
    assert_eq!(reminder(&pre(&home, other)?)?, None);
    assert!(reminder(&pre(&home, CONV)?)?.is_some());
    Ok(())
}

#[test]
fn bad_input_fails_open() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    for stdin in [
        &b""[..],
        b"not json",
        b"[]",
        br#"{"hookEventName":"PreInvocation"}"#,
    ] {
        assert_eq!(reminder(&hook_with(agy(&home), stdin)?)?, None);
    }
    let long = "x".repeat(200);
    for conv in ["../escape", "a/b", "", long.as_str()] {
        for _ in 0..3 {
            assert_eq!(
                reminder(&post(
                    &home,
                    conv,
                    "run_command",
                    &json!({"CommandLine": "rg -n a"})
                )?)?,
                None
            );
        }
        assert_eq!(reminder(&pre(&home, conv)?)?, None, "unsafe id {conv:?}");
    }
    assert!(
        !home
            .join(".gemini")
            .join("cache")
            .join("agy-fast")
            .join("escape")
            .exists()
    );
    let entries = fs::read_dir(state_dir(&home)).map_or(0, Iterator::count);
    assert_eq!(entries, 0, "no state file for an unsafe conversation id");
    Ok(())
}

#[test]
fn off_switch_holds_from_env_and_from_saved_config_in_another_home() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let run = |env: Option<(&str, &str)>, gemini_home: Option<&Path>, payload: Value| {
        let mut cmd = agy(&home);
        if let Some((k, v)) = env {
            cmd.env(k, v);
        }
        if let Some(gh) = gemini_home {
            cmd.env("GEMINI_HOME", gh);
        }
        hook_with(cmd, payload.to_string().as_bytes())
    };
    let search = |conv: &str| {
        json!({"hookEventName": "PostToolUse", "conversationId": conv,
               "toolCall": {"name": "run_command", "args": {"CommandLine": "rg -n a"}}})
    };
    let pre_payload =
        |conv: &str| json!({"hookEventName": "PreInvocation", "conversationId": conv});

    for _ in 0..3 {
        run(
            Some(("AGY_FAST_ROUTING_REMINDERS", "off")),
            None,
            search(CONV),
        )?;
    }
    assert_eq!(
        reminder(&run(
            Some(("AGY_FAST_ROUTING_REMINDERS", "off")),
            None,
            pre_payload(CONV)
        )?)?,
        None
    );
    assert!(
        !state_dir(&home).join(CONV).exists(),
        "the off switch writes no state"
    );

    let status = agy(&home)
        .env("AGY_FAST_INVOKED_AS", "agy-fast")
        .args(["config", "--routing-reminders", "off"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;
    assert!(status.success());
    let t3_home = home.join("t3-home");
    fs::create_dir_all(&t3_home)?;
    let conv = "c0ffee00-0000-4000-8000-000000000003";
    for _ in 0..3 {
        run(None, Some(&t3_home), search(conv))?;
    }
    assert_eq!(
        reminder(&run(None, Some(&t3_home), pre_payload(conv))?)?,
        None,
        "saved off holds in a T3 home"
    );
    Ok(())
}

#[test]
fn telemetry_records_one_event_per_reminder_and_none_for_a_no_op() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let events = || -> Vec<Value> {
        let path = home
            .join(".gemini")
            .join("cache")
            .join("agy-fast")
            .join("telemetry")
            .join(ACTIVE_SEGMENT_NAME);
        fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    };
    pre(&home, CONV)?;
    shell(&home, "rg -n a")?;
    assert!(
        events().is_empty(),
        "no event for no-op runs: {:?}",
        events()
    );
    shell(&home, "rg -n b")?;
    shell(&home, "rg -n c")?;
    assert!(reminder(&pre(&home, CONV)?)?.is_some());
    pre(&home, CONV)?;
    let got = events();
    assert_eq!(got.len(), 1, "{got:?}");
    let ev = got.first().ok_or("no event")?;
    assert_eq!(ev["surface"], "hook");
    assert_eq!(ev["tool"], "routing_reminder");
    // A reminder is one hook call: it must not add to the round trips that batching saved.
    assert_eq!(ev["batch_size"], 1);
    assert!(
        ev.get("round_trips_saved").is_none_or(|v| v == 0),
        "a reminder saves no round trips: {ev}"
    );
    assert!(ev["emitted_bytes"].as_u64().is_some_and(|b| b > 0));
    Ok(())
}

#[test]
fn state_files_older_than_a_week_are_pruned() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    shell(&home, "rg -n a")?;
    let dir = state_dir(&home);
    let stale = dir.join("c0ffee00-0000-4000-8000-0000000000ff");
    fs::write(&stale, b"sss")?;
    let old = SystemTime::now() - Duration::from_hours(192);
    fs::File::options()
        .write(true)
        .open(&stale)?
        .set_modified(old)?;
    post(
        &home,
        "c0ffee00-0000-4000-8000-000000000004",
        "run_command",
        &json!({"CommandLine": "rg -n a"}),
    )?;
    assert!(
        !stale.exists(),
        "a week-old state file is pruned when a new one starts"
    );
    assert!(dir.join(CONV).exists(), "a fresh state file stays");
    Ok(())
}

#[test]
fn state_file_stops_growing_at_its_size_cap() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    shell(&home, "rg -n a")?;
    let path = state_dir(&home).join(CONV);
    let cap = 64 * 1024;
    fs::write(&path, vec![b'a'; cap])?;
    shell(&home, "rg -n b")?;
    assert_eq!(
        fs::metadata(&path)?.len(),
        u64::try_from(cap)?,
        "a full state file takes no more markers"
    );
    assert_eq!(reminder(&pre(&home, CONV)?)?, None);
    Ok(())
}

#[test]
fn mcp_call_in_conversation_keeps_mcp_reminder_despite_large_cli_skills() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let crowded = home.join("crowded-gemini");
    write_skills(&crowded.join("antigravity-cli").join("skills"), 60, 1_000)?;
    let conv = "c0ffee00-0000-4000-8000-00000000000d";

    post(
        &home,
        conv,
        "call_mcp_tool",
        &json!({ "ServerName": "agy-fast_fast", "ToolName": "batch_search" }),
    )?;
    for _ in 0..3 {
        post(
            &home,
            conv,
            "run_command",
            &json!({"CommandLine": "rg -n a"}),
        )?;
    }
    let text =
        reminder(&pre_from(&home, &crowded, "antigravity-cli", conv)?)?.ok_or("no reminder")?;
    assert!(
        text.contains("`batch_search` call"),
        "conversation with prior MCP call must keep MCP reminder: {text}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn agy_1_6_2_keeps_mcp_reminder_while_1_6_1_stays_cli_only() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;

    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let crowded = home.join("crowded-gemini");
    write_skills(&crowded.join("antigravity-cli").join("skills"), 60, 1_000)?;

    let mock_bin = home.join("mock-bin");
    fs::create_dir_all(&mock_bin)?;
    fs::set_permissions(&mock_bin, fs::Permissions::from_mode(0o755))?;
    let mock_agy = mock_bin.join("agy");
    let path_env = format!("{}:/usr/bin:/bin", mock_bin.display());

    let run_pre_with_mock = |conv: &str, ver: &str| -> Result<String, Box<dyn std::error::Error>> {
        fs::write(&mock_agy, format!("#!/bin/sh\necho '{ver}'\n"))?;
        fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
        // Warm the newly written script once so macOS first-exec scan latency does not
        // consume routing-hook's 250 ms version-probe budget; this does not touch the
        // routing-hook version cache.
        let _ = Command::new(&mock_agy)
            .arg("--version")
            .output_busy_retry()?;
        for _ in 0..3 {
            post(
                &home,
                conv,
                "run_command",
                &json!({"CommandLine": "rg -n a"}),
            )?;
        }
        let logs = crowded
            .join("antigravity-cli")
            .join("brain")
            .join(conv)
            .join(".system_generated")
            .join("logs");
        let payload = json!({
            "hookEventName": "PreInvocation",
            "conversationId": conv,
            "cwd": home.to_string_lossy(),
            "transcriptPath": logs.join("transcript_full.jsonl").to_string_lossy(),
        });
        let mut cmd = agy(&home);
        cmd.env("PATH", &path_env);
        let out = hook_with(cmd, payload.to_string().as_bytes())?;
        Ok(reminder(&out)?.ok_or("no reminder")?)
    };

    let text_162 = run_pre_with_mock("c0ffee00-0000-4000-8000-00000000001a", "1.6.2")?;
    assert!(
        text_162.contains("`batch_search` call"),
        "agy 1.6.2 keeps MCP tools: {text_162}"
    );
    assert!(
        home.join(".gemini")
            .join("cache")
            .join("agy-fast")
            .join("agy-cli-version.json")
            .is_file(),
        "agy CLI version should be cached"
    );

    // Replace mock binary with 1.6.1 (different length/mtime) and verify fallback activates.
    let text_161 = run_pre_with_mock("c0ffee00-0000-4000-8000-00000000001b", "1.6.1 # older")?;
    assert!(
        text_161.contains("--cli search") && !text_161.contains("batch_search"),
        "agy 1.6.1 must fall back to CLI-only reminder: {text_161}"
    );

    // Relative PATH entries (e.g. `.`) and world-writable PATH dirs must never be executed.
    let rel_agy = home.join("agy");
    fs::write(&rel_agy, "#!/bin/sh\necho '1.6.2'\n")?;
    fs::set_permissions(&rel_agy, fs::Permissions::from_mode(0o755))?;
    let conv_rel = "c0ffee00-0000-4000-8000-00000000001c";
    for _ in 0..3 {
        post(
            &home,
            conv_rel,
            "run_command",
            &json!({"CommandLine": "rg -n a"}),
        )?;
    }
    let logs_rel = crowded
        .join("antigravity-cli")
        .join("brain")
        .join(conv_rel)
        .join(".system_generated")
        .join("logs");
    let payload_rel = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_rel,
        "cwd": home.to_string_lossy(),
        "transcriptPath": logs_rel.join("transcript_full.jsonl").to_string_lossy(),
    });
    let mut cmd_rel = agy(&home);
    cmd_rel.env("PATH", ".:/usr/bin:/bin");
    let out_rel = hook_with(cmd_rel, payload_rel.to_string().as_bytes())?;
    let text_rel = reminder(&out_rel)?.ok_or("no reminder for relative PATH")?;
    assert!(
        text_rel.contains("--cli search") && !text_rel.contains("batch_search"),
        "relative PATH ./agy must not be executed: {text_rel}"
    );

    // World-writable PATH directory must be rejected.
    let ww_bin = home.join("ww-bin");
    fs::create_dir_all(&ww_bin)?;
    fs::write(ww_bin.join("agy"), "#!/bin/sh\necho '1.6.2'\n")?;
    fs::set_permissions(ww_bin.join("agy"), fs::Permissions::from_mode(0o755))?;
    fs::set_permissions(&ww_bin, fs::Permissions::from_mode(0o777))?;
    let conv_ww = "c0ffee00-0000-4000-8000-00000000001d";
    for _ in 0..3 {
        post(
            &home,
            conv_ww,
            "run_command",
            &json!({"CommandLine": "rg -n a"}),
        )?;
    }
    let logs_ww = crowded
        .join("antigravity-cli")
        .join("brain")
        .join(conv_ww)
        .join(".system_generated")
        .join("logs");
    let payload_ww = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_ww,
        "cwd": home.to_string_lossy(),
        "transcriptPath": logs_ww.join("transcript_full.jsonl").to_string_lossy(),
    });
    let mut cmd_ww = agy(&home);
    cmd_ww.env("PATH", format!("{}:/usr/bin:/bin", ww_bin.display()));
    let out_ww = hook_with(cmd_ww, payload_ww.to_string().as_bytes())?;
    let text_ww = reminder(&out_ww)?.ok_or("no reminder for world-writable PATH")?;
    assert!(
        text_ww.contains("--cli search") && !text_ww.contains("batch_search"),
        "world-writable PATH dir must not be executed: {text_ww}"
    );

    // Group-writable PATH binary (0o775) must also be rejected.
    let group_write_bin = home.join("group-write-bin");
    fs::create_dir_all(&group_write_bin)?;
    fs::set_permissions(&group_write_bin, fs::Permissions::from_mode(0o755))?;
    fs::write(group_write_bin.join("agy"), "#!/bin/sh\necho '1.6.2'\n")?;
    fs::set_permissions(
        group_write_bin.join("agy"),
        fs::Permissions::from_mode(0o775),
    )?;
    let conv_group_write = "c0ffee00-0000-4000-8000-00000000001f";
    for _ in 0..3 {
        post(
            &home,
            conv_group_write,
            "run_command",
            &json!({"CommandLine": "rg -n a"}),
        )?;
    }
    let logs_group_write = crowded
        .join("antigravity-cli")
        .join("brain")
        .join(conv_group_write)
        .join(".system_generated")
        .join("logs");
    let payload_group_write = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_group_write,
        "cwd": home.to_string_lossy(),
        "transcriptPath": logs_group_write.join("transcript_full.jsonl").to_string_lossy(),
    });
    let mut cmd_group_write = agy(&home);
    cmd_group_write.env(
        "PATH",
        format!("{}:/usr/bin:/bin", group_write_bin.display()),
    );
    let out_group_write = hook_with(cmd_group_write, payload_group_write.to_string().as_bytes())?;
    let text_group_write =
        reminder(&out_group_write)?.ok_or("no reminder for group-writable PATH")?;
    assert!(
        text_group_write.contains("--cli search") && !text_group_write.contains("batch_search"),
        "group-writable agy binary must not be executed: {text_group_write}"
    );

    // Running session ANTIGRAVITY_LS_VERSION=cli-1.6.1 overrides a newer 1.6.2 binary on PATH.
    fs::write(&mock_agy, "#!/bin/sh\necho '1.6.2'\n")?;
    fs::set_permissions(&mock_agy, fs::Permissions::from_mode(0o755))?;
    let conv_env = "c0ffee00-0000-4000-8000-00000000001e";
    for _ in 0..3 {
        post(
            &home,
            conv_env,
            "run_command",
            &json!({"CommandLine": "rg -n a"}),
        )?;
    }
    let logs_env = crowded
        .join("antigravity-cli")
        .join("brain")
        .join(conv_env)
        .join(".system_generated")
        .join("logs");
    let payload_env = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv_env,
        "cwd": home.to_string_lossy(),
        "transcriptPath": logs_env.join("transcript_full.jsonl").to_string_lossy(),
    });
    let mut cmd_env = agy(&home);
    cmd_env
        .env("PATH", &path_env)
        .env("ANTIGRAVITY_LS_VERSION", "cli-1.6.1");
    let out_env = hook_with(cmd_env, payload_env.to_string().as_bytes())?;
    let text_env = reminder(&out_env)?.ok_or("no reminder for env version override")?;
    assert!(
        text_env.contains("--cli search") && !text_env.contains("batch_search"),
        "ANTIGRAVITY_LS_VERSION=cli-1.6.1 must override newer agy on PATH: {text_env}"
    );
    Ok(())
}

#[path = "routing_hook/mcp_identity.rs"]
mod mcp_identity;
