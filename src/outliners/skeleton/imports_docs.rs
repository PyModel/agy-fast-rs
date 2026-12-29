use crate::outliners::brace_scanner::scan_braces_on_line;
use crate::outliners::lex::{next_char_len, re_is_match};
use crate::outliners::python::{PyLexFrame, match_python_string_start, step_python_lex_frame};
use crate::outliners::types::{BraceLang, ScanState};
use crate::utils::utf16::js_trim;

use super::{
    BLOCK_CMT_CLOSE_RE, BLOCK_CMT_OPEN_RE, BLOCK_CMT_STAR_RE, CLIKE_IMPORT_RE, CLIKE_USING_RE,
    CLIKE_USING_STMT_RE, GO_IMPORT_BLOCK_RE, GO_IMPORT_SINGLE_RE, IDENT_RE, LINE_COMMENT_RE,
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
    let mut found_end = false;
    while j < lim {
        let t = js_trim(&lines[j]);
        if !(t.is_empty() || (lang == SkeletonLang::Py && t.starts_with('#'))) {
            parts.push(t);
        }
        if done(t) {
            found_end = true;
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
    if found_end {
        j
    } else {
        j.saturating_sub(1).max(start)
    }
}

const SKIP_IMPORT_MAX_SPAN: usize = 200;

/// Strips `//` line comments and same-line (possibly nested) `/* ... */` block comments from a
/// trimmed Rust import line so trailing comments never hide a terminating `;`.
fn rust_import_line_code(trimmed: &str) -> String {
    let bytes = trimmed.as_bytes();
    let mut out = String::with_capacity(trimmed.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes.get(i..i + 2) == Some(b"//") {
            break;
        }
        if bytes.get(i..i + 2) == Some(b"/*") {
            let mut depth = 1usize;
            i += 2;
            while i < bytes.len() && depth > 0 {
                if bytes.get(i..i + 2) == Some(b"/*") {
                    depth += 1;
                    i += 2;
                } else if bytes.get(i..i + 2) == Some(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let ch_len = next_char_len(trimmed, i);
        if let Some(seg) = trimmed.get(i..i + ch_len) {
            out.push_str(seg);
        }
        i += ch_len;
    }
    js_trim(&out).to_owned()
}

/// Scans forward from `start` until `done` matches or `max_span` lines have been scanned.
/// Returns `(last_scanned_idx, found_terminator)` without advancing past an unchecked line.
fn skip_import_until<F>(lines: &[String], start: usize, max_span: usize, done: F) -> (usize, bool)
where
    F: Fn(&str) -> bool,
{
    let mut j = start + 1;
    let lim = lines.len().min(start.saturating_add(max_span));
    while j < lim {
        if done(js_trim(&lines[j])) {
            return (j, true);
        }
        j += 1;
    }
    (j.saturating_sub(1).max(start), false)
}

fn is_rust_pub_reexport(trimmed: &str) -> bool {
    let Some(after_pub) = trimmed.strip_prefix("pub") else {
        return false;
    };
    let rest = after_pub.trim_start_matches([' ', '\t']);
    if rest.len() == after_pub.len() {
        return false;
    }
    if rest
        .strip_prefix("use")
        .is_some_and(|tail| tail.starts_with([' ', '\t']))
    {
        return true;
    }
    rest.strip_prefix("extern")
        .and_then(|tail| {
            let after_extern = tail.trim_start_matches([' ', '\t']);
            (after_extern.len() < tail.len()).then_some(after_extern)
        })
        .and_then(|tail| tail.strip_prefix("crate"))
        .is_some_and(|tail| tail.starts_with([' ', '\t']))
}

enum ClikeUsingKind {
    Import,
    Alias,
    LocalDecl,
}

fn classify_clike_using(trimmed: &str) -> ClikeUsingKind {
    let code = re_strip_first(&LINE_COMMENT_RE, trimmed);
    let stmt = code.split(';').next().unwrap_or(&code);
    let Some(rest) = stmt.strip_prefix("using") else {
        return ClikeUsingKind::Import;
    };
    let rest = rest.trim_start_matches([' ', '\t']);
    let Some((lhs, _)) = rest.split_once('=') else {
        return ClikeUsingKind::Import;
    };
    let lhs = lhs.trim();
    if !lhs.is_empty() && lhs != "namespace" && re_is_match(&IDENT_RE, lhs) {
        ClikeUsingKind::Alias
    } else {
        ClikeUsingKind::LocalDecl
    }
}

/// Summarizes private import runs into a single compact line (`// imports: N lines` or
/// `# imports: N lines`, with `+` if a grouped import exceeded the scan cap) while preserving
/// Rust unrestricted `pub use` / `pub extern crate` re-exports and C-like `using Alias = ...;`
/// type aliases so exported module APIs remain visible in skeleton output.
pub(super) fn extract_skeleton_imports(lines: &[String], lang: SkeletonLang) -> Vec<String> {
    let mut import_lines = 0usize;
    let mut import_lines_partial = false;
    let mut reexports: Vec<String> = Vec::new();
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
                    let (end, complete) = skip_import_until(lines, i, SKIP_IMPORT_MAX_SPAN, |s| {
                        re_is_match(&TS_FROM_RE, s) || s.ends_with(';')
                    });
                    import_lines += end - i + 1;
                    import_lines_partial |= !complete;
                    i = end;
                } else {
                    import_lines += 1;
                }
            } else if re_is_match(&TS_REQUIRE_RE, t) {
                import_lines += 1;
            }
        } else if lang == SkeletonLang::Py && !indented && re_is_match(&PY_IMPORT_RE, t) {
            if t.contains('(') && !t.contains(')') {
                let (end, complete) =
                    skip_import_until(lines, i, SKIP_IMPORT_MAX_SPAN, |s| s.contains(')'));
                import_lines += end - i + 1;
                import_lines_partial |= !complete;
                i = end;
            } else {
                import_lines += 1;
            }
        } else if lang == SkeletonLang::Go {
            if re_is_match(&GO_IMPORT_BLOCK_RE, t) {
                let mut import_scan_state = ScanState::default();
                let import_scan =
                    scan_braces_on_line(line, &mut import_scan_state, BraceLang::Go, false, false);
                if import_scan.close_paren > 0 {
                    import_lines += 1;
                } else {
                    let mut j = i + 1;
                    let mut spec_count = 0usize;
                    while j < lines.len() && !js_trim(&lines[j]).starts_with(')') {
                        let stripped = re_strip_first(&LINE_COMMENT_RE, js_trim(&lines[j]));
                        let spec = js_trim(&stripped);
                        if spec.contains('"') {
                            spec_count += 1;
                        }
                        j += 1;
                    }
                    let end = j.min(lines.len().saturating_sub(1));
                    if spec_count > 0 {
                        import_lines += end - i + 1;
                    }
                    i = end;
                }
            } else if re_is_match(&GO_IMPORT_SINGLE_RE, t) {
                import_lines += 1;
            }
        } else if lang == SkeletonLang::Rust && !indented && re_is_match(&RUST_IMPORT_RE, t) {
            let code = rust_import_line_code(t);
            let next_indented = lines
                .get(i + 1)
                .is_some_and(|next| next.starts_with(' ') || next.starts_with('\t'));
            if is_rust_pub_reexport(t) {
                if code.ends_with(';') {
                    reexports.push(cap_skeleton_line(t, 140));
                } else if code.contains('{') || next_indented {
                    let span = if code.contains('{') { 20 } else { 4 };
                    i = collapse_import_until(
                        lines,
                        lang,
                        i,
                        span,
                        |s| rust_import_line_code(s).ends_with(';'),
                        &mut reexports,
                    );
                } else {
                    reexports.push(cap_skeleton_line(t, 140));
                }
            } else if code.ends_with(';') {
                import_lines += 1;
            } else if code.contains('{') || next_indented {
                let span = if code.contains('{') {
                    SKIP_IMPORT_MAX_SPAN
                } else {
                    4
                };
                let (end, complete) =
                    skip_import_until(lines, i, span, |s| rust_import_line_code(s).ends_with(';'));
                import_lines += end - i + 1;
                import_lines_partial |= !complete;
                i = end;
            } else {
                import_lines += 1;
            }
        } else if lang == SkeletonLang::Clike {
            if re_is_match(&CLIKE_IMPORT_RE, t) {
                import_lines += 1;
            } else if re_is_match(&CLIKE_USING_RE, t) && !re_is_match(&CLIKE_USING_STMT_RE, t) {
                match classify_clike_using(t) {
                    ClikeUsingKind::Alias => reexports.push(cap_skeleton_line(t, 140)),
                    ClikeUsingKind::Import => import_lines += 1,
                    ClikeUsingKind::LocalDecl => {}
                }
            }
        }

        i += 1;
    }

    let cmt = if lang == SkeletonLang::Py { "#" } else { "//" };
    let mut out: Vec<String> = Vec::new();
    if import_lines > 0 {
        let unit = if import_lines == 1 && !import_lines_partial {
            "line"
        } else {
            "lines"
        };
        let suffix = if import_lines_partial { "+" } else { "" };
        out.push(format!("{cmt} imports: {import_lines}{suffix} {unit}"));
    }
    if reexports.len() > 6 {
        let total = reexports.len();
        reexports.truncate(6);
        reexports.push(format!("{cmt} ... (+{} more re-exports)", total - 6));
    }
    out.extend(reexports);
    out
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

#[cfg(test)]
mod tests {
    use super::*;

    fn to_lines(src: &str) -> Vec<String> {
        src.lines().map(str::to_owned).collect()
    }

    #[test]
    fn imports_collapse_to_single_line_across_languages_and_keep_rust_pub_reexports() {
        let single = to_lines("import os\ndef main():\n    pass\n");
        assert_eq!(
            extract_skeleton_imports(&single, SkeletonLang::Py),
            vec!["# imports: 1 line"]
        );

        let clike = to_lines(
            "#include <vector>\n#include \"local.h\"\nusing namespace std;\nusing Foo::bar; /* a = b */\nusing Id = unsigned long;\nusing (var x = open()) {}\nclass A {\n    void run() {\n        using var reader = open();\n        using Stream s = open();\n    }\n}\n",
        );
        assert_eq!(
            extract_skeleton_imports(&clike, SkeletonLang::Clike),
            vec!["// imports: 4 lines", "using Id = unsigned long;"]
        );

        let rust = to_lines(
            "use std::fs;\nuse std::io; // needed for Read\npub struct Config {\n    pub x: usize,\n}\npub(crate) use crate::internal::A;\npub(crate) extern crate alloc;\npub extern crate std as api; // public re-export\nuse std::{\n    // comment with ;\n    path,\n}; // end imports\npub use crate::api::{\n    One,\n    Two,\n}; // api\nfn f() {}\n",
        );
        assert_eq!(
            extract_skeleton_imports(&rust, SkeletonLang::Rust),
            vec![
                "// imports: 8 lines",
                "pub extern crate std as api; // public re-export",
                "pub use crate::api::{ One, Two, }; // api",
            ]
        );

        // 22-line grouped Rust import counts all 22 lines accurately (opening + 20 items + closing).
        let mut grouped = vec!["use crate::big::{".to_owned()];
        for n in 0..20 {
            grouped.push(format!("    Item{n},"));
        }
        grouped.push("};".to_owned());
        grouped.push("pub fn run() {}".to_owned());
        assert_eq!(
            extract_skeleton_imports(&grouped, SkeletonLang::Rust),
            vec!["// imports: 22 lines"]
        );

        // Unclosed/oversized grouped import beyond SKIP_IMPORT_MAX_SPAN reports a partial `+` count.
        let mut huge = vec!["use crate::huge::{".to_owned()];
        for n in 0..(SKIP_IMPORT_MAX_SPAN + 5) {
            huge.push(format!("    Sym{n},"));
        }
        huge.push("};".to_owned());
        assert_eq!(
            extract_skeleton_imports(&huge, SkeletonLang::Rust),
            vec![format!("// imports: {SKIP_IMPORT_MAX_SPAN}+ lines")]
        );

        let no_imports = to_lines("pub fn solo() -> usize { 1 }\n");
        assert_eq!(
            extract_skeleton_imports(&no_imports, SkeletonLang::Rust),
            Vec::<String>::new()
        );
    }
}
