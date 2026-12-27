use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::TelemetryEvent;
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn binary(home: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("GEMINI_HOME", home.join(".gemini"))
        .env("AGY_FAST_TELEMETRY_DIR", home.join("store"))
        .env("AGY_FAST_TELEMETRY", "1")
        .env("AGY_FAST_AUTO_UPDATE", "off");
    cmd
}

fn last_event(home: &Path) -> Result<TelemetryEvent, Box<dyn std::error::Error>> {
    let log = fs::read_to_string(home.join("store/events.jsonl"))?;
    Ok(serde_json::from_str(log.lines().last().ok_or("no event")?)?)
}

fn invoke(
    home: &Path,
    tool: &str,
    args: &serde_json::Value,
) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
    let request = json!({"jsonrpc":"2.0","method":"tools/call","id":1,
        "params":{"name":tool,"arguments":args}});
    let input = home.join("request.jsonl");
    fs::write(&input, format!("{request}\n"))?;
    let output = binary(home)
        .stdin(Stdio::from(fs::File::open(input)?))
        .output_busy_retry()?;
    assert!(output.status.success());
    Ok(serde_json::from_slice(&output.stdout)?)
}

#[test]
fn missing_symbols_fail_telemetry_even_in_a_successful_mcp_reply() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    fs::write(home.join("large.rs"), "// unused data\n".repeat(2000))?;
    let reply = invoke(
        home,
        "read_slices",
        &json!({"cwd":home,
        "symbols":["large.rs::missing","large.rs::absent"]}),
    )?;
    assert_eq!(reply["result"]["isError"], false);
    assert!(reply.to_string().contains("NOT FOUND"));
    let event = last_event(home)?;
    assert!(!event.ok);
    assert_eq!(event.tokens_saved, 0);
    assert_eq!(event.round_trips_saved, 0);
    Ok(())
}

#[test]
fn read_savings_only_include_answered_requests_and_count_each_file_once() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    fs::write(home.join("large.rs"), "// unused data\n".repeat(2000))?;
    let src = format!("pub fn alpha() {{}}\n{}", "// data\n".repeat(500));
    fs::write(home.join("ok.rs"), &src)?;
    let output = binary(home)
        .args([
            "--cli",
            "slice",
            "ok.rs::alpha",
            "ok.rs::alpha",
            "large.rs::missing",
        ])
        .output_busy_retry()?;
    assert!(output.status.success());
    let event = last_event(home)?;
    assert!(event.ok);
    assert_eq!(event.raw_bytes, u64::try_from(src.len())?);
    assert_eq!(event.round_trips_saved, 1);
    Ok(())
}

#[test]
fn file_names_cannot_change_read_error_codes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    for name in ["absent.rs:1-2", "timeout.rs:1-2", "cancelled.rs:1-2"] {
        let output = binary(tmp.path())
            .args(["--cli", "slice", name])
            .output_busy_retry()?;
        assert!(!output.status.success());
        let event = last_event(tmp.path())?;
        assert_eq!(event.error_code.as_deref(), Some("tool_error"));
        assert_eq!(event.tokens_saved, 0);
    }
    Ok(())
}

#[test]
fn counts_payload_bytes_once_including_bom_and_whitespace() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let payload = "\u{feff} {\"paths\":[\"é.rs\"]} \n";
    fs::write(home.join("é.rs"), "pub fn test() {}\n")?;
    let input = home.join("paths.json");
    fs::write(&input, payload)?;
    for args in [
        &["outline", "--stdin"][..],
        &["outline", "--from-file", "paths.json"],
        &["outline", "--json", payload.trim_start_matches('\u{feff}')],
    ] {
        let output = binary(home)
            .arg("--cli")
            .args(args)
            .stdin(Stdio::from(fs::File::open(&input)?))
            .output_busy_retry()?;
        assert!(output.status.success(), "{output:?}");
        let event = last_event(home)?;
        let extra = if args.contains(&"--json") {
            0
        } else {
            payload.len()
        };
        let total = extra + args.iter().map(|arg| arg.len()).sum::<usize>();
        assert_eq!(event.input_bytes, u64::try_from(total)?);
        assert_eq!(event.tokens_in, event.input_bytes.div_ceil(4));
    }
    Ok(())
}

#[test]
fn json_string_arrays_use_the_same_counts_as_native_arrays() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    for file in ["a.rs", "b.rs"] {
        fs::write(home.join(file), "pub fn alpha() {}\n")?;
    }
    for (tool, args, size) in [
        (
            "outline",
            json!({"paths":json!(["a.rs","b.rs"]).to_string()}),
            2,
        ),
        (
            "search",
            json!({"queries":json!([{"type":"text","pattern":"alpha"},{"type":"text","pattern":"fn"}]).to_string()}),
            2,
        ),
        (
            "edit",
            json!({
                "dryRun":true,
                "edits":json!([
                    {"path":"first.txt","create":"alpha"},
                    {"path":"second.txt","create":"beta"}
                ]).to_string()
            }),
            2,
        ),
        (
            "slice",
            json!({
                "outlines":json!(["a.rs","b.rs"]).to_string(),
                "lineRanges":json!(["a.rs:1-1","b.rs:1-1"]).to_string(),
                "symbols":json!(["a.rs::alpha","b.rs::alpha"]).to_string()
            }),
            6,
        ),
    ] {
        let out = binary(home)
            .args(["--cli", tool, "--json", &args.to_string()])
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        let event = last_event(home)?;
        assert_eq!(event.batch_size, size, "{tool}");
        assert_eq!(event.round_trips_saved, size - 1);
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn check_status_and_savings_come_from_executed_commands() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let args = json!({"commands":json!([
        {"command":"echo timeout && exit 1"},{"command":"echo two"},{"command":"echo three"}
    ]).to_string(),"concurrency":1,"failFast":true});
    let out = binary(tmp.path())
        .args(["--cli", "check", "--json", &args.to_string()])
        .output_busy_retry()?;
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stdout).contains("2 skipped"));
    let event = last_event(tmp.path())?;
    assert_eq!(event.batch_size, 3);
    assert_eq!(event.round_trips_saved, 0);
    assert_eq!(event.checks_failed, 1);
    assert_eq!(event.error_code.as_deref(), Some("non_zero_exit"));
    Ok(())
}

#[test]
fn cwd_and_edit_outcomes_are_distinct_even_in_short_diagnostics() {
    use agy_fast::utils::telemetry::classify_error;
    for (tool, summary, expected) in [
        (
            "batch_search",
            "Error: cwd does not exist: timeout",
            "cwd_not_found",
        ),
        (
            "apply_edits",
            "Atomic edit aborted (0 files modified): - file hunk #3: target matched 2 times (lines: 228, 282).",
            "hunk_ambiguous",
        ),
        (
            "apply_edits",
            "Atomic edit aborted (0 files modified):\n- file hunk #1: target has overlapping matches (line: 1).",
            "hunk_ambiguous",
        ),
        (
            "apply_edits",
            "Atomic edit aborted (0 files modified): - target matched 2 times hunk #3: target text not found.",
            "hunk_miss",
        ),
    ] {
        assert_eq!(
            classify_error(tool, summary, true, false, false)
                .0
                .as_deref(),
            Some(expected)
        );
    }
}

#[test]
fn invalid_search_queries_do_not_count_as_answers() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut queries = vec![json!({"type":"text","pattern":"timeout","path":42})];
    for valid in [false, true] {
        if valid {
            queries.push(json!({"type":"text","pattern":"abc"}));
        }
        let args = json!({"queries":queries});
        let out = binary(tmp.path())
            .args(["--cli", "search", "--json", &args.to_string()])
            .output_busy_retry()?;
        assert_eq!(out.status.success(), valid, "{out:?}");
        let event = last_event(tmp.path())?;
        assert_eq!(event.round_trips_saved, 0);
        assert_eq!(
            event.error_code.as_deref(),
            (!valid).then_some("protocol_error")
        );
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn verify_errors_use_the_command_result_and_rollback_state() -> TestResult {
    for (rollback, code) in [(false, "non_zero_exit"), (true, "rollback_triggered")] {
        let tmp = tempfile::tempdir()?;
        let args = json!({
            "edits":[{"path":"timeout.txt","create":"abc"}],
            "verify":"exit 1", "rollbackOnVerifyFail":rollback
        });
        let out = binary(tmp.path())
            .args(["--cli", "edit", "--json", &args.to_string()])
            .output_busy_retry()?;
        assert!(!out.status.success(), "{out:?}");
        let event = last_event(tmp.path())?;
        assert_eq!(event.error_code.as_deref(), Some(code), "{out:?}");
        assert_eq!(event.rollback_triggered, rollback);
        assert_eq!(tmp.path().join("timeout.txt").exists(), !rollback);
    }
    Ok(())
}

#[test]
fn only_answered_searches_save_round_trips() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    fs::write(home.join("valid.txt"), "one\n")?;
    let missing = json!({"type":"text","pattern":"abc","path":"absent"});
    let valid = json!({"type":"text","pattern":"no-match","path":"valid.txt"});
    let rejected = json!({"type":"text","pattern":"abc","path":42});
    for (queries, answers) in [
        (json!([missing, missing]), 0),
        (json!([missing, rejected]), 0),
        (json!([missing, valid]), 1),
        (json!([missing, valid, rejected, valid]), 2),
    ] {
        let reply = invoke(home, "batch_search", &json!({"cwd":home,"queries":queries}))?;
        assert_eq!(reply["result"]["isError"], false);
        assert!(reply.to_string().contains("Path does not exist"));
        let mcp = last_event(home)?;
        let args = json!({"queries":queries});
        let out = binary(home)
            .args(["--cli", "search", "--json", &args.to_string()])
            .output_busy_retry()?;
        assert_eq!(out.status.success(), answers > 0, "{queries}");
        for event in [mcp, last_event(home)?] {
            assert_eq!(event.ok, answers > 0, "{queries}");
            assert_eq!(
                event.error_code.as_deref(),
                (answers == 0).then_some("tool_error")
            );
            assert_eq!(event.round_trips_saved, u32::saturating_sub(answers, 1));
            if answers == 0 {
                assert_eq!(event.tokens_saved, 0);
            }
        }
    }
    Ok(())
}

#[test]
fn directory_failures_are_not_command_timeouts() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    fs::write(home.join("timeout.txt"), "file")?;
    for (cwd, code) in [
        ("timeout", "cwd_not_found"),
        ("timeout.txt", "cwd_not_directory"),
    ] {
        for (name, args) in [
            (
                "run_checks",
                json!({"cwd":home.join(cwd),"commands":[{"command":"unused"}]}),
            ),
            (
                "batch_search",
                json!({"cwd":home.join(cwd),"queries":[{"type":"text","pattern":"abc"}]}),
            ),
            (
                "apply_edits",
                json!({"cwd":home,"edits":[{"path":"untouched","create":"ok"}],"verify":{"command":"unused","cwd":cwd}}),
            ),
            (
                "run_checks",
                json!({"cwd":home,"commands":[{"command":"unused","cwd":cwd}]}),
            ),
            (
                "apply_edits",
                json!({"cwd":home.join(cwd),"edits":[{"path":"untouched","create":"ok"}]}),
            ),
        ] {
            let reply = invoke(home, name, &args)?;
            assert_eq!(reply["result"]["isError"], true);
            let event = last_event(home)?;
            assert_eq!(event.error_code.as_deref(), Some(code), "{reply}");
            assert!(!home.join("untouched").exists());
            assert_eq!(event.round_trips_saved, 0);
        }
    }
    Ok(())
}
