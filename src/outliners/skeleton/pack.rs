use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::utf16_len;

use super::callables::{collapse_brace_callable, collapse_python_callable};
use super::imports_docs::{extract_preceding_doc, extract_skeleton_imports};
use super::members::{
    build_type_skeleton_block, find_const_rhs_delimiter, render_type_block,
    scan_class_member_fields, scan_top_level_exported_consts,
};
use super::{
    BuiltSkeletonSection, PackedSkeleton, SKELETON_CONTAINER_KINDS, SKELETON_TYPE_KINDS,
    SkeletonBlock, SkeletonLang, SkeletonPartialSpec, SkeletonUnitLabel, cap_skeleton_line,
    format_standard_outline_section, indent_width_4, js_trim_end, leading_ws,
    skeleton_lang_for_path,
};

enum MemberItem<'a> {
    Field { line: usize, text: String },
    Child { line: usize, sym: &'a SymbolEntry },
}

impl MemberItem<'_> {
    const fn line(&self) -> usize {
        match self {
            Self::Field { line, .. } | Self::Child { line, .. } => *line,
        }
    }
}

pub fn build_skeleton_section(
    rel_path: &str,
    ext_path: &str,
    lines: &[String],
    symbols: &[SymbolEntry],
    header_suffix: &str,
) -> BuiltSkeletonSection {
    let Some(lang) = skeleton_lang_for_path(ext_path) else {
        return format_standard_outline_section(
            rel_path,
            lines.len(),
            symbols.to_vec(),
            header_suffix,
        );
    };

    let extra_consts = if lang == SkeletonLang::Ts {
        scan_top_level_exported_consts(lines, symbols)
    } else {
        Vec::new()
    };
    if symbols.is_empty() && extra_consts.is_empty() {
        return format_standard_outline_section(
            rel_path,
            lines.len(),
            symbols.to_vec(),
            header_suffix,
        );
    }

    let mut all: Vec<SymbolEntry> = Vec::with_capacity(symbols.len() + extra_consts.len());
    all.extend(symbols.iter().cloned());
    all.extend(extra_consts);
    all.sort_by(|a, b| {
        a.start_line
            .cmp(&b.start_line)
            .then_with(|| a.depth.cmp(&b.depth))
            .then_with(|| b.end_line.cmp(&a.end_line))
    });

    let mut top_indices: Vec<usize> = Vec::new();
    let mut covered = 0usize;
    for (idx, sym) in all.iter().enumerate() {
        if sym.start_line <= covered {
            continue;
        }
        top_indices.push(idx);
        covered = covered.max(sym.end_line);
    }

    let header = format!(
        "## Skeleton: {rel_path} ({} lines){header_suffix}",
        lines.len()
    );
    let mut blocks: Vec<SkeletonBlock> = Vec::new();
    let imports = extract_skeleton_imports(lines, lang);
    if !imports.is_empty() {
        let text = imports.join("\n");
        let partial = if imports.len() > 1 {
            Some(SkeletonPartialSpec {
                doc_lines: Vec::new(),
                decl_lines: vec![imports[0].clone()],
                member_chunks: imports.get(1..).unwrap_or(&[]).to_vec(),
                extra_omitted_count: 0,
                closing_line: None,
                member_indent: String::new(),
                unit_label: SkeletonUnitLabel::Lines,
            })
        } else {
            None
        };
        blocks.push(SkeletonBlock { text, partial });
    }

    let mut prev_end = 0usize;
    for sym_idx in top_indices {
        let sym = &all[sym_idx];
        let doc_lines =
            extract_preceding_doc(lines, sym.start_line.saturating_sub(1), prev_end, lang);

        if SKELETON_TYPE_KINDS.contains(&sym.kind.as_str()) {
            blocks.push(build_type_skeleton_block(doc_lines, lines, sym, lang));
        } else if SKELETON_CONTAINER_KINDS.contains(&sym.kind.as_str()) {
            let mut children: Vec<&SymbolEntry> = Vec::new();
            let mut c_end = sym.start_line;
            for c in all.get(sym_idx + 1..).unwrap_or(&[]) {
                if c.start_line > sym.end_line {
                    break;
                }
                if c.start_line > sym.start_line
                    && c.end_line <= sym.end_line
                    && c.start_line > c_end
                {
                    children.push(c);
                    c_end = c_end.max(c.end_line);
                }
            }

            let hdr = if lang == SkeletonLang::Py {
                collapse_python_callable(lines, sym.start_line, sym.end_line, true)
            } else {
                collapse_brace_callable(lines, sym.start_line, sym.end_line, lang, true)
            };
            let start_line_str = lines
                .get(sym.start_line.saturating_sub(1))
                .map_or("", String::as_str);
            let ind = leading_ws(start_line_str);
            let fields = scan_class_member_fields(
                lines,
                hdr.header_end_line,
                sym.end_line,
                &children,
                lang,
                indent_width_4(start_line_str),
            );

            let mut members: Vec<MemberItem<'_>> =
                Vec::with_capacity(fields.len() + children.len());
            for f in fields {
                members.push(MemberItem::Field {
                    line: f.line,
                    text: f.text,
                });
            }
            for c in children {
                members.push(MemberItem::Child {
                    line: c.start_line,
                    sym: c,
                });
            }
            members.sort_by_key(MemberItem::line);

            let has_closing = lang != SkeletonLang::Py && sym.end_line > hdr.header_end_line;
            let closing_line = has_closing.then(|| format!("{ind}}}"));

            if members.is_empty() && sym.end_line > hdr.header_end_line {
                let mut parts = doc_lines;
                parts.extend(hdr.out_lines);
                if lang == SkeletonLang::Py {
                    parts.push(format!(
                        "{ind}    ... # L{}-L{}",
                        sym.start_line, sym.end_line
                    ));
                } else {
                    parts.push(format!(
                        "{ind}  // ... (L{}-L{})",
                        sym.start_line, sym.end_line
                    ));
                    parts.push(format!("{ind}}}"));
                }
                blocks.push(SkeletonBlock {
                    text: parts.join("\n"),
                    partial: None,
                });
            } else {
                let mut member_chunks: Vec<String> = Vec::new();
                let mut m_prev = hdr.header_end_line;
                for item in members {
                    match item {
                        MemberItem::Field { line, text } => {
                            member_chunks.push(text);
                            m_prev = m_prev.max(line);
                        }
                        MemberItem::Child { sym: c, .. } => {
                            let c_doc = extract_preceding_doc(
                                lines,
                                c.start_line.saturating_sub(1),
                                m_prev,
                                lang,
                            );
                            let c_body = if SKELETON_TYPE_KINDS.contains(&c.kind.as_str()) {
                                render_type_block(lines, c, lang)
                            } else if lang == SkeletonLang::Py {
                                collapse_python_callable(lines, c.start_line, c.end_line, false)
                                    .out_lines
                            } else {
                                collapse_brace_callable(
                                    lines,
                                    c.start_line,
                                    c.end_line,
                                    lang,
                                    false,
                                )
                                .out_lines
                            };
                            let mut c_parts = c_doc;
                            c_parts.extend(c_body);
                            member_chunks.push(c_parts.join("\n"));
                            m_prev = m_prev.max(c.end_line);
                        }
                    }
                }

                let mut chunk_lines: Vec<String> = Vec::with_capacity(
                    doc_lines.len()
                        + hdr.out_lines.len()
                        + member_chunks.len()
                        + usize::from(closing_line.is_some()),
                );
                chunk_lines.extend(doc_lines.iter().cloned());
                chunk_lines.extend(hdr.out_lines.iter().cloned());
                chunk_lines.extend(member_chunks.iter().cloned());
                if let Some(ref cl) = closing_line {
                    chunk_lines.push(cl.clone());
                }

                let first_member_line = member_chunks
                    .first()
                    .and_then(|m| m.split('\n').next())
                    .unwrap_or("");
                let detected_indent = leading_ws(first_member_line);
                let member_indent = if detected_indent.len() > ind.len() {
                    detected_indent.to_string()
                } else if lang == SkeletonLang::Py {
                    format!("{ind}    ")
                } else {
                    format!("{ind}  ")
                };

                let partial = if member_chunks.is_empty() {
                    None
                } else {
                    Some(SkeletonPartialSpec {
                        doc_lines,
                        decl_lines: hdr.out_lines,
                        member_chunks,
                        extra_omitted_count: 0,
                        closing_line,
                        member_indent,
                        unit_label: SkeletonUnitLabel::Members,
                    })
                };
                blocks.push(SkeletonBlock {
                    text: chunk_lines.join("\n"),
                    partial,
                });
            }
        } else if sym.kind == "const" {
            let mut chunk = doc_lines;
            let first = lines
                .get(sym.start_line.saturating_sub(1))
                .map_or("", String::as_str);
            if sym.end_line <= sym.start_line {
                chunk.push(cap_skeleton_line(first, 160));
            } else {
                match find_const_rhs_delimiter(first) {
                    Some((b'{', idx)) => {
                        let prefix = js_trim_end(first.get(..idx).unwrap_or(""));
                        chunk.push(format!(
                            "{prefix} {{ ... }} // L{}-L{}",
                            sym.start_line, sym.end_line
                        ));
                    }
                    Some((b'[', idx)) => {
                        let prefix = js_trim_end(first.get(..idx).unwrap_or(""));
                        chunk.push(format!(
                            "{prefix} [ ... ] // L{}-L{}",
                            sym.start_line, sym.end_line
                        ));
                    }
                    _ => {
                        let capped = cap_skeleton_line(js_trim_end(first), 120);
                        chunk.push(format!(
                            "{capped} ... // L{}-L{}",
                            sym.start_line, sym.end_line
                        ));
                    }
                }
            }
            blocks.push(SkeletonBlock {
                text: chunk.join("\n"),
                partial: None,
            });
        } else if lang == SkeletonLang::Py {
            let mut parts = doc_lines;
            parts.extend(
                collapse_python_callable(lines, sym.start_line, sym.end_line, false).out_lines,
            );
            blocks.push(SkeletonBlock {
                text: parts.join("\n"),
                partial: None,
            });
        } else {
            let mut parts = doc_lines;
            parts.extend(
                collapse_brace_callable(lines, sym.start_line, sym.end_line, lang, false).out_lines,
            );
            blocks.push(SkeletonBlock {
                text: parts.join("\n"),
                partial: None,
            });
        }

        prev_end = prev_end.max(sym.end_line);
    }

    let body = blocks
        .iter()
        .map(|b| b.text.as_str())
        .collect::<Vec<_>>()
        .join("\n\n");
    let full_text = format!("{header}\n{body}");
    BuiltSkeletonSection::Skeleton {
        header,
        blocks,
        full_text,
    }
}

fn pick_skeleton_outer_footer(
    omitted: usize,
    avail_chars: Option<usize>,
    avail_bytes: Option<usize>,
) -> Option<String> {
    let (ac, ab) = (avail_chars?, avail_bytes?);
    if omitted == 0 {
        return Some(String::new());
    }
    let candidates = [
        format!("\n... (+{omitted} more skeleton items omitted; use read_file)"),
        format!("\n... (+{omitted} more items omitted)"),
        format!("\n... (+{omitted} omitted)"),
    ];
    candidates
        .into_iter()
        .find(|cand| utf16_len(cand) <= ac && cand.len() <= ab)
}

fn pick_member_omission_line(
    omitted: usize,
    member_indent: &str,
    unit_label: SkeletonUnitLabel,
    avail_chars: Option<usize>,
    avail_bytes: Option<usize>,
) -> Option<String> {
    let (ac, ab) = (avail_chars?, avail_bytes?);
    let label = unit_label.as_str();
    let candidates = [
        format!("\n{member_indent}... (+{omitted} more {label} omitted)"),
        format!("\n... (+{omitted} {label} omitted)"),
        format!("\n... (+{omitted} omitted)"),
    ];
    candidates
        .into_iter()
        .find(|cand| utf16_len(cand) <= ac && cand.len() <= ab)
}

fn attempt_partial_spec(
    partial: &SkeletonPartialSpec,
    header_lines: &[String],
    avail_chars: usize,
    avail_bytes: usize,
    require_member: bool,
) -> Option<(String, usize)> {
    let close_str = partial
        .closing_line
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(|s| format!("\n{s}"))
        .unwrap_or_default();
    let close_chars = utf16_len(&close_str);
    let close_bytes = close_str.len();

    let hdr_text = header_lines.join("\n");
    let hdr_chars = utf16_len(&hdr_text);
    let hdr_bytes = hdr_text.len();
    if hdr_chars > avail_chars || hdr_bytes > avail_bytes {
        return None;
    }

    let mut used_chars = hdr_chars;
    let mut used_bytes = hdr_bytes;
    let mut picked_members: Vec<&str> = Vec::new();
    let mut chosen_omit = String::new();
    let has_close = !close_str.is_empty();

    for (k, chunk) in partial.member_chunks.iter().enumerate() {
        let c_chars = 1 + utf16_len(chunk);
        let c_bytes = 1 + chunk.len();
        let rem_omitted = partial.member_chunks.len() - (k + 1) + partial.extra_omitted_count;
        let next_chars = used_chars + c_chars;
        let next_bytes = used_bytes + c_bytes;

        if rem_omitted == 0 {
            if next_chars + close_chars <= avail_chars && next_bytes + close_bytes <= avail_bytes {
                picked_members.push(chunk.as_str());
                chosen_omit.clear();
            }
            break;
        }

        if let Some(omit_with_close) = pick_member_omission_line(
            rem_omitted,
            &partial.member_indent,
            partial.unit_label,
            avail_chars.checked_sub(next_chars + close_chars),
            avail_bytes.checked_sub(next_bytes + close_bytes),
        ) {
            picked_members.push(chunk.as_str());
            used_chars = next_chars;
            used_bytes = next_bytes;
            chosen_omit = omit_with_close;
            continue;
        }
        break;
    }

    if !picked_members.is_empty() {
        let tail_close = if has_close { close_str.as_str() } else { "" };
        let text = format!(
            "{hdr_text}\n{}{chosen_omit}{tail_close}",
            picked_members.join("\n")
        );
        if utf16_len(&text) <= avail_chars && text.len() <= avail_bytes {
            return Some((text, picked_members.len()));
        }
    }

    if require_member {
        return None;
    }

    // 0 members fit, but nothing else has been emitted for this file yet:
    // emit declaration header + member omission notice + optional closing brace.
    let total_omitted = partial.member_chunks.len() + partial.extra_omitted_count;
    if let Some(zero_omit_with_close) = pick_member_omission_line(
        total_omitted,
        &partial.member_indent,
        partial.unit_label,
        avail_chars.checked_sub(hdr_chars + close_chars),
        avail_bytes.checked_sub(hdr_bytes + close_bytes),
    ) {
        return Some((format!("{hdr_text}{zero_omit_with_close}{close_str}"), 0));
    }
    if let Some(zero_omit_no_close) = pick_member_omission_line(
        total_omitted,
        &partial.member_indent,
        partial.unit_label,
        avail_chars.checked_sub(hdr_chars),
        avail_bytes.checked_sub(hdr_bytes),
    ) {
        return Some((format!("{hdr_text}{zero_omit_no_close}"), 0));
    }

    None
}

fn pack_partial_skeleton_block(
    block: &SkeletonBlock,
    avail_chars: usize,
    avail_bytes: usize,
    require_member: bool,
) -> Option<String> {
    if avail_chars == 0 || avail_bytes == 0 {
        return None;
    }

    if let Some(ref partial) = block.partial {
        if !partial.doc_lines.is_empty() {
            let mut combined = partial.doc_lines.clone();
            combined.extend(partial.decl_lines.iter().cloned());
            let with_doc =
                attempt_partial_spec(partial, &combined, avail_chars, avail_bytes, require_member);
            if let Some((text, count)) = &with_doc
                && *count > 0
            {
                return Some(text.clone());
            }
            let no_doc = attempt_partial_spec(
                partial,
                &partial.decl_lines,
                avail_chars,
                avail_bytes,
                require_member,
            );
            if let Some((text, count)) = no_doc
                && (count > 0 || with_doc.is_none())
            {
                return Some(text);
            }
            return with_doc.map(|(text, _)| text);
        }
        return attempt_partial_spec(
            partial,
            &partial.decl_lines,
            avail_chars,
            avail_bytes,
            require_member,
        )
        .map(|(text, _)| text);
    }

    // Non-container multiline block fallback when nothing has been emitted yet.
    if require_member {
        return None;
    }
    let raw_lines: Vec<&str> = block.text.split('\n').collect();
    if raw_lines.len() <= 1 {
        return None;
    }
    let suffix = "\n... (truncated)";
    let suffix_chars = utf16_len(suffix);
    let suffix_bytes = suffix.len();
    let mut kept: Vec<&str> = Vec::new();
    let mut used_chars = 0usize;
    let mut used_bytes = 0usize;
    for line in raw_lines {
        let sep = usize::from(!kept.is_empty());
        let n_chars = used_chars + sep + utf16_len(line);
        let n_bytes = used_bytes + sep + line.len();
        if n_chars + suffix_chars <= avail_chars && n_bytes + suffix_bytes <= avail_bytes {
            kept.push(line);
            used_chars = n_chars;
            used_bytes = n_bytes;
        } else {
            break;
        }
    }
    if kept.is_empty() {
        None
    } else {
        Some(format!("{}{suffix}", kept.join("\n")))
    }
}

#[must_use]
pub fn pack_skeleton_to_budget(
    header: &str,
    blocks: &[SkeletonBlock],
    char_budget: usize,
    byte_budget: usize,
) -> PackedSkeleton {
    let full_text = if blocks.is_empty() {
        header.to_string()
    } else {
        let body = blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("{header}\n{body}")
    };
    if utf16_len(&full_text) <= char_budget && full_text.len() <= byte_budget {
        return PackedSkeleton {
            text: full_text,
            truncated: false,
        };
    }

    let mut picked: Vec<String> = Vec::new();
    let mut used_chars = utf16_len(header);
    let mut used_bytes = header.len();
    let mut outer_footer = String::new();
    let mut emitted_partial = false;

    for (i, block) in blocks.iter().enumerate() {
        let sep = if picked.is_empty() { 1 } else { 2 };
        let rem_after = blocks.len() - (i + 1);
        let n_chars = used_chars + sep + utf16_len(&block.text);
        let n_bytes = used_bytes + sep + block.text.len();

        if let Some(cand_footer) = pick_skeleton_outer_footer(
            rem_after,
            char_budget.checked_sub(n_chars),
            byte_budget.checked_sub(n_bytes),
        ) {
            picked.push(block.text.clone());
            used_chars = n_chars;
            used_bytes = n_bytes;
            outer_footer = cand_footer;
            continue;
        }

        // Block `i` overflowed intact: attempt graceful partial degradation.
        let mut chosen_partial: Option<String> = None;
        let mut chosen_footer = String::new();
        if rem_after == 0 {
            if let (Some(rem_c), Some(rem_b)) = (
                char_budget.checked_sub(used_chars + sep),
                byte_budget.checked_sub(used_bytes + sep),
            ) {
                chosen_partial =
                    pack_partial_skeleton_block(block, rem_c, rem_b, !picked.is_empty());
            }
        } else {
            let footer_cands = [
                format!("\n... (+{rem_after} more skeleton items omitted; use read_file)"),
                format!("\n... (+{rem_after} more items omitted)"),
                format!("\n... (+{rem_after} omitted)"),
            ];
            for fc in footer_cands {
                let (Some(rem_c), Some(rem_b)) = (
                    char_budget.checked_sub(used_chars + sep + utf16_len(&fc)),
                    byte_budget.checked_sub(used_bytes + sep + fc.len()),
                ) else {
                    continue;
                };
                if rem_c == 0 || rem_b == 0 {
                    continue;
                }
                if let Some(partial) =
                    pack_partial_skeleton_block(block, rem_c, rem_b, !picked.is_empty())
                {
                    chosen_partial = Some(partial);
                    chosen_footer = fc;
                    break;
                }
            }
        }

        if let Some(partial) = chosen_partial {
            picked.push(partial);
            outer_footer = chosen_footer;
            emitted_partial = true;
        } else if !picked.is_empty() {
            let total_omitted = blocks.len() - i;
            if let Some(recomputed) = pick_skeleton_outer_footer(
                total_omitted,
                char_budget.checked_sub(used_chars),
                byte_budget.checked_sub(used_bytes),
            ) {
                outer_footer = recomputed;
            }
        }
        break;
    }

    if !picked.is_empty() {
        return PackedSkeleton {
            text: format!("{header}\n{}{outer_footer}", picked.join("\n\n")),
            truncated: emitted_partial || !outer_footer.is_empty() || picked.len() < blocks.len(),
        };
    }

    let fallback_footer = pick_skeleton_outer_footer(
        blocks.len(),
        char_budget.checked_sub(utf16_len(header)),
        byte_budget.checked_sub(header.len()),
    );
    PackedSkeleton {
        text: match fallback_footer {
            Some(ref f) if !f.is_empty() => format!("{header}{f}"),
            _ => header.to_string(),
        },
        truncated: true,
    }
}
