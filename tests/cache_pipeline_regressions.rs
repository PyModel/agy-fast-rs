//! Regression tests for S3 (non-blocking catalog load, workspace-root keying, detached MCP save
//! vs synchronous CLI save) and S6 (bounded 32-slot LRU catalog expansion across many worktrees).

#![forbid(unsafe_code)]
#![cfg(unix)]

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::time::Duration;

use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
use agy_fast::utils::telemetry::{TelemetryEvent, TelemetryPaths, read_events};
use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BIN: &str = env!("CARGO_BIN_EXE_agy-fast-mcp");

fn write_file(path: &Path, body: &str) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    Ok(())
}

/// Wait past the 250 ms ctime settling window so `FileStamp::proves()` trusts cached entries.
fn settle_ctime() {
    std::thread::sleep(Duration::from_millis(400));
}

fn private_dir(path: &Path) -> TestResult {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

fn base_command(
    home: &Path,
    cache: &Path,
    telemetry: Option<&Path>,
    disk_cache: Option<&str>,
) -> Command {
    let mut cmd = Command::new(BIN);
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .env("AGY_FAST_CACHE_DIR", cache);
    for key in [
        "GEMINI_HOME",
        "AGY_FAST_TELEMETRY",
        "AGY_FAST_TELEMETRY_DIR",
        "AGY_FAST_INDEX_DISK_CACHE",
        "AGY_FAST_TEST_MODE",
        "CARGO_MANIFEST_DIR",
        "NEXTEST_RUN_ID",
        "PYTEST_CURRENT_TEST",
    ] {
        cmd.env_remove(key);
    }
    if let Some(val) = disk_cache {
        cmd.env("AGY_FAST_INDEX_DISK_CACHE", val);
    }
    if let Some(tdir) = telemetry {
        cmd.env("AGY_FAST_TELEMETRY", "1")
            .env("AGY_FAST_TELEMETRY_DIR", tdir);
    } else {
        cmd.env("AGY_FAST_TELEMETRY", "0");
    }
    cmd
}

fn slot_files(cache: &Path) -> Result<Vec<PathBuf>, std::io::Error> {
    let dir = cache.join("index-cache");
    if !dir.is_dir() {
        return Ok(Vec::new());
    }
    let mut out: Vec<PathBuf> = fs::read_dir(dir)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_file())
        .collect();
    out.sort();
    Ok(out)
}

fn read_search_events(home: &Path, telemetry: &Path) -> Vec<TelemetryEvent> {
    let read = read_events(&TelemetryPaths {
        cache_dir: home.to_path_buf(),
        strict_dirs: vec![telemetry.to_path_buf()],
        telemetry_dir: telemetry.to_path_buf(),
    });
    assert_eq!(
        (read.read_errors, read.corrupt_lines, read.unsupported_lines),
        (0, 0, 0),
        "unexpected telemetry parse errors"
    );
    read.events
        .into_iter()
        .filter(|ev| ev.tool == "batch_search")
        .collect()
}

struct McpServer {
    process: Child,
    replies: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpServer {
    fn start(
        home: &Path,
        cache: &Path,
        telemetry: Option<&Path>,
        disk_cache: &str,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let mut cmd = base_command(home, cache, telemetry, Some(disk_cache));
        let mut process = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn_busy_retry()?;
        let replies = BufReader::new(process.stdout.take().ok_or("missing stdout")?);
        let mut server = Self {
            process,
            replies,
            next_id: 0,
        };
        server.request(
            "initialize",
            &json!({
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "cache-pipeline-test", "version": "1"}
            }),
        )?;
        Ok(server)
    }

    fn request(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.process.stdin.as_mut().ok_or("no stdin")?, "{message}")?;
        loop {
            let mut line = String::new();
            if self.replies.read_line(&mut line)? == 0 {
                return Err("MCP server closed before replying".into());
            }
            let reply: Value = serde_json::from_str(&line)?;
            if reply.get("id") == Some(&json!(id)) {
                return Ok(reply);
            }
        }
    }

    fn shutdown(mut self) -> TestResult {
        drop(self.process.stdin.take());
        let status = self.process.wait()?;
        assert!(status.success(), "MCP server exited with {status:?}");
        Ok(())
    }
}

#[test]
fn s3_workspace_root_catalog_shared_across_subdirectories_and_preserves_filtering() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = fs::canonicalize(tmp.path())?;
    let cache = home.join("cache");
    let telem = home.join("telem");
    let ws = home.join("repo");
    private_dir(&cache)?;
    private_dir(&telem)?;
    write_file(
        &ws.join("pkg_a/alpha.rs"),
        "pub fn shared_token() {}\npub fn only_in_a() {}\n",
    )?;
    write_file(
        &ws.join("pkg_b/beta.rs"),
        "pub fn shared_token() {}\npub fn only_in_b() {}\n",
    )?;
    write_file(&ws.join("pkg_c/gamma.rs"), "pub fn only_in_c() {}\n")?;
    settle_ctime();

    let run_cli =
        |args: &[&str], telemetry: Option<&Path>| -> Result<String, Box<dyn std::error::Error>> {
            let out = base_command(&home, &cache, telemetry, Some("1"))
                .current_dir(&ws)
                .args(["--cli", "search"])
                .args(args)
                .output_busy_retry()?;
            assert!(out.status.success(), "{out:?}");
            Ok(String::from_utf8(out.stdout)?)
        };

    // Subdirectory searches must key on workspace root `base_cwd`, producing ONE shared catalog.
    let out_a = run_cli(&["--path", "pkg_a", "--text", "only_in_a"], None)?;
    assert!(out_a.contains("pkg_a/alpha.rs"), "{out_a}");
    assert_eq!(slot_files(&cache)?.len(), 1);

    let out_b = run_cli(&["--path", "pkg_b", "--text", "only_in_b"], None)?;
    assert!(out_b.contains("pkg_b/beta.rs"), "{out_b}");
    let slots = slot_files(&cache)?;
    assert_eq!(
        slots.len(),
        1,
        "multi-subdir searches must share one workspace catalog: {slots:?}"
    );
    let raw = fs::read(&slots[0])?;
    let entries: Vec<Value> = serde_json::from_slice(&raw[64..])?;
    let rels: Vec<&str> = entries
        .iter()
        .filter_map(|e| e.get(0).and_then(Value::as_str))
        .collect();
    assert!(
        rels.contains(&"pkg_a/alpha.rs"),
        "missing pkg_a entry: {rels:?}"
    );
    assert!(
        rels.contains(&"pkg_b/beta.rs"),
        "missing pkg_b entry: {rels:?}"
    );

    // Searching `pkg_a` for a token that exists in BOTH `pkg_a` and `pkg_b` must reuse the shared
    // catalog (trigram hit) while keeping subdirectory filtering 100% accurate (no `pkg_b` leak).
    let out_filtered = run_cli(&["--path", "pkg_a", "--text", "shared_token"], Some(&telem))?;
    assert!(out_filtered.contains("pkg_a/alpha.rs"), "{out_filtered}");
    assert!(
        !out_filtered.contains("pkg_b/beta.rs"),
        "shared workspace catalog leaked sibling directory match: {out_filtered}"
    );
    let events = read_search_events(&home, &telem);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0].trigram_hits > 0 && events[0].trigram_misses == 0,
        "expected trigram hit from shared workspace catalog: {:?}",
        events[0]
    );
    Ok(())
}

#[test]
fn s3_mcp_multidir_batch_shares_single_catalog_and_flushes_detached_save() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = fs::canonicalize(tmp.path())?;
    let cache = home.join("cache");
    let telem = home.join("telem");
    let ws = home.join("repo");
    private_dir(&cache)?;
    private_dir(&telem)?;
    for idx in 0..8 {
        write_file(
            &ws.join(format!("sub1/f{idx}.rs")),
            &format!("pub fn shared_fn() {{}}\npub fn sub1_tok_{idx}() {{}}\n"),
        )?;
        write_file(
            &ws.join(format!("sub2/g{idx}.rs")),
            &format!("pub fn shared_fn() {{}}\npub fn sub2_tok_{idx}() {{}}\n"),
        )?;
    }
    settle_ctime();

    // First MCP server: multi-directory batch populates both subdirs and detaches save.
    let mut first = McpServer::start(&home, &cache, None, "1")?;
    let reply1 = first.request(
        "tools/call",
        &json!({
            "name": "batch_search",
            "arguments": {
                "cwd": ws,
                "queries": [
                    {"type": "text", "pattern": "sub1_tok_3", "path": "sub1"},
                    {"type": "text", "pattern": "sub2_tok_5", "path": "sub2"}
                ]
            }
        }),
    )?;
    let text1 = reply1.to_string();
    assert!(text1.contains("sub1/f3.rs"), "{text1}");
    assert!(text1.contains("sub2/g5.rs"), "{text1}");
    // Graceful stdin close drains the detached background save worker cleanly.
    first.shutdown()?;

    let slots = slot_files(&cache)?;
    assert_eq!(
        slots.len(),
        1,
        "expected single workspace catalog: {slots:?}"
    );
    assert_eq!(
        fs::metadata(&slots[0])?.permissions().mode() & 0o077,
        0,
        "catalog must stay mode 0600"
    );

    // Second cold MCP server must hit the shared catalog for BOTH subdirs with zero misses
    // and preserve strict subdirectory isolation.
    let mut second = McpServer::start(&home, &cache, Some(&telem), "1")?;
    let reply2 = second.request(
        "tools/call",
        &json!({
            "name": "batch_search",
            "arguments": {
                "cwd": ws,
                "queries": [
                    {"type": "text", "pattern": "sub1_tok_7", "path": "sub1"},
                    {"type": "text", "pattern": "sub2_tok_2", "path": "sub2"}
                ]
            }
        }),
    )?;
    let text2 = reply2.to_string();
    assert!(
        text2.contains("sub1/f7.rs") && !text2.contains("sub2/g7.rs"),
        "{text2}"
    );
    assert!(text2.contains("sub2/g2.rs"), "{text2}");
    second.shutdown()?;

    let events = read_search_events(&home, &telem);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0].trigram_hits >= 2 && events[0].trigram_misses == 0,
        "cold MCP multi-dir batch should hit shared workspace catalog: {:?}",
        events[0]
    );
    Ok(())
}

#[test]
fn s6_twelve_worktrees_coexist_without_slot_thrashing() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = fs::canonicalize(tmp.path())?;
    let cache = home.join("cache");
    let telem = home.join("telem");
    private_dir(&cache)?;
    private_dir(&telem)?;

    let mut worktrees = Vec::new();
    for wt_idx in 0..12 {
        let wt = home.join(format!("wt_{wt_idx:02}"));
        for f_idx in 0..6 {
            write_file(
                &wt.join(format!("src/m{f_idx}.rs")),
                &format!("pub const WT_{wt_idx:02}_F{f_idx}: usize = {f_idx};\n"),
            )?;
        }
        worktrees.push(wt);
    }
    settle_ctime();

    // Seed all 12 worktrees sequentially.
    for (wt_idx, wt) in worktrees.iter().enumerate() {
        let needle = format!("WT_{wt_idx:02}_F0");
        let out = base_command(&home, &cache, None, Some("1"))
            .current_dir(wt)
            .args(["--cli", "search", "--text", &needle])
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(&needle));
    }
    let slots = slot_files(&cache)?;
    assert_eq!(
        slots.len(),
        12,
        "all 12 worktrees must persist without 4-slot collision: {slots:?}"
    );
    for slot in &slots {
        assert_eq!(fs::metadata(slot)?.permissions().mode() & 0o077, 0);
    }

    // Second cold pass across all 12 worktrees must achieve 12/12 trigram hits and 0 misses.
    for (wt_idx, wt) in worktrees.iter().enumerate() {
        let needle = format!("WT_{wt_idx:02}_F5");
        let out = base_command(&home, &cache, Some(&telem), Some("1"))
            .current_dir(wt)
            .args(["--cli", "search", "--text", &needle])
            .output_busy_retry()?;
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8_lossy(&out.stdout).contains(&needle));
    }
    let events = read_search_events(&home, &telem);
    assert_eq!(events.len(), 12, "{events:?}");
    let total_hits: u32 = events.iter().map(|ev| ev.trigram_hits).sum();
    let total_misses: u32 = events.iter().map(|ev| ev.trigram_misses).sum();
    assert_eq!((total_hits, total_misses), (12, 0), "{events:?}");
    Ok(())
}

#[test]
fn s3_s6_default_remains_opt_in_and_symlink_alias_shares_canonical_catalog() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let home = fs::canonicalize(tmp.path())?;
    let cache = home.join("cache");
    let real_ws = home.join("real_ws");
    let alias_ws = home.join("alias_ws");
    private_dir(&cache)?;
    write_file(
        &real_ws.join("src/lib.rs"),
        "pub fn canonical_needle() {}\n",
    )?;
    std::os::unix::fs::symlink(&real_ws, &alias_ws)?;
    settle_ctime();

    // Without AGY_FAST_INDEX_DISK_CACHE or saved config, disk cache stays opt-in (writes nothing).
    let out_default = base_command(&home, &cache, None, None)
        .current_dir(&real_ws)
        .args(["--cli", "search", "--text", "canonical_needle"])
        .output_busy_retry()?;
    assert!(out_default.status.success(), "{out_default:?}");
    assert!(
        slot_files(&cache)?.is_empty(),
        "disk index cache must remain opt-in by default"
    );

    // With disk cache enabled, synchronous CLI save writes before exit and symlink aliases share
    // the exact same canonical workspace catalog slot.
    let out_real = base_command(&home, &cache, None, Some("1"))
        .current_dir(&real_ws)
        .args(["--cli", "search", "--text", "canonical_needle"])
        .output_busy_retry()?;
    assert!(out_real.status.success(), "{out_real:?}");
    let slots_after_real = slot_files(&cache)?;
    assert_eq!(slots_after_real.len(), 1);

    let telem = home.join("telem");
    private_dir(&telem)?;
    let out_alias = base_command(&home, &cache, Some(&telem), Some("1"))
        .current_dir(&home)
        .args(["--cli", "search", "--cwd"])
        .arg(&alias_ws)
        .args(["--text", "canonical_needle"])
        .output_busy_retry()?;
    assert!(out_alias.status.success(), "{out_alias:?}");
    assert_eq!(
        slot_files(&cache)?,
        slots_after_real,
        "symlink alias must reuse the same canonical catalog file"
    );
    let events = read_search_events(&home, &telem);
    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        events[0].trigram_hits > 0 && events[0].trigram_misses == 0,
        "symlink alias search should hit canonical disk catalog: {:?}",
        events[0]
    );
    Ok(())
}
