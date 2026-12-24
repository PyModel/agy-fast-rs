//! Enclosing-symbol expansion (`enclosing: true`) for `batch_search`.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::outliners::{SymbolEntry, extract_symbols_from_lines};
use crate::utils::fs_utils::{
    DecodeTextBufferOptions, decode_text_buffer, fingerprint_from_meta, resolve_path,
};
use crate::utils::utf16::{slice_safe_chars, utf16_len};
use crate::utils::workspace_cache::{
    content_sha256, get_cached_outline_with_hash, set_cached_outline_with_hash,
};

use super::super::ExecutedQuerySection;
use super::super::content::FileMatches;
use super::super::dedup::{format_noisy_divider, is_noisy_file, partition_noisy_files};
use super::super::fit::{Block, BlockSection};
use super::symbol::{
    CountUnit, RenderItem, SymbolClassifier, cap_bucketed_items, create_budgeted_renderer,
};
use super::{
    MAX_ENC_LINES, MAX_ENCLOSING_CONCURRENCY, MAX_ENCLOSING_FILES, MAX_FILE_BYTES,
    SYMBOL_CAP_NO_DEFS_NOTE, SYMBOL_SCAN_CAP, SymbolBucket,
};

pub(crate) struct SymbolModeOpts<'a> {
    pub symbol: &'a str,
    pub case_sensitive: bool,
    pub max_results: usize,
}

pub(crate) struct EnclosingSectionOpts<'a> {
    pub symbol_mode: Option<&'a SymbolModeOpts<'a>>,
    pub group_noisy: bool,
    pub scan_truncated: bool,
    pub budget_exceeded: bool,
    pub use_outline_cache: bool,
    pub remaining_ms: u64,
}

fn find_innermost_symbol(symbols: &[SymbolEntry], ln: usize) -> Option<&SymbolEntry> {
    let mut best: Option<&SymbolEntry> = None;
    let mut best_span = usize::MAX;
    for s in symbols {
        if s.start_line > ln || ln > s.end_line {
            continue;
        }
        let span = s.end_line - s.start_line;
        let is_better = match best {
            None => true,
            Some(b) => {
                span < best_span
                    || (span == best_span
                        && (s.depth > b.depth
                            || (s.depth == b.depth && s.start_line > b.start_line)))
            }
        };
        if is_better {
            best = Some(s);
            best_span = span;
        }
    }
    best
}

fn fmt_code_line(lines: &[String], ln: usize, hit: bool) -> String {
    let raw = ln
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map_or("", String::as_str);
    let marker = if hit { '>' } else { ' ' };
    if utf16_len(raw) > 240 {
        format!("{marker} {ln}: {}...", slice_safe_chars(raw, 240))
    } else {
        format!("{marker} {ln}: {raw}")
    }
}

fn render_enclosing_block(
    sym: Option<&SymbolEntry>,
    hits: &[usize],
    lines: &[String],
    fallback: &str,
) -> (String, String, String) {
    let mut sorted: Vec<usize> = hits.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let hit_set: HashSet<usize> = sorted.iter().copied().collect();

    let Some(s) = sym else {
        let out: Vec<String> = sorted
            .iter()
            .map(|&ln| {
                if !lines.is_empty() {
                    fmt_code_line(lines, ln, true)
                } else if utf16_len(fallback) > 240 {
                    format!("> {ln}: {}...", slice_safe_chars(fallback, 240))
                } else {
                    format!("> {ln}: {fallback}")
                }
            })
            .collect();
        let first = out.first().cloned().unwrap_or_default();
        return (out.join("\n"), first.clone(), first);
    };

    let start = s.start_line.max(1);
    let max_end = if lines.is_empty() {
        s.end_line
    } else {
        lines.len()
    };
    let end = s.end_line.max(start).min(max_end);
    let range_str = if end > start {
        format!("L{start}-L{end}")
    } else {
        format!("L{start}")
    };
    let hdr = format!("  [{} {} {range_str}]", s.kind, s.name);
    let h0 = sorted.first().copied().unwrap_or(start);
    let h0_line = fmt_code_line(lines, h0, true);
    let mut compact_lines = vec![
        hdr.clone(),
        fmt_code_line(lines, start, hit_set.contains(&start)),
    ];
    if h0 != start {
        if h0 > start + 1 {
            compact_lines.push("  ...".to_string());
        }
        compact_lines.push(h0_line.clone());
    }
    let compact = compact_lines.join("\n");

    if end.saturating_sub(start) < MAX_ENC_LINES {
        let mut out = vec![hdr];
        for ln in start..=end {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        return (out.join("\n"), compact, h0_line);
    }

    let mut ivs: Vec<(usize, usize)> = vec![(start, (start + 2).min(end))];
    let mut omitted: Vec<usize> = Vec::new();
    for &hit in &sorted {
        let mut cand = ivs.clone();
        cand.push((hit.saturating_sub(3).max(start), (hit + 3).min(end)));
        cand.sort_unstable_by_key(|&(lo, _)| lo);
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in cand {
            if let Some(prev) = merged.last_mut()
                && lo <= prev.1 + 1
            {
                prev.1 = prev.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        let total: usize = merged.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        if total <= MAX_ENC_LINES {
            ivs = merged;
        } else {
            omitted.push(hit);
        }
    }

    let mut out = vec![hdr];
    let mut prev_end = 0usize;
    for (lo, hi) in ivs {
        if prev_end > 0 && lo > prev_end + 1 {
            out.push("  ...".to_string());
        }
        for ln in lo..=hi {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        prev_end = hi;
    }
    if !omitted.is_empty() {
        let preview: Vec<String> = omitted.iter().take(4).map(|l| format!("L{l}")).collect();
        let more = if omitted.len() > 4 { ",..." } else { "" };
        out.push(format!(
            "  ... (+{} more hits in symbol at {}{more})",
            omitted.len(),
            preview.join(",")
        ));
    } else if prev_end < end {
        out.push("  ...".to_string());
    }
    (out.join("\n"), compact, h0_line)
}

struct LoadedFileOutline {
    lines: Vec<String>,
    symbols: Vec<SymbolEntry>,
}

fn load_file_outline_sync(abs: &Path, use_cache: bool) -> Option<LoadedFileOutline> {
    let meta1 = std::fs::metadata(abs).ok()?;
    if !meta1.is_file() || meta1.len() > MAX_FILE_BYTES {
        return None;
    }
    let fp1 = fingerprint_from_meta(&meta1);
    let buf = std::fs::read(abs).ok()?;
    let label = abs.display().to_string();
    let decoded = decode_text_buffer(
        &buf,
        &DecodeTextBufferOptions {
            decode_utf16: false,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .ok()?;
    let lines: Vec<String> = decoded
        .content
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::to_string)
        .collect();
    let stable = if use_cache && u64::try_from(buf.len()).ok() == Some(meta1.len()) {
        std::fs::metadata(abs).is_ok_and(|meta2| fingerprint_from_meta(&meta2) == fp1)
    } else {
        false
    };
    let content_hash = content_sha256(&buf);
    let cached = if stable {
        let hit = get_cached_outline_with_hash(abs, fp1, Some(content_hash));
        crate::utils::telemetry::record_cache_event(
            crate::utils::telemetry::TelemetryCacheKind::Skeleton,
            hit.is_some(),
        );
        hit
    } else {
        None
    };
    let symbols = if let Some(entry) = cached {
        entry.symbols
    } else {
        let mut sym_lines = lines.clone();
        if let Some(first) = sym_lines.first_mut()
            && let Some(stripped) = first.strip_prefix('\u{FEFF}')
        {
            *first = stripped.to_string();
        }
        let extracted = extract_symbols_from_lines(&label, &sym_lines);
        if stable && !decoded.content.contains('\u{FFFD}') {
            set_cached_outline_with_hash(
                abs,
                fp1,
                lines.len(),
                decoded.encoding,
                extracted.clone(),
                Some(content_hash),
            );
        }
        extracted
    };
    Some(LoadedFileOutline { lines, symbols })
}

struct DedupEntry {
    file: String,
    sym: Option<SymbolEntry>,
    hits: Vec<usize>,
    fallback: String,
    bucket: Option<SymbolBucket>,
    noisy: bool,
}

pub(in super::super) async fn build_enclosing_section(
    header: String,
    base_cwd: &Path,
    files: &[FileMatches],
    opts: &EnclosingSectionOpts<'_>,
) -> ExecutedQuerySection {
    let (reordered, noisy_hits, noisy_files) = if opts.group_noisy {
        partition_noisy_files(files)
    } else {
        (Vec::new(), 0, 0)
    };
    let target_files = if opts.group_noisy {
        reordered.as_slice()
    } else {
        files
    };
    let classifier = opts
        .symbol_mode
        .map(|sm| SymbolClassifier::new(sm.symbol, sm.case_sensitive, opts.group_noisy));
    let mut unique_files: Vec<(String, usize, usize)> = Vec::new();
    let mut seen_files: HashSet<&str> = HashSet::new();

    for fm in target_files {
        if !seen_files.insert(fm.file.as_str()) {
            continue;
        }
        let mut has_match = false;
        let mut best_rank = SymbolBucket::ALL.len();
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            has_match = true;
            if let Some(ref cls) = classifier {
                best_rank = best_rank.min(
                    cls.classify(&fm.file, &line.text, fm.is_generated_header)
                        .rank(),
                );
            }
        }
        if has_match {
            let order = unique_files.len();
            unique_files.push((fm.file.clone(), best_rank, order));
        }
    }

    let mut to_inspect = unique_files.clone();
    if classifier.is_some() {
        to_inspect.sort_by_key(|&(_, rank, order)| (rank, order));
    }
    to_inspect.truncate(MAX_ENCLOSING_FILES);
    let inspected_count = to_inspect.len();

    let sem = Arc::new(Semaphore::new(MAX_ENCLOSING_CONCURRENCY));
    let call_stats = crate::utils::telemetry::current_call_stats();
    let mut join_set = JoinSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(opts.remaining_ms);
    let mut enclosing_timed_out = false;
    let use_outline_cache = opts.use_outline_cache;
    for (file, _, _) in to_inspect {
        if tokio::time::Instant::now() >= deadline {
            enclosing_timed_out = true;
            break;
        }
        let abs = resolve_path(&file, Some(base_cwd));
        let sem_clone = Arc::clone(&sem);
        let stats_clone = call_stats.clone();
        join_set.spawn(async move {
            let Ok(permit) = sem_clone.acquire_owned().await else {
                return (file, None);
            };
            let loaded = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                crate::utils::telemetry::with_sync_call_stats(stats_clone, || {
                    load_file_outline_sync(&abs, use_outline_cache)
                })
            })
            .await
            .ok()
            .flatten();
            (file, loaded)
        });
    }

    let mut file_data: HashMap<String, LoadedFileOutline> = HashMap::new();
    loop {
        match tokio::time::timeout_at(deadline, join_set.join_next()).await {
            Ok(Some(Ok((file, Some(data))))) => {
                file_data.insert(file, data);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                enclosing_timed_out = true;
                join_set.abort_all();
                break;
            }
        }
    }

    let mut dedup: IndexMap<String, DedupEntry> = IndexMap::new();
    let mut raw_match_count = 0usize;
    let mut def_match_count = 0usize;

    for fm in target_files {
        let data = file_data.get(&fm.file);
        let file_noisy = is_noisy_file(fm);
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let sym = data.and_then(|d| find_innermost_symbol(&d.symbols, line.line_number));
            let key = match sym {
                Some(s) => format!("{}\0{}\0{}", fm.file, s.start_line, s.end_line),
                None => format!("{}\0raw\0{}", fm.file, line.line_number),
            };
            let bucket = classifier
                .as_ref()
                .map(|cls| cls.classify(&fm.file, &line.text, fm.is_generated_header));
            if bucket == Some(SymbolBucket::Definitions) {
                def_match_count += 1;
            }
            if let Some(ex) = dedup.get_mut(&key) {
                ex.hits.push(line.line_number);
                if let (Some(b), Some(eb)) = (bucket, ex.bucket)
                    && b.rank() < eb.rank()
                {
                    ex.bucket = Some(b);
                }
            } else {
                dedup.insert(
                    key,
                    DedupEntry {
                        file: fm.file.clone(),
                        sym: sym.cloned(),
                        hits: vec![line.line_number],
                        fallback: line.text.clone(),
                        bucket,
                        noisy: file_noisy,
                    },
                );
            }
        }
    }

    let is_out_of_time = opts.budget_exceeded || enclosing_timed_out;
    let file_cap_note = (unique_files.len() > MAX_ENCLOSING_FILES).then(|| {
        format!(
            "enclosing expanded for {inspected_count} of {} matched files",
            unique_files.len()
        )
    });
    let noisy_note = (opts.group_noisy && noisy_files > 0).then(|| {
        format!("tests / mocks / generated: {noisy_hits} hit(s) in {noisy_files} file(s)")
    });
    let Some(sm) = opts.symbol_mode else {
        let mut emitted_noisy_divider = false;
        let blocks = dedup.into_values().map(|entry| {
            let lines = file_data
                .get(&entry.file)
                .map_or(&[][..], |data| data.lines.as_slice());
            let (body, compact_body, _) =
                render_enclosing_block(entry.sym.as_ref(), &entry.hits, lines, &entry.fallback);
            let mut hits = entry.hits;
            hits.sort_unstable();
            hits.dedup();
            let group_divider = if opts.group_noisy && entry.noisy && !emitted_noisy_divider {
                emitted_noisy_divider = true;
                Some(format_noisy_divider(noisy_hits, noisy_files))
            } else {
                None
            };
            Block {
                file: entry.file,
                hits,
                body,
                compact_body,
                group_divider,
            }
        });
        return BlockSection {
            header,
            blocks: blocks.collect(),
            is_capped: opts.scan_truncated,
            is_out_of_time,
            note: file_cap_note,
            footer: String::new(),
        }
        .into();
    };

    let mut items: Vec<RenderItem> = dedup
        .into_values()
        .map(|e| {
            let lines = file_data
                .get(&e.file)
                .map_or(&[][..], |d| d.lines.as_slice());
            let (body, compact_body, last_hit) =
                render_enclosing_block(e.sym.as_ref(), &e.hits, lines, &e.fallback);
            let unique_hits: HashSet<usize> = e.hits.into_iter().collect();
            RenderItem {
                bucket: e.bucket,
                file: e.file,
                body,
                compact_body: Some(compact_body),
                shrink_prefix: None,
                shrink_text: Some(last_hit),
                hit_count: unique_hits.len(),
            }
        })
        .collect();

    items.sort_by_key(|a| a.bucket.unwrap_or(SymbolBucket::Usages).rank());
    let (items, om_non_test, om_test) =
        cap_bucketed_items(items, sm.max_results, CountUnit::Blocks);

    let lead_note = if def_match_count == 0
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || opts.scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };
    let extra_note = match (file_cap_note, noisy_note) {
        (Some(cap), Some(noisy)) => Some(format!("{cap}; {noisy}")),
        (Some(cap), None) => Some(cap),
        (None, Some(noisy)) => Some(noisy),
        (None, None) => None,
    };
    let section = create_budgeted_renderer(
        header,
        items,
        CountUnit::Blocks,
        om_non_test,
        om_test,
        opts.scan_truncated,
        is_out_of_time,
        lead_note,
        extra_note,
    );
    ExecutedQuerySection::with_custom_fit(section.text, section.custom_fit)
}
