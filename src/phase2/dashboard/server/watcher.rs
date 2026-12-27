//! Background watcher: polls telemetry stores and the shared transcript corpus cache,
//! publishing changed window snapshots to the shared dashboard state.

use std::fs;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant};

use crate::phase2::dashboard::corpus_cache::{system_now_ns, system_time_to_epoch_ns};
use crate::phase2::telemetry::TelemetrySource;
use crate::utils::telemetry::is_telemetry_segment_name;

use super::cache::{snap_from_refresh, window_snapshot_unchanged};
use super::{
    REDISCOVER_EVERY_TICKS, ScanProgress, SharedDashboardState, TRANSCRIPT_POLL_EVERY_TICKS,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TelemetryFingerprint {
    file_count: usize,
    total_bytes: u64,
    max_mtime_ns: Option<i128>,
}

pub(super) fn compute_telemetry_fingerprint(sources: &[TelemetrySource]) -> TelemetryFingerprint {
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut max_mtime_ns: Option<i128> = None;
    for src in sources {
        let dir = &src.paths.telemetry_dir;
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !is_telemetry_segment_name(&name) {
                continue;
            }
            let Ok(meta) = fs::metadata(entry.path()) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            file_count += 1;
            total_bytes = total_bytes.saturating_add(meta.len());
            let mtime = meta.modified().ok().map(system_time_to_epoch_ns);
            max_mtime_ns = max_mtime_ns.max(mtime);
        }
    }
    TelemetryFingerprint {
        file_count,
        total_bytes,
        max_mtime_ns,
    }
}

pub(super) fn run_watcher_loop(
    state: &SharedDashboardState,
    interval: Duration,
    mut last_fp: TelemetryFingerprint,
) {
    let mut sources = state.active_telemetry_sources();
    let rediscover_every = interval.saturating_mul(REDISCOVER_EVERY_TICKS);
    let transcript_every = interval.saturating_mul(TRANSCRIPT_POLL_EVERY_TICKS);
    let mut last_rediscover = Instant::now();
    let mut last_transcript = Instant::now();

    while !state.shutdown.load(Ordering::Acquire) {
        thread::sleep(interval);
        if state.shutdown.load(Ordering::Acquire) {
            break;
        }
        if last_rediscover.elapsed() >= rediscover_every {
            last_rediscover = Instant::now();
            if state.sources_cfg.telemetry_sources.is_none() {
                sources = state.active_telemetry_sources();
            }
        }
        let fp = compute_telemetry_fingerprint(&sources);
        if fp != last_fp {
            last_fp = fp;
            let (stores, ms) = state.read_telemetry_now();
            if let Ok(mut g) = state.telemetry_stores.write() {
                *g = stores;
            }
            if let Ok(mut g) = state.telemetry_ms.lock() {
                *g = ms;
            }
            state.telemetry_version.fetch_add(1, Ordering::AcqRel);
            state.bump_notify();
        }

        if last_transcript.elapsed() >= transcript_every
            && state.transcript_ready.load(Ordering::Acquire)
        {
            last_transcript = Instant::now();
            poll_transcripts_once(state);
        }
    }
}

fn poll_transcripts_once(state: &SharedDashboardState) {
    let active = state
        .windows
        .read()
        .ok()
        .map(|store| store.active_views())
        .unwrap_or_default();
    if active.is_empty() {
        return;
    }

    let query_windows: Vec<_> = active
        .iter()
        .map(|(_, snap)| (snap.window, snap.corpus_gen.load(Ordering::Relaxed)))
        .collect();

    let batch = {
        let Ok(mut corpus) = state.corpus.lock() else {
            return;
        };
        corpus.refresh_windows_batch(&state.transcript_roots, &query_windows, &system_now_ns)
    };

    let init_key = state.init_key;
    let mut updates = Vec::new();
    for ((key, prev_snap), maybe_result) in active.into_iter().zip(batch) {
        let Some((result, win_gen)) = maybe_result else {
            continue;
        };
        if window_snapshot_unchanged(&prev_snap, &result.sessions, &result.skipped_files) {
            prev_snap.corpus_gen.store(win_gen, Ordering::Relaxed);
            continue;
        }
        let prev_last_used = prev_snap.last_used.load(Ordering::Relaxed);
        let next_snap = snap_from_refresh(prev_snap.window, result, win_gen, prev_last_used);
        updates.push((key, prev_snap, next_snap));
    }

    if updates.is_empty() {
        return;
    }

    let mut applied_any = false;
    let mut init_progress: Option<ScanProgress> = None;
    if let Ok(mut store) = state.windows.write() {
        for (key, prev_snap, next_snap) in updates {
            let progress = if key == init_key {
                Some(next_snap.progress.clone())
            } else {
                None
            };
            if store.replace_if_current(key, &prev_snap, next_snap) {
                applied_any = true;
                if let Some(prog) = progress {
                    init_progress = Some(prog);
                }
            }
        }
    }

    if applied_any {
        if let Some(prog) = init_progress
            && let Ok(mut g) = state.scan_progress.write()
        {
            *g = prog;
        }
        state.publish_transcript_version();
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::phase2::telemetry::TelemetrySource;
    use crate::utils::telemetry::{
        ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, TelemetryPaths,
    };

    use super::compute_telemetry_fingerprint;

    #[test]
    fn fingerprint_tracks_both_streams_across_rotation_and_ignores_old_files() -> std::io::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let telem = dir.path().join("telemetry");
        fs::create_dir_all(&telem)?;
        let sources = vec![TelemetrySource {
            label: "test".to_owned(),
            paths: TelemetryPaths {
                cache_dir: dir.path().to_path_buf(),
                strict_dirs: vec![dir.path().to_path_buf(), telem.clone()],
                telemetry_dir: telem.clone(),
            },
        }];

        let initial = compute_telemetry_fingerprint(&sources);
        assert_eq!(initial.file_count, 0);
        for name in [
            "events.jsonl",
            "events.1700000000.abcdef.jsonl",
            "hook-attributions.jsonl",
            "hook-attributions.1700000000.abcdef.jsonl",
            ".rotate-hook-attr.lock",
        ] {
            fs::write(telem.join(name), b"{}\n")?;
        }
        assert_eq!(compute_telemetry_fingerprint(&sources), initial);

        for (active, rotated) in [
            (ACTIVE_SEGMENT_NAME, "v2-events.1700000000.abcdef.jsonl"),
            (
                HOOK_ATTRIBUTION_SEGMENT_NAME,
                "v2-hook-attributions.1700000000.abcdef.jsonl",
            ),
        ] {
            let before = compute_telemetry_fingerprint(&sources);
            fs::write(telem.join(active), b"{}\n")?;
            let written = compute_telemetry_fingerprint(&sources);
            assert_eq!(written.file_count, before.file_count + 1);
            fs::rename(telem.join(active), telem.join(rotated))?;
            fs::write(telem.join(active), b"{}\n")?;
            let after = compute_telemetry_fingerprint(&sources);
            assert_eq!(after.file_count, written.file_count + 1);
            assert_eq!(after.total_bytes, written.total_bytes + 3);
        }
        Ok(())
    }
}
