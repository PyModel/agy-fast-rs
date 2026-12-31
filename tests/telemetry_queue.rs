//! A burst of calls while the store is locked. This file is its own test binary, because the writer
//! and its counts belong to the whole process.

#![cfg(unix)]

use std::fs;
use std::time::Duration;

use agy_fast::utils::telemetry::{
    ACTIVE_SEGMENT_NAME, CallStats, RotationPolicy, TelemetryPaths, TelemetrySurface,
    append_line_strict, build_event, enqueue_mcp_event, flush_background, read_events,
    serialize_event_bounded,
};
use rustix::fs::{FlockOperation, flock};

#[test]
fn every_call_of_a_burst_is_stored_or_counted() -> Result<(), Box<dyn std::error::Error>> {
    // More than the queue (512) and the retry list (256) can hold.
    const CALLS: u64 = 2_000;

    let tmp = tempfile::tempdir()?;
    let cache_dir = fs::canonicalize(tmp.path())?;
    let paths = TelemetryPaths {
        telemetry_dir: cache_dir.join("telemetry"),
        strict_dirs: vec![cache_dir.clone(), cache_dir.join("telemetry")],
        cache_dir,
    };
    let event = build_event(
        TelemetrySurface::Mcp,
        "batch_search",
        tmp.path(),
        1_000,
        1,
        0,
        10,
        "",
        false,
        &CallStats::default(),
    );
    // Make the store, then lock it.
    let line = serialize_event_bounded(&event).ok_or("no line")?;
    assert!(append_line_strict(&paths, &line, RotationPolicy::default()));
    fs::remove_file(paths.telemetry_dir.join(ACTIVE_SEGMENT_NAME))?;
    let lock = fs::File::create(paths.telemetry_dir.join(".rotate.lock"))?;
    flock(&lock, FlockOperation::LockExclusive)?;
    for _ in 0..CALLS {
        enqueue_mcp_event(event.clone(), paths.clone());
    }
    drop(lock);
    // The next event carries what the queue refused last.
    flush_background(Duration::from_secs(20));
    enqueue_mcp_event(event, paths.clone());
    flush_background(Duration::from_secs(20));

    let stored = read_events(&paths).events;
    let dropped: u64 = stored.iter().map(|event| event.dropped).sum();
    assert!(dropped > 0, "the burst did not fill the queue");
    assert_eq!(u64::try_from(stored.len())? + dropped, CALLS + 1);
    Ok(())
}
