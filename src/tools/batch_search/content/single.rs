use super::{
    Arc, AtomicBool, BTreeMap, ChunkScanResults, ChunkTaskOutput, ContentSearchResult,
    DEFAULT_IGNORE_DIR_LIST, FileMatches, FileTypeMatcher, HashSet, Instant, JoinSet,
    MAX_CONTEXT_LINES, NewlyIndexedTrigrams, Ordering, OutputMode, Path, PathBuf,
    QueryBudgetContext, SearchQuery, TextFileEncoding, WalkOptions, build_file_matches,
    build_scan_plan, clamp_usize_opt, cmp_utf16, current_trigram_gen,
    get_or_build_content_file_index_sync, glob_targets_dir, glob_to_regex,
    is_noise_excluded_basename, query_workspace_trigram_masks, record_workspace_trigrams,
    relative_file, relative_path, resolve_file_type_globs, resolve_noise_exclude_flags,
    scan_single_file, should_include_hidden, to_posix_path, walk_files_sync,
};

pub(crate) async fn run_content_search_in_process(
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    budget: &QueryBudgetContext,
) -> Result<ContentSearchResult, String> {
    let max_results = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 40);
    let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
    let summary = matches!(
        query.output_mode,
        OutputMode::Count | OutputMode::FilesWithMatches
    );
    let type_globs = resolve_file_type_globs(query.file_type.as_deref())?;
    let matches_type = FileTypeMatcher::new(type_globs.as_deref())?;
    let glob_negated = query.glob.as_deref().is_some_and(|g| g.starts_with('!'));
    let raw_glob = query
        .glob
        .as_deref()
        .map(|g| g.strip_prefix('!').unwrap_or(g));
    let glob_regex = match raw_glob {
        Some(g) => Some(glob_to_regex(g)?),
        None => None,
    };
    let positive_glob = if glob_negated { None } else { raw_glob };
    let noise_flags = resolve_noise_exclude_flags(positive_glob, type_globs.as_deref());
    let raw_glob_has_slash = raw_glob.is_some_and(|g| g.contains('/'));

    let glob_matches_file = Arc::new(
        move |rel_posix: &str, is_single_file_target: bool| -> bool {
            if !matches_type.matches_rel(rel_posix) {
                return false;
            }
            if !is_single_file_target {
                let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
                if is_noise_excluded_basename(base, noise_flags) {
                    return false;
                }
            }
            let Some(ref re) = glob_regex else {
                return true;
            };
            let mut matched = re.is_match(rel_posix);
            if !matched && !raw_glob_has_slash {
                let base = rel_posix.rsplit('/').next().unwrap_or(rel_posix);
                matched = re.is_match(base);
            }
            if glob_negated { !matched } else { matched }
        },
    );

    let stat = tokio::fs::metadata(search_root)
        .await
        .map_err(|e| format!("Cannot access path '{}': {e}", search_root.display()))?;
    let is_file_target = stat.is_file();
    let per_file_cap = if is_file_target {
        max_results
    } else {
        max_results.min(50)
    };
    let plan = Arc::new(build_scan_plan(query, per_file_cap)?);

    let mut discovery_truncated = false;
    let mut discovery_budget_exceeded = false;
    let mut permission_denied_count = 0usize;

    let trigram_gen = current_trigram_gen();
    let target_files: Vec<(PathBuf, Option<String>, String)> = if is_file_target {
        let rel = relative_file(base_cwd, search_root);
        if glob_matches_file(&rel, true) {
            vec![(search_root.to_path_buf(), None, rel)]
        } else {
            Vec::new()
        }
    } else {
        let include_hidden = should_include_hidden(search_root, base_cwd, &[query.glob.as_deref()]);
        let ignore_dirs: Option<HashSet<String>> = positive_glob.and_then(|pg| {
            let targeted: Vec<&str> = DEFAULT_IGNORE_DIR_LIST
                .iter()
                .copied()
                .filter(|dir| glob_targets_dir(pg, dir))
                .collect();
            if targeted.is_empty() {
                None
            } else {
                let mut set: HashSet<String> = DEFAULT_IGNORE_DIR_LIST
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect();
                for dir in targeted {
                    set.remove(dir);
                }
                Some(set)
            }
        });
        let walk_remaining_ms = budget.effective_walk_timeout_ms();
        if walk_remaining_ms == 0 {
            return Ok(ContentSearchResult {
                files: Vec::new(),
                total_matches: 0,
                truncated: true,
                budget_exceeded: true,
                permission_denied: false,
            });
        }
        let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
        let use_fast_prefix = root_rel.is_empty()
            || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());
        let glob_prefix = if use_fast_prefix && !root_rel.is_empty() && raw_glob_has_slash {
            format!("{root_rel}/")
        } else {
            String::new()
        };
        let has_positive_glob = positive_glob.is_some();
        let has_narrowing_filter = query.file_type.is_some() || query.glob.is_some();
        let can_use_index_cache = !has_positive_glob && ignore_dirs.is_none();
        let root_owned = search_root.to_path_buf();
        let cwd_owned = base_cwd.to_path_buf();
        let dir_cache = budget.dir_cache.clone();
        let ignore_cache = budget.ignore_cache.clone();
        let walk_cache = budget.walk_cache.clone();
        let max_dirs = budget.walk_max_dirs;
        let gmf = Arc::clone(&glob_matches_file);

        let walked = tokio::task::spawn_blocking(move || {
            let filter = move |rel_posix: &str| -> bool {
                if glob_prefix.is_empty() {
                    gmf(rel_posix, false)
                } else {
                    gmf(&format!("{glob_prefix}{rel_posix}"), false)
                }
            };
            if can_use_index_cache {
                let mut res = match walk_cache.as_deref() {
                    Some(wc) => wc.get_or_walk(&root_owned, include_hidden, || {
                        get_or_build_content_file_index_sync(
                            &root_owned,
                            include_hidden,
                            true,
                            &cwd_owned,
                            8000,
                            max_dirs,
                            walk_remaining_ms,
                            dir_cache.as_deref(),
                            ignore_cache.as_deref(),
                        )
                    }),
                    None => get_or_build_content_file_index_sync(
                        &root_owned,
                        include_hidden,
                        true,
                        &cwd_owned,
                        8000,
                        max_dirs,
                        walk_remaining_ms,
                        dir_cache.as_deref(),
                        ignore_cache.as_deref(),
                    ),
                };
                if !(res.truncated && has_narrowing_filter) {
                    res.files.retain(|rel| filter(rel));
                    return res;
                }
            }
            walk_files_sync(
                &root_owned,
                &WalkOptions {
                    max_files: 8000,
                    include_hidden,
                    ignore_dirs: ignore_dirs.as_ref(),
                    file_filter: Some(&filter),
                    file_filter_overrides_ignore: has_positive_glob,
                    require_git_for_gitignore: true,
                    timeout_ms: Some(walk_remaining_ms),
                    max_dirs: Some(max_dirs),
                    dir_cache: dir_cache.as_deref(),
                    respect_gitignore: true,
                    ignore_cache: ignore_cache.as_deref(),
                    ignore_boundary_root: Some(&cwd_owned),
                    ..WalkOptions::default()
                },
            )
        })
        .await
        .map_err(|e| format!("content walk task failed: {e}"))?;

        discovery_truncated = walked.truncated;
        if walked.timed_out || walked.dirs_truncated {
            discovery_budget_exceeded = true;
        }
        permission_denied_count += walked.permission_denied_count;

        let mut raw_list: Vec<(PathBuf, String, String)> = walked
            .files
            .into_iter()
            .map(|rel| {
                let abs = search_root.join(&rel);
                let display_rel = if use_fast_prefix {
                    if root_rel.is_empty() {
                        rel.clone()
                    } else {
                        format!("{root_rel}/{rel}")
                    }
                } else {
                    relative_file(base_cwd, &abs)
                };
                (abs, rel, display_rel)
            })
            .collect();
        raw_list.sort_by(|a, b| cmp_utf16(&a.2, &b.2));

        let rel_refs: Vec<&str> = raw_list.iter().map(|(_, r, _)| r.as_str()).collect();
        let (indexed_mask, mut masks) = query_workspace_trigram_masks(
            search_root,
            &rel_refs,
            &[plan.required_trigrams.as_deref()],
        )
        .await;
        let cand_mask = masks.pop().flatten();
        raw_list
            .into_iter()
            .enumerate()
            .filter_map(|(i, (abs, rel_from_root, display_rel))| {
                if cand_mask
                    .as_ref()
                    .is_some_and(|m| !m.get(i).copied().unwrap_or(true))
                {
                    return None;
                }
                let need_index = matches!(indexed_mask.get(i), Some(None));
                Some((abs, need_index.then_some(rel_from_root), display_rel))
            })
            .collect()
    };

    let mut files: Vec<FileMatches> = Vec::new();
    let mut total_matches = 0usize;
    let mut truncated = false;
    let mut any_file_truncated = false;
    let mut scan_timed_out = false;
    let postings_left = Arc::new(super::AtomicUsize::new(crate::utils::trigram::MAX_POSTINGS));
    let mut newly_indexed_all: NewlyIndexedTrigrams = Vec::new();

    let chunks: Vec<Vec<(PathBuf, Option<String>, String)>> =
        target_files.chunks(16).map(<[_]>::to_vec).collect();
    let total_chunks = chunks.len();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(total_chunks.max(1));

    let stop_flag = Arc::new(AtomicBool::new(false));
    let call_deadline = budget.call_deadline;

    let mut join_set: JoinSet<ChunkTaskOutput> = JoinSet::new();
    let mut chunks_iter = chunks.into_iter().enumerate();
    let mut ready_chunks: BTreeMap<usize, (bool, ChunkScanResults)> = BTreeMap::new();
    let mut next_chunk_idx = 0usize;

    let spawn_chunk = |js: &mut JoinSet<ChunkTaskOutput>,
                       idx: usize,
                       batch: Vec<(PathBuf, Option<String>, String)>| {
        let plan_clone = Arc::clone(&plan);
        let remaining = Arc::clone(&postings_left);
        let stop_clone = Arc::clone(&stop_flag);
        js.spawn_blocking(move || {
            let mut timed_out = false;
            let mut results = Vec::with_capacity(batch.len());
            let mut chunk_trigrams: NewlyIndexedTrigrams = Vec::new();
            for (abs, rel_for_trigram, rel) in batch {
                if stop_clone.load(Ordering::Relaxed) {
                    break;
                }
                if Instant::now() >= call_deadline {
                    timed_out = true;
                    break;
                }
                results.push(scan_single_file(
                    &abs,
                    rel,
                    &plan_clone,
                    rel_for_trigram,
                    &remaining,
                    &mut chunk_trigrams,
                ));
            }
            (idx, timed_out, results, chunk_trigrams)
        });
    };

    let mut cap_reached = false;
    let mut chunk_timed_out = false;
    let mut dispatch_timed_out = false;

    while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
        let Some((idx, batch)) = chunks_iter.next() else {
            break;
        };
        if Instant::now() >= call_deadline {
            dispatch_timed_out = true;
            stop_flag.store(true, Ordering::Relaxed);
            break;
        }
        spawn_chunk(&mut join_set, idx, batch);
    }

    let tokio_deadline = tokio::time::Instant::from_std(call_deadline);
    'collect: while !join_set.is_empty() {
        let joined = match tokio::time::timeout_at(tokio_deadline, join_set.join_next()).await {
            Ok(Some(res)) => res,
            Ok(None) => break,
            Err(_) => {
                dispatch_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break;
            }
        };
        let (chunk_idx, this_chunk_timed_out, batch_results, chunk_trigrams) = match joined {
            Ok(value) => value,
            Err(e) => {
                stop_flag.store(true, Ordering::Relaxed);
                return Err(format!("content scan batch failed: {e}"));
            }
        };
        newly_indexed_all.extend(chunk_trigrams);
        ready_chunks.insert(chunk_idx, (this_chunk_timed_out, batch_results));

        while let Some((timed_out, batch_results)) = ready_chunks.remove(&next_chunk_idx) {
            next_chunk_idx += 1;
            for res in batch_results {
                let item = match res {
                    Ok(Some(v)) => v,
                    Ok(None) => continue,
                    Err(is_perm) => {
                        if is_perm {
                            permission_denied_count += 1;
                        }
                        continue;
                    }
                };
                if summary {
                    if files.len() == max_results {
                        cap_reached = true;
                        stop_flag.store(true, Ordering::Relaxed);
                        break;
                    }
                    files.push(FileMatches {
                        file: item.rel_file,
                        lines: Vec::new(),
                        count: Some(item.count),
                        encoding: if item.encoding == TextFileEncoding::Gb18030 {
                            Some(item.encoding)
                        } else {
                            None
                        },
                    });
                    continue;
                }
                if item.file_truncated {
                    any_file_truncated = true;
                }
                if total_matches + item.matched_lines.len() > max_results {
                    let remaining = max_results.saturating_sub(total_matches);
                    if remaining > 0 {
                        let kept = item.matched_lines.get(..remaining).unwrap_or(&[]);
                        files.push(build_file_matches(
                            item.rel_file,
                            &item.lines,
                            kept,
                            context_lines,
                            item.encoding,
                        ));
                        total_matches += kept.len();
                    }
                    cap_reached = true;
                    stop_flag.store(true, Ordering::Relaxed);
                    break;
                }
                total_matches += item.matched_lines.len();
                files.push(build_file_matches(
                    item.rel_file,
                    &item.lines,
                    &item.matched_lines,
                    context_lines,
                    item.encoding,
                ));
            }
            if cap_reached {
                join_set.abort_all();
                break 'collect;
            }
            if timed_out {
                chunk_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
        }

        while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
            let Some((idx, batch)) = chunks_iter.next() else {
                break;
            };
            if Instant::now() >= call_deadline {
                dispatch_timed_out = true;
                stop_flag.store(true, Ordering::Relaxed);
                break;
            }
            spawn_chunk(&mut join_set, idx, batch);
        }
    }

    if !newly_indexed_all.is_empty() && !is_file_target {
        record_workspace_trigrams(search_root, trigram_gen, newly_indexed_all, call_deadline).await;
    }

    if cap_reached {
        truncated = true;
    } else if chunk_timed_out || dispatch_timed_out {
        scan_timed_out = true;
        truncated = true;
    }

    Ok(ContentSearchResult {
        files,
        total_matches,
        truncated: truncated || any_file_truncated || discovery_truncated,
        budget_exceeded: discovery_budget_exceeded || scan_timed_out,
        permission_denied: permission_denied_count > 0,
    })
}
