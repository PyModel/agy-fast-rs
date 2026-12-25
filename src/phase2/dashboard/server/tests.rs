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
fn startup_scan_and_secondary_window_share_single_incremental_cache()
-> Result<(), Box<dyn std::error::Error>> {
    let brain = tempfile::tempdir()?;
    let sess = brain.path().join("sess-shared-inc");
    std::fs::create_dir_all(&sess)?;
    let tx = sess.join("transcript.jsonl");
    std::fs::write(
        &tx,
        concat!(
            "{\"step_index\":0,\"type\":\"PLANNER_RESPONSE\",\"model\":\"gemini-4-neon-xhigh\",",
            "\"created_at\":\"2026-12-25T10:00:00.000Z\",\"input_tokens\":500,",
            "\"cache_read_tokens\":1000,\"output_tokens\":25}\n"
        ),
    )?;
    // Set mtime past the 2 s RACY_WINDOW (still well inside the 15 min active window) so the
    // startup scan produces a settled incremental state reusable by the secondary window.
    let settled_active_mtime = std::time::SystemTime::now()
        .checked_sub(Duration::from_secs(10))
        .ok_or("system clock before UNIX_EPOCH")?;
    std::fs::File::options()
        .write(true)
        .open(&tx)?
        .set_modified(settled_active_mtime)?;

    let mut server = DashboardServer::start(DashboardServerConfig {
        port: Some(0),
        initial_window: DashboardTimeWindow {
            since_ms: None,
            until_ms: None,
            days: None,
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

    // Load a secondary window; it must reuse the shared IncrementalTranscriptCache rather than
    // populating orphaned per-window incremental caches.
    let secondary = DashboardQueryFilter {
        window: DashboardTimeWindow {
            since_ms: Some(1_700_000_000_000),
            until_ms: None,
            days: Some(7),
        },
        ..DashboardQueryFilter::default()
    };
    let _ = server.state.build_snapshot_json(&secondary, true)?;

    {
        let pool = server
            .state
            .corpus_caches
            .lock()
            .map_err(|_| "corpus_caches mutex poisoned")?;
        assert_eq!(pool.windows.len(), 2);
        for (_, entry) in &pool.windows {
            assert_eq!(
                entry.cache.incremental_stats(),
                crate::phase2::benchmark::IncrementalParseStats::default(),
                "per-window cache must not hold orphaned incremental state when server shares one pool"
            );
        }
        assert!(
            pool.incremental.stats().full_parses == 1
                && pool.incremental.stats().incremental_hits >= 1,
            "startup scan must seed shared incremental cache and secondary window must hit it: {:?}",
            pool.incremental.stats()
        );
    }
    server.shutdown();
    Ok(())
}
