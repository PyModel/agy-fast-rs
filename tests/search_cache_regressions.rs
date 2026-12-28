//! `batch_search` caches must never serve a stale tree, must outlive a pause between calls, and
//! must report the time that concurrent queries saved. All three failed in live v0.7.1 sessions.

#![forbid(unsafe_code)]

#[cfg(unix)]
use agy_fast::utils::exec_utils::busy_retry::CommandBusyRetry;
#[cfg(unix)]
use std::collections::HashMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use agy_fast::tools::batch_search::run_batch_search;
#[cfg(unix)]
use agy_fast::utils::exec_utils::{ExecOptions, exec_binary_async};
use agy_fast::utils::telemetry::{
    CallStats, TelemetryEvent, TelemetrySurface, build_event, scope_call_stats,
};
use agy_fast::utils::workspace_cache::clear_workspace_caches;
use serde_json::{Map, Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Change<'a> = Box<dyn Fn() -> TestResult + 'a>;

/// Caches are process-wide, so tests that clear or count them must not interleave.
static CACHE_TESTS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn search(cwd: &Path, queries: &Value) -> (String, TelemetryEvent) {
    let mut args = Map::new();
    args.insert("queries".to_owned(), queries.clone());
    let stats = Arc::new(CallStats::default());
    let res = scope_call_stats(Arc::clone(&stats), run_batch_search(&args, cwd)).await;
    let event = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        cwd,
        10,
        0,
        2,
        2,
        &res.text,
        res.is_error,
        &stats,
    );
    (res.text, event)
}

fn write(path: &Path, body: &str) -> TestResult {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body)?;
    Ok(())
}

/// Moves past the window in which a just-written directory or file is too new to be trusted.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[tokio::test]
async fn d7_external_changes_are_visible_to_the_next_search() -> TestResult {
    let _guard = CACHE_TESTS.lock().await;
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    for i in 0..6 {
        write(&root.join(format!("src/m{i}/keep{i}.txt")), "needle here\n")?;
    }
    write(&root.join(".ignore"), "nothing_matches_this\n")?;
    settle().await;
    let queries = json!([
        {"type": "text", "pattern": "needle", "outputMode": "files_with_matches"},
        {"type": "regex", "pattern": "needle|absent_word", "outputMode": "files_with_matches"},
        {"type": "glob", "pattern": "**/*.txt"},
        {"type": "fuzzy", "pattern": "keep"},
    ]);
    clear_workspace_caches();
    // Two passes: the first fills the caches and the second proves they are in use.
    let first = search(root, &queries).await.0;
    assert_eq!(first, search(root, &queries).await.0);

    let steps: [(&str, Change<'_>); 6] = [
        (
            "create",
            Box::new(|| write(&root.join("src/m1/added.txt"), "needle added\n")),
        ),
        (
            "create in a new directory",
            Box::new(|| write(&root.join("src/fresh/deep/new.txt"), "needle deep\n")),
        ),
        (
            "edit in place",
            Box::new(|| write(&root.join("src/m2/keep2.txt"), "nothing now\n")),
        ),
        (
            "rename",
            Box::new(|| {
                fs::rename(
                    root.join("src/m3/keep3.txt"),
                    root.join("src/m3/moved3.txt"),
                )?;
                Ok(())
            }),
        ),
        (
            "delete",
            Box::new(|| {
                fs::remove_file(root.join("src/m4/keep4.txt"))?;
                Ok(())
            }),
        ),
        (
            "edit an ignore file in place",
            Box::new(|| write(&root.join(".ignore"), "src/m5/\n")),
        ),
    ];
    let mut previous = first;
    let mut stale = Vec::new();
    for (label, change) in steps {
        change()?;
        let warm = search(root, &queries).await.0;
        clear_workspace_caches();
        let cold = search(root, &queries).await.0;
        assert_ne!(cold, previous, "change had no effect: {label}");
        if warm != cold {
            stale.push(label);
        }
        previous = cold;
        settle().await;
        search(root, &queries).await;
    }
    assert!(stale.is_empty(), "stale results after: {stale:?}");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn d7_caches_survive_a_pause_between_calls() -> TestResult {
    let _guard = CACHE_TESTS.lock().await;
    let tmp = tempfile::tempdir()?;
    for i in 0..40 {
        write(
            &tmp.path().join(format!("src/m{}/f{i}.rs", i % 8)),
            &format!("pub fn handler_{i}() {{}}\n"),
        )?;
    }
    settle().await;
    let queries = json!([
        {"type": "text", "pattern": "handler_7"},
        {"type": "text", "pattern": "handler_9"},
    ]);
    clear_workspace_caches();
    let (first, cold) = search(tmp.path(), &queries).await;
    assert_eq!((cold.file_index_hits, cold.trigram_hits), (0, 0));
    // Live sessions leave a median of 23 s between searches; any pause above 5 s used to evict.
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    let (second, warm) = search(tmp.path(), &queries).await;
    assert_eq!(first, second);
    assert!(
        warm.file_index_hits > 0 && warm.file_index_misses == 0,
        "file listing was rebuilt: {warm:?}"
    );
    assert!(
        warm.trigram_hits > 0 && warm.trigram_misses == 0,
        "content index was rebuilt: {warm:?}"
    );
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn d6_concurrent_queries_record_the_time_they_saved() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let line = "some ordinary prose without the token\n".repeat(2_000);
    for dir in ["a", "b", "c", "d"] {
        for i in 0..12 {
            write(&tmp.path().join(format!("{dir}/f{i}.txt")), &line)?;
        }
    }
    let queries = json!([
        {"type": "regex", "pattern": "[a-z]+ [0-9]{4}", "path": "a"},
        {"type": "regex", "pattern": "[a-z]+ [0-9]{4}", "path": "b"},
        {"type": "regex", "pattern": "[a-z]+ [0-9]{4}", "path": "c"},
        {"type": "regex", "pattern": "[a-z]+ [0-9]{4}", "path": "d"},
    ]);
    let (text, event) = search(tmp.path(), &queries).await;
    assert_eq!(event.error_code, None, "{text}");
    assert!(
        event.concurrency_saved_us > 0,
        "four concurrent searches reported no saved time: {event:?}"
    );
    Ok(())
}

/// One MCP server process, driven the way the host drives it.
#[cfg(unix)]
struct Server {
    process: std::process::Child,
    replies: std::io::BufReader<std::process::ChildStdout>,
    next_id: u64,
}

#[cfg(unix)]
impl Server {
    fn start(home: &Path, telemetry: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut process = std::process::Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env("AGY_FAST_TELEMETRY_DIR", telemetry)
            .env_remove("AGY_FAST_TELEMETRY")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn_busy_retry()?;
        let replies = std::io::BufReader::new(process.stdout.take().ok_or("no stdout")?);
        let mut server = Self {
            process,
            replies,
            next_id: 0,
        };
        server.request(
            "initialize",
            &json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "t", "version": "1"}}),
        )?;
        Ok(server)
    }

    fn request(
        &mut self,
        method: &str,
        params: &Value,
    ) -> Result<Value, Box<dyn std::error::Error>> {
        use std::io::{BufRead, Write};
        self.next_id += 1;
        let id = self.next_id;
        let message = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.process.stdin.as_mut().ok_or("no stdin")?, "{message}")?;
        loop {
            let mut line = String::new();
            if self.replies.read_line(&mut line)? == 0 {
                return Err("server closed".into());
            }
            let reply: Value = serde_json::from_str(&line)?;
            if reply.get("id") == Some(&json!(id)) {
                return Ok(reply);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn d7_the_first_search_of_another_folder_uses_the_index() -> TestResult {
    use agy_fast::utils::telemetry::{TelemetryPaths, read_events};
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("repo");
    let telemetry = tmp.path().join("telemetry");
    fs::create_dir_all(root.join(".git"))?;
    for dir in 0..12 {
        for file in 0..10 {
            write(
                &root.join(format!("part{dir}/f{file}.rs")),
                &format!("pub fn handler_{dir}_{file}() {{}}\n"),
            )?;
        }
    }
    std::thread::sleep(Duration::from_millis(400));
    let mut server = Server::start(tmp.path(), &telemetry)?;
    // Every search visits a folder that no earlier search has read.
    for dir in 0..12 {
        let reply = server.request(
            "tools/call",
            &json!({"name": "batch_search", "arguments": {"cwd": root, "queries": [
                {"type": "text", "pattern": format!("handler_{dir}_7"), "path": format!("part{dir}")},
            ]}}),
        )?;
        assert!(
            reply.to_string().contains(&format!("part{dir}/f7.rs")),
            "{reply}"
        );
        std::thread::sleep(Duration::from_millis(150));
    }
    drop(server.process.stdin.take());
    server.process.wait()?;

    let read = read_events(&TelemetryPaths {
        cache_dir: tmp.path().to_owned(),
        strict_dirs: vec![telemetry.clone()],
        telemetry_dir: telemetry,
    });
    assert_eq!(
        (read.read_errors, read.corrupt_lines, read.unsupported_lines),
        (0, 0, 0)
    );
    let events = read.events;
    assert_eq!(events.len(), 12);
    let hits = |event: &TelemetryEvent| event.trigram_hits;
    assert_eq!(events.first().map(hits), Some(0), "{events:?}");
    assert!(
        events.iter().any(|event| hits(event) > 0),
        "every folder was read again: {events:?}"
    );
    Ok(())
}

/// With a bare program name, `std` forked the server for each `git` query. The fork copied the page
/// tables of the search index, so a batch of 20 diffs got slower as the index grew.
#[cfg(unix)]
#[tokio::test]
async fn d14_a_program_found_in_path_starts_as_fast_as_an_absolute_one() -> TestResult {
    const REGIONS: usize = 4_000;
    const REGION_BYTES: usize = 256 << 10;
    const PAGE: usize = 4096;

    let absolute = ["/usr/bin/true", "/bin/true"]
        .into_iter()
        .find(|path| Path::new(path).is_file())
        .ok_or("no `true` program")?;
    let opts = ExecOptions {
        env: Some(HashMap::from([(
            "PATH".to_owned(),
            "/usr/bin:/bin".to_owned(),
        )])),
        ..ExecOptions::default()
    };
    let mut ballast = vec![vec![0u8; REGION_BYTES]; REGIONS];
    for region in &mut ballast {
        region
            .iter_mut()
            .step_by(PAGE)
            .take(16)
            .for_each(|byte| *byte = 1);
    }

    let mut fastest = [Duration::MAX; 2];
    for _ in 0..15 {
        for (program, best) in ["true", absolute].into_iter().zip(&mut fastest) {
            let started = Instant::now();
            let result = exec_binary_async(program, &[], &opts).await;
            assert_eq!(result.exit_code, Some(0), "{program}: {:?}", result.error);
            *best = started.elapsed().min(*best);
        }
    }
    assert_eq!(std::hint::black_box(&ballast).len(), REGIONS);
    let [by_name, by_path] = fastest;
    assert!(
        by_name < by_path * 4,
        "by name {by_name:?}, by path {by_path:?}"
    );
    Ok(())
}

/// `execvp` goes on to the next `PATH` entry when a found program cannot start, and runs a script
/// without `#!` with `sh`. The lookup that avoids the fork must not change which program runs.
#[cfg(unix)]
#[tokio::test]
async fn d14_a_program_that_cannot_start_falls_through_like_execvp() -> TestResult {
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir()?;
    let script = |dir: &str, body: &str| -> std::io::Result<()> {
        let dir = tmp.path().join(dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join("agy-probe-tool");
        fs::write(&path, body)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
    };
    script("broken", "#!/nonexistent/interpreter\necho broken\n")?;
    script("working", "#!/bin/sh\necho working\n")?;
    script("plain", "echo plain\n")?;
    let run = |dirs: &[&str]| {
        let path: Vec<String> = dirs
            .iter()
            .map(|dir| tmp.path().join(dir).to_string_lossy().into_owned())
            .chain(["/usr/bin".to_owned(), "/bin".to_owned()])
            .collect();
        let opts = ExecOptions {
            env: Some(HashMap::from([("PATH".to_owned(), path.join(":"))])),
            ..ExecOptions::default()
        };
        async move { exec_binary_async("agy-probe-tool", &[], &opts).await }
    };

    let fell_through = run(&["broken", "working"]).await;
    assert_eq!(
        (fell_through.stdout.trim(), fell_through.error.as_deref()),
        ("working", None)
    );
    let plain = run(&["plain"]).await;
    assert_eq!(
        (plain.stdout.trim(), plain.error.as_deref()),
        ("plain", None)
    );
    Ok(())
}

/// A regex that can cross lines finds its match far ahead from every line. Searching the whole
/// file again for each line made one log take a minute.
#[tokio::test]
async fn d18_a_regex_that_crosses_lines_scans_a_log_in_linear_time() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let log: String = (0..30_000)
        .map(|n| format!("2026-12-20 INFO worker {n} handled request status=200\n"))
        .collect::<Vec<_>>()
        .concat();
    fs::write(tmp.path().join("big.log"), format!("{log}needle\n"))?;
    // Without `multiline`, a match lies within one line, as with `rg`.
    for (pattern, expected) in [
        ("(?s)INFO.*needle", "(no matches)"),
        ("[^{}]*needle", ": needle"),
    ] {
        let mut args = Map::new();
        args.insert(
            "queries".to_owned(),
            json!([{"type": "regex", "pattern": pattern}]),
        );
        let started = std::time::Instant::now();
        let res = run_batch_search(&args, tmp.path()).await;
        let took = started.elapsed();
        assert!(res.text.contains(expected), "{pattern}: {}", res.text);
        assert!(took < Duration::from_secs(10), "{pattern} took {took:?}");
    }
    Ok(())
}
