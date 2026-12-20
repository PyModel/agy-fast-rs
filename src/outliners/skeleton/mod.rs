//! Skeleton extraction, formatting, and dual UTF-16/UTF-8 budget packing
//! (port of `src/tools/outliners/skeleton.ts`).

mod callables;
mod imports_docs;
mod members;
mod pack;

use std::sync::LazyLock;

use regex::Regex;

use crate::outliners::types::{BraceLang, SymbolEntry};
use crate::utils::utf16::{is_js_whitespace, slice_safe_chars, utf16_len};

pub use pack::{build_skeleton_section, pack_skeleton_to_budget};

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
