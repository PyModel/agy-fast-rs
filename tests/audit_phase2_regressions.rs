//! Regression tests for phase2 audit fixes:
//! - F2: concurrent `config.json` read-modify-write locking (`config.lock`)
//! - F12: single-pass `summarize_sources` counts (the quiet window of `corrupted_args_quiet_until`
//!   is not public, so `phase2::telemetry::decisions` tests it)
//! - F13: 6-bucket `build_usage_split_from_benches` equality with `merge_session_bench`
//! - F14: pre-canonicalized model filter & cached `primary_model_of`
//! - F20: streaming archive download temp-file cleanup on HTTP/SHA-256 errors
//! - F26b: prompt watcher shutdown via `notify_cv`
//! - F26e: incremental transcript tail-hash fidelity across <8 KiB / >8 KiB appends

#![forbid(unsafe_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use agy_fast::phase2::benchmark::{
    AnalyzedSession, ModelTransitionRecord, SessionBenchAccum, SessionKind, SubagentSpawnRecord,
    TurnTokenRecord, build_usage_split_from_benches, intern_model_str, merge_session_bench,
};
use agy_fast::phase2::dashboard::{
    DashboardDataSources, DashboardQueryFilter, DashboardServer, DashboardServerConfig,
    DashboardTimeWindow, ScanProgress, StageTimings, TranscriptCorpusCache, TranscriptStatus,
    build_dashboard_snapshot,
};
use agy_fast::phase2::native_update::candidate_release_archive_names;
use agy_fast::phase2::telemetry::{
    SourceEvents, TelemetryFilter, TelemetrySource, aggregate_events, merge_source_events,
    summarize_sources,
};
use agy_fast::phase2::updater::{
    EnvMap, HttpClient, HttpResponse, InstallKind, UpdateChannel, UpdateRunOptions,
    UpdateRunStatus, run_plugin_update, write_updater_config,
};
use agy_fast::utils::telemetry::attribution::model_matches_canonical;
use agy_fast::utils::telemetry::{
    ReadEventsResult, TELEMETRY_SCHEMA_VERSION, TelemetryEvent, TelemetryPaths, TelemetrySurface,
    canonical_model_label, model_matches_filter,
};

fn env_for_home(home: &std::path::Path) -> EnvMap {
    let mut env = EnvMap::new();
    let text = home.to_string_lossy().into_owned();
    env.insert("HOME".into(), text.clone());
    env.insert("USERPROFILE".into(), text);
    env
}

#[test]
fn f2_concurrent_write_updater_config_loses_zero_updates() -> Result<(), Box<dyn std::error::Error>>
{
    let home = tempfile::tempdir()?;
    let env = Arc::new(env_for_home(home.path()));
    let threads = 8usize;
    let rounds = 6usize;
    let barrier = Arc::new(Barrier::new(threads));

    let mut handles = Vec::with_capacity(threads);
    for tid in 0..threads {
        let env = Arc::clone(&env);
        let barrier = Arc::clone(&barrier);
        handles.push(thread::spawn(move || -> Result<(), String> {
            barrier.wait();
            for round in 0..rounds {
                let mut patch = Map::new();
                patch.insert(
                    format!("worker_{tid}_key_{round}"),
                    json!(tid * 100 + round),
                );
                let _ = write_updater_config(&patch, &env)?;
            }
            Ok(())
        }));
    }

    for h in handles {
        h.join().map_err(|_| "worker thread panicked")??;
    }

    let cfg_path = home.path().join(".gemini/cache/agy-fast/config.json");
    let raw = fs::read_to_string(&cfg_path)?;
    let parsed: Map<String, Value> = serde_json::from_str(&raw)?;
    for tid in 0..threads {
        for round in 0..rounds {
            let key = format!("worker_{tid}_key_{round}");
            let expected = u64::try_from(tid * 100 + round).unwrap_or(0);
            assert_eq!(
                parsed.get(&key).and_then(Value::as_u64),
                Some(expected),
                "lost update for key {key} in {parsed:?}"
            );
        }
    }
    Ok(())
}

#[test]
fn f2_config_lock_unusable_dir_fails_closed_without_modifying_config()
-> Result<(), Box<dyn std::error::Error>> {
    let home = tempfile::tempdir()?;
    let env = env_for_home(home.path());
    let mut initial = Map::new();
    initial.insert("channel".into(), json!("release"));
    let _ = write_updater_config(&initial, &env)?;

    let cache_dir = home.path().join(".gemini/cache/agy-fast");
    let lock_path = cache_dir.join("config.lock");
    if lock_path.exists() {
        fs::remove_file(&lock_path)?;
    }
    fs::create_dir(&lock_path)?;

    let mut patch = Map::new();
    patch.insert("channel".into(), json!("main"));
    let err = write_updater_config(&patch, &env)
        .err()
        .ok_or("expected unusable config.lock failure")?;
    assert!(err.contains("is not usable"), "{err}");

    let raw = fs::read_to_string(cache_dir.join("config.json"))?;
    let parsed: Map<String, Value> = serde_json::from_str(&raw)?;
    assert_eq!(
        parsed.get("channel").and_then(Value::as_str),
        Some("release")
    );
    Ok(())
}

#[test]
fn f12_summarize_sources_matches_aggregate_counts_for_unordered_events()
-> Result<(), Box<dyn std::error::Error>> {
    let make_ev = |ts_ms: u64,
                   surface: TelemetrySurface,
                   tool: &str,
                   ok: bool,
                   err: Option<&str>|
     -> serde_json::Result<TelemetryEvent> {
        let mut ev: TelemetryEvent = serde_json::from_value(json!({
            "v": TELEMETRY_SCHEMA_VERSION,
            "ts_ms": ts_ms,
            "surface": surface.as_str(),
            "tool": tool,
            "ok": ok,
            "total_us": 10,
            "ws": "ws:0123456789ab"
        }))?;
        ev.error_code = err.map(str::to_owned);
        Ok(ev)
    };

    let base_ts = 1_700_000_000_000u64;
    let mut events = vec![
        make_ev(base_ts, TelemetrySurface::Hook, "session_start", true, None)?,
        make_ev(
            base_ts + 1_000,
            TelemetrySurface::Mcp,
            "apply_edits",
            false,
            Some("corrupted_host_args"),
        )?,
        make_ev(
            base_ts + 2_000,
            TelemetrySurface::Cli,
            "batch_search",
            true,
            None,
        )?,
        make_ev(
            base_ts + 3_000,
            TelemetrySurface::Cli,
            "read_slices",
            false,
            Some("io_err"),
        )?,
    ];
    // Add 100 good MCP calls spanning > 24h after corruption, deliberately out of order.
    for i in (0..100u64).rev() {
        events.push(make_ev(
            base_ts + 1_000 + 1_000 + i * 900_000,
            TelemetrySurface::Mcp,
            "batch_search",
            true,
            None,
        )?);
    }

    let store = SourceEvents {
        source: TelemetrySource {
            label: "test".to_owned(),
            paths: TelemetryPaths {
                cache_dir: PathBuf::from("/tmp/cache"),
                strict_dirs: vec![],
                telemetry_dir: PathBuf::from("/tmp/cache/telemetry"),
            },
        },
        read: ReadEventsResult {
            events,
            files_read: 1,
            total_bytes: 4096,
            ..ReadEventsResult::default()
        },
    };

    let filter = TelemetryFilter::default();
    let summaries = summarize_sources(std::slice::from_ref(&store), &filter);
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].calls, 104);
    assert_eq!(summaries[0].errors, 2);
    assert_eq!(summaries[0].session_starts, 1);
    assert_eq!(summaries[0].mcp_calls, 101);
    assert_eq!(summaries[0].cli_calls, 2);

    let merged = merge_source_events(std::slice::from_ref(&store));
    assert!(merged.events.is_sorted_by_key(|ev| ev.ts_ms));
    let summary = aggregate_events(&merged, &filter);
    assert_eq!(summary.calls, 104);
    assert_eq!(summary.errors, 2);
    Ok(())
}

#[test]
fn f13_usage_split_six_bucket_matches_direct_merge_session_bench()
-> Result<(), Box<dyn std::error::Error>> {
    let make_acc = |kind: SessionKind, fast: u64, first_ctx: Option<f64>, thinking: Vec<f64>| {
        SessionBenchAccum {
            has_planner: true,
            kind,
            has_startup_snapshot: fast > 0,
            session_fast_calls: fast,
            llm_turns: 4,
            tool_turns: 3,
            single_tool_turns: 1,
            total_tool_calls: 6,
            total_logical_ops: 10 + fast * 2,
            agy_fast_logical_ops: fast * 3,
            active_time_sec: 12.5,
            llm_time_sec: 8.25,
            stream_wait_sec: 2.0,
            tool_exec_time_sec: 2.25,
            total_input_tokens: 1_000,
            total_cache_read_tokens: 5_000,
            total_output_tokens: 400,
            total_estimated_thinking_tokens: 250,
            timed_output_tokens: 400.0,
            agy_fast_tool_calls: [fast, 0, fast, 0, 0],
            context_sum: 24_000.0,
            context_count: 4,
            first_turn_context: first_ctx,
            over150k_count: 1,
            thinking_measured_turns: 2,
            empty_thinking_summary_turns: 1,
            estimated_thinking_samples: thinking,
            cache_hit_sum: 3.2,
            cache_hit_count: 4,
            turn_gaps_total: 3,
            turn_gaps_over60s: 1,
            ..SessionBenchAccum::default()
        }
    };

    let all = [
        make_acc(SessionKind::Main, 0, Some(10_000.0), vec![100.0, 300.0]),
        make_acc(
            SessionKind::Main,
            2,
            Some(20_000.0),
            vec![200.0, 200.0, 500.0],
        ),
        make_acc(SessionKind::Main, 4, Some(15_000.0), vec![150.0]),
        make_acc(SessionKind::Subagent, 0, Some(8_000.0), vec![50.0, 400.0]),
        make_acc(SessionKind::Subagent, 3, Some(12_000.0), vec![200.0]),
        make_acc(SessionKind::Swarm, 0, Some(30_000.0), vec![600.0, 700.0]),
        make_acc(SessionKind::Swarm, 5, Some(25_000.0), vec![250.0, 350.0]),
        make_acc(SessionKind::Swarm, 1, None, vec![]),
    ];
    let refs: Vec<&SessionBenchAccum> = all.iter().collect();
    let split = build_usage_split_from_benches(&refs);

    let direct = |kind: Option<SessionKind>, fast: Option<bool>| {
        let filtered: Vec<&SessionBenchAccum> = refs
            .iter()
            .copied()
            .filter(|a| {
                kind.is_none_or(|k| a.kind == k)
                    && fast.is_none_or(|f| (a.session_fast_calls > 0) == f)
            })
            .collect();
        merge_session_bench(&filtered)
    };

    // Every total is added in input order, so also the unrounded ratios are equal bit for bit.
    let assert_equiv =
        |actual: agy_fast::phase2::benchmark::BenchmarkMetrics,
         expected: agy_fast::phase2::benchmark::BenchmarkMetrics| {
            assert_eq!(
                actual.avg_cache_hit_rate.to_bits(),
                expected.avg_cache_hit_rate.to_bits()
            );
            assert_eq!(actual, expected);
        };

    assert_equiv(split.overall, direct(None, None));
    assert_equiv(split.with_agy_fast, direct(None, Some(true)));
    assert_equiv(split.without_agy_fast, direct(None, Some(false)));

    let by_kind = split.by_session_kind.ok_or("by_session_kind missing")?;
    assert_equiv(by_kind.main.overall, direct(Some(SessionKind::Main), None));
    assert_equiv(
        by_kind.main.with_agy_fast,
        direct(Some(SessionKind::Main), Some(true)),
    );
    assert_equiv(
        by_kind.main.without_agy_fast,
        direct(Some(SessionKind::Main), Some(false)),
    );
    assert_equiv(
        by_kind.subagent.overall,
        direct(Some(SessionKind::Subagent), None),
    );
    assert_equiv(
        by_kind.subagent.with_agy_fast,
        direct(Some(SessionKind::Subagent), Some(true)),
    );
    assert_equiv(
        by_kind.subagent.without_agy_fast,
        direct(Some(SessionKind::Subagent), Some(false)),
    );
    assert_equiv(
        by_kind.swarm.overall,
        direct(Some(SessionKind::Swarm), None),
    );
    assert_equiv(
        by_kind.swarm.with_agy_fast,
        direct(Some(SessionKind::Swarm), Some(true)),
    );
    assert_equiv(
        by_kind.swarm.without_agy_fast,
        direct(Some(SessionKind::Swarm), Some(false)),
    );
    Ok(())
}

#[test]
fn f14_precanonical_model_filter_and_cached_child_primary_model() {
    let filter_raw = "  Gemini-4-Neon-XHigh \t ";
    let canon = canonical_model_label(filter_raw);
    assert!(model_matches_canonical("gemini-4-neon-xhigh", &canon));
    assert!(model_matches_filter("GEMINI-4-NEON-XHIGH", filter_raw));
    assert!(!model_matches_canonical("gemini-4-neon-high", &canon));

    let make_turn = |model: &str, ts_ms: i64| TurnTokenRecord {
        ts_ms: Some(ts_ms),
        model: intern_model_str(model),
        input_tokens: 100,
        cache_read_tokens: 50,
        output_tokens: 25,
        estimated_thinking_tokens: 10,
        context_tokens: 150,
        agy_fast_calls: 1,
        agy_fast_logical_ops: 2,
        total_logical_ops: 2,
        cache_miss: false,
        agy_fast_tool_calls: [1, 0, 0, 0, 0],
        mid_turn_model_switch: false,
    };

    let child = AnalyzedSession {
        session_id: "child-1".to_owned(),
        surface: "CLI".to_owned(),
        kind: SessionKind::Subagent,
        uses_agy_fast: true,
        startup_model: Some("gemini-4-neon-high".to_owned()),
        first_ts_ms: Some(1_700_000_001_000),
        last_ts_ms: Some(1_700_000_002_000),
        bench: SessionBenchAccum {
            has_planner: true,
            kind: SessionKind::Subagent,
            session_fast_calls: 2,
            llm_turns: 2,
            total_input_tokens: 200,
            total_cache_read_tokens: 100,
            total_output_tokens: 50,
            ..SessionBenchAccum::default()
        },
        model_benches: vec![],
        turns: vec![
            make_turn("gemini-4-neon-high", 1_700_000_001_000),
            make_turn("gemini-4-neon-high", 1_700_000_002_000),
        ],
        spawns: vec![],
        model_transitions: vec![],
    };

    let parent = AnalyzedSession {
        session_id: "parent-1".to_owned(),
        surface: "CLI".to_owned(),
        kind: SessionKind::Main,
        uses_agy_fast: true,
        startup_model: Some("Gemini-4-Neon-XHigh".to_owned()),
        first_ts_ms: Some(1_700_000_000_000),
        last_ts_ms: Some(1_700_000_000_500),
        bench: SessionBenchAccum {
            has_planner: true,
            kind: SessionKind::Main,
            session_fast_calls: 2,
            llm_turns: 2,
            total_input_tokens: 200,
            total_cache_read_tokens: 100,
            total_output_tokens: 50,
            ..SessionBenchAccum::default()
        },
        model_benches: vec![],
        turns: vec![
            make_turn("Gemini-4-Neon-XHigh", 1_700_000_000_000),
            make_turn("Gemini-4-Neon-XHigh", 1_700_000_000_500),
        ],
        spawns: vec![
            SubagentSpawnRecord {
                tool: "invoke_subagent".to_owned(),
                target: "worker".to_owned(),
                requested_model: None,
                parent_active_model: "Gemini-4-Neon-XHigh".to_owned(),
                child_session_id: "child-1".to_owned(),
                parent_had_handoff_at_spawn: false,
                from_mid_turn_handoff: false,
                parent_max_effort_rank_at_spawn: None,
            },
            SubagentSpawnRecord {
                tool: "invoke_subagent".to_owned(),
                target: "worker".to_owned(),
                requested_model: None,
                parent_active_model: "gemini-4-neon-xhigh".to_owned(),
                child_session_id: "child-1".to_owned(),
                parent_had_handoff_at_spawn: false,
                from_mid_turn_handoff: false,
                parent_max_effort_rank_at_spawn: None,
            },
        ],
        model_transitions: vec![ModelTransitionRecord {
            from_model: "gemini-4-neon-high".to_owned(),
            to_model: "Gemini-4-Neon-XHigh".to_owned(),
            mid_turn_count: 1,
            manual_count: 0,
            cross_family: false,
        }],
    };

    let filter = DashboardQueryFilter {
        window: DashboardTimeWindow::default(),
        model: Some(filter_raw.to_owned()),
        ..DashboardQueryFilter::default()
    };
    let snap = build_dashboard_snapshot(
        &[],
        false,
        "",
        &[parent, child],
        &[],
        &filter,
        StageTimings::default(),
        TranscriptStatus::Ready,
        ScanProgress::default(),
    );
    assert!(snap.conservation.ok, "{:?}", snap.conservation.checks);
    assert_eq!(snap.transcripts.sessions.len(), 1);
    assert_eq!(snap.transcripts.subagent_inheritance.linked_spawns, 2);
    assert_eq!(
        snap.transcripts
            .subagent_inheritance
            .effort_downgraded_spawns,
        2
    );
    assert_eq!(snap.transcripts.orchestrator.top_transitions.len(), 1);
}

struct MockMismatchReleaseHttp {
    tag: String,
    archive_name: String,
    expected_sha: String,
    http_status: u16,
    bad_bytes: Vec<u8>,
    streamed: std::sync::atomic::AtomicBool,
}

impl HttpClient for MockMismatchReleaseHttp {
    fn get(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        if url.contains("/releases/latest") {
            let body = json!({
                "tag_name": self.tag,
                "html_url": format!("https://github.com/PyModel/agy-fast-rs/releases/tag/{}", self.tag),
            })
            .to_string();
            return Ok(HttpResponse { status: 200, body });
        }
        if url.ends_with("/sha256.sum") {
            return Ok(HttpResponse {
                status: 200,
                body: format!("{}  {}\n", self.expected_sha, self.archive_name),
            });
        }
        Ok(HttpResponse {
            status: 404,
            body: String::new(),
        })
    }

    fn download_to_writer(
        &self,
        url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
        max_bytes: usize,
        writer: &mut dyn std::io::Write,
    ) -> Result<(u16, String), String> {
        self.streamed
            .store(true, std::sync::atomic::Ordering::Release);
        if url.ends_with(&self.archive_name) {
            if self.http_status != 200 {
                return Ok((self.http_status, String::new()));
            }
            if self.bad_bytes.len() > max_bytes {
                return Err(format!(
                    "HTTP response body exceeds maximum allowed size ({max_bytes} bytes)"
                ));
            }
            let mut hasher = Sha256::new();
            for chunk in self.bad_bytes.chunks(5) {
                hasher.update(chunk);
                writer
                    .write_all(chunk)
                    .map_err(|e| format!("Failed to write downloaded body: {e}"))?;
            }
            return Ok((200, hex::encode(hasher.finalize())));
        }
        Ok((404, String::new()))
    }
}

fn dir_contains_name_recursive(dir: &Path, needle: &str) -> Result<bool, std::io::Error> {
    if !dir.exists() {
        return Ok(false);
    }
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        for entry in fs::read_dir(&cur)? {
            let entry = entry?;
            let name = entry.file_name();
            if name.to_string_lossy().contains(needle) {
                return Ok(true);
            }
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            }
        }
    }
    Ok(false)
}

#[test]
fn f20_failed_streaming_download_cleans_up_temp_file() -> Result<(), Box<dyn std::error::Error>> {
    let cands = candidate_release_archive_names();
    // A host without a release archive has nothing to download.
    let Some(&archive_name) = cands.first() else {
        if cfg!(any(target_os = "macos", target_os = "linux", windows)) {
            return Err("every host in CI has a release archive".into());
        }
        return Ok(());
    };
    for (http_status, expected_message) in [
        (200, "SHA-256 mismatch"),
        (503, "(HTTP 503)"),
        (404, "(HTTP 404)"),
    ] {
        failed_download_leaves_no_files(archive_name, http_status, expected_message)?;
    }
    Ok(())
}

fn failed_download_leaves_no_files(
    archive_name: &str,
    http_status: u16,
    expected_message: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("home");
    let plugin = home.join(".gemini/config/plugins/agy-fast");
    fs::create_dir_all(plugin.join("bin"))?;
    fs::write(
        plugin.join("plugin.json"),
        r#"{"name":"agy-fast","version":"0.1.0"}"#,
    )?;
    let bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    fs::write(plugin.join("bin").join(bin_name), b"stub")?;

    let env = env_for_home(&home);
    let client = MockMismatchReleaseHttp {
        tag: "v9.9.9".to_owned(),
        archive_name: archive_name.to_owned(),
        expected_sha: hex::encode(Sha256::digest(b"good archive bytes")),
        http_status,
        bad_bytes: b"corrupted archive bytes".to_vec(),
        streamed: std::sync::atomic::AtomicBool::new(false),
    };
    let res = run_plugin_update(&UpdateRunOptions {
        plugin_dir: plugin,
        channel: Some(UpdateChannel::Release),
        force: true,
        env: Some(&env),
        http_client: Some(&client),
        ..UpdateRunOptions::default()
    });
    assert!(
        client.streamed.load(std::sync::atomic::Ordering::Acquire),
        "expected updater to exercise streaming download_to_writer"
    );
    assert_eq!(res.status, UpdateRunStatus::Error);
    assert!(res.message.contains(expected_message), "{}", res.message);
    assert_eq!(res.install_kind, InstallKind::Copied);

    let cache_dir = home.join(".gemini/cache/agy-fast");
    assert!(
        !dir_contains_name_recursive(&cache_dir, "agy-archive")?,
        "temporary archive file should be cleaned up recursively on error"
    );
    assert!(
        !dir_contains_name_recursive(&cache_dir, "staging-native-")?,
        "temporary native staging directory should be cleaned up on error"
    );
    Ok(())
}

#[test]
fn f26b_watcher_shuts_down_promptly_on_long_poll_interval() -> Result<(), Box<dyn std::error::Error>>
{
    let tmp = tempfile::tempdir()?;
    let cfg = DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow::default(),
        sources: DashboardDataSources {
            telemetry_sources: Some(Vec::new()),
            transcript_roots: Some(vec![tmp.path().to_path_buf()]),
            telemetry_enabled: Some(false),
        },
        poll_interval_ms: 1_000,
    };
    let mut server = DashboardServer::start(cfg)?;
    // Usually long enough for the watcher to wait. The unit test of `wait_for_next_tick` covers a
    // shutdown at every moment.
    thread::sleep(Duration::from_millis(40));
    let start = Instant::now();
    server.shutdown();
    let elapsed = start.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "watcher shutdown took {elapsed:?} despite condvar wakeup (clamped poll interval is 1s)"
    );
    Ok(())
}

#[test]
fn f26e_incremental_fingerprint_tracks_appends_across_8k_boundary()
-> Result<(), Box<dyn std::error::Error>> {
    let tmp = tempfile::tempdir()?;
    let brain = tmp.path().join("brain");
    let sess = brain.join("sess-inc");
    fs::create_dir_all(&sess)?;
    let transcript = sess.join("transcript.jsonl");

    let make_line = |idx: usize, pad_len: usize| {
        let pad = "x".repeat(pad_len);
        format!(
            "{{\"step_index\":{idx},\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-high\",\
             \"created_at\":\"2026-12-20T12:00:{sec:02}Z\",\"input_tokens\":100,\
             \"cache_read_tokens\":50,\"output_tokens\":20,\"response\":\"{pad}\"}}\n",
            sec = idx % 60
        )
    };

    // 1. Start < 8 KiB
    let mut content = make_line(0, 500);
    fs::write(&transcript, &content)?;
    // Set mtime far enough in the past so the file is settled (`>= RACY_WINDOW`)
    let old_time = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(60))
        .ok_or("time underflow")?;
    let set_old_mtime = |p: &std::path::Path, secs_ago: u64| -> std::io::Result<()> {
        let t = std::time::SystemTime::now()
            .checked_sub(Duration::from_secs(secs_ago))
            .unwrap_or(old_time);
        fs::File::options().write(true).open(p)?.set_modified(t)
    };
    set_old_mtime(&transcript, 60)?;

    let mut cache = TranscriptCorpusCache::new();
    let r1 = cache.refresh_corpus(
        std::slice::from_ref(&brain),
        DashboardTimeWindow::default(),
        None,
    );
    assert_eq!(r1.sessions.len(), 1);
    assert_eq!(r1.sessions[0].turns.len(), 1);

    // 2. Append crossing 8 KiB boundary (> 8 KiB total)
    for i in 1..20 {
        content.push_str(&make_line(i, 600));
    }
    fs::write(&transcript, &content)?;
    set_old_mtime(&transcript, 50)?;
    let r2 = cache.refresh_corpus(
        std::slice::from_ref(&brain),
        DashboardTimeWindow::default(),
        None,
    );
    assert_eq!(r2.sessions[0].turns.len(), 20);
    let stats2 = cache.incremental_stats();
    assert!(
        stats2.incremental_hits >= 1,
        "expected incremental load crossing 8KiB: {stats2:?}"
    );

    // 3. Small append (< 8 KiB) on top of > 8 KiB file
    content.push_str(&make_line(20, 200));
    fs::write(&transcript, &content)?;
    set_old_mtime(&transcript, 40)?;
    let r3 = cache.refresh_corpus(
        std::slice::from_ref(&brain),
        DashboardTimeWindow::default(),
        None,
    );
    assert_eq!(r3.sessions[0].turns.len(), 21);
    let stats3 = cache.incremental_stats();
    assert!(
        stats3.incremental_hits > stats2.incremental_hits,
        "expected incremental load on small tail append: {stats2:?} -> {stats3:?}"
    );

    // 4. Large append (> 8 KiB) on top of > 8 KiB file
    for i in 21..40 {
        content.push_str(&make_line(i, 600));
    }
    fs::write(&transcript, &content)?;
    set_old_mtime(&transcript, 30)?;
    let r4 = cache.refresh_corpus(
        std::slice::from_ref(&brain),
        DashboardTimeWindow::default(),
        None,
    );
    assert_eq!(r4.sessions[0].turns.len(), 40);
    let stats4 = cache.incremental_stats();
    assert!(
        stats4.incremental_hits > stats3.incremental_hits,
        "expected incremental load on large tail append: {stats3:?} -> {stats4:?}"
    );

    // 5. Final small append to prove hash computed after large append verifies cleanly
    content.push_str(&make_line(40, 100));
    fs::write(&transcript, &content)?;
    set_old_mtime(&transcript, 20)?;
    let r5 = cache.refresh_corpus(
        std::slice::from_ref(&brain),
        DashboardTimeWindow::default(),
        None,
    );
    assert_eq!(r5.sessions[0].turns.len(), 41);
    let stats5 = cache.incremental_stats();
    assert!(
        stats5.incremental_hits > stats4.incremental_hits,
        "expected incremental load after large append hash update: {stats4:?} -> {stats5:?}"
    );
    Ok(())
}

#[test]
fn f13_usage_split_float_totals_match_input_order_merge() {
    // In input order 2^53 absorbs every later `+ 1.0`. A per-bucket `1.0 + 1.0` subtotal is not
    // absorbed, so adding bucket subtotals reports a different total than the ordered merge.
    let acc = |kind: SessionKind, active_time_sec: f64| SessionBenchAccum {
        has_planner: true,
        kind,
        active_time_sec,
        ..SessionBenchAccum::default()
    };
    let all = [
        acc(SessionKind::Main, 9_007_199_254_740_992.0),
        acc(SessionKind::Subagent, 1.0),
        acc(SessionKind::Subagent, 1.0),
        acc(SessionKind::Swarm, 1.0),
    ];
    let refs: Vec<&SessionBenchAccum> = all.iter().collect();
    let split = build_usage_split_from_benches(&refs);
    let ordered = merge_session_bench(&refs);
    assert_eq!(
        split.overall.active_time_sec.to_bits(),
        ordered.active_time_sec.to_bits(),
        "overall {} vs ordered {}",
        split.overall.active_time_sec,
        ordered.active_time_sec
    );
    assert_eq!(split.overall, ordered);
    assert_eq!(split.without_agy_fast, ordered);
}
