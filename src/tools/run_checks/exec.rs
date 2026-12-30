use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::task::JoinSet;

use crate::utils::exec_utils::{
    ExecOptions, ExecResult, build_non_interactive_check_env, run_shell_command_async,
};

use super::{CheckRunOutcome, NormalizedCommand};

struct FailFastState {
    aborted: Arc<AtomicBool>,
}

impl FailFastState {
    fn new() -> Self {
        Self {
            aborted: Arc::new(AtomicBool::new(false)),
        }
    }

    fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::Acquire)
    }

    fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.aborted)
    }

    fn trigger(&self) {
        self.aborted.store(true, Ordering::Release);
    }
}

pub(super) struct CheckBatchExecution {
    pub(super) outcomes: Vec<CheckRunOutcome>,
    pub(super) wall_ms: u64,
}

/// Runs normalized commands in a bounded worker pool, honors fail-fast and the
/// shared call deadline, and records concurrency time saved into active telemetry.
pub(super) async fn execute_checks_concurrently(
    normalized: Vec<NormalizedCommand>,
    concurrency: usize,
    fail_fast: bool,
    safe_budget_ms: u64,
) -> CheckBatchExecution {
    let wall_start = Instant::now();
    let deadline = wall_start + Duration::from_millis(safe_budget_ms);
    let ff_state = fail_fast.then(|| Arc::new(FailFastState::new()));
    let specs_arc = Arc::new(normalized);
    let next_idx = Arc::new(AtomicUsize::new(0));
    let total_cmds = specs_arc.len();
    let worker_count = concurrency.min(total_cmds);
    let mut check_env: Option<Arc<HashMap<String, String>>> =
        (worker_count > 0).then(|| Arc::new(build_non_interactive_check_env(None)));

    let mut join_set = JoinSet::new();
    for worker_idx in 0..worker_count {
        let specs = Arc::clone(&specs_arc);
        let cursor = Arc::clone(&next_idx);
        let env_arc = if worker_idx + 1 == worker_count {
            check_env.take()
        } else {
            check_env.as_ref().map(Arc::clone)
        };
        let ff = ff_state.clone();
        join_set.spawn(async move {
            let mut local = Vec::new();
            let mut shared_env = env_arc;
            let mut opts = ExecOptions {
                cwd: None,
                timeout_ms: None,
                max_output_bytes: None,
                env: None,
                cancel: ff.as_deref().map(FailFastState::cancel_flag),
            };
            loop {
                let idx = cursor.fetch_add(1, Ordering::AcqRel);
                let Some(spec) = specs.get(idx).cloned() else {
                    break;
                };
                if ff.as_ref().is_some_and(|s| s.is_aborted()) {
                    local.push(CheckRunOutcome {
                        spec,
                        result: None,
                        duration_us: 0,
                        passed: false,
                        skipped_by_fail_fast: true,
                        cancelled_by_fail_fast: false,
                    });
                    continue;
                }
                let now = Instant::now();
                let remaining_ms = if now >= deadline {
                    0
                } else {
                    u64::try_from(deadline.duration_since(now).as_millis()).unwrap_or(u64::MAX)
                };
                if remaining_ms < 100 {
                    local.push(CheckRunOutcome {
                        spec,
                        result: None,
                        duration_us: 0,
                        passed: false,
                        skipped_by_fail_fast: false,
                        cancelled_by_fail_fast: false,
                    });
                    continue;
                }
                if opts.env.is_none()
                    && let Some(env) = shared_env.take()
                {
                    opts.env = Some(Arc::unwrap_or_clone(env));
                }
                opts.cwd = Some(spec.cwd.clone());
                opts.timeout_ms = Some(spec.timeout_ms.min(remaining_ms));
                let child_start = Instant::now();
                let exec_res = run_shell_command_async(&spec.command, &opts).await;
                let duration_us =
                    u64::try_from(child_start.elapsed().as_micros()).unwrap_or(u64::MAX);

                if exec_res.aborted {
                    local.push(CheckRunOutcome {
                        spec,
                        result: Some(exec_res),
                        duration_us,
                        passed: false,
                        skipped_by_fail_fast: false,
                        cancelled_by_fail_fast: true,
                    });
                    continue;
                }
                let passed = exec_res.error.is_none()
                    && !exec_res.timed_out
                    && exec_res.exit_code == Some(0);
                if !passed && let Some(ref ff_s) = ff {
                    ff_s.trigger();
                }
                local.push(CheckRunOutcome {
                    spec,
                    result: Some(exec_res),
                    duration_us,
                    passed,
                    skipped_by_fail_fast: false,
                    cancelled_by_fail_fast: false,
                });
            }
            local
        });
    }

    let mut outcomes_opt: Vec<Option<CheckRunOutcome>> = (0..total_cmds).map(|_| None).collect();
    let mut worker_errors: Vec<String> = Vec::new();
    while let Some(res) = join_set.join_next().await {
        match res {
            Ok(batch) => {
                for item in batch {
                    let i = item.spec.index;
                    if let Some(slot) = outcomes_opt.get_mut(i) {
                        *slot = Some(item);
                    }
                }
            }
            Err(join_err) => {
                worker_errors.push(format!("check worker task failed: {join_err}"));
            }
        }
    }
    let fallback_err = if worker_errors.is_empty() {
        "check worker task exited without producing an outcome".to_string()
    } else {
        worker_errors.join("; ")
    };
    let outcomes: Vec<CheckRunOutcome> = outcomes_opt
        .into_iter()
        .enumerate()
        .filter_map(|(idx, slot)| {
            if let Some(outcome) = slot {
                return Some(outcome);
            }
            let spec = specs_arc.get(idx)?.clone();
            Some(CheckRunOutcome {
                spec,
                result: Some(ExecResult {
                    error: Some(fallback_err.clone()),
                    ..ExecResult::default()
                }),
                duration_us: 0,
                passed: false,
                skipped_by_fail_fast: false,
                cancelled_by_fail_fast: false,
            })
        })
        .collect();

    let elapsed = wall_start.elapsed();
    let wall_ms = u64::try_from(elapsed.as_millis()).unwrap_or(0);
    let wall_elapsed_us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
    let sum_child_us = outcomes
        .iter()
        .fold(0u64, |acc, o| acc.saturating_add(o.duration_us));
    let saved_us = sum_child_us.saturating_sub(wall_elapsed_us);
    if saved_us > 0 {
        crate::utils::telemetry::record_concurrency_saved_us(saved_us);
    }

    CheckBatchExecution { outcomes, wall_ms }
}
