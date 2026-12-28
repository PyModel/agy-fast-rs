//! End-to-end live SSE latency, security/CSP/zero-external-URL, secret redaction,
//! read-only integrity, warm cache refresh, and offline HTML export tests.

#![forbid(unsafe_code)]

use std::fmt::Write as _;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use agy_fast::phase2::dashboard::{
    DashboardDataSources, DashboardServer, DashboardServerConfig, DashboardSnapshot,
    DashboardTimeWindow, TranscriptCorpusCache,
};
use agy_fast::phase2::telemetry::TelemetrySource;
use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, RotationPolicy, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetryPaths,
    TelemetrySurface, append_line_strict, sanitize_diagnostic_summary, serialize_event_bounded,
};

fn make_telem_source(root: &Path) -> TelemetrySource {
    let telem = root.join("telemetry");
    TelemetrySource {
        label: "test-store".to_owned(),
        paths: TelemetryPaths {
            cache_dir: root.to_path_buf(),
            telemetry_dir: telem.clone(),
            strict_dirs: vec![root.to_path_buf(), telem],
        },
    }
}

fn make_event(ts_ms: u64, saved: u64, summary: Option<&str>) -> TelemetryEvent {
    let ok = summary.is_none();
    TelemetryEvent {
        v: TELEMETRY_SCHEMA_VERSION,
        ts_ms,
        surface: TelemetrySurface::Mcp,
        tool: "batch_search".to_owned(),
        ws: "ws:0123456789ab".to_owned(),
        total_us: 1_500,
        verify_us: 0,
        batch_size: 3,
        round_trips_saved: 2,
        input_bytes: 120,
        raw_bytes: saved.saturating_mul(4).saturating_add(400),
        emitted_bytes: 400,
        spilled_bytes: 0,
        tokens_in: 30,
        tokens_out: 100,
        tokens_saved: saved,
        file_index_hits: 1,
        file_index_misses: 0,
        trigram_hits: 0,
        trigram_misses: 0,
        skeleton_hits: 0,
        skeleton_misses: 0,
        concurrency_saved_us: 1_000,
        wire_clamped: false,
        drift_recovered: 0,
        rollback_triggered: false,
        checks_failed: 0,
        ok,
        error_code: (!ok).then(|| "tool_error".to_owned()),
        error_summary: summary.map(sanitize_diagnostic_summary),
        dropped: 0,
        model: None,
        effort: None,
        session_key: None,
        root_session_key: None,
        trace_id: None,
        observed_tool: None,
        observed_surface: None,
        observed_outcome: None,
        source_index: 0,
        instance_id: None,
        sequence: None,
        request_key: None,
    }
}

static HTTP_REQUEST_SEQ: AtomicUsize = AtomicUsize::new(0);

/// Sends one `Connection: close` request and returns `(status line, head, body)`.
///
/// Errors name the failing stage (connect, write or read), the per-process
/// request number and the bytes that arrived before the failure, so a
/// connection reset shows which server path closed the socket.
fn http_request(
    addr: std::net::SocketAddr,
    method: &str,
    target: &str,
    extra_headers: &[(&str, &str)],
) -> Result<(String, String, String), Box<dyn std::error::Error>> {
    let seq = HTTP_REQUEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let started = Instant::now();
    let fail = |stage: &str, err: &std::io::Error, received: &[u8]| -> Box<dyn std::error::Error> {
        let shown = &received[..received.len().min(256)];
        format!(
            "http_request #{seq} {method} {target} to {addr}: {stage} failed after {:?}: \
             {err} (kind {:?}, os {:?}); {} response bytes received: {:?}",
            started.elapsed(),
            err.kind(),
            err.raw_os_error(),
            received.len(),
            String::from_utf8_lossy(shown),
        )
        .into()
    };
    let mut stream = TcpStream::connect(addr).map_err(|err| fail("connect", &err, &[]))?;
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(|err| fail("set_read_timeout", &err, &[]))?;
    let mut req = format!("{method} {target} HTTP/1.1\r\n");
    let has_host = extra_headers
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("host"));
    if !has_host {
        let _ = write!(req, "Host: 127.0.0.1:{}\r\n", addr.port());
    }
    for (k, v) in extra_headers {
        let _ = write!(req, "{k}: {v}\r\n");
    }
    req.push_str("Connection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .map_err(|err| fail("write", &err, &[]))?;
    let mut received = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&chunk[..n]),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => return Err(fail("read", &err, &received)),
        }
    }
    let raw = String::from_utf8(received)?;
    let (head, body) = raw.split_once("\r\n\r\n").unwrap_or((&raw, ""));
    let status = head.lines().next().unwrap_or("").to_owned();
    Ok((status, head.to_owned(), body.to_owned()))
}

#[path = "support/sse.rs"]
mod sse;
#[path = "support/urls.rs"]
mod urls;
use sse::read_next_sse_versions;
use urls::{ALLOWED_ISSUE_ORIGIN, assert_only_allowed_https_urls};

#[test]
#[should_panic(expected = "unexpected https:// URL")]
fn issue_url_check_rejects_suffix_inside_quotes() {
    let text = format!(r#"const url = "{ALLOWED_ISSUE_ORIGIN};wrong";"#);
    assert_only_allowed_https_urls(&text, "fixture", &[ALLOWED_ISSUE_ORIGIN]);
}

fn sha256_file(path: &Path) -> Result<String, Box<dyn std::error::Error>> {
    let bytes = fs::read(path)?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

#[test]
fn dashboard_health_identifies_service_and_default_window() -> Result<(), Box<dyn std::error::Error>>
{
    for (initial_window, reusable) in [
        (DashboardServerConfig::default().initial_window, true),
        (DashboardTimeWindow::default(), false),
        (
            DashboardTimeWindow {
                days: Some(7),
                until_ms: Some(1),
                since_ms: None,
            },
            false,
        ),
    ] {
        let mut server = DashboardServer::start(DashboardServerConfig {
            port: Some(0),
            initial_window,
            sources: DashboardDataSources {
                telemetry_sources: Some(Vec::new()),
                transcript_roots: Some(Vec::new()),
                telemetry_enabled: Some(true),
            },
            ..DashboardServerConfig::default()
        })?;
        let addr = server.addr();
        let (status, _, body) = http_request(addr, "GET", "/api/health", &[])?;
        assert!(status.contains("200"));
        let health: Value = serde_json::from_str(&body)?;
        assert_eq!(health["ok"], true);
        assert_eq!(health["service"], "agy-fast");
        assert_eq!(health["defaultWindow"], reusable);
        let (st_snap, _, _) = http_request(addr, "HEAD", "/api/snapshot", &[])?;
        assert!(st_snap.contains("200"), "/api/snapshot returned {st_snap}");
        for path in ["/api/events", "/api/unknown"] {
            let (st, _, _) = http_request(addr, "HEAD", path, &[])?;
            assert!(st.contains("404"), "{path} returned {st}");
        }
        server.shutdown();
    }
    Ok(())
}

#[test]
fn live_sse_pushes_new_telemetry_events_under_200ms() -> Result<(), Box<dyn std::error::Error>> {
    let telem_root = tempfile::tempdir()?;
    let brain_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow::default(),
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![src.clone()]),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 25,
    })?;
    assert!(server.addr().ip().is_loopback());

    let mut reader = sse::connect(server.addr())?;

    let (initial_ver, initial_bytes) = read_next_sse_versions(&mut reader)?;
    assert!(
        initial_bytes < 256,
        "expected compact SSE versions payload, got {initial_bytes} B"
    );
    let (status, _, body) = http_request(server.addr(), "GET", "/api/snapshot", &[])?;
    assert!(status.contains("200"), "unexpected status: {status}");
    let initial: DashboardSnapshot = serde_json::from_str(&body)?;
    assert_eq!(initial.telemetry.summary.calls, 0);

    // Every append must reach the client as a compact version tick; the 200 ms
    // budget applies to the fastest of 3. One sample also measured runner load:
    // it reached 224 and 311 ms in 2 of 2000 loaded Windows runs. A broken push
    // path (missed change, slow poll) is slow on every append.
    let mut last_tv = initial_ver.telemetry_version;
    let mut latencies = Vec::with_capacity(3);
    for k in 1..=3u64 {
        let ev = make_event(1_797_700_000_000 + k, 777, None);
        let line = serialize_event_bounded(&ev).ok_or("serialize failed")?;
        let started = Instant::now();
        assert!(append_line_strict(
            &src.paths,
            &line,
            RotationPolicy::default()
        ));
        let next_ver = loop {
            let (ver, bytes) = read_next_sse_versions(&mut reader)?;
            assert!(
                bytes < 256,
                "expected compact SSE versions payload, got {bytes} B"
            );
            let _ = (ver.transcript_version, ver.transcript_ready);
            if ver.telemetry_version > last_tv {
                break ver;
            }
        };
        latencies.push(started.elapsed());
        last_tv = next_ver.telemetry_version;
        let (st, _, snap_body) = http_request(server.addr(), "GET", "/api/snapshot", &[])?;
        assert!(st.contains("200"), "unexpected status: {st}");
        let updated: DashboardSnapshot = serde_json::from_str(&snap_body)?;
        assert_eq!(updated.telemetry.summary.calls, k);
        assert_eq!(updated.telemetry.summary.tokens_saved, 777 * k);
    }
    let fastest = latencies.iter().min().copied().unwrap_or(Duration::MAX);
    assert!(
        fastest < Duration::from_millis(200),
        "expected SSE update < 200ms, fastest of 3 was {}ms (all: {latencies:?})",
        fastest.as_millis()
    );
    server.shutdown();
    Ok(())
}

#[test]
fn security_headers_host_origin_checks_zero_urls_redaction_and_readonly()
-> Result<(), Box<dyn std::error::Error>> {
    let telem_root = tempfile::tempdir()?;
    let brain_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;

    let secret_body = "AbCdEfGhIjKlMnOpQrStUvWxYz123456";
    let leaked_input = format!(
        "Error at /Users/alice/private/app.rs with ghp_{secret_body} Bearer {secret_body} <script>alert(1)</script>"
    );
    let ev = make_event(1_797_700_000_000, 500, Some(&leaked_input));
    let events_path = src.paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME);
    fs::write(&events_path, format!("{}\n", serde_json::to_string(&ev)?))?;
    let tx_path = brain_root.path().join("transcript.jsonl");
    fs::write(
        &tx_path,
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T12:00:00Z",
            "input_tokens": 1000,
            "cache_read_tokens": 2000,
            "output_tokens": 100
        })
        .to_string(),
    )?;

    let before_ev_hash = sha256_file(&events_path)?;
    let before_tx_hash = sha256_file(&tx_path)?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow::default(),
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![src]),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 50,
    })?;
    let addr = server.addr();
    assert!(addr.ip().is_loopback());

    // Reject foreign Host, Origin, and cross-site Sec-Fetch-Site.
    let (st, _, _) = http_request(addr, "GET", "/", &[("Host", "evil.example:80")])?;
    assert!(st.contains("403"), "expected 403 for bad Host, got {st}");
    let (st, _, _) = http_request(addr, "GET", "/", &[("Origin", "https://evil.example")])?;
    assert!(st.contains("403"), "expected 403 for bad Origin, got {st}");
    let (st, _, _) = http_request(addr, "GET", "/", &[("Sec-Fetch-Site", "cross-site")])?;
    assert!(st.contains("403"), "expected 403 for cross-site, got {st}");
    let (st, _, _) = http_request(addr, "POST", "/api/snapshot", &[])?;
    assert!(st.contains("405"), "expected 405 for POST, got {st}");
    let (st, _, _) = http_request(addr, "GET", "/../../etc/passwd", &[])?;
    assert!(st.contains("404"), "expected 404 for traversal, got {st}");

    // Oversized header line without newline must fail with 431 within bounded read memory.
    {
        let mut s = TcpStream::connect(addr)?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        let big = "a".repeat(20_000);
        let payload = format!(
            "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nX-Big: {big}",
            addr.port()
        );
        let _ = s.write_all(payload.as_bytes());
        let mut resp = String::new();
        let _ = s.read_to_string(&mut resp);
        assert!(
            resp.starts_with("HTTP/1.1 431"),
            "expected 431 for oversized header line, got {:?}",
            resp.lines().next()
        );
    }

    for path in ["/", "/app.css", "/app.js", "/api/snapshot?sync=1"] {
        let (st, head, body) = http_request(addr, "GET", path, &[])?;
        assert!(st.contains("200"), "{path} returned {st}");
        let lower_head = head.to_ascii_lowercase();
        assert!(
            lower_head.contains("content-security-policy:"),
            "missing CSP on {path}"
        );
        assert!(
            lower_head.contains("x-content-type-options: nosniff"),
            "missing nosniff on {path}"
        );
        assert!(
            lower_head.contains("x-frame-options: deny"),
            "missing XFO on {path}"
        );
        assert!(
            lower_head.contains("referrer-policy: no-referrer"),
            "missing RP on {path}"
        );
        assert!(
            !body.contains("http://"),
            "unexpected http:// URL in {path}"
        );
        if path == "/app.js" {
            assert_only_allowed_https_urls(&body, path, &[ALLOWED_ISSUE_ORIGIN]);
        } else {
            assert_only_allowed_https_urls(&body, path, &[]);
        }
        assert!(!body.contains(secret_body), "secret leaked in {path}");
        assert!(
            !body.contains("/Users/alice/"),
            "raw user path leaked in {path}"
        );
        if path == "/api/snapshot?sync=1" {
            let snap: DashboardSnapshot = serde_json::from_str(&body)?;
            let rt = snap.runtime.ok_or("missing runtime metadata on snapshot")?;
            assert_eq!(rt.version, env!("CARGO_PKG_VERSION"));
            assert_eq!(rt.os, std::env::consts::OS);
            assert_eq!(rt.arch, std::env::consts::ARCH);
            assert_eq!(rt.repo, "PyModel/agy-fast-rs");
        }
    }
    for surf_q in [
        "/api/snapshot?sync=1&surface=mcp",
        "/api/snapshot?sync=1&surface=Desktop%202.0",
    ] {
        let (st, _, body) = http_request(addr, "GET", surf_q, &[])?;
        assert!(st.contains("200"), "{surf_q} returned {st}");
        let snap: DashboardSnapshot = serde_json::from_str(&body)?;
        assert!(snap.conservation.ok, "conservation failed for {surf_q}");
    }

    server.shutdown();
    assert_eq!(sha256_file(&events_path)?, before_ev_hash);
    assert_eq!(sha256_file(&tx_path)?, before_tx_hash);
    Ok(())
}

#[test]
fn warm_corpus_cache_refresh_completes_under_20ms() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let quiet_since = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(3600))
        .ok_or("clock before 1970")?;
    for i in 0..120usize {
        let sdir = dir.path().join(format!("sess-{i:03}"));
        fs::create_dir_all(&sdir)?;
        let line = json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T12:00:00Z",
            "input_tokens": 1000 + i,
            "cache_read_tokens": 5000,
            "output_tokens": 100
        });
        let path = sdir.join("transcript.jsonl");
        fs::write(&path, format!("{line}\n"))?;
        // A quiet corpus: the cache parses files modified within 2 s of a scan again.
        fs::File::options()
            .write(true)
            .open(&path)?
            .set_modified(quiet_since)?;
    }

    let mut cache = TranscriptCorpusCache::new();
    let roots = vec![dir.path().to_path_buf()];
    let cold_start = Instant::now();
    let cold = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
    let cold_ms = cold_start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(cold.sessions.len(), 120);
    assert_eq!(cold.progress.files_parsed, 120);
    assert_eq!(cold.progress.files_cached, 0);

    // The parse counters below prove the warm refresh re-parses nothing. The
    // timing budget applies to the fastest of 5 warm refreshes. A warm refresh
    // is 120 metadata calls, which cost far more on Windows (NTFS, Defender):
    // over 6000 loaded Windows CI runs the fastest of 5 reached 25 ms and the
    // cold refresh only 35-44 ms. Locally (macOS) warm is ~2.4 ms, cold ~12 ms.
    let warm_budget_ms = if cfg!(windows) { 40.0 } else { 20.0 };
    let mut warm_samples_ms = Vec::with_capacity(5);
    for _ in 0..5 {
        let warm_start = Instant::now();
        let warm = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
        warm_samples_ms.push(warm_start.elapsed().as_secs_f64() * 1000.0);
        assert_eq!(warm.sessions.len(), 120);
        assert_eq!(warm.progress.files_parsed, 0);
        assert_eq!(warm.progress.files_cached, 120);
        assert!(!warm.changed);
    }
    let warm_ms = warm_samples_ms
        .iter()
        .copied()
        .fold(f64::INFINITY, f64::min);
    assert!(
        warm_ms < warm_budget_ms,
        "expected warm cache refresh < {warm_budget_ms}ms for 120 files; best of 5 was \
         {warm_ms:.2}ms (samples {warm_samples_ms:.2?}, cold {cold_ms:.2}ms)"
    );

    // Mutate 1 file and verify incremental refresh only re-parses that 1 file.
    let target = dir.path().join("sess-000/transcript.jsonl");
    let extra = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "model": "gemini-pro",
        "created_at": "2026-12-19T12:01:00Z",
        "input_tokens": 2000,
        "cache_read_tokens": 6000,
        "output_tokens": 200
    });
    let mut existing = fs::read_to_string(&target)?;
    let _ = writeln!(existing, "{extra}");
    fs::write(&target, existing)?;

    let inc = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
    assert_eq!(inc.progress.files_parsed, 1);
    assert_eq!(inc.progress.files_cached, 119);
    assert!(inc.changed);
    Ok(())
}

/// A client still sending when the server rejects its request must receive the
/// rejection. Closing a socket with unread input sends RST, which throws away
/// the response already written (os error 10054 on Windows, 54/104 on Unix).
#[test]
fn early_rejection_reaches_a_client_that_is_still_sending() -> Result<(), Box<dyn std::error::Error>>
{
    let telem_root = tempfile::tempdir()?;
    let server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow::default(),
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![make_telem_source(telem_root.path())]),
            transcript_roots: Some(Vec::new()),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 50,
    })?;
    let addr = server.addr();
    for attempt in 0..20 {
        let stream = TcpStream::connect(addr)?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        let mut writer = stream.try_clone()?;
        let port = addr.port();
        let sender = std::thread::spawn(move || {
            let head = format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nX-Big: ");
            let _ = writer.write_all(head.as_bytes());
            let chunk = [b'a'; 4096];
            for _ in 0..64 {
                if writer.write_all(&chunk).is_err() {
                    break;
                }
            }
        });
        let mut reader = stream;
        let mut received = Vec::new();
        let read = reader.read_to_end(&mut received);
        let _ = sender.join();
        let text = String::from_utf8_lossy(&received);
        assert!(
            text.starts_with("HTTP/1.1 431"),
            "attempt {attempt}: expected the 431 response, got read result {read:?} \
             and {} bytes: {:?}",
            received.len(),
            text.lines().next()
        );
    }
    Ok(())
}

#[test]
fn offline_html_export_is_self_contained_escaped_and_zero_url()
-> Result<(), Box<dyn std::error::Error>> {
    let bin = env!("CARGO_BIN_EXE_agy-fast-mcp");
    let home = tempfile::tempdir()?;
    let cache = tempfile::tempdir()?;
    let telem_dir = cache.path().join("telemetry");
    fs::create_dir_all(&telem_dir)?;

    let xss = "</script><script>alert(1)</script> ghp_ZZZZZZZZZZZZZZZZZZZZZZZZZZ";
    let rejected = make_event(1_797_700_000_000, 42, Some(xss));
    let served = make_event(1_797_700_000_001, 123, None);
    fs::write(
        telem_dir.join(ACTIVE_SEGMENT_NAME),
        format!(
            "{}\n{}\n",
            serde_json::to_string(&rejected)?,
            serde_json::to_string(&served)?
        ),
    )?;

    let out_html = cache.path().join("report.html");
    let res = Command::new(bin)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env("AGY_FAST_TELEMETRY_DIR", &telem_dir)
        .env("AGY_FAST_TELEMETRY", "1")
        .env_remove("GEMINI_HOME")
        .env_remove("ANTIGRAVITY_APP_DATA_DIR")
        .args(["dashboard", "--export", &out_html.to_string_lossy()])
        .output()?;
    assert!(
        res.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let html = fs::read_to_string(&out_html)?;
    assert!(html.contains("<!doctype html>"));
    assert!(html.contains("default-src 'none'"));
    assert!(!html.contains("http://"));
    assert_only_allowed_https_urls(&html, "offline export HTML", &[ALLOWED_ISSUE_ORIGIN]);
    assert!(
        html.contains(r#"<dialog id="issue-dialog""#),
        "offline exported HTML must embed the issue report dialog"
    );
    assert!(!html.contains("ZZZZZZZZZZZZZZZZZZZZZZZZZZ"));
    assert!(
        !html.contains("</script><script>alert(1)"),
        "exported HTML must escape script tags inside embedded snapshot"
    );
    assert!(
        html.contains(".controls select,#btn-reset"),
        "offline exported HTML must disable filter selects and reset button"
    );
    assert!(
        !html.contains("filtOff"),
        "offline exported HTML must not retain partial-filter filtOff logic"
    );

    let marker = r#"<script id="agy-fast-snapshot" type="application/json">"#;
    let start = html.find(marker).ok_or("missing embedded snapshot")? + marker.len();
    let end = html[start..]
        .find("</script>")
        .ok_or("missing closing script")?
        + start;
    let snap: DashboardSnapshot = serde_json::from_str(&html[start..end])?;
    assert!(snap.conservation.ok);
    assert_eq!(snap.telemetry.summary.errors, 1);
    assert_eq!(snap.telemetry.summary.tokens_saved, 123);
    let rt = snap.runtime.ok_or("missing offline runtime metadata")?;
    assert_eq!(rt.version, env!("CARGO_PKG_VERSION"));
    assert_eq!(rt.repo, "PyModel/agy-fast-rs");
    let _ = Value::Null;
    Ok(())
}

#[cfg(unix)]
#[test]
fn transient_skipped_file_retried_and_telemetry_read_errors_reported()
-> Result<(), Box<dyn std::error::Error>> {
    use std::os::unix::fs::PermissionsExt;

    let brain_dir = tempfile::tempdir()?;
    let sess_dir = brain_dir.path().join("sess-perm");
    fs::create_dir_all(&sess_dir)?;
    let tx_path = sess_dir.join("transcript.jsonl");
    let tx_line = json!({
        "step_index": 0,
        "type": "PLANNER_RESPONSE",
        "model": "gemini-pro",
        "created_at": "2026-12-19T12:00:00Z",
        "input_tokens": 1200,
        "cache_read_tokens": 3000,
        "output_tokens": 150
    });
    fs::write(&tx_path, format!("{tx_line}\n"))?;
    fs::set_permissions(&tx_path, fs::Permissions::from_mode(0o000))?;

    let can_bypass = fs::File::open(&tx_path).is_ok();
    let mut cache = TranscriptCorpusCache::new();
    let roots = vec![brain_dir.path().to_path_buf()];
    if can_bypass {
        fs::set_permissions(&tx_path, fs::Permissions::from_mode(0o644))?;
    } else {
        let first = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
        assert_eq!(first.sessions.len(), 0);
        assert_eq!(first.skipped_files.len(), 1);
        assert!(first.changed);

        // Second refresh while still unreadable stays skipped without spurious change churn.
        let second = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
        assert_eq!(second.sessions.len(), 0);
        assert_eq!(second.skipped_files.len(), 1);
        assert!(!second.changed);

        // Restore permissions without altering file size or mtime; cache must retry and recover.
        fs::set_permissions(&tx_path, fs::Permissions::from_mode(0o644))?;
        let recovered = cache.refresh_corpus(&roots, DashboardTimeWindow::default(), None);
        assert_eq!(recovered.sessions.len(), 1);
        assert_eq!(recovered.skipped_files.len(), 0);
        assert!(recovered.changed);
    }

    // Telemetry segment open failure must surface in telemetryReadErrors.
    let telem_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;
    let seg_path = src.paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME);
    let ev = make_event(1_797_700_000_000, 100, None);
    fs::write(&seg_path, format!("{}\n", serde_json::to_string(&ev)?))?;
    fs::set_permissions(&seg_path, fs::Permissions::from_mode(0o000))?;
    let telem_bypass = fs::File::open(&seg_path).is_ok();
    if telem_bypass {
        fs::set_permissions(&seg_path, fs::Permissions::from_mode(0o644))?;
    } else {
        let mut server = DashboardServer::start(DashboardServerConfig {
            port: Some(0),
            initial_window: DashboardTimeWindow::default(),
            sources: DashboardDataSources {
                telemetry_sources: Some(vec![src]),
                transcript_roots: Some(vec![brain_dir.path().to_path_buf()]),
                telemetry_enabled: Some(true),
            },
            poll_interval_ms: 50,
        })?;
        let (st, _, body) = http_request(server.addr(), "GET", "/api/snapshot?sync=1", &[])?;
        server.shutdown();
        fs::set_permissions(&seg_path, fs::Permissions::from_mode(0o644))?;
        assert!(st.contains("200"), "unexpected status: {st}");
        let snap: DashboardSnapshot = serde_json::from_str(&body)?;
        assert!(
            snap.telemetry.telemetry_read_errors >= 1,
            "expected telemetryReadErrors >= 1, got {}",
            snap.telemetry.telemetry_read_errors
        );
        assert_eq!(snap.telemetry.sources[0].read_errors, 1);
    }
    Ok(())
}

#[test]
fn non_initial_cached_window_refreshes_and_window_cache_stays_bounded()
-> Result<(), Box<dyn std::error::Error>> {
    let telem_root = tempfile::tempdir()?;
    let brain_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;

    let sdir = brain_root.path().join("sess-watch");
    fs::create_dir_all(&sdir)?;
    let tx_path = sdir.join("transcript.jsonl");
    let step0 = json!({
        "step_index": 0,
        "type": "PLANNER_RESPONSE",
        "model": "gemini-pro",
        "created_at": "2026-12-19T12:00:00Z",
        "input_tokens": 1000,
        "cache_read_tokens": 0,
        "output_tokens": 50
    });
    fs::write(&tx_path, format!("{step0}\n"))?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: Some(1_797_638_400_000),
            until_ms: None,
            days: Some(7),
        },
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![src]),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 15,
    })?;
    let addr = server.addr();

    // Load a non-initial window (`since=2026-12-18`) and check initial totals.
    let q = "/api/snapshot?sync=1&since=2026-12-18T00:00:00Z";
    let (st, _, body1) = http_request(addr, "GET", q, &[])?;
    assert!(st.contains("200"), "unexpected status: {st}");
    let snap1: DashboardSnapshot = serde_json::from_str(&body1)?;
    assert_eq!(snap1.transcripts.totals.input_tokens, 1000);

    // Append a new step and wait for watcher poll to refresh the non-initial cached window.
    let step1 = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "model": "gemini-pro",
        "created_at": "2026-12-19T12:01:00Z",
        "input_tokens": 500,
        "cache_read_tokens": 0,
        "output_tokens": 25
    });
    fs::write(&tx_path, format!("{step0}\n{step1}\n"))?;

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut refreshed_tokens = 0u64;
    while Instant::now() < deadline {
        let (_, _, body2) = http_request(addr, "GET", q, &[])?;
        let snap2: DashboardSnapshot = serde_json::from_str(&body2)?;
        refreshed_tokens = snap2.transcripts.totals.input_tokens;
        if refreshed_tokens == 1500 {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        refreshed_tokens, 1500,
        "non-initial cached window must refresh after transcript change"
    );

    // Request more distinct windows than MAX_CACHED_WINDOWS (4) and ensure all still serve 200.
    for day in 10..=16 {
        let wq = format!("/api/snapshot?sync=1&since=2026-12-{day:02}T00:00:00Z");
        let (wst, _, wbody) = http_request(addr, "GET", &wq, &[])?;
        assert!(wst.contains("200"), "{wq} returned {wst}");
        let wsnap: DashboardSnapshot = serde_json::from_str(&wbody)?;
        assert!(wsnap.conservation.ok);
    }

    server.shutdown();
    Ok(())
}

#[test]
fn stale_default_relative_window_refreshes_on_explicit_days_query()
-> Result<(), Box<dyn std::error::Error>> {
    let telem_root = tempfile::tempdir()?;
    let brain_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;

    let now_ms = i64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?;
    let stale_since = now_ms - 9 * 86_400_000;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: Some(stale_since),
            until_ms: None,
            days: Some(7),
        },
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![src]),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 50,
    })?;
    let addr = server.addr();

    let (st, _, body) = http_request(addr, "GET", "/api/snapshot?sync=1&days=7", &[])?;
    assert!(st.contains("200"), "unexpected status: {st}");
    let snap: DashboardSnapshot = serde_json::from_str(&body)?;
    let got_since = snap.window.since_ms.ok_or("missing since_ms")?;
    let expected_since = now_ms - 7 * 86_400_000;
    assert!(
        got_since > stale_since + 86_400_000,
        "expected fresh 7-day bound, got stale {got_since} (stale={stale_since})"
    );
    assert!(
        (got_since - expected_since).abs() < 120_000,
        "expected since near {expected_since}, got {got_since}"
    );

    // Bare `/api/snapshot` without `?days=` must also resolve to the live rolling window
    // so startup and explicit `?days=7` viewers never diverge or ping-pong the shared slot.
    let (st_bare, _, body_bare) = http_request(addr, "GET", "/api/snapshot?sync=1", &[])?;
    assert!(st_bare.contains("200"), "unexpected status: {st_bare}");
    let snap_bare: DashboardSnapshot = serde_json::from_str(&body_bare)?;
    let got_bare_since = snap_bare.window.since_ms.ok_or("missing bare since_ms")?;
    assert!(
        (got_bare_since - got_since).abs() <= 60_000,
        "bare /api/snapshot ({got_bare_since}) must match ?days=7 ({got_since})"
    );

    server.shutdown();
    Ok(())
}

#[test]
fn concurrent_polling_never_poisons_cached_snapshot_on_refresh()
-> Result<(), Box<dyn std::error::Error>> {
    let telem_root = tempfile::tempdir()?;
    let brain_root = tempfile::tempdir()?;
    let src = make_telem_source(telem_root.path());
    fs::create_dir_all(&src.paths.telemetry_dir)?;

    let filler_count = 40u64;
    for i in 0..filler_count {
        let sdir = brain_root.path().join(format!("sess-filler-{i:02}"));
        fs::create_dir_all(&sdir)?;
        let line = json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T12:00:00Z",
            "input_tokens": 10,
            "cache_read_tokens": 0,
            "output_tokens": 1
        });
        fs::write(sdir.join("transcript.jsonl"), format!("{line}\n"))?;
    }

    let target_dir = brain_root.path().join("sess-target");
    fs::create_dir_all(&target_dir)?;
    let tx_path = target_dir.join("transcript.jsonl");
    let mut content = format!(
        "{}\n",
        json!({
            "step_index": 0,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": "2026-12-19T12:00:00Z",
            "input_tokens": 1000,
            "cache_read_tokens": 0,
            "output_tokens": 50
        })
    );
    fs::write(&tx_path, &content)?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: Some(1_797_638_400_000),
            until_ms: None,
            days: Some(7),
        },
        sources: DashboardDataSources {
            telemetry_sources: Some(vec![src]),
            transcript_roots: Some(vec![brain_root.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 15,
    })?;
    let addr = server.addr();

    let q = "/api/snapshot?sync=1&since=2026-12-18T00:00:00Z";
    let base_tokens = 1000 + filler_count * 10;
    let (st, _, body0) = http_request(addr, "GET", q, &[])?;
    assert!(st.contains("200"), "unexpected status: {st}");
    let snap0: DashboardSnapshot = serde_json::from_str(&body0)?;
    assert_eq!(snap0.transcripts.totals.input_tokens, base_tokens);

    let stop = Arc::new(AtomicBool::new(false));
    let mut readers = Vec::new();
    for _ in 0..2 {
        let stop_flag = Arc::clone(&stop);
        readers.push(std::thread::spawn(move || {
            while !stop_flag.load(Ordering::Acquire) {
                let _ = http_request(addr, "GET", q, &[]);
                std::thread::sleep(Duration::from_millis(2));
            }
        }));
    }

    let mut failure: Option<String> = None;
    for step in 1u64..=3 {
        let next = json!({
            "step_index": step,
            "type": "PLANNER_RESPONSE",
            "model": "gemini-pro",
            "created_at": format!("2026-12-19T12:{step:02}:00Z"),
            "input_tokens": 500,
            "cache_read_tokens": 0,
            "output_tokens": 25
        });
        let _ = writeln!(content, "{next}");
        fs::write(&tx_path, &content)?;

        let expected = base_tokens + step * 500;
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut observed = 0u64;
        while Instant::now() < deadline {
            if let Ok((_, _, body)) = http_request(addr, "GET", q, &[])
                && let Ok(snap) = serde_json::from_str::<DashboardSnapshot>(&body)
            {
                observed = snap.transcripts.totals.input_tokens;
                if observed == expected {
                    break;
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if observed != expected {
            failure = Some(format!(
                "cached snapshot poisoned or stale after write {step}: got {observed}, expected {expected}"
            ));
            break;
        }
    }

    stop.store(true, Ordering::Release);
    for handle in readers {
        let _ = handle.join();
    }
    server.shutdown();
    if let Some(msg) = failure {
        return Err(msg.into());
    }
    Ok(())
}
