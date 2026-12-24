//! Call-graph blast-radius & impact query handler (`type: "impact"`) for `batch_search`.
//!
//! Supports:
//! - `pattern: "<symbol>"` — direct/transitive callers & callees, `hk-relax` scores,
//!   linked tests, and API/schema contracts (optionally scoped via `path` or `<file>::<symbol>`).
//! - `pattern: "@changed"` — blast radius for unstaged git diff hunks.
//! - `pattern: "@staged"` — blast radius for staged git diff hunks.

mod staged;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::Semaphore;

use crate::tools::batch_search::git::non_interactive_git_env;
use crate::tools::batch_search::{QueryBudgetContext, SearchQuery, clamp_usize_opt};
use crate::utils::exec_utils::ExecOptions;
use crate::utils::exec_utils::spawn::exec_binary_bytes;
use crate::utils::fs_utils::{HARDENED_GIT_CONFIG_ARGS, relative_path, to_posix_path};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::call_graph::diff::{analyze_changed_diff, render_changed_human};
use crate::utils::workspace_cache::call_graph::impact::{
    ImpactOptions, analyze_impact_named, render_impact_human,
};
use crate::utils::workspace_cache::call_graph::{LoadedCallGraph, get_or_build};

use super::{CustomFitFn, RenderedSmartSection, is_inside_dir};

const DEFAULT_IMPACT_MAX_RESULTS: usize = 20;
const MAX_IMPACT_RESULTS: usize = 100;
const MAX_IMPACT_GIT_DIFF_BYTES: usize = 2 * 1024 * 1024;

static IMPACT_WORKERS: Semaphore = Semaphore::const_new(2);
const DEADLINE_ERROR: &str = "impact analysis exceeded the call deadline";

struct ImpactBudget {
    query: QueryBudgetContext,
    cancelled: Arc<AtomicBool>,
}

impl ImpactBudget {
    fn new(query: &QueryBudgetContext) -> Self {
        Self {
            query: query.clone(),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn remaining_ms(&self) -> Result<u64, String> {
        let remaining = self.query.remaining_ms();
        if self.cancelled.load(Ordering::Acquire) || remaining == 0 {
            Err(DEADLINE_ERROR.to_owned())
        } else {
            Ok(remaining)
        }
    }

    fn check(&self) -> Result<(), String> {
        self.remaining_ms().map(|_| ())
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

async fn run_worker<T: Send + 'static>(
    workers: &'static Semaphore,
    budget: ImpactBudget,
    work: impl FnOnce(&ImpactBudget) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let deadline = budget.query.call_deadline.into();
    budget.check()?;
    let permit = tokio::time::timeout_at(deadline, workers.acquire())
        .await
        .map_err(|_| DEADLINE_ERROR.to_owned())?
        .map_err(|err| err.to_string())?;
    let _cancel = CancelOnDrop(Arc::clone(&budget.cancelled));
    let worker = tokio::task::spawn_blocking(move || {
        // A timeout drops the waiter. Keep the slot until blocking work actually stops.
        let _permit = permit;
        budget.check()?;
        let result = work(&budget)?;
        budget.check()?;
        Ok(result)
    });
    tokio::time::timeout_at(deadline, worker)
        .await
        .map_err(|_| DEADLINE_ERROR.to_owned())?
        .map_err(|err| format!("Impact analysis task failed: {err}"))?
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffMode {
    Staged,
    Unstaged,
}

fn diff_mode(pattern: &str) -> Option<DiffMode> {
    let pattern = js_trim(pattern);
    if pattern.eq_ignore_ascii_case("@staged") {
        Some(DiffMode::Staged)
    } else if pattern.eq_ignore_ascii_case("@changed") {
        Some(DiffMode::Unstaged)
    } else {
        None
    }
}

pub(in crate::tools::batch_search) fn is_workspace_diff(
    pattern: &str,
    search_root: &Path,
    base_cwd: &Path,
) -> bool {
    diff_mode(pattern).is_some() && is_inside_dir(base_cwd, search_root)
}

/// Execute a `batch_search` query with `type: "impact"`.
pub(crate) async fn run_impact_query(
    header: String,
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    is_single_file: bool,
    budget: &QueryBudgetContext,
) -> Result<RenderedSmartSection, String> {
    let raw_pattern = js_trim(&query.pattern);
    if raw_pattern.is_empty() {
        return Err(
            "Impact 'pattern' must be a symbol name, '<file>::<symbol>', '@changed', or '@staged'"
                .to_owned(),
        );
    }

    let (graph_root, path_scope) =
        resolve_graph_root_and_scope(search_root, base_cwd, is_single_file);
    let max_items = clamp_usize_opt(
        query.max_results.as_ref(),
        1,
        MAX_IMPACT_RESULTS,
        DEFAULT_IMPACT_MAX_RESULTS,
    );
    let budget = ImpactBudget::new(budget);

    let mode = diff_mode(raw_pattern);
    let is_staged = mode == Some(DiffMode::Staged);
    let before = if is_staged {
        Some(staged::manifest(&graph_root, &budget).await?)
    } else {
        None
    };
    let pre_fetched_diff = if mode.is_some() {
        let diff =
            fetch_hardened_git_diff(&graph_root, is_staged, path_scope.as_deref(), &budget).await?;
        if diff.0.is_empty()
            && let Some(scope) = path_scope.as_deref()
            && !before
                .as_deref()
                .is_some_and(|files| staged::contains_path(files, scope))
            && !tokio::fs::try_exists(search_root)
                .await
                .map_err(|err| err.to_string())?
        {
            return Err(format!("Path does not exist: {scope}"));
        }
        Some(diff)
    } else {
        None
    };
    if let Some(files) = &before
        && staged::manifest(&graph_root, &budget).await? != *files
    {
        return Err("impact @staged index changed while reading the diff".to_owned());
    }

    let pattern_owned = raw_pattern.to_owned();
    let call_stats = crate::utils::telemetry::current_call_stats();
    run_worker(&IMPACT_WORKERS, budget, move |worker_budget| {
        crate::utils::telemetry::with_sync_call_stats(call_stats, || {
            // Keep extraction and graph assembly off the async runtime for both snapshots.
            let staged_graph = if let Some(files) = before {
                Some(tokio::runtime::Handle::current().block_on(staged::load(
                    &graph_root,
                    &files,
                    worker_budget,
                ))?)
            } else {
                None
            };
            execute_impact_sync(
                &header,
                &pattern_owned,
                &graph_root,
                path_scope,
                pre_fetched_diff,
                staged_graph,
                max_items,
                worker_budget,
            )
        })
    })
    .await
}

/// Keep the graph rooted at `base_cwd` whenever `search_root` is inside `base_cwd` so
/// cross-file callers and test files outside a subdirectory `path` are preserved, passing
/// the relative subdirectory or file path as a scope filter.
fn resolve_graph_root_and_scope(
    search_root: &Path,
    base_cwd: &Path,
    is_single_file: bool,
) -> (PathBuf, Option<String>) {
    if is_inside_dir(base_cwd, search_root) {
        let rel = to_posix_path(&relative_path(base_cwd, search_root));
        let scope = if rel.is_empty() || rel == "." {
            None
        } else {
            Some(rel)
        };
        return (base_cwd.to_path_buf(), scope);
    }
    if is_single_file {
        let parent = search_root.parent().unwrap_or(base_cwd).to_path_buf();
        let scope = search_root
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        (parent, scope)
    } else {
        (search_root.to_path_buf(), None)
    }
}

async fn fetch_hardened_git_diff(
    graph_root: &Path,
    staged: bool,
    path_scope: Option<&str>,
    budget: &ImpactBudget,
) -> Result<(String, bool), String> {
    let mut args = vec![
        "diff",
        "--no-ext-diff",
        "--no-textconv",
        "--text",
        "--no-color",
        "--unified=0",
        "--inter-hunk-context=0",
        "--no-renames",
        "--relative",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    if staged {
        args.push("--cached");
    }
    args.push("--");
    if let Some(scope) = path_scope {
        args.push(scope);
    }
    let (diff, truncated) =
        run_git(graph_root, staged, &args, MAX_IMPACT_GIT_DIFF_BYTES, budget).await?;
    Ok((String::from_utf8_lossy(&diff).into_owned(), truncated))
}

async fn run_git(
    graph_root: &Path,
    staged: bool,
    command: &[&str],
    max_bytes: usize,
    budget: &ImpactBudget,
) -> Result<(Vec<u8>, bool), String> {
    let label = if staged { "@staged" } else { "@changed" };
    let remaining_ms = budget.remaining_ms()?;
    let args: Vec<String> = HARDENED_GIT_CONFIG_ARGS
        .iter()
        .copied()
        .chain(["--no-pager", "--literal-pathspecs", "--no-replace-objects"])
        .chain(command.iter().copied())
        .map(str::to_owned)
        .collect();
    let mut env = non_interactive_git_env();
    env.insert("GIT_NO_LAZY_FETCH".to_owned(), "1".to_owned());
    let opts = ExecOptions {
        cwd: Some(graph_root.to_path_buf()),
        timeout_ms: Some(remaining_ms.min(10_000)),
        max_output_bytes: Some(max_bytes),
        env: Some(env),
        cancel: Some(Arc::clone(&budget.cancelled)),
    };
    let (stdout, res) = exec_binary_bytes("git", &args, &opts).await;
    if let Some(err) = res.error {
        return Err(format!("impact {label} could not run git: {err}"));
    }
    if res.timed_out {
        return Err(format!("impact {label} git operation timed out"));
    }
    if res.exit_code != Some(0) {
        let detail = js_trim(&res.stderr);
        return Err(if detail.is_empty() {
            format!("impact {label} failed to read git data")
        } else {
            format!("impact {label} failed to read git data: {detail}")
        });
    }
    Ok((stdout, res.truncated))
}

fn split_pattern_file_and_symbol(
    pattern: &str,
    path_filter: Option<String>,
) -> (Option<String>, &str) {
    if let Some((file_part, sym_part)) = pattern.rsplit_once("::") {
        let file_trimmed = file_part.trim();
        let sym_trimmed = sym_part.trim();
        if !file_trimmed.is_empty()
            && !sym_trimmed.is_empty()
            && (file_trimmed.contains('/')
                || file_trimmed.contains('\\')
                || file_trimmed.contains('.'))
        {
            return (Some(file_trimmed.to_owned()), sym_trimmed);
        }
    }
    (path_filter, pattern)
}

fn make_halving_fit<F>(
    header: &str,
    trunc_note: &str,
    max_items: usize,
    minimal_body: String,
    render_at_limit: F,
) -> CustomFitFn
where
    F: Fn(usize) -> String + Send + Sync + 'static,
{
    let header_arc: Arc<str> = Arc::from(header);
    let note_arc: Arc<str> = Arc::from(trunc_note);
    Box::new(
        move |max_chars: usize, max_bytes: usize| -> Option<String> {
            let mut limit = max_items;
            while limit >= 1 {
                let body = render_at_limit(limit);
                let candidate = format!("{header_arc}\n{body}{note_arc}");
                if utf16_len(&candidate) <= max_chars && candidate.len() <= max_bytes {
                    return Some(candidate);
                }
                if limit == 1 {
                    break;
                }
                limit = (limit / 2).max(1);
            }
            let minimal = format!("{header_arc}\n{minimal_body}{note_arc}");
            (utf16_len(&minimal) <= max_chars && minimal.len() <= max_bytes).then_some(minimal)
        },
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal sync worker bridging pre-fetched async git diff into blocking graph build"
)]
fn execute_impact_sync(
    header: &str,
    pattern: &str,
    graph_root: &Path,
    path_scope: Option<String>,
    pre_fetched_diff: Option<(String, bool)>,
    staged_graph: Option<LoadedCallGraph>,
    max_items: usize,
    budget: &ImpactBudget,
) -> Result<RenderedSmartSection, String> {
    let staged = staged_graph.is_some();
    let loaded = if let Some(graph) = staged_graph {
        graph
    } else {
        let timeout_ms = budget
            .query
            .walk_timeout_ms
            .max(2_000)
            .min(budget.remaining_ms()?);
        get_or_build(graph_root, timeout_ms)?
    };
    budget.check()?;
    let trunc_note = if loaded.truncated {
        "\n... [call graph incomplete — skipped source files or scan limit reached]"
    } else {
        ""
    };

    if let Some((diff_text, diff_truncated)) = pre_fetched_diff {
        let options = ImpactOptions::default();
        let report = analyze_changed_diff(
            &loaded.graph,
            &diff_text,
            staged,
            path_scope.as_deref(),
            diff_truncated,
            &options,
            &|| budget.check(),
        )?;
        let full_body = render_changed_human(&report, max_items);
        let full_text = format!("{header}\n{full_body}{trunc_note}");
        let diff_note = report.notes();
        let minimal = format!(
            "changed: {} file(s), {} symbol(s), {} caller(s), {} test file(s){diff_note}",
            report.files.len(),
            report.symbols.len(),
            report.callers.len(),
            report.linked_tests.len()
        );
        let report_arc = Arc::new(report);
        let custom_fit = make_halving_fit(header, trunc_note, max_items, minimal, move |limit| {
            render_changed_human(&report_arc, limit)
        });
        return Ok(RenderedSmartSection {
            text: full_text,
            custom_fit: Some(custom_fit),
        });
    }

    let (file_filter, symbol_name) = split_pattern_file_and_symbol(pattern, path_scope);
    let options = ImpactOptions {
        file: file_filter,
        ..ImpactOptions::default()
    };
    let report = analyze_impact_named(&loaded.graph, symbol_name, &options)
        .map_err(|err| format!("{err}{trunc_note}"))?;
    let full_body = render_impact_human(&report, max_items);
    let full_text = format!("{header}\n{full_body}{trunc_note}");
    let minimal = format!(
        "impact: {} ({}:{}) — {} direct caller(s), {} transitive, {} callee(s), {} test file(s)",
        report.target.name,
        report.target.path,
        report.target.line,
        report.direct_callers.len(),
        report.transitive_callers.len(),
        report.callees.len(),
        report.linked_tests.len()
    );
    let report_arc = Arc::new(report);
    let custom_fit = make_halving_fit(header, trunc_note, max_items, minimal, move |limit| {
        render_impact_human(&report_arc, limit)
    });

    Ok(RenderedSmartSection {
        text: full_text,
        custom_fit: Some(custom_fit),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn budget() -> ImpactBudget {
        ImpactBudget::new(&QueryBudgetContext {
            call_deadline: Instant::now() + Duration::from_secs(10),
            walk_timeout_ms: 1000,
            walk_max_dirs: 100,
            dir_cache: None,
            ignore_cache: None,
            walk_cache: None,
        })
    }

    #[tokio::test]
    async fn cancelled_impact_worker_retains_slot_until_exit()
    -> Result<(), Box<dyn std::error::Error>> {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let (release, wait_release) = std::sync::mpsc::channel();
        let (stopped, wait_stopped) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(run_worker(&SLOT, budget(), move |budget| {
            let _ = started.send(());
            wait_release
                .recv_timeout(Duration::from_secs(10))
                .map_err(|err| err.to_string())?;
            let _ = stopped.send(budget.check());
            Ok(())
        }));
        wait_started.await?;
        task.abort();
        assert!(task.await.is_err_and(|err| err.is_cancelled()));
        assert!(
            SLOT.try_acquire().is_err(),
            "slot released before worker exit"
        );
        release.send(())?;
        assert!(wait_stopped.await?.is_err(), "worker missed cancellation");
        let _slot = tokio::time::timeout(Duration::from_secs(5), SLOT.acquire()).await??;
        Ok(())
    }

    #[tokio::test]
    async fn expired_impact_job_does_not_start_work() {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let mut expired = budget();
        expired.query.call_deadline = Instant::now();
        let (started, wait_started) = tokio::sync::oneshot::channel();
        let result = run_worker(&SLOT, expired, move |_| {
            let _ = started.send(());
            Ok(())
        })
        .await;
        assert_eq!(result, Err(DEADLINE_ERROR.to_owned()));
        assert!(wait_started.await.is_err());
    }
}
