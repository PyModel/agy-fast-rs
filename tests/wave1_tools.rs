//! Integration tests for Wave 1 MCP tools: `quick_outline`, `read_slices`, `apply_edits`,
//! `batch_search`, and `run_checks`.

use std::fs;
use std::process::Command;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::read_slices::{
    run_quick_outline_detailed, run_read_slices, run_read_slices_detailed,
};
use agy_fast::tools::run_checks::run_checks;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn obj(v: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

#[test]
fn quick_outline_and_read_slices_work_and_report_all_failed() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let src = tmp.path().join("src");
    fs::create_dir_all(&src)?;
    fs::write(
        src.join("math.ts"),
        "export function add(a: number, b: number): number {\n  return a + b;\n}\n\nexport class Calc {\n  mul(a: number, b: number): number {\n    return a * b;\n  }\n}\n",
    )?;

    let out = run_quick_outline_detailed(&obj(json!({ "paths": ["src/math.ts"] }))?, tmp.path());
    assert!(!out.is_error);
    assert!(!out.all_sections_failed);
    assert!(out.text.contains("add"));
    assert!(out.text.contains("Calc"));

    let skel = run_quick_outline_detailed(
        &obj(json!({ "paths": ["src/math.ts"], "mode": "skeleton" }))?,
        tmp.path(),
    );
    assert!(!skel.is_error);
    assert!(skel.text.contains("add"));

    let missing =
        run_quick_outline_detailed(&obj(json!({ "paths": ["src/nope.ts"] }))?, tmp.path());
    assert!(missing.all_sections_failed);

    let sym = run_read_slices(
        &obj(json!({ "symbols": ["src/math.ts::Calc.mul"] }))?,
        tmp.path(),
    );
    assert!(!sym.is_error);
    assert!(sym.text.contains("return a * b;"));

    let range = run_read_slices_detailed(
        &obj(json!({ "lineRanges": ["src/math.ts:1-3"] }))?,
        tmp.path(),
    );
    assert!(!range.is_error);
    assert!(!range.all_sections_failed);
    assert!(range.text.contains("export function add"));

    let bad_range = run_read_slices_detailed(
        &obj(json!({ "lineRanges": ["src/missing.ts:1-3"] }))?,
        tmp.path(),
    );
    assert!(bad_range.all_sections_failed);
    Ok(())
}

#[tokio::test]
async fn apply_edits_atomic_rollback_best_effort_drift_crlf_bom_and_guards() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let a = tmp.path().join("a.txt");
    let b = tmp.path().join("b.txt");
    let mut bom_crlf = Vec::from(b"\xEF\xBB\xBF".as_slice());
    bom_crlf.extend_from_slice(b"line1\r\nold_val\r\nline3\r\n");
    fs::write(&a, &bom_crlf)?;
    fs::write(&b, "alpha\nbeta\ngamma\n")?;

    // Atomic rollback: second file fails, so first must remain unchanged.
    let res = run_apply_edits(
        &obj(json!({
            "edits": [
                { "path": "a.txt", "hunks": [{ "target": "old_val", "replacement": "new_val" }] },
                { "path": "b.txt", "hunks": [{ "target": "NONEXISTENT", "replacement": "x" }] }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        res.is_error,
        "atomic edit failure must set is_error, got: {}",
        res.text
    );
    assert_eq!(
        fs::read(&a)?,
        bom_crlf,
        "atomic edit must not modify a.txt on failure"
    );

    // bestEffort + BOM/CRLF preservation + dryRun check.
    let dry = run_apply_edits(
        &obj(json!({
            "dryRun": true,
            "diff": true,
            "edits": [
                { "path": "a.txt", "hunks": [{ "target": "old_val", "replacement": "new_val" }] }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(!dry.is_error);
    assert_eq!(fs::read(&a)?, bom_crlf, "dryRun must not write");

    let be = run_apply_edits(
        &obj(json!({
            "bestEffort": true,
            "edits": [
                { "path": "a.txt", "hunks": [{ "target": "old_val", "replacement": "new_val", "startLine": 10, "endLine": 12 }] },
                { "path": "b.txt", "hunks": [{ "target": "NONEXISTENT", "replacement": "x" }] }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(be.text.contains("a.txt"));
    let updated_a = fs::read(&a)?;
    assert!(
        updated_a.starts_with(b"\xEF\xBB\xBF"),
        "UTF-8 BOM must be preserved"
    );
    let updated_str = std::str::from_utf8(updated_a.get(3..).unwrap_or(&[]))?;
    assert_eq!(
        updated_str, "line1\r\nnew_val\r\nline3\r\n",
        "CRLF and drift recovery must succeed"
    );

    // .git guard
    let git_dir = tmp.path().join(".git");
    fs::create_dir_all(&git_dir)?;
    fs::write(git_dir.join("config"), "[core]\n")?;
    let blocked = run_apply_edits(
        &obj(json!({
            "edits": [{ "path": ".git/config", "create": "pwned", "overwrite": true }]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        blocked.is_error,
        ".git/config write must set is_error, got: {}",
        blocked.text
    );
    assert_eq!(fs::read_to_string(git_dir.join("config"))?, "[core]\n");

    // Corrupted-literal edits guard (boolean/null/empty)
    let corrupt = run_apply_edits(&obj(json!({ "edits": true }))?, tmp.path()).await;
    assert!(corrupt.is_error);

    // Inline verify
    let created = run_apply_edits(
        &obj(json!({
            "edits": [{ "path": "c.txt", "create": "created-ok\n" }],
            "verify": "echo VERIFY_PASSED"
        }))?,
        tmp.path(),
    )
    .await;
    assert!(!created.is_error);
    assert!(created.text.contains("VERIFY_PASSED") || created.text.contains("PASS"));
    Ok(())
}

#[tokio::test]
async fn batch_search_supports_all_modes_and_hardened_git() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::create_dir_all(tmp.path().join("src"))?;
    fs::write(
        tmp.path().join("src/util.ts"),
        "export function helperToken(x: number) {\n  return x + 42;\n}\n",
    )?;
    fs::write(
        tmp.path().join("src/main.ts"),
        "import { helperToken } from './util';\nconsole.log(helperToken(1));\n",
    )?;

    // Initialize a local git repo for git query + blocked flag verification.
    let _ = Command::new("git")
        .args(["init", "-q"])
        .current_dir(tmp.path())
        .status();
    let _ = Command::new("git")
        .args(["config", "user.email", "t@example.com"])
        .current_dir(tmp.path())
        .status();
    let _ = Command::new("git")
        .args(["config", "user.name", "T"])
        .current_dir(tmp.path())
        .status();
    let _ = Command::new("git")
        .args(["add", "."])
        .current_dir(tmp.path())
        .status();
    let _ = Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(tmp.path())
        .status();

    let res = run_batch_search(
        &obj(json!({
            "queries": [
                { "type": "text", "pattern": "helperToken", "outputMode": "files_with_matches" },
                { "type": "regex", "pattern": "helperToken\\(\\d+\\)" },
                { "type": "symbol", "pattern": "helperToken", "enclosing": true },
                { "type": "related", "pattern": "src/util.ts" },
                { "type": "glob", "pattern": "**/*.ts", "sortBy": "mtime" },
                { "type": "fuzzy", "pattern": "util" },
                { "type": "git", "pattern": "status --short" },
                { "type": "git", "pattern": "reset --hard HEAD" }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(res.text.contains("util.ts"));
    assert!(res.text.contains("main.ts"));
    assert!(res.text.contains("helperToken"));
    for q in 1..=8 {
        assert!(
            res.text.contains(&format!("## Query {q}")),
            "missing section for Query {q}: {}",
            res.text
        );
    }
    let q8_idx = res
        .text
        .find("## Query 8")
        .ok_or("missing Query 8 section")?;
    let q8_lower = res.text[q8_idx..].to_lowercase();
    assert!(
        q8_lower.contains("not allowed")
            || q8_lower.contains("blocked")
            || q8_lower.contains("denied")
            || q8_lower.contains("unsupported")
            || q8_lower.contains("disallowed"),
        "expected Query 8 (git reset --hard) to be blocked, got: {}",
        &res.text[q8_idx..]
    );
    Ok(())
}

#[tokio::test]
async fn run_checks_ci_env_compact_full_fail_fast_and_timeout() -> TestResult {
    let tmp = tempfile::tempdir()?;

    // Default CI=1 and explicit CI= override (POSIX sh).
    let ci_default_cmd = if cfg!(windows) {
        "echo CI_IS=%CI%"
    } else {
        "echo CI_IS=$CI"
    };
    let ci_override_cmd = if cfg!(windows) {
        r#"set "CI=" && cmd /V:ON /C "if not defined CI (echo CI_OVR=empty) else (echo CI_OVR=!CI!)""#
    } else {
        "CI= sh -c 'echo CI_OVR=${CI:-empty}'"
    };
    let res = run_checks(
        &obj(json!({
            "outputMode": "full",
            "commands": [
                { "name": "ci_default", "command": ci_default_cmd },
                { "name": "ci_override", "command": ci_override_cmd }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(!res.is_error);
    let expected_ci = std::env::var("CI").unwrap_or_else(|_| "1".to_owned());
    assert!(
        res.text.contains(&format!("CI_IS={expected_ci}")),
        "expected CI_IS={expected_ci}, got: {}",
        res.text
    );
    assert!(
        res.text.contains("CI_OVR=empty"),
        "expected CI_OVR=empty, got: {}",
        res.text
    );

    // When CI is unset in the host process, run_checks must default CI=1 (even inside GitHub Actions).
    let unset_ci_out = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .args(["--cli", "check", "--full", ci_default_cmd])
        .current_dir(tmp.path())
        .env_remove("CI")
        .output()?;
    assert!(unset_ci_out.status.success());
    assert!(
        String::from_utf8_lossy(&unset_ci_out.stdout).contains("CI_IS=1"),
        "expected default CI_IS=1 when CI is unset, got: {}",
        String::from_utf8_lossy(&unset_ci_out.stdout)
    );

    // failFast with concurrency=1 stops after first failure.
    let sentinel = tmp.path().join("ran.flag");
    let skip_cmd = if cfg!(windows) {
        format!(r#"cmd /C "echo x > \"{}\"""#, sentinel.display())
    } else {
        format!("touch '{}'", sentinel.display())
    };
    let ff = run_checks(
        &obj(json!({
            "concurrency": 1,
            "failFast": true,
            "commands": [
                { "name": "fail_one", "command": "exit 2" },
                { "name": "should_skip", "command": skip_cmd }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(!sentinel.exists(), "skipped command must not execute");
    assert!(ff.text.contains("skipped (failFast)"));

    // Timeout enforcement kills sleeping process.
    let slow_cmd = if cfg!(windows) {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };
    let started = std::time::Instant::now();
    let to = run_checks(
        &obj(json!({
            "timeoutSec": 1,
            "commands": [
                { "name": "slow", "command": slow_cmd }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "timeout command took too long: {:?}",
        started.elapsed()
    );
    let to_lower = to.text.to_lowercase();
    assert!(
        to_lower.contains("timed out") || to_lower.contains("timeout"),
        "expected timeout marker in output, got: {}",
        to.text
    );
    Ok(())
}
