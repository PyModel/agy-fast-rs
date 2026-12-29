//! Lease-bounded stale state file sweeping for `routing-hook`.

use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, write_private_file_atomic};

const STATE_TTL: Duration = Duration::from_secs(7 * 24 * 3600);
const PRUNE_LOCK_FILE: &str = ".prune-lock";
const PRUNE_STAMP_FILE: &str = ".prune-stamp";
const PRUNE_INTERVAL_SECS: u64 = 24 * 3600;
/// How long a running sweep keeps other hooks out. Short, so that a killed sweep blocks no one.
const PRUNE_LEASE_SECS: u64 = 5;
/// A directory with fewer files needs no plan: checking all of them costs less than writing it.
const PRUNE_PLAN_MIN_FILES: usize = 64;
/// Time that one sweep can use, because the host waits for this hook.
const PRUNE_TIME_BUDGET: Duration = Duration::from_millis(50);

/// When the next sweep may start, and how many files at the start of the directory listing it skips
/// because an unfinished sweep has checked and kept them. This is a hint: changes to listing
/// order can defer an entry until the next full pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SweepPlan {
    not_before: u64,
    skip: usize,
}

impl SweepPlan {
    /// `None` for a missing or unreadable plan, which means a full sweep now.
    fn read(dir: &Path) -> Option<Self> {
        let bytes =
            read_regular_file_nofollow_bounded(&dir.join(PRUNE_STAMP_FILE), 64, true).ok()?;
        let (not_before, skip) = std::str::from_utf8(&bytes).ok()?.trim().split_once(' ')?;
        Some(Self {
            not_before: not_before.parse().ok()?,
            skip: skip.parse().ok()?,
        })
    }

    fn write(self, dir: &Path) {
        let text = format!("{} {}\n", self.not_before, self.skip);
        let _ = write_private_file_atomic(dir, PRUNE_STAMP_FILE, text.as_bytes());
    }

    /// A time more than one interval away comes from a clock that was set back.
    fn is_due(self, now: u64) -> bool {
        self.not_before <= now || self.not_before - now > PRUNE_INTERVAL_SECS
    }
}

fn is_stale_state_file(path: &Path, now: SystemTime) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|meta| {
        meta.is_file()
            && meta
                .modified()
                .is_ok_and(|at| now.duration_since(at).is_ok_and(|age| age > STATE_TTL))
    })
}

/// Removes state files untouched for a week. `has_time` is asked before each listed file, so it also
/// limits the listing. A sweep that it ends, or that is killed, goes on in a later hook.
fn prune_stale_while(
    dir: &Path,
    keep: &Path,
    now: SystemTime,
    has_time: impl FnMut() -> bool,
) -> Option<SweepPlan> {
    let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let plan = SweepPlan::read(dir);
    if plan.is_some_and(|plan| !plan.is_due(now_secs)) {
        return None;
    }
    let skip = plan.map_or(0, |plan| plan.skip);
    if plan.is_some() {
        SweepPlan {
            not_before: now_secs + PRUNE_LEASE_SECS,
            skip,
        }
        .write(dir);
    }
    sweep_entries(dir, keep, now, skip, has_time)
}

fn sweep_entries(
    dir: &Path,
    keep: &Path,
    now: SystemTime,
    skip: usize,
    mut has_time: impl FnMut() -> bool,
) -> Option<SweepPlan> {
    let now_secs = now.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut entries = std::fs::read_dir(dir).ok()?;
    let mut kept = 0;
    let mut progress = false;
    loop {
        if !has_time() {
            if !progress {
                // Replaying the prefix used the whole budget. Another short hook would
                // starve the tail forever, so hand this pass to a single background reader.
                let lease = SweepPlan {
                    not_before: now_secs + PRUNE_LEASE_SECS,
                    skip,
                };
                lease.write(dir);
                return Some(lease);
            }
            SweepPlan {
                not_before: now_secs,
                skip: kept,
            }
            .write(dir);
            return None;
        }
        let Some(entry) = entries.next() else { break };
        let Ok(entry) = entry else { continue };
        let name = entry.file_name();
        if name == OsStr::new(PRUNE_STAMP_FILE) || name == OsStr::new(PRUNE_LOCK_FILE) {
            continue;
        }
        if kept >= skip {
            progress = true;
            let path = entry.path();
            if path != keep
                && is_stale_state_file(&path, now)
                && std::fs::remove_file(&path).is_ok()
            {
                continue;
            }
        }
        kept += 1;
    }
    if kept < PRUNE_PLAN_MIN_FILES {
        let _ = std::fs::remove_file(dir.join(PRUNE_STAMP_FILE));
    } else {
        let not_before = now_secs + PRUNE_INTERVAL_SECS;
        SweepPlan {
            not_before,
            skip: 0,
        }
        .write(dir);
    }
    None
}

/// The worker gets no path argument. It can finish only an outstanding sweep in the
/// normal routing cache. A killed worker leaves a short lease for the next hook.
pub(in crate::runtime) fn finish_sweep(lease: &str) {
    if let Some(dir) = super::state_dir(false)
        && let Ok(Some(_lock)) = crate::phase2::updater::acquire_lock(&dir.join(PRUNE_LOCK_FILE))
        && let Some(plan) = SweepPlan::read(&dir)
        && Some(plan.not_before) == lease.parse().ok()
    {
        sweep_entries(&dir, &dir, SystemTime::now(), 0, || true);
    }
}

pub(super) fn prune_stale(dir: &Path, keep: &Path) {
    use std::process::{Command, Stdio};
    let Ok(Some(lock)) = crate::phase2::updater::acquire_lock(&dir.join(PRUNE_LOCK_FILE)) else {
        return;
    };
    let started = Instant::now();
    let lease = prune_stale_while(dir, keep, SystemTime::now(), || {
        started.elapsed() < PRUNE_TIME_BUDGET
    });
    // Release the lock before spawning the detached sweep worker so it can acquire it immediately.
    drop(lock);
    let Some(lease) = lease else {
        return;
    };
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let mut worker = Command::new(exe);
    worker
        .args(["routing-hook", "--finish-sweep"])
        .arg(lease.not_before.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        worker.creation_flags(0x0800_0000 | 0x0000_0008);
    }
    let _ = worker.spawn();
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Creates `count` state files, too old to keep when `stale` is set.
    fn write_state_files(
        dir: &Path,
        count: usize,
        stale: bool,
        now: SystemTime,
    ) -> std::io::Result<()> {
        for i in 0..count {
            let file = std::fs::File::create(dir.join(format!("{stale}_{i:03}")))?;
            if stale {
                file.set_modified(now - STATE_TTL - Duration::from_secs(3600))?;
            }
        }
        Ok(())
    }

    fn count_state_files(dir: &Path) -> std::io::Result<usize> {
        let names = std::fs::read_dir(dir)?.flatten().map(|e| e.file_name());
        Ok(names.filter(|name| name != PRUNE_STAMP_FILE).count())
    }

    /// Runs one sweep that has time for `files` listed files, and returns the plan it leaves.
    fn sweep(dir: &Path, now: SystemTime, files: usize) -> Option<SweepPlan> {
        let mut left = files;
        prune_stale_while(dir, &dir.join("keep"), now, || {
            let has_time = left > 0;
            left = left.saturating_sub(1);
            has_time
        });
        SweepPlan::read(dir)
    }

    const ALL: usize = usize::MAX;

    #[test]
    fn s2_a_finished_sweep_of_a_large_directory_is_followed_by_one_each_day()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        let day = Duration::from_secs(PRUNE_INTERVAL_SECS);
        write_state_files(dir, 300, false, now)?;
        write_state_files(dir, 5, true, now)?;
        std::fs::rename(dir.join("true_000"), dir.join("keep"))?;

        assert!(sweep(dir, now, ALL).is_some_and(|plan| plan.skip == 0));
        assert_eq!(count_state_files(dir)?, 301, "the current file stays");
        write_state_files(dir, 5, true, now)?;
        sweep(dir, now + day / 2, ALL);
        assert_eq!(count_state_files(dir)?, 306, "no second sweep on that day");
        sweep(dir, now + day, ALL);
        assert_eq!(count_state_files(dir)?, 301);
        Ok(())
    }

    #[test]
    fn s2_a_sweep_follows_the_plan_and_ignores_a_bad_one() -> Result<(), Box<dyn std::error::Error>>
    {
        let now = SystemTime::now();
        let secs = now.duration_since(UNIX_EPOCH)?.as_secs();
        // The sweep trusts the count, so files that it skips stay although they are stale.
        for (plan, left) in [
            (format!("{} 4", secs + 1), 10),
            (format!("{secs} 4"), 4),
            (format!("{secs} 400"), 10),
            (format!("{} 0", secs + 2 * PRUNE_INTERVAL_SECS), 0),
            (secs.to_string(), 0),
            ("later 4".to_owned(), 0),
        ] {
            let tmp = tempfile::tempdir()?;
            write_state_files(tmp.path(), 10, true, now)?;
            std::fs::write(tmp.path().join(PRUNE_STAMP_FILE), &plan)?;
            sweep(tmp.path(), now, ALL);
            assert_eq!(count_state_files(tmp.path())?, left, "{plan}");
        }
        Ok(())
    }

    #[test]
    fn s2_a_killed_sweep_keeps_its_place_and_blocks_others_for_seconds_only()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        let not_before = now.duration_since(UNIX_EPOCH)?.as_secs();
        write_state_files(dir, 100, true, now)?;
        SweepPlan {
            not_before,
            skip: 70,
        }
        .write(dir);

        // The plan as another hook sees it while this sweep runs, or after it was killed.
        let mut seen = None;
        prune_stale_while(dir, &dir.join("keep"), now, || {
            seen = seen.or_else(|| SweepPlan::read(dir));
            false
        });
        let not_before = not_before + PRUNE_LEASE_SECS;
        assert_eq!(
            seen,
            Some(SweepPlan {
                not_before,
                skip: 70
            })
        );
        Ok(())
    }

    #[test]
    fn s2_short_sweeps_go_on_finish_and_never_get_stuck() -> Result<(), Box<dyn std::error::Error>>
    {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let now = SystemTime::now();
        write_state_files(dir, 150, false, now)?;
        write_state_files(dir, 50, true, now)?;

        let first = sweep(dir, now, 160).ok_or("the first sweep must end early")?;
        assert_eq!(first.skip + 200 - count_state_files(dir)?, 160);
        let mut sweeps = 1;
        while sweep(dir, now, 160).is_some_and(|plan| plan.is_due(first.not_before)) {
            sweeps += 1;
            assert!(sweeps < 20, "short sweeps must finish");
        }
        assert_eq!(count_state_files(dir)?, 150);

        // The prefix alone exceeds the budget. Preserve the cursor and request a
        // full pass outside the latency-sensitive hook instead of looping at zero.
        write_state_files(dir, 100, true, now)?;
        let not_before = first.not_before;
        SweepPlan {
            not_before,
            skip: 70,
        }
        .write(dir);
        let mut left = 20;
        let deferred = prune_stale_while(dir, &dir.join("keep"), now, || {
            left -= 1;
            left >= 0
        })
        .ok_or("missing deferred pass")?;
        assert_eq!(deferred.skip, 70);
        assert_eq!(SweepPlan::read(dir), Some(deferred));
        assert!(sweep_entries(dir, dir, now, 0, || true).is_none());
        assert_eq!(count_state_files(dir)?, 150);
        Ok(())
    }
}
