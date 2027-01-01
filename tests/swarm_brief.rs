//! `routing-hook` on `PreToolUse`: the assignment of a new swarm worker gets the CLI commands.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::utils::telemetry::ACTIVE_SEGMENT_NAME;
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

/// A temporary home whose path has no symlink, as the strict cache checks require.
fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn agy(home: &Path) -> Command {
    agy_at(Path::new(BIN), home)
}

fn agy_at(bin: &Path, home: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "1");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_SWARM_RULES",
        "AGY_FAST_INVOKED_AS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

/// Runs the hook as Antigravity does before the call `swarm` with `args`.
fn before_swarm(mut cmd: Command, args: &Value) -> Result<Value, Box<dyn std::error::Error>> {
    let payload = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "c0ffee00-0000-4000-8000-000000000001",
        "toolCall": { "id": "call_1", "name": "swarm", "args": args },
    });
    let mut child = cmd
        .arg("routing-hook")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    if let Some(mut pipe) = child.stdin.take() {
        pipe.write_all(payload.to_string().as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "{out:?}");
    Ok(serde_json::from_slice(&out.stdout)?)
}

#[test]
fn a_new_worker_gets_the_commands_after_its_assignment() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let brief = "Own `src/a.rs`.\n\n- Say \"done\" \u{2713}\n";
    let args = json!({ "action": "add", "name": "api", "brief": brief, "workspace": "share" });

    let reply = before_swarm(agy(&home), &args)?;
    let longer = reply["overwrite"]["brief"].as_str().ok_or("no brief")?;
    let note = longer
        .strip_prefix(brief.trim_end())
        .ok_or_else(|| format!("the assignment changed: {longer}"))?;
    for part in ["--cli", " search --path src", "outline", "slice", "check"] {
        assert!(note.contains(part), "no {part:?} in {note}");
    }
    // Antigravity merges the reply into the call and keeps every argument that it does not name.
    assert_eq!(
        reply,
        json!({ "overwrite": { "brief": longer } }),
        "no other argument and no decision"
    );

    // The same assignment again, for example after a failed call, does not get a second note.
    let again = json!({ "action": "add", "name": "api", "brief": longer });
    assert_eq!(before_swarm(agy(&home), &again)?, json!({}));

    let events = fs::read_to_string(
        home.join(".gemini/cache/agy-fast/telemetry")
            .join(ACTIVE_SEGMENT_NAME),
    )?;
    assert_eq!(events.matches(r#""tool":"swarm_brief""#).count(), 1);
    assert!(!events.contains("Own `src/a.rs`"), "{events}");
    let event = events
        .lines()
        .map(serde_json::from_str::<Value>)
        .find(|event| event.as_ref().is_ok_and(|e| e["tool"] == "swarm_brief"))
        .ok_or("no event")??;
    // Like every hook event, it counts the whole line that the hook printed.
    assert_eq!(event["emitted_bytes"], reply.to_string().len() + 1);
    Ok(())
}

#[test]
fn the_setting_turns_the_commands_off() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let args = json!({ "action": "add", "name": "api", "brief": "Fix it." });
    let is_on = |cmd: Command| -> Result<bool, Box<dyn std::error::Error>> {
        Ok(before_swarm(cmd, &args)? != json!({}))
    };
    assert!(is_on(agy(&home))?, "on by default");
    let mut by_env = agy(&home);
    by_env.env("AGY_FAST_SWARM_RULES", "off");
    assert!(!is_on(by_env)?);
    for (value, expected) in [("off", false), ("on", true)] {
        let out = agy(&home)
            .args(["config", "--swarm-rules", value])
            .output()?;
        assert!(out.status.success(), "{out:?}");
        assert_eq!(is_on(agy(&home))?, expected, "{value}");
    }
    Ok(())
}

/// The old version installs an update and writes only the events that it knows.
#[test]
fn a_session_adds_the_hook_that_an_older_version_did_not_install() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let out = agy(&home)
        .args(["install", "--no-enable", "--no-acp"])
        .output()?;
    assert!(out.status.success(), "{out:?}");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    let path = plugin.join("hooks.json");
    let read = || -> Result<Value, Box<dyn std::error::Error>> {
        Ok(serde_json::from_slice(&fs::read(&path)?)?)
    };
    let complete = read()?;
    assert!(complete["agy-fast-routing"]["PreToolUse"].is_array());

    let start = |prompt: &str| -> TestResult {
        let bin = plugin
            .join("bin")
            .join(Path::new(BIN).file_name().ok_or("no name")?);
        let mut child = agy_at(&bin, &home)
            // The session asks Git.
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("AGY_FAST_TELEMETRY", "0")
            .arg("session-start")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut pipe) = child.stdin.take() {
            pipe.write_all(
                json!({ "cwd": home, "lastUserInput": prompt })
                    .to_string()
                    .as_bytes(),
            )?;
        }
        assert!(child.wait()?.success());
        Ok(())
    };
    let mut old = complete.clone();
    old["agy-fast-routing"]
        .as_object_mut()
        .ok_or("no routing hook")?
        .remove("PreToolUse");
    fs::write(&path, old.to_string())?;
    start("/plan Review the change")?;
    assert_eq!(read()?, old, "plan mode changes nothing");
    start("Fix the bug")?;
    assert_eq!(read()?, complete);

    // A team shares the plugin in its repository.
    fs::write(&path, old.to_string())?;
    let git = |args: &[&str]| {
        let mut cmd = Command::new("git");
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("GIT_")
            {
                cmd.env_remove(key);
            }
        }
        cmd.current_dir(&home)
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .args(args)
            .status()
    };
    assert!(git(&["init", "-q"])?.success());
    let file = ".gemini/config/plugins/agy-fast/hooks.json";
    assert!(git(&["add", "-f", file])?.success());
    start("Fix the bug")?;
    assert_eq!(read()?, old, "Git tracks this file");

    // A file without the routing hook, or one that is not JSON, is for `agy-fast doctor`.
    assert!(git(&["rm", "-q", "--cached", "-f", file])?.success());
    for text in ["{}", "not json"] {
        fs::write(&path, text)?;
        start("Fix the bug")?;
        assert_eq!(fs::read_to_string(&path)?, text);
    }
    Ok(())
}
