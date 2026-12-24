//! Ranked code-aware BM25 search (`type: "bm25"`) for `batch_search` and
//! shared lexical seeding for Phase 5 `context_pack`.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use crate::tools::batch_search::content::{
    CompiledContentFilter, relative_file, should_include_hidden, walk_content_files_sync,
};
use crate::tools::batch_search::dedup::{
    JACCARD_THRESHOLD, is_low_entropy, jaccard_similarity, tokenize_code_snippet,
};
use crate::tools::batch_search::{OutputMode, QueryBudgetContext, SearchQuery, clamp_usize_opt};
use crate::utils::bm25::{
    Bm25Hit, CachedBm25Chunk, load_or_index_file_chunks_arc, prune_missing_files,
    score_bm25_chunk_groups,
};
use crate::utils::fs_utils::{relative_path, to_posix_path};
use crate::utils::utf16::{js_trim, slice_safe_chars, utf16_len};
use crate::utils::workspace_cache::norm_cache_path;

use super::RenderedSmartSection;

const DEFAULT_BM25_MAX_RESULTS: usize = 10;
const MAX_BM25_RESULTS: usize = 50;
const MAX_PREVIEW_CHARS: usize = 180;
const MAX_SNIPPET_LINE_CHARS: usize = 160;
const NOISY_GROUP_DIVIDER_PREFIX: &str = "--- tests / mocks / generated:";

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
    let filter = CompiledContentFilter::compile(query, !is_single_file, &root_rel)?;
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

    tokio::task::spawn_blocking(move || {
        crate::utils::telemetry::with_sync_call_stats(call_stats, || {
            let ctx = Bm25ExecCtx {
                header: &header,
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
    })
    .await
    .map_err(|err| format!("BM25 search task failed: {err}"))
}

fn execute_bm25_sync(ctx: &Bm25ExecCtx<'_>) -> RenderedSmartSection {
    let mut chunk_groups: Vec<Arc<[CachedBm25Chunk]>> = Vec::new();
    let mut budget_exceeded = false;

    if ctx.is_single_file {
        let rel = relative_file(ctx.base_cwd, ctx.search_root);
        if ctx.filter.matches_rel(&rel, true)
            && let Some(file_chunks) =
                load_or_index_file_chunks_arc(ctx.base_cwd, ctx.search_root, &rel)
        {
            chunk_groups.push(file_chunks);
        }
    } else {
        let walk_ms = ctx.budget.effective_walk_timeout_ms();
        let walked = walk_content_files_sync(
            ctx.search_root,
            ctx.base_cwd,
            ctx.include_hidden,
            walk_ms,
            ctx.budget,
        );
        budget_exceeded = walked.timed_out || walked.truncated || walked.dirs_truncated;
        let full_root_walk = !budget_exceeded && ctx.search_root == ctx.base_cwd;
        let mut live_abs_keys = if full_root_walk {
            Some(HashSet::with_capacity(walked.files.len()))
        } else {
            None
        };

        for rel_from_root in walked.files.iter() {
            if Instant::now() >= ctx.budget.call_deadline {
                budget_exceeded = true;
                live_abs_keys = None;
                break;
            }
            let abs = ctx.search_root.join(rel_from_root);
            if let Some(ref mut seen) = live_abs_keys {
                seen.insert(norm_cache_path(&abs));
            }
            let rel_root_posix = to_posix_path(Path::new(rel_from_root));
            if !ctx.filter.matches_rel(&rel_root_posix, false) {
                continue;
            }
            let rel_display = relative_file(ctx.base_cwd, &abs);
            if let Some(file_chunks) =
                load_or_index_file_chunks_arc(ctx.base_cwd, &abs, &rel_display)
            {
                chunk_groups.push(file_chunks);
            }
        }
        if let Some(live_keys) = live_abs_keys {
            prune_missing_files(ctx.base_cwd, &live_keys);
        }
    }

    let fetch_limit = if ctx.query.dedup == Some(true) || ctx.query.group_noisy == Some(true) {
        ctx.max_results.saturating_mul(3).min(150)
    } else {
        ctx.max_results
    };
    let mut hits = score_bm25_chunk_groups(&chunk_groups, &ctx.query.pattern, fetch_limit);

    let want_group_noisy = ctx.query.group_noisy == Some(true);
    let mut collapsed = 0usize;
    if ctx.query.dedup == Some(true) {
        // Prioritize non-noisy production chunks ahead of noisy test/mock/generated chunks
        // during near-duplicate collapse so production code always stays canonical.
        let mut indexed: Vec<(usize, Bm25Hit)> = hits.into_iter().enumerate().collect();
        indexed.sort_by_key(|(orig_idx, hit)| (hit.is_noisy, *orig_idx));
        let (mut kept, dedup_collapsed) = dedup_bm25_hits(indexed);
        collapsed = dedup_collapsed;
        if !want_group_noisy {
            kept.sort_by_key(|(orig_idx, _)| *orig_idx);
        }
        hits = kept.into_iter().map(|(_, hit)| hit).collect();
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

    hits.truncate(ctx.max_results);

    let budget_note = if budget_exceeded {
        "\n... [scan budget reached — narrow 'path' or 'glob']"
    } else {
        ""
    };

    if hits.is_empty() {
        let msg = if budget_exceeded {
            "(no matches before scan budget reached — narrow 'path' or 'glob')"
        } else {
            "(no matches)"
        };
        return RenderedSmartSection {
            text: format!("{}\n{msg}", ctx.header),
            custom_fit: None,
        };
    }

    let items = format_bm25_items(
        &hits,
        ctx.query.output_mode,
        ctx.query.enclosing == Some(true),
        want_group_noisy,
    );
    let dedup_note = if collapsed > 0 {
        format!("\n... [dedup: collapsed {collapsed} near-duplicate chunk(s)]")
    } else {
        String::new()
    };
    let footer = format!("{dedup_note}{budget_note}");
    let full_text = render_bm25_items(ctx.header, &items, items.len(), &footer);

    let header_arc: Arc<str> = Arc::from(ctx.header);
    let items_arc: Arc<[String]> = Arc::from(items);
    let footer_arc: Arc<str> = Arc::from(footer);
    let custom_fit = Box::new(
        move |max_chars: usize, max_bytes: usize| -> Option<String> {
            let mut count = items_arc.len();
            while count > 0 {
                let candidate = render_bm25_items(&header_arc, &items_arc, count, &footer_arc);
                if utf16_len(&candidate) <= max_chars && candidate.len() <= max_bytes {
                    return Some(candidate);
                }
                count -= 1;
            }
            let minimal = format!(
                "{header_arc}\n... [{} ranked hit(s) omitted]",
                items_arc.len()
            );
            (utf16_len(&minimal) <= max_chars && minimal.len() <= max_bytes).then_some(minimal)
        },
    );

    RenderedSmartSection {
        text: full_text,
        custom_fit: Some(custom_fit),
    }
}

fn dedup_bm25_hits(hits: Vec<(usize, Bm25Hit)>) -> (Vec<(usize, Bm25Hit)>, usize) {
    let mut kept: Vec<(usize, Bm25Hit)> = Vec::with_capacity(hits.len());
    let mut kept_tokens: Vec<BTreeSet<String>> = Vec::with_capacity(hits.len());
    let mut collapsed = 0usize;

    for (orig_idx, hit) in hits {
        let combined = hit.snippet_lines.join("\n");
        if is_low_entropy(&combined) && kept.len() >= 3 {
            collapsed += 1;
            continue;
        }
        let tokens = tokenize_code_snippet(&combined);
        let is_dup = !tokens.is_empty()
            && kept_tokens
                .iter()
                .any(|existing| jaccard_similarity(existing, &tokens) >= JACCARD_THRESHOLD);
        if is_dup {
            collapsed += 1;
            continue;
        }
        kept_tokens.push(tokens);
        kept.push((orig_idx, hit));
    }
    (kept, collapsed)
}

fn format_bm25_items(
    hits: &[Bm25Hit],
    output_mode: OutputMode,
    enclosing: bool,
    group_noisy: bool,
) -> Vec<String> {
    match output_mode {
        OutputMode::FilesWithMatches => {
            let mut seen = BTreeSet::new();
            let mut out = Vec::new();
            for hit in hits {
                if seen.insert(hit.rel_path.as_str()) {
                    out.push(hit.rel_path.clone());
                }
            }
            out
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
            order
                .into_iter()
                .map(|path| format!("{path}: {}", counts.get(path).copied().unwrap_or(0)))
                .collect()
        }
        OutputMode::Content => {
            let noisy_count = hits.iter().filter(|h| h.is_noisy).count();
            let mut noisy_divider_emitted = false;
            let mut out = Vec::with_capacity(hits.len());

            for (idx, hit) in hits.iter().enumerate() {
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
                } else if !hit.preview.is_empty() {
                    let clipped = clip_line(&hit.preview, MAX_PREVIEW_CHARS);
                    let _ = write!(entry, "\n   {clipped}");
                }
                out.push(entry);
            }
            out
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

fn render_bm25_items(header: &str, items: &[String], count: usize, footer: &str) -> String {
    let mut out = String::from(header);
    for item in items.iter().take(count) {
        out.push('\n');
        out.push_str(item);
    }
    let omitted = items.len().saturating_sub(count);
    if omitted > 0 {
        let _ = write!(out, "\n... (+{omitted} more ranked hit(s))");
    }
    out.push_str(footer);
    out
}
