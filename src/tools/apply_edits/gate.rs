//! Admission of file writes, and their drain at process shutdown.
//!
//! Tokio cannot stop a blocking worker, and process exit cuts it off. So shutdown closes the gate
//! first and then waits for the writes and rollbacks that already passed it.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::{Mutex, MutexGuard, RwLock};

use crate::protocol::mcp::McpToolResult;

pub(super) static EDITS: EditGate = EditGate::new();

/// `close` comes before `drain`, and an edit reads `closed` only after it holds `write_turn`. So each
/// write either holds a lock that `drain` waits for, or sees that the gate is closed.
pub(super) struct EditGate {
    closed: AtomicBool,
    /// Read-locked by each edit that can still roll back after its write.
    guarded: RwLock<()>,
    write_turn: Mutex<()>,
}

impl EditGate {
    const fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            guarded: RwLock::const_new(()),
            write_turn: Mutex::const_new(()),
        }
    }

    /// Waits for the turn to write a new edit. Returns `None` when shutdown has started.
    pub(super) async fn admit_commit(&self) -> Option<MutexGuard<'_, ()>> {
        let turn = self.write_turn.lock().await;
        (!self.closed.load(Ordering::Acquire)).then_some(turn)
    }

    /// Waits for the turn to undo a written edit. Shutdown does not refuse this.
    pub(super) async fn rollback_turn(&self) -> MutexGuard<'_, ()> {
        self.write_turn.lock().await
    }

    /// Starts an edit that can roll back. Dropping the returned future drops only the reply.
    pub(super) fn run_guarded<F>(&'static self, edit: F) -> impl Future<Output = McpToolResult>
    where
        F: Future<Output = McpToolResult> + Send + 'static,
    {
        let task = tokio::spawn(async move {
            let _guard = self.guarded.read().await;
            edit.await
        });
        async move {
            task.await.unwrap_or_else(|err| McpToolResult {
                text: format!("Edit interrupted; inspect files before retrying: {err}"),
                is_error: true,
            })
        }
    }

    fn close(&self) {
        self.closed.store(true, Ordering::Release);
    }

    /// Waits until no write or rollback is active, at most `timeout`. Call `close` first.
    async fn drain(&self, timeout: Duration) {
        let idle = async {
            drop(self.guarded.write().await);
            drop(self.write_turn.lock().await);
        };
        let _ = tokio::time::timeout(timeout, idle).await;
    }
}

/// Refuses every edit that has not started to write. Permanent for this process.
pub(crate) fn refuse_new_edits() {
    EDITS.close();
}

/// Waits for active writes and rollbacks, at most `timeout`. Returns at once when there are none.
pub(crate) async fn drain_active_edits(timeout: Duration) {
    EDITS.drain(timeout).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn closed_gate_refuses_commits_but_still_lets_a_rollback_run() {
        let gate = EditGate::new();
        assert!(gate.admit_commit().await.is_some());
        gate.close();
        assert!(gate.admit_commit().await.is_none());
        drop(gate.rollback_turn().await);
    }

    #[tokio::test]
    async fn drain_refuses_a_commit_that_was_waiting_for_its_turn() {
        let gate = Arc::new(EditGate::new());
        let active = gate.admit_commit().await;
        let waiting = tokio::spawn({
            let gate = Arc::clone(&gate);
            async move { gate.admit_commit().await.is_some() }
        });
        tokio::task::yield_now().await;
        gate.close();
        drop(active);
        gate.drain(LONG).await;
        assert!(matches!(waiting.await, Ok(false)));
    }

    #[tokio::test]
    async fn drain_waits_for_a_guarded_edit_between_its_write_and_its_rollback() {
        static GATE: EditGate = EditGate::new();
        GATE.drain(Duration::ZERO).await;

        let (entered, active) = tokio::sync::oneshot::channel();
        let (finish, wait) = tokio::sync::oneshot::channel::<()>();
        let edit = tokio::spawn(GATE.run_guarded(async move {
            // Holds no write turn here, like an edit whose verify command has just ended.
            let _ = entered.send(());
            let _ = wait.await;
            drop(GATE.rollback_turn().await);
            McpToolResult {
                text: String::new(),
                is_error: false,
            }
        }));
        assert!(active.await.is_ok());
        GATE.close();

        let drain = tokio::spawn(GATE.drain(LONG));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!drain.is_finished(), "the edit can still roll back");
        let _ = finish.send(());
        assert!(edit.await.is_ok_and(|result| !result.is_error));
        let before = tokio::time::Instant::now();
        assert!(drain.await.is_ok());
        assert!(before.elapsed() < LONG, "drain must end with the edit");
    }

    #[tokio::test]
    async fn drain_gives_up_after_its_timeout() {
        let gate = EditGate::new();
        let _active = gate.admit_commit().await;
        let before = tokio::time::Instant::now();
        gate.drain(Duration::from_millis(30)).await;
        assert!(before.elapsed() >= Duration::from_millis(30));
    }
}
