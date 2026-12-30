//! Regression tests for defects found in live v0.7.x Antigravity telemetry: `doctor` version
//! drift, split multi-home telemetry, corrupted-argument classification, and advisor conflicts.

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Value, json};

#[path = "live_telemetry_regressions/benchmark_analysis.rs"]
mod benchmark_analysis;
#[cfg(unix)]
#[path = "live_telemetry_regressions/doctor_versions.rs"]
mod doctor_versions;
#[cfg(unix)]
#[path = "live_telemetry_regressions/run_checks_and_redaction.rs"]
mod run_checks_and_redaction;
#[path = "live_telemetry_regressions/telemetry_and_advisors.rs"]
mod telemetry_and_advisors;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");
#[cfg(unix)]
const CLI_VERSION: &str = env!("CARGO_PKG_VERSION");

/// A temporary home whose path has no symlink, as the strict cache checks require. On Windows,
/// `canonicalize` gives a verbatim `\\?\` path, which no real home has, and the plain path has no
/// symlink.
fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

/// `agy-fast-mcp` confined to a synthetic home so no test reads or writes the real one.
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
        "AGY_FAST_SPILL",
        "AGY_FAST_SPILL_DIR",
        "AGY_FAST_TOOL_LOADING",
        "AGY_FAST_EDITS_FORMAT",
        "AGY_FAST_HOST",
        "ANTIGRAVITY_APP_DATA_DIR",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn run_json(cmd: &mut Command) -> Result<Value, Box<dyn std::error::Error>> {
    let out = cmd.output_busy_retry()?;
    serde_json::from_slice(&out.stdout).map_err(|e| {
        format!(
            "invalid JSON ({e}): stdout={} stderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        )
        .into()
    })
}

#[cfg(unix)]
fn global_plugin_dir(home: &Path) -> PathBuf {
    home.join(".gemini/config/plugins/agy-fast")
}

fn write_json(path: &Path, value: &Value) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, value.to_string())?;
    Ok(())
}

fn command_of<'a>(recs: &'a Value, id: &str) -> Option<&'a str> {
    recs.as_array()?
        .iter()
        .find(|r| r.get("id").and_then(Value::as_str) == Some(id))?
        .get("command")?
        .as_str()
}

fn call_step(step: u64, id: &str, tool: &str, args: &Value) -> String {
    json!({
        "step_index": step,
        "type": "PLANNER_RESPONSE",
        "created_at": "2026-12-20T01:00:00.000Z",
        "tool_calls": [{
            "id": id,
            "name": "call_mcp_tool",
            "args": {"ServerName": "agy-fast_fast", "ToolName": tool, "Arguments": args}
        }]
    })
    .to_string()
}
