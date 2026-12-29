use crate::utils::read_session::{ActiveReadSession, RangeSegment};

use super::{
    BTreeMap, EmittedSpanCandidate, FileLoadPlan, HashMap, HashSet, OutlineMode, PathBuf,
    PreloadedFile, QualifiedSym, RawSliceRequest, ReadSlicesResult, RenderedSection,
    SLICE_TRUNCATION_TIP, SymbolEntry, SymbolSliceRequest, TruncateMode, Value,
    build_qualified_symbols, build_skeleton_section, compute_water_fill_budgets,
    contains_word_bounded, ensure_plan, extract_symbols_from_lines, f64_to_i64_sat,
    fit_sections_to_byte_budget_with_parts, fit_symbols, format_did_you_mean_suffix_sync,
    format_encoding_tag, format_f64_trunc_for_display, format_outline_truncation_footer,
    format_standard_outline_section, js_string_of_value, js_to_f64, js_trim,
    normalize_qualified_sep, normalize_symbol_query, pack_outline_to_budget,
    pack_skeleton_to_budget, preload_unique_files, record_emitted_within_fitted_sections,
    rel_display_path, resolve_path, utf16_len,
};
use crate::utils::spill::{ReserveSpillOptions, SpillToolName, is_spill_enabled, reserve_spill};

pub(super) struct RenderOptions<'a> {
    pub(super) spill_tool: SpillToolName,
    pub(super) outline_mode: OutlineMode,
    pub(super) max_chars: usize,
    pub(super) fallback: bool,
    pub(super) session: &'a mut ActiveReadSession,
}

pub(super) fn render_slices(
    base_cwd: &std::path::Path,
    outlines: &[String],
    slices: &[RawSliceRequest],
    symbol_requests: &[SymbolSliceRequest],
    opts: RenderOptions<'_>,
) -> ReadSlicesResult {
    let outline_mode = opts.outline_mode;
    let max_chars = opts.max_chars;
    let fallback = opts.fallback;
    let read_session = opts.session;
    let delta = !matches!(read_session, ActiveReadSession::Noop);
    let max_bytes = super::DEFAULT_INLINE_MAX_BYTES;
    let mut remaining_suggest_hints = 5usize;
    let mut section_entries: Vec<RenderedSection> = Vec::new();
    let mut emitted_candidates: Vec<EmittedSpanCandidate> = Vec::new();

    // Build parallel preload plan for all unique files across outlines, slices, and symbol requests.
    let mut plan_order: Vec<PathBuf> = Vec::new();
    let mut plan_map: HashMap<PathBuf, FileLoadPlan> = HashMap::new();

    for raw_path in outlines {
        let abs_path = resolve_path(raw_path, Some(base_cwd));
        let rel_path = rel_display_path(base_cwd, &abs_path);
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_symbols = true;
        if outline_mode == OutlineMode::Skeleton {
            entry.needs_full_lines = true;
            entry.needs_skeleton_cache_rel = Some(rel_path);
        } else {
            entry.needs_outline_cache_only = true;
        }
    }

    for req in slices {
        let (path_str, raw_ranges): (&str, Vec<Option<(Value, Value)>>) = match req {
            RawSliceRequest::Parsed { path, ranges } => {
                let mapped = ranges
                    .iter()
                    .map(|&(a, b)| {
                        let va = serde_json::Number::from_f64(a)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        let vb = serde_json::Number::from_f64(b)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        Some((va, vb))
                    })
                    .collect();
                (path.as_str(), mapped)
            }
            RawSliceRequest::RawObject(obj) => {
                let Some(ps) = obj.get("path").and_then(Value::as_str) else {
                    continue;
                };
                let Some(Value::Array(arr)) = obj.get("ranges") else {
                    continue;
                };
                if js_trim(ps).is_empty() || arr.is_empty() {
                    continue;
                }
                let mapped = arr
                    .iter()
                    .map(|r| match r {
                        Value::Array(pair) if pair.len() >= 2 => {
                            let a = pair.first().cloned().unwrap_or(Value::Null);
                            let b = pair.get(1).cloned().unwrap_or(Value::Null);
                            Some((a, b))
                        }
                        _ => None,
                    })
                    .collect();
                (ps, mapped)
            }
        };
        if js_trim(path_str).is_empty() || raw_ranges.is_empty() {
            continue;
        }
        let abs_path = resolve_path(path_str, Some(base_cwd));
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_outline_cache_only = false;
        entry.needs_skeleton_cache_rel = None;
        entry.needs_revision = true;
        let mut req_max_end = 0usize;
        for pair in raw_ranges.into_iter().flatten() {
            let sf = js_to_f64(&pair.0).trunc();
            let ef = js_to_f64(&pair.1).trunc();
            if sf.is_finite() && ef.is_finite() {
                let rs = f64_to_i64_sat(sf);
                let re = f64_to_i64_sat(ef);
                if re >= 1 && rs <= re {
                    let end_u = usize::try_from(re).unwrap_or(usize::MAX);
                    req_max_end = req_max_end.max(end_u);
                }
            }
        }
        entry.max_slice_end = Some(
            entry
                .max_slice_end
                .map_or(req_max_end, |prev| prev.max(req_max_end)),
        );
    }

    for req in symbol_requests {
        let abs_path = resolve_path(&req.path, Some(base_cwd));
        let entry = ensure_plan(&mut plan_map, &mut plan_order, abs_path);
        entry.needs_outline_cache_only = false;
        entry.needs_skeleton_cache_rel = None;
        entry.needs_full_lines = true;
        entry.needs_symbols = true;
        entry.needs_revision = true;
    }

    let plans: Vec<FileLoadPlan> = plan_order
        .into_iter()
        .filter_map(|p| plan_map.remove(&p))
        .collect();
    let mut preloaded = preload_unique_files(plans);

    // Process outlines
    for raw_path in outlines {
        let abs_path = resolve_path(raw_path, Some(base_cwd));
        let rel_path = rel_display_path(base_cwd, &abs_path);
        let heading = match outline_mode {
            OutlineMode::Skeleton => "Skeleton",
            OutlineMode::Outline => "Outline",
        };

        match preloaded.get_mut(&abs_path) {
            Some(Ok(PreloadedFile::CachedOutline {
                line_count,
                encoding,
                symbols,
            })) => {
                let built = format_standard_outline_section(
                    &rel_path,
                    *line_count,
                    symbols.clone(),
                    format_encoding_tag(*encoding),
                );
                section_entries.push(RenderedSection::from_built(built));
            }
            Some(Ok(PreloadedFile::CachedSkeleton(built))) => {
                section_entries.push(RenderedSection::from_built(built.clone()));
            }
            Some(Ok(PreloadedFile::Loaded { file, symbols })) => {
                file.record_served_bytes();
                let abs_str = abs_path.to_string_lossy();
                let syms = symbols.as_deref().map_or_else(
                    || extract_symbols_from_lines(&abs_str, &file.lines),
                    ToOwned::to_owned,
                );
                let encoding_tag = format_encoding_tag(file.encoding);
                let built = match outline_mode {
                    OutlineMode::Skeleton => build_skeleton_section(
                        &rel_path,
                        &abs_str,
                        &file.lines,
                        &syms,
                        encoding_tag,
                    ),
                    OutlineMode::Outline => format_standard_outline_section(
                        &rel_path,
                        file.total_lines,
                        syms,
                        encoding_tag,
                    ),
                };
                section_entries.push(RenderedSection::from_built(built));
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## {heading}: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            None => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## {heading}: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    // Process slices
    for req in slices {
        let (path_str, raw_ranges): (&str, Vec<Option<(Value, Value)>>) = match req {
            RawSliceRequest::Parsed { path, ranges } => {
                let mapped = ranges
                    .iter()
                    .map(|&(a, b)| {
                        let va = serde_json::Number::from_f64(a)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        let vb = serde_json::Number::from_f64(b)
                            .map_or(Value::String("NaN".to_string()), Value::Number);
                        Some((va, vb))
                    })
                    .collect();
                (path.as_str(), mapped)
            }
            RawSliceRequest::RawObject(obj) => {
                let Some(ps) = obj.get("path").and_then(Value::as_str) else {
                    section_entries.push(RenderedSection::Error {
                        full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                            .to_string(),
                    });
                    continue;
                };
                if js_trim(ps).is_empty() {
                    section_entries.push(RenderedSection::Error {
                        full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                            .to_string(),
                    });
                    continue;
                }
                let abs_path = resolve_path(ps, Some(base_cwd));
                let rel_path = rel_display_path(base_cwd, &abs_path);
                let Some(Value::Array(arr)) = obj.get("ranges") else {
                    section_entries.push(RenderedSection::Error {
                        full_text: format!(
                            "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                        ),
                    });
                    continue;
                };
                if arr.is_empty() {
                    section_entries.push(RenderedSection::Error {
                        full_text: format!(
                            "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                        ),
                    });
                    continue;
                }
                let mapped = arr
                    .iter()
                    .map(|r| match r {
                        Value::Array(pair) if pair.len() >= 2 => {
                            let a = pair.first().cloned().unwrap_or(Value::Null);
                            let b = pair.get(1).cloned().unwrap_or(Value::Null);
                            Some((a, b))
                        }
                        _ => None,
                    })
                    .collect();
                (ps, mapped)
            }
        };

        if js_trim(path_str).is_empty() {
            section_entries.push(RenderedSection::Error {
                full_text: "## Slice: (invalid)\nERROR: 'path' must be a non-empty string"
                    .to_string(),
            });
            continue;
        }
        let abs_path = resolve_path(path_str, Some(base_cwd));
        let rel_path = rel_display_path(base_cwd, &abs_path);
        if raw_ranges.is_empty() {
            section_entries.push(RenderedSection::Error {
                full_text: format!(
                    "## Slice: {rel_path}\nERROR: 'ranges' must be a non-empty array of [startLine, endLine] pairs"
                ),
            });
            continue;
        }

        match preloaded.get_mut(&abs_path) {
            Some(Ok(PreloadedFile::Loaded { file: loaded, .. })) => {
                let total_lines = loaded.total_lines;
                let total_lines_i = i64::try_from(total_lines).unwrap_or(i64::MAX);
                let header = format!(
                    "## Slice: {rel_path} ({total_lines} lines){}{}",
                    format_encoding_tag(loaded.encoding),
                    loaded.revision,
                );
                let mut section = super::preview::SliceSection::new(header, abs_path.clone());
                let mut has_valid_range = false;
                let mut has_served_lines = false;
                let mut emitted_intervals: BTreeMap<usize, usize> = BTreeMap::new();

                for range_opt in raw_ranges {
                    let Some((va, vb)) = range_opt else {
                        section.message("ERROR: each range must be [startLine, endLine]");
                        continue;
                    };
                    let raw_start_f = js_to_f64(&va).trunc();
                    let raw_end_f = js_to_f64(&vb).trunc();
                    if !raw_start_f.is_finite() || !raw_end_f.is_finite() {
                        section.message(format!(
                            "ERROR: invalid range [{}, {}]",
                            js_string_of_value(&va),
                            js_string_of_value(&vb)
                        ));
                        continue;
                    }
                    let raw_start = f64_to_i64_sat(raw_start_f);
                    let raw_end = f64_to_i64_sat(raw_end_f);
                    if raw_start > raw_end {
                        section.message(format!(
                            "ERROR: startLine ({}) > endLine ({})",
                            format_f64_trunc_for_display(raw_start_f),
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    if raw_end < 1 {
                        section.message(format!(
                            "ERROR: endLine ({}) must be >= 1",
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    let start = raw_start.max(1);
                    let end = total_lines_i.min(raw_end);
                    if start > total_lines_i {
                        has_valid_range = true;
                        section.message(format!(
                            "--- L{}-L{} (out of bounds; file has {total_lines} lines) ---",
                            format_f64_trunc_for_display(raw_start_f),
                            format_f64_trunc_for_display(raw_end_f)
                        ));
                        continue;
                    }
                    has_valid_range = true;
                    has_served_lines = true;
                    let start_u = usize::try_from(start).unwrap_or(1);
                    let end_u = usize::try_from(end).unwrap_or(1);

                    // Deduplicate lines already emitted by earlier overlapping ranges in this slice
                    // request using an ordered interval index (no rescan of all earlier ranges).
                    let mut uncovered: Vec<(usize, usize)> = Vec::new();
                    let mut cursor = start_u;
                    if let Some((_, &pe)) = emitted_intervals.range(..=start_u).next_back()
                        && pe >= cursor
                    {
                        cursor = pe.saturating_add(1);
                    }
                    if cursor <= end_u {
                        for (&is, &ie) in emitted_intervals.range(cursor..) {
                            if is > end_u {
                                break;
                            }
                            if is > cursor {
                                uncovered.push((cursor, is - 1));
                            }
                            if ie >= end_u {
                                cursor = end_u.saturating_add(1);
                                break;
                            }
                            cursor = cursor.max(ie.saturating_add(1));
                        }
                    }
                    if cursor <= end_u {
                        uncovered.push((cursor, end_u));
                    }

                    if uncovered.is_empty() {
                        section.message(format!("--- L{start_u}-L{end_u} (duplicate range) ---"));
                        continue;
                    }

                    for &(us, ue) in &uncovered {
                        let segments = if delta && !loaded.content_rev.is_empty() {
                            read_session.partition_range(&abs_path, &loaded.content_rev, us, ue)
                        } else {
                            vec![RangeSegment {
                                start: us,
                                end: ue,
                                already_seen: false,
                            }]
                        };
                        for seg in segments {
                            let (seg_s, seg_e) = (seg.start, seg.end);
                            if seg.already_seen {
                                section.message(format!(
                                    "unchanged (L{seg_s}-L{seg_e} already read in session)"
                                ));
                                continue;
                            }
                            let block_text = section.range(loaded, seg_s, seg_e);
                            if delta && !loaded.content_rev.is_empty() {
                                emitted_candidates.push(EmittedSpanCandidate {
                                    section_idx: section_entries.len(),
                                    abs_path: abs_path.clone(),
                                    rev: loaded.content_rev.clone(),
                                    start_line: seg_s,
                                    end_line: seg_e,
                                    block_text: block_text.to_owned(),
                                });
                            }
                        }
                    }

                    let mut new_start = start_u;
                    let mut new_end = end_u;
                    if let Some((&ps, &pe)) = emitted_intervals.range(..=new_start).next_back()
                        && pe.saturating_add(1) >= new_start
                    {
                        new_start = ps;
                        new_end = new_end.max(pe);
                        emitted_intervals.remove(&ps);
                    }
                    while let Some((&ns, &ne)) = emitted_intervals.range(new_start..).next() {
                        if ns > new_end.saturating_add(1) {
                            break;
                        }
                        new_end = new_end.max(ne);
                        emitted_intervals.remove(&ns);
                    }
                    emitted_intervals.insert(new_start, new_end);
                }

                if has_valid_range {
                    if has_served_lines {
                        loaded.record_served_bytes();
                    }
                    section_entries.push(RenderedSection::Slice(section));
                } else {
                    section_entries.push(RenderedSection::Error {
                        full_text: section.text,
                    });
                }
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## Slice: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            _ => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## Slice: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    // Process symbol body requests
    for req in symbol_requests {
        let abs_path = resolve_path(&req.path, Some(base_cwd));
        let rel_path = rel_display_path(base_cwd, &abs_path);

        match preloaded.get_mut(&abs_path) {
            Some(Ok(PreloadedFile::Loaded {
                file: loaded,
                symbols,
            })) => {
                let total_lines = loaded.total_lines;
                let abs_str = abs_path.to_string_lossy();
                let owned_syms;
                let all_symbols: &[SymbolEntry] = if let Some(s) = symbols.as_deref() {
                    s
                } else {
                    owned_syms = extract_symbols_from_lines(&abs_str, &loaded.lines);
                    &owned_syms
                };

                let qualified = build_qualified_symbols(all_symbols);

                let mut blocks: Vec<String> = Vec::new();
                let mut signatures = HashMap::new();
                let replay_path = if fallback {
                    super::preview::continuation_path(&abs_path)
                } else {
                    None
                };
                let mut has_symbol_hit = false;
                let mut answer_bytes = 0;
                let mut emitted_spans: HashSet<(usize, usize)> = HashSet::new();
                for raw_query in &req.names {
                    let q_raw = js_trim(raw_query);
                    let q_normalized = normalize_symbol_query(q_raw);
                    let q_norm = normalize_qualified_sep(&q_normalized);
                    let q_lower = q_normalized.to_lowercase();
                    let q_norm_lower = q_norm.to_lowercase();

                    let mut hits: Vec<&QualifiedSym<'_>> = qualified
                        .iter()
                        .filter(|it| {
                            it.exact_names
                                .iter()
                                .any(|n| n == q_raw || n == &q_normalized || n == &q_norm)
                        })
                        .collect();
                    if hits.is_empty() {
                        hits = qualified
                            .iter()
                            .filter(|it| {
                                it.exact_names_lower
                                    .iter()
                                    .any(|n| n == &q_lower || n == &q_norm_lower)
                            })
                            .collect();
                    }
                    if hits.is_empty() {
                        hits = qualified
                            .iter()
                            .filter(|it| {
                                it.sym.detail.as_deref().is_some_and(|d| {
                                    contains_word_bounded(&d.to_lowercase(), &q_lower)
                                })
                            })
                            .collect();
                    }

                    if hits.is_empty() {
                        let sample = qualified
                            .iter()
                            .take(12)
                            .map(|x| format!("{}(L{})", x.qualified_name, x.sym.start_line))
                            .collect::<Vec<_>>()
                            .join(", ");
                        let avail = if sample.is_empty() { "(none)" } else { &sample };
                        blocks.push(format!(
                            "--- Symbol '{q_raw}' NOT FOUND ---\nAvailable symbols: {avail}"
                        ));
                        continue;
                    }

                    // Prioritize multi-line definitions over single-line overload declarations.
                    hits.sort_by_key(|it| u8::from(it.sym.end_line <= it.sym.start_line));

                    has_symbol_hit = true;
                    let shown_count = hits.len().min(3);
                    for hit in hits.iter().take(shown_count) {
                        let start = hit.sym.start_line.max(1);
                        let end = total_lines.min(hit.sym.end_line);
                        let detail_tag = match hit.sym.detail.as_deref() {
                            Some(d) if !d.is_empty() => format!(" {d}"),
                            _ => String::new(),
                        };
                        if !emitted_spans.insert((start, end)) {
                            blocks.push(format!(
                                "--- [{}] {}{detail_tag} L{start}-L{end} (see earlier match) ---",
                                hit.sym.kind, hit.qualified_name
                            ));
                            continue;
                        }
                        if delta
                            && start <= end
                            && !loaded.content_rev.is_empty()
                            && read_session.is_covered(&abs_path, &loaded.content_rev, start, end)
                        {
                            blocks.push(format!(
                                "--- [{}] {}{detail_tag} ---\nunchanged (L{start}-L{end} already read in session)",
                                hit.sym.kind, hit.qualified_name
                            ));
                            continue;
                        }
                        let width = end.to_string().len();
                        if start < end
                            && let Some(path) = &replay_path
                        {
                            let first = loaded.lines.get(start - 1).map_or("", |s| s.trim());
                            let signature = first
                                .split_once('{')
                                .map_or(first, |(head, _)| head.trim_end());
                            let preview = crate::utils::utf16::slice_utf8_bytes(signature, 240);
                            signatures.insert(blocks.len(), format!(
                                "--- [{}] [skeleton] ---\nlineRanges: {path}:{start}-{end}\n{preview} …",
                                hit.sym.kind
                            ));
                        }
                        let mut snippet = Vec::with_capacity(end.saturating_sub(start) + 2);
                        snippet.push(format!(
                            "--- [{}] {}{detail_tag} L{start}-L{end} (of {total_lines}) ---",
                            hit.sym.kind, hit.qualified_name
                        ));
                        if start <= end {
                            for ln in start..=end {
                                let line_text = loaded.lines.get(ln - 1).map_or("", String::as_str);
                                snippet.push(format!("{ln:>width$}: {line_text}"));
                            }
                        }
                        let block_text = snippet.join("\n");
                        if start <= end {
                            // Only a rendered span and its preceding newline count as an answer.
                            answer_bytes += 1 + block_text.len();
                        }
                        if start <= end && !loaded.content_rev.is_empty() {
                            emitted_candidates.push(EmittedSpanCandidate {
                                section_idx: section_entries.len(),
                                abs_path: abs_path.clone(),
                                rev: loaded.content_rev.clone(),
                                start_line: start,
                                end_line: end,
                                block_text: block_text.clone(),
                            });
                        }
                        blocks.push(block_text);
                    }
                    if hits.len() > shown_count {
                        blocks.push(format!(
                            "... (+{} more matches for '{q_raw}')",
                            hits.len() - shown_count
                        ));
                    }
                }

                let mut full_text = format!(
                    "## Symbols: {rel_path} ({total_lines} lines){}{}",
                    format_encoding_tag(loaded.encoding),
                    loaded.revision
                );
                if answer_bytes > 0 {
                    answer_bytes += full_text.len();
                }
                let mut alternatives = Vec::new();
                for (index, block) in blocks.into_iter().enumerate() {
                    full_text.push('\n');
                    let start = full_text.len();
                    full_text.push_str(&block);
                    if let Some(short) = signatures.remove(&index)
                        && short.len() < block.len()
                        && utf16_len(&short) < utf16_len(&block)
                    {
                        alternatives.push((start..full_text.len(), short));
                    }
                }
                if has_symbol_hit {
                    loaded.record_served_bytes();
                    section_entries.push(RenderedSection::Symbols {
                        full_text,
                        answer_bytes,
                        alternatives,
                    });
                } else {
                    section_entries.push(RenderedSection::Error { full_text });
                }
            }
            Some(Err((msg, is_enoent))) => {
                let hint = if *is_enoent && remaining_suggest_hints > 0 {
                    remaining_suggest_hints -= 1;
                    format_did_you_mean_suffix_sync(&abs_path, base_cwd, false)
                } else {
                    String::new()
                };
                section_entries.push(RenderedSection::Error {
                    full_text: format!("## Symbols: {rel_path}\nERROR: {msg}{hint}"),
                });
            }
            _ => {
                section_entries.push(RenderedSection::Error {
                    full_text: format!(
                        "## Symbols: {rel_path}\nERROR: Failed to load file: {}",
                        abs_path.display()
                    ),
                });
            }
        }
    }

    let failed = section_entries.iter().filter(|s| s.is_error()).count();
    crate::utils::telemetry::record_batch_size(section_entries.len());
    crate::utils::telemetry::record_unanswered(failed);
    let all_sections_failed = failed == section_entries.len();
    let separator = "\n\n";
    let sep_count = section_entries.len().saturating_sub(1);
    let sep_chars = separator.len() * sep_count;
    let sep_bytes = separator.len() * sep_count;

    let char_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| utf16_len(s.full_text()))
        .collect();
    let byte_sizes: Vec<usize> = section_entries
        .iter()
        .map(|s| s.full_text().len())
        .collect();
    let raw_chars: usize = char_sizes.iter().sum::<usize>() + sep_chars;
    let raw_bytes: usize = byte_sizes.iter().sum::<usize>() + sep_bytes;
    let is_over_budget = raw_chars > max_chars || raw_bytes > max_bytes;

    if !is_over_budget {
        let joined = section_entries
            .into_iter()
            .map(RenderedSection::into_full_text)
            .collect::<Vec<_>>()
            .join(separator);
        for candidate in &emitted_candidates {
            read_session.record_emitted(
                &candidate.abs_path,
                &candidate.rev,
                candidate.start_line,
                candidate.end_line,
            );
        }
        return ReadSlicesResult {
            text: joined,
            is_error: false,
            all_sections_failed,
        };
    }

    // A clipped diagnostic is not saved file content, even if the whole reply spills to disk.
    let answer_bytes = section_entries
        .iter()
        .map(RenderedSection::answer_bytes)
        .filter(|&bytes| bytes != 0)
        .reduce(|total, bytes| total + separator.len() + bytes)
        .unwrap_or(0);
    crate::utils::telemetry::record_slice_answer_bytes(answer_bytes);
    crate::utils::telemetry::record_wire_clamped();

    let has_slices_or_symbols = !slices.is_empty() || !symbol_requests.is_empty();
    let is_multi_file_outline = outlines.len() > 1;
    let max_possible_footer = if has_slices_or_symbols {
        if is_multi_file_outline {
            Some(format!(
                "{}{SLICE_TRUNCATION_TIP}",
                format_outline_truncation_footer(
                    outlines.len(),
                    outlines.len(),
                    outline_mode,
                    true
                )
            ))
        } else {
            Some(SLICE_TRUNCATION_TIP.to_string())
        }
    } else if is_multi_file_outline {
        Some(format_outline_truncation_footer(
            outlines.len(),
            outlines.len(),
            outline_mode,
            false,
        ))
    } else {
        None
    };

    let (can_reserve_footer, reserved_chars, reserved_bytes) = match &max_possible_footer {
        Some(f) if max_chars > utf16_len(f) + 200 && max_bytes > f.len() + 200 => {
            (true, utf16_len(f), f.len())
        }
        _ => (false, 0, 0),
    };
    let body_max_chars_base = max_chars.saturating_sub(reserved_chars);
    let body_max_bytes_base = max_bytes.saturating_sub(reserved_bytes);

    let mut spill_reservation = if is_spill_enabled(None) {
        let mut full_spill_content = section_entries
            .iter()
            .map(RenderedSection::full_text)
            .collect::<Vec<_>>()
            .join(separator);
        if delta {
            full_spill_content.insert_str(
                0,
                "Delta output. Repeat with delta disabled to retrieve unchanged ranges.\n\n",
            );
        }
        reserve_spill(&ReserveSpillOptions {
            tool: opts.spill_tool,
            raw_content: &full_spill_content,
            total_max_chars: max_chars,
            total_max_bytes: max_bytes,
            available_body_chars: body_max_chars_base,
            available_body_bytes: body_max_bytes_base,
            min_body_chars: None,
            min_body_bytes: None,
            max_footer_share: None,
            env: None,
            now_ms: None,
        })
    } else {
        None
    };
    let (spill_footer_chars, spill_footer_bytes) = spill_reservation
        .as_ref()
        .map_or((0, 0), |r| (r.footer_chars, r.footer_bytes));
    let body_max_chars = body_max_chars_base.saturating_sub(spill_footer_chars);
    let body_max_bytes = body_max_bytes_base.saturating_sub(spill_footer_bytes);

    let avail_chars = body_max_chars.saturating_sub(sep_chars);
    let avail_bytes = body_max_bytes.saturating_sub(sep_bytes);
    let char_budgets = compute_water_fill_budgets(&char_sizes, avail_chars);
    let byte_budgets = compute_water_fill_budgets(&byte_sizes, avail_bytes);

    let mut truncated_outline_count = 0usize;
    let sections: Vec<String> = section_entries
        .into_iter()
        .enumerate()
        .map(|(idx, entry)| {
            let is_outline_section = idx < outlines.len();
            let c_size = char_sizes.get(idx).copied().unwrap_or(0);
            let b_size = byte_sizes.get(idx).copied().unwrap_or(0);
            let c_budget = char_budgets.get(idx).copied().unwrap_or(0);
            let b_budget = byte_budgets.get(idx).copied().unwrap_or(0);
            let exceeds_budget = c_size > c_budget || b_size > b_budget;
            match entry {
                RenderedSection::Slice(section) if exceeds_budget => {
                    section.fit(c_budget, b_budget)
                }
                RenderedSection::Outline {
                    header,
                    symbols,
                    full_text: _,
                } if exceeds_budget => {
                    let (text, truncated) =
                        pack_outline_to_budget(&header, &symbols, c_budget, b_budget);
                    if is_outline_section
                        && (truncated || utf16_len(&text) > c_budget || text.len() > b_budget)
                    {
                        truncated_outline_count += 1;
                    }
                    text
                }
                RenderedSection::Skeleton {
                    header,
                    blocks,
                    full_text: _,
                } if exceeds_budget => {
                    let packed = pack_skeleton_to_budget(&header, &blocks, c_budget, b_budget);
                    if is_outline_section
                        && (packed.truncated
                            || utf16_len(&packed.text) > c_budget
                            || packed.text.len() > b_budget)
                    {
                        truncated_outline_count += 1;
                    }
                    packed.text
                }
                RenderedSection::Symbols {
                    full_text,
                    alternatives,
                    ..
                } if exceeds_budget => fit_symbols(full_text, alternatives, c_budget, b_budget),
                other => {
                    if is_outline_section && exceeds_budget {
                        truncated_outline_count += 1;
                    }
                    other.into_full_text()
                }
            }
        })
        .collect();

    let (body, fitted_parts) = fit_sections_to_byte_budget_with_parts(
        &sections,
        body_max_chars,
        Some(body_max_bytes),
        separator,
        TruncateMode::Head,
    );

    let mut actual_footer = String::new();
    if can_reserve_footer {
        if has_slices_or_symbols {
            actual_footer = if is_multi_file_outline && truncated_outline_count > 0 {
                format!(
                    "{}{SLICE_TRUNCATION_TIP}",
                    format_outline_truncation_footer(
                        truncated_outline_count,
                        outlines.len(),
                        outline_mode,
                        true
                    )
                )
            } else {
                SLICE_TRUNCATION_TIP.to_string()
            };
        } else if is_multi_file_outline && truncated_outline_count > 0 {
            actual_footer = format_outline_truncation_footer(
                truncated_outline_count,
                outlines.len(),
                outline_mode,
                false,
            );
        }
    }

    record_emitted_within_fitted_sections(read_session, &fitted_parts, &emitted_candidates);

    let mut combined_footer = String::new();
    if !actual_footer.is_empty()
        && utf16_len(&body) + utf16_len(&actual_footer) + spill_footer_chars <= max_chars
        && body.len() + actual_footer.len() + spill_footer_bytes <= max_bytes
    {
        combined_footer.push_str(&actual_footer);
    }
    if let Some(mut reservation) = spill_reservation.take()
        && utf16_len(&body) + utf16_len(&combined_footer) + reservation.footer_chars <= max_chars
        && body.len() + combined_footer.len() + reservation.footer_bytes <= max_bytes
        && let Some(spill_footer) = reservation.commit_with_delta(delta)
    {
        crate::utils::telemetry::record_spilled_bytes(reservation.capped_bytes());
        combined_footer.push_str(&spill_footer);
    }

    if !combined_footer.is_empty()
        && utf16_len(&body) + utf16_len(&combined_footer) <= max_chars
        && body.len() + combined_footer.len() <= max_bytes
    {
        return ReadSlicesResult {
            text: format!("{body}{combined_footer}"),
            is_error: false,
            all_sections_failed,
        };
    }

    ReadSlicesResult {
        text: body,
        is_error: false,
        all_sections_failed,
    }
}
