//! Registry of live child process trees and their termination at process shutdown.

use std::collections::HashSet;
use std::io;
#[cfg(windows)]
use std::process::Stdio;
use std::sync::{LazyLock, Mutex, MutexGuard};
#[cfg(unix)]
use std::time::{Duration, Instant};

use tokio::process::Child;

use super::busy_retry::retry_busy_async;

#[cfg(unix)]
const SHUTDOWN_SIGKILL_GRACE_MS: u64 = 200;

#[derive(Default)]
struct RegistryState {
    trees: HashSet<u32>,
    closed: bool,
}

impl RegistryState {
    /// Returns whether the child had been handed to the shutdown sweep.
    fn remove(&mut self, pid: u32) -> bool {
        !self.trees.remove(&pid) && self.closed
    }

    fn drain(&mut self) -> Vec<u32> {
        self.trees.drain().collect()
    }

    fn close(&mut self) -> Vec<u32> {
        self.closed = true;
        self.drain()
    }
}

pub(super) static REGISTRY: LazyLock<ChildRegistry> = LazyLock::new(ChildRegistry::default);

#[derive(Default)]
pub(super) struct ChildRegistry(Mutex<RegistryState>);

impl ChildRegistry {
    fn state(&self) -> MutexGuard<'_, RegistryState> {
        self.0.lock().unwrap_or_else(|err| {
            // Refuse further starts but retain the PIDs for cleanup.
            let mut state = err.into_inner();
            state.closed = true;
            state
        })
    }

    /// Hold the lock from admission through registration, never during a retry delay.
    /// Shutdown either sees the new tree or prevents the command from running at all.
    pub(super) async fn spawn(
        &self,
        mut start: impl FnMut() -> io::Result<Child>,
    ) -> io::Result<Option<(Child, ChildTreeGuard<'_>)>> {
        retry_busy_async(|| {
            let mut state = self.state();
            if state.closed {
                return Ok(None);
            }
            let child = start()?;
            let pid = child
                .id()
                .ok_or_else(|| io::Error::other("missing child PID"))?;
            state.trees.insert(pid);
            let guard = ChildTreeGuard {
                registry: self,
                pid,
                armed: true,
                stdout_abort: None,
                stderr_abort: None,
            };
            Ok(Some((child, guard)))
        })
        .await
    }
}

#[cfg(unix)]
fn child_group(pid: u32) -> Option<rustix::process::Pid> {
    let raw = i32::try_from(pid).ok()?;
    // kill(-1, sig) would signal every permitted process.
    if raw <= 1 {
        return None;
    }
    rustix::process::Pid::from_raw(raw)
}

#[cfg(unix)]
pub(super) fn send_unix_signal(pid: u32, sig: rustix::process::Signal) {
    if let Some(group) = child_group(pid) {
        let _ = rustix::process::kill_process_group(group, sig);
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
pub(super) struct ChildTreeGuard<'a> {
    registry: &'a ChildRegistry,
    pub(super) pid: u32,
    armed: bool,
    pub(super) stdout_abort: Option<tokio::task::AbortHandle>,
    pub(super) stderr_abort: Option<tokio::task::AbortHandle>,
}

impl ChildTreeGuard<'_> {
    /// Stops tracking the child. Returns whether [`shutdown_children`] stopped it, because a child
    /// can catch that signal and still exit with status 0.
    pub(super) fn remove_from_active(&self) -> bool {
        self.registry.state().remove(self.pid)
    }

    pub(super) fn kill_tree_force(&self) {
        #[cfg(unix)]
        send_unix_signal(self.pid, rustix::process::Signal::KILL);
        #[cfg(windows)]
        {
            let _ = spawn_windows_taskkill(self.pid);
        }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for ChildTreeGuard<'_> {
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

/// Terminates the currently tracked trees without refusing future children.
pub fn terminate_active_children() {
    let entries = REGISTRY.state().drain();
    terminate_trees(&entries);
}

/// Refuses new children for the rest of the process and terminates every tracked child tree.
pub(crate) fn shutdown_children() {
    let entries = REGISTRY.state().close();
    terminate_trees(&entries);
}

fn terminate_trees(entries: &[u32]) {
    if entries.is_empty() {
        return;
    }

    for &pid in entries {
        #[cfg(windows)]
        {
            let _ = spawn_windows_taskkill(pid);
        }
        #[cfg(unix)]
        send_unix_signal(pid, rustix::process::Signal::TERM);
    }

    #[cfg(unix)]
    {
        let is_alive = |pid| {
            child_group(pid)
                .is_some_and(|group| rustix::process::test_kill_process_group(group).is_ok())
        };

        let deadline = Instant::now() + Duration::from_millis(SHUTDOWN_SIGKILL_GRACE_MS);
        while Instant::now() < deadline {
            if !entries.iter().any(|&pid| is_alive(pid)) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        for &pid in entries {
            if is_alive(pid) {
                send_unix_signal(pid, rustix::process::Signal::KILL);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_shutdown_closes_the_registry() {
        let mut state = RegistryState::default();
        state.trees.insert(9);
        assert_eq!(state.drain(), [9]);
        assert!(!state.closed);
        state.trees.extend([10, 11]);
        assert!(!state.remove(10), "a child that ended by itself");
        assert_eq!(state.close(), [11]);
        assert!(state.remove(11), "a child that the sweep stopped");
        assert_eq!(state.close(), Vec::<u32>::new());
    }

    #[tokio::test]
    async fn shutdown_during_busy_retry_prevents_another_start() {
        let registry = ChildRegistry::default();
        let mut attempts = 0;
        let start = registry.spawn(|| {
            assert!(
                registry.0.try_lock().is_err(),
                "shutdown must wait for this attempt"
            );
            attempts += 1;
            Err(io::ErrorKind::ExecutableFileBusy.into())
        });
        // Poll the first attempt through its busy error, then close during the delay.
        let (result, ()) = tokio::join!(biased; start, async {
            assert!(registry.0.try_lock().is_ok(), "retry must release the lock");
            assert_eq!(registry.state().close(), Vec::<u32>::new());
        });
        assert!(matches!(result, Ok(None)));
        assert_eq!(attempts, 1);
    }
}
