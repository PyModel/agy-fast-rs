use super::pipeline::{ContentSpec, Discovery, ScanFiles, scan_files};
use super::{
    CompiledContentFilter, ContentSearchResult, Path, QueryBudgetContext, SearchQuery,
    relative_path, run_content_search_in_process, to_posix_path, walk_content_files_sync,
};

/// Returns `true` when a directory-targeted `Text`/`Regex`/`Symbol` query can safely join a
/// fused single-walk + single-read batch without changing gitignore-override semantics.
pub(crate) fn is_fusable_directory_content_query(query: &SearchQuery) -> bool {
    let has_positive_glob = query
        .glob
        .as_deref()
        .is_some_and(|g| !g.is_empty() && !g.starts_with('!'));
    !has_positive_glob
}

/// Runs multiple directory-targeted content queries sharing `(search_root, include_hidden)`
/// using ONE shared file walk and ONE bounded read per file.
pub(crate) async fn run_fused_content_searches_in_process(
    queries: &[SearchQuery],
    search_root: &Path,
    base_cwd: &Path,
    include_hidden: bool,
    budget: &QueryBudgetContext,
) -> Vec<Result<ContentSearchResult, String>> {
    let mut results: Vec<Option<Result<ContentSearchResult, String>>> =
        queries.iter().map(|_| None).collect();
    let mut settle = |slot: usize, result: Result<ContentSearchResult, String>| {
        if let Some(entry) = results.get_mut(slot) {
            *entry = Some(result);
        }
    };

    let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
    let use_fast_prefix =
        root_rel.is_empty() || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());

    let mut slots: Vec<usize> = Vec::with_capacity(queries.len());
    let mut specs: Vec<ContentSpec> = Vec::with_capacity(queries.len());
    for (slot, query) in queries.iter().enumerate() {
        let spec = CompiledContentFilter::compile(query, use_fast_prefix, &root_rel)
            .and_then(|filter| ContentSpec::compile(query, Some(filter), false));
        match spec {
            Ok(spec) => {
                slots.push(slot);
                specs.push(spec);
            }
            Err(err) => settle(slot, Err(err)),
        }
    }

    let walk_remaining_ms = budget.effective_walk_timeout_ms();
    if walk_remaining_ms == 0 {
        for &slot in &slots {
            settle(slot, Ok(ContentSearchResult::out_of_budget()));
        }
    } else if !specs.is_empty() {
        let root_owned = search_root.to_path_buf();
        let cwd_owned = base_cwd.to_path_buf();
        let budget_owned = budget.clone();
        let call_stats = crate::utils::telemetry::current_call_stats();
        let walked = tokio::task::spawn_blocking(move || {
            crate::utils::telemetry::with_sync_call_stats(call_stats, || {
                walk_content_files_sync(
                    &root_owned,
                    &cwd_owned,
                    include_hidden,
                    walk_remaining_ms,
                    &budget_owned,
                )
            })
        })
        .await;
        match walked {
            Err(e) => {
                for &slot in &slots {
                    settle(slot, Err(format!("content walk task failed: {e}")));
                }
            }
            Ok(walked) => {
                let discovery = Discovery::from(&walked);
                // If the shared unfiltered walk hit its file cap, unrelated files may have
                // crowded out those of a query with a narrowing `fileType` or `glob`. Re-run only
                // those through the filtered walk so recall is preserved.
                if discovery.truncated {
                    let mut shared = Vec::new();
                    for (slot, spec) in slots.into_iter().zip(specs) {
                        match queries.get(slot) {
                            Some(q) if q.file_type.is_some() || q.glob.is_some() => {
                                let alone =
                                    run_content_search_in_process(q, search_root, base_cwd, budget)
                                        .await;
                                settle(slot, alone);
                            }
                            _ => shared.push((slot, spec)),
                        }
                    }
                    (slots, specs) = shared.into_iter().unzip();
                }
                if !specs.is_empty() {
                    let files = ScanFiles::under(
                        search_root,
                        walked.files,
                        base_cwd,
                        use_fast_prefix.then_some(root_rel.as_str()),
                    );
                    match scan_files(specs, files, &discovery, budget.call_deadline).await {
                        Ok(scanned) => {
                            for (slot, result) in slots.into_iter().zip(scanned) {
                                settle(slot, Ok(result));
                            }
                        }
                        Err(err) => {
                            for slot in slots {
                                settle(slot, Err(err.clone()));
                            }
                        }
                    }
                }
            }
        }
    }

    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
        .collect()
}
