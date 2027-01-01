//! One lock per cache home, for a cleanup of the notes that earlier versions wrote.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::phase2::updater::{UpdateLockGuard, acquire_lock, lock_dir};

/// Why [`try_acquire_swarm_rules_lock`] did not take the lock of a cache home.
#[derive(Debug)]
pub(crate) enum SwarmRulesLockError {
    /// Another process held the lock at this path for the whole wait.
    Busy(PathBuf),
    /// The lock file cannot be used. The text names it and gives the cause.
    Unusable(String),
}

/// The lock of a cache home.
///
/// It is on the lock file and, where the system can do that, on the directory. Another session then
/// stays out when someone deletes only the lock file, while the state file still has the entries of
/// this session.
pub(crate) struct SwarmRulesLock {
    file: UpdateLockGuard,
    dir: Option<UpdateLockGuard>,
    cache_dir: PathBuf,
}

impl SwarmRulesLock {
    fn try_new(cache_dir: &Path, lock_path: &Path) -> Result<Option<Self>, String> {
        let Some(file) = acquire_lock(lock_path)? else {
            return Ok(None);
        };
        let dir = match lock_dir(cache_dir) {
            Ok(None) => return Ok(None),
            Ok(dir) => dir,
            // The lock file is then the only protection.
            Err(_) => None,
        };
        Ok(Some(Self {
            file,
            dir,
            cache_dir: cache_dir.to_path_buf(),
        }))
    }

    /// Whether no other session can have the lock of this cache home by now.
    pub(crate) fn is_current(&self) -> bool {
        self.dir.as_ref().map_or_else(
            || self.file.is_current(),
            |dir| dir.is_lock_of_dir(&self.cache_dir),
        )
    }
}

pub(crate) fn try_acquire_swarm_rules_lock(
    cache_dir: &Path,
) -> Result<SwarmRulesLock, SwarmRulesLockError> {
    // Windows may already have spent 180 ms retrying a sharing violation inside acquire_lock.
    // Count that time toward the hook's wait budget too.
    const WAIT: Duration = Duration::from_millis(1500);
    const POLL: Duration = Duration::from_millis(20);
    let lock_path = cache_dir.join("swarm-rules-state.lock");
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(lock) =
            SwarmRulesLock::try_new(cache_dir, &lock_path).map_err(SwarmRulesLockError::Unusable)?
        {
            return Ok(lock);
        }
        let Some(left) = deadline.checked_duration_since(Instant::now()) else {
            return Err(SwarmRulesLockError::Busy(lock_path));
        };
        std::thread::sleep(POLL.min(left));
        if Instant::now() >= deadline {
            return Err(SwarmRulesLockError::Busy(lock_path));
        }
    }
}
