use crate::outliners::lex::next_char_at;
use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars, utf16_len};

use super::lex::{
    PyLexFrame, extract_python_string_literal, match_python_string_start, step_python_lex_frame,
};
use super::{
    DECORATOR_NAME_RE, KW_ARG_RE, MAX_ROUTE_PATH_LEN, METHODS_KW_RE, PATH_KW_RE, ROUTE_DEC_RE,
};

pub(super) struct ParsedDecorator {
    name: String,
    args: Option<String>,
}

fn is_non_route_receiver_segment(seg: &str) -> bool {
    matches!(seg, "mock" | "mocker" | "responses" | "respx" | "httpretty")
}

pub(super) fn is_python_fstring_prefix(line: &str, quote_idx: usize) -> bool {
    let bytes = line.as_bytes();
    let mut k = quote_idx;
    while k > 0 && bytes.get(k - 1).is_some_and(u8::is_ascii_alphabetic) {
        k -= 1;
    }
    if k > 0
        && bytes
            .get(k - 1)
            .is_some_and(|&b| b.is_ascii_digit() || b == b'_')
    {
        return false;
    }
    let prefix = line.get(k..quote_idx).unwrap_or("");
    prefix.eq_ignore_ascii_case("f")
        || prefix.eq_ignore_ascii_case("fr")
        || prefix.eq_ignore_ascii_case("rf")
}

fn split_top_level_python_args(args_text: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut lex_stack: Vec<PyLexFrame> = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut k = 0usize;
    let len = args_text.len();

    while k < len {
        if !lex_stack.is_empty() {
            k = step_python_lex_frame(args_text, k, &mut lex_stack);
            continue;
        }
        if let Some(str_start) = match_python_string_start(args_text, k) {
            lex_stack.push(PyLexFrame::String {
                quote: str_start.quote,
                is_fstring: str_start.is_fstring,
            });
            k = str_start.next_idx;
            continue;
        }
        let Some((ch, ch_len)) = next_char_at(args_text, k) else {
            break;
        };
        if matches!(ch, '(' | '[' | '{') {
            depth += 1;
        } else if matches!(ch, ')' | ']' | '}') {
            depth = depth.saturating_sub(1);
        } else if ch == ',' && depth == 0 {
            let seg = js_trim(args_text.get(start..k).unwrap_or(""));
            if !seg.is_empty() {
                parts.push(seg);
            }
            start = k + 1;
        }
        k += ch_len;
    }
    let tail = js_trim(args_text.get(start..).unwrap_or(""));
    if !tail.is_empty() {
        parts.push(tail);
    }
    parts
}

fn skip_to_line_end(raw_block: &str, i: &mut usize, at_line_start: &mut bool) {
    let bytes = raw_block.as_bytes();
    while *i < bytes.len() && bytes.get(*i) != Some(&b'\n') {
        *i += 1;
    }
    if bytes.get(*i) == Some(&b'\n') {
        *i += 1;
    }
    *at_line_start = true;
}

fn skip_decorator_expression(raw_block: &str, i: &mut usize, at_line_start: &mut bool) {
    let bytes = raw_block.as_bytes();
    let mut lex_stack: Vec<PyLexFrame> = Vec::new();
    let mut expr_depth = 0usize;

    while *i < bytes.len() {
        if !lex_stack.is_empty() {
            *i = step_python_lex_frame(raw_block, *i, &mut lex_stack);
            continue;
        }
        let Some((cur, cur_len)) = next_char_at(raw_block, *i) else {
            break;
        };
        if cur == '\n' {
            *i += 1;
            if expr_depth == 0 {
                *at_line_start = true;
                return;
            }
            continue;
        }
        if cur == '\r' {
            *i += 1;
            if bytes.get(*i) == Some(&b'\n') {
                *i += 1;
            }
            if expr_depth == 0 {
                *at_line_start = true;
                return;
            }
            continue;
        }
        if cur == '#' {
            while *i < bytes.len() && bytes.get(*i) != Some(&b'\n') {
                *i += 1;
            }
            continue;
        }
        if cur == '\\' {
            if bytes.get(*i + 1) == Some(&b'\n') {
                *i += 2;
                continue;
            }
            if bytes.get(*i + 1) == Some(&b'\r') && bytes.get(*i + 2) == Some(&b'\n') {
                *i += 3;
                continue;
            }
            *i += 1;
            continue;
        }
        if let Some(str_start) = match_python_string_start(raw_block, *i) {
            lex_stack.push(PyLexFrame::String {
                quote: str_start.quote,
                is_fstring: str_start.is_fstring,
            });
            *i = str_start.next_idx;
            continue;
        }
        if matches!(cur, '(' | '[' | '{') {
            expr_depth += 1;
        } else if matches!(cur, ')' | ']' | '}') {
            expr_depth = expr_depth.saturating_sub(1);
        }
        *i += cur_len;
    }
    *at_line_start = true;
}

/// Lex line-start Python decorators cleanly: preserves newlines so inline `#`
/// comments terminate at EOL, ignores `@` tokens inside strings/comments/PEP 614
/// multiline subscript expressions, and supports PEP 701 same-quote f-strings.
pub(super) fn parse_python_decorators(raw_block: &str) -> Vec<ParsedDecorator> {
    let bytes = raw_block.as_bytes();
    let mut parsed = Vec::new();
    let mut i = 0usize;
    let mut at_line_start = true;

    while i < bytes.len() {
        let Some((ch, _)) = next_char_at(raw_block, i) else {
            break;
        };
        if ch == '\n' || ch == '\r' {
            i += 1;
            at_line_start = true;
            continue;
        }
        if ch == ' ' || ch == '\t' {
            i += 1;
            continue;
        }
        if ch == '#' {
            skip_to_line_end(raw_block, &mut i, &mut at_line_start);
            continue;
        }
        if !at_line_start || ch != '@' {
            at_line_start = false;
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        i += 1; // skip '@'
        while matches!(bytes.get(i).copied(), Some(b' ' | b'\t')) {
            i += 1;
        }
        let name_start = i;
        while let Some((nc, nc_len)) = next_char_at(raw_block, i) {
            if nc == '(' || nc == '#' || nc == '\n' || nc == '\r' {
                break;
            }
            if !(nc.is_ascii_alphanumeric() || nc == '_' || nc == '.' || is_js_whitespace(nc)) {
                break;
            }
            i += nc_len;
        }
        let compact_name: String = raw_block
            .get(name_start..i)
            .unwrap_or("")
            .chars()
            .filter(|&c| !is_js_whitespace(c))
            .collect();
        if !DECORATOR_NAME_RE
            .as_ref()
            .is_some_and(|re| re.is_match(&compact_name))
        {
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        while matches!(bytes.get(i).copied(), Some(b' ' | b'\t')) {
            i += 1;
        }
        let next_b = bytes.get(i).copied();
        if next_b != Some(b'(') {
            if matches!(next_b, None | Some(b'\n' | b'\r' | b'#')) {
                parsed.push(ParsedDecorator {
                    name: compact_name,
                    args: None,
                });
            }
            skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
            continue;
        }

        i += 1; // skip '('
        let mut paren_depth = 1usize;
        let mut lex_stack: Vec<PyLexFrame> = Vec::new();
        let mut arg_chunks: Vec<&str> = Vec::new();
        let mut seg_start = i;
        let mut closed = false;

        while i < bytes.len() && paren_depth > 0 {
            if !lex_stack.is_empty() {
                i = step_python_lex_frame(raw_block, i, &mut lex_stack);
                continue;
            }
            let Some((cur, cur_len)) = next_char_at(raw_block, i) else {
                break;
            };
            if cur == '#' {
                if let Some(seg) = raw_block.get(seg_start..i) {
                    arg_chunks.push(seg);
                }
                while i < bytes.len() && bytes.get(i) != Some(&b'\n') {
                    i += 1;
                }
                if bytes.get(i) == Some(&b'\n') {
                    arg_chunks.push("\n");
                    i += 1;
                }
                seg_start = i;
                continue;
            }
            if let Some(str_start) = match_python_string_start(raw_block, i) {
                lex_stack.push(PyLexFrame::String {
                    quote: str_start.quote,
                    is_fstring: str_start.is_fstring,
                });
                i = str_start.next_idx;
                continue;
            }
            if cur == '(' {
                paren_depth += 1;
            } else if cur == ')' {
                paren_depth -= 1;
                if paren_depth == 0 {
                    if let Some(seg) = raw_block.get(seg_start..i) {
                        arg_chunks.push(seg);
                    }
                    i += 1;
                    closed = true;
                    break;
                }
            }
            i += cur_len;
        }

        if closed {
            parsed.push(ParsedDecorator {
                name: compact_name,
                args: Some(arg_chunks.concat()),
            });
        }
        skip_decorator_expression(raw_block, &mut i, &mut at_line_start);
    }

    parsed
}

/// Extract route metadata from Flask/FastAPI decorators or `@dataclass` /
/// `@pytest.fixture` tags on lines above a Python function or class.
pub(super) fn extract_python_decorator_detail(
    lines: &[String],
    from_idx: usize,
    to_idx: usize,
) -> Option<String> {
    if from_idx >= to_idx {
        return None;
    }
    let block = lines.get(from_idx..to_idx)?.join("\n");
    let decorators = parse_python_decorators(&block);
    if decorators.is_empty() {
        return None;
    }

    let mut tags: Vec<String> = Vec::new();
    for dec in &decorators {
        let Some(dec_args) = dec.args.as_deref() else {
            continue;
        };
        let Some(route_match) = ROUTE_DEC_RE.as_ref().and_then(|re| re.captures(&dec.name)) else {
            continue;
        };
        let (Some(receiver_m), Some(verb_m)) = (route_match.get(1), route_match.get(2)) else {
            continue;
        };
        let receiver = receiver_m.as_str();
        if receiver == "cache" || receiver.split('.').any(is_non_route_receiver_segment) {
            continue;
        }

        let top_args = split_top_level_python_args(dec_args);
        let mut route_path: Option<String> = None;
        let mut kw_methods_expr: Option<&str> = None;

        for &arg in &top_args {
            if route_path.is_none()
                && let Some(path_kw) = PATH_KW_RE.as_ref().and_then(|re| re.captures(arg))
                && let Some(val_m) = path_kw.get(1)
            {
                route_path = extract_python_string_literal(val_m.as_str());
            }
            if kw_methods_expr.is_none()
                && let Some(methods_kw) = METHODS_KW_RE.as_ref().and_then(|re| re.captures(arg))
                && let Some(val_m) = methods_kw.get(1)
            {
                kw_methods_expr = Some(val_m.as_str());
            }
        }
        if route_path.is_none()
            && let Some(&first_arg) = top_args.first()
            && !KW_ARG_RE.as_ref().is_some_and(|re| re.is_match(first_arg))
        {
            route_path = extract_python_string_literal(first_arg);
        }
        let Some(rp) = route_path.filter(|p| p.starts_with('/')) else {
            continue;
        };

        let display_path = if utf16_len(&rp) > MAX_ROUTE_PATH_LEN {
            format!("{}...", slice_safe_chars(&rp, MAX_ROUTE_PATH_LEN - 3))
        } else {
            rp
        };

        let verb = verb_m.as_str();
        let mut method_label = if verb == "route" || verb == "api_route" {
            String::new()
        } else {
            verb.to_ascii_uppercase()
        };
        if method_label.is_empty()
            && let Some(expr) = kw_methods_expr
        {
            let inner = expr.get(1..expr.len().saturating_sub(1)).unwrap_or("");
            let methods: Vec<String> = split_top_level_python_args(inner)
                .into_iter()
                .filter_map(extract_python_string_literal)
                .filter(|val| !val.is_empty() && val.bytes().all(|b| b.is_ascii_alphabetic()))
                .map(|val| val.to_ascii_uppercase())
                .collect();
            if !methods.is_empty() {
                method_label = methods.join("|");
            }
        }
        if method_label.is_empty() {
            tags.push(format!("route {display_path}"));
        } else {
            tags.push(format!("route {method_label} {display_path}"));
        }
        if tags.len() >= 2 {
            break;
        }
    }

    if tags.is_empty() {
        for dec in &decorators {
            if dec.name == "dataclass" || dec.name == "dataclasses.dataclass" {
                tags.push("@dataclass".to_owned());
                break;
            }
            if dec.name == "pytest.fixture" {
                tags.push("@pytest.fixture".to_owned());
                break;
            }
        }
    }

    if tags.is_empty() {
        None
    } else {
        Some(format!("({})", tags.join("; ")))
    }
}
