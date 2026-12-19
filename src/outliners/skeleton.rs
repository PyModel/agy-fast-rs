//! Skeleton extraction, formatting, and dual UTF-16/UTF-8 budget packing
//! (port of `src/tools/outliners/skeleton.ts`).

use std::sync::LazyLock;

use regex::{Captures, Regex};

use crate::utils::utf16::{is_js_whitespace, js_trim, slice_safe_chars, utf16_len};

use super::brace_scanner::scan_braces_on_line;
use super::python::{PyLexFrame, match_python_string_start, step_python_lex_frame};
use super::types::{BraceLang, ScanState, SymbolEntry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkeletonLang {
    Ts,
    Py,
    Go,
    Rust,
    Clike,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkeletonUnitLabel {
    Members,
    Lines,
}

impl SkeletonUnitLabel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::Lines => "lines",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkeletonPartialSpec {
    pub doc_lines: Vec<String>,
    pub decl_lines: Vec<String>,
    pub member_chunks: Vec<String>,
    pub extra_omitted_count: usize,
    pub closing_line: Option<String>,
    pub member_indent: String,
    pub unit_label: SkeletonUnitLabel,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkeletonBlock {
    pub text: String,
    pub partial: Option<SkeletonPartialSpec>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuiltSkeletonSection {
    Skeleton {
        header: String,
        blocks: Vec<SkeletonBlock>,
        full_text: String,
    },
    Outline {
        header: String,
        symbols: Vec<SymbolEntry>,
        full_text: String,
    },
    Static {
        full_text: String,
    },
}

impl BuiltSkeletonSection {
    #[must_use]
    pub fn full_text(&self) -> &str {
        match self {
            Self::Skeleton { full_text, .. }
            | Self::Outline { full_text, .. }
            | Self::Static { full_text } => full_text,
        }
    }

    #[must_use]
    pub fn into_full_text(self) -> String {
        match self {
            Self::Skeleton { full_text, .. }
            | Self::Outline { full_text, .. }
            | Self::Static { full_text } => full_text,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackedSkeleton {
    pub text: String,
    pub truncated: bool,
}

const SKELETON_TYPE_KINDS: &[&str] = &[
    "interface",
    "type",
    "enum",
    "struct",
    "trait",
    "record",
    "protocol",
    "union",
];

const SKELETON_CONTAINER_KINDS: &[&str] = &["class", "impl", "namespace", "mod"];

const CLASS_FIELD_MODIFIERS: &[&str] = &[
    "public",
    "private",
    "protected",
    "internal",
    "static",
    "readonly",
    "final",
    "volatile",
    "const",
    "override",
    "declare",
    "abstract",
    "lateinit",
    "val",
    "var",
];

static WS_RUN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+").ok());
static TS_IMPORT_START_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^import(?-u:\b)").ok());
static TS_DYNAMIC_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^import\s*\(").ok());
static TRAILING_SEMI_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r";\s*$").ok());
static TS_FROM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?-u:\b)from\s+['"`]"#).ok());
static TS_REQUIRE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:const|let|var)\s+[^=]+=\s*require\s*\(").ok());
static PY_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:import\s+\S|from\s+\S+\s+import(?-u:\b))").ok());
static GO_IMPORT_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^import\s*\(").ok());
static GO_IMPORT_SINGLE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^import\s+(?:[A-Za-z_.][A-Za-z0-9_]*\s+)?""#).ok());
static LINE_COMMENT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"//.*$").ok());
static RUST_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:pub(?:\([^)]*\))?\s+)?(?:use|extern\s+crate)\s+").ok());
static CLIKE_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^(?:import\s+|#include\s+[<"])"#).ok());
static CLIKE_USING_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^using\s+").ok());
static CLIKE_USING_STMT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^using\s+\(").ok());

static PY_HASH_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^#+\s*").ok());
static SLASH_PREFIX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^/+\s*").ok());
static RULE_ONLY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^[-=*_]+$").ok());
static BLOCK_CMT_OPEN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^/\*+\s?").ok());
static BLOCK_CMT_CLOSE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\*+/$").ok());
static BLOCK_CMT_STAR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\*\s?").ok());

static PY_DEF_OR_CLASS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[ \t]*(?:async\s+def|def|class)(?-u:\b)").ok());
static PY_STMT_KW_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:pass|return|raise|if|for|while|with|try|except|else|elif|assert)(?-u:\b)").ok()
});
static IDENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());
static CLASS_FIELD_REST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_#$][A-Za-z0-9_:<>,\[\]?*& ]*$").ok());
static CLASS_STMT_SKIP_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:if|for|while|switch|case|default|return|throw|try|catch|finally|else|break|continue|super|this\.|\{|\})",
    )
    .ok()
});
static EXPORT_CONST_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^export\s+const\s+([A-Za-z_$][A-Za-z0-9_$]*)(?-u:\b)").ok());
static EXPORT_CONST_ENUM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^export\s+const\s+enum(?-u:\b)").ok());

#[inline]
fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

#[inline]
fn re_captures<'t>(re: &LazyLock<Option<Regex>>, text: &'t str) -> Option<Captures<'t>> {
    re.as_ref().and_then(|r| r.captures(text))
}

#[inline]
fn re_strip_first(re: &LazyLock<Option<Regex>>, text: &str) -> String {
    re.as_ref()
        .map_or_else(|| text.to_string(), |r| r.replace(text, "").into_owned())
}

#[inline]
fn js_trim_end(s: &str) -> &str {
    s.trim_end_matches(is_js_whitespace)
}

#[inline]
fn leading_ws(s: &str) -> &str {
    let end = s.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
    s.get(..end).unwrap_or("")
}

#[inline]
fn indent_width_4(s: &str) -> usize {
    leading_ws(s)
        .bytes()
        .map(|b| if b == b'\t' { 4 } else { 1 })
        .sum()
}

#[inline]
fn next_char_len(text: &str, idx: usize) -> usize {
    text.get(idx..)
        .and_then(|s| s.chars().next())
        .map_or(1, char::len_utf8)
}

fn skeleton_lang_for_path(ext_path: &str) -> Option<SkeletonLang> {
    let base = ext_path
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let dot = base.rfind('.')?;
    if dot == 0 {
        return None;
    }
    match base.get(dot..).unwrap_or("") {
        ".ts" | ".tsx" | ".mts" | ".cts" | ".js" | ".jsx" | ".mjs" | ".cjs" => {
            Some(SkeletonLang::Ts)
        }
        ".py" | ".pyi" => Some(SkeletonLang::Py),
        ".go" => Some(SkeletonLang::Go),
        ".rs" => Some(SkeletonLang::Rust),
        ".java" | ".kt" | ".kts" | ".cs" | ".swift" | ".c" | ".cc" | ".cpp" | ".cxx" | ".h"
        | ".hpp" | ".hh" | ".hxx" => Some(SkeletonLang::Clike),
        _ => None,
    }
}

const fn skeleton_brace_lang(lang: SkeletonLang) -> BraceLang {
    match lang {
        SkeletonLang::Ts => BraceLang::Js,
        SkeletonLang::Go => BraceLang::Go,
        SkeletonLang::Rust => BraceLang::Rust,
        SkeletonLang::Py | SkeletonLang::Clike => BraceLang::C,
    }
}

fn cap_skeleton_line(line: &str, max_len: usize) -> String {
    if utf16_len(line) <= max_len {
        line.to_string()
    } else {
        format!("{}...", slice_safe_chars(line, max_len.saturating_sub(3)))
    }
}

#[must_use]
pub fn format_symbol_line(s: &SymbolEntry) -> String {
    let indent = "  ".repeat(s.depth);
    let span = if s.end_line > s.start_line {
        format!("L{}-L{}", s.start_line, s.end_line)
    } else {
        format!("L{}", s.start_line)
    };
    match s.detail.as_deref() {
        Some(detail) if !detail.is_empty() => {
            format!("{indent}{span} [{}] {} {detail}", s.kind, s.name)
        }
        _ => format!("{indent}{span} [{}] {}", s.kind, s.name),
    }
}

pub fn format_standard_outline_section(
    rel_path: &str,
    line_count: usize,
    symbols: Vec<SymbolEntry>,
    header_suffix: &str,
) -> BuiltSkeletonSection {
    let header = format!("## Outline: {rel_path} ({line_count} lines){header_suffix}");
    if symbols.is_empty() {
        return BuiltSkeletonSection::Static {
            full_text: format!("{header}\n(no top-level symbols detected)"),
        };
    }
    let body = symbols
        .iter()
        .map(format_symbol_line)
        .collect::<Vec<_>>()
        .join("\n");
    let full_text = format!("{header}\n{body}");
    BuiltSkeletonSection::Outline {
        header,
        symbols,
        full_text,
    }
}

fn advance_python_lex_line(line: &str, stack: &mut Vec<PyLexFrame>) {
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

fn extract_skeleton_imports(lines: &[String], lang: SkeletonLang) -> Vec<String> {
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

fn is_single_line_attr_or_decorator(trimmed: &str, lang: SkeletonLang) -> bool {
    match lang {
        SkeletonLang::Rust => trimmed.starts_with("#["),
        SkeletonLang::Ts | SkeletonLang::Py => trimmed.starts_with('@'),
        SkeletonLang::Clike => trimmed.starts_with('@') || trimmed.starts_with('['),
        SkeletonLang::Go => false,
    }
}

/// Walk backwards from `start_idx - 1` past any attached attribute (`#[...]`, `[Attr]`)
/// or decorator (`@Dec(...)`) lines so doc comments above attributes are preserved.
fn find_doc_anchor_idx(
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

fn extract_preceding_doc(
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

struct CollapsedHeader {
    out_lines: Vec<String>,
    header_end_line: usize,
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

fn collapse_brace_callable(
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

fn collapse_python_callable(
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

fn render_type_block(lines: &[String], sym: &SymbolEntry, lang: SkeletonLang) -> Vec<String> {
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

fn build_type_skeleton_block(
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

struct ClassField {
    line: usize,
    text: String,
}

fn scan_class_member_fields(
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

fn scan_top_level_exported_consts(lines: &[String], existing: &[SymbolEntry]) -> Vec<SymbolEntry> {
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
fn find_const_rhs_delimiter(line: &str) -> Option<(u8, usize)> {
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
