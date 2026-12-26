use super::pipeline::{ContentSpec, Discovery, ScanFiles, scan_files};
use super::{
    Arc, CompiledContentFilter, ContentSearchResult, DEFAULT_IGNORE_DIR_LIST, HashSet, Path,
    QueryBudgetContext, SearchQuery, SharedWalkResult, WalkOptions, glob_targets_dir,
    relative_file, relative_path, should_include_hidden, to_posix_path, walk_content_files_sync,
    walk_files_sync,
};

/// The default ignored directories that `glob` does not name, or `None` when it names none of
/// them and the defaults apply.
fn ignored_dirs_unless_targeted(glob: &str) -> Option<HashSet<String>> {
    DEFAULT_IGNORE_DIR_LIST
        .iter()
        .any(|dir| glob_targets_dir(glob, dir))
        .then(|| {
            DEFAULT_IGNORE_DIR_LIST
                .iter()
                .filter(|dir| !glob_targets_dir(glob, dir))
                .map(|dir| (*dir).to_string())
                .collect()
        })
}

pub(crate) async fn run_content_search_in_process(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudgetContext,
) -> Result<ContentSearchResult, String> {
    let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
    let use_fast_prefix =
        root_rel.is_empty() || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());
    let filter = Arc::new(CompiledContentFilter::compile(
        query,
        use_fast_prefix,
        &root_rel,
    )?);

    let stat = tokio::fs::metadata(search_root)
        .await
        .map_err(|e| format!("Cannot access path '{}': {e}", search_root.display()))?;
    let is_file_target = stat.is_file();
    let spec = ContentSpec::compile(query, None, is_file_target)?;

    let (files, discovery) = if is_file_target {
        let rel = relative_file(base_cwd, search_root);
        if !filter.matches_rel(&rel, true) {
            return Ok(ContentSearchResult::default());
        }
        (ScanFiles::single(search_root, rel), Discovery::default())
    } else {
        let walk_remaining_ms = budget.effective_walk_timeout_ms();
        if walk_remaining_ms == 0 {
            return Ok(ContentSearchResult::out_of_budget());
        }
        let walked = walk_for_query(
            query,
            Arc::clone(&filter),
            search_root,
            base_cwd,
            walk_remaining_ms,
            budget,
        )
        .await?;
        let discovery = Discovery::from(&walked);
        let files = ScanFiles::under(
            search_root,
            walked.files,
            base_cwd,
            use_fast_prefix.then_some(root_rel.as_str()),
        );
        (files, discovery)
    };

    scan_files(vec![spec], files, &discovery, budget.call_deadline)
        .await?
        .pop()
        .ok_or_else(|| String::from("content query missing result"))
}

/// Synchronously lists files below `search_root` matching `filter`, honoring explicit-glob
/// ignore overrides and running filtered discovery whenever a narrowing filter is active.
pub(crate) fn walk_content_files_for_query_sync(
    has_narrowing_filter: bool,
    filter: &CompiledContentFilter,
    search_root: &Path,
    base_cwd: &Path,
    include_hidden: bool,
    walk_remaining_ms: u64,
    budget: &QueryBudgetContext,
) -> SharedWalkResult {
    let has_positive_glob = filter.positive_glob.is_some();
    let ignore_dirs = filter
        .positive_glob
        .as_deref()
        .and_then(ignored_dirs_unless_targeted);
    let matches = |rel_posix: &str| filter.matches_rel(rel_posix, false);
    if !has_positive_glob {
        let mut walked = walk_content_files_sync(
            search_root,
            base_cwd,
            include_hidden,
            walk_remaining_ms,
            budget,
        );
        if !(walked.truncated && has_narrowing_filter) {
            if !walked.files.iter().all(|rel| matches(rel)) {
                walked.files = walked
                    .files
                    .iter()
                    .filter(|rel| matches(rel))
                    .cloned()
                    .collect();
            }
            return walked;
        }
    }
    let walked = walk_files_sync(
        search_root,
        &WalkOptions {
            max_files: super::MAX_WALK_FILES,
            include_hidden,
            ignore_dirs: ignore_dirs.as_ref(),
            file_filter: Some(&matches),
            file_filter_overrides_ignore: has_positive_glob,
            require_git_for_gitignore: true,
            timeout_ms: Some(walk_remaining_ms),
            max_dirs: Some(budget.walk_max_dirs),
            dir_cache: budget.dir_cache.as_deref(),
            respect_gitignore: true,
            ignore_cache: budget.ignore_cache.as_deref(),
            ignore_boundary_root: Some(base_cwd),
            ..WalkOptions::default()
        },
    );
    walked.record_reuse();
    walked.into()
}

/// Lists the files below `search_root` that satisfy the path filters of `query`.
async fn walk_for_query(
    query: &SearchQuery,
    filter: Arc<CompiledContentFilter>,
    search_root: &Path,
    base_cwd: &Path,
    walk_remaining_ms: u64,
    budget: &QueryBudgetContext,
) -> Result<SharedWalkResult, String> {
    let include_hidden = should_include_hidden(search_root, base_cwd, &[query.glob.as_deref()]);
    let has_narrowing_filter = query.file_type.is_some() || query.glob.is_some();
    let root_owned = search_root.to_path_buf();
    let cwd_owned = base_cwd.to_path_buf();
    let budget_owned = budget.clone();
    let call_stats = crate::utils::telemetry::current_call_stats();

    tokio::task::spawn_blocking(move || {
        crate::utils::telemetry::with_sync_call_stats(call_stats, || {
            walk_content_files_for_query_sync(
                has_narrowing_filter,
                &filter,
                &root_owned,
                &cwd_owned,
                include_hidden,
                walk_remaining_ms,
                &budget_owned,
            )
        })
    })
    .await
    .map_err(|e| format!("content walk task failed: {e}"))
}
