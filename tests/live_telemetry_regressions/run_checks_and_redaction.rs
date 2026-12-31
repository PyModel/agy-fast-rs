#![cfg(unix)]

use std::fs;

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Value, json};

use super::{TestResult, agy, real_home};

/// Live callers asked for full mode in 19 of 25 calls, mostly to see what a passing command
/// printed. Compact mode showed only its last line and did not say that it had dropped the rest.
#[test]
fn d9_compact_mode_shows_the_data_that_a_passing_command_prints() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let run = |commands: Value| -> Result<String, Box<dyn std::error::Error>> {
        let args = json!({"cwd": home, "commands": commands}).to_string();
        let out = agy(&home)
            .env("AGY_FAST_SPILL_DIR", home.join("spills"))
            .args(["--cli", "run_checks", "--json", &args])
            .output_busy_retry()?;
        Ok(String::from_utf8(out.stdout)?)
    };

    // The output comes from a file, because the result also echoes the command.
    fs::write(
        home.join("counts"),
        "  12 src/a.rs\n  30 src/b.rs\n   7 src/c.rs\n  49 total\n",
    )?;
    let text = run(json!(["cat counts", "true"]))?;
    for line in ["12 src/a.rs", "30 src/b.rs", "7 src/c.rs", "49 total"] {
        assert!(text.contains(line), "{line} is missing: {text}");
    }

    // Long data keeps both ends, says that it is cut, and points to the whole output.
    let text = run(json!([
        "i=0; while [ $i -lt 900 ]; do echo row-$i; i=$((i+1)); done",
        "true"
    ]))?;
    assert!(
        text.contains("row-0\n") && text.contains("row-899"),
        "{text}"
    );
    assert!(!text.contains("row-450\n"), "{text}");
    assert!(text.contains("[truncated: folded"), "{text}");
    assert!(text.contains("[Full output saved:"), "{text}");
    assert!(text.len() <= 3_000, "{} bytes", text.len());

    // A report is data too, although one of its lines looks like a test summary.
    let report = "# Status\nversion: 1.2\nregion: here\n2 errors, 5 skipped\nowner: someone\n";
    fs::write(home.join("report"), report)?;
    let text = run(json!(["cat report", "true"]))?;
    assert!(text.contains(report.trim_end()), "{text}");
    fs::write(
        home.join("report"),
        format!("{report}{}", "more data here\n".repeat(300)),
    )?;
    let text = run(json!(["cat report", "true"]))?;
    assert!(
        text.contains("2 errors, 5 skipped [1 of 305 lines"),
        "{text}"
    );

    // A test log still shrinks to its summary.
    let passing = "test suite::case ... ok\n".repeat(40);
    let log = format!("running 40 tests\n{passing}\ntest result: ok. 40 passed; 0 failed\n");
    fs::write(home.join("log"), log)?;
    let text = run(json!(["cat log", "true"]))?;
    assert!(text.contains("40 passed"), "{text}");
    assert!(!text.contains("suite::case"), "{text}");

    // A few data lines next to a summary are shown too.
    for (data, summary) in [
        (
            "sha: abc123\nurl: https://example.test/deploy\n",
            "3 passed\n",
        ),
        ("host a down\nhost b down\n", "3 passed\n2 skipped\n"),
        (
            "PASS a\nPASS b\nversion: 4.5.6\ndeploy id 77\n",
            "Tests: 2 passed, 2 total\n",
        ),
    ] {
        fs::write(home.join("mixed"), format!("{data}{summary}"))?;
        let text = run(json!(["cat mixed", "true"]))?;
        for line in data.lines() {
            assert!(text.contains(line), "{line} is missing: {text}");
        }
    }

    // The status lines of common test runners do not count as data.
    for log in [
        "   Compiling demo v0.1.0\n     Running unittests src/lib.rs (target/debug/deps/demo-1)\n\nrunning 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed\n\n   Doc-tests demo\n",
        "============ test session starts ============\nplatform linux -- Python 3.12.0, pytest-8.3.0, pluggy-1.5.0\nrootdir: /w\nconfigfile: pyproject.toml\ncollected 3 items\n\ntests/test_a.py ...  [100%]\n\n============ 3 passed in 0.02s ============\n",
        "PASS src/a.test.ts\n\nTest Suites: 1 passed, 1 total\nTests:       3 passed, 3 total\nSnapshots:   0 total\nTime:        0.5 s\nRan all test suites.\n",
        "\n RUN  v2.1.0 /w\n\n Test Files  1 passed (1)\n      Tests  3 passed (3)\n   Start at  10:00:00\n   Duration  300ms (transform 20ms)\n",
        "ok  \texample.test/a\t0.012s\n?   \texample.test/cmd\t[no test files]\nok  \texample.test/b\t0.020s\n",
    ] {
        fs::write(home.join("log"), log)?;
        let text = run(json!(["cat log", "true"]))?;
        let check = text
            .lines()
            .find(|line| line.starts_with("- [PASS"))
            .ok_or("no check line")?;
        assert!(check.contains("passed") || check.contains("ok  "), "{text}");
        assert!(
            !text.contains("Snapshots:") && !text.contains("rootdir:"),
            "{text}"
        );
        assert!(
            !text.contains("Doc-tests") && !text.contains("Start at"),
            "{text}"
        );
        assert!(!text.contains("0 tests ran"), "{text}");
    }
    Ok(())
}

// The commands need a POSIX shell.
#[test]
fn answers_redact_secrets_like_the_spill_file() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let token = format!("ghp_{}", "a1".repeat(18));
    let key = format!("AKIA{}", "B".repeat(16));
    fs::write(
        home.join("env"),
        format!("token {token}\n{key}\npassword=hunter2hunter2\n"),
    )?;
    fs::write(
        home.join("coloured"),
        format!("\u{1b}[32m{token}\u{1b}[m\n\u{1b}[1m{key}\u{1b}[0m\npassword=hunter2hunter2\n"),
    )?;
    fs::write(
        home.join("conf.py"),
        format!("A = 1\nTOKEN = '{token}'\nDB_PASSWORD = 'hunter2hunter2'\n"),
    )?;
    let echo = format!("echo {token}");
    let checks = |command: &str, mode: &str| json!({"cwd": home, "commands": [command, "true"], "outputMode": mode});
    let edit = |command: &str| json!({"cwd": home, "verify": command, "edits": [{"path": "new.txt", "create": "x\n", "overwrite": true}]});
    for (tool, args, expect_pass) in [
        ("run_checks", checks("cat env", "compact"), true),
        ("run_checks", checks("cat env; false", "compact"), false),
        ("run_checks", checks("cat env", "full"), true),
        ("run_checks", checks("cat env >&2; false", "full"), false),
        ("apply_edits", edit("cat env; false"), false),
        ("run_checks", checks("cat coloured", "compact"), true),
        ("run_checks", checks("cat coloured", "full"), true),
        ("apply_edits", edit("cat coloured; false"), false),
        // The commands themselves, and the source lines around an error.
        ("run_checks", checks(&echo, "compact"), true),
        ("run_checks", checks(&echo, "full"), true),
        ("apply_edits", edit(&format!("{echo}; false")), false),
        (
            "run_checks",
            checks("echo 'conf.py:2: error: bad'; cat env; false", "compact"),
            false,
        ),
    ] {
        let out = agy(&home)
            .env("AGY_FAST_SPILL_DIR", home.join("spills"))
            .args(["--cli", tool, "--json", &args.to_string()])
            .output_busy_retry()?;
        let text = String::from_utf8(out.stdout)?;
        assert_eq!(text.contains("FAIL"), !expect_pass, "{text}");
        for secret in [token.as_str(), key.as_str(), "hunter2hunter2"] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert!(text.contains("[REDACTED]"), "{text}");
    }
    // The key begins above the source lines that the answer shows.
    let end = "-----END PRIVATE KEY-----";
    for (data, blank, last) in [
        (
            "MIIEvQx7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7D",
            0,
            end,
        ),
        // An Ed25519 body that does not look random, and a key after blank lines. Both have no END.
        (
            "MC4CAQAwBQYDK2VwBCIEIOCu9DW/iq/4BDEQfoA7/465jKitjogXSJUAgm+5nSUV",
            0,
            "",
        ),
        (
            "x7Tz0kPqW3nVb8YhR2sLdF9uJcA5gXeK1oZi6MwNtB4rSaHyQfGjUlCp7DaB3dE4",
            9,
            "",
        ),
    ] {
        let body = format!("{}{}", "\n".repeat(blank), format!("{data}\n").repeat(8));
        fs::write(
            home.join("key.py"),
            format!("K = \"\"\"\n-----BEGIN PRIVATE KEY-----\n{body}{last}\n\"\"\"\n"),
        )?;
        let at = blank + 7;
        let command = format!("echo 'key.py:{at}: error: bad'; false");
        let args = checks(&command, "compact").to_string();
        let out = agy(&home)
            .args(["--cli", "run_checks", "--json", &args])
            .output_busy_retry()?;
        let text = String::from_utf8(out.stdout)?;
        assert!(
            text.contains(&format!("@ key.py:{}-{}", at - 2, at + 2)) && !text.contains(data),
            "{text}"
        );
    }
    // Markers without a key hide nothing else.
    fs::write(
        home.join("pem.py"),
        "A = '-----BEGIN PRIVATE KEY-----'\nwidth = 64\nB = '-----END PRIVATE KEY-----'\n",
    )?;
    let args = checks("echo 'pem.py:2: error: bad'; false", "compact").to_string();
    let out = agy(&home)
        .args(["--cli", "run_checks", "--json", &args])
        .output_busy_retry()?;
    let text = String::from_utf8(out.stdout)?;
    assert!(text.contains("width = 64"), "{text}");
    Ok(())
}
