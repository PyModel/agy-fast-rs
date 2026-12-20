use std::collections::{HashMap, HashSet};

use crate::outliners::lex::next_char_at;
use crate::outliners::ts_js::extract_ts_js_symbols;
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::{floor_boundary, is_js_whitespace, js_trim};

use super::attrs::{
    RawBlockTag, TemplateMode, dedent_block_lines, extract_comment_landmark, find_closing_mustache,
    find_matching_brace, find_raw_block_close_tag, format_html_tag_label, is_js_script_type,
    parse_html_attrs,
};
use super::{
    COMPONENT_LANDMARK_RE, MAX_HTML_DEPTH, MAX_TAG_HEADER_SCAN, close_raw_skip_regex,
    extract_css_symbols_inner, find_char_in, find_in, is_html_container_tag, is_html_raw_skip_tag,
    is_html_semantic_tag, is_html_void_element, is_tag_name_byte,
};

struct OpenFrame {
    lower_tag: String,
    start_line: usize,
    emitted: bool,
    symbol_idx: Option<usize>,
}

fn push_frame(stack: &mut Vec<OpenFrame>, counts: &mut HashMap<String, usize>, frame: OpenFrame) {
    *counts.entry(frame.lower_tag.clone()).or_insert(0) += 1;
    stack.push(frame);
}

fn pop_frame(stack: &mut Vec<OpenFrame>, counts: &mut HashMap<String, usize>) -> Option<OpenFrame> {
    let frame = stack.pop()?;
    if let Some(count) = counts.get_mut(&frame.lower_tag) {
        if *count <= 1 {
            counts.remove(&frame.lower_tag);
        } else {
            *count -= 1;
        }
    }
    Some(frame)
}

#[inline]
fn offset_to_line_idx(line_starts: &[usize], pos: usize) -> usize {
    line_starts
        .partition_point(|&start| start <= pos)
        .saturating_sub(1)
}

pub(super) fn strip_bom_first_line(raw_lines: &[String]) -> Vec<String> {
    if let Some(first) = raw_lines.first()
        && let Some(stripped) = first.strip_prefix('\u{feff}')
    {
        let mut out = Vec::with_capacity(raw_lines.len());
        out.push(stripped.to_owned());
        out.extend(raw_lines.iter().skip(1).cloned());
        return out;
    }
    raw_lines.to_vec()
}

pub(super) fn extract_template_symbols(
    raw_lines: &[String],
    mode: TemplateMode,
) -> Vec<SymbolEntry> {
    if raw_lines.is_empty() {
        return Vec::new();
    }

    let lines = strip_bom_first_line(raw_lines);
    let text = lines.join("\n");
    let mut line_starts: Vec<usize> = Vec::with_capacity(lines.len());
    let mut acc = 0usize;
    for line in &lines {
        line_starts.push(acc);
        acc += line.len() + 1;
    }

    let mut symbols: Vec<SymbolEntry> = Vec::new();
    let mut stack: Vec<OpenFrame> = Vec::new();
    let mut stack_tag_counts: HashMap<String, usize> = HashMap::new();

    let mut emitted_count = 0usize;
    let mut no_close_single = false;
    let mut no_close_double = false;
    let mut no_close_script = false;
    let mut no_close_style = false;
    let mut no_close_body_brace = false;
    let mut no_close_mustache = false;
    let mut no_close_raw_skip: HashSet<String> = HashSet::new();
    let mut next_right_brace = text.find('}');
    let mut next_close_mustache = if mode == TemplateMode::Vue {
        text.find("}}")
    } else {
        None
    };

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        let Some(lt) = find_char_in(&text, '<', i) else {
            break;
        };

        // Skip template expressions in Svelte (`{...}`) and Vue (`{{...}}`) body text
        if mode == TemplateMode::Svelte && !no_close_body_brace {
            if let Some(brace_pos) = find_char_in(&text, '{', i)
                && brace_pos < lt
            {
                if next_right_brace.is_some_and(|nrb| nrb < brace_pos) {
                    next_right_brace = find_char_in(&text, '}', brace_pos);
                }
                match next_right_brace {
                    None => {
                        no_close_body_brace = true;
                    }
                    Some(nrb) if nrb < brace_pos.saturating_add(2000) => {
                        i = find_matching_brace(&text, brace_pos, 2000)
                            .map_or(brace_pos + 1, |end_b| end_b + 1);
                        continue;
                    }
                    Some(nrb) if nrb < lt => {
                        i = nrb + 1;
                        continue;
                    }
                    Some(_) => {}
                }
            }
        } else if mode == TemplateMode::Vue
            && !no_close_mustache
            && let Some(mustache_pos) = find_in(&text, "{{", i)
            && mustache_pos < lt
        {
            if next_close_mustache.is_some_and(|ncm| ncm < mustache_pos + 2) {
                next_close_mustache = find_in(&text, "}}", mustache_pos + 2);
            }
            match next_close_mustache {
                None => {
                    no_close_mustache = true;
                }
                Some(ncm) if ncm < mustache_pos.saturating_add(2000) => {
                    i = find_closing_mustache(&text, mustache_pos, 2000)
                        .map_or(mustache_pos + 2, |end_m| end_m + 2);
                    continue;
                }
                Some(ncm) if ncm < lt => {
                    i = ncm + 2;
                    continue;
                }
                Some(_) => {}
            }
        }

        i = lt;
        let tail = text.get(i..).unwrap_or("");

        // 1. HTML comments: <!-- ... -->
        if tail.starts_with("<!--") {
            if tail.starts_with("<!-->") {
                i += 5;
                continue;
            }
            if tail.starts_with("<!--->") {
                i += 6;
                continue;
            }
            let start_line_idx = offset_to_line_idx(&line_starts, i);
            let std_close = find_in(&text, "-->", i + 4);
            let bang_close = find_in(&text, "--!>", i + 4);
            let close_choice = match (std_close, bang_close) {
                (Some(sc), Some(bc)) if sc <= bc => Some((sc, 3usize)),
                (_, Some(bc)) => Some((bc, 4usize)),
                (Some(sc), None) => Some((sc, 3usize)),
                (None, None) => None,
            };
            let Some((close_pos, close_len)) = close_choice else {
                break;
            };
            let end_line_idx = offset_to_line_idx(&line_starts, close_pos + close_len - 1);
            if start_line_idx == end_line_idx
                && close_len == 3
                && let Some(line_str) = lines.get(start_line_idx)
            {
                let line_trim = js_trim(line_str);
                if line_trim.starts_with("<!--")
                    && line_trim.ends_with("-->")
                    && find_in(line_trim, "-->", 4) == Some(line_trim.len().saturating_sub(3))
                    && let Some(inner) = text.get(i + 4..close_pos)
                    && let Some(landmark) = extract_comment_landmark(inner)
                {
                    let ln = start_line_idx + 1;
                    symbols.push(SymbolEntry {
                        kind: "section".to_owned(),
                        name: landmark.to_owned(),
                        start_line: ln,
                        end_line: ln,
                        depth: MAX_HTML_DEPTH.min(emitted_count),
                        detail: None,
                    });
                }
            }
            i = close_pos + close_len;
            continue;
        }

        // 2. CDATA: <![CDATA[ ... ]]>
        if tail.starts_with("<![CDATA[") {
            i = find_in(&text, "]]>", i + 9).map_or(len, |close_pos| close_pos + 3);
            continue;
        }

        // 3. Processing instruction <?...?> or Doctype/declaration <!...>
        let next_byte = bytes.get(i + 1).copied();
        if next_byte == Some(b'?') {
            i = find_in(&text, "?>", i + 2).map_or_else(
                || find_char_in(&text, '>', i + 2).map_or(len, |gt| gt + 1),
                |pi| pi + 2,
            );
            continue;
        }
        if next_byte == Some(b'!') {
            let mut quote: Option<u8> = None;
            let mut j = i + 2;
            while let Some(&b) = bytes.get(j) {
                if let Some(q) = quote {
                    if b == q || b == b'\n' {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'>' {
                    j += 1;
                    break;
                }
                j += 1;
            }
            i = j;
            continue;
        }

        // 4. Closing tag: </tagName>
        if next_byte == Some(b'/') {
            let name_start = i + 2;
            if !bytes.get(name_start).is_some_and(u8::is_ascii_alphabetic) {
                i += 2;
                continue;
            }
            let mut j = name_start + 1;
            while bytes.get(j).copied().is_some_and(is_tag_name_byte) {
                j += 1;
            }
            let close_lower_tag = text.get(name_start..j).unwrap_or("").to_ascii_lowercase();
            while bytes.get(j).is_some_and(|&b| b != b'>') {
                j += 1;
            }
            if bytes.get(j) == Some(&b'>') {
                j += 1;
            }

            let close_line = offset_to_line_idx(&line_starts, i.max(j.saturating_sub(1))) + 1;

            if stack_tag_counts.get(&close_lower_tag).copied().unwrap_or(0) > 0
                && let Some(match_idx) = stack.iter().rposition(|f| f.lower_tag == close_lower_tag)
            {
                while stack.len() > match_idx + 1 {
                    if let Some(unclosed) = pop_frame(&mut stack, &mut stack_tag_counts)
                        && unclosed.emitted
                    {
                        emitted_count = emitted_count.saturating_sub(1);
                        if let Some(sym_idx) = unclosed.symbol_idx
                            && let Some(sym) = symbols.get_mut(sym_idx)
                        {
                            let candidate = if close_line > unclosed.start_line {
                                close_line - 1
                            } else {
                                unclosed.start_line
                            };
                            sym.end_line = sym.end_line.max(candidate);
                        }
                    }
                }
                if let Some(matched) = pop_frame(&mut stack, &mut stack_tag_counts)
                    && matched.emitted
                {
                    emitted_count = emitted_count.saturating_sub(1);
                    if let Some(sym_idx) = matched.symbol_idx
                        && let Some(sym) = symbols.get_mut(sym_idx)
                    {
                        sym.end_line = sym.end_line.max(close_line);
                    }
                }
            }

            i = j;
            continue;
        }

        // 5. Opening tag: <tagName ...> or <tagName ... />
        if !next_byte.is_some_and(|b| b.is_ascii_alphabetic()) {
            i += 1;
            continue;
        }

        let tag_start = i;
        let mut name_end = i + 1;
        while bytes.get(name_end).copied().is_some_and(is_tag_name_byte) {
            name_end += 1;
        }
        if let Some((after_ch, _)) = next_char_at(&text, name_end)
            && !(is_js_whitespace(after_ch) || matches!(after_ch, '/' | '>'))
        {
            i = name_end;
            continue;
        }

        let raw_tag = text.get(i + 1..name_end).unwrap_or("");
        let lower_tag = raw_tag.to_ascii_lowercase();

        // Scan tag header to unquoted closing `>` with bounded linear brace tracking
        let header_limit = floor_boundary(&text, name_end.saturating_add(MAX_TAG_HEADER_SCAN));
        let mut j = name_end;
        let mut quote: Option<char> = None;
        let mut brace_depth = 0usize;
        let mut brace_quote: Option<char> = None;
        let mut brace_escape = false;
        let mut last_unquoted_non_ws: Option<char> = None;
        let mut found_gt = false;

        while j < header_limit {
            let Some((c, step)) = next_char_at(&text, j) else {
                break;
            };
            if brace_depth > 0 {
                if brace_escape {
                    brace_escape = false;
                } else if let Some(bq) = brace_quote {
                    if c == '\\' {
                        brace_escape = true;
                    } else if c == bq {
                        brace_quote = None;
                    }
                } else if matches!(c, '"' | '\'' | '`') {
                    brace_quote = Some(c);
                } else if c == '{' {
                    brace_depth += 1;
                } else if c == '}' {
                    brace_depth -= 1;
                    if brace_depth == 0 {
                        last_unquoted_non_ws = Some('}');
                    }
                }
                j += step;
                continue;
            }
            if let Some(q) = quote {
                if c == q {
                    quote = None;
                }
                j += step;
                continue;
            }
            if (c == '"' || c == '\'') && last_unquoted_non_ws == Some('=') {
                if (c == '"' && !no_close_double) || (c == '\'' && !no_close_single) {
                    quote = Some(c);
                }
                last_unquoted_non_ws = Some(c);
                j += 1;
                continue;
            }
            if c == '{' {
                if next_right_brace.is_some_and(|nrb| nrb < j) {
                    next_right_brace = find_char_in(&text, '}', j);
                }
                if next_right_brace.is_none_or(|nrb| nrb >= header_limit) {
                    found_gt = false;
                    break;
                }
                brace_depth = 1;
                brace_quote = None;
                brace_escape = false;
                j += 1;
                continue;
            }
            if c == '<' {
                found_gt = false;
                break;
            }
            if (c == '&' && bytes.get(j + 1) == Some(&b'&'))
                || (c == '|' && bytes.get(j + 1) == Some(&b'|'))
                || (c == '=' && bytes.get(j + 1) == Some(&b'>'))
            {
                found_gt = false;
                break;
            }
            if c == '>' {
                found_gt = true;
                break;
            }
            if !is_js_whitespace(c) {
                last_unquoted_non_ws = Some(c);
            }
            j += step;
        }

        if !found_gt {
            if j == len {
                if quote == Some('"') {
                    no_close_double = true;
                } else if quote == Some('\'') {
                    no_close_single = true;
                }
            }
            i = tag_start + 1;
            continue;
        }

        let gt_pos = j;
        let self_closing = last_unquoted_non_ws == Some('/');
        let attr_end = if self_closing {
            text.get(..gt_pos)
                .and_then(|s| s.rfind('/'))
                .unwrap_or(gt_pos)
        } else {
            gt_pos
        };
        let raw_attr_slice = text.get(name_end..attr_end).unwrap_or("");
        let start_line_idx = offset_to_line_idx(&line_starts, tag_start);
        let open_end_line_idx = offset_to_line_idx(&line_starts, gt_pos);
        let start_line = start_line_idx + 1;
        let open_end_line = open_end_line_idx + 1;

        // Raw-text / RCDATA elements skipped without parsing as markup
        if is_html_raw_skip_tag(&lower_tag) {
            if self_closing || no_close_raw_skip.contains(&lower_tag) {
                i = gt_pos + 1;
                continue;
            }
            if let Some(close_match) =
                close_raw_skip_regex(&lower_tag).and_then(|re| re.find_at(&text, gt_pos + 1))
            {
                i = close_match.end();
            } else {
                no_close_raw_skip.insert(lower_tag);
                i = gt_pos + 1;
            }
            continue;
        }

        // Raw-text blocks with recursive symbol extraction: <script> and <style>
        if let Some(raw_block_tag) = match lower_tag.as_str() {
            "script" => Some(RawBlockTag::Script),
            "style" => Some(RawBlockTag::Style),
            _ => None,
        } {
            let parsed = parse_html_attrs(raw_attr_slice);
            let tag_depth = MAX_HTML_DEPTH.min(emitted_count);
            let label = format_html_tag_label(&lower_tag, &lower_tag, raw_attr_slice, &parsed);

            if self_closing {
                symbols.push(SymbolEntry {
                    kind: lower_tag,
                    name: label,
                    start_line,
                    end_line: open_end_line,
                    depth: tag_depth,
                    detail: None,
                });
                i = gt_pos + 1;
                continue;
            }

            let no_close_latch = match raw_block_tag {
                RawBlockTag::Script => no_close_script,
                RawBlockTag::Style => no_close_style,
            };
            let mut close_info: Option<(usize, usize)> = None;
            if !no_close_latch {
                let allow_line_comments = match raw_block_tag {
                    RawBlockTag::Script => true,
                    RawBlockTag::Style => parsed.attrs.get("lang").copied().is_some_and(|lang| {
                        let norm = js_trim(lang).to_ascii_lowercase();
                        matches!(norm.as_str(), "scss" | "sass" | "less" | "stylus" | "styl")
                    }),
                };
                close_info =
                    find_raw_block_close_tag(&text, gt_pos + 1, raw_block_tag, allow_line_comments);
                if close_info.is_none() {
                    match raw_block_tag {
                        RawBlockTag::Script => no_close_script = true,
                        RawBlockTag::Style => no_close_style = true,
                    }
                }
            }

            let (close_start, end_line, next_pos) =
                if let Some((close_idx, close_end_pos)) = close_info {
                    (
                        close_idx,
                        start_line.max(offset_to_line_idx(&line_starts, close_end_pos - 1) + 1),
                        close_end_pos,
                    )
                } else if raw_block_tag == RawBlockTag::Script && parsed.attrs.contains_key("src") {
                    (gt_pos + 1, open_end_line, gt_pos + 1)
                } else {
                    (len, start_line.max(lines.len()), len)
                };

            symbols.push(SymbolEntry {
                kind: lower_tag,
                name: label,
                start_line,
                end_line,
                depth: tag_depth,
                detail: None,
            });

            let should_recurse = close_start > gt_pos + 1
                && (raw_block_tag == RawBlockTag::Style
                    || (!parsed.attrs.contains_key("src")
                        && is_js_script_type(parsed.attrs.get("type").copied())));

            if should_recurse {
                let close_line_idx = offset_to_line_idx(
                    &line_starts,
                    if close_start < len {
                        close_start
                    } else {
                        len.saturating_sub(1)
                    },
                );
                let mut inner_lines: Vec<String> = Vec::new();
                let inner_base_line_idx: usize;
                let mut has_first_rest = false;

                if open_end_line_idx == close_line_idx {
                    inner_base_line_idx = open_end_line_idx;
                    let single_inner = text.get(gt_pos + 1..close_start).unwrap_or("");
                    if !js_trim(single_inner).is_empty() {
                        inner_lines.push(single_inner.to_owned());
                    }
                } else {
                    let open_line_end = line_starts
                        .get(open_end_line_idx + 1)
                        .map_or(len, |&next_start| next_start.saturating_sub(1));
                    let first_rest = text.get(gt_pos + 1..open_line_end).unwrap_or("");
                    if js_trim(first_rest).is_empty() {
                        inner_base_line_idx = open_end_line_idx + 1;
                    } else {
                        inner_base_line_idx = open_end_line_idx;
                        inner_lines
                            .push(first_rest.trim_start_matches(is_js_whitespace).to_owned());
                        has_first_rest = true;
                    }
                    for line in lines
                        .iter()
                        .take(close_line_idx)
                        .skip(open_end_line_idx + 1)
                    {
                        inner_lines.push(line.clone());
                    }
                    if close_start < len {
                        let line_start_pos = line_starts.get(close_line_idx).copied().unwrap_or(0);
                        let last_prefix = text.get(line_start_pos..close_start).unwrap_or("");
                        if !js_trim(last_prefix).is_empty() {
                            inner_lines.push(last_prefix.to_owned());
                        }
                    } else if close_line_idx > open_end_line_idx
                        && let Some(last_line) = lines.get(close_line_idx)
                    {
                        inner_lines.push(last_line.clone());
                    }
                }

                if inner_lines.iter().any(|l| !js_trim(l).is_empty()) {
                    let dedented = dedent_block_lines(&inner_lines, has_first_rest);
                    let inner_syms = match raw_block_tag {
                        RawBlockTag::Script => extract_ts_js_symbols(&dedented),
                        RawBlockTag::Style => extract_css_symbols_inner(&dedented, true),
                    };
                    for sym in inner_syms {
                        let child_start = sym.start_line + inner_base_line_idx;
                        let child_end = child_start.max(sym.end_line + inner_base_line_idx);
                        symbols.push(SymbolEntry {
                            kind: sym.kind,
                            name: sym.name,
                            start_line: child_start,
                            end_line: child_end,
                            depth: MAX_HTML_DEPTH.min(tag_depth + 1 + sym.depth),
                            detail: None,
                        });
                    }
                }
            }

            i = next_pos;
            continue;
        }

        let is_void = is_html_void_element(&lower_tag);
        let is_component = COMPONENT_LANDMARK_RE
            .as_ref()
            .is_some_and(|re| re.is_match(raw_tag));
        let is_semantic = is_html_semantic_tag(&lower_tag);
        let is_container = is_html_container_tag(&lower_tag);

        let mut should_emit = false;
        let mut emitted_symbol_idx: Option<usize> = None;

        if is_component || is_semantic || is_container {
            let parsed = parse_html_attrs(raw_attr_slice);
            let has_identity_attr = parsed
                .attrs
                .get("id")
                .is_some_and(|v| !js_trim(v).is_empty())
                || parsed
                    .attrs
                    .get("data-testid")
                    .is_some_and(|v| !js_trim(v).is_empty())
                || parsed
                    .attrs
                    .get("role")
                    .is_some_and(|v| !js_trim(v).is_empty());
            let keep_template = lower_tag != "template"
                || emitted_count == 0
                || parsed.vue_slot.is_some()
                || has_identity_attr;

            if keep_template && (is_component || is_semantic || (is_container && has_identity_attr))
            {
                should_emit = true;
                let display_tag = if is_component {
                    raw_tag
                } else {
                    lower_tag.as_str()
                };
                let kind = if lower_tag == "template" {
                    "template"
                } else if is_component {
                    "component"
                } else {
                    "block"
                };
                symbols.push(SymbolEntry {
                    kind: kind.to_owned(),
                    name: format_html_tag_label(display_tag, &lower_tag, raw_attr_slice, &parsed),
                    start_line,
                    end_line: open_end_line,
                    depth: MAX_HTML_DEPTH.min(emitted_count),
                    detail: None,
                });
                emitted_symbol_idx = Some(symbols.len() - 1);
            }
        }

        if !self_closing && !is_void {
            push_frame(
                &mut stack,
                &mut stack_tag_counts,
                OpenFrame {
                    lower_tag,
                    start_line,
                    emitted: should_emit,
                    symbol_idx: emitted_symbol_idx,
                },
            );
            if should_emit {
                emitted_count += 1;
            }
        }

        i = gt_pos + 1;
    }

    // Unwind any unclosed tags cleanly at EOF
    let eof_line = lines.len();
    while let Some(frame) = pop_frame(&mut stack, &mut stack_tag_counts) {
        if frame.emitted
            && let Some(sym_idx) = frame.symbol_idx
            && let Some(sym) = symbols.get_mut(sym_idx)
        {
            sym.end_line = sym.end_line.max(eof_line);
        }
    }

    symbols
}
