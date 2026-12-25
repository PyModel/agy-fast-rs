//! Background watcher: polls telemetry stores and transcript corpora and
//! publishes changed snapshots to the shared dashboard state.

use std::fs;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::phase2::benchmark::TickParsedCache;
use crate::phase2::dashboard::corpus_cache::{
    CorpusDiscoveryCache, SharedRefreshCaches, system_now_ns,
};
use crate::phase2::telemetry::TelemetrySource;
use crate::utils::telemetry::is_telemetry_segment_name;

use super::{
    CachedWindowSnapshot, CorpusCachePool, REDISCOVER_EVERY_TICKS, ScanProgress,
    SharedDashboardState, TRANSCRIPT_POLL_EVERY_TICKS, WindowKey, snap_from_refresh, upsert_window,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct TelemetryFingerprint {
    file_count: usize,
    total_bytes: u64,
    max_mtime_ns: u128,
}

pub(super) fn compute_telemetry_fingerprint(sources: &[TelemetrySource]) -> TelemetryFingerprint {
    let mut file_count = 0usize;
    let mut total_bytes = 0u64;
    let mut max_mtime_ns = 0u128;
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
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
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
    let mut discovery_cache = CorpusDiscoveryCache::default();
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
            if let Ok(mut pool) = state.corpus_caches.lock() {
                let CorpusCachePool {
                    windows: caches,
                    incremental: incremental_cache,
                } = &mut *pool;
                let init_key = (state.initial_window.since_ms, state.initial_window.until_ms);
                let mut discovered =
                    discovery_cache.discover(&state.transcript_roots, system_now_ns());
                let mut updates: Vec<(WindowKey, Arc<CachedWindowSnapshot>)> = Vec::new();
                let mut init_progress: Option<ScanProgress> = None;
                let mut pass1_changed: Vec<WindowKey> = Vec::new();
                let mut any_stale = false;
                let mut tick_cache = TickParsedCache::default();
                for (key, entry) in caches.iter_mut() {
                    let (result, needs_rescan) = entry.cache.refresh_from_discovered_shared(
                        &discovered,
                        entry.window,
                        None,
                        false,
                        &system_now_ns,
                        Some(SharedRefreshCaches {
                            incremental: incremental_cache,
                            tick: Some(&mut tick_cache),
                        }),
                    );
                    any_stale |= needs_rescan;
                    if result.changed {
                        pass1_changed.push(*key);
                        if *key == init_key {
                            init_progress = Some(result.progress.clone());
                        }
                        updates.push((
                            *key,
                            snap_from_refresh(result, Arc::clone(&entry.last_used)),
                        ));
                    }
                }
                if any_stale {
                    discovery_cache.invalidate();
                    tick_cache.clear();
                    discovered = discovery_cache.discover(&state.transcript_roots, system_now_ns());
                    updates.clear();
                    init_progress = None;
                    for (key, entry) in caches.iter_mut() {
                        let had_pass1 = pass1_changed.contains(key);
                        let (result, _) = entry.cache.refresh_from_discovered_shared(
                            &discovered,
                            entry.window,
                            None,
                            had_pass1,
                            &system_now_ns,
                            Some(SharedRefreshCaches {
                                incremental: incremental_cache,
                                tick: Some(&mut tick_cache),
                            }),
                        );
                        if result.changed || had_pass1 {
                            if *key == init_key {
                                init_progress = Some(result.progress.clone());
                            }
                            updates.push((
                                *key,
                                snap_from_refresh(result, Arc::clone(&entry.last_used)),
                            ));
                        }
                    }
                }
                drop(tick_cache);
                incremental_cache.evict_idle();
                if !updates.is_empty() {
                    if let Ok(mut list) = state.windows.write() {
                        for (key, snap) in updates {
                            upsert_window(&mut list, key, snap);
                        }
                    }
                    if let Some(prog) = init_progress
                        && let Ok(mut g) = state.scan_progress.write()
                    {
                        *g = prog;
                    }
                    state.transcript_version.fetch_add(1, Ordering::AcqRel);
                    state.bump_notify();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use crate::phase2::telemetry::TelemetrySource;
    use crate::utils::telemetry::{HOOK_ATTRIBUTION_SEGMENT_NAME, TelemetryPaths};

    use super::compute_telemetry_fingerprint;

    #[test]
    fn telemetry_fingerprint_tracks_hook_attribution_segments_and_ignores_locks()
    -> std::io::Result<()> {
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

        let fp0 = compute_telemetry_fingerprint(&sources);
        assert_eq!(fp0.file_count, 0);

        fs::write(telem.join(".rotate-hook-attr.lock"), b"")?;
        assert_eq!(compute_telemetry_fingerprint(&sources), fp0);

        fs::write(telem.join(HOOK_ATTRIBUTION_SEGMENT_NAME), b"{}\n")?;
        let fp1 = compute_telemetry_fingerprint(&sources);
        assert_ne!(fp1, fp0);
        assert_eq!(fp1.file_count, 1);

        fs::write(
            telem.join("hook-attributions.1700000000.abcdef.jsonl"),
            b"{}\n",
        )?;
        let fp2 = compute_telemetry_fingerprint(&sources);
        assert_ne!(fp2, fp1);
        assert_eq!(fp2.file_count, 2);
        Ok(())
    }
}
