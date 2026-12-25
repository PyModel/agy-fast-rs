//! Registry of live child process trees and their termination at process shutdown.

use std::collections::HashMap;
#[cfg(windows)]
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
const SHUTDOWN_SIGKILL_GRACE_MS: u64 = 200;

/// `closed` shares the lock with `trees`, so the shutdown sweep either sees a child or refuses it.
#[derive(Default)]
struct ChildRegistry {
    /// PID to whether the child leads its own process group.
    trees: HashMap<u32, bool>,
    closed: bool,
}

impl ChildRegistry {
    /// Returns `false`, and tracks nothing, once the registry is closed.
    fn insert(&mut self, pid: u32, detached: bool) -> bool {
        if !self.closed {
            self.trees.insert(pid, detached);
        }
        !self.closed
    }

    /// Returns whether the child had been handed to the shutdown sweep.
    fn remove(&mut self, pid: u32) -> bool {
        self.trees.remove(&pid).is_none() && self.closed
    }

    fn close(&mut self) -> Vec<(u32, bool)> {
        self.closed = true;
        self.trees.drain().collect()
    }
}

static REGISTRY: LazyLock<Mutex<ChildRegistry>> = LazyLock::new(Mutex::default);

fn registry() -> MutexGuard<'static, ChildRegistry> {
    REGISTRY.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Whether [`shutdown_children`] has run.
pub(super) fn spawns_refused() -> bool {
    registry().closed
}

#[cfg(unix)]
pub(super) fn send_unix_signal(pid: u32, detached: bool, sig: rustix::process::Signal) {
    let Ok(raw) = i32::try_from(pid) else {
        return;
    };
    if raw <= 0 {
        return;
    }
    let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
        return;
    };
    if detached {
        // Guard against `Pid::INIT` (1), where `kill(-1, sig)` signals every permitted process.
        if raw > 1 {
            let _ = rustix::process::kill_process_group(rpid, sig);
        }
    } else {
        let _ = rustix::process::kill_process(rpid, sig);
    }
}

#[cfg(windows)]
pub(super) fn spawn_windows_taskkill(pid: u32) -> bool {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let (taskkill_bin, cwd) =
        crate::utils::exec_utils::decode::get_windows_system32_binary("taskkill.exe");
    std::process::Command::new(taskkill_bin)
        .args(["/PID", &pid.to_string(), "/T", "/F"])
        .current_dir(cwd)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Kills its process tree on drop unless disarmed.
pub(super) struct ChildTreeGuard {
    pid: Option<u32>,
    detached: bool,
    armed: bool,
    pub(super) stdout_abort: Option<tokio::task::AbortHandle>,
    pub(super) stderr_abort: Option<tokio::task::AbortHandle>,
}

impl ChildTreeGuard {
    /// Registers a started child. After [`shutdown_children`] it kills the child and returns `None`.
    pub(super) fn track(pid: Option<u32>, detached: bool) -> Option<Self> {
        let guard = Self {
            pid,
            detached,
            armed: true,
            stdout_abort: None,
            stderr_abort: None,
        };
        match pid {
            Some(p) if !registry().insert(p, detached) => None,
            _ => Some(guard),
        }
    }

    /// Stops tracking the child. Returns whether [`shutdown_children`] stopped it, because a child
    /// can catch that signal and still exit with status 0.
    pub(super) fn remove_from_active(&self) -> bool {
        self.pid.is_some_and(|pid| registry().remove(pid))
    }

    pub(super) fn kill_tree_force(&self) {
        if let Some(p) = self.pid {
            #[cfg(unix)]
            {
                send_unix_signal(p, self.detached, rustix::process::Signal::KILL);
            }
            #[cfg(windows)]
            {
                let _ = self.detached;
                let _ = spawn_windows_taskkill(p);
            }
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildTreeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.remove_from_active();
        self.kill_tree_force();
        if let Some(ref handle) = self.stdout_abort {
            handle.abort();
        }
        if let Some(ref handle) = self.stderr_abort {
            handle.abort();
        }
    }
}

/// Refuses new children for the rest of the process and terminates every tracked child tree
/// (`SIGTERM`, escalating to `SIGKILL` after a short grace period on Unix;
/// `taskkill /T /F` on Windows).
pub(crate) fn shutdown_children() {
    let entries = registry().close();
    if entries.is_empty() {
        return;
    }

    for &(pid, detached) in &entries {
        #[cfg(windows)]
        {
            let _ = detached;
            let _ = spawn_windows_taskkill(pid);
        }
        #[cfg(unix)]
        {
            send_unix_signal(pid, detached, rustix::process::Signal::TERM);
        }
    }

    #[cfg(unix)]
    {
        let is_alive = |pid: u32, detached: bool| -> bool {
            let Ok(raw) = i32::try_from(pid) else {
                return false;
            };
            if raw <= 0 {
                return false;
            }
            let Some(rpid) = rustix::process::Pid::from_raw(raw) else {
                return false;
            };
            if detached && raw > 1 {
                rustix::process::test_kill_process_group(rpid).is_ok()
            } else {
                rustix::process::test_kill_process(rpid).is_ok()
            }
        };

        let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_SIGKILL_GRACE_MS);
        while Instant::now() < deadline {
            if !entries
                .iter()
                .any(|&(pid, detached)| is_alive(pid, detached))
            {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for &(pid, detached) in &entries {
            if is_alive(pid, detached) {
                send_unix_signal(pid, detached, rustix::process::Signal::KILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_registry_returns_live_children_once_and_refuses_later_ones() {
        let mut registry = ChildRegistry::default();
        assert!(registry.insert(10, true) && registry.insert(11, true));
        assert!(!registry.remove(10), "a child that ended by itself");
        assert_eq!(registry.close(), [(11, true)]);
        assert!(registry.remove(11), "a child that the sweep stopped");
        assert!(!registry.insert(12, true), "a late child must be refused");
        assert!(
            registry.close().is_empty(),
            "a refused child is not tracked"
        );
    }
}
