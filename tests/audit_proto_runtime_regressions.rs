//! Regression tests for proto-runtime audit fixes (F7, F8, F9, F19, F22, F23, F26).

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agy_fast::protocol::mcp::{McpServerOptions, McpStdioServer};
use agy_fast::utils::fs_utils::{DecodeTextBufferOptions, TextFileEncoding, decode_text_buffer};
use agy_fast::utils::spill::{
    SpillToolName, prune_expired_spill_files, purge_spill_files, write_spill_file,
};
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn real_home(tmp: &tempfile::TempDir) -> std::io::Result<PathBuf> {
    if cfg!(windows) {
        Ok(tmp.path().to_path_buf())
    } else {
        fs::canonicalize(tmp.path())
    }
}

fn agy(home: &Path) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.current_dir(home)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("PATH", if cfg!(windows) { "" } else { "/usr/bin:/bin" })
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_TELEMETRY", "0");
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_CACHE_DIR",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_ROUTING_REMINDERS",
        "AGY_FAST_INVOKED_AS",
        "ANTIGRAVITY_LS_VERSION",
    ] {
        cmd.env_remove(key);
    }
    cmd
}

#[tokio::test]
async fn f7_and_f22_mcp_framing_handles_valid_and_invalid_utf8_and_mixed_header_separators()
-> TestResult {
    let server = McpStdioServer::new(McpServerOptions {
        name: "audit-framing".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });

    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": {"name": "audit", "version": "1"}
        }
    })
    .to_string();
    let list = json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}).to_string();
    let invalid_ndjson = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"\xff\"}\n";

    let mut wire = Vec::new();
    // Use LF-LF header separator (`\n\n`) and CRLF-LF (`\r\n\n`) to exercise memchr2 separator finder.
    wire.extend_from_slice(format!("Content-Length: {}\n\n{init}", init.len()).as_bytes());
    wire.extend_from_slice(format!("Content-Length: {}\r\n\n{list}", list.len()).as_bytes());
    wire.extend_from_slice(invalid_ndjson);

    let (out_tx, mut out_rx) = tokio::io::duplex(64 * 1024);
    let listen = tokio::spawn(async move {
        server.listen(std::io::Cursor::new(wire), out_tx).await;
    });
    let mut output = Vec::new();
    out_rx.read_to_end(&mut output).await?;
    listen.await?;

    let text = String::from_utf8(output)?;
    // The output mixes both framings, so read each JSON value and skip the headers between them.
    let mut responses: Vec<Value> = Vec::new();
    let mut rest = text.as_str();
    while let Some(start) = rest.find('{') {
        rest = &rest[start..];
        let mut values = serde_json::Deserializer::from_str(rest).into_iter::<Value>();
        responses.push(values.next().ok_or("no JSON value")??);
        let end = values.byte_offset();
        rest = &rest[end..];
    }
    let by_id = |id: u64| {
        let mut found = responses.iter().filter(|r| r["id"] == json!(id));
        match (found.next(), found.next()) {
            (Some(only), None) => Ok(only),
            _ => Err(format!("expected one response with id {id}: {text}")),
        }
    };
    assert!(by_id(1)?["result"].is_object(), "{text}");
    assert!(by_id(2)?["result"]["tools"].is_array(), "{text}");
    // The invalid byte is replaced, so the request keeps its id and only its method is unknown.
    assert_eq!(by_id(3)?["error"]["code"], json!(-32601), "{text}");
    Ok(())
}

#[test]
fn f8_and_f23_spill_fast_path_preserves_clean_payload_scrubs_secrets_and_sweeps() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let spill_dir = tmp.path().join("spills");
    let mut env = HashMap::new();
    env.insert(
        "AGY_FAST_SPILL_DIR".to_owned(),
        spill_dir.to_string_lossy().into_owned(),
    );
    env.insert("AGY_FAST_SPILL".to_owned(), "1".to_owned());

    // Clean large payload (~128 KiB) should round-trip identically via the fast Cow::Borrowed path.
    let clean = "clean output line with no secret markers whatsoever\n".repeat(2500);
    let clean_res = write_spill_file(SpillToolName::BatchSearch, &clean, Some(&env), None)
        .ok_or("expected clean spill write to succeed")?;
    assert_eq!(fs::read_to_string(&clean_res.file_path)?, clean);
    assert!(!clean_res.capped);

    // Dirty payload containing every major secret class must have all of them redacted.
    let token = format!("ghp_{}", "a1B2".repeat(6));
    let dirty = format!(
        "token={token}\nAuthorization: Bearer supersecretbearer12345\npostgres://u:secretpw@db.local/app\nAPI_KEY=mysecretapikey99\nGITHUB_TOKEN=ghsecretvalue999\n"
    );
    let dirty_res = write_spill_file(SpillToolName::RunChecks, &dirty, Some(&env), None)
        .ok_or("expected dirty spill write to succeed")?;
    let on_disk = fs::read_to_string(&dirty_res.file_path)?;
    assert!(!on_disk.contains(&token), "token leaked: {on_disk}");
    assert!(
        !on_disk.contains("supersecretbearer12345"),
        "bearer leaked: {on_disk}"
    );
    assert!(!on_disk.contains("secretpw"), "url pw leaked: {on_disk}");
    assert!(
        !on_disk.contains("mysecretapikey99"),
        "kv secret leaked: {on_disk}"
    );
    assert!(
        !on_disk.contains("ghsecretvalue999"),
        "env secret leaked: {on_disk}"
    );

    // Verify existing-dir path (deduplicated helper) sweeps cleanly.
    assert_eq!(prune_expired_spill_files(Some(&env), Some(0), 1), 0);
    assert_eq!(purge_spill_files(Some(&env)), 2);
    Ok(())
}

#[test]
fn f9_session_start_handles_chunked_stdin_with_braces_in_strings_without_waiting_for_eof()
-> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("ws");
    fs::create_dir_all(&ws)?;
    fs::write(
        ws.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
    )?;

    let mut child = agy(&home)
        .arg("session-start")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let payload = json!({
        "cwd": ws.to_string_lossy(),
        "prompt": "review `fn f() { let x = \"}\"; }` and `{ \"nested\": true }`",
        "nested": {"a": {"b": [1, 2, {"c": "}"}]}}
    })
    .to_string();

    // Write payload in small chunks containing internal `}` bytes and keep stdin open until the
    // child exits (proving completion on balanced `{...}` without waiting for EOF or timing out).
    let mut stdin = child.stdin.take().ok_or("missing stdin")?;
    for chunk in payload.as_bytes().chunks(17) {
        stdin.write_all(chunk)?;
        stdin.flush()?;
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let exited_before_eof = loop {
        if child.try_wait()?.is_some() {
            break true;
        }
        if std::time::Instant::now() >= deadline {
            let _ = child.kill();
            break false;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    drop(stdin);

    let out = child.wait_with_output()?;
    assert!(
        exited_before_eof,
        "session-start did not exit while stdin remained open"
    );
    assert!(
        out.status.success(),
        "session-start failed: {:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    let parsed: Value = serde_json::from_slice(&out.stdout)?;
    let msg = parsed
        .pointer("/injectSteps/0/systemMessage/systemMessage")
        .and_then(Value::as_str)
        .unwrap_or("");
    assert!(
        msg.contains("[agy-fast startup snapshot]"),
        "expected startup snapshot (proving payload parsed before stdin timeout), got: {parsed}"
    );
    Ok(())
}

#[test]
fn f19_routing_hook_saves_streak_anchor_both_when_state_dir_missing_and_present() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = real_home(&tmp)?;
    let ws = home.join("repo");
    fs::create_dir_all(&ws)?;

    let transcript = home.join("transcript.jsonl");
    let conv = "conv-f19-anchor";
    let planner_line = |tools: &[&str]| -> String {
        let calls: Vec<Value> = tools
            .iter()
            .map(|name| json!({"name": name, "args": {"Path": "src/lib.rs"}}))
            .collect();
        json!({"type": "PLANNER_RESPONSE", "tool_calls": calls}).to_string()
    };
    let mut content = format!(
        "{}\n{}\n{}\n",
        planner_line(&["read_file"]),
        planner_line(&["read_file"]),
        planner_line(&["read_file"]),
    );
    fs::write(&transcript, &content)?;

    let pre_payload = json!({
        "hookEventName": "PreInvocation",
        "conversationId": conv,
        "workspacePath": ws.to_string_lossy(),
        "transcriptPath": transcript.to_string_lossy(),
    });

    // Run 1: state dir does NOT exist yet (`state_dir(false)` is `None`). Anchor must still save.
    let routing_dir = home
        .join(".gemini")
        .join("cache")
        .join("agy-fast")
        .join("routing");
    assert!(!routing_dir.exists());

    let run = |payload: &Value| -> Result<Value, Box<dyn std::error::Error>> {
        let mut child = agy(&home)
            .arg("routing-hook")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(payload.to_string().as_bytes())?;
        }
        let out = child.wait_with_output()?;
        assert!(
            out.status.success(),
            "routing-hook failed: {:?}",
            out.status
        );
        Ok(serde_json::from_slice(&out.stdout)?)
    };

    let first = run(&pre_payload)?;
    assert_ne!(
        first,
        json!({}),
        "expected read_file streak reminder on fresh dir"
    );
    let anchor_path = routing_dir.join(format!("{conv}.streak"));
    assert!(
        anchor_path.exists(),
        "streak reminder fired on fresh dir without persisting anchor at {}",
        anchor_path.display()
    );
    // Run 2: same transcript, now state dir exists — must NOT fire again because anchor persisted.
    let second = run(&pre_payload)?;
    assert_eq!(
        second,
        json!({}),
        "duplicate streak reminder fired despite saved anchor"
    );

    // Run 3: append 6 more read_file calls (doubled threshold = 6) with pre-existing state dir;
    // must fire and update the persisted anchor reusing the resolved dir.
    let anchor_before = fs::read(&anchor_path)?;
    for _ in 0..6 {
        content.push_str(&planner_line(&["read_file"]));
        content.push('\n');
    }
    fs::write(&transcript, &content)?;
    let third = run(&pre_payload)?;
    assert_ne!(
        third,
        json!({}),
        "expected second read_file streak reminder after 6 more reads"
    );
    let anchor_after = fs::read(&anchor_path)?;
    assert_ne!(
        anchor_before, anchor_after,
        "anchor must advance when reusing pre-existing state_dir"
    );
    assert_eq!(run(&pre_payload)?, json!({}));

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        // An existing user-owned routing dir with mode 0500 must still be repaired to 0700 before
        // recording a reminder and anchor for a new conversation.
        let state_dir_path = anchor_path
            .parent()
            .ok_or("anchor_path missing parent state_dir")?;
        fs::set_permissions(state_dir_path, fs::Permissions::from_mode(0o500))?;
        let ro_payload = json!({
            "hookEventName": "PreInvocation",
            "conversationId": "conv-f19-0500-repair",
            "workspacePath": ws.to_string_lossy(),
            "transcriptPath": transcript.to_string_lossy(),
        });
        let repaired = run(&ro_payload)?;
        assert_ne!(
            repaired,
            json!({}),
            "expected routing reminder after repairing 0500 state dir"
        );
        let mode = fs::metadata(state_dir_path)?.permissions().mode() & 0o777;
        assert_eq!(mode, 0o700, "expected routing state dir repaired to 0700");
        assert!(
            state_dir_path.join("conv-f19-0500-repair.streak").exists(),
            "the anchor must be saved in the repaired dir"
        );
        assert_eq!(
            run(&ro_payload)?,
            json!({}),
            "a saved anchor must stop a second reminder"
        );
    }

    Ok(())
}

#[test]
fn f23_decode_text_buffer_handles_utf8_bom_utf16_and_binary() -> TestResult {
    let opts = DecodeTextBufferOptions {
        decode_utf16: true,
        allow_legacy_encoding: false,
        file_path: Some("sample.txt"),
    };
    let plain = decode_text_buffer(b"hello\n", &opts)?;
    assert_eq!(plain.content, "hello\n");
    assert_eq!(plain.encoding, TextFileEncoding::Utf8);
    assert!(!plain.has_bom);

    let with_bom = decode_text_buffer(b"\xef\xbb\xbfhello\n", &opts)?;
    assert_eq!(with_bom.content, "hello\n");
    assert!(with_bom.has_bom);

    let utf16_le = [0xff, 0xfe, b'o', 0, b'k', 0];
    let decoded16 = decode_text_buffer(&utf16_le, &opts)?;
    assert_eq!(decoded16.content, "ok");
    assert_eq!(decoded16.encoding, TextFileEncoding::Utf16Le);

    assert!(decode_text_buffer(b"abc\0def", &opts).is_err());
    Ok(())
}
