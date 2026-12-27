use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::utils::telemetry::{TelemetryPaths, classify_error, read_events};
use serde_json::json;
use std::fs;
type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn read_old_error_codes_without_rewriting_history() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().to_path_buf();
    let paths = TelemetryPaths {
        cache_dir: dir.clone(),
        telemetry_dir: dir.clone(),
        strict_dirs: vec![dir.clone()],
    };
    let cases = [
        (
            "read_slices",
            "tool_error",
            "Error: provide at least one entry in 'outlines', 'slices', 'lineRanges', 'symbols', or 'pack'.",
            "protocol_error",
        ),
        (
            "batch_search",
            "tool_error",
            "Error: 'queries' supports at most 20 queries per call.",
            "protocol_error",
        ),
        (
            "apply_edits",
            "tool_error",
            "Error: 'cwd' is required because this host did not report a workspace root via MCP roots/list and the MCP server started in...",
            "protocol_error",
        ),
        (
            "batch_search",
            "tool_error",
            "Error: cwd does not exist: <path>",
            "cwd_not_found",
        ),
        (
            "apply_edits",
            "timeout",
            "Validation failed (0 files modified): - 'verify' must be a command string or { command, cwd?, timeoutSec? } object.",
            "protocol_error",
        ),
        (
            "apply_edits",
            "tool_error",
            "Validation failed (0 files modified): - display.swift: must specify either non-empty 'hunks' or 'create'",
            "protocol_error",
        ),
        (
            "apply_edits",
            "corrupted_host_args",
            "Validation failed (0 files modified): nested argument serialization corruption detected in call_mcp_tool.",
            "corrupted_host_args",
        ),
        (
            "apply_edits",
            "hunk_miss",
            "Atomic edit aborted (0 files modified): - test.rs hunk #2: target text not found.",
            "hunk_miss",
        ),
        (
            "apply_edits",
            "hunk_miss",
            "Atomic edit aborted (0 files modified): - test.rs hunk #3: target matched 2 times (lines: 228, 282). Narrow the line b...",
            "hunk_ambiguous",
        ),
        (
            "apply_edits",
            "timeout",
            "Edit aborted (0 files modified): - timeout.txt hunk #1: target matched 2 times.",
            "hunk_ambiguous",
        ),
        (
            "apply_edits",
            "hunk_miss",
            "Partial dry-run (1/2 file(s) valid; 1 file(s) failed): - f hunk #1: target has overlapping matches.",
            "hunk_ambiguous",
        ),
        (
            "apply_edits",
            "timeout",
            "Atomic edit aborted (0 files modified): - timeout.txt: hunk #1 and hunk #2 overlap near line 1. Combine them into one hunk using the current file text as the tar...",
            "hunk_miss",
        ),
        (
            "apply_edits",
            "rev_mismatch",
            "Atomic edit aborted (0 files modified): - a.txt hunk #1: target text not found.",
            "rev_mismatch",
        ),
        (
            "apply_edits",
            "hunk_miss",
            "Atomic edit aborted (0 files modified): - a.txt hunk #1: target mat...",
            "hunk_miss",
        ),
        (
            "run_checks",
            "timeout",
            "Error: commands[1].cwd does not exist: <path>",
            "cwd_not_found",
        ),
        (
            "apply_edits",
            "protocol_error",
            "Validation failed (0 files modified): - 'verify.cwd' directory not found: <path>",
            "cwd_not_found",
        ),
        (
            "apply_edits",
            "timeout",
            "verify command timed out after 60s",
            "timeout",
        ),
        (
            "run_checks",
            "timeout",
            "Validation failed (0 files modified): - 'verify' must be a command string",
            "timeout",
        ),
    ];
    let file = dir.join("events.jsonl");
    let fixture = cases.iter().map(|(tool,code,summary,_)| json!({
        "v":1,"ts_ms":42,"surface":"mcp","tool":tool,"ws":"ws:0123456789ab","total_us":20,"ok":false,
        "error_code":code,"error_summary":summary,"tokens_saved":8,"round_trips_saved":2
    }).to_string()).collect::<Vec<_>>().join("\n");
    fs::write(&file, &fixture)?;
    let read = read_events(&paths);
    assert_eq!(read.events.len(), cases.len());
    for (event, (_, _, _, expected)) in read.events.iter().zip(cases) {
        assert_eq!(event.error_code.as_deref(), Some(expected));
        assert_eq!((event.tokens_saved, event.round_trips_saved), (0, 0));
    }
    assert_eq!(fs::read_to_string(file)?, fixture);
    Ok(())
}

#[tokio::test]
async fn empty_or_corrupt_hunks_never_commit_part_of_an_edit() -> TestResult {
    let dir = tempfile::tempdir()?;
    for broken in [json!([]), json!([null]), json!([false]), json!("[]")] {
        let args = json!({"bestEffort":true, "edits":[{"path":"untouched","create":"oops"},{"path":"other","hunks":broken}]});
        let result = run_apply_edits(args.as_object().ok_or("missing args")?, dir.path()).await;
        assert!(
            result.is_error
                && result.text.contains("edits[1].hunks")
                && result.text.contains("JSON array string"),
            "{}",
            result.text
        );
        assert!(!dir.path().join("untouched").exists());
    }
    let valid = json!({"edits":[{"path":"untouched","hunks":[],"create":"safe"}]});
    let mut args = valid.as_object().ok_or("missing args")?.clone();
    for invalid in [false, true] {
        args.insert("verify".to_owned(), json!(invalid));
        let result = run_apply_edits(&args, dir.path()).await;
        assert!(
            result.is_error && result.text.contains("omit"),
            "{}",
            result.text
        );
        assert!(!dir.path().join("untouched").exists());
    }
    args.remove("verify");
    let result = run_apply_edits(&args, dir.path()).await;
    assert!(!result.is_error, "{}", result.text);
    assert_eq!(fs::read_to_string(dir.path().join("untouched"))?, "safe");
    Ok(())
}

#[tokio::test]
async fn require_a_unique_current_target_before_writing() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("example.txt");
    fs::write(&path, "same\nsame\n")?;
    for (target, code) in [("gone", "hunk_miss"), ("same", "hunk_ambiguous")] {
        let edits = json!([{"path":"example.txt","hunks":[{"target":target,"replacement":"new"}]}]);
        let args = json!({"edits":edits.to_string()});
        let result = run_apply_edits(args.as_object().ok_or("missing args")?, dir.path()).await;
        assert!(result.is_error);
        assert_eq!(
            classify_error("apply_edits", &result.text, true, false, false)
                .0
                .as_deref(),
            Some(code)
        );
        assert_eq!(fs::read_to_string(&path)?, "same\nsame\n");
    }
    Ok(())
}

#[tokio::test]
async fn best_effort_classifies_only_failed_hunks() -> TestResult {
    for (partial, dry_run) in [(false, false), (true, false), (true, true)] {
        for (target, expected) in [("same", "hunk_ambiguous"), ("gone", "hunk_miss")] {
            let dir = tempfile::tempdir()?;
            let original = dir.path().join("timeout.txt");
            fs::write(&original, "same\nsame\n")?;
            let mut edits =
                vec![json!({"path":"timeout.txt","hunks":[{"target":target,"replacement":"new"}]})];
            if partial {
                edits.push(json!({"path":"valid.txt","create":"ok"}));
            }
            let args = json!({"edits":edits, "bestEffort":true, "dryRun":dry_run});
            let result = run_apply_edits(args.as_object().ok_or("missing args")?, dir.path()).await;
            assert!(result.is_error);
            let (code, _) = classify_error("apply_edits", &result.text, true, false, false);
            assert_eq!(code.as_deref(), Some(expected), "{}", result.text);
            assert_eq!(fs::read_to_string(original)?, "same\nsame\n");
            assert_eq!(dir.path().join("valid.txt").exists(), partial && !dry_run);
        }
    }
    Ok(())
}

#[test]
fn edit_diagnostics_do_not_trust_words_in_paths() {
    for (heading, detail, expected) in [
        (
            "Atomic edit aborted",
            "a: expectedRev mismatch.txt hunk #1: target text not found.",
            "hunk_miss",
        ),
        (
            "Edit aborted",
            "timeout.txt: expectedRev mismatch; re-read the file before retrying",
            "rev_mismatch",
        ),
        (
            "Atomic edit aborted",
            "timeout.txt: hunk #2 and hunk #4 overlap near line 7. Combine them into one hunk.",
            "hunk_miss",
        ),
        (
            "Edit aborted",
            "file: hunk #1 and hunk #2 overlap near line 1.",
            "hunk_miss",
        ),
        (
            "Validation failed",
            "outside workspace cwd.txt hunk #1: 'replaceAll' must be a boolean",
            "protocol_error",
        ),
        (
            "Validation failed",
            "symlinked.txt: must specify either non-empty 'hunks' or 'create'",
            "protocol_error",
        ),
        (
            "Validation failed",
            "a: refusing to write outside workspace cwd (x).txt: 'overwrite' must be a boolean",
            "protocol_error",
        ),
        (
            "Validation failed",
            "../x: refusing to write outside workspace cwd (/w).",
            "outside_cwd",
        ),
        (
            "Validation failed",
            "'verify.cwd' escapes workspace cwd (/w): ../d",
            "outside_cwd",
        ),
    ] {
        let diagnostic = format!("{heading} (0 files modified):\n- {detail}");
        let (code, _) = classify_error("apply_edits", &diagnostic, true, false, false);
        assert_eq!(code.as_deref(), Some(expected), "{diagnostic}");
    }
}
