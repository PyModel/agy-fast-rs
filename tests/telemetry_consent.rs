//! The user can turn local telemetry off at any time, also while a server runs.

use std::collections::HashMap;
use std::fs;
#[cfg(unix)]
use std::io::{PipeReader, PipeWriter};
use std::path::Path;
#[cfg(unix)]
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use agy_fast::runtime::mcp_server_core::{AgyFastServerOptions, create_agy_fast_server};
#[cfg(unix)]
use agy_fast::utils::telemetry::TelemetryPaths;
use agy_fast::utils::telemetry::{
    flush_background, is_telemetry_enabled, read_events, resolve_telemetry_paths,
};
use serde_json::json;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn env_of(cache: &Path) -> HashMap<String, String> {
    let home = cache.join("home").to_string_lossy().into_owned();
    HashMap::from([
        (
            "AGY_FAST_CACHE_DIR".to_owned(),
            cache.to_string_lossy().into_owned(),
        ),
        ("HOME".to_owned(), home.clone()),
        ("USERPROFILE".to_owned(), home),
    ])
}

#[tokio::test]
async fn a_running_server_follows_the_saved_setting() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let workspace = tmp.path().join("workspace");
    let cache = tmp.path().join("cache");
    fs::create_dir_all(&workspace)?;
    fs::create_dir_all(&cache)?;
    fs::write(workspace.join("a.rs"), "pub fn ok_fn() -> u32 { 7 }\n")?;
    let env = env_of(&cache);
    let paths = resolve_telemetry_paths(Some(&env)).ok_or("no telemetry paths")?;
    let server = create_agy_fast_server(AgyFastServerOptions {
        env: Some(env),
        ..AgyFastServerOptions::default()
    })?;
    let request = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "quick_outline", "arguments": { "cwd": workspace, "paths": ["a.rs"] } }
    })
    .to_string()
        + "\n";

    let steps = [("true", 1), ("false", 1), ("\"off\"", 1), ("true", 2)];
    for (saved, expected) in steps {
        let config = format!("{{\"telemetry\":{saved}}}");
        fs::write(cache.join("config.json"), config)?;
        let mut out = Vec::new();
        server.listen(request.as_bytes(), &mut out).await;
        assert!(String::from_utf8(out)?.contains("ok_fn"), "{saved}");
        flush_background(Duration::from_secs(5));
        let read = read_events(&paths);
        assert_eq!(read.events.len(), expected, "after {saved}");
        let dropped: u64 = read.events.iter().map(|event| event.dropped).sum();
        assert_eq!(dropped, 0, "an event that the user refused is not a loss");
    }
    Ok(())
}

/// Holds the lock of the store, as another process can.
#[cfg(unix)]
fn lock_store(paths: &TelemetryPaths) -> std::io::Result<fs::File> {
    use rustix::fs::{FlockOperation, flock};

    let file = fs::File::create(paths.telemetry_dir.join(".rotate.lock"))?;
    flock(&file, FlockOperation::LockExclusive)?;
    Ok(file)
}

/// Starts the real server with this `stderr` and waits for the answer to one call.
#[cfg(unix)]
fn server_after_one_call(
    root: &Path,
    env: &HashMap<String, String>,
    stderr: Stdio,
) -> Result<(Child, ChildStdin), Box<dyn std::error::Error>> {
    use std::io::{BufRead, BufReader, Write};

    fs::write(root.join("a.rs"), "pub fn ok_fn() -> u32 { 7 }\n")?;
    let call = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/call",
        "params": { "name": "quick_outline", "arguments": { "cwd": root, "paths": ["a.rs"] } }
    });
    let mut child = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
        .current_dir(root)
        .env_clear()
        .envs(env)
        .env("PATH", "/usr/bin:/bin")
        .env("AGY_FAST_AUTO_UPDATE", "off")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut stdout = BufReader::new(child.stdout.take().ok_or("no stdout")?);
    writeln!(stdin, "{call}")?;
    let mut answer = String::new();
    stdout.read_line(&mut answer)?;
    assert!(answer.contains("ok_fn"), "{answer}");
    Ok((child, stdin))
}

/// The process ends before the writer gives up on a store that another process has locked.
#[cfg(unix)]
#[test]
fn a_server_that_ends_with_unwritten_calls_warns_once() -> TestResult {
    use std::io::Read;

    let tmp = tempfile::tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    let env = env_of(&root);
    let paths = resolve_telemetry_paths(Some(&env)).ok_or("no telemetry paths")?;
    // The first server makes the store, which the second one finds locked.
    let mut lock = None;
    for is_locked in [false, true] {
        if is_locked {
            lock = Some(lock_store(&paths)?);
        }
        let (mut child, stdin) = server_after_one_call(&root, &env, Stdio::piped())?;
        // Close it after the first attempt of the writer.
        if is_locked {
            std::thread::sleep(Duration::from_millis(500));
        } else {
            let deadline = Instant::now() + Duration::from_secs(20);
            while read_events(&paths).events.is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        drop(stdin);
        let mut errors = child.stderr.take().ok_or("no stderr")?;
        let mut stderr = String::new();
        errors.read_to_string(&mut stderr)?;
        child.wait()?;
        let warnings = stderr.matches("local telemetry write failed").count();
        assert_eq!(warnings, usize::from(is_locked), "{stderr}");
    }
    drop(lock);
    assert_eq!(read_events(&paths).events.len(), 1);
    Ok(())
}

/// A pipe that stays full until the reader closes.
#[cfg(unix)]
fn full_pipe() -> std::io::Result<(PipeReader, PipeWriter)> {
    use std::io::Write;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    let (unread, mut writer) = std::io::pipe()?;
    let for_server = writer.try_clone()?;
    let filled = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&filled);
    // It stops at a full pipe, and ends when `unread` closes.
    std::thread::spawn(move || {
        while writer.write_all(b"x").is_ok() {
            count.fetch_add(1, Ordering::Relaxed);
        }
    });
    let mut before = usize::MAX;
    while before != filled.load(Ordering::Relaxed) || before == 0 {
        before = filled.load(Ordering::Relaxed);
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok((unread, for_server))
}

/// The host keeps `stderr` open and full, and never reads it.
#[cfg(unix)]
#[test]
fn a_warning_that_nobody_reads_holds_up_neither_the_store_nor_the_exit() -> TestResult {
    use std::os::unix::fs::DirBuilderExt;

    for is_locked in [false, true] {
        let tmp = tempfile::tempdir()?;
        let root = fs::canonicalize(tmp.path())?;
        let env = env_of(&root);
        let paths = resolve_telemetry_paths(Some(&env)).ok_or("no telemetry paths")?;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&paths.telemetry_dir)?;
        // No marker of the connection fits here, so the writer thread warns about that first.
        fs::write(paths.telemetry_dir.join("connections"), "")?;
        let lock = is_locked.then(|| lock_store(&paths)).transpose()?;
        let (unread, stderr) = full_pipe()?;

        let (mut child, stdin) = server_after_one_call(&root, &env, stderr.into())?;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !is_locked && read_events(&paths).events.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(stdin);
        let mut exit = child.try_wait()?;
        while exit.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
            exit = child.try_wait()?;
        }
        if exit.is_none() {
            child.kill()?;
            child.wait()?;
        }
        drop((unread, lock));
        assert_eq!(read_events(&paths).events.len(), usize::from(!is_locked));
        assert!(exit.is_some_and(|status| status.success()), "{exit:?}");
    }
    Ok(())
}

/// `agy-fast config` shows the saved value for these, so recording must follow it too.
#[test]
fn a_value_that_is_not_a_flag_does_not_override_the_saved_setting() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut env = env_of(tmp.path());
    for (raw, saved, expected) in [
        ("disabled", "false", false),
        ("disabled", "true", true),
        ("on", "false", true),
        ("off", "true", false),
        ("", "false", false),
    ] {
        env.insert("AGY_FAST_TELEMETRY".to_owned(), raw.to_owned());
        let config = format!("{{\"telemetry\":{saved}}}");
        fs::write(tmp.path().join("config.json"), config)?;
        assert_eq!(
            is_telemetry_enabled(Some(&env)),
            expected,
            "variable {raw:?}, saved {saved}"
        );
    }
    Ok(())
}
