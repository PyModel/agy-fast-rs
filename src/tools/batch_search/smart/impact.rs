//! Call-graph blast-radius & impact query handler (`type: "impact"`) for `batch_search`.
//!
//! Supports:
//! - `pattern: "<symbol>"` — direct/transitive callers & callees, `hk-relax` scores,
//!   linked tests, and API/schema contracts (optionally scoped via `path` or `<file>::<symbol>`).
//! - `pattern: "@changed"` — blast radius for unstaged git diff hunks.
//! - `pattern: "@staged"` — blast radius for staged git diff hunks.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::tools::batch_search::git::non_interactive_git_env;
use crate::tools::batch_search::{QueryBudgetContext, SearchQuery, clamp_usize_opt};
use crate::utils::exec_utils::{ExecOptions, exec_binary_async};
use crate::utils::fs_utils::{HARDENED_GIT_CONFIG_ARGS, relative_path, to_posix_path};
use crate::utils::utf16::{js_trim, utf16_len};
use crate::utils::workspace_cache::call_graph::diff::{analyze_changed_diff, render_changed_human};
use crate::utils::workspace_cache::call_graph::get_or_build;
use crate::utils::workspace_cache::call_graph::impact::{
    ImpactOptions, analyze_impact_named, render_impact_human,
};

use super::{CustomFitFn, RenderedSmartSection, is_inside_dir};

const DEFAULT_IMPACT_MAX_RESULTS: usize = 20;
const MAX_IMPACT_RESULTS: usize = 100;
const MAX_IMPACT_GIT_DIFF_BYTES: usize = 2 * 1024 * 1024;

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
    let timeout_ms = budget.effective_walk_timeout_ms().max(2_000);

    let is_changed = raw_pattern.eq_ignore_ascii_case("@changed");
    let is_staged = raw_pattern.eq_ignore_ascii_case("@staged");
    let pre_fetched_diff = if is_changed || is_staged {
        Some(fetch_hardened_git_diff(&graph_root, is_staged, path_scope.as_deref(), budget).await?)
    } else {
        None
    };

    let pattern_owned = raw_pattern.to_owned();
    let call_stats = crate::utils::telemetry::current_call_stats();
    tokio::task::spawn_blocking(move || {
        crate::utils::telemetry::with_sync_call_stats(call_stats, || {
            execute_impact_sync(
                &header,
                &pattern_owned,
                &graph_root,
                path_scope,
                pre_fetched_diff,
                is_staged,
                max_items,
                timeout_ms,
            )
        })
    })
    .await
    .map_err(|err| format!("Impact analysis task failed: {err}"))?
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
    budget: &QueryBudgetContext,
) -> Result<(String, bool), String> {
    let remaining_ms = budget.remaining_ms();
    if remaining_ms == 0 {
        return Err("impact @changed git diff timed out".to_owned());
    }
    let mut args: Vec<String> = HARDENED_GIT_CONFIG_ARGS
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    args.extend([
        "-c".to_owned(),
        "core.quotepath=false".to_owned(),
        "--no-pager".to_owned(),
        "--literal-pathspecs".to_owned(),
        "diff".to_owned(),
        "--no-ext-diff".to_owned(),
        "--no-textconv".to_owned(),
        "--no-color".to_owned(),
        "--unified=0".to_owned(),
        "--no-renames".to_owned(),
        "--relative".to_owned(),
    ]);
    if staged {
        args.push("--cached".to_owned());
    }
    args.push("--".to_owned());
    if let Some(scope) = path_scope {
        args.push(scope.to_owned());
    }

    let opts = ExecOptions {
        cwd: Some(graph_root.to_path_buf()),
        timeout_ms: Some(remaining_ms.clamp(250, 10_000)),
        max_output_bytes: Some(MAX_IMPACT_GIT_DIFF_BYTES),
        env: Some(non_interactive_git_env()),
        cancel: None,
    };
    let res = exec_binary_async("git", &args, &opts).await;
    if let Some(err) = res.error {
        return Err(format!("impact @changed could not run git: {err}"));
    }
    if res.timed_out {
        return Err("impact @changed git diff timed out".to_owned());
    }
    if res.exit_code != Some(0) {
        let detail = js_trim(&res.stderr);
        return Err(if detail.is_empty() {
            "impact @changed failed to read git changes".to_owned()
        } else {
            format!("impact @changed failed to read git changes: {detail}")
        });
    }
    Ok((res.stdout, res.truncated))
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
            let minimal = format!("{header_arc}\n{minimal_body}");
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
    staged: bool,
    max_items: usize,
    timeout_ms: u64,
) -> Result<RenderedSmartSection, String> {
    let loaded = get_or_build(graph_root, timeout_ms)?;
    let trunc_note = if loaded.truncated {
        "\n... [call graph truncated by scan budget — narrow 'path']"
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
        )?;
        let full_body = render_changed_human(&report, max_items);
        let full_text = format!("{header}\n{full_body}{trunc_note}");
        let minimal = format!(
            "changed: {} file(s), {} symbol(s), {} caller(s), {} test file(s)",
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
    let report = analyze_impact_named(&loaded.graph, symbol_name, &options)?;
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
