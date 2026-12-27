use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{ACTIVE_SEGMENT_NAME, TelemetryEvent};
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
    let log = fs::read_to_string(home.join("store").join(ACTIVE_SEGMENT_NAME))?;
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

#[test]
fn incomplete_empty_searches_earn_no_credit_on_either_surface() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let corpus = home.join("corpus");
    fs::create_dir(&corpus)?;
    fs::write(corpus.join("image.bin"), [0, 1, 2, 3, 0, 0])?;
    fs::write(corpus.join("wide.txt"), [0xff, 0xfe, b'a', 0])?;
    fs::write(corpus.join("plain.txt"), "found\n")?;
    fs::write(corpus.join("empty.txt"), "")?;
    fs::write(corpus.join("linked.ts"), "")?;
    fs::write(corpus.join("linked.test.ts"), "")?;
    fs::create_dir(home.join("clean"))?;
    fs::write(home.join("clean/solo.ts"), "")?;
    let related = json!({"type":"related","pattern":"corpus/plain.txt","path":"corpus"});
    let with_test = json!({"type":"related","pattern":"corpus/linked.ts","path":"corpus"});
    let isolated = json!({"type":"related","pattern":"clean/solo.ts","path":"clean"});
    let ranked_binary = json!({"type":"bm25","pattern":"absent","path":"corpus/image.bin"});
    let ranked_empty = json!({"type":"bm25","pattern":"absent","path":"corpus/empty.txt"});
    let ranked_dir = json!({"type":"bm25","pattern":"absent","path":"corpus"});
    let binary_target = json!({"type":"text","pattern":"x","path":"corpus/image.bin"});
    let incomplete = json!({"type":"symbol","pattern":"absent","path":"corpus"});
    let hit = json!({"type":"regex","pattern":"found","path":"corpus"});
    let miss = json!({"type":"text","pattern":"absent","path":"corpus/plain.txt"});
    for (queries, answers) in [
        (json!([related, related]), 0),
        (json!([related, binary_target]), 0),
        (json!([related, with_test, isolated]), 2),
        (json!([ranked_binary, ranked_binary]), 0),
        (json!([ranked_binary, ranked_empty, ranked_dir]), 2),
        (json!([binary_target, binary_target]), 0),
        (json!([incomplete, incomplete]), 0),
        (json!([incomplete, hit]), 1),
        (json!([binary_target, incomplete, hit, miss]), 2),
    ] {
        let args = json!({"cwd":home,"queries":queries});
        let reply = invoke(home, "batch_search", &args)?;
        assert_eq!(reply["result"]["isError"], false);
        let mcp = last_event(home)?;
        let out = binary(home)
            .args(["--cli", "search", "--json", &args.to_string()])
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        for event in [mcp, last_event(home)?] {
            assert_eq!(event.ok, answers > 0, "{queries}");
            assert_eq!(event.round_trips_saved, u32::saturating_sub(answers, 1));
            if answers == 0 {
                assert_eq!(event.error_code.as_deref(), Some("tool_error"));
                assert_eq!(event.tokens_saved, 0);
            }
        }
        assert!(reply.to_string().contains("not searched"), "{reply}");
    }
    Ok(())
}

#[test]
fn edit_planner_outcomes_survive_short_summaries_and_reload() -> TestResult {
    use agy_fast::utils::telemetry::{TelemetryPaths, read_events};
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let store = home.join("store");
    let paths = TelemetryPaths {
        cache_dir: home.to_path_buf(),
        telemetry_dir: store.clone(),
        strict_dirs: vec![store],
    };
    fs::write(home.join("timeout.txt"), "abca")?;
    let miss = json!({"path":"timeout.txt","hunks":[{"target":"gone","replacement":"d"}]});
    let ambiguous = json!({"path":"second.txt","hunks":[{"target":"a","replacement":"d"}]});
    fs::write(home.join("second.txt"), "abca")?;
    for (edits, expected) in [
        (json!([{"path":"timeout.txt","create":"new"}]), "tool_error"),
        (
            json!([{"path":"outside workspace cwd.txt","hunks":[{"target":"x","replacement":"d","replaceAll":3}]}]),
            "protocol_error",
        ),
        (
            json!([{"path":"timeout.txt","hunks":[{"target":"ab","replacement":"d"},{"target":"bc","replacement":"e"}]}]),
            "hunk_miss",
        ),
        (
            json!([{"path":"timeout.txt","hunks":[{"target":"","replacement":"d"}]}]),
            "protocol_error",
        ),
        (
            json!([{"path":"timeout.txt","hunks":[{"target":"a","replacement":"d","startLine":0}]}]),
            "protocol_error",
        ),
        (json!([miss, ambiguous]), "hunk_ambiguous"),
        (json!([ambiguous, miss]), "hunk_ambiguous"),
        (
            json!([miss, {"path":"second.txt","expectedRev":"000000000000","hunks":[{"target":"a","replacement":"d"}]}]),
            "rev_mismatch",
        ),
    ] {
        let reply = invoke(home, "apply_edits", &json!({"cwd":home,"edits":edits}))?;
        assert_eq!(reply["result"]["isError"], true);
        let event = last_event(home)?;
        assert_eq!(event.error_code.as_deref(), Some(expected), "{edits}");
        let read = read_events(&paths);
        assert_eq!(read.events.last(), Some(&event));
        for name in ["timeout.txt", "second.txt"] {
            assert_eq!(fs::read_to_string(home.join(name))?, "abca");
        }
    }
    Ok(())
}

#[test]
fn empty_and_over_limit_requests_are_protocol_errors() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let target = home.join("untouched");
    for (tool, mut args) in [
        ("read_slices", json!({})),
        ("quick_outline", json!({"paths":[]})),
        ("read_slices", json!({"outlines":vec!["file";41]})),
        ("quick_outline", json!({"paths":vec!["file";41]})),
        (
            "batch_search",
            json!({"queries":vec![json!({"type":"text","pattern":"x"});21]}),
        ),
        ("run_checks", json!({"commands":vec!["echo unused";13]})),
        (
            "apply_edits",
            json!({"edits":vec![json!({"path":"untouched","create":"unused"});51]}),
        ),
    ] {
        args["cwd"] = json!(home);
        let reply = invoke(home, tool, &args)?;
        assert_eq!(reply["result"]["isError"], true, "{tool}");
        let event = last_event(home)?;
        assert_eq!(
            event.error_code.as_deref(),
            Some("protocol_error"),
            "{tool}"
        );
        assert_eq!((event.tokens_saved, event.round_trips_saved), (0, 0));
        assert!(!target.exists());
    }
    Ok(())
}

#[test]
fn invalid_shell_commands_stop_the_entire_request_before_side_effects() -> TestResult {
    for invalid in [json!("echo private\0"), json!({"command":"echo private\0"})] {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        for (tool, args) in [
            (
                "apply_edits",
                json!({"cwd":home, "edits":[{"path":"marker","create":"abc"}],"verify":invalid}),
            ),
            (
                "run_checks",
                json!({"cwd":home,"concurrency":1, "commands":["echo ran > marker",invalid]}),
            ),
        ] {
            let reply = invoke(home, tool, &args)?;
            assert!(
                !home.join("marker").exists(),
                "{tool} changed the workspace"
            );
            assert_eq!(reply["result"]["isError"], true);
            let text = reply["result"]["content"][0]["text"]
                .as_str()
                .ok_or("missing error")?;
            assert!(text.contains("NUL") && !text.contains("private"), "{text}");
            let event = last_event(home)?;
            assert_eq!(event.error_code.as_deref(), Some("protocol_error"));
            assert_eq!(event.round_trips_saved, 0);
            assert_eq!(event.checks_failed, 0);
        }
    }
    Ok(())
}

#[cfg(unix)]
#[test]
fn unavailable_check_directories_do_not_earn_execution_credit() -> TestResult {
    for cli in [true, false] {
        let tmp = tempfile::tempdir()?;
        let home = tmp.path();
        fs::create_dir(home.join("staging"))?;
        let lost = json!({"command":"echo unavailable", "cwd":"staging"});
        let args =
            json!({"cwd":home, "commands":["mv staging moved", lost, lost], "concurrency":1});
        let text = if cli {
            let out = binary(home)
                .args(["--cli", "check", "--json", &args.to_string()])
                .output_busy_retry()?;
            assert!(!out.status.success());
            String::from_utf8(out.stdout)?
        } else {
            invoke(home, "run_checks", &args)?.to_string()
        };
        assert!(home.join("moved").is_dir(), "{text}");
        assert!(text.contains("spawn error"), "{text}");
        let event = last_event(home)?;
        assert_eq!(event.checks_failed, 2);
        assert_eq!(event.round_trips_saved, 0);
        if cli {
            assert_eq!(event.error_code.as_deref(), Some("tool_error"));
        }
    }
    Ok(())
}

#[cfg(windows)]
#[test]
fn failed_batch_script_creation_has_no_process_status_or_savings() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path();
    let blocked = home.join("not-a-directory");
    fs::write(&blocked, "file")?;
    let cmd = "echo one\necho two";
    let args = json!({"commands":[cmd,cmd]});
    let output = binary(home)
        .env("TMP", &blocked)
        .env("TEMP", &blocked)
        .args(["--cli", "check", "--json", &args.to_string()])
        .output_busy_retry()?;
    let text = String::from_utf8(output.stdout)?;
    assert!(!output.status.success());
    assert!(
        text.contains("Failed to write temporary Windows cmd script"),
        "{text}"
    );
    let event = last_event(home)?;
    assert_eq!(event.error_code.as_deref(), Some("tool_error"));
    assert_eq!(event.checks_failed, 2);
    assert_eq!(event.round_trips_saved, 0);
    assert_eq!(event.tokens_saved, 0);
    Ok(())
}
