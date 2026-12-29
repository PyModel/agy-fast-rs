//! Regression tests for S4 (`context_notice` 180k / 100k thresholds) and S7
//! (`session_start` fresh-snapshot header, `/plan` live Git retention, and tight git stall
//! timeout + wedged-git fallback skip).

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::runtime::session_start::MAX_SNAPSHOT_BYTES;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
const CONV: &str = "c0ffee00-0000-4000-8000-000000000047";

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn base_cmd(home: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
        "AGY_FAST_STABLE_PREFIX_ONLY",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "AGY_FAST_INVOKED_AS",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_SWARM_RULES", "off")
        .env("AGY_FAST_TELEMETRY", "0");
    cmd
}

fn run_hook_json(
    mut cmd: Command,
    subcommand: &str,
    payload: &Value,
) -> Result<Value, Box<dyn std::error::Error>> {
    let mut child = cmd
        .arg(subcommand)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{subcommand} failed: {out:?}");
    Ok(serde_json::from_slice(&out.stdout)?)
}

fn injected_message(reply: &Value) -> Option<String> {
    reply
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn pre_invocation_with_tokens(
    home: &Path,
    cache_read_tokens: u64,
) -> Result<Option<String>, Box<dyn std::error::Error>> {
    let transcript = home.join("transcript.jsonl");
    let user = json!({"type": "USER_INPUT", "content": "hi"});
    let turn = json!({
        "type": "PLANNER_RESPONSE",
        "input_tokens": 1_000,
        "cache_read_tokens": cache_read_tokens
    });
    fs::write(&transcript, format!("{user}\n{user}\n{turn}\n"))?;
    let payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": CONV,
        "cwd": home.to_string_lossy(),
        "transcriptPath": transcript.to_string_lossy(),
    });
    let reply = run_hook_json(base_cmd(home, home), "routing-hook", &payload)?;
    Ok(injected_message(&reply))
}

fn init_dirty_git_workspace(home: &Path, workspace: &Path) -> TestResult {
    fs::create_dir_all(workspace.join("src"))?;
    fs::write(workspace.join("src/lib.rs"), "pub fn initial() {}\n")?;
    fs::write(
        workspace.join("package.json"),
        json!({ "name": "session-start-test", "scripts": { "test": "vitest" } }).to_string(),
    )?;
    let empty_gitconfig = home.join(".empty-gitconfig");
    fs::write(&empty_gitconfig, "")?;
    let run_git = |args: &[&str]| -> TestResult {
        let out = Command::new("git")
            .args(args)
            .current_dir(workspace)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env_remove("XDG_CONFIG_HOME")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_CONFIG_COUNT")
            .env("GIT_CONFIG_GLOBAL", &empty_gitconfig)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .output()?;
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
        Ok(())
    };
    run_git(&["init", "-q", "-b", "main"])?;
    run_git(&["add", "."])?;
    run_git(&["commit", "-q", "-m", "initial commit"])?;
    fs::write(workspace.join("src/lib.rs"), "pub fn modified() {}\n")?;
    fs::write(workspace.join("notes.txt"), "untracked\n")?;
    Ok(())
}

#[test]
fn s4_context_notice_triggers_at_180k_and_rearms_below_100k() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let state_dir = home.join(".gemini/cache/agy-fast/routing");

    // 1k + 178k = 179k < 180k: no notice and no state created.
    assert_eq!(pre_invocation_with_tokens(&home, 178_000)?, None);
    assert!(!state_dir.exists(), "below threshold must not write state");

    // 1k + 199k = 200k >= 180k: fires once with /compact guidance.
    let first = pre_invocation_with_tokens(&home, 199_000)?.ok_or("expected 200k notice")?;
    assert!(
        first.contains("200k") && first.contains("/compact"),
        "unexpected notice: {first}"
    );
    assert!(first.len() < 400, "notice too long: {}", first.len());

    // Already noticed: stays silent above threshold and does not rearm at exact 100k.
    assert_eq!(pre_invocation_with_tokens(&home, 250_000)?, None);
    assert_eq!(pre_invocation_with_tokens(&home, 99_000)?, None);
    assert_eq!(
        pre_invocation_with_tokens(&home, 199_000)?,
        None,
        "100k must not rearm"
    );

    // 1k + 98k = 99k < 100k: rearms silently, then 1k + 179k = 180k notifies again.
    assert_eq!(pre_invocation_with_tokens(&home, 98_000)?, None);
    let second = pre_invocation_with_tokens(&home, 179_000)?.ok_or("expected rearmed notice")?;
    assert!(
        second.contains("180k") && second.contains("/compact"),
        "unexpected rearmed notice: {second}"
    );
    Ok(())
}

#[test]
fn s7_snapshot_header_signals_freshness_keeps_plan_git_and_preserves_stable_prefix() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("repo");
    init_dirty_git_workspace(&home, &ws)?;

    let normal_reply = run_hook_json(
        base_cmd(&home, &ws),
        "session-start",
        &json!({ "cwd": ws.to_string_lossy(), "lastUserInput": "Fix the bug" }),
    )?;
    let normal = injected_message(&normal_reply).ok_or("missing normal snapshot")?;

    let plan_reply = run_hook_json(
        base_cmd(&home, &ws),
        "session-start",
        &json!({ "cwd": ws.to_string_lossy(), "lastUserInput": "/plan Review the change" }),
    )?;
    let plan = injected_message(&plan_reply).ok_or("missing plan snapshot")?;

    let subagent_reply = run_hook_json(
        base_cmd(&home, &ws),
        "session-start",
        &json!({
            "cwd": ws.to_string_lossy(),
            "conversationId": "child-1",
            "parentConversationId": "parent-1",
        }),
    )?;
    let subagent = injected_message(&subagent_reply).ok_or("missing subagent snapshot")?;

    for (label, msg) in [("normal", &normal), ("plan", &plan)] {
        assert!(
            msg.starts_with("[agy-fast startup snapshot] Workspace:"),
            "{label}: missing leading marker: {msg}"
        );
        assert!(
            msg.contains("| fresh; skip ls"),
            "{label}: missing layout freshness hint: {msg}"
        );
        assert!(msg.contains("Layout: "), "{label}: missing Layout: {msg}");
        assert!(
            msg.contains("Git: branch main; 2 changed (fresh; skip git status):"),
            "{label}: expected live Git summary with freshness hint: {msg}"
        );
        assert!(
            msg.len() <= MAX_SNAPSHOT_BYTES,
            "{label}: exceeded {MAX_SNAPSHOT_BYTES}B cap ({}B): {msg}",
            msg.len()
        );
    }

    assert!(
        !subagent.contains("Git: branch "),
        "subagent must omit Git summary: {subagent}"
    );
    assert!(
        !subagent.contains("skip git status"),
        "subagent without Git must not claim skip git status: {subagent}"
    );
    assert!(
        normal.starts_with(&subagent),
        "full snapshot must preserve exact stable prefix\nstable:\n{subagent}\nfull:\n{normal}"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
fn s7_git_stall_uses_tracked_fallback_and_skips_it_when_git_log_also_times_out() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("repo");
    init_dirty_git_workspace(&home, &ws)?;

    let base_path = std::env::var_os("PATH").ok_or("PATH must be set")?;
    let real_git = std::env::split_paths(&base_path)
        .map(|dir| dir.join("git"))
        .find(|p| p.is_file())
        .ok_or("expected git binary on PATH")?;
    let base_path = base_path.to_string_lossy().into_owned();

    // 1) Primary status stalls, git log succeeds -> tracked `-uno` fallback runs and reports
    //    tracked dirty files without hanging for the old 500ms+250ms budget.
    let shim_fb = home.join("shim-fb");
    fs::create_dir_all(&shim_fb)?;
    let fb_sentinel = home.join("fb-ran");
    let shim_fb_git = shim_fb.join("git");
    fs::write(
        &shim_fb_git,
        format!(
            "#!/bin/sh\n\
is_status=0\n\
is_uno=0\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    status) is_status=1 ;;\n\
    -uno|--untracked-files=no) is_uno=1 ;;\n\
  esac\n\
done\n\
if [ \"$is_status\" -eq 1 ]; then\n\
  if [ \"$is_uno\" -eq 1 ]; then\n\
    : > \"{sentinel}\"\n\
  else\n\
    sleep 1\n\
  fi\n\
fi\n\
exec \"{real_git}\" \"$@\"\n",
            sentinel = fb_sentinel.display(),
            real_git = real_git.display(),
        ),
    )?;
    fs::set_permissions(&shim_fb_git, fs::Permissions::from_mode(0o755))?;
    let _ = Command::new(&shim_fb_git).arg("--version").output()?;

    let mut cmd_fb = base_cmd(&home, &ws);
    cmd_fb.env("PATH", format!("{}:{base_path}", shim_fb.display()));
    let fb_reply = run_hook_json(
        cmd_fb,
        "session-start",
        &json!({ "cwd": ws.to_string_lossy() }),
    )?;
    let fb_msg = injected_message(&fb_reply).ok_or("missing fallback snapshot")?;
    assert!(fb_sentinel.is_file(), "expected -uno fallback to run");
    assert!(
        fb_msg.contains("Git: branch main; 1 changed (tracked only; git timed out):"),
        "unexpected tracked fallback snapshot: {fb_msg}"
    );
    assert!(
        !fb_msg.contains("skip git status"),
        "tracked-only fallback must not claim skip git status: {fb_msg}"
    );
    assert!(
        fb_msg.contains("Commits: "),
        "expected commits from fast git log: {fb_msg}"
    );

    // 2) Both primary status and git log time out (wedged git/host) -> skip doomed `-uno`
    //    fallback completely and emit `.git/HEAD` branch with status unknown.
    let shim_wedged = home.join("shim-wedged");
    fs::create_dir_all(&shim_wedged)?;
    let wedged_sentinel = home.join("wedged-fb-ran");
    let shim_wedged_git = shim_wedged.join("git");
    fs::write(
        &shim_wedged_git,
        format!(
            "#!/bin/sh\n\
for arg in \"$@\"; do\n\
  case \"$arg\" in\n\
    -uno|--untracked-files=no) : > \"{sentinel}\" ;;\n\
  esac\n\
done\n\
sleep 1\n",
            sentinel = wedged_sentinel.display()
        ),
    )?;
    fs::set_permissions(&shim_wedged_git, fs::Permissions::from_mode(0o755))?;

    let mut cmd_wedged = base_cmd(&home, &ws);
    cmd_wedged.env("PATH", format!("{}:{base_path}", shim_wedged.display()));
    let wedged_reply = run_hook_json(
        cmd_wedged,
        "session-start",
        &json!({ "cwd": ws.to_string_lossy() }),
    )?;
    let wedged_msg = injected_message(&wedged_reply).ok_or("missing wedged snapshot")?;
    assert!(
        !wedged_sentinel.exists(),
        "-uno fallback must be skipped when git log also timed out"
    );
    assert!(
        wedged_msg.contains("Git: branch main; status unknown (git timed out)"),
        "unexpected wedged snapshot: {wedged_msg}"
    );
    assert!(
        !wedged_msg.contains("skip git status"),
        "wedged git timeout must not claim skip git status: {wedged_msg}"
    );
    Ok(())
}
