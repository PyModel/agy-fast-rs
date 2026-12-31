//! Background watcher: polls telemetry stores and the shared transcript corpus cache,
//! publishing changed window snapshots to the shared dashboard state.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::phase2::dashboard::corpus_cache::system_now_ns;
use crate::phase2::telemetry::TelemetrySource;
use crate::utils::telemetry::connections::ConnectionSummary;
use crate::utils::telemetry::storage::{StoreFingerprint, store_fingerprint};

use super::cache::{snap_from_refresh, window_snapshot_unchanged};
use super::{
    REDISCOVER_EVERY_TICKS, ScanProgress, SharedDashboardState, TRANSCRIPT_POLL_EVERY_TICKS,
};

pub(super) fn compute_telemetry_fingerprint(sources: &[TelemetrySource]) -> Vec<StoreFingerprint> {
    sources
        .iter()
        .map(|source| store_fingerprint(&source.paths))
        .collect()
}

/// Waits up to `interval` on `cv` so shutdown wakes the watcher immediately while
/// ignoring unrelated SSE notifications until the tick deadline elapses.
fn wait_for_next_tick(
    lock: &Mutex<u64>,
    cv: &Condvar,
    shutdown: &AtomicBool,
    interval: Duration,
) -> bool {
    let deadline = Instant::now() + interval;
    let Ok(mut guard) = lock.lock() else {
        thread::sleep(interval);
        return !shutdown.load(Ordering::Acquire);
    };
    loop {
        if shutdown.load(Ordering::Acquire) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return true;
        }
        // The deadline decides, because a timed wait can end a little early on Windows.
        (guard, _) = cv
            .wait_timeout(guard, remaining)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// How long the transcripts rest after a panic. One that always panics must not cost a full scan on
/// every poll.
const REST_AFTER_PANIC: Duration = Duration::from_secs(60);

/// What the watcher remembers between ticks.
struct Watch {
    sources: Vec<TelemetrySource>,
    last_fp: Vec<StoreFingerprint>,
    last_rediscover: Instant,
    last_transcript: Instant,
}

pub(super) fn run_watcher_loop(
    state: &SharedDashboardState,
    interval: Duration,
    last_fp: Vec<StoreFingerprint>,
) {
    let mut watch = Watch {
        sources: state.active_telemetry_sources(),
        last_fp,
        last_rediscover: Instant::now(),
        last_transcript: Instant::now(),
    };
    while wait_for_next_tick(
        &state.notify_lock,
        &state.notify_cv,
        &state.shutdown,
        interval,
    ) {
        // Without this, one panic ends the live updates, and the page looks like an idle one.
        if catch_unwind(AssertUnwindSafe(|| watch.tick(state, interval))).is_err() {
            watch.last_transcript = Instant::now() + REST_AFTER_PANIC;
        }
    }
}

impl Watch {
    /// Each step notes that it ran before it starts, so a panic does not repeat on every tick.
    fn tick(&mut self, state: &SharedDashboardState, interval: Duration) {
        let rediscover_every = interval.saturating_mul(REDISCOVER_EVERY_TICKS);
        let transcript_every = interval.saturating_mul(TRANSCRIPT_POLL_EVERY_TICKS);
        if self.last_rediscover.elapsed() >= rediscover_every {
            self.last_rediscover = Instant::now();
            if state.sources_cfg.telemetry_sources.is_none() {
                self.sources = state.active_telemetry_sources();
            }
        }
        let fp = compute_telemetry_fingerprint(&self.sources);
        if fp != self.last_fp {
            self.last_fp = fp;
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

        if self.last_transcript.elapsed() >= transcript_every {
            self.last_transcript = Instant::now();
            let connections = ConnectionSummary::collect(self.sources.iter().map(|s| &s.paths));
            let changed = {
                let mut previous = state
                    .connections
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let changed = connections != *previous;
                *previous = connections;
                changed
            };
            if changed {
                state.telemetry_version.fetch_add(1, Ordering::AcqRel);
                state.bump_notify();
            }
            if state.transcript_ready.load(Ordering::Acquire) {
                poll_transcripts_once(state);
            } else if state.first_scan_failed.load(Ordering::Acquire) {
                // Nothing else would finish it: a request loads only the window that it shows.
                state.ensure_window_loaded(state.initial_window, false);
            }
        }
    }
}

fn poll_transcripts_once(state: &SharedDashboardState) {
    let active = state
        .windows
        .read()
        .ok()
        .map_or_default(|store| store.active_views());
    if active.is_empty() {
        return;
    }

    let query_windows: Vec<_> = active
        .iter()
        .map(|(_, snap)| (snap.window, snap.corpus_gen.load(Ordering::Relaxed)))
        .collect();

    let batch = {
        let mut corpus = state.lock_corpus();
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
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Condvar, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::phase2::telemetry::TelemetrySource;
    use crate::utils::telemetry::{
        ACTIVE_SEGMENT_NAME, HOOK_ATTRIBUTION_SEGMENT_NAME, TelemetryPaths,
    };

    use super::{compute_telemetry_fingerprint, wait_for_next_tick};

    #[test]
    fn a_tick_ends_at_shutdown_or_its_deadline_and_not_at_other_notifications() {
        let lock = Mutex::new(0);
        let cv = Condvar::new();
        let shutdown = AtomicBool::new(false);
        let long = Duration::from_mins(1);
        // The signal comes at different moments: before, during and after the start of the wait.
        for round in 0..40u64 {
            shutdown.store(false, Ordering::Release);
            let started = Instant::now();
            let ticked = thread::scope(|scope| {
                let waiter = scope.spawn(|| wait_for_next_tick(&lock, &cv, &shutdown, long));
                thread::sleep(Duration::from_micros(round * 50));
                shutdown.store(true, Ordering::Release);
                if let Ok(mut seq) = lock.lock() {
                    *seq += 1;
                    cv.notify_all();
                }
                waiter.join()
            });
            assert!(matches!(ticked, Ok(false)), "round {round}");
            assert!(started.elapsed() < long / 2, "round {round}");
        }

        shutdown.store(false, Ordering::Release);
        let short = Duration::from_millis(60);
        let started = Instant::now();
        let ticked = thread::scope(|scope| {
            let waiter = scope.spawn(|| wait_for_next_tick(&lock, &cv, &shutdown, short));
            while !waiter.is_finished() {
                cv.notify_all();
                thread::sleep(Duration::from_millis(1));
            }
            waiter.join()
        });
        assert!(matches!(ticked, Ok(true)));
        assert!(started.elapsed() >= short);
    }

    #[test]
    fn fingerprint_tracks_both_streams_across_rotation_and_ignores_non_segments()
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

        let initial = compute_telemetry_fingerprint(&sources);
        assert_eq!(initial[0].segments.len(), 0);
        for name in [
            ".rotate.lock",
            ".rotate-hook-attr.lock",
            "notes.txt",
            "events.jsonl.bak",
        ] {
            fs::write(telem.join(name), b"{}\n")?;
        }
        assert_eq!(compute_telemetry_fingerprint(&sources), initial);

        // A rejected segment changes coverage even when no readable file changed.
        let damaged = telem.join("events.damaged.jsonl");
        fs::create_dir(&damaged)?;
        assert_ne!(compute_telemetry_fingerprint(&sources), initial);
        fs::remove_dir(damaged)?;
        assert_eq!(compute_telemetry_fingerprint(&sources), initial);

        for (active, rotated) in [
            (ACTIVE_SEGMENT_NAME, "events.1700000000.abcdef.jsonl"),
            (
                HOOK_ATTRIBUTION_SEGMENT_NAME,
                "hook-attributions.1700000000.abcdef.jsonl",
            ),
        ] {
            let before = compute_telemetry_fingerprint(&sources);
            fs::write(telem.join(active), b"{}\n")?;
            let written = compute_telemetry_fingerprint(&sources);
            assert_eq!(written[0].segments.len(), before[0].segments.len() + 1);
            fs::rename(telem.join(active), telem.join(rotated))?;
            fs::write(telem.join(active), b"{}\n")?;
            let after = compute_telemetry_fingerprint(&sources);
            assert_eq!(after[0].segments.len(), written[0].segments.len() + 1);
            let total = |fp: &[super::StoreFingerprint]| {
                fp[0].segments.iter().map(|(_, f)| f.size).sum::<u64>()
            };
            assert_eq!(total(&after), total(&written) + 3);
        }
        Ok(())
    }
}
