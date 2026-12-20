use crate::outliners::brace_scanner::scan_braces_on_line;
use crate::outliners::lex::{next_char_len, re_captures, re_is_match};
use crate::outliners::types::{BraceLang, ScanState, SymbolEntry};
use crate::utils::utf16::{js_trim, utf16_len};

use super::{
    CLASS_FIELD_MODIFIERS, CLASS_FIELD_REST_RE, CLASS_STMT_SKIP_RE, EXPORT_CONST_ENUM_RE,
    EXPORT_CONST_RE, IDENT_RE, PY_STMT_KW_RE, SkeletonBlock, SkeletonLang, SkeletonPartialSpec,
    SkeletonUnitLabel, cap_skeleton_line, indent_width_4, js_trim_end, leading_ws,
    skeleton_brace_lang,
};

pub(super) fn render_type_block(
    lines: &[String],
    sym: &SymbolEntry,
    lang: SkeletonLang,
) -> Vec<String> {
    if lines.is_empty() || sym.start_line == 0 || sym.start_line > lines.len() {
        return Vec::new();
    }
    let s = sym.start_line - 1;
    let e = (lines.len() - 1).min(sym.end_line.saturating_sub(1));
    if e < s {
        return Vec::new();
    }
    if e - s < 15 {
        return lines.get(s..=e).unwrap_or(&[]).to_vec();
    }
    let cmt = if lang == SkeletonLang::Py { "#" } else { "//" };
    let last_trim = js_trim(&lines[e]);
    if last_trim == "}" || last_trim == "};" {
        let mut out = lines.get(s..s + 13).unwrap_or(&[]).to_vec();
        out.push(format!(
            "  {cmt} ... (L{}-L{})",
            sym.start_line + 13,
            sym.end_line.saturating_sub(1)
        ));
        out.push(lines[e].clone());
        return out;
    }
    let mut out = lines.get(s..s + 14).unwrap_or(&[]).to_vec();
    out.push(format!(
        "  {cmt} ... (L{}-L{})",
        sym.start_line + 14,
        sym.end_line
    ));
    out
}

pub(super) fn build_type_skeleton_block(
    doc_lines: Vec<String>,
    lines: &[String],
    sym: &SymbolEntry,
    lang: SkeletonLang,
) -> SkeletonBlock {
    let rendered = render_type_block(lines, sym, lang);
    let mut full_parts = doc_lines.clone();
    full_parts.extend(rendered);
    let full_text = full_parts.join("\n");

    if lines.is_empty() || sym.start_line == 0 || sym.start_line > lines.len() {
        return SkeletonBlock {
            text: full_text,
            partial: None,
        };
    }
    let s = sym.start_line - 1;
    let e = (lines.len() - 1).min(sym.end_line.saturating_sub(1));
    if e <= s {
        return SkeletonBlock {
            text: full_text,
            partial: None,
        };
    }

    let last_trim = js_trim(&lines[e]);
    let has_closing = last_trim == "}" || last_trim == "};";
    let interior_end_exclusive = if has_closing { e } else { e + 1 };
    let total_interior = interior_end_exclusive.saturating_sub(s + 1);
    if total_interior == 0 {
        return SkeletonBlock {
            text: full_text,
            partial: None,
        };
    }

    let max_stored = if has_closing { 12 } else { 13 };
    let slice_end = interior_end_exclusive.min(s + 1 + max_stored);
    let member_chunks = lines.get(s + 1..slice_end).unwrap_or(&[]).to_vec();
    let extra_omitted_count = total_interior.saturating_sub(member_chunks.len());
    let first_member_indent = member_chunks.first().map_or("", |m| leading_ws(m));
    let base_indent = lines.get(s).map_or("", |l| leading_ws(l));
    let member_indent = if first_member_indent.is_empty() {
        format!("{base_indent}  ")
    } else {
        first_member_indent.to_string()
    };
    let unit_label = if has_closing
        || matches!(
            sym.kind.as_str(),
            "interface" | "struct" | "enum" | "trait" | "record" | "protocol" | "union"
        ) {
        SkeletonUnitLabel::Members
    } else {
        SkeletonUnitLabel::Lines
    };

    SkeletonBlock {
        text: full_text,
        partial: Some(SkeletonPartialSpec {
            doc_lines,
            decl_lines: vec![lines[s].clone()],
            member_chunks,
            extra_omitted_count,
            closing_line: has_closing.then(|| lines[e].clone()),
            member_indent,
            unit_label,
        }),
    }
}

fn is_python_class_field_line(t: &str) -> bool {
    if t.is_empty() || utf16_len(t) > 300 || re_is_match(&PY_STMT_KW_RE, t) {
        return false;
    }
    let bytes = t.as_bytes();
    let mut eq_idx: Option<usize> = None;
    for i in 0..bytes.len() {
        if bytes[i] == b'='
            && (i == 0 || !matches!(bytes[i - 1], b'=' | b'!' | b'<' | b'>'))
            && bytes.get(i + 1).copied() != Some(b'=')
        {
            eq_idx = Some(i);
            break;
        }
    }
    let lhs = eq_idx.map_or(t, |idx| js_trim_end(t.get(..idx).unwrap_or("")));
    if lhs.is_empty() {
        return false;
    }
    if let Some(colon_idx) = lhs.find(':') {
        if js_trim(lhs.get(colon_idx + 1..).unwrap_or("")).is_empty() {
            return false;
        }
        let ident = js_trim_end(lhs.get(..colon_idx).unwrap_or(""));
        return re_is_match(&IDENT_RE, ident);
    }
    re_is_match(&IDENT_RE, lhs)
}

fn is_class_member_field_line(t: &str) -> bool {
    if t.is_empty() || utf16_len(t) > 300 {
        return false;
    }
    let core = t.strip_suffix(';').map_or(t, js_trim_end);
    if core.is_empty() {
        return false;
    }

    // Locate first single `=` assignment (excluding ==, !=, <=, >=, =>).
    let cbytes = core.as_bytes();
    let mut eq_idx: Option<usize> = None;
    for i in 0..cbytes.len() {
        if cbytes[i] == b'='
            && (i == 0 || !matches!(cbytes[i - 1], b'=' | b'!' | b'<' | b'>'))
            && !matches!(cbytes.get(i + 1).copied(), Some(b'=' | b'>'))
        {
            eq_idx = Some(i);
            break;
        }
    }

    let lhs = if let Some(idx) = eq_idx {
        if js_trim(core.get(idx + 1..).unwrap_or("")).is_empty() {
            return false;
        }
        let left = js_trim_end(core.get(..idx).unwrap_or(""));
        if left.is_empty() {
            return false;
        }
        left
    } else {
        core
    };

    // Split optional `: Type` annotation on first single `:` (preserving C++ `::`).
    let lbytes = lhs.as_bytes();
    let mut colon_idx: Option<usize> = None;
    for i in 0..lbytes.len() {
        if lbytes[i] == b':'
            && (i == 0 || lbytes[i - 1] != b':')
            && lbytes.get(i + 1).copied() != Some(b':')
        {
            colon_idx = Some(i);
            break;
        }
    }

    let decl_head = if let Some(idx) = colon_idx {
        let type_ann = js_trim(lhs.get(idx + 1..).unwrap_or(""));
        if type_ann.is_empty() || type_ann.contains('=') {
            return false;
        }
        let head = js_trim_end(lhs.get(..idx).unwrap_or(""));
        if head.is_empty() {
            return false;
        }
        head
    } else {
        lhs
    };

    // Strip leading field modifiers in a single linear pass (no regex backtracking).
    let dbytes = decl_head.as_bytes();
    let mut pos = 0usize;
    while pos < dbytes.len() {
        let mut word_end = pos;
        while word_end < dbytes.len() && dbytes[word_end].is_ascii_lowercase() {
            word_end += 1;
        }
        if word_end == pos || word_end >= dbytes.len() {
            break;
        }
        if !matches!(dbytes[word_end], b' ' | b'\t') {
            break;
        }
        let word = decl_head.get(pos..word_end).unwrap_or("");
        if !CLASS_FIELD_MODIFIERS.contains(&word) {
            break;
        }
        pos = word_end;
        while pos < dbytes.len() && matches!(dbytes[pos], b' ' | b'\t') {
            pos += 1;
        }
    }

    let rest = decl_head.get(pos..).unwrap_or("");
    re_is_match(&CLASS_FIELD_REST_RE, rest)
}

pub(super) struct ClassField {
    pub(super) line: usize,
    pub(super) text: String,
}

pub(super) fn scan_class_member_fields(
    lines: &[String],
    header_end_line: usize,
    class_end_line: usize,
    children: &[&SymbolEntry],
    lang: SkeletonLang,
    class_indent: usize,
) -> Vec<ClassField> {
    let mut fields: Vec<ClassField> = Vec::new();
    let mut child_cursor = 0usize;

    if lang == SkeletonLang::Py {
        let mut member_ind: Option<usize> = None;
        let max_ln = class_end_line.min(lines.len());
        let mut ln = header_end_line.saturating_add(1);
        while ln <= max_ln && fields.len() < 12 {
            while children.get(child_cursor).is_some_and(|c| c.end_line < ln) {
                child_cursor += 1;
            }
            if let Some(child) = children.get(child_cursor)
                && ln >= child.start_line
                && ln <= child.end_line
            {
                ln = child.end_line.saturating_add(1);
                continue;
            }
            let raw = &lines[ln - 1];
            let t = js_trim(raw);
            if !t.is_empty()
                && utf16_len(t) <= 300
                && !t.starts_with('#')
                && !t.starts_with("\"\"\"")
                && !t.starts_with("'''")
            {
                let ind = indent_width_4(raw);
                if ind > class_indent {
                    let target = *member_ind.get_or_insert(ind);
                    if ind == target && is_python_class_field_line(t) {
                        fields.push(ClassField {
                            line: ln,
                            text: cap_skeleton_line(raw, 140),
                        });
                    }
                }
            }
            ln += 1;
        }
        return fields;
    }

    let mut state = ScanState::default();
    let b_lang = skeleton_brace_lang(lang);
    let mut depth = 0usize;
    let max_ln_excl = class_end_line.min(lines.len() + 1);
    let mut ln = header_end_line.saturating_add(1);
    while ln < max_ln_excl && fields.len() < 12 {
        while children.get(child_cursor).is_some_and(|c| c.end_line < ln) {
            child_cursor += 1;
        }
        if let Some(child) = children.get(child_cursor)
            && ln >= child.start_line
            && ln <= child.end_line
        {
            depth = 0;
            state.in_block_comment = false;
            state.block_comment_depth = 0;
            state.in_double_string = false;
            state.in_backtick = false;
            state.rust_raw_hashes = 0;
            ln = child.end_line.saturating_add(1);
            continue;
        }
        let raw = &lines[ln - 1];
        let skip = state.in_block_comment
            || state.in_backtick
            || state.in_double_string
            || state.rust_raw_hashes > 0
            || depth > 0;
        let scan = scan_braces_on_line(raw, &mut state, b_lang, false, false);
        depth = depth.saturating_add(scan.open).saturating_sub(scan.close);
        if skip || scan.open > scan.close {
            ln += 1;
            continue;
        }
        let t = js_trim(raw);
        if !t.is_empty()
            && utf16_len(t) <= 300
            && !t.starts_with("//")
            && !t.starts_with("/*")
            && !t.starts_with('*')
            && !t.contains('(')
            && !re_is_match(&CLASS_STMT_SKIP_RE, t)
            && is_class_member_field_line(t)
        {
            fields.push(ClassField {
                line: ln,
                text: cap_skeleton_line(raw, 140),
            });
        }
        ln += 1;
    }

    fields
}

/// Find the end line of a top-level `export const` declaration using
/// `scan_braces_on_line` so `[`/`]`, `{`/`}`, and `(`/`)` inside strings,
/// template literals, comments, or regex literals never corrupt delimiter
/// balance or swallow subsequent symbols.
fn find_balanced_const_end(lines: &[String], start_idx: usize) -> usize {
    let mut state = ScanState::default();
    let mut brace_depth: isize = 0;
    let mut bracket_depth: isize = 0;
    let mut paren_depth: isize = 0;
    let max_scan = lines.len().min(start_idx.saturating_add(2_000));

    for (offset, line) in lines
        .get(start_idx..max_scan)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let j = start_idx + offset;
        let scan = scan_braces_on_line(line, &mut state, BraceLang::Js, false, false);
        brace_depth += isize::try_from(scan.open).unwrap_or(isize::MAX)
            - isize::try_from(scan.close).unwrap_or(isize::MAX);
        bracket_depth += isize::try_from(scan.open_bracket).unwrap_or(isize::MAX)
            - isize::try_from(scan.close_bracket).unwrap_or(isize::MAX);
        paren_depth += isize::try_from(scan.open_paren).unwrap_or(isize::MAX)
            - isize::try_from(scan.close_paren).unwrap_or(isize::MAX);

        if brace_depth <= 0
            && bracket_depth <= 0
            && paren_depth <= 0
            && !state.in_backtick
            && !state.in_block_comment
            && state.template_expr_stack.is_empty()
        {
            if j == start_idx && scan.last_code_char == Some('=') && j + 1 < max_scan {
                continue;
            }
            return j + 1;
        }
    }

    // Unclosed delimiter (e.g. mid-edit syntax error): never swallow following symbols.
    start_idx + 1
}

pub(super) fn scan_top_level_exported_consts(
    lines: &[String],
    existing: &[SymbolEntry],
) -> Vec<SymbolEntry> {
    let mut extras: Vec<SymbolEntry> = Vec::new();
    let mut state = ScanState::default();

    // Build merged, sorted covered-line intervals so membership checks are O(1) amortized.
    let mut raw_ranges: Vec<(usize, usize)> = existing
        .iter()
        .map(|s| (s.start_line, s.end_line))
        .collect();
    raw_ranges.sort_unstable_by_key(|&(start, _)| start);
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(raw_ranges.len());
    for (s, e) in raw_ranges {
        if let Some(last) = merged.last_mut()
            && s <= last.1
        {
            last.1 = last.1.max(e);
        } else {
            merged.push((s, e));
        }
    }
    let mut range_cursor = 0usize;

    for (i, line) in lines.iter().enumerate() {
        let skip = state.in_block_comment || state.in_backtick;
        let _ = scan_braces_on_line(line, &mut state, BraceLang::Js, false, false);
        if skip || line.starts_with(' ') || line.starts_with('\t') {
            continue;
        }
        let Some(cap) = re_captures(&EXPORT_CONST_RE, line) else {
            continue;
        };
        let Some(name) = cap.get(1).map(|m| m.as_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        if re_is_match(&EXPORT_CONST_ENUM_RE, line) {
            continue;
        }
        let start_line = i + 1;
        while merged
            .get(range_cursor)
            .is_some_and(|&(_, e)| e < start_line)
        {
            range_cursor += 1;
        }
        if merged
            .get(range_cursor)
            .is_some_and(|&(s, e)| start_line >= s && start_line <= e)
        {
            continue;
        }
        let end_line = find_balanced_const_end(lines, i);
        extras.push(SymbolEntry {
            kind: "const".to_string(),
            name: name.to_string(),
            start_line,
            end_line,
            depth: 0,
            detail: None,
        });
    }

    extras
}

/// Locate the first top-level `{` or `[` on the RHS of an `export const` line
/// (after the assignment `=`, ignoring type annotations, strings, and comments).
pub(super) fn find_const_rhs_delimiter(line: &str) -> Option<(u8, usize)> {
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut brace = 0usize;
    let mut bracket = 0usize;
    let mut quote: Option<u8> = None;
    let mut in_block = false;
    let mut found_eq = false;
    let bytes = line.as_bytes();
    let mut k = 0usize;

    while k < bytes.len() {
        let ch = bytes[k];
        let next = bytes.get(k + 1).copied();
        if in_block {
            if ch == b'*' && next == Some(b'/') {
                in_block = false;
                k += 2;
            } else {
                k += if ch < 0x80 { 1 } else { next_char_len(line, k) };
            }
            continue;
        }
        if let Some(q) = quote {
            if ch == b'\\' {
                k += 1;
                if k < bytes.len() {
                    k += next_char_len(line, k);
                }
                continue;
            }
            if ch == q {
                quote = None;
            }
            k += if ch < 0x80 { 1 } else { next_char_len(line, k) };
            continue;
        }
        if ch == b'/' && next == Some(b'/') {
            break;
        }
        if ch == b'/' && next == Some(b'*') {
            in_block = true;
            k += 2;
            continue;
        }
        if matches!(ch, b'\'' | b'"' | b'`') {
            quote = Some(ch);
            k += 1;
            continue;
        }
        let prev = if k > 0 { Some(bytes[k - 1]) } else { None };
        if found_eq {
            match ch {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'<' => angle += 1,
                b'>' if prev != Some(b'=') && angle > 0 => angle -= 1,
                b'{' | b'[' if paren == 0 && angle == 0 => return Some((ch, k)),
                _ => {}
            }
        } else {
            match ch {
                b'(' => paren += 1,
                b')' => paren = paren.saturating_sub(1),
                b'{' => brace += 1,
                b'}' => brace = brace.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'<' => angle += 1,
                b'>' if prev != Some(b'=') && angle > 0 => angle -= 1,
                b'=' if prev != Some(b'=')
                    && prev != Some(b'!')
                    && next != Some(b'=')
                    && next != Some(b'>')
                    && angle == 0
                    && paren == 0
                    && brace == 0
                    && bracket == 0 =>
                {
                    found_eq = true;
                }
                _ => {}
            }
        }
        k += if ch < 0x80 { 1 } else { next_char_len(line, k) };
    }

    None
}
