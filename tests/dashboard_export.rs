//! `dashboard --export` must not replace a file that the user did not offer.

use std::fs;
use std::path::Path;
use std::process::Command;

/// Runs `dashboard` with `args` in `dir`, with an empty home and no telemetry.
fn run_export(dir: &Path, args: &[&str]) -> std::io::Result<std::process::Output> {
    Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .current_dir(dir)
        .env("HOME", dir)
        .env("USERPROFILE", dir)
        .env("AGY_FAST_TELEMETRY_DIR", dir.join("telemetry"))
        .env_remove("GEMINI_HOME")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .arg("dashboard")
        .args(args)
        .output()
}

#[test]
fn an_export_replaces_an_existing_file_only_with_force() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let report = dir.path().join("report.html");
    fs::write(&report, "my notes")?;

    let refused = run_export(dir.path(), &["--export", "report.html"])?;
    assert_eq!(refused.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        stderr.contains("report.html") && stderr.contains("--force"),
        "{stderr}"
    );
    assert_eq!(fs::read_to_string(&report)?, "my notes");

    let forced = run_export(dir.path(), &["--export", "report.html", "--force"])?;
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert!(fs::read_to_string(&report)?.starts_with("<!doctype html>"));

    let fresh = run_export(dir.path(), &["--export", "new/report.html"])?;
    assert!(
        fresh.status.success(),
        "{}",
        String::from_utf8_lossy(&fresh.stderr)
    );
    assert!(dir.path().join("new/report.html").is_file());

    for args in [&["--export", "new"][..], &["--export", "new", "--force"]] {
        let folder = run_export(dir.path(), args)?;
        assert_eq!(folder.status.code(), Some(1));
        assert!(String::from_utf8_lossy(&folder.stderr).contains("new is a folder"));
    }

    let unnamed = run_export(dir.path(), &["--export", "--force"])?;
    assert_eq!(unnamed.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&unnamed.stderr).contains("missing value after --export"));
    assert!(!dir.path().join("--force").exists());

    let alone = run_export(dir.path(), &["--force", "--json"])?;
    assert_eq!(alone.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&alone.stderr).contains("--force needs --export"));
    Ok(())
}
