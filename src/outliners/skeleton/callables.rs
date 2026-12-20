use crate::outliners::brace_scanner::scan_braces_on_line;
use crate::outliners::lex::{next_char_len, re_is_match};
use crate::outliners::python::{PyLexFrame, match_python_string_start, step_python_lex_frame};
use crate::outliners::types::ScanState;
use crate::utils::utf16::{js_trim, utf16_len};

use super::{
    PY_DEF_OR_CLASS_RE, SkeletonLang, WS_RUN_RE, cap_skeleton_line, js_trim_end, leading_ws,
    skeleton_brace_lang,
};

pub(super) struct CollapsedHeader {
    pub(super) out_lines: Vec<String>,
    pub(super) header_end_line: usize,
}

#[derive(Default)]
struct TsReturnLex {
    block_comment_depth: usize,
    quote: Option<u8>,
    escape: bool,
    in_backtick: bool,
    template_expr_stack: Vec<usize>,
}

/// Advance a TS multi-line object return-type brace depth across `line`, returning
/// `Some(open_idx)` if the return type closes on this line and a subsequent `{`
/// opens the function body on the same line (e.g. `} {`).
fn scan_ts_return_type_braces(
    line: &str,
    depth: &mut usize,
    lex: &mut TsReturnLex,
) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if lex.block_comment_depth > 0 {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                lex.block_comment_depth -= 1;
                i += 2;
            } else {
                i += next_char_len(line, i);
            }
            continue;
        }
        if lex.escape {
            lex.escape = false;
            i += next_char_len(line, i);
            continue;
        }
        if let Some(q) = lex.quote {
            if b == b'\\' {
                lex.escape = true;
            } else if b == q {
                lex.quote = None;
            }
            i += next_char_len(line, i);
            continue;
        }
        if lex.in_backtick {
            if b == b'\\' {
                lex.escape = true;
                i += 1;
            } else if b == b'`' {
                lex.in_backtick = false;
                i += 1;
            } else if b == b'$' && bytes.get(i + 1) == Some(&b'{') {
                lex.in_backtick = false;
                lex.template_expr_stack.push(0);
                i += 2;
            } else {
                i += next_char_len(line, i);
            }
            continue;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'/') {
            break;
        }
        if b == b'/' && bytes.get(i + 1) == Some(&b'*') {
            lex.block_comment_depth += 1;
            i += 2;
            continue;
        }
        if matches!(b, b'\'' | b'"') {
            lex.quote = Some(b);
            i += 1;
            continue;
        }
        if b == b'`' {
            lex.in_backtick = true;
            i += 1;
            continue;
        }
        if let Some(top) = lex.template_expr_stack.last_mut() {
            if b == b'{' {
                *top += 1;
            } else if b == b'}' {
                if *top == 0 {
                    lex.template_expr_stack.pop();
                    lex.in_backtick = true;
                } else {
                    *top -= 1;
                }
            }
            i += next_char_len(line, i);
            continue;
        }
        if b == b'{' {
            if *depth == 0 {
                return Some(i);
            }
            *depth += 1;
        } else if b == b'}' {
            *depth = depth.saturating_sub(1);
        }
        i += next_char_len(line, i);
    }
    // A trailing backslash escapes the line terminator itself, not the first char of the next line.
    lex.escape = false;
    None
}

pub(super) fn collapse_brace_callable(
    lines: &[String],
    start_line: usize,
    end_line: usize,
    lang: SkeletonLang,
    is_container: bool,
) -> CollapsedHeader {
    if lines.is_empty() || start_line == 0 || start_line > lines.len() {
        return CollapsedHeader {
            out_lines: Vec::new(),
            header_end_line: start_line,
        };
    }
    let start_idx = start_line - 1;
    let end_idx = (lines.len() - 1).min(end_line.saturating_sub(1));
    let b_lang = skeleton_brace_lang(lang);
    let mut state = ScanState::default();
    let mut sig_lines: Vec<String> = Vec::new();
    let mut ts_ret_type_depth = 0usize;
    let mut ts_lex = TsReturnLex::default();
    let mut max_idx = end_idx.min(start_idx.saturating_add(5));
    let hard_max_idx = end_idx.min(start_idx.saturating_add(16));

    let mut i = start_idx;
    while i <= max_idx {
        let Some(line) = lines.get(i) else {
            break;
        };
        if ts_ret_type_depth > 0 {
            let body_open = scan_ts_return_type_braces(line, &mut ts_ret_type_depth, &mut ts_lex);
            let _ = scan_braces_on_line(line, &mut state, b_lang, true, false);
            if let Some(open_idx) = body_open {
                let before = js_trim_end(line.get(..open_idx).unwrap_or(""));
                let suffix = format!("{{ ... }} // L{start_line}-L{end_line}");
                if !js_trim(before).is_empty() {
                    sig_lines.push(format!("{before} {suffix}"));
                } else if let Some(prev) = sig_lines.last_mut() {
                    *prev = format!("{} {suffix}", js_trim_end(prev));
                } else {
                    sig_lines.push(format!("{}{suffix}", leading_ws(line)));
                }
                return CollapsedHeader {
                    out_lines: sig_lines,
                    header_end_line: i + 1,
                };
            }
            sig_lines.push(line.clone());
            if i == end_idx {
                return CollapsedHeader {
                    out_lines: sig_lines,
                    header_end_line: i + 1,
                };
            }
            i += 1;
            continue;
        }

        let scan = scan_braces_on_line(line, &mut state, b_lang, true, false);
        if scan.open > scan.close
            && let Some(open_idx) = scan.last_top_open_idx
        {
            let before = js_trim_end(line.get(..open_idx).unwrap_or(""));
            // TS multi-line object return type (`): {` / `): Foo | {` / `): Foo & {`)
            // opens a return type object, not the function body.
            if lang == SkeletonLang::Ts
                && !is_container
                && (before.ends_with(':') || before.ends_with('|') || before.ends_with('&'))
            {
                ts_ret_type_depth = scan.open - scan.close;
                ts_lex = TsReturnLex {
                    block_comment_depth: state.block_comment_depth,
                    quote: None,
                    escape: false,
                    in_backtick: state.in_backtick,
                    template_expr_stack: state.template_expr_stack.clone(),
                };
                max_idx = hard_max_idx;
                sig_lines.push(line.clone());
                i += 1;
                continue;
            }
            let suffix = if is_container {
                "{".to_string()
            } else {
                format!("{{ ... }} // L{start_line}-L{end_line}")
            };
            if !js_trim(before).is_empty() {
                sig_lines.push(format!("{before} {suffix}"));
            } else if let Some(prev) = sig_lines.last_mut() {
                *prev = format!("{} {suffix}", js_trim_end(prev));
            } else if is_container {
                sig_lines.push(js_trim_end(line).to_string());
            } else {
                sig_lines.push(format!("{}{suffix}", leading_ws(line)));
            }
            return CollapsedHeader {
                out_lines: sig_lines,
                header_end_line: i + 1,
            };
        }
        sig_lines.push(line.clone());
        if i == end_idx
            || (scan.ends_with_semi && state.paren_depth == 0 && scan.open == scan.close)
        {
            return CollapsedHeader {
                out_lines: sig_lines,
                header_end_line: i + 1,
            };
        }
        i += 1;
    }

    if let Some(last_mut) = sig_lines.last_mut() {
        let last = js_trim_end(last_mut);
        if is_container {
            if !last.ends_with('{') {
                *last_mut = format!("{last} ... {{");
            }
        } else if end_line > start_line {
            let tail = if max_idx < end_idx {
                format!(" ... {{ ... }} // L{start_line}-L{end_line}")
            } else {
                format!(" // L{start_line}-L{end_line}")
            };
            *last_mut = format!("{last}{tail}");
        }
    }

    CollapsedHeader {
        out_lines: sig_lines,
        header_end_line: max_idx + 1,
    }
}

fn collect_python_decorators(lines: &[String], start_idx: usize, def_idx: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut i = start_idx;
    while i < def_idx && out.len() < 2 {
        let Some(line) = lines.get(i) else {
            break;
        };
        if !js_trim(line).starts_with('@') {
            i += 1;
            continue;
        }
        // Track brackets and Python strings across multi-line decorators.
        let mut depth = 0usize;
        let mut lex_stack: Vec<PyLexFrame> = Vec::new();
        let mut dec_lines: Vec<&str> = Vec::new();
        let mut j = i;
        while j < def_idx {
            let cur = lines.get(j).map_or("", String::as_str);
            dec_lines.push(cur);
            let bytes = cur.as_bytes();
            let mut k = 0usize;
            let mut backslash_eol = false;
            while k < bytes.len() {
                if !lex_stack.is_empty() {
                    if let Some(PyLexFrame::String { quote, .. }) = lex_stack.last().copied()
                        && !quote.is_triple()
                        && bytes[k] == b'\\'
                        && k + 1 >= bytes.len()
                    {
                        backslash_eol = true;
                        break;
                    }
                    let next = step_python_lex_frame(cur, k, &mut lex_stack);
                    k = if next <= k { k + 1 } else { next };
                    continue;
                }
                let ch = bytes[k];
                if ch == b'#' {
                    break;
                }
                if let Some(str_start) = match_python_string_start(cur, k) {
                    lex_stack.push(PyLexFrame::String {
                        quote: str_start.quote,
                        is_fstring: str_start.is_fstring,
                    });
                    k = str_start.next_idx;
                    continue;
                }
                if matches!(ch, b'(' | b'[' | b'{') {
                    depth += 1;
                } else if matches!(ch, b')' | b']' | b'}') {
                    depth = depth.saturating_sub(1);
                }
                k += if ch < 0x80 { 1 } else { next_char_len(cur, k) };
            }
            if !backslash_eol {
                while matches!(
                    lex_stack.last(),
                    Some(PyLexFrame::String { quote, .. }) if !quote.is_triple()
                ) {
                    lex_stack.pop();
                }
            }
            j += 1;
            if depth == 0 && lex_stack.is_empty() && !backslash_eol {
                break;
            }
        }
        if dec_lines.len() == 1 {
            out.push(line.clone());
        } else {
            let ind = leading_ws(line);
            let joined = dec_lines
                .iter()
                .map(|l| js_trim(l))
                .filter(|s| !s.is_empty() && !s.starts_with('#'))
                .collect::<Vec<_>>()
                .join(" ");
            let collapsed = WS_RUN_RE.as_ref().map_or_else(
                || joined.clone(),
                |r| r.replace_all(&joined, " ").into_owned(),
            );
            out.push(cap_skeleton_line(&format!("{ind}{collapsed}"), 140));
        }
        i = j;
    }
    out
}

pub(super) fn collapse_python_callable(
    lines: &[String],
    start_line: usize,
    end_line: usize,
    is_class: bool,
) -> CollapsedHeader {
    if lines.is_empty() || start_line == 0 || start_line > lines.len() {
        return CollapsedHeader {
            out_lines: Vec::new(),
            header_end_line: start_line,
        };
    }
    let start_idx = start_line - 1;
    let end_idx = (lines.len() - 1).min(end_line.saturating_sub(1));
    let mut def_idx = start_idx;
    let search_end = end_idx.min(start_idx.saturating_add(24));
    for (offset, line) in lines
        .get(start_idx..=search_end)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        if re_is_match(&PY_DEF_OR_CLASS_RE, line) {
            def_idx = start_idx + offset;
            break;
        }
    }

    let mut out_lines = collect_python_decorators(lines, start_idx, def_idx);

    let mut bracket_depth = 0usize;
    let mut lex_stack: Vec<PyLexFrame> = Vec::new();
    let max_idx = end_idx.min(def_idx.saturating_add(5));

    for (offset, line) in lines
        .get(def_idx..=max_idx)
        .unwrap_or(&[])
        .iter()
        .enumerate()
    {
        let i = def_idx + offset;
        let bytes = line.as_bytes();
        let mut colon_pos: Option<usize> = None;
        let mut j = 0usize;
        let mut backslash_eol = false;

        while j < bytes.len() {
            if !lex_stack.is_empty() {
                if let Some(PyLexFrame::String { quote, .. }) = lex_stack.last().copied()
                    && !quote.is_triple()
                    && bytes[j] == b'\\'
                    && j + 1 >= bytes.len()
                {
                    backslash_eol = true;
                    break;
                }
                let next = step_python_lex_frame(line, j, &mut lex_stack);
                j = if next <= j { j + 1 } else { next };
                continue;
            }
            let ch = bytes[j];
            if ch == b'#' {
                break;
            }
            if let Some(str_start) = match_python_string_start(line, j) {
                lex_stack.push(PyLexFrame::String {
                    quote: str_start.quote,
                    is_fstring: str_start.is_fstring,
                });
                j = str_start.next_idx;
                continue;
            }
            if matches!(ch, b'(' | b'[' | b'{') {
                bracket_depth += 1;
            } else if matches!(ch, b')' | b']' | b'}') {
                bracket_depth = bracket_depth.saturating_sub(1);
            } else if ch == b':' && bracket_depth == 0 {
                colon_pos = Some(j);
                break;
            }
            j += if ch < 0x80 { 1 } else { next_char_len(line, j) };
        }

        if !backslash_eol {
            while matches!(
                lex_stack.last(),
                Some(PyLexFrame::String { quote, .. }) if !quote.is_triple()
            ) {
                lex_stack.pop();
            }
        }
        if let Some(cp) = colon_pos {
            let prefix = js_trim_end(line.get(..=cp).unwrap_or(""));
            if is_class {
                out_lines.push(prefix.to_string());
            } else if end_line == start_line && utf16_len(line) <= 120 {
                out_lines.push(line.clone());
            } else {
                out_lines.push(format!("{prefix} ... # L{start_line}-L{end_line}"));
            }
            return CollapsedHeader {
                out_lines,
                header_end_line: i + 1,
            };
        }
        out_lines.push(line.clone());
    }

    if let Some(last_mut) = out_lines.last_mut() {
        let last = js_trim_end(last_mut);
        let tail = if is_class {
            " ...:".to_string()
        } else {
            format!(" ... # L{start_line}-L{end_line}")
        };
        *last_mut = format!("{last}{tail}");
    }

    CollapsedHeader {
        out_lines,
        header_end_line: max_idx + 1,
    }
}
