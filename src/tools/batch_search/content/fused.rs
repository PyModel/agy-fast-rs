use super::{
    Arc, AtomicBool, AtomicUsize, BTreeMap, ContentSearchResult, FileMatches, FileTypeMatcher,
    Instant, JoinSet, LazyDecodedBuffer, MAX_CONTEXT_LINES, NewlyIndexedTrigrams,
    NoiseExcludeFlags, Ordering, OutputMode, Path, PathBuf, QueryBudgetContext, Regex, ScanPlan,
    ScannedFile, SearchQuery, TextFileEncoding, build_file_matches, build_scan_plan,
    clamp_usize_opt, cmp_utf16, current_trigram_gen, get_or_build_content_file_index_sync,
    glob_to_regex, is_noise_excluded_basename, query_workspace_trigram_masks,
    read_scannable_file_bytes, record_workspace_trigrams, relative_file, relative_path,
    resolve_file_type_globs, resolve_noise_exclude_flags, run_content_search_in_process,
    scan_file_bytes, to_posix_path,
};

struct FusedQuerySpec {
    slot: usize,
    max_results: usize,
    context_lines: usize,
    summary: bool,
    matches_type: FileTypeMatcher,
    noise_flags: NoiseExcludeFlags,
    glob_regex: Option<Regex>,
    glob_negated: bool,
    raw_glob_has_slash: bool,
    glob_prefix: String,
    plan: ScanPlan,
    stop_flag: AtomicBool,
}

impl FusedQuerySpec {
    fn matches_file(&self, rel_from_root: &str) -> bool {
        let candidate = if self.glob_prefix.is_empty() {
            std::borrow::Cow::Borrowed(rel_from_root)
        } else {
            std::borrow::Cow::Owned(format!("{}{rel_from_root}", self.glob_prefix))
        };
        if !self.matches_type.matches_rel(&candidate) {
            return false;
        }
        let base = candidate.rsplit('/').next().unwrap_or(&candidate);
        if is_noise_excluded_basename(base, self.noise_flags) {
            return false;
        }
        let Some(ref re) = self.glob_regex else {
            return true;
        };
        let mut matched = re.is_match(&candidate);
        if !matched && !self.raw_glob_has_slash {
            matched = re.is_match(base);
        }
        if self.glob_negated { !matched } else { matched }
    }
}

struct FusedCollector {
    files: Vec<FileMatches>,
    total_matches: usize,
    truncated: bool,
    any_file_truncated: bool,
    cap_reached: bool,
    permission_denied_count: usize,
}

impl FusedCollector {
    const fn new() -> Self {
        Self {
            files: Vec::new(),
            total_matches: 0,
            truncated: false,
            any_file_truncated: false,
            cap_reached: false,
            permission_denied_count: 0,
        }
    }
}

type FusedFileEntry = (
    usize,
    Option<crate::utils::trigram::FileStamp>,
    PathBuf,
    String,
    String,
);
type FusedChunkHits = Vec<(usize, Result<ScannedFile, bool>)>;
type FusedChunkOutput = (usize, bool, FusedChunkHits, NewlyIndexedTrigrams);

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
/// using ONE shared file walk (`FILE_INDEX_CACHE`-backed) and ONE bounded read per file.
pub(crate) async fn run_fused_content_searches_in_process(
    queries: &[SearchQuery],
    search_root: &Path,
    base_cwd: &Path,
    include_hidden: bool,
    budget: &QueryBudgetContext,
) -> Vec<Result<ContentSearchResult, String>> {
    let q_count = queries.len();
    let mut results: Vec<Option<Result<ContentSearchResult, String>>> =
        (0..q_count).map(|_| None).collect();

    let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
    let use_fast_prefix =
        root_rel.is_empty() || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute());

    let mut specs: Vec<FusedQuerySpec> = Vec::with_capacity(q_count);
    for (slot, query) in queries.iter().enumerate() {
        let max_results = clamp_usize_opt(query.max_results.as_ref(), 1, 200, 40);
        let context_lines = clamp_usize_opt(query.context_lines.as_ref(), 0, MAX_CONTEXT_LINES, 0);
        let summary = matches!(
            query.output_mode,
            OutputMode::Count | OutputMode::FilesWithMatches
        );
        let per_file_cap = max_results.min(50);

        let compiled = (|| -> Result<FusedQuerySpec, String> {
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
            let glob_prefix = if use_fast_prefix && !root_rel.is_empty() && raw_glob_has_slash {
                format!("{root_rel}/")
            } else {
                String::new()
            };
            let plan = build_scan_plan(query, per_file_cap)?;
            Ok(FusedQuerySpec {
                slot,
                max_results,
                context_lines,
                summary,
                matches_type,
                noise_flags,
                glob_regex,
                glob_negated,
                raw_glob_has_slash,
                glob_prefix,
                plan,
                stop_flag: AtomicBool::new(false),
            })
        })();

        match compiled {
            Ok(spec) => specs.push(spec),
            Err(err) => {
                if let Some(entry) = results.get_mut(slot) {
                    *entry = Some(Err(err));
                }
            }
        }
    }

    if specs.is_empty() {
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let walk_remaining_ms = budget.effective_walk_timeout_ms();
    if walk_remaining_ms == 0 {
        for spec in &specs {
            if let Some(entry) = results.get_mut(spec.slot) {
                *entry = Some(Ok(ContentSearchResult {
                    files: Vec::new(),
                    total_matches: 0,
                    truncated: true,
                    budget_exceeded: true,
                    permission_denied: false,
                }));
            }
        }
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let root_owned = search_root.to_path_buf();
    let cwd_owned = base_cwd.to_path_buf();
    let dir_cache = budget.dir_cache.clone();
    let ignore_cache = budget.ignore_cache.clone();
    let walk_cache = budget.walk_cache.clone();
    let max_dirs = budget.walk_max_dirs;

    let walked = match tokio::task::spawn_blocking(move || match walk_cache.as_deref() {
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
    })
    .await
    {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("content walk task failed: {e}");
            for spec in &specs {
                if let Some(entry) = results.get_mut(spec.slot) {
                    *entry = Some(Err(msg.clone()));
                }
            }
            return results
                .into_iter()
                .map(|r| r.unwrap_or_else(|| Err(msg.clone())))
                .collect();
        }
    };

    let discovery_truncated = walked.truncated;
    let discovery_budget_exceeded = walked.timed_out || walked.dirs_truncated;
    let walk_perm_denied = walked.permission_denied_count;

    // If the shared unfiltered walk hit the 8,000-file cap, queries with narrowing `fileType` or
    // `glob` filters might have had their matching files crowded out by unrelated files.
    // Re-run only those narrowed queries through the filtered walk path so recall is preserved.
    let mut deferred_narrowed: Vec<usize> = Vec::new();
    if discovery_truncated {
        let mut kept_specs = Vec::with_capacity(specs.len());
        for spec in specs {
            let slot = spec.slot;
            let has_narrowing = queries
                .get(slot)
                .is_some_and(|q| q.file_type.is_some() || q.glob.is_some());
            if has_narrowing {
                deferred_narrowed.push(slot);
            } else {
                kept_specs.push(spec);
            }
        }
        specs = kept_specs;
    }

    for slot in deferred_narrowed {
        if let Some(q) = queries.get(slot) {
            let res = run_content_search_in_process(q, search_root, base_cwd, budget).await;
            if let Some(entry) = results.get_mut(slot) {
                *entry = Some(res);
            }
        }
    }

    if specs.is_empty() {
        return results
            .into_iter()
            .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
            .collect();
    }

    let trigram_gen = current_trigram_gen();
    let mut raw_target_files: Vec<(PathBuf, String, String)> = walked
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
    raw_target_files.sort_by(|a, b| cmp_utf16(&a.2, &b.2));

    let rel_refs: Vec<&str> = raw_target_files
        .iter()
        .map(|(_, r, _)| r.as_str())
        .collect();
    let spec_tris: Vec<Option<&[u32]>> = specs
        .iter()
        .map(|s| s.plan.required_trigrams.as_deref())
        .collect();
    let (indexed_mask, spec_masks) =
        query_workspace_trigram_masks(search_root, &rel_refs, &spec_tris).await;
    let target_files: Vec<FusedFileEntry> = raw_target_files
        .into_iter()
        .enumerate()
        .filter_map(|(file_idx, (abs, rel, display_rel))| {
            // Skip files pruned by EVERY spec in the fused batch without ever enqueueing them!
            let any_spec_might_match = spec_masks.iter().any(|m| {
                m.as_ref()
                    .is_none_or(|mask| mask.get(file_idx).copied().unwrap_or(true))
            });
            if !any_spec_might_match {
                return None;
            }
            let stamp = indexed_mask.get(file_idx).copied().flatten();
            Some((file_idx, stamp, abs, rel, display_rel))
        })
        .collect();
    let spec_masks_arc = Arc::new(spec_masks);

    let specs_arc = Arc::new(specs);
    let active_queries = Arc::new(AtomicUsize::new(specs_arc.len()));
    let global_stop = Arc::new(AtomicBool::new(false));
    let call_deadline = budget.call_deadline;

    let chunks: Vec<Vec<FusedFileEntry>> = target_files.chunks(32).map(<[_]>::to_vec).collect();
    let total_chunks = chunks.len();
    let workers = std::thread::available_parallelism()
        .map_or(4, |n| n.get().clamp(2, 8))
        .min(total_chunks.max(1));

    let mut join_set: JoinSet<FusedChunkOutput> = JoinSet::new();
    let mut chunks_iter = chunks.into_iter().enumerate();
    let mut ready_chunks: BTreeMap<usize, (bool, FusedChunkHits)> = BTreeMap::new();
    let mut next_chunk_idx = 0usize;
    let postings_left = Arc::new(AtomicUsize::new(crate::utils::trigram::MAX_POSTINGS));
    let indexing = !indexed_mask.is_empty();
    let mut newly_indexed_all: NewlyIndexedTrigrams = Vec::new();

    let spawn_chunk = |js: &mut JoinSet<FusedChunkOutput>,
                       idx: usize,
                       batch: Vec<FusedFileEntry>| {
        let specs_clone = Arc::clone(&specs_arc);
        let remaining = Arc::clone(&postings_left);
        let masks_clone = Arc::clone(&spec_masks_arc);
        let active_clone = Arc::clone(&active_queries);
        let stop_clone = Arc::clone(&global_stop);
        js.spawn_blocking(move || {
            let mut timed_out = false;
            let mut hits: FusedChunkHits = Vec::new();
            let mut chunk_trigrams: NewlyIndexedTrigrams = Vec::new();
            let mut wanted: Vec<usize> = Vec::with_capacity(specs_clone.len());
            for (file_idx, stamp, abs, rel_from_root, display_rel) in batch {
                if stop_clone.load(Ordering::Relaxed) || active_clone.load(Ordering::Relaxed) == 0 {
                    break;
                }
                if Instant::now() >= call_deadline {
                    timed_out = true;
                    break;
                }
                wanted.clear();
                for (si, spec) in specs_clone.iter().enumerate() {
                    if !spec.stop_flag.load(Ordering::Relaxed) && spec.matches_file(&rel_from_root)
                    {
                        wanted.push(si);
                    }
                }
                if wanted.is_empty() {
                    continue;
                }
                let (buf, mask_valid) = match read_scannable_file_bytes(
                    &abs,
                    indexing.then_some(rel_from_root),
                    stamp,
                    &remaining,
                    &mut chunk_trigrams,
                ) {
                    Ok(Some(b)) => b,
                    Ok(None) => continue,
                    Err(is_perm) => {
                        if is_perm {
                            for &si in &wanted {
                                hits.push((si, Err(true)));
                            }
                        }
                        continue;
                    }
                };
                let mut decoded_slot = LazyDecodedBuffer::Unloaded;
                for &si in &wanted {
                    let Some(spec) = specs_clone.get(si) else {
                        continue;
                    };
                    if spec.stop_flag.load(Ordering::Relaxed)
                        || (mask_valid
                            && masks_clone
                                .get(si)
                                .and_then(Option::as_ref)
                                .and_then(|m| m.get(file_idx))
                                == Some(&false))
                    {
                        continue;
                    }
                    if let Some(scanned) = scan_file_bytes(
                        &abs,
                        display_rel.clone(),
                        &buf,
                        &mut decoded_slot,
                        &spec.plan,
                    ) {
                        hits.push((si, Ok(scanned)));
                    }
                }
            }
            (idx, timed_out, hits, chunk_trigrams)
        });
    };

    let mut collectors: Vec<FusedCollector> = (0..specs_arc.len())
        .map(|_| FusedCollector::new())
        .collect();
    let mut chunk_timed_out = false;
    let mut dispatch_timed_out = false;
    let mut worker_error: Option<String> = None;

    while !dispatch_timed_out && join_set.len() + ready_chunks.len() < workers {
        let Some((idx, batch)) = chunks_iter.next() else {
            break;
        };
        if Instant::now() >= call_deadline {
            dispatch_timed_out = true;
            global_stop.store(true, Ordering::Relaxed);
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
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break;
            }
        };
        let (chunk_idx, this_chunk_timed_out, batch_hits, chunk_trigrams) = match joined {
            Ok(value) => value,
            Err(e) => {
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                worker_error = Some(format!("content scan batch failed: {e}"));
                break;
            }
        };
        newly_indexed_all.extend(chunk_trigrams);
        ready_chunks.insert(chunk_idx, (this_chunk_timed_out, batch_hits));

        while let Some((timed_out, batch_hits)) = ready_chunks.remove(&next_chunk_idx) {
            next_chunk_idx += 1;
            for (si, item_res) in batch_hits {
                let (Some(spec), Some(col)) = (specs_arc.get(si), collectors.get_mut(si)) else {
                    continue;
                };
                if col.cap_reached {
                    continue;
                }
                let item = match item_res {
                    Ok(v) => v,
                    Err(is_perm) => {
                        if is_perm {
                            col.permission_denied_count += 1;
                        }
                        continue;
                    }
                };
                if spec.summary {
                    if col.files.len() == spec.max_results {
                        col.cap_reached = true;
                        if !spec.stop_flag.swap(true, Ordering::Relaxed) {
                            active_queries.fetch_sub(1, Ordering::Relaxed);
                        }
                        continue;
                    }
                    col.files.push(FileMatches {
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
                    col.any_file_truncated = true;
                }
                if col.total_matches + item.matched_lines.len() > spec.max_results {
                    let remaining = spec.max_results.saturating_sub(col.total_matches);
                    if remaining > 0 {
                        let kept = item.matched_lines.get(..remaining).unwrap_or(&[]);
                        col.files.push(build_file_matches(
                            item.rel_file,
                            &item.lines,
                            kept,
                            spec.context_lines,
                            item.encoding,
                        ));
                        col.total_matches += kept.len();
                    }
                    col.cap_reached = true;
                    if !spec.stop_flag.swap(true, Ordering::Relaxed) {
                        active_queries.fetch_sub(1, Ordering::Relaxed);
                    }
                    continue;
                }
                col.total_matches += item.matched_lines.len();
                col.files.push(build_file_matches(
                    item.rel_file,
                    &item.lines,
                    &item.matched_lines,
                    spec.context_lines,
                    item.encoding,
                ));
            }
            if active_queries.load(Ordering::Relaxed) == 0 {
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
            if timed_out {
                chunk_timed_out = true;
                global_stop.store(true, Ordering::Relaxed);
                join_set.abort_all();
                break 'collect;
            }
        }

        while !dispatch_timed_out
            && !global_stop.load(Ordering::Relaxed)
            && join_set.len() + ready_chunks.len() < workers
        {
            let Some((idx, batch)) = chunks_iter.next() else {
                break;
            };
            if Instant::now() >= call_deadline {
                dispatch_timed_out = true;
                global_stop.store(true, Ordering::Relaxed);
                break;
            }
            spawn_chunk(&mut join_set, idx, batch);
        }
    }

    if !newly_indexed_all.is_empty() {
        record_workspace_trigrams(search_root, trigram_gen, newly_indexed_all, call_deadline).await;
    }

    for (spec, mut col) in specs_arc.iter().zip(collectors) {
        let out = if let Some(ref err_msg) = worker_error {
            Err(err_msg.clone())
        } else {
            let mut scan_timed_out = false;
            if col.cap_reached {
                col.truncated = true;
            } else if chunk_timed_out || dispatch_timed_out {
                scan_timed_out = true;
                col.truncated = true;
            }
            Ok(ContentSearchResult {
                files: col.files,
                total_matches: col.total_matches,
                truncated: col.truncated || col.any_file_truncated || discovery_truncated,
                budget_exceeded: discovery_budget_exceeded || scan_timed_out,
                permission_denied: (col.permission_denied_count + walk_perm_denied) > 0,
            })
        };
        if let Some(entry) = results.get_mut(spec.slot) {
            *entry = Some(out);
        }
    }

    results
        .into_iter()
        .map(|r| r.unwrap_or_else(|| Err(String::from("fused content query missing result"))))
        .collect()
}
