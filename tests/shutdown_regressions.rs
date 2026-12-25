//! `MCP` server exit on `SIGTERM`: idle, with a host that stopped reading, and during a guarded edit.

#![cfg(unix)]
#![forbid(unsafe_code)]

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

type TestResult = Result<(), Box<dyn std::error::Error>>;

struct Server {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// A failed assertion must not leave a server behind.
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Server {
    /// Starts a server in an isolated home and completes the `initialize` handshake.
    fn start(home: &Path) -> Result<Self, Box<dyn std::error::Error>> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_agy-fast-mcp"))
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("GEMINI_HOME", home.join(".gemini"))
            .env("AGY_FAST_AUTO_UPDATE", "off")
            .env("AGY_FAST_TELEMETRY", "0")
            .env_remove("AGY_FAST_CACHE_DIR")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut server = Self {
            stdin: child.stdin.take().ok_or("missing stdin")?,
            stdout: BufReader::new(child.stdout.take().ok_or("missing stdout")?),
            child,
        };
        server.request(
            1,
            "initialize",
            &json!({
                "protocolVersion": "2024-11-05",
                "capabilities": {},
                "clientInfo": {"name": "shutdown-test", "version": "1.0"}
            }),
        )?;
        let mut reply = String::new();
        server.stdout.read_line(&mut reply)?;
        assert!(reply.contains("\"result\""), "initialize failed: {reply}");
        Ok(server)
    }

    fn request(&mut self, id: u32, method: &str, params: &Value) -> std::io::Result<()> {
        let frame = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{frame}")?;
        self.stdin.flush()
    }

    /// Sends `SIGTERM` with both pipes still open and waits for the exit, at most 10 s.
    fn terminate(mut self) -> Result<(ExitStatus, Duration), Box<dyn std::error::Error>> {
        let started = Instant::now();
        let sent = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()?;
        assert!(sent.success(), "kill -TERM failed");
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok((status, started.elapsed()));
            }
            if started.elapsed() > Duration::from_secs(10) {
                return Err("the server did not stop within 10 s of SIGTERM".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }
}

#[test]
fn idle_server_exits_promptly_with_open_stdin() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let (status, elapsed) = Server::start(tmp.path())?.terminate()?;
    assert!(status.success(), "expected exit 0 on SIGTERM: {status:?}");
    // Before the fix the exit waited about 2 s for the thread that reads stdin.
    assert!(
        elapsed < Duration::from_millis(500),
        "the server hung {elapsed:?} with open stdin (expected < 500 ms)"
    );
    Ok(())
}

/// A host can stop reading replies before it stops the server. The full pipe must not block the exit.
#[test]
fn server_exits_while_the_host_does_not_read_replies() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let mut server = Server::start(tmp.path())?;
    for id in 2..200 {
        server.request(id, "tools/list", &json!({}))?;
    }
    // One byte shows that replies flow. The rest is far more than a pipe holds.
    server.stdout.get_mut().read_exact(&mut [0_u8; 1])?;
    std::thread::sleep(Duration::from_millis(500));

    let (status, _) = server.terminate()?;
    assert!(status.success(), "expected exit 0 on SIGTERM: {status:?}");
    Ok(())
}

/// Whether the verify command, or a process that it started, is still alive.
fn verify_is_running(ws: &Path) -> Result<bool, Box<dyn std::error::Error>> {
    let Ok(pid) = fs::read_to_string(ws.join("verify-pid")) else {
        return Ok(false);
    };
    // The shell leads its own process group.
    let probe = Command::new("kill")
        .args(["-0", "--", &format!("-{}", pid.trim())])
        .stderr(Stdio::null())
        .status()?;
    Ok(probe.success())
}

/// Starts a guarded edit of `files` files, sends `SIGTERM` once `reached(workspace)` is true, and
/// checks that the server stops soon, restores every file and leaves no verify process behind.
fn assert_guarded_edit_is_undone(
    files: usize,
    verify: &str,
    reached: impl Fn(&Path) -> bool,
) -> TestResult {
    let tmp = tempfile::tempdir()?;
    let ws = tmp.path().join("ws");
    fs::create_dir_all(&ws)?;
    let old = "old\n".repeat(50_000);
    let mut edits = Vec::new();
    for i in 0..files {
        fs::write(ws.join(format!("f{i}.txt")), &old)?;
        edits.push(json!({
            "path": format!("f{i}.txt"),
            "hunks": [{"target": "old\n", "replacement": "new\n", "replaceAll": true}]
        }));
    }

    let mut server = Server::start(&tmp.path().join("home"))?;
    server.request(
        2,
        "tools/call",
        &json!({"name": "apply_edits", "arguments": {
            "cwd": ws, "edits": edits, "rollbackOnVerifyFail": true,
            "verify": format!("echo $$ > verify-pid; {verify}")
        }}),
    )?;
    let deadline = Instant::now() + Duration::from_secs(60);
    while !reached(&ws) {
        assert!(Instant::now() < deadline, "the edit never got that far");
        std::thread::sleep(Duration::from_micros(200));
    }
    let (status, elapsed) = server.terminate()?;

    assert!(status.success(), "expected exit 0 on SIGTERM: {status:?}");
    let changed: Vec<usize> = (0..files)
        .filter(|i| {
            fs::read_to_string(ws.join(format!("f{i}.txt")))
                .ok()
                .as_ref()
                != Some(&old)
        })
        .collect();
    assert!(
        changed.is_empty(),
        "an unverified guarded edit must be rolled back; still changed: {changed:?}"
    );
    let gone_by = Instant::now() + Duration::from_secs(2);
    while verify_is_running(&ws)? {
        assert!(Instant::now() < gone_by, "verify outlived the server");
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        elapsed < Duration::from_secs(3),
        "shutdown must not wait for the verify command: {elapsed:?}"
    );
    Ok(())
}

#[test]
fn guarded_edit_that_is_still_writing_is_undone() -> TestResult {
    assert_guarded_edit_is_undone(50, "sleep 30", |ws| {
        fs::read(ws.join("f0.txt")).is_ok_and(|text| text.starts_with(b"new"))
    })
}

/// A command can catch the stop signal and still exit 0. That is not a passed check.
#[test]
fn guarded_edit_is_undone_even_if_the_stopped_verify_exits_zero() -> TestResult {
    assert_guarded_edit_is_undone(
        2,
        "trap 'exit 0' TERM; touch verify-started; sleep 30 & wait",
        |ws| ws.join("verify-started").exists(),
    )
}
