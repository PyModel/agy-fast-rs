use std::fs::{self, File};
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;

#[test]
fn s5_multi_window_json_cache_hits_without_evicting_other_windows()
-> Result<(), Box<dyn std::error::Error>> {
    let brain = tempfile::tempdir()?;
    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: Some(1_700_000_000_000),
            until_ms: None,
            days: Some(7),
        },
        sources: DashboardDataSources {
            telemetry_sources: Some(Vec::new()),
            transcript_roots: Some(vec![brain.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 500,
    })?;

    let deadline = Instant::now() + Duration::from_secs(2);
    while !server.state.transcript_ready.load(Ordering::Acquire) && Instant::now() < deadline {
        let seq = server.state.current_notify_seq();
        let _ = server.state.wait_for_change(seq, Duration::from_millis(50));
    }
    assert!(server.state.transcript_ready.load(Ordering::Acquire));

    let mk_filter = |since_ms, days| DashboardQueryFilter {
        window: DashboardTimeWindow {
            since_ms: Some(since_ms),
            until_ms: None,
            days: Some(days),
        },
        ..DashboardQueryFilter::default()
    };
    let filter_7d = mk_filter(1_700_000_000_000, 7);
    let filter_1d = mk_filter(1_700_500_000_000, 1);

    let _ = server.state.build_snapshot_json(&filter_7d, true)?;
    let hits_after_first = server.state.json_cache_hits.load(Ordering::Relaxed);
    let trv_before = server.state.transcript_version.load(Ordering::Acquire);
    let _ = server.state.build_snapshot_json(&filter_1d, true)?;
    assert_eq!(
        server.state.transcript_version.load(Ordering::Acquire),
        trv_before,
        "cold-loading a second window must not invalidate already-cached windows"
    );
    let _ = server.state.build_snapshot_json(&filter_7d, true)?;
    let _ = server.state.build_snapshot_json(&filter_1d, true)?;
    assert_eq!(
        server.state.json_cache_hits.load(Ordering::Relaxed),
        hits_after_first + 2,
        "both 7d and 1d windows must remain cached without thrashing"
    );
    server.shutdown();
    Ok(())
}

#[test]
fn d1_relative_days_minute_rollover_reuses_slot_without_eviction_or_cold_rescan()
-> Result<(), Box<dyn std::error::Error>> {
    let brain = tempfile::tempdir()?;
    let quiet = SystemTime::now()
        .checked_sub(Duration::from_secs(30))
        .unwrap_or(UNIX_EPOCH);
    let write_sess = |name: &str, body: &str| -> std::io::Result<()> {
        let sdir = brain.path().join(name);
        fs::create_dir_all(&sdir)?;
        let p = sdir.join("transcript.jsonl");
        fs::write(&p, body)?;
        File::options().write(true).open(&p)?.set_modified(quiet)
    };

    // t0 = 2026-12-19T12:00:00Z (1_797_681_600_000 ms)
    let t0 = 1_797_681_600_000_i64;
    write_sess(
        "sess-old",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-18T12:00:00Z\",\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":10}\n",
    )?;
    write_sess(
        "sess-straddle",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-19T12:01:30Z\",\"input_tokens\":200,\"cache_read_tokens\":0,\"output_tokens\":20}\n\
         {\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",\
         \"created_at\":\"2026-12-19T12:05:00Z\",\"input_tokens\":300,\"cache_read_tokens\":0,\"output_tokens\":30}\n",
    )?;
    write_sess(
        "sess-recent",
        "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-hydrogen-high\",\
         \"created_at\":\"2026-12-19T12:10:00Z\",\"input_tokens\":400,\"cache_read_tokens\":0,\"output_tokens\":40}\n",
    )?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: Some(t0),
            until_ms: None,
            days: Some(7),
        },
        sources: DashboardDataSources {
            telemetry_sources: Some(Vec::new()),
            transcript_roots: Some(vec![brain.path().to_path_buf()]),
            telemetry_enabled: Some(true),
        },
        poll_interval_ms: 500,
    })?;

    let deadline = Instant::now() + Duration::from_secs(2);
    while !server.state.transcript_ready.load(Ordering::Acquire) && Instant::now() < deadline {
        let seq = server.state.current_notify_seq();
        let _ = server.state.wait_for_change(seq, Duration::from_millis(50));
    }
    assert!(server.state.transcript_ready.load(Ordering::Acquire));

    let mk_days = |since_ms, days| DashboardQueryFilter {
        window: DashboardTimeWindow {
            since_ms: Some(since_ms),
            until_ms: None,
            days: Some(days),
        },
        ..DashboardQueryFilter::default()
    };
    let filter_all = DashboardQueryFilter {
        window: DashboardTimeWindow::default(),
        ..DashboardQueryFilter::default()
    };

    // Fill all 4 MAX_CACHED_WINDOWS slots: 7d (init), 1d, 30d, all.
    let _ = server.state.build_snapshot_json(&mk_days(t0, 1), false)?;
    let _ = server.state.build_snapshot_json(&mk_days(t0, 30), false)?;
    let _ = server.state.build_snapshot_json(&filter_all, false)?;
    assert_eq!(
        server.state.corpus_caches.lock().map_or(0, |g| g.len()),
        MAX_CACHED_WINDOWS
    );

    let trv_before = server.state.transcript_version.load(Ordering::Acquire);
    let notify_before = server.state.current_notify_seq();
    // Minute rollover (+60s): no session straddles [t0, t0+60s].
    // Must reuse the 7d slot, hit cache for all 3 files, NOT evict sibling windows,
    // NOT bump transcript_version or notify SSE waiters, and emit fresh window.sinceMs.
    let f7_min1 = mk_days(t0 + 60_000, 7);
    let json_min1 = server.state.build_snapshot_json(&f7_min1, false)?;
    let snap_min1: DashboardSnapshot = serde_json::from_str(&json_min1)?;
    assert_eq!(snap_min1.window.since_ms, Some(t0 + 60_000));
    assert_eq!(snap_min1.scan_progress.files_cached, 3);
    assert_eq!(snap_min1.scan_progress.files_parsed, 0);
    assert_eq!(
        server.state.transcript_version.load(Ordering::Acquire),
        trv_before,
        "no-op rolling minute rollover must not bump transcript_version or evict sibling slots"
    );
    assert_eq!(
        server.state.current_notify_seq(),
        notify_before,
        "no-op rolling minute rollover must keep SSE subscribers silent"
    );
    assert_eq!(
        server.state.corpus_caches.lock().map_or(0, |g| g.len()),
        MAX_CACHED_WINDOWS
    );

    // Repeat within the same minute must hit cached_unfiltered_json.
    let hits_before = server.state.json_cache_hits.load(Ordering::Relaxed);
    let _ = server.state.build_snapshot_json(&f7_min1, false)?;
    assert_eq!(
        server.state.json_cache_hits.load(Ordering::Relaxed),
        hits_before + 1
    );

    // Minute rollover (+120s): passes sess-straddle's first turn (12:01:30Z).
    // Must reuse cache for sess-old and sess-recent, re-parse ONLY sess-straddle,
    // update token totals accurately, wake SSE subscribers, and keep all 4 windows cached.
    let f7_min2 = mk_days(t0 + 120_000, 7);
    let json_min2 = server.state.build_snapshot_json(&f7_min2, false)?;
    let snap_min2: DashboardSnapshot = serde_json::from_str(&json_min2)?;
    assert_eq!(snap_min2.window.since_ms, Some(t0 + 120_000));
    assert_eq!(snap_min2.scan_progress.files_cached, 2);
    assert_eq!(snap_min2.scan_progress.files_parsed, 1);
    assert_eq!(snap_min2.transcripts.totals.input_tokens, 700);
    assert!(snap_min2.conservation.ok && snap_min2.conservation.drift_count == 0);
    assert_eq!(
        server.state.transcript_version.load(Ordering::Acquire),
        trv_before + 1
    );
    assert!(
        server.state.current_notify_seq() > notify_before,
        "changed shared-slot refresh must notify SSE subscribers"
    );
    assert_eq!(
        server.state.corpus_caches.lock().map_or(0, |g| g.len()),
        MAX_CACHED_WINDOWS
    );

    server.shutdown();
    Ok(())
}
