//! Defensive-design and property-based regression suite covering S1–S22.
//! All tests run strictly offline inside temporary directories.

use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use agy_fast::outliners::extract_symbols;
use agy_fast::phase2::benchmark::{AnalyzeOptions, analyze_paths};
use agy_fast::protocol::mcp::{
    McpServerOptions, McpStdioServer, McpToolDefinition, McpToolDefinitionProvider, McpToolResult,
};
use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
#[cfg(unix)]
use agy_fast::tools::apply_edits::run_apply_edits;
use agy_fast::tools::batch_search::run_batch_search;
use agy_fast::tools::run_checks::run_checks;
use agy_fast::utils::error_hydrate::hydrate_error_context;
use agy_fast::utils::exec_utils::{ExecOptions, run_shell_command_async};
use agy_fast::utils::fs_utils::{glob_to_regex, normalize_lexical, relative_path, resolve_path};
use agy_fast::utils::session_workspace::is_same_or_subdir;
#[cfg(unix)]
use agy_fast::utils::snapshot::build_workspace_snapshot;
use agy_fast::utils::spill::is_spill_enabled;
use agy_fast::utils::swarm_rules::{SwarmRulesSyncOptions, sync_workspace_swarm_rules};
use proptest::prelude::*;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn obj(v: Value) -> Result<Map<String, Value>, Box<dyn std::error::Error>> {
    match v {
        Value::Object(m) => Ok(m),
        _ => Err("expected JSON object".into()),
    }
}

#[test]
fn s1_normalize_lexical_and_relative_path_edge_cases() {
    assert_eq!(
        normalize_lexical(Path::new("../../a/secret")),
        Path::new("../../a/secret")
    );
    assert_eq!(
        normalize_lexical(Path::new("../../../x/y/../z")),
        Path::new("../../../x/z")
    );
    assert_eq!(normalize_lexical(Path::new("/../etc")), Path::new("/etc"));
    assert_eq!(normalize_lexical(Path::new("/a/../../b")), Path::new("/b"));
    assert_eq!(normalize_lexical(Path::new("a/..")), Path::new("."));
    assert_eq!(normalize_lexical(Path::new(".")), Path::new("."));
    assert_eq!(normalize_lexical(Path::new("")), Path::new("."));
    assert_eq!(normalize_lexical(Path::new("/.")), Path::new("/"));
    assert!(!is_same_or_subdir(
        Path::new("../../a/secret"),
        Path::new("a")
    ));
    #[cfg(windows)]
    assert_eq!(resolve_path("C:\\..\\etc", None), Path::new("C:\\etc"));
    #[cfg(not(windows))]
    assert_eq!(resolve_path("/../etc", None), Path::new("/etc"));
    assert_eq!(
        relative_path(Path::new("."), Path::new("foo")),
        Path::new("foo")
    );
    assert_eq!(
        relative_path(Path::new("."), Path::new("a/b")),
        Path::new("a/b")
    );
    assert_eq!(
        relative_path(Path::new("foo"), Path::new(".")),
        Path::new("..")
    );
}

proptest! {
    #[test]
    fn s1_normalize_lexical_is_idempotent_and_no_curdir(
        parts in prop::collection::vec(prop_oneof!["..", ".", "a", "b", "c"], 0..16),
        abs in any::<bool>(),
    ) {
        let joined = if abs {
            format!("/{}", parts.join("/"))
        } else {
            parts.join("/")
        };
        let norm = normalize_lexical(Path::new(&joined));
        prop_assert_eq!(&normalize_lexical(&norm), &norm);
        let norm_str = norm.to_string_lossy();
        if norm_str != "." {
            prop_assert!(!norm_str.split('/').any(|s| s == "."));
        }
        if abs {
            prop_assert!(!norm_str.contains(".."));
        } else {
            // Once a normal segment appears, no `..` may follow it.
            let mut saw_normal = false;
            for seg in norm_str.split('/') {
                if seg == ".." {
                    prop_assert!(!saw_normal, "found '..' after normal segment in {norm_str}");
                } else if !seg.is_empty() && seg != "." {
                    saw_normal = true;
                }
            }
        }
    }

    #[test]
    fn s23_glob_to_regex_never_panics_on_arbitrary_input(input in ".*") {
        let _ = glob_to_regex(&input);
    }

    #[test]
    fn s23_outliners_never_panic_on_arbitrary_utf8(input in ".*") {
        let _ = extract_symbols("fuzz.rs", &input);
        let _ = extract_symbols("fuzz.ts", &input);
        let _ = extract_symbols("fuzz.py", &input);
        let _ = extract_symbols("fuzz.json", &input);
    }
}

#[tokio::test]
async fn s2_swarm_rules_untrusted_gitdir_does_not_write_outside() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let work = tmp.path().join("work");
    let plugin = tmp.path().join("plugin");
    let external = tmp.path().join("external");
    fs::create_dir_all(&home)?;
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&plugin)?;
    fs::create_dir_all(&external)?;
    fs::write(
        work.join(".git"),
        format!("gitdir: {}\n", external.display()),
    )?;

    let mut env = HashMap::new();
    env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    let _res = sync_workspace_swarm_rules(&SwarmRulesSyncOptions {
        workspace_dir: work.clone(),
        plugin_dir: plugin,
        env: Some(env),
        force_enable: true,
    })
    .await;

    assert!(
        !external.join("info").join("exclude").exists(),
        "untrusted .git gitdir must not create external info/exclude"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn s4_snapshot_rejects_symlinked_manifest_exfiltration() -> TestResult {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir()?;
    let work = tmp.path().join("work");
    let outside = tmp.path().join("outside");
    fs::create_dir_all(&work)?;
    fs::create_dir_all(&outside)?;
    let secret = outside.join("secret.txt");
    fs::write(&secret, "SUPER_SECRET_TOKEN_XYZ:\n\techo leaked\n")?;
    symlink(&secret, work.join("Makefile"))?;

    let snap = build_workspace_snapshot(&work, 8800).await?;
    assert!(
        !snap.contains("SUPER_SECRET_TOKEN_XYZ"),
        "snapshot must not leak symlinked Makefile contents: {snap}"
    );
    Ok(())
}

#[test]
fn s5_updater_redirect_url_validation_blocks_downgrade_and_untrusted_hosts() {
    use agy_fast::phase2::updater::validate_redirect_url;
    let allowed = &["github.com", "objects.githubusercontent.com"];
    assert!(
        validate_redirect_url(
            "https://github.com/PyModel/agy-fast-rs/releases/download/v0.1.0/SHA256SUMS.txt",
            allowed
        )
        .is_ok()
    );
    assert!(
        validate_redirect_url("http://github.com/PyModel/agy-fast-rs", allowed).is_err(),
        "http downgrade must be rejected"
    );
    assert!(
        validate_redirect_url("https://evil.example/SHA256SUMS.txt", allowed).is_err(),
        "untrusted host must be rejected"
    );
    assert!(
        validate_redirect_url("https://127.0.0.1/SHA256SUMS.txt", allowed).is_err(),
        "loopback IP must be rejected"
    );
    assert!(
        validate_redirect_url("https://github.com:8443/path", allowed).is_err(),
        "non-443 port must be rejected"
    );
    assert!(
        validate_redirect_url("https://user@github.com/path", allowed).is_err(),
        "embedded credentials must be rejected"
    );
}

#[cfg(unix)]
#[test]
fn s6_and_s8_agy_fast_symlink_dispatch_and_pure_rust_config_doctor() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let plugin = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-fast");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::create_dir_all(plugin.join("rules"))?;
    let bin_dest = plugin.join("bin").join("agy-fast-mcp");
    fs::copy(BIN, &bin_dest)?;
    fs::set_permissions(&bin_dest, fs::Permissions::from_mode(0o755))?;
    let agy_link = plugin.join("bin").join("agy-fast");
    symlink("agy-fast-mcp", &agy_link)?;

    fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        plugin.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"${PLUGIN_ROOT}/bin/agy-fast-mcp","args":[]}}}"#,
    )?;
    fs::write(
        plugin.join("hooks.json"),
        r#"{"agy-fast-snapshot":{"SessionStart":[{"type":"command","command":"true","timeout":5}]}}"#,
    )?;
    fs::write(plugin.join("rules/AGENTS.md"), "# rules\n")?;

    // Symlink `agy-fast` must dispatch benchmark / session-start instead of failing as unknown.
    let bench = Command::new(&agy_link)
        .args(["benchmark", "--help"])
        .env("HOME", &home)
        .output()?;
    assert!(
        bench.status.success(),
        "agy-fast benchmark --help failed: {}",
        String::from_utf8_lossy(&bench.stderr)
    );

    // `config --reset` must NOT overwrite native command to `node` with empty args.
    let _cfg = Command::new(&agy_link)
        .args(["config", "--reset"])
        .env("HOME", &home)
        .output()?;
    let mcp_after = fs::read_to_string(plugin.join("mcp_config.json"))?;
    let parsed: Value = serde_json::from_str(&mcp_after)?;
    let cmd = parsed["mcpServers"]["fast"]["command"]
        .as_str()
        .unwrap_or("");
    let args = parsed["mcpServers"]["fast"]["args"]
        .as_array()
        .map_or(0, Vec::len);
    assert!(
        !(cmd == "node" && args == 0),
        "config --reset bricked native mcp_config.json: {mcp_after}"
    );

    // `doctor --json` with NO `dist/` dir must inspect the pure-Rust binary without erroring on missing dist/.
    let doc = Command::new(&agy_link)
        .args(["doctor", "--json"])
        .env("HOME", &home)
        .output()?;
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    assert!(doc_json.is_object(), "doctor --json must emit JSON object");
    Ok(())
}

#[cfg(unix)]
#[test]
fn s8_doctor_handles_large_mcp_pipe_output_without_deadlock() -> TestResult {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let plugin = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-fast");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::create_dir_all(plugin.join("rules"))?;
    let bin_dest = plugin.join("bin").join("agy-fast-mcp");
    fs::copy(BIN, &bin_dest)?;
    fs::set_permissions(&bin_dest, fs::Permissions::from_mode(0o755))?;

    let mock = plugin.join("bin").join("mock-mcp.sh");
    fs::write(
        &mock,
        concat!(
            "#!/bin/sh\n",
            "python3 -c 'import json,sys\n",
            "pad = \"x\" * 80000\n",
            "for line in sys.stdin:\n",
            "  line = line.strip()\n",
            "  if not line: continue\n",
            "  msg = json.loads(line)\n",
            "  m = msg.get(\"method\")\n",
            "  if m == \"initialize\":\n",
            "    print(json.dumps({\"jsonrpc\":\"2.0\",\"id\":msg[\"id\"],\"result\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"tools\":{}},\"serverInfo\":{\"name\":\"mock\",\"version\":\"0.1.0\"}}}), flush=True)\n",
            "  elif m == \"tools/list\":\n",
            "    print(json.dumps({\"jsonrpc\":\"2.0\",\"id\":msg[\"id\"],\"result\":{\"tools\":[{\"name\":\"t\",\"description\":pad,\"inputSchema\":{\"type\":\"object\"}}]}}), flush=True)\n",
            "'\n",
        ),
    )?;
    fs::set_permissions(&mock, fs::Permissions::from_mode(0o755))?;

    fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    fs::write(
        plugin.join("mcp_config.json"),
        json!({"mcpServers": {"fast": {"command": mock.to_string_lossy(), "args": []}}})
            .to_string(),
    )?;
    fs::write(
        plugin.join("hooks.json"),
        r#"{"agy-fast-snapshot":{"SessionStart":[]}}"#,
    )?;
    fs::write(plugin.join("rules/AGENTS.md"), "# rules\n")?;

    let started = Instant::now();
    let doc = Command::new(&bin_dest)
        .args(["doctor", "--json"])
        .env("HOME", &home)
        .output()?;
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "doctor deadlocked on >64 KiB MCP output: {:?}",
        started.elapsed()
    );
    let doc_json: Value = serde_json::from_slice(&doc.stdout)?;
    assert!(doc_json.is_object(), "doctor --json must emit JSON object");
    Ok(())
}

#[tokio::test]
#[expect(
    clippy::panic,
    reason = "intentional panic to verify MCP panic isolation"
)]
async fn s9_mcp_single_and_batch_panics_return_internal_error() -> TestResult {
    let server = McpStdioServer::new(McpServerOptions {
        name: "panic-test".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "boom".to_owned(),
            description: "Panics".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(|_args| {
            Box::pin(async move {
                let _ = McpToolResult {
                    text: String::new(),
                    is_error: false,
                };
                panic!("intentional tool panic for regression test");
            })
        }),
    );

    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":10,\"method\":\"tools/call\",\"params\":{\"name\":\"boom\",\"arguments\":{}}}\n",
        "[{\"jsonrpc\":\"2.0\",\"id\":11,\"method\":\"tools/call\",\"params\":{\"name\":\"boom\",\"arguments\":{}}}]\n",
    );
    let mut out = Vec::new();
    tokio::time::timeout(
        Duration::from_secs(5),
        server.listen(input.as_bytes(), &mut out),
    )
    .await?;
    let text = String::from_utf8(out)?;
    assert!(
        text.contains("\"id\":10") && text.contains("-32603"),
        "single panic must return -32603: {text}"
    );
    assert!(
        text.contains("\"id\":11") && text.contains("-32603"),
        "batch panic must return -32603: {text}"
    );
    Ok(())
}

#[tokio::test]
async fn s10_and_s11_mcp_content_length_smuggling_and_batch_cap() -> TestResult {
    let called = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&called);
    let server = McpStdioServer::new(McpServerOptions {
        name: "frame-test".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    server.register_tool(
        McpToolDefinitionProvider::Static(McpToolDefinition {
            name: "ping".to_owned(),
            description: "Ping".to_owned(),
            input_schema: Map::new(),
            annotations: None,
            meta: None,
        }),
        Arc::new(move |_| {
            flag.store(true, Ordering::SeqCst);
            Box::pin(async move {
                Ok(McpToolResult {
                    text: "pong".to_owned(),
                    is_error: false,
                })
            })
        }),
    );

    // Malformed first Content-Length followed by valid second must fail closed, never execute body.
    let smuggle = "Content-Length: bad\r\nContent-Length: 73\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\",\"params\":{\"name\":\"ping\"}}\n";
    let mut out = Vec::new();
    server.listen(smuggle.as_bytes(), &mut out).await;
    let text = String::from_utf8(out)?;
    assert!(
        text.contains("-32600"),
        "expected -32600 on malformed Content-Length: {text}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "smuggled tool call must NOT execute"
    );

    // Duplicate Content-Length must fail closed.
    let dup = "Content-Length: 10\r\nContent-Length: 73\r\n\r\n{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"ping\"}}\n";
    let mut out2 = Vec::new();
    server.listen(dup.as_bytes(), &mut out2).await;
    let text2 = String::from_utf8(out2)?;
    assert!(
        text2.contains("-32600"),
        "expected -32600 on duplicate Content-Length: {text2}"
    );
    assert!(
        !called.load(Ordering::SeqCst),
        "duplicate CL body must NOT execute"
    );

    // Batch > 64 must be rejected with -32600.
    let big_batch: Vec<Value> = (0..65)
        .map(|i| json!({"jsonrpc": "2.0", "id": i, "method": "tools/list"}))
        .collect();
    let batch_line = format!("{}\n", Value::Array(big_batch));
    let mut out3 = Vec::new();
    server.listen(batch_line.as_bytes(), &mut out3).await;
    let text3 = String::from_utf8(out3)?;
    assert!(
        text3.contains("-32600"),
        "oversized batch must return -32600: {text3}"
    );

    // BrokenPipe on stdout stops listen cleanly without hanging.
    let (mut reader_tx, reader_rx) = tokio::io::duplex(4096);
    let (writer_tx, writer_rx) = tokio::io::duplex(64);
    drop(writer_rx);
    let listen_server = McpStdioServer::new(McpServerOptions {
        name: "pipe-test".to_owned(),
        version: "0.1.0".to_owned(),
        ..McpServerOptions::default()
    });
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        let _ = reader_tx
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n")
            .await;
        tokio::time::sleep(Duration::from_secs(10)).await;
    });
    let started = Instant::now();
    tokio::time::timeout(
        Duration::from_secs(5),
        listen_server.listen(reader_rx, writer_tx),
    )
    .await?;
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "listen did not exit promptly on BrokenPipe: {:?}",
        started.elapsed()
    );
    Ok(())
}

#[tokio::test]
async fn s13_batch_search_and_run_checks_respect_default_cwd_for_relative_cwd() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let sub = tmp.path().join("sub");
    fs::create_dir_all(&sub)?;
    fs::write(sub.join("needle.txt"), "UNIQUE_REL_CWD_TOKEN\n")?;

    let search = run_batch_search(
        &obj(json!({
            "cwd": "sub",
            "queries": [{ "type": "text", "pattern": "UNIQUE_REL_CWD_TOKEN" }]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        search.text.contains("needle.txt"),
        "batch_search relative cwd must resolve against default_cwd: {}",
        search.text
    );

    let pwd_cmd = if cfg!(windows) { "cd" } else { "pwd" };
    let checks = run_checks(
        &obj(json!({
            "cwd": "sub",
            "commands": [{ "name": "pwd", "command": pwd_cmd }]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        !checks.is_error,
        "run_checks relative cwd failed: {}",
        checks.text
    );

    // Verify server creation with process_cwd resolves relative cwd without double-joining,
    // and ignores non-workspace roots like file:///.
    let cwd_base = tmp.path().to_path_buf();
    let server = create_agy_fast_server(AgyFastServerOptions {
        process_cwd: Some(Arc::new({
            let p = cwd_base.clone();
            move || p.clone()
        })),
        ..AgyFastServerOptions::default()
    })
    .map_err(|e| format!("create_agy_fast_server failed: {e}"))?;
    let mut out = Vec::new();
    let reqs = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\",\"params\":{\"name\":\"read_slices\",\"arguments\":{\"cwd\":\"sub\",\"lineRanges\":[\"needle.txt:1-1\"]}}}\n",
    );
    server.listen(reqs.as_bytes(), &mut out).await;
    let text = String::from_utf8(out)?;
    assert!(text.contains("batch_search") && text.contains("apply_edits"));
    assert!(
        text.contains("UNIQUE_REL_CWD_TOKEN"),
        "read_slices via server with relative cwd must not double-join: {text}"
    );

    // Trigger lazy roots/list returning system root when process_cwd is a non-workspace root.
    let (mut client_w, server_r) = tokio::io::duplex(4096);
    let (server_w, mut client_r) = tokio::io::duplex(4096);
    #[cfg(windows)]
    let (sys_root_path, sys_root_uri, hosts_range) = (
        "C:\\",
        "file:///C:/",
        "Windows/System32/drivers/etc/hosts:1-1",
    );
    #[cfg(not(windows))]
    let (sys_root_path, sys_root_uri, hosts_range) = ("/", "file:///", "etc/hosts:1-1");
    let root_server = create_agy_fast_server(AgyFastServerOptions {
        process_cwd: Some(Arc::new(move || std::path::PathBuf::from(sys_root_path))),
        ..AgyFastServerOptions::default()
    })
    .map_err(|e| format!("create_agy_fast_server failed: {e}"))?;
    let srv_task = tokio::spawn(async move {
        root_server.listen(server_r, server_w).await;
    });
    tokio::time::timeout(Duration::from_secs(5), async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let _ = client_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2024-11-05\",\"capabilities\":{\"roots\":{}},\"clientInfo\":{\"name\":\"t\",\"version\":\"1\"}}}\n")
            .await;
        let _ = client_w
            .write_all(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n")
            .await;
        // Send tools/call without cwd to trigger lazy roots/list probe.
        let call_req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": { "name": "read_slices", "arguments": { "lineRanges": [hosts_range] } }
        });
        let _ = client_w
            .write_all(format!("{call_req}\n").as_bytes())
            .await;
        let mut lines = BufReader::new(&mut client_r).lines();
        let mut saw_id3 = false;
        while let Ok(Some(line)) = lines.next_line().await {
            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                if val.get("method").and_then(Value::as_str) == Some("roots/list")
                    && let Some(id) = val.get("id")
                {
                    let reply = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "roots": [{ "uri": sys_root_uri }] }
                    });
                    let _ = client_w.write_all(format!("{reply}\n").as_bytes()).await;
                    continue;
                }
                if val.get("id") == Some(&json!(3)) {
                    assert!(
                        line.contains("\"isError\":true") || line.contains("cwd"),
                        "file:/// root must not be accepted as default_cwd: {line}"
                    );
                    saw_id3 = true;
                    break;
                }
            }
        }
        assert!(saw_id3, "expected response for id:3");
        drop(client_w);
    })
    .await?;
    let _ = srv_task.await;
    Ok(())
}

#[tokio::test]
async fn s15_grandchild_inherited_pipe_timeout_and_cancel_aborted() -> TestResult {
    let tmp = tempfile::tempdir()?;
    #[cfg(unix)]
    {
        let started = Instant::now();
        let res = run_shell_command_async(
            "sleep 30 & echo QUICK_OK",
            &ExecOptions {
                cwd: Some(tmp.path().to_path_buf()),
                timeout_ms: Some(1_000),
                ..ExecOptions::default()
            },
        )
        .await;
        assert!(
            started.elapsed() < Duration::from_secs(6),
            "grandchild-inherited pipe hung for {:?}",
            started.elapsed()
        );
        assert!(
            res.stdout.contains("QUICK_OK"),
            "got stdout: {}",
            res.stdout
        );
    }

    // Pre-cancelled ExecOptions must report aborted == true.
    let cancel = Arc::new(AtomicBool::new(true));
    let aborted = run_shell_command_async(
        "echo SHOULD_NOT_RUN",
        &ExecOptions {
            cwd: Some(tmp.path().to_path_buf()),
            timeout_ms: Some(2_000),
            cancel: Some(cancel),
            ..ExecOptions::default()
        },
    )
    .await;
    assert!(
        aborted.aborted,
        "cancelled ExecOptions must set aborted=true"
    );

    // failFast with concurrency=2 must cancel slow sibling promptly.
    let slow_sibling_cmd = if cfg!(windows) {
        "ping -n 30 127.0.0.1 >nul"
    } else {
        "sleep 30"
    };
    let ff_started = Instant::now();
    let ff = run_checks(
        &obj(json!({
            "concurrency": 2,
            "failFast": true,
            "commands": [
                { "name": "fast_fail", "command": "exit 1" },
                { "name": "slow_sibling", "command": slow_sibling_cmd }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        ff_started.elapsed() < Duration::from_secs(6),
        "failFast did not cancel sibling promptly: {:?}",
        ff_started.elapsed()
    );
    assert!(
        ff.text.contains("aborted") || ff.text.contains("skipped") || ff.text.contains("failFast"),
        "expected sibling cancellation/skip marker: {}",
        ff.text
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn s16_apply_edits_rollback_readonly_and_reject_oversized_overwrite() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let ro = tmp.path().join("readonly.txt");
    let second = tmp.path().join("second.txt");
    fs::write(&ro, "before\n")?;
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o444))?;
    fs::write(&second, "other\n")?;

    let res = run_apply_edits(
        &obj(json!({
            "edits": [
                { "path": "readonly.txt", "hunks": [{ "target": "before", "replacement": "after" }] },
                { "path": "second.txt", "hunks": [{ "target": "MISSING", "replacement": "x" }] }
            ]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(res.is_error, "expected atomic failure: {}", res.text);
    assert_eq!(
        fs::read_to_string(&ro)?,
        "before\n",
        "0o444 rollback must restore bytes"
    );
    let mode = fs::metadata(&ro)?.permissions().mode() & 0o777;
    assert_eq!(mode, 0o444, "0o444 rollback must preserve mode");

    // >10 MiB file overwrite must be rejected.
    let big = tmp.path().join("big.bin");
    {
        let f = fs::File::create(&big)?;
        f.set_len(11 * 1024 * 1024)?;
    }
    let big_res = run_apply_edits(
        &obj(json!({
            "edits": [{ "path": "big.bin", "create": "small\n", "overwrite": true }]
        }))?,
        tmp.path(),
    )
    .await;
    assert!(
        big_res.is_error,
        "oversized overwrite must be rejected: {}",
        big_res.text
    );
    Ok(())
}

#[test]
fn s17_spill_honors_home_opt_out_when_gemini_home_is_set() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let custom_gemini = tmp.path().join("custom_gemini");
    let cfg_dir = home.join(".gemini").join("cache").join("agy-fast");
    fs::create_dir_all(&cfg_dir)?;
    fs::create_dir_all(&custom_gemini)?;
    fs::write(cfg_dir.join("config.json"), r#"{"spill": false}"#)?;

    let mut env = HashMap::new();
    env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    env.insert(
        "GEMINI_HOME".to_owned(),
        custom_gemini.to_string_lossy().into_owned(),
    );
    assert!(
        !is_spill_enabled(Some(&env)),
        "global ~/.gemini spill:false opt-out must be honored even when GEMINI_HOME is set"
    );
    Ok(())
}

#[test]
fn s18_error_hydrate_blocks_dotfile_keys_and_caps_probes() -> TestResult {
    let tmp = tempfile::tempdir()?;
    fs::write(tmp.path().join(".pem"), "PRIVATE_KEY_LEAK_LINE\n")?;
    fs::write(tmp.path().join(".key"), "SECRET_KEY_LEAK_LINE\n")?;
    let log = "Error at .pem:1:1\nError at .key:1:1\n";
    let hydrated = hydrate_error_context(log, tmp.path(), 4000, None, None, None);
    let text = hydrated.unwrap_or_default();
    assert!(
        !text.contains("PRIVATE_KEY_LEAK_LINE"),
        "leaked .pem: {text}"
    );
    assert!(
        !text.contains("SECRET_KEY_LEAK_LINE"),
        "leaked .key: {text}"
    );

    // MAX_PROBES = 30: 35 distinct out-of-range files must exhaust budget before target.rs.
    let mut probe_log = String::new();
    for i in 0..35 {
        use std::fmt::Write as _;
        let fname = format!("f{i:02}.rs");
        fs::write(tmp.path().join(&fname), "fn ok() {}\n")?;
        let _ = writeln!(probe_log, "Error at {fname}:999999:1");
    }
    fs::write(
        tmp.path().join("target.rs"),
        "SHOULD_NOT_BE_HYDRATED_MARKER\n",
    )?;
    probe_log.push_str("Error at target.rs:1:1\n");
    let capped_hydrate = hydrate_error_context(&probe_log, tmp.path(), 8000, None, None, None);
    assert!(
        capped_hydrate
            .as_deref()
            .is_none_or(|s| !s.contains("SHOULD_NOT_BE_HYDRATED_MARKER")),
        "MAX_PROBES must stop probing after 30 out-of-range lines"
    );

    // Ensure glob_to_regex handles normal patterns.
    assert!(glob_to_regex("src/*.rs").is_ok());
    Ok(())
}

#[test]
fn s20_session_start_emits_pending_update_notice() -> TestResult {
    use agy_fast::phase2::updater::{EnvMap, UpdateStatePatch, write_update_state};
    use std::collections::BTreeMap;
    use std::io::Write;

    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let plugin = home
        .join(".gemini")
        .join("config")
        .join("plugins")
        .join("agy-fast");
    let work = tmp.path().join("work");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::create_dir_all(&work)?;
    fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let plugin_bin = plugin.join("bin").join(bin_name);
    fs::copy(BIN, &plugin_bin)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&plugin_bin, fs::Permissions::from_mode(0o755))?;
    }
    fs::write(work.join("Cargo.toml"), "[package]\nname = \"demo\"\n")?;

    let mut env: EnvMap = BTreeMap::new();
    env.insert("HOME".to_owned(), home.to_string_lossy().into_owned());
    env.insert(
        "USERPROFILE".to_owned(),
        home.to_string_lossy().into_owned(),
    );
    write_update_state(
        UpdateStatePatch {
            available_version: Some(Some("9.9.9".to_owned())),
            last_check_attempt_at: Some(Some("2099-01-01T00:00:00Z".to_owned())),
            ..UpdateStatePatch::default()
        },
        &env,
        Some(&plugin),
    )?;

    let mut child = Command::new(&plugin_bin)
        .args(["session-start"])
        .current_dir(&work)
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .env("PLUGIN_ROOT", &plugin)
        .env("AGY_FAST_AUTO_UPDATE", "notify")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let payload = json!({ "cwd": work.to_string_lossy() }).to_string();
        stdin.write_all(payload.as_bytes())?;
    }
    let out = child.wait_with_output()?;
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    let parsed: Value = serde_json::from_str(&stdout)?;
    assert!(parsed.is_object(), "expected JSON object, got: {stdout}");
    assert!(
        stdout.contains("9.9.9"),
        "expected pending update notice for 9.9.9 in session-start output: {stdout}"
    );
    Ok(())
}

#[test]
fn s21_benchmark_handles_oversized_line_and_huge_floats() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let conv = tmp.path().join("conv-huge");
    fs::create_dir_all(&conv)?;
    let huge_pad = "x".repeat(5 * 1024 * 1024);
    let content = format!(
        "{{\"step_index\":0,\"type\":\"USER_INPUT\",\"content\":\"{huge_pad}\"}}\n\
         {{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-19T10:00:01.000Z\",\"input_tokens\":1e308,\"output_tokens\":20}}\n"
    );
    fs::write(conv.join("transcript.jsonl"), content)?;

    let mut opts = AnalyzeOptions::default();
    let metrics = analyze_paths(&[conv.to_string_lossy().into_owned()], &mut opts)?;
    let json_val = serde_json::to_value(&metrics)?;
    let json_str = serde_json::to_string(&json_val)?;
    assert!(!json_str.contains("NaN") && !json_str.contains("Infinity"));
    Ok(())
}

#[cfg(unix)]
#[test]
fn s22_cutover_script_full_isolated_matrix() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir()?;
    let fake_repo = tmp.path().join("repo");
    fs::create_dir_all(fake_repo.join("scripts"))?;
    fs::create_dir_all(fake_repo.join("src"))?;
    fs::create_dir_all(fake_repo.join("target/release"))?;
    let real_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/cutover.sh");
    let script = fake_repo.join("scripts/cutover.sh");
    fs::copy(&real_script, &script)?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    fs::write(fake_repo.join("src/main.rs"), "fn main() {}\n")?;
    let fake_bin = fake_repo.join("target/release/agy-fast-mcp");
    fs::copy(BIN, &fake_bin)?;
    fs::set_permissions(&fake_bin, fs::Permissions::from_mode(0o755))?;

    // (a) Dangling *.node.bak symlink is rejected without creating its target.
    let gemini_a = tmp.path().join("gemini_a");
    let plugin_a = gemini_a.join("config/plugins/agy-fast");
    fs::create_dir_all(&plugin_a)?;
    let target = tmp.path().join("should_not_exist");
    symlink(&target, plugin_a.join("mcp_config.json.node.bak"))?;
    fs::write(
        plugin_a.join("mcp_config.json"),
        r#"{"mcpServers":{"fast":{"command":"node","args":[]}}}"#,
    )?;
    fs::write(
        plugin_a.join("hooks.json"),
        r#"{"agy-fast-snapshot":{"SessionStart":[]}}"#,
    )?;
    let out_a = Command::new("bash")
        .arg(&script)
        .arg("--yes")
        .env("GEMINI_HOME", &gemini_a)
        .env("HOME", tmp.path())
        .output()?;
    assert!(
        !out_a.status.success(),
        "cutover must reject dangling *.node.bak symlink"
    );
    assert!(
        !target.exists(),
        "dangling symlink target must not be created"
    );

    // (b) Invalid hooks.json aborts leaving mcp_config.json untouched.
    let gemini_b = tmp.path().join("gemini_b");
    let plugin_b = gemini_b.join("config/plugins/agy-fast");
    fs::create_dir_all(&plugin_b)?;
    let orig_mcp = r#"{"mcpServers":{"fast":{"command":"node","args":["orig"]}}}"#;
    fs::write(plugin_b.join("mcp_config.json"), orig_mcp)?;
    fs::write(plugin_b.join("hooks.json"), "{invalid json")?;
    let out_b = Command::new("bash")
        .arg(&script)
        .arg("--yes")
        .env("GEMINI_HOME", &gemini_b)
        .env("HOME", tmp.path())
        .output()?;
    assert!(
        !out_b.status.success(),
        "cutover must fail on invalid hooks.json"
    );
    assert_eq!(
        fs::read_to_string(plugin_b.join("mcp_config.json"))?,
        orig_mcp,
        "mcp_config.json must stay untouched when hooks.json fails"
    );

    // (c) "mcpServers": null succeeds on --yes, and (d) --rollback restores configs and removes bin/agy-fast*.
    let gemini_c = tmp.path().join("gemini_c");
    let plugin_c = gemini_c.join("config/plugins/agy-fast");
    fs::create_dir_all(&plugin_c)?;
    let null_mcp = r#"{"mcpServers":null}"#;
    let orig_hooks = r#"{"agy-fast-snapshot":{"SessionStart":[{"type":"command","command":"node","timeout":5}]}}"#;
    fs::write(plugin_c.join("mcp_config.json"), null_mcp)?;
    fs::write(plugin_c.join("hooks.json"), orig_hooks)?;
    fs::write(
        plugin_c.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    let out_c = Command::new("bash")
        .arg(&script)
        .arg("--yes")
        .env("GEMINI_HOME", &gemini_c)
        .env("HOME", tmp.path())
        .output()?;
    assert!(
        out_c.status.success(),
        "cutover --yes failed on null mcpServers: stdout={} stderr={}",
        String::from_utf8_lossy(&out_c.stdout),
        String::from_utf8_lossy(&out_c.stderr)
    );
    assert!(plugin_c.join("bin/agy-fast-mcp").exists());
    assert!(plugin_c.join("bin/agy-fast").symlink_metadata().is_ok());

    let rollback_out = Command::new("bash")
        .arg(&script)
        .arg("--rollback")
        .env("GEMINI_HOME", &gemini_c)
        .env("HOME", tmp.path())
        .output()?;
    assert!(
        rollback_out.status.success(),
        "cutover --rollback failed: {}",
        String::from_utf8_lossy(&rollback_out.stderr)
    );
    assert_eq!(
        fs::read_to_string(plugin_c.join("mcp_config.json"))?,
        null_mcp
    );
    assert_eq!(fs::read_to_string(plugin_c.join("hooks.json"))?, orig_hooks);
    assert!(!plugin_c.join("bin/agy-fast-mcp").exists());
    assert!(plugin_c.join("bin/agy-fast").symlink_metadata().is_err());
    Ok(())
}
