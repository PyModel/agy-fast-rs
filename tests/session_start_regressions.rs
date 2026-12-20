//! Regression tests for the `SessionStart` snapshot: what it shows, what it costs on every turn,
//! and when telemetry reports that it leaves something out.

#![forbid(unsafe_code)]

use std::fs;
use std::io::Write;
use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{Command, Stdio};

use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

struct HookRun {
    message: String,
    emitted_bytes: usize,
    wire_clamped: bool,
}

/// Runs the hook for `workspace` and reads back the one telemetry event that it writes.
fn run_hook(root: &Path, workspace: &Path) -> Result<HookRun, Box<dyn std::error::Error>> {
    let home = root.join("home");
    let cache = root.join("cache");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&cache)?;
    let mut cmd = Command::new(BIN);
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_STABLE_PREFIX_ONLY",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    let mut child = cmd
        .arg("session-start")
        .current_dir(workspace)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("AGY_FAST_CACHE_DIR", &cache)
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_SWARM_RULES", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(
            json!({ "cwd": workspace.to_string_lossy() })
                .to_string()
                .as_bytes(),
        )?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success(), "session-start failed: {out:?}");
    let reply: Value = serde_json::from_slice(&out.stdout)?;
    let event = telemetry_events(&cache.join("telemetry"))?
        .into_iter()
        .find(|event| event["tool"] == "session_start")
        .ok_or("missing session_start telemetry event")?;
    Ok(HookRun {
        message: reply
            .pointer("/injectSteps/0/systemMessage/systemMessage")
            .and_then(Value::as_str)
            .ok_or("missing snapshot")?
            .to_owned(),
        emitted_bytes: out.stdout.len(),
        wire_clamped: event["wire_clamped"] == true,
    })
}

fn telemetry_events(dir: &Path) -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut events = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_file() {
            events.extend(
                fs::read_to_string(path)?
                    .lines()
                    .filter_map(|line| serde_json::from_str(line).ok()),
            );
        }
    }
    Ok(events)
}

/// A workspace with 24 directories of six long file names and a package manifest.
fn large_workspace(ws: &Path) -> std::io::Result<()> {
    for i in 0..24 {
        let dir = ws.join(format!("module_component_directory_{i:02}"));
        fs::create_dir_all(&dir)?;
        for j in 0..6 {
            fs::write(
                dir.join(format!("long_implementation_file_{j:02}.rs")),
                "pub fn f() {}\n",
            )?;
        }
    }
    fs::write(
        ws.join("package.json"),
        json!({
            "name": "large-snapshot-test-package",
            "scripts": {
                "build": "tsc",
                "test": "vitest",
                "lint": "eslint .",
                "typecheck": "tsc --noEmit",
                "format": "prettier -w .",
                "validate": "npm run lint && npm test"
            }
        })
        .to_string(),
    )
}

#[test]
fn d10_snapshot_of_a_large_workspace_is_complete_and_small() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    large_workspace(&ws)?;

    let run = run_hook(tmp.path(), &ws)?;
    let layout = run
        .message
        .lines()
        .find_map(|line| line.strip_prefix("Layout: "))
        .ok_or_else(|| format!("no layout: {}", run.message))?;
    let (shown, hidden) = match layout.rsplit_once("; +") {
        Some((shown, more)) => (shown, more.trim_end_matches(" more").parse::<usize>()?),
        None => (layout, 0),
    };
    assert_eq!(
        shown.split("; ").count() + hidden,
        25,
        "24 directories and one file are shown or counted: {layout}"
    );
    assert!(
        !run.message.contains("capped]"),
        "no section is cut: {}",
        run.message
    );
    assert!(!run.wire_clamped, "telemetry must not report a cut");
    assert!(
        run.emitted_bytes <= 920,
        "every turn pays for the snapshot: {} bytes",
        run.emitted_bytes
    );
    Ok(())
}

#[test]
fn d10_snapshot_lists_the_test_target_of_a_long_makefile() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let mut makefile: String = ('a'..='p')
        .flat_map(|c| [format!("report-{c}:"), "\t@true".to_owned()])
        .collect::<Vec<_>>()
        .join("\n");
    makefile.push_str("\ntest:\n\t@true\n");
    fs::write(ws.join("Makefile"), makefile)?;

    let message = run_hook(tmp.path(), &ws)?.message;
    assert!(
        message.contains("Makefile: test, report-a"),
        "the test target comes first: {message}"
    );
    assert!(
        message.contains("+9"),
        "hidden targets are counted: {message}"
    );
    Ok(())
}

/// The snapshot drops a section only when the workspace path takes its space, and reports it.
#[cfg(unix)]
#[test]
fn d10_telemetry_reports_a_snapshot_section_that_does_not_fit() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let deep: PathBuf = std::iter::once(tmp.path().to_path_buf())
        .chain((0..4).map(|i| PathBuf::from(format!("{i}").repeat(150))))
        .collect();
    let nested = deep.join("service");
    fs::create_dir_all(&nested)?;
    fs::write(nested.join("AGENTS.md"), "# Rules\n")?;

    let run = run_hook(tmp.path(), &deep)?;
    assert!(!run.message.contains("Rules: "), "{}", run.message);
    assert!(run.wire_clamped, "a missing section must be reported");
    Ok(())
}
