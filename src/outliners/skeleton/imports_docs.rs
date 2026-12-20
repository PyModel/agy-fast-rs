use crate::outliners::brace_scanner::scan_braces_on_line;
use crate::outliners::lex::{next_char_len, re_is_match};
use crate::outliners::python::{PyLexFrame, match_python_string_start, step_python_lex_frame};
use crate::outliners::types::{BraceLang, ScanState};
use crate::utils::utf16::js_trim;

use super::{
    BLOCK_CMT_CLOSE_RE, BLOCK_CMT_OPEN_RE, BLOCK_CMT_STAR_RE, CLIKE_IMPORT_RE, CLIKE_USING_RE,
    CLIKE_USING_STMT_RE, GO_IMPORT_BLOCK_RE, GO_IMPORT_SINGLE_RE, LINE_COMMENT_RE,
    PY_HASH_PREFIX_RE, PY_IMPORT_RE, RULE_ONLY_RE, RUST_IMPORT_RE, SLASH_PREFIX_RE, SkeletonLang,
    TRAILING_SEMI_RE, TS_DYNAMIC_IMPORT_RE, TS_FROM_RE, TS_IMPORT_START_RE, TS_REQUIRE_RE,
    WS_RUN_RE, cap_skeleton_line, leading_ws, re_strip_first, skeleton_brace_lang,
};

pub(super) fn advance_python_lex_line(line: &str, stack: &mut Vec<PyLexFrame>) {
    let bytes = line.as_bytes();
    let mut j = 0usize;
    let mut backslash_eol = false;

    while j < bytes.len() {
        if !stack.is_empty() {
            if let Some(PyLexFrame::String { quote, .. }) = stack.last().copied()
                && !quote.is_triple()
                && bytes[j] == b'\\'
                && j + 1 >= bytes.len()
            {
                backslash_eol = true;
                break;
            }
            let next = step_python_lex_frame(line, j, stack);
            if next <= j {
                j += 1;
            } else {
                j = next;
            }
            continue;
        }
        let ch = bytes[j];
        if ch == b'#' {
            break;
        }
        if let Some(str_start) = match_python_string_start(line, j) {
            stack.push(PyLexFrame::String {
                quote: str_start.quote,
                is_fstring: str_start.is_fstring,
            });
            j = str_start.next_idx;
            continue;
        }
        j += if ch < 0x80 { 1 } else { next_char_len(line, j) };
    }

    // Single-line string without trailing backslash does not span lines in Python.
    if !backslash_eol {
        while matches!(
            stack.last(),
            Some(PyLexFrame::String { quote, .. }) if !quote.is_triple()
        ) {
            stack.pop();
        }
    }
}

fn collapse_import_until<F>(
    lines: &[String],
    lang: SkeletonLang,
    start: usize,
    max_span: usize,
    done: F,
    imports: &mut Vec<String>,
) -> usize
where
    F: Fn(&str) -> bool,
{
    let mut parts: Vec<&str> = vec![lines.get(start).map_or("", |l| js_trim(l))];
    let mut j = start + 1;
    let lim = lines.len().min(start.saturating_add(max_span));
    while j < lim {
        let t = js_trim(&lines[j]);
        if !(t.is_empty() || (lang == SkeletonLang::Py && t.starts_with('#'))) {
            parts.push(t);
        }
        if done(t) {
            break;
        }
        j += 1;
    }
    let joined = parts.join(" ");
    let collapsed = WS_RUN_RE.as_ref().map_or_else(
        || joined.clone(),
        |r| r.replace_all(&joined, " ").into_owned(),
    );
    imports.push(cap_skeleton_line(&collapsed, 140));
    j.min(lines.len().saturating_sub(1))
}

pub(super) fn extract_skeleton_imports(lines: &[String], lang: SkeletonLang) -> Vec<String> {
    let mut imports: Vec<String> = Vec::new();
    let mut state = ScanState::default();
    let b_lang = skeleton_brace_lang(lang);
    let mut py_lex_stack: Vec<PyLexFrame> = Vec::new();

    let mut i = 0usize;
    while i < lines.len() {
        let line = &lines[i];
        if lang == SkeletonLang::Py {
            let was_in_lex = !py_lex_stack.is_empty();
            advance_python_lex_line(line, &mut py_lex_stack);
            if was_in_lex {
                i += 1;
                continue;
            }
        } else {
            let skip = state.in_block_comment
                || state.in_backtick
                || state.in_double_string
                || state.rust_raw_hashes > 0;
            let _ = scan_braces_on_line(line, &mut state, b_lang, false, false);
            if skip {
                i += 1;
                continue;
            }
        }

        let t = js_trim(line);
        if t.is_empty() {
            i += 1;
            continue;
        }
        let indented = line.starts_with(' ') || line.starts_with('\t');

        if lang == SkeletonLang::Ts && !indented {
            if re_is_match(&TS_IMPORT_START_RE, t) && !re_is_match(&TS_DYNAMIC_IMPORT_RE, t) {
                if t.contains('{') && !t.contains('}') && !re_is_match(&TRAILING_SEMI_RE, t) {
                    i = collapse_import_until(
                        lines,
                        lang,
                        i,
                        30,
                        |s| re_is_match(&TS_FROM_RE, s) || s.ends_with(';'),
                        &mut imports,
                    );
                } else {
                    imports.push(cap_skeleton_line(t, 140));
                }
            } else if re_is_match(&TS_REQUIRE_RE, t) {
                imports.push(cap_skeleton_line(t, 140));
            }
        } else if lang == SkeletonLang::Py && !indented && re_is_match(&PY_IMPORT_RE, t) {
            if t.contains('(') && !t.contains(')') {
                i = collapse_import_until(lines, lang, i, 20, |s| s.contains(')'), &mut imports);
            } else {
                imports.push(cap_skeleton_line(t, 140));
            }
        } else if lang == SkeletonLang::Go {
            if re_is_match(&GO_IMPORT_BLOCK_RE, t) {
                let mut import_scan_state = ScanState::default();
                let import_scan =
                    scan_braces_on_line(line, &mut import_scan_state, BraceLang::Go, false, false);
                if import_scan.close_paren > 0 {
                    imports.push(cap_skeleton_line(t, 140));
                } else {
                    let mut j = i + 1;
                    while j < lines.len() && !js_trim(&lines[j]).starts_with(')') {
                        let stripped = re_strip_first(&LINE_COMMENT_RE, js_trim(&lines[j]));
                        let spec = js_trim(&stripped);
                        if spec.contains('"') {
                            imports.push(cap_skeleton_line(&format!("import {spec}"), 140));
                        }
                        j += 1;
                    }
                    i = j.min(lines.len().saturating_sub(1));
                }
            } else if re_is_match(&GO_IMPORT_SINGLE_RE, t) {
                imports.push(cap_skeleton_line(t, 140));
            }
        } else if lang == SkeletonLang::Rust && !indented && re_is_match(&RUST_IMPORT_RE, t) {
            if t.ends_with(';') {
                imports.push(cap_skeleton_line(t, 140));
            } else {
                i = collapse_import_until(lines, lang, i, 20, |s| s.ends_with(';'), &mut imports);
            }
        } else if lang == SkeletonLang::Clike
            && (re_is_match(&CLIKE_IMPORT_RE, t)
                || (re_is_match(&CLIKE_USING_RE, t) && !re_is_match(&CLIKE_USING_STMT_RE, t)))
        {
            imports.push(cap_skeleton_line(t, 140));
        }

        i += 1;
    }

    if imports.len() <= 6 {
        return imports;
    }
    let total = imports.len();
    let cmt = if lang == SkeletonLang::Py { "#" } else { "//" };
    imports.truncate(6);
    imports.push(format!("{cmt} ... (+{} more imports)", total - 6));
    imports
}

pub(super) fn is_single_line_attr_or_decorator(trimmed: &str, lang: SkeletonLang) -> bool {
    match lang {
        SkeletonLang::Rust => trimmed.starts_with("#["),
        SkeletonLang::Ts | SkeletonLang::Py => trimmed.starts_with('@'),
        SkeletonLang::Clike => trimmed.starts_with('@') || trimmed.starts_with('['),
        SkeletonLang::Go => false,
    }
}

/// Walk backwards from `start_idx - 1` past any attached attribute (`#[...]`, `[Attr]`)
/// or decorator (`@Dec(...)`) lines so doc comments above attributes are preserved.
pub(super) fn find_doc_anchor_idx(
    lines: &[String],
    start_idx: usize,
    min_idx: usize,
    lang: SkeletonLang,
) -> Option<usize> {
    if start_idx == 0 || start_idx > lines.len() {
        return None;
    }
    let mut idx = start_idx - 1;
    let mut skipped = 0usize;
    while idx >= min_idx && skipped < 24 {
        let t = js_trim(&lines[idx]);
        if is_single_line_attr_or_decorator(t, lang) {
            skipped += 1;
            if idx == min_idx {
                return None;
            }
            idx -= 1;
            continue;
        }
        let (close_ch, open_ch) =
            if matches!(lang, SkeletonLang::Rust | SkeletonLang::Clike) && t.ends_with(']') {
                (b']', b'[')
            } else if matches!(
                lang,
                SkeletonLang::Ts | SkeletonLang::Py | SkeletonLang::Clike
            ) && t.ends_with(')')
            {
                (b')', b'(')
            } else {
                break;
            };
        let mut depth: isize = 0;
        let mut found_open: Option<usize> = None;
        let lower = min_idx.max(idx.saturating_sub(15));
        for k in (lower..=idx).rev() {
            for &b in lines[k].as_bytes().iter().rev() {
                if b == close_ch {
                    depth += 1;
                } else if b == open_ch {
                    depth -= 1;
                }
            }
            if depth <= 0 {
                let kt = js_trim(&lines[k]);
                let valid_opener = if open_ch == b'[' {
                    (lang == SkeletonLang::Rust && kt.starts_with("#["))
                        || (lang == SkeletonLang::Clike && kt.starts_with('['))
                } else {
                    kt.starts_with('@')
                };
                if valid_opener {
                    found_open = Some(k);
                }
                break;
            }
        }
        if let Some(open_k) = found_open {
            skipped += idx - open_k + 1;
            if open_k == min_idx {
                return None;
            }
            idx = open_k - 1;
            continue;
        }
        break;
    }
    (idx >= min_idx).then_some(idx)
}

pub(super) fn extract_preceding_doc(
    lines: &[String],
    start_idx: usize,
    min_idx: usize,
    lang: SkeletonLang,
) -> Vec<String> {
    let Some(prev_idx) = find_doc_anchor_idx(lines, start_idx, min_idx, lang) else {
        return Vec::new();
    };
    let prev_trim = js_trim(&lines[prev_idx]);
    if prev_trim.is_empty() {
        return Vec::new();
    }

    let line_prefix = if lang == SkeletonLang::Py { "#" } else { "//" };
    if prev_trim.starts_with(line_prefix) {
        let mut block: Vec<String> = Vec::new();
        for k in (min_idx..=prev_idx).rev() {
            if prev_idx - k >= 12 {
                break;
            }
            let t = js_trim(&lines[k]);
            if !t.starts_with(line_prefix) {
                break;
            }
            let prefix_re = if lang == SkeletonLang::Py {
                &PY_HASH_PREFIX_RE
            } else {
                &SLASH_PREFIX_RE
            };
            let no_prefix = re_strip_first(prefix_re, t);
            let body = re_strip_first(&RULE_ONLY_RE, &no_prefix);
            if !body.is_empty() {
                block.push(lines[k].clone());
            }
        }
        block.reverse();
        block.truncate(2);
        return block;
    }

    if lang != SkeletonLang::Py && prev_trim.ends_with("*/") {
        let mut open_idx = prev_idx;
        while prev_idx - open_idx < 20 && !lines[open_idx].contains("/*") {
            if open_idx == min_idx {
                return Vec::new();
            }
            open_idx -= 1;
        }
        let open_trim = js_trim(&lines[open_idx]);
        if !open_trim.starts_with("/*") {
            return Vec::new();
        }
        if open_idx == prev_idx {
            if open_trim.find("*/") != open_trim.len().checked_sub(2) {
                return Vec::new();
            }
        } else if open_trim.contains("*/") {
            return Vec::new();
        }
        if prev_idx - open_idx < 2 {
            return lines.get(open_idx..=prev_idx).unwrap_or(&[]).to_vec();
        }
        let ind = lines.get(start_idx).map_or("", |l| leading_ws(l));
        let mut summary: Vec<String> = Vec::new();
        for line in lines.get(open_idx..=prev_idx).unwrap_or(&[]) {
            if summary.len() >= 2 {
                break;
            }
            let s1 = re_strip_first(&BLOCK_CMT_OPEN_RE, js_trim(line));
            let s2 = re_strip_first(&BLOCK_CMT_CLOSE_RE, &s1);
            let s3 = re_strip_first(&BLOCK_CMT_STAR_RE, &s2);
            let c = js_trim(&s3);
            if !c.is_empty() && !c.starts_with('@') && !re_is_match(&RULE_ONLY_RE, c) {
                summary.push(c.to_string());
            }
        }
        if let [first] = summary.as_slice() {
            return vec![format!("{ind}/** {first} */")];
        }
        if let [first, second] = summary.as_slice() {
            return vec![format!("{ind}/** {first}"), format!("{ind} * {second} */")];
        }
    }

    Vec::new()
}
