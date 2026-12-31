//! End-to-end, concurrency, differential, and property tests for deterministic
//! model, reasoning-effort, Orchestrator-handoff, subagent-inheritance, and W3C/SEP-414 attribution.

#![forbid(unsafe_code)]

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use agy_fast::utils::telemetry::TelemetryPaths;

#[path = "support/urls.rs"]
mod urls;

#[path = "model_effort_orchestrator_attribution/mcp_and_cli_attribution.rs"]
mod mcp_and_cli_attribution;
#[path = "model_effort_orchestrator_attribution/model_parsing.rs"]
mod model_parsing;
#[path = "model_effort_orchestrator_attribution/orchestrator_and_subagents.rs"]
mod orchestrator_and_subagents;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn make_paths(dir: &Path) -> TelemetryPaths {
    let telem = dir.join("telemetry");
    TelemetryPaths {
        cache_dir: dir.to_path_buf(),
        strict_dirs: vec![dir.to_path_buf(), telem.clone()],
        telemetry_dir: telem,
    }
}

fn run_bin_with_stdin(
    args: &[&str],
    home: &Path,
    paths: &TelemetryPaths,
    extra_env: &[(&str, &str)],
    stdin_payload: Option<&str>,
) -> Result<std::process::Output, Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_CACHE_DIR", &paths.cache_dir)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY_DIR", &paths.telemetry_dir)
        .env("AGY_FAST_TELEMETRY", "1")
        .env_remove("TRACEPARENT")
        .env_remove("traceparent")
        .env_remove("BAGGAGE")
        .env_remove("baggage")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .stdin(if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn()?;
    if let Some(body) = stdin_payload
        && let Some(mut stdin) = child.stdin.take()
    {
        stdin.write_all(body.as_bytes())?;
    }
    Ok(child.wait_with_output()?)
}
