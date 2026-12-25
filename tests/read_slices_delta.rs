use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;

use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::read_slices::run_read_slices;
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn isolated_cli_cmd(home: &Path, cache_root: &Path, cwd: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"));
    cmd.current_dir(cwd)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_CACHE_DIR", cache_root)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "0");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_INVOKED_AS",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

fn call_read_slices(
    cwd: &Path,
    payload: Value,
) -> Result<(String, bool), Box<dyn std::error::Error>> {
    let args: Map<String, Value> = match payload {
        Value::Object(map) => map,
        _ => return Err("expected object".into()),
    };
    let res = run_read_slices(&args, cwd);
    Ok((res.text, res.is_error))
}

#[test]
fn delta_returns_compact_unchanged_stub_and_preserves_rev() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut body = String::new();
    for i in 1..=60 {
        writeln!(
            body,
            "pub fn compute_metric_{i}(input: i64) -> i64 {{ input.wrapping_mul({i}).wrapping_add(17) }}"
        )?;
    }
    fs::write(tmp.path().join("metrics.rs"), body)?;

    let (first, err1) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["metrics.rs:1-60"],
            "delta": true
        }),
    )?;
    assert!(!err1, "{first}");
    assert!(first.contains("[rev:"), "{first}");
    assert!(first.contains("1: pub fn compute_metric_1"), "{first}");

    let (second, err2) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["metrics.rs:1-60"],
            "delta": true
        }),
    )?;
    assert!(!err2, "{second}");
    assert!(second.contains("[rev:"), "{second}");
    assert!(
        second.contains("unchanged (L1-L60 already read in session)"),
        "{second}"
    );
    assert!(
        !second.contains("compute_metric_1"),
        "expected unchanged stub without full body:\n{second}"
    );
    assert!(
        second.len() * 100 < first.len() * 15,
        "expected >85% reduction: first={}B second={}B",
        first.len(),
        second.len()
    );
    Ok(())
}

#[test]
fn delta_emits_only_uncovered_portion_on_partial_overlap() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut body = String::new();
    for i in 1..=30 {
        writeln!(body, "let line_{i} = {i};")?;
    }
    fs::write(tmp.path().join("partial.rs"), body)?;

    let (first, err1) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["partial.rs:1-15"],
            "delta": true
        }),
    )?;
    assert!(!err1, "{first}");
    assert!(first.contains("15: let line_15 = 15;"), "{first}");

    let (second, err2) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["partial.rs:1-25"],
            "delta": true
        }),
    )?;
    assert!(!err2, "{second}");
    assert!(
        second.contains("unchanged (L1-L15 already read in session)"),
        "{second}"
    );
    assert!(second.contains("16: let line_16 = 16;"), "{second}");
    assert!(second.contains("25: let line_25 = 25;"), "{second}");
    assert!(!second.contains("let line_1 = 1;"), "{second}");
    Ok(())
}

#[tokio::test]
async fn delta_tracks_symbols_and_invalidates_on_external_and_apply_edits_writes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let file = tmp.path().join("service.rs");
    fs::write(
        &file,
        "pub fn alpha(x: i32) -> i32 {\n    let doubled = x * 2;\n    doubled + 1\n}\n\npub fn beta(y: i32) -> i32 {\n    y - 1\n}\n",
    )?;

    let (sym1, err1) = call_read_slices(
        tmp.path(),
        json!({
            "symbols": ["service.rs::alpha"],
            "delta": true
        }),
    )?;
    assert!(!err1, "{sym1}");
    assert!(sym1.contains("doubled + 1"), "{sym1}");

    let (sym2, err2) = call_read_slices(
        tmp.path(),
        json!({
            "symbols": ["service.rs::alpha"],
            "delta": true
        }),
    )?;
    assert!(!err2, "{sym2}");
    assert!(
        sym2.contains("unchanged (L1-L4 already read in session)"),
        "{sym2}"
    );
    assert!(sym2.contains("[rev:"), "{sym2}");
    assert!(!sym2.contains("doubled + 1"), "{sym2}");

    // Modify via apply_edits -> must invalidate delta and return fresh body.
    let edit_args = json!({
        "edits": [{
            "path": "service.rs",
            "hunks": [{
                "target": "doubled + 1",
                "replacement": "doubled + 42"
            }]
        }]
    });
    let Value::Object(edit_map) = edit_args else {
        return Err("expected object".into());
    };
    let edit_res = run_apply_edits(&edit_map, tmp.path()).await;
    assert!(!edit_res.is_error, "{}", edit_res.text);

    let (sym3, err3) = call_read_slices(
        tmp.path(),
        json!({
            "symbols": ["service.rs::alpha"],
            "delta": true
        }),
    )?;
    assert!(!err3, "{sym3}");
    assert!(sym3.contains("doubled + 42"), "{sym3}");
    assert!(!sym3.contains("already read in session"), "{sym3}");

    // External modification -> content_rev changes -> must return full updated body.
    fs::write(
        &file,
        "pub fn alpha(x: i32) -> i32 {\n    let doubled = x * 3;\n    doubled + 99\n}\n",
    )?;
    let (sym4, err4) = call_read_slices(
        tmp.path(),
        json!({
            "symbols": ["service.rs::alpha"],
            "delta": true
        }),
    )?;
    assert!(!err4, "{sym4}");
    assert!(sym4.contains("doubled + 99"), "{sym4}");
    assert!(!sym4.contains("already read in session"), "{sym4}");
    Ok(())
}

#[test]
fn truncated_and_duplicate_header_sections_never_record_dropped_lines() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut big = String::new();
    for i in 1..=120 {
        writeln!(
            big,
            "let payload_entry_{i:03} = \"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\";"
        )?;
    }
    fs::write(tmp.path().join("big.rs"), big)?;

    // Two slices targeting the exact same file (producing identical `## Slice:` headers):
    // entry 0 is truncated by tight maxChars while entry 1 fits. Entry 0 must NOT be marked seen.
    let (clipped, err1) = call_read_slices(
        tmp.path(),
        json!({
            "slices": [
                { "path": "big.rs", "ranges": [[1, 100]] },
                { "path": "big.rs", "ranges": [[118, 120]] }
            ],
            "delta": true,
            "maxChars": 1000
        }),
    )?;
    assert!(!err1, "{clipped}");
    assert!(
        !clipped.contains("payload_entry_095"),
        "expected tight maxChars to truncate first slice:\n{clipped}"
    );
    assert!(clipped.contains("payload_entry_120"), "{clipped}");

    // Lines 90-100 were dropped from section 0 and must NOT report unchanged.
    let (tail0, err2) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["big.rs:90-100"],
            "delta": true
        }),
    )?;
    assert!(!err2, "{tail0}");
    assert!(tail0.contains("payload_entry_095"), "{tail0}");
    assert!(!tail0.contains("already read in session"), "{tail0}");

    // Lines 118-120 were actually emitted in section 1 and MUST report unchanged.
    let (tail1, err3) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["big.rs:118-120"],
            "delta": true
        }),
    )?;
    assert!(!err3, "{tail1}");
    assert!(
        tail1.contains("unchanged (L118-L120 already read in session)"),
        "{tail1}"
    );
    Ok(())
}

#[test]
fn delta_handles_crlf_and_rejects_invalid_option_types() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(
        tmp.path().join("win.rs"),
        "pub fn crlf_one() -> u32 {\r\n    100\r\n}\r\n",
    )?;

    let (first, err1) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["win.rs:1-3"],
            "delta": true
        }),
    )?;
    assert!(!err1, "{first}");
    let (second, err2) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["win.rs:1-3"],
            "delta": true
        }),
    )?;
    assert!(!err2, "{second}");
    assert!(
        second.contains("unchanged (L1-L3 already read in session)"),
        "{second}"
    );

    let (bad_delta, is_err_delta) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["win.rs:1-3"],
            "delta": "yes"
        }),
    )?;
    assert!(is_err_delta, "{bad_delta}");
    assert!(bad_delta.contains("delta must be a boolean"), "{bad_delta}");

    let (bad_session, is_err_session) = call_read_slices(
        tmp.path(),
        json!({
            "lineRanges": ["win.rs:1-3"],
            "delta": true,
            "session": "../escape"
        }),
    )?;
    assert!(is_err_session, "{bad_session}");
    assert!(bad_session.contains("session"), "{bad_session}");
    Ok(())
}

#[test]
fn cli_slice_supports_delta_across_processes_and_skips_disk_when_delta_false() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let cache_root = tmp.path().join("cache-root");
    let home_root = tmp.path().join("home-root");
    fs::create_dir_all(&home_root)?;
    let mut body = String::new();
    for i in 1..=35 {
        writeln!(body, "pub fn cli_item_{i}() -> usize {{ {i} }}")?;
    }
    fs::write(tmp.path().join("cli_mod.rs"), body)?;

    let cwd_str = tmp.path().to_string_lossy().into_owned();

    // Without --delta, passing --session must NOT create a session file on disk.
    let no_delta_out = isolated_cli_cmd(&home_root, &cache_root, tmp.path())
        .args([
            "--cli",
            "slice",
            "--cwd",
            &cwd_str,
            "--session",
            "should-not-write",
            "cli_mod.rs:1-10",
        ])
        .output_busy_retry()?;
    assert!(
        no_delta_out.status.success(),
        "{}",
        String::from_utf8_lossy(&no_delta_out.stderr)
    );
    assert!(
        !cache_root
            .join("read-sessions/should-not-write.json")
            .exists(),
        "delta=false must not create a disk session file"
    );

    let out1 = isolated_cli_cmd(&home_root, &cache_root, tmp.path())
        .args([
            "--cli",
            "slice",
            "--cwd",
            &cwd_str,
            "--delta",
            "--session",
            "cli-delta-test",
            "cli_mod.rs:1-35",
        ])
        .output_busy_retry()?;
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let stderr1 = String::from_utf8_lossy(&out1.stderr);
    assert!(
        out1.status.success(),
        "stderr: {stderr1}\nstdout: {stdout1}"
    );
    assert!(stdout1.contains("cli_item_1"), "{stdout1}");
    assert!(stdout1.contains("[rev:"), "{stdout1}");

    let out2 = isolated_cli_cmd(&home_root, &cache_root, tmp.path())
        .args([
            "--cli",
            "slice",
            "--cwd",
            &cwd_str,
            "--delta",
            "--session",
            "cli-delta-test",
            "cli_mod.rs:1-35",
        ])
        .output_busy_retry()?;
    let stdout2 = String::from_utf8_lossy(&out2.stdout);
    let stderr2 = String::from_utf8_lossy(&out2.stderr);
    assert!(
        out2.status.success(),
        "stderr: {stderr2}\nstdout: {stdout2}"
    );
    assert!(
        stdout2.contains("unchanged (L1-L35 already read in session)"),
        "{stdout2}"
    );
    assert!(stdout2.contains("[rev:"), "{stdout2}");
    assert!(!stdout2.contains("cli_item_1"), "{stdout2}");

    // Confirm --cli search rejects --delta cleanly.
    let bad_search = isolated_cli_cmd(&home_root, &cache_root, tmp.path())
        .args([
            "--cli",
            "search",
            "--cwd",
            &cwd_str,
            "--delta",
            "--text",
            "cli_item_1",
        ])
        .output_busy_retry()?;
    assert!(!bad_search.status.success());

    // Confirm no repository dotfile was created in tmp.path()
    assert!(!tmp.path().join(".ripseek").exists());
    assert!(!tmp.path().join(".agy-fast").exists());
    Ok(())
}

#[tokio::test]
async fn mcp_delta_never_hides_wire_truncated_ranges_or_shares_cli_history() -> TestResult {
    use agy_fast::protocol::mcp::McpFraming;
    use agy_fast::runtime::{AgyFastServerOptions, create_agy_fast_server};
    let tmp = tempfile::tempdir()?;
    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some([("AGY_FAST_TELEMETRY".to_owned(), "0".to_owned())].into()),
        ..AgyFastServerOptions::default()
    })?;
    let call = |id: usize, args: Value| {
        server.handle_message(
        json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":"read_slices","arguments":args}}),
        McpFraming::Ndjson,
    )
    };
    for lines in [90, 120] {
        let file = format!("slashes{lines}.txt");
        fs::write(
            tmp.path().join(&file),
            format!("{}\n", "\\".repeat(96)).repeat(lines),
        )?;
        let first = call(
            1,
            json!({"cwd":tmp.path(),"lineRanges":[format!("{file}:1-{lines}")],"delta":true}),
        )
        .await
        .ok_or("no response")?;
        let text = first["result"]["content"][0]["text"]
            .as_str()
            .ok_or("no text")?;
        assert!(text.contains("truncated for wire budget"), "{text}");
        assert!(!text.contains("85: "));
        let args = json!({"cwd":tmp.path(),"lineRanges":[format!("{file}:85-85")],"delta":true});
        let retry = call(2, args.clone()).await.ok_or("no retry")?;
        assert!(
            retry["result"]["content"][0]["text"]
                .as_str()
                .is_some_and(|s| s.contains("85: ")),
            "{retry}"
        );
        let repeated = call(3, args).await.ok_or("no repeat")?;
        assert!(repeated.to_string().contains("already read in session"));
    }
    let rejected = call(
        4,
        json!({"cwd":tmp.path(),"lineRanges":["slashes90.txt:1-2"],"session":"named"}),
    )
    .await
    .ok_or("no response")?;
    assert_eq!(rejected["result"]["isError"], true);
    Ok(())
}

#[test]
fn ordinary_reads_do_not_seed_delta_history() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join("ordinary.txt"), "visible body\n")?;
    call_read_slices(tmp.path(), json!({"lineRanges":["ordinary.txt:1-1"]}))?;
    let (text, _) = call_read_slices(
        tmp.path(),
        json!({"lineRanges":["ordinary.txt:1-1"],"delta":true}),
    )?;
    assert!(text.contains("visible body"), "{text}");
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_stdout_does_not_commit_named_delta() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&home)?;
    fs::write(tmp.path().join("output.txt"), "deliver me\n")?;
    let args = [
        "--cli",
        "slice",
        "--delta",
        "--session",
        "write-test",
        "output.txt:1-1",
    ];
    let (reader, writer) = std::os::unix::net::UnixStream::pair()?;
    drop(reader);
    let invalid = isolated_cli_cmd(&home, &cache, tmp.path())
        .args(args)
        .stdout(fs::File::open(tmp.path().join("output.txt"))?)
        .status()?;
    assert!(!invalid.success());
    let failed = isolated_cli_cmd(&home, &cache, tmp.path())
        .args(args)
        .stdout(std::os::fd::OwnedFd::from(writer))
        .status()?;
    let retry = isolated_cli_cmd(&home, &cache, tmp.path())
        .args(args)
        .output()?;
    assert!(String::from_utf8_lossy(&retry.stdout).contains("deliver me"));
    assert!(!failed.success());
    Ok(())
}

#[test]
fn delta_spill_explains_how_to_recover_unchanged_ranges() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let cache = tmp.path().join("cache");
    let spill = tmp.path().join("spill");
    fs::create_dir_all(&home)?;
    fs::write(
        tmp.path().join("large.txt"),
        format!("{}\n", "x".repeat(100)).repeat(150),
    )?;
    for range in ["large.txt:1-2", "large.txt:1-150"] {
        let result = isolated_cli_cmd(&home, &cache, tmp.path())
            .env("AGY_FAST_SPILL", "1")
            .env("AGY_FAST_SPILL_DIR", &spill)
            .args(["--cli", "slice", "--session", "spill", "--delta", range])
            .output()?;
        let text = String::from_utf8(result.stdout)?;
        assert!(result.status.success(), "{text}");
        if range.ends_with("150") {
            assert!(
                text.contains("delta=false"),
                "{}",
                text.lines().last().unwrap_or_default()
            );
            assert!(text.len() <= 9601);
            let file = fs::read_dir(&spill)?.next().ok_or("missing spill")??;
            let saved = fs::read_to_string(file.path())?;
            assert!(saved.contains("already read in session"));
            assert!(saved.contains("delta disabled"));
        }
    }
    Ok(())
}

#[test]
fn delta_read_waits_for_visible_frame_to_finish_flushing() -> TestResult {
    use agy_fast::protocol::mcp::McpFraming;
    use agy_fast::runtime::{AgyFastServerOptions, create_agy_fast_server};
    use std::pin::Pin;
    use std::task::{Context, Poll};
    use tokio::io::AsyncWrite;
    use tokio::sync::oneshot;

    struct ControlledOutput {
        written: Option<oneshot::Sender<Vec<u8>>>,
        flush: oneshot::Receiver<bool>,
    }
    impl AsyncWrite for ControlledOutput {
        fn poll_write(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<std::io::Result<usize>> {
            if let Some(written) = self.written.take() {
                let _ = written.send(buf.to_vec());
            }
            Poll::Ready(Ok(buf.len()))
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            match std::task::ready!(Pin::new(&mut self.flush).poll(cx)) {
                Ok(true) => Poll::Ready(Ok(())),
                _ => Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into())),
            }
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()?;
    runtime.block_on(async {
        let tmp = tempfile::tempdir()?;
        fs::write(tmp.path().join("frame.txt"), "first line\nsecond line\n")?;
        let request = |id: usize| json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": {
                "name": "read_slices",
                "arguments": {"cwd": tmp.path(), "lineRanges": ["frame.txt:1-2"], "delta": true}
            }
        });
        for success in [false, true] {
            let server = create_agy_fast_server(AgyFastServerOptions {
                env: Some([("AGY_FAST_TELEMETRY".to_owned(), "0".to_owned())].into()),
                ..AgyFastServerOptions::default()
            })?;
            let (written, frame) = oneshot::channel();
            let (finish, flush) = oneshot::channel();
            let output = ControlledOutput { written: Some(written), flush };
            let listener = server.clone();
            let input = format!("{}\n", request(1));
            let task = tokio::spawn(async move { listener.listen(input.as_bytes(), output).await });
            let first: Value = serde_json::from_slice(&frame.await?)?;
            assert!(first["result"]["content"][0]["text"].as_str().is_some_and(|s| s.contains("first line")), "{first}");

            let second = server.handle_message(request(2), McpFraming::Ndjson);
            tokio::pin!(second);
            tokio::select! {
                biased;
                response = &mut second => return Err(format!("read completed before flush: {response:?}").into()),
                () = std::future::ready(()) => {}
            }
            // Drain any work the second handler submitted to the single blocking worker.
            tokio::task::spawn_blocking(|| ()).await?;
            finish.send(success).map_err(|_| "listener ended before flush")?;
            task.await?;
            let response = second.await.ok_or("missing second response")?;
            let text = response["result"]["content"][0]["text"].as_str().ok_or("missing slice")?;
            assert_eq!(text.contains("already read in session"), success, "{text}");
            assert_eq!(text.contains("first line"), !success, "{text}");
        }
        Ok(())
    })
}
