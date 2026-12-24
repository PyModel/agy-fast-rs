//! Ranked code-aware BM25 search (`type: "bm25"`) for `batch_search` and
//! shared lexical seeding for Phase 5 `context_pack`.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::tools::batch_search::content::{
    CompiledContentFilter, PERMISSION_DENIED_WARNING, relative_file, should_include_hidden,
    walk_content_files_for_query_sync,
};
use crate::tools::batch_search::dedup::JACCARD_THRESHOLD;
use crate::tools::batch_search::{OutputMode, QueryBudgetContext, SearchQuery, clamp_usize_opt};
use crate::utils::bm25::{
    Bm25Hit, Bm25LoadOutcome, CachedBm25Chunk, load_or_index_file_chunks_detailed,
    prune_missing_files, score_bm25_chunk_groups_with_deadline,
};
use crate::utils::fs_utils::{relative_path, to_posix_path};
use crate::utils::utf16::{js_trim, slice_safe_chars, utf16_len};
use crate::utils::workspace_cache::norm_cache_path;

use super::RenderedSmartSection;

const DEFAULT_BM25_MAX_RESULTS: usize = 10;
const MAX_BM25_RESULTS: usize = 200;
const MAX_BM25_QUERY_CORPUS_BYTES: usize = 16 * 1024 * 1024;
const BUDGET_MESSAGE: &str = "(no matches before scan budget reached — narrow 'path' or 'glob')";
const MAX_PREVIEW_CHARS: usize = 180;
const MAX_SNIPPET_LINE_CHARS: usize = 160;
const NOISY_GROUP_DIVIDER_PREFIX: &str = "--- tests / mocks / generated:";

#[expect(
    clippy::cast_precision_loss,
    reason = "bounded chunk token counts fit cleanly in f64 mantissa"
)]
const fn usize_to_f64(value: usize) -> f64 {
    value as f64
}

struct Bm25ExecCtx<'a> {
    header: &'a str,
    query: &'a SearchQuery,
    filter: &'a CompiledContentFilter,
    search_root: &'a Path,
    base_cwd: &'a Path,
    is_single_file: bool,
    include_hidden: bool,
    max_results: usize,
    budget: &'a QueryBudgetContext,
}

#[derive(Default)]
struct CorpusCollection {
    chunk_groups: Vec<Arc<[CachedBm25Chunk]>>,
    live_corpus_bytes: usize,
    budget_exceeded: bool,
    permission_denied: bool,
    skipped_candidates: usize,
}

impl CorpusCollection {
    fn admit(&mut self, chunks: Arc<[CachedBm25Chunk]>, approx_bytes: usize) -> bool {
        let total = self.live_corpus_bytes.saturating_add(approx_bytes);
        if total > MAX_BM25_QUERY_CORPUS_BYTES {
            self.budget_exceeded = true;
            return false;
        }
        self.live_corpus_bytes = total;
        self.chunk_groups.push(chunks);
        true
    }
}

/// Executes a `batch_search` query with `type: "bm25"`.
pub(crate) async fn run_bm25_query(
    header: String,
    query: &SearchQuery,
    search_root: &Path,
    base_cwd: &Path,
    is_single_file: bool,
    budget: &QueryBudgetContext,
) -> Result<RenderedSmartSection, String> {
    let trimmed_pattern = js_trim(&query.pattern);
    if trimmed_pattern.is_empty() {
        return Err("BM25 'pattern' must be a non-empty search query".to_owned());
    }

    let root_rel = to_posix_path(&relative_path(base_cwd, search_root));
    let use_fast_prefix = !is_single_file
        && (root_rel.is_empty()
            || (!root_rel.starts_with("..") && !Path::new(&root_rel).is_absolute()));
    let filter = CompiledContentFilter::compile(query, use_fast_prefix, &root_rel)?;
    let max_results = clamp_usize_opt(
        query.max_results.as_ref(),
        1,
        MAX_BM25_RESULTS,
        DEFAULT_BM25_MAX_RESULTS,
    );
    let include_hidden = should_include_hidden(
        search_root,
        base_cwd,
        &[query.glob.as_deref(), query.path.as_deref()],
    );
    let query_clone = query.clone();
    let search_root_buf = search_root.to_path_buf();
    let base_cwd_buf = base_cwd.to_path_buf();
    let budget_clone = budget.clone();
    let call_stats = crate::utils::telemetry::current_call_stats();

    let worker_header = header.clone();
    let worker = tokio::task::spawn_blocking(move || {
        crate::utils::telemetry::with_sync_call_stats(call_stats, || {
            let ctx = Bm25ExecCtx {
                header: &worker_header,
                query: &query_clone,
                filter: &filter,
                search_root: &search_root_buf,
                base_cwd: &base_cwd_buf,
                is_single_file,
                include_hidden,
                max_results,
                budget: &budget_clone,
            };
            execute_bm25_sync(&ctx)
        })
    });
    await_bm25_worker(worker, budget.call_deadline, &header).await
}

async fn await_bm25_worker(
    mut worker: tokio::task::JoinHandle<RenderedSmartSection>,
    deadline: Instant,
    header: &str,
) -> Result<RenderedSmartSection, String> {
    if let Ok(result) = tokio::time::timeout_at(deadline.into(), &mut worker).await {
        return result.map_err(|err| format!("BM25 search task failed: {err}"));
    }
    // Abort queued work. Running workers also check the deadline cooperatively.
    worker.abort();
    Ok(RenderedSmartSection {
        text: format!("{header}\n{BUDGET_MESSAGE}"),
        custom_fit: None,
    })
}

fn collect_bm25_corpus(ctx: &Bm25ExecCtx<'_>) -> CorpusCollection {
    let mut out = CorpusCollection::default();
    if Instant::now() >= ctx.budget.call_deadline {
        out.budget_exceeded = true;
        return out;
    }

    let ingest_file = |abs: &Path, rel: &str, out: &mut CorpusCollection| -> bool {
        match load_or_index_file_chunks_detailed(ctx.base_cwd, abs, rel) {
            Bm25LoadOutcome::Loaded {
                chunks,
                approx_bytes,
            } => {
                return out.admit(chunks, approx_bytes);
            }
            Bm25LoadOutcome::BinaryOrEmpty => {}
            Bm25LoadOutcome::SkippedPermissionDenied => {
                out.permission_denied = true;
            }
            Bm25LoadOutcome::SkippedOversized
            | Bm25LoadOutcome::SkippedSymlink
            | Bm25LoadOutcome::SkippedUnreadable => {
                out.skipped_candidates = out.skipped_candidates.saturating_add(1);
            }
        }
        true
    };

    if ctx.is_single_file {
        let rel = relative_file(ctx.base_cwd, ctx.search_root);
        if ctx.filter.matches_rel(&rel, true) {
            let _ = ingest_file(ctx.search_root, &rel, &mut out);
        }
        if Instant::now() >= ctx.budget.call_deadline {
            out.budget_exceeded = true;
        }
        return out;
    }

    let walk_ms = ctx.budget.effective_walk_timeout_ms();
    if walk_ms == 0 {
        out.budget_exceeded = true;
        return out;
    }
    let has_narrowing_filter = ctx.query.file_type.is_some() || ctx.query.glob.is_some();
    let walked = walk_content_files_for_query_sync(
        has_narrowing_filter,
        ctx.filter,
        ctx.search_root,
        ctx.base_cwd,
        ctx.include_hidden,
        walk_ms,
        ctx.budget,
    );
    out.budget_exceeded = walked.timed_out || walked.truncated || walked.dirs_truncated;
    out.permission_denied = walked.permission_denied_count > 0;

    // Only prune cached entries on a complete, unfiltered walk rooted at `base_cwd`.
    let full_root_walk =
        !out.budget_exceeded && !has_narrowing_filter && ctx.search_root == ctx.base_cwd;
    let mut live_abs_keys = full_root_walk.then(|| HashSet::with_capacity(walked.files.len()));

    for rel_from_root in walked.files.iter() {
        if Instant::now() >= ctx.budget.call_deadline {
            out.budget_exceeded = true;
            live_abs_keys = None;
            break;
        }
        let abs = ctx.search_root.join(rel_from_root);
        if let Some(ref mut seen) = live_abs_keys {
            seen.insert(norm_cache_path(&abs));
        }
        let rel_display = relative_file(ctx.base_cwd, &abs);
        if !ingest_file(&abs, &rel_display, &mut out) {
            live_abs_keys = None;
            break;
        }
    }
    if Instant::now() >= ctx.budget.call_deadline {
        out.budget_exceeded = true;
    }
    if let Some(live_keys) = live_abs_keys {
        prune_missing_files(ctx.base_cwd, &live_keys);
    }
    out
}

fn execute_bm25_sync(ctx: &Bm25ExecCtx<'_>) -> RenderedSmartSection {
    let corpus = collect_bm25_corpus(ctx);
    let mut budget_exceeded = corpus.budget_exceeded;

    // Score all positive hits before output-mode aggregation, dedup, and noisy grouping so
    // `maxResults` applies to processed output rather than truncating inputs prematurely.
    let scored = score_bm25_chunk_groups_with_deadline(
        &corpus.chunk_groups,
        &ctx.query.pattern,
        usize::MAX,
        Some(ctx.budget.call_deadline),
    );
    if scored.timed_out {
        budget_exceeded = true;
    }
    let mut hits = scored.hits;

    let want_group_noisy = ctx.query.group_noisy == Some(true);
    let mut collapsed = 0usize;
    let mut dedup_skipped_budget = false;
    if ctx.query.dedup == Some(true) {
        // Prioritize non-noisy production chunks ahead of noisy test/mock/generated chunks
        // during near-duplicate collapse so production code always stays canonical.
        let mut indexed: Vec<(usize, Bm25Hit)> = hits.into_iter().enumerate().collect();
        indexed.sort_by_key(|(orig_idx, hit)| (hit.is_noisy, *orig_idx));
        match dedup_bm25_hits(indexed, ctx.budget.call_deadline) {
            DedupOutcome::Completed {
                mut kept,
                collapsed: dedup_collapsed,
            } => {
                collapsed = dedup_collapsed;
                if !want_group_noisy {
                    kept.sort_by_key(|(orig_idx, _)| *orig_idx);
                }
                hits = kept.into_iter().map(|(_, hit)| hit).collect();
            }
            DedupOutcome::TimedOut(mut original) => {
                dedup_skipped_budget = true;
                budget_exceeded = true;
                if !want_group_noisy {
                    original.sort_by_key(|(orig_idx, _)| *orig_idx);
                }
                hits = original.into_iter().map(|(_, hit)| hit).collect();
            }
        }
    } else if want_group_noisy {
        let mut source_hits = Vec::with_capacity(hits.len());
        let mut noisy_hits = Vec::new();
        for hit in hits {
            if hit.is_noisy {
                noisy_hits.push(hit);
            } else {
                source_hits.push(hit);
            }
        }
        source_hits.extend(noisy_hits);
        hits = source_hits;
    }

    let footer = build_bm25_footer(
        collapsed,
        dedup_skipped_budget,
        budget_exceeded,
        corpus.skipped_candidates,
        corpus.permission_denied,
    );

    if hits.is_empty() {
        let msg = if budget_exceeded {
            BUDGET_MESSAGE
        } else {
            "(no matches)"
        };
        let extra = build_empty_notes(corpus.skipped_candidates, corpus.permission_denied);
        return RenderedSmartSection {
            text: format!("{}\n{msg}{extra}", ctx.header),
            custom_fit: None,
        };
    }

    let (items, omitted_by_limit) = format_bm25_items(
        &hits,
        ctx.query.output_mode,
        ctx.query.enclosing == Some(true),
        want_group_noisy,
        ctx.max_results,
    );
    let item_noun = match ctx.query.output_mode {
        OutputMode::Content => "ranked hit(s)",
        OutputMode::FilesWithMatches | OutputMode::Count => "matching file(s)",
    };
    let full_text = render_bm25_items(
        ctx.header,
        &items,
        items.len(),
        omitted_by_limit,
        item_noun,
        &footer,
    );

    let header_arc: Arc<str> = Arc::from(ctx.header);
    let items_arc: Arc<[String]> = Arc::from(items);
    let footer_arc: Arc<str> = Arc::from(footer);
    let custom_fit = Box::new(
        move |max_chars: usize, max_bytes: usize| -> Option<String> {
            let mut count = items_arc.len();
            while count > 0 {
                let candidate = render_bm25_items(
                    &header_arc,
                    &items_arc,
                    count,
                    omitted_by_limit,
                    item_noun,
                    &footer_arc,
                );
                if utf16_len(&candidate) <= max_chars && candidate.len() <= max_bytes {
                    return Some(candidate);
                }
                count -= 1;
            }
            let total_omitted = items_arc.len().saturating_add(omitted_by_limit);
            let mut minimal = format!("{header_arc}\n... [{total_omitted} {item_noun} omitted]");
            if utf16_len(&minimal) > max_chars || minimal.len() > max_bytes {
                return None;
            }
            for warning in footer_arc.lines().filter(|line| !line.is_empty()) {
                if minimal.len() + 1 + warning.len() <= max_bytes
                    && utf16_len(&minimal) + 1 + utf16_len(warning) <= max_chars
                {
                    minimal.push('\n');
                    minimal.push_str(warning);
                }
            }
            Some(minimal)
        },
    );

    RenderedSmartSection {
        text: full_text,
        custom_fit: Some(custom_fit),
    }
}

fn build_empty_notes(skipped_candidates: usize, permission_denied: bool) -> String {
    let mut out = String::new();
    if skipped_candidates > 0 {
        let _ = write!(
            out,
            "\n... [skipped {skipped_candidates} oversized/unreadable candidate file(s)]"
        );
    }
    if permission_denied {
        out.push_str(PERMISSION_DENIED_WARNING);
    }
    out
}

fn build_bm25_footer(
    collapsed: usize,
    dedup_skipped_budget: bool,
    budget_exceeded: bool,
    skipped_candidates: usize,
    permission_denied: bool,
) -> String {
    let mut out = String::new();
    if collapsed > 0 {
        let _ = write!(
            out,
            "\n... [dedup: collapsed {collapsed} near-duplicate chunk(s)]"
        );
    }
    if dedup_skipped_budget {
        out.push_str("\n... [dedup skipped — call budget reached]");
    }
    if skipped_candidates > 0 {
        let _ = write!(
            out,
            "\n... [skipped {skipped_candidates} oversized/unreadable candidate file(s)]"
        );
    }
    if permission_denied {
        out.push_str(PERMISSION_DENIED_WARNING);
    }
    if budget_exceeded {
        out.push_str("\n... [scan budget reached — narrow 'path' or 'glob']");
    }
    out
}

enum DedupOutcome {
    Completed {
        kept: Vec<(usize, Bm25Hit)>,
        collapsed: usize,
    },
    TimedOut(Vec<(usize, Bm25Hit)>),
}

fn sorted_jaccard_similarity(left: &[String], right: &[String]) -> f64 {
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let (mut i, mut j, mut intersection) = (0usize, 0usize, 0usize);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            Ordering::Less => i += 1,
            Ordering::Greater => j += 1,
            Ordering::Equal => {
                intersection += 1;
                i += 1;
                j += 1;
            }
        }
    }
    let union = left
        .len()
        .saturating_add(right.len())
        .saturating_sub(intersection);
    if union == 0 {
        0.0
    } else {
        usize_to_f64(intersection) / usize_to_f64(union)
    }
}

fn dedup_bm25_hits(hits: Vec<(usize, Bm25Hit)>, deadline: Instant) -> DedupOutcome {
    if Instant::now() >= deadline {
        return DedupOutcome::TimedOut(hits);
    }
    let mut kept_indices: Vec<usize> = Vec::with_capacity(hits.len());
    let mut collapsed = 0usize;

    for (pos, (_, hit)) in hits.iter().enumerate() {
        if Instant::now() >= deadline {
            return DedupOutcome::TimedOut(hits);
        }
        if hit.is_low_entropy && kept_indices.len() >= 3 {
            collapsed += 1;
            continue;
        }
        let tokens = hit.dedup_tokens.as_ref();
        let is_dup = !tokens.is_empty()
            && kept_indices.iter().any(|&kept_pos| {
                sorted_jaccard_similarity(hits[kept_pos].1.dedup_tokens.as_ref(), tokens)
                    >= JACCARD_THRESHOLD
            });
        if is_dup {
            collapsed += 1;
            continue;
        }
        kept_indices.push(pos);
    }

    let kept_set: HashSet<usize> = kept_indices.into_iter().collect();
    let kept = hits
        .into_iter()
        .enumerate()
        .filter_map(|(pos, item)| kept_set.contains(&pos).then_some(item))
        .collect();
    DedupOutcome::Completed { kept, collapsed }
}

fn format_bm25_items(
    hits: &[Bm25Hit],
    output_mode: OutputMode,
    enclosing: bool,
    group_noisy: bool,
    max_results: usize,
) -> (Vec<String>, usize) {
    match output_mode {
        OutputMode::FilesWithMatches => {
            let mut seen = BTreeSet::new();
            let mut all = Vec::new();
            for hit in hits {
                if seen.insert(hit.rel_path.as_str()) {
                    all.push(hit.rel_path.clone());
                }
            }
            let omitted = all.len().saturating_sub(max_results);
            all.truncate(max_results);
            (all, omitted)
        }
        OutputMode::Count => {
            let mut order = Vec::new();
            let mut counts: HashMap<&str, usize> = HashMap::new();
            for hit in hits {
                if !counts.contains_key(hit.rel_path.as_str()) {
                    order.push(hit.rel_path.as_str());
                }
                *counts.entry(hit.rel_path.as_str()).or_insert(0) += 1;
            }
            let omitted = order.len().saturating_sub(max_results);
            let out = order
                .into_iter()
                .take(max_results)
                .map(|path| format!("{path}: {}", counts.get(path).copied().unwrap_or(0)))
                .collect();
            (out, omitted)
        }
        OutputMode::Content => {
            let omitted = hits.len().saturating_sub(max_results);
            let shown = hits.get(..max_results).unwrap_or(hits);
            let noisy_count = shown.iter().filter(|h| h.is_noisy).count();
            let mut noisy_divider_emitted = false;
            let mut out = Vec::with_capacity(shown.len());

            for (idx, hit) in shown.iter().enumerate() {
                let mut entry = String::new();
                if group_noisy && hit.is_noisy && !noisy_divider_emitted {
                    noisy_divider_emitted = true;
                    let _ = writeln!(
                        entry,
                        "{NOISY_GROUP_DIVIDER_PREFIX} {noisy_count} ranked hit(s) ---"
                    );
                }
                let sym_tag = match (&hit.symbol_kind, &hit.symbol_name) {
                    (Some(kind), Some(name)) => format!(" [{kind}] {name}"),
                    (None, Some(name)) => format!(" {name}"),
                    _ => String::new(),
                };
                let _ = write!(
                    entry,
                    "{}. {}:{}-{}{sym_tag} (score {:.2})",
                    idx + 1,
                    hit.rel_path,
                    hit.start_line,
                    hit.end_line,
                    hit.score
                );
                if enclosing && !hit.snippet_lines.is_empty() {
                    for (offset, line) in hit.snippet_lines.iter().enumerate() {
                        let ln = hit.start_line.saturating_add(offset);
                        let clipped = clip_line(line, MAX_SNIPPET_LINE_CHARS);
                        let _ = write!(entry, "\n   {ln}: {clipped}");
                    }
                    let chunk_lines = hit
                        .end_line
                        .saturating_sub(hit.start_line)
                        .saturating_add(1);
                    let omitted_lines = chunk_lines.saturating_sub(hit.snippet_lines.len());
                    if omitted_lines > 0 {
                        let _ = write!(
                            entry,
                            "\n   ... (+{omitted_lines} more line(s), body truncated)"
                        );
                    }
                } else if !hit.preview.is_empty() {
                    let clipped = clip_line(&hit.preview, MAX_PREVIEW_CHARS);
                    let _ = write!(entry, "\n   {clipped}");
                }
                out.push(entry);
            }
            (out, omitted)
        }
    }
}

fn clip_line(text: &str, max_chars: usize) -> String {
    if utf16_len(text) <= max_chars {
        text.to_owned()
    } else {
        format!("{}...", slice_safe_chars(text, max_chars))
    }
}

fn render_bm25_items(
    header: &str,
    items: &[String],
    count: usize,
    omitted_by_limit: usize,
    item_noun: &str,
    footer: &str,
) -> String {
    let mut out = String::from(header);
    for item in items.iter().take(count) {
        out.push('\n');
        out.push_str(item);
    }
    let omitted = items
        .len()
        .saturating_sub(count)
        .saturating_add(omitted_by_limit);
    if omitted > 0 {
        let _ = write!(out, "\n... (+{omitted} more {item_noun})");
    }
    out.push_str(footer);
    out
}

#[cfg(test)]
mod corpus_tests {
    use super::*;

    #[test]
    fn corpus_cap_applies_to_first_and_later_files() {
        let mut corpus = CorpusCollection::default();
        assert!(!corpus.admit(Arc::from([]), MAX_BM25_QUERY_CORPUS_BYTES + 1));
        assert!(corpus.budget_exceeded);
        assert!(corpus.chunk_groups.is_empty());

        let mut corpus = CorpusCollection::default();
        assert!(corpus.admit(Arc::from([]), MAX_BM25_QUERY_CORPUS_BYTES));
        assert!(!corpus.admit(Arc::from([]), 1));
        assert!(corpus.budget_exceeded);
        assert_eq!(corpus.chunk_groups.len(), 1);
    }

    #[tokio::test]
    async fn pending_worker_cannot_hold_a_batch_after_its_deadline() -> Result<(), String> {
        let worker = tokio::spawn(std::future::pending::<RenderedSmartSection>());
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            await_bm25_worker(worker, Instant::now(), "query"),
        )
        .await
        .map_err(|err| err.to_string())??;
        assert!(result.text.starts_with("query\n"));
        assert!(result.text.contains("scan budget reached"));
        Ok(())
    }
}
