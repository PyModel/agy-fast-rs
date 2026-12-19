//! Port of `src/utils/smart-search.ts` (`symbol`, `enclosing`, `related`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant as StdInstant};

use indexmap::IndexMap;
use regex::{Regex, RegexBuilder};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;

use crate::outliners::{SymbolEntry, extract_symbols_from_lines};
use crate::utils::exec_utils::{ExecOptions, exec_binary_async};
use crate::utils::fs_utils::{
    DEFAULT_IGNORE_DIRS, DecodeTextBufferOptions, decode_text_buffer, fingerprint_from_meta,
    is_likely_binary, read_regular_file_nofollow_bounded, relative_path, resolve_path,
    to_posix_path,
};
use crate::utils::utf16::{cmp_utf16, is_js_whitespace, js_trim, slice_safe_chars, utf16_len};
use crate::utils::workspace_cache::{
    format_did_you_mean_suffix_sync, get_cached_outline, set_cached_outline,
};

use super::content::{FileMatches, run_content_search_in_process};
use super::format::{MAX_SEARCH_LINE_CHARS, format_line_snippet};
use super::git::non_interactive_git_env;
use super::{OutputMode, QueryBudgetContext, SearchQuery, SearchQueryType};

pub const MAX_ENCLOSING_FILES: usize = 20;
pub const MAX_ENCLOSING_CONCURRENCY: usize = 6;
const MAX_ENC_LINES: usize = 40;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_AUX_CONFIG_BYTES: u64 = 512 * 1024;
const MAX_GO_PACKAGE_PROBE_BYTES: u64 = 256 * 1024;
const SYMBOL_SCAN_CAP: usize = 200;
const SYMBOL_CAP_NO_DEFS_NOTE: &str = "[note: 200-match cap reached with 0 definitions found — narrow path/glob to locate definitions]";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SymbolBucket {
    Definitions,
    ExportsImports,
    Usages,
    TestsComments,
}

impl SymbolBucket {
    pub const ALL: [Self; 4] = [
        Self::Definitions,
        Self::ExportsImports,
        Self::Usages,
        Self::TestsComments,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Definitions => "definitions",
            Self::ExportsImports => "exports/imports",
            Self::Usages => "usages",
            Self::TestsComments => "tests/comments",
        }
    }

    #[must_use]
    pub const fn rank(self) -> usize {
        match self {
            Self::Definitions => 0,
            Self::ExportsImports => 1,
            Self::Usages => 2,
            Self::TestsComments => 3,
        }
    }
}

pub type CustomFitFn = Box<dyn Fn(usize, usize) -> Option<String> + Send + Sync>;

pub struct RenderedSmartSection {
    pub text: String,
    pub custom_fit: Option<CustomFitFn>,
}

impl std::fmt::Debug for RenderedSmartSection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedSmartSection")
            .field("text_len", &self.text.len())
            .field("custom_fit", &self.custom_fit.as_ref().map(|_| "<fn>"))
            .finish()
    }
}

static TEST_PATH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?:^|/)(?i-u:test|tests|__tests__|spec|specs)/|\.(?i-u:test|spec)\.[^.]+$|(?:^|/)(?i-u:test_)[^/]+\.(?i-u:py)$|(?i-u:_test\.go)$",
    )
    .ok()
});

static STMT_KW_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:return|throw|await|yield|new|delete|typeof|case|else|raise|assert|del|go|defer|package|import|from|export|if|for|while|switch|catch|with)(?-u:\b)",
    )
    .ok()
});

static C_PREPROCESSOR_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^#\s*(?:include|include_next|define|undef|if|ifdef|ifndef|elif|else|endif|pragma|error|warning|line)(?-u:\b)",
    )
    .ok()
});

static IMPORT_LINE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?:^\s*(?:import|export|from|(?:pub(?:\([^)]*\))?\s+)?(?:use|mod)|#include)(?-u:\b)|(?-u:\b)from\s+['\x22]|(?-u:\b)require\s*\(|(?-u:\b)import\s*\()",
    )
    .ok()
});

static PY_FROM_REL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*from\s+(\.+)([A-Za-z0-9_.]*)\s+import\s+(\([^)]*\)|[^\n#]+)").ok()
});
static PY_FROM_ABS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*from\s+([A-Za-z_][A-Za-z0-9_.]*)\s+import\s+(\([^)]*\)|[^\n#]+)").ok()
});
static PY_IMPORT_ABS_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*import\s+([^\n#]+)").ok());
static PY_IDENT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*$").ok());
static PY_AS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"\s+as\s+").ok());
static PY_FROM_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^from\s+\.+[A-Za-z0-9_.]*\s+import\s+").ok());
static ANY_FROM_SPEC_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)from\s+['\x22]([^'\x22]+)['\x22]").ok());
static ANY_IMPORT_SIDE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*import\s+['\x22]([^'\x22]+)['\x22]").ok());
static ANY_CALL_SPEC_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?:import|require)\s*\(\s*['\x22]([^'\x22]+)['\x22]\s*\)").ok()
});
static REL_AT_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*@import\s+['\x22](\.[^'\x22]+)['\x22]").ok());
static C_INCLUDE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?m)^[ \t]*#include\s+"([^"]+)""#).ok());
static GO_PACKAGE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?m)^[ \t]*package\s+([A-Za-z_][A-Za-z0-9_]*)").ok());
static GO_SINGLE_IMPORT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"(?m)^[ \t]*import\s+(?:[A-Za-z_.\x20\t]+\s+)?"([^"]+)""#).ok());
static GO_IMPORT_BLOCK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?ms)^[ \t]*import\s*\((.*?)\)").ok());
static GO_QUOTED_PATH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#""([^"]+)""#).ok());
static RUST_MOD_DECL_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?m)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?mod\s+([A-Za-z_][A-Za-z0-9_]*)\s*;").ok()
});
static RUST_USE_STMT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?ms)^[ \t]*(?:pub(?:\([^)]*\))?\s+)?use\s+([^;]+);").ok());

static QUOTED_REL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"['\x22](\.[^'\x22]+)['\x22]").ok());
static QUOTED_ANY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"['\x22]([^'\x22]+)['\x22]").ok());
static QUERY_HASH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[?#].*$").ok());
static STRIP_SRC_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:src|lib|app|pkg)/").ok());

const C_EXTS: &[&str] = &[
    ".java", ".kt", ".kts", ".cs", ".c", ".cc", ".cpp", ".cxx", ".h", ".hh", ".hpp", ".hxx", ".m",
    ".mm", ".swift",
];
const JS_TS_EXTS: &[&str] = &[".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs"];
const PREPROCESSOR_EXTS: &[&str] = &[
    ".c", ".cc", ".cpp", ".cxx", ".c++", ".h", ".hh", ".hpp", ".hxx", ".h++", ".m", ".mm", ".inl",
    ".ipp", ".tpp", ".cs", ".cu", ".cuh", ".swift", ".glsl", ".hlsl", ".metal", ".vert", ".frag",
];
const CTRL_KEYWORDS: &[&str] = &["if", "for", "while", "switch", "catch", "with"];
const REGEX_PREV_KEYWORDS: &[&str] = &[
    "return", "case", "throw", "in", "of", "typeof", "void", "delete", "new", "yield", "await",
    "else", "do", "export", "default",
];
const EXT_CANDS: &[&str] = &[
    ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts", ".py", ".json",
];
const IDX_CANDS: &[&str] = &[
    "index.ts",
    "index.tsx",
    "index.js",
    "index.jsx",
    "index.mjs",
    "index.cjs",
    "__init__.py",
];
const COCHANGE_LOCKFILES: &[&str] = &[
    "package-lock.json",
    "pnpm-lock.yaml",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "cargo.lock",
    "uv.lock",
    "poetry.lock",
    "composer.lock",
    "gemfile.lock",
    "podfile.lock",
];

fn posix_extname(p: &str) -> String {
    let base = p.rsplit('/').next().unwrap_or(p);
    match base.rfind('.') {
        Some(idx) if idx > 0 => base.get(idx..).unwrap_or("").to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn posix_dirname(p: &str) -> &str {
    match p.rfind('/') {
        Some(0) => "/",
        Some(idx) => p.get(..idx).unwrap_or("."),
        None => ".",
    }
}

fn posix_basename<'a>(p: &'a str, strip_ext: &str) -> &'a str {
    let base = p.rsplit('/').next().unwrap_or(p);
    if !strip_ext.is_empty() && base.len() > strip_ext.len() {
        let split_at = base.len() - strip_ext.len();
        if base
            .get(split_at..)
            .is_some_and(|tail| tail.eq_ignore_ascii_case(strip_ext))
        {
            return base.get(..split_at).unwrap_or(base);
        }
    }
    base
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Builds a regex pattern matching a symbol with word boundaries on ASCII word edges.
#[must_use]
pub fn build_symbol_regex_pattern(sym: &str) -> String {
    let lead = sym
        .as_bytes()
        .first()
        .is_some_and(|&b| is_ascii_word_byte(b));
    let trail = sym
        .as_bytes()
        .last()
        .is_some_and(|&b| is_ascii_word_byte(b));
    format!(
        "{}{}{}",
        if lead { r"\b" } else { "" },
        regex::escape(sym),
        if trail { r"\b" } else { "" }
    )
}

fn build_symbol_regex_pattern_ascii(sym: &str) -> String {
    let lead = sym
        .as_bytes()
        .first()
        .is_some_and(|&b| is_ascii_word_byte(b));
    let trail = sym
        .as_bytes()
        .last()
        .is_some_and(|&b| is_ascii_word_byte(b));
    format!(
        "{}{}{}",
        if lead { r"(?-u:\b)" } else { "" },
        regex::escape(sym),
        if trail { r"(?-u:\b)" } else { "" }
    )
}

pub fn is_test_file_path(rel: &str) -> bool {
    TEST_PATH_RE.as_ref().is_some_and(|re| re.is_match(rel))
}

pub fn is_comment_line(trimmed: &str, rel_path: Option<&str>) -> bool {
    if trimmed.starts_with("//") || trimmed.starts_with("/*") || trimmed.starts_with('*') {
        return true;
    }
    if !trimmed.starts_with('#') {
        return false;
    }
    if !C_PREPROCESSOR_LINE_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
    {
        return true;
    }
    let Some(rp) = rel_path else {
        return false;
    };
    let norm = rp.replace('\\', "/");
    let ext = posix_extname(&norm);
    !PREPROCESSOR_EXTS.contains(&ext.as_str())
}

struct SymbolClassifier {
    imp_exp_re: Option<Regex>,
    def_res: Vec<Regex>,
    bare_method_re: Option<Regex>,
    c_method_re: Option<Regex>,
    is_ctrl: bool,
}

impl SymbolClassifier {
    fn new(symbol: &str, case_sensitive: bool) -> Self {
        let s = build_symbol_regex_pattern_ascii(symbol);
        let mod_kw = "(?:public|private|protected|internal|static|final|abstract|sealed|partial|readonly|virtual|override|async|synchronized|inline|constexpr|explicit|extern|friend|get|set)";
        let compile = |pat: String| -> Option<Regex> {
            RegexBuilder::new(&pat)
                .case_insensitive(!case_sensitive)
                .build()
                .ok()
        };
        let imp_exp_re = compile(format!(
            r"^(?:import(?-u:\b)|export\s+(?:type\s+)?\{{|export\s+\*|export\s+default\s+{s}(?:[^A-Za-z0-9_$]|$)|from\s+\S+\s+import(?-u:\b)|(?:pub(?:\([^)]*\))?\s+)?use\s+|(?:module\.)?exports(?:\.[A-Za-z0-9_$]+)?\s*=)|(?-u:\b)require\s*\("
        ));
        let def_pats = [
            format!(r"^#\s*define\s+{s}(?:\s|$|\()"),
            format!(
                r"^(?:export\s+(?:default\s+)?)?(?:declare\s+)?(?:abstract\s+)?(?:async\s+)?(?:function\s*\*?|class|interface|type|(?:const\s+)?enum|namespace)\s+{s}(?:\s|[<(={{:;]|$)"
            ),
            format!(
                r"^(?:export\s+)?(?:declare\s+)?(?:const|let|var)\s+{s}\s*(?::[^=]+)?=(?:[^=]|$)"
            ),
            format!(r"^(?:{mod_kw}\s+)+\*?{s}\s*(?:<[^>]*>)?\s*\("),
            format!(r"^(?:(?:async\s+)?def\s+{s}\s*\(|class\s+{s}\s*(?:\(|:))"),
            format!(
                r"^(?:func\s+(?:\([^)]*\)\s*)?{s}\s*(?:\[[^\]]*\])?\s*\(|type\s+{s}(?:\s|\[|$))"
            ),
            format!(
                r#"^(?:pub(?:\([^)]*\))?\s+)?(?:default\s+)?(?:const\s+)?(?:async\s+)?(?:unsafe\s+)?(?:extern(?:\s+"[^"]*")?\s+)?(?:fn|struct|enum|trait|type|mod|macro_rules!)\s+{s}(?:\s|[<({{:;!]|$)"#
            ),
            format!(
                r"^(?:(?:{mod_kw}|template\s*<[^>]*>)\s+)*(?:class|interface|struct|enum|record)\s+{s}(?:\s|[<:{{;]|$)"
            ),
            format!(
                r"^{mod_kw}\s+[A-Za-z0-9_:<>,\s*&\[\]?~]+\s+(?:[A-Za-z_][A-Za-z0-9_:]*::)?{s}\s*(?:<[^>]*>)?\s*\("
            ),
        ];
        let def_res: Vec<Regex> = def_pats.into_iter().filter_map(compile).collect();
        let bare_method_re = compile(format!(
            r"^\*?{s}\s*(?:<[^>]*>)?\s*\([^)]*\)\s*(?::[^{{;]+)?\s*\{{"
        ));
        let c_method_re = compile(format!(
            r"^[A-Za-z_~][A-Za-z0-9_:<>,\s*&\[\]?]*\s+(?:[A-Za-z_][A-Za-z0-9_:]*::)?{s}\s*(?:<[^>]*>)?\s*\("
        ));
        Self {
            imp_exp_re,
            def_res,
            bare_method_re,
            c_method_re,
            is_ctrl: CTRL_KEYWORDS.contains(&symbol),
        }
    }

    fn classify(&self, rel: &str, line: &str) -> SymbolBucket {
        let t = js_trim(line);
        if t.is_empty() || is_comment_line(t, Some(rel)) || is_test_file_path(rel) {
            return SymbolBucket::TestsComments;
        }
        if self.imp_exp_re.as_ref().is_some_and(|re| re.is_match(t)) {
            return SymbolBucket::ExportsImports;
        }
        if self.def_res.iter().any(|re| re.is_match(t))
            || (!self.is_ctrl
                && self
                    .bare_method_re
                    .as_ref()
                    .is_some_and(|re| re.is_match(t)))
        {
            return SymbolBucket::Definitions;
        }
        let ext = posix_extname(rel);
        if C_EXTS.contains(&ext.as_str())
            && !STMT_KW_RE.as_ref().is_some_and(|re| re.is_match(t))
            && self.c_method_re.as_ref().is_some_and(|re| re.is_match(t))
        {
            return SymbolBucket::Definitions;
        }
        SymbolBucket::Usages
    }
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "bounded convergence ratio matching TS shrinkLine"
)]
fn shrink_line(prefix: &str, text: &str, max_c: usize, max_b: usize) -> Option<String> {
    let p_c = utf16_len(prefix);
    let p_b = prefix.len();
    if max_c < p_c + 12 || max_b < p_b + 12 {
        return None;
    }
    let ac = max_c - p_c;
    let ab = max_b - p_b;
    let text_len = utf16_len(text);
    let mut w = text_len.min(ac.min(ab).saturating_sub(3).max(8));
    for _ in 0..6 {
        let ellipsis = if w < text_len { "..." } else { "" };
        let c = format!("{prefix}{}{ellipsis}", slice_safe_chars(text, w));
        let cc = utf16_len(&c);
        let cb = c.len();
        if cc <= max_c && cb <= max_b {
            return Some(c);
        }
        let ratio = (ac as f64 / cc.max(1) as f64).min(ab as f64 / cb.max(1) as f64);
        let next = ((w as f64) * ratio).floor() as usize;
        if next < 10 {
            break;
        }
        w = next - 2;
    }
    None
}

#[derive(Clone)]
struct RenderItem {
    bucket: Option<SymbolBucket>,
    file: String,
    body: String,
    compact_body: Option<String>,
    shrink_prefix: Option<String>,
    shrink_text: Option<String>,
    hit_count: usize,
}

#[derive(Clone, Copy)]
enum CountUnit {
    Hits,
    Blocks,
}

impl CountUnit {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Hits => "hits",
            Self::Blocks => "blocks",
        }
    }
}

fn cap_bucketed_items(
    items: Vec<RenderItem>,
    max_hits: usize,
    unit: CountUnit,
) -> (Vec<RenderItem>, usize, usize) {
    let mut kept = Vec::new();
    let mut kept_hits = 0usize;
    let mut om_non_test = 0usize;
    let mut om_test = 0usize;
    for it in items {
        if kept_hits < max_hits {
            kept_hits += it.hit_count;
            kept.push(it);
        } else if it.bucket == Some(SymbolBucket::TestsComments) {
            om_test += it.hit_count;
        } else {
            om_non_test += match unit {
                CountUnit::Hits => it.hit_count,
                CountUnit::Blocks => 1,
            };
        }
    }
    (kept, om_non_test, om_test)
}

#[expect(
    clippy::too_many_arguments,
    reason = "mirrors TS createBudgetedRenderer parameters"
)]
fn create_budgeted_renderer(
    header: String,
    items: Vec<RenderItem>,
    bucketed: bool,
    unit: CountUnit,
    base_om_non_test: usize,
    base_om_test: usize,
    scan_truncated: bool,
    budget_exceeded: bool,
    lead_note: Option<String>,
    extra_footer_note: Option<String>,
) -> RenderedSmartSection {
    if items.is_empty() {
        let msg = if budget_exceeded {
            "(no matches before scan budget reached — narrow 'path' or 'glob')"
        } else {
            "(no matches)"
        };
        return RenderedSmartSection {
            text: format!("{header}\n{msg}"),
            custom_fit: None,
        };
    }

    let header_fallback = header.clone();
    let render_fn = move |cb: usize, bb: usize| -> Option<String> {
        let make_footer = |om_non_test: usize, om_test: usize, shown: usize| -> String {
            if !bucketed {
                if om_non_test > 0
                    || scan_truncated
                    || budget_exceeded
                    || extra_footer_note.is_some()
                {
                    let mut extras = Vec::new();
                    if let Some(ref note) = extra_footer_note {
                        extras.push(note.as_str());
                    }
                    if budget_exceeded {
                        extras.push("scan budget reached");
                    }
                    let suffix = if extras.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", extras.join("; "))
                    };
                    let plus = if scan_truncated { "+" } else { "" };
                    return format!(
                        "\n... [truncated: showed {shown} of {}{plus} enclosing blocks{suffix}]",
                        items.len()
                    );
                }
                return String::new();
            }
            let mut p = Vec::new();
            if om_non_test > 0 {
                let plus = if scan_truncated { "+" } else { "" };
                p.push(format!("+{om_non_test}{plus} more {}", unit.as_str()));
            }
            if om_test > 0 {
                let plus = if scan_truncated && om_non_test == 0 {
                    "+"
                } else {
                    ""
                };
                p.push(format!("+{om_test}{plus} hits in tests/comments"));
            }
            if om_non_test == 0 && om_test == 0 && scan_truncated {
                p.push(format!("truncated at {shown} matches"));
            }
            if let Some(ref note) = extra_footer_note {
                p.push(note.clone());
            }
            if budget_exceeded {
                p.push("scan budget reached — narrow 'path' or 'glob'".to_string());
            }
            if p.is_empty() {
                String::new()
            } else {
                format!("\n... ({})", p.join("; "))
            }
        };

        let bounded = cb < usize::MAX || bb < usize::MAX;
        let full_hdr = match &lead_note {
            Some(note) => format!("{header}\n{note}"),
            None => header.clone(),
        };
        let hdr = if lead_note.is_some()
            && bounded
            && (cb <= utf16_len(&full_hdr) + 24 || bb <= full_hdr.len() + 24)
        {
            header.as_str()
        } else {
            full_hdr.as_str()
        };
        let hdr_c = utf16_len(hdr);
        let hdr_b = hdr.len();
        if bounded && (cb <= hdr_c + 24 || bb <= hdr_b + 24) {
            return None;
        }

        let total_item_hits: usize = items.iter().map(|i| i.hit_count).sum();
        let max_ftr = make_footer(
            base_om_non_test
                + match unit {
                    CountUnit::Hits => total_item_hits,
                    CountUnit::Blocks => items.len(),
                },
            base_om_test + total_item_hits,
            items.len(),
        );
        let res_c = if bounded { utf16_len(&max_ftr) } else { 0 };
        let res_b = if bounded { max_ftr.len() } else { 0 };

        let mut parts: Vec<String> = vec![hdr.to_string()];
        let mut used_c = hdr_c;
        let mut used_b = hdr_b;
        let mut shown = 0usize;
        let mut om_non_test = base_om_non_test;
        let mut om_test = base_om_test;
        let mut stopped = false;
        let mut last_bucket: Option<SymbolBucket> = None;
        let mut last_file: Option<&str> = None;

        for it in &items {
            if stopped {
                if bucketed && it.bucket == Some(SymbolBucket::TestsComments) {
                    om_test += it.hit_count;
                } else {
                    om_non_test += match unit {
                        CountUnit::Hits => it.hit_count,
                        CountUnit::Blocks => 1,
                    };
                }
                continue;
            }
            let need_b = bucketed && it.bucket.is_some() && it.bucket != last_bucket;
            let b_part = if need_b && let Some(b) = it.bucket {
                format!("\n[{}]", b.as_str())
            } else {
                String::new()
            };
            let f_part = if need_b || last_file != Some(it.file.as_str()) {
                format!("\n{}", it.file)
            } else {
                String::new()
            };
            let pfx = format!("{b_part}{f_part}");
            let pfx_c = utf16_len(&pfx);
            let pfx_b = pfx.len();
            let mut chunk = format!("\n{}", it.body);
            let mut chunk_c = utf16_len(&chunk);
            let mut chunk_b = chunk.len();

            let fits = |c: usize, b: usize| -> bool {
                !bounded
                    || (used_c
                        .saturating_add(pfx_c)
                        .saturating_add(c)
                        .saturating_add(res_c)
                        <= cb
                        && used_b
                            .saturating_add(pfx_b)
                            .saturating_add(b)
                            .saturating_add(res_b)
                            <= bb)
            };

            if !fits(chunk_c, chunk_b) {
                if shown > 0 {
                    stopped = true;
                    if bucketed && it.bucket == Some(SymbolBucket::TestsComments) {
                        om_test += it.hit_count;
                    } else {
                        om_non_test += match unit {
                            CountUnit::Hits => it.hit_count,
                            CountUnit::Blocks => 1,
                        };
                    }
                    continue;
                }
                let comp = it.compact_body.as_ref().map(|c| format!("\n{c}"));
                if let Some(ref c_str) = comp
                    && fits(utf16_len(c_str), c_str.len())
                {
                    chunk.clone_from(c_str);
                    chunk_c = utf16_len(&chunk);
                    chunk_b = chunk.len();
                } else {
                    let overhead_c = used_c + pfx_c + res_c + 1;
                    let overhead_b = used_b + pfx_b + res_b + 1;
                    if cb < overhead_c || bb < overhead_b {
                        return None;
                    }
                    let shrunk = shrink_line(
                        it.shrink_prefix.as_deref().unwrap_or(""),
                        it.shrink_text.as_deref().unwrap_or(&it.body),
                        cb - overhead_c,
                        bb - overhead_b,
                    )?;
                    chunk = format!("\n{shrunk}");
                    chunk_c = utf16_len(&chunk);
                    chunk_b = chunk.len();
                }
                stopped = true;
            }
            parts.push(pfx);
            parts.push(chunk);
            used_c += pfx_c + chunk_c;
            used_b += pfx_b + chunk_b;
            shown += 1;
            last_bucket = it.bucket;
            last_file = Some(it.file.as_str());
        }

        if shown == 0 {
            return None;
        }
        let out = parts.concat();
        let ftr = make_footer(om_non_test, om_test, shown);
        if ftr.is_empty() {
            return Some(out);
        }
        let full = format!("{out}{ftr}");
        if utf16_len(&full) <= cb && full.len() <= bb {
            return Some(full);
        }
        if om_test > 0 {
            let sh = format!("{out}\n... (+{om_test} hits in tests/comments)");
            if utf16_len(&sh) <= cb && sh.len() <= bb {
                return Some(sh);
            }
        }
        Some(out)
    };

    let text = render_fn(usize::MAX, usize::MAX)
        .unwrap_or_else(|| format!("{header_fallback}\n(no matches)"));
    RenderedSmartSection {
        text,
        custom_fit: Some(Box::new(render_fn)),
    }
}

pub(crate) fn build_symbol_section(
    header: String,
    files: &[FileMatches],
    symbol: &str,
    case_sensitive: bool,
    max_results: usize,
    scan_truncated: bool,
    budget_exceeded: bool,
) -> RenderedSmartSection {
    let classifier = SymbolClassifier::new(symbol, case_sensitive);
    let mut b_defs = Vec::new();
    let mut b_imp = Vec::new();
    let mut b_use = Vec::new();
    let mut b_test = Vec::new();
    let mut raw_match_count = 0usize;

    for fm in files {
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let bucket = classifier.classify(&fm.file, &line.text);
            let prefix = format!("  {}: ", line.line_number);
            let item = RenderItem {
                bucket: Some(bucket),
                file: fm.file.clone(),
                body: format!(
                    "{prefix}{}",
                    format_line_snippet(line, MAX_SEARCH_LINE_CHARS)
                ),
                compact_body: None,
                shrink_prefix: Some(prefix),
                shrink_text: Some(line.text.clone()),
                hit_count: 1,
            };
            match bucket {
                SymbolBucket::Definitions => b_defs.push(item),
                SymbolBucket::ExportsImports => b_imp.push(item),
                SymbolBucket::Usages => b_use.push(item),
                SymbolBucket::TestsComments => b_test.push(item),
            }
        }
    }

    let has_defs = !b_defs.is_empty();
    let mut ordered = Vec::with_capacity(b_defs.len() + b_imp.len() + b_use.len() + b_test.len());
    ordered.extend(b_defs);
    ordered.extend(b_imp);
    ordered.extend(b_use);
    ordered.extend(b_test);

    let (kept, om_non_test, om_test) = cap_bucketed_items(ordered, max_results, CountUnit::Hits);
    let lead_note = if !has_defs
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };

    create_budgeted_renderer(
        header,
        kept,
        true,
        CountUnit::Hits,
        om_non_test,
        om_test,
        scan_truncated,
        budget_exceeded,
        lead_note,
        None,
    )
}

fn find_innermost_symbol(symbols: &[SymbolEntry], ln: usize) -> Option<&SymbolEntry> {
    let mut best: Option<&SymbolEntry> = None;
    let mut best_span = usize::MAX;
    for s in symbols {
        if s.start_line > ln || ln > s.end_line {
            continue;
        }
        let span = s.end_line - s.start_line;
        let is_better = match best {
            None => true,
            Some(b) => {
                span < best_span
                    || (span == best_span
                        && (s.depth > b.depth
                            || (s.depth == b.depth && s.start_line > b.start_line)))
            }
        };
        if is_better {
            best = Some(s);
            best_span = span;
        }
    }
    best
}

fn fmt_code_line(lines: &[String], ln: usize, hit: bool) -> String {
    let raw = ln
        .checked_sub(1)
        .and_then(|i| lines.get(i))
        .map_or("", String::as_str);
    let marker = if hit { '>' } else { ' ' };
    if utf16_len(raw) > 240 {
        format!("{marker} {ln}: {}...", slice_safe_chars(raw, 240))
    } else {
        format!("{marker} {ln}: {raw}")
    }
}

fn render_enclosing_block(
    sym: Option<&SymbolEntry>,
    hits: &[usize],
    lines: &[String],
    fallback: &str,
) -> (String, String, String) {
    let mut sorted: Vec<usize> = hits.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let hit_set: HashSet<usize> = sorted.iter().copied().collect();

    let Some(s) = sym else {
        let out: Vec<String> = sorted
            .iter()
            .map(|&ln| {
                if !lines.is_empty() {
                    fmt_code_line(lines, ln, true)
                } else if utf16_len(fallback) > 240 {
                    format!("> {ln}: {}...", slice_safe_chars(fallback, 240))
                } else {
                    format!("> {ln}: {fallback}")
                }
            })
            .collect();
        let first = out.first().cloned().unwrap_or_default();
        return (out.join("\n"), first.clone(), first);
    };

    let start = s.start_line.max(1);
    let max_end = if lines.is_empty() {
        s.end_line
    } else {
        lines.len()
    };
    let end = s.end_line.max(start).min(max_end);
    let range_str = if end > start {
        format!("L{start}-L{end}")
    } else {
        format!("L{start}")
    };
    let hdr = format!("  [{} {} {range_str}]", s.kind, s.name);
    let h0 = sorted.first().copied().unwrap_or(start);
    let h0_line = fmt_code_line(lines, h0, true);
    let mut compact_lines = vec![
        hdr.clone(),
        fmt_code_line(lines, start, hit_set.contains(&start)),
    ];
    if h0 != start {
        if h0 > start + 1 {
            compact_lines.push("  ...".to_string());
        }
        compact_lines.push(h0_line.clone());
    }
    let compact = compact_lines.join("\n");

    if end.saturating_sub(start) < MAX_ENC_LINES {
        let mut out = vec![hdr];
        for ln in start..=end {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        return (out.join("\n"), compact, h0_line);
    }

    let mut ivs: Vec<(usize, usize)> = vec![(start, (start + 2).min(end))];
    let mut omitted: Vec<usize> = Vec::new();
    for &hit in &sorted {
        let mut cand = ivs.clone();
        cand.push((hit.saturating_sub(3).max(start), (hit + 3).min(end)));
        cand.sort_unstable_by_key(|&(lo, _)| lo);
        let mut merged: Vec<(usize, usize)> = Vec::new();
        for (lo, hi) in cand {
            if let Some(prev) = merged.last_mut()
                && lo <= prev.1 + 1
            {
                prev.1 = prev.1.max(hi);
            } else {
                merged.push((lo, hi));
            }
        }
        let total: usize = merged.iter().map(|&(lo, hi)| hi - lo + 1).sum();
        if total <= MAX_ENC_LINES {
            ivs = merged;
        } else {
            omitted.push(hit);
        }
    }

    let mut out = vec![hdr];
    let mut prev_end = 0usize;
    for (lo, hi) in ivs {
        if prev_end > 0 && lo > prev_end + 1 {
            out.push("  ...".to_string());
        }
        for ln in lo..=hi {
            out.push(fmt_code_line(lines, ln, hit_set.contains(&ln)));
        }
        prev_end = hi;
    }
    if !omitted.is_empty() {
        let preview: Vec<String> = omitted.iter().take(4).map(|l| format!("L{l}")).collect();
        let more = if omitted.len() > 4 { ",..." } else { "" };
        out.push(format!(
            "  ... (+{} more hits in symbol at {}{more})",
            omitted.len(),
            preview.join(",")
        ));
    } else if prev_end < end {
        out.push("  ...".to_string());
    }
    (out.join("\n"), compact, h0_line)
}

pub(crate) struct SymbolModeOpts<'a> {
    pub symbol: &'a str,
    pub case_sensitive: bool,
    pub max_results: usize,
}

struct LoadedFileOutline {
    lines: Vec<String>,
    symbols: Vec<SymbolEntry>,
}

fn load_file_outline_sync(abs: &Path, use_cache: bool) -> Option<LoadedFileOutline> {
    let meta1 = std::fs::metadata(abs).ok()?;
    if !meta1.is_file() || meta1.len() > MAX_FILE_BYTES {
        return None;
    }
    let fp1 = fingerprint_from_meta(&meta1);
    let buf = std::fs::read(abs).ok()?;
    let label = abs.display().to_string();
    let decoded = decode_text_buffer(
        &buf,
        &DecodeTextBufferOptions {
            decode_utf16: false,
            allow_legacy_encoding: true,
            file_path: Some(&label),
        },
    )
    .ok()?;
    let lines: Vec<String> = decoded
        .content
        .replace("\r\n", "\n")
        .split('\n')
        .map(str::to_string)
        .collect();
    let stable = if use_cache && u64::try_from(buf.len()).ok() == Some(meta1.len()) {
        std::fs::metadata(abs).is_ok_and(|meta2| fingerprint_from_meta(&meta2) == fp1)
    } else {
        false
    };
    let cached = if stable {
        get_cached_outline(abs, fp1)
    } else {
        None
    };
    let symbols = if let Some(entry) = cached {
        entry.symbols
    } else {
        let mut sym_lines = lines.clone();
        if let Some(first) = sym_lines.first_mut()
            && let Some(stripped) = first.strip_prefix('\u{FEFF}')
        {
            *first = stripped.to_string();
        }
        let extracted = extract_symbols_from_lines(&label, &sym_lines);
        if stable && !decoded.content.contains('\u{FFFD}') {
            set_cached_outline(abs, fp1, lines.len(), decoded.encoding, extracted.clone());
        }
        extracted
    };
    Some(LoadedFileOutline { lines, symbols })
}

struct DedupEntry {
    file: String,
    sym: Option<SymbolEntry>,
    hits: Vec<usize>,
    fallback: String,
    bucket: Option<SymbolBucket>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "section builder mirrors the batch search result contract"
)]
pub(crate) async fn build_enclosing_section(
    header: String,
    base_cwd: &Path,
    files: &[FileMatches],
    symbol_mode: Option<&SymbolModeOpts<'_>>,
    scan_truncated: bool,
    budget_exceeded: bool,
    use_outline_cache: bool,
    remaining_ms: u64,
) -> RenderedSmartSection {
    let classifier = symbol_mode.map(|sm| SymbolClassifier::new(sm.symbol, sm.case_sensitive));
    let mut unique_files: Vec<(String, usize, usize)> = Vec::new();
    let mut seen_files: HashSet<&str> = HashSet::new();

    for fm in files {
        if !seen_files.insert(fm.file.as_str()) {
            continue;
        }
        let mut has_match = false;
        let mut best_rank = SymbolBucket::ALL.len();
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            has_match = true;
            if let Some(ref cls) = classifier {
                best_rank = best_rank.min(cls.classify(&fm.file, &line.text).rank());
            }
        }
        if has_match {
            let order = unique_files.len();
            unique_files.push((fm.file.clone(), best_rank, order));
        }
    }

    let mut to_inspect = unique_files.clone();
    if classifier.is_some() {
        to_inspect.sort_by_key(|&(_, rank, order)| (rank, order));
    }
    let capped_enclosing_files = unique_files.len() > MAX_ENCLOSING_FILES;
    to_inspect.truncate(MAX_ENCLOSING_FILES);
    let inspected_count = to_inspect.len();

    let sem = Arc::new(Semaphore::new(MAX_ENCLOSING_CONCURRENCY));
    let mut join_set = JoinSet::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(remaining_ms);
    let mut enclosing_timed_out = false;
    for (file, _, _) in to_inspect {
        if tokio::time::Instant::now() >= deadline {
            enclosing_timed_out = true;
            break;
        }
        let abs = resolve_path(&file, Some(base_cwd));
        let sem_clone = Arc::clone(&sem);
        join_set.spawn(async move {
            let Ok(permit) = sem_clone.acquire_owned().await else {
                return (file, None);
            };
            let loaded = tokio::task::spawn_blocking(move || {
                let _permit = permit;
                load_file_outline_sync(&abs, use_outline_cache)
            })
            .await
            .ok()
            .flatten();
            (file, loaded)
        });
    }

    let mut file_data: HashMap<String, LoadedFileOutline> = HashMap::new();
    loop {
        match tokio::time::timeout_at(deadline, join_set.join_next()).await {
            Ok(Some(Ok((file, Some(data))))) => {
                file_data.insert(file, data);
            }
            Ok(Some(_)) => {}
            Ok(None) => break,
            Err(_) => {
                enclosing_timed_out = true;
                join_set.abort_all();
                break;
            }
        }
    }

    let mut dedup: IndexMap<String, DedupEntry> = IndexMap::new();
    let mut raw_match_count = 0usize;
    let mut def_match_count = 0usize;

    for fm in files {
        let data = file_data.get(&fm.file);
        for line in &fm.lines {
            if !line.is_match {
                continue;
            }
            raw_match_count += 1;
            let sym = data.and_then(|d| find_innermost_symbol(&d.symbols, line.line_number));
            let key = match sym {
                Some(s) => format!("{}\0{}\0{}", fm.file, s.start_line, s.end_line),
                None => format!("{}\0raw\0{}", fm.file, line.line_number),
            };
            let bucket = classifier
                .as_ref()
                .map(|cls| cls.classify(&fm.file, &line.text));
            if bucket == Some(SymbolBucket::Definitions) {
                def_match_count += 1;
            }
            if let Some(ex) = dedup.get_mut(&key) {
                ex.hits.push(line.line_number);
                if let (Some(b), Some(eb)) = (bucket, ex.bucket)
                    && b.rank() < eb.rank()
                {
                    ex.bucket = Some(b);
                }
            } else {
                dedup.insert(
                    key,
                    DedupEntry {
                        file: fm.file.clone(),
                        sym: sym.cloned(),
                        hits: vec![line.line_number],
                        fallback: line.text.clone(),
                        bucket,
                    },
                );
            }
        }
    }

    let mut items: Vec<RenderItem> = dedup
        .into_values()
        .map(|e| {
            let lines = file_data
                .get(&e.file)
                .map_or(&[][..], |d| d.lines.as_slice());
            let (body, compact_body, last_hit) =
                render_enclosing_block(e.sym.as_ref(), &e.hits, lines, &e.fallback);
            let unique_hits: HashSet<usize> = e.hits.into_iter().collect();
            RenderItem {
                bucket: e.bucket,
                file: e.file,
                body,
                compact_body: Some(compact_body),
                shrink_prefix: None,
                shrink_text: Some(last_hit),
                hit_count: unique_hits.len(),
            }
        })
        .collect();

    let mut om_non_test = 0usize;
    let mut om_test = 0usize;
    if let Some(sm) = symbol_mode {
        items.sort_by_key(|a| a.bucket.unwrap_or(SymbolBucket::Usages).rank());
        let (kept, ont, ot) = cap_bucketed_items(items, sm.max_results, CountUnit::Blocks);
        items = kept;
        om_non_test = ont;
        om_test = ot;
    }

    let lead_note = if symbol_mode.is_some()
        && def_match_count == 0
        && raw_match_count > 0
        && (raw_match_count >= SYMBOL_SCAN_CAP || scan_truncated)
    {
        Some(SYMBOL_CAP_NO_DEFS_NOTE.to_string())
    } else {
        None
    };
    let enclosing_cap_note = capped_enclosing_files.then(|| {
        format!(
            "enclosing expanded for {inspected_count} of {} matched files",
            unique_files.len()
        )
    });

    create_budgeted_renderer(
        header,
        items,
        symbol_mode.is_some(),
        CountUnit::Blocks,
        om_non_test,
        om_test,
        scan_truncated,
        budget_exceeded || enclosing_timed_out,
        lead_note,
        enclosing_cap_note,
    )
}

// --- Related files discovery (type: "related") ---

fn is_inside_dir(root: &Path, cand: &Path) -> bool {
    let rel = relative_path(root, cand);
    let s = to_posix_path(&rel);
    s != ".." && !s.starts_with("../") && !rel.is_absolute()
}

/// Single-pass comment stripper preserving strings, template literals, and regex literals.
#[must_use]
pub(crate) fn strip_comments_preserving_strings(
    content: &str,
    allow_regex_literals: bool,
) -> String {
    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut in_template_text = false;
    let mut template_expr_braces: Vec<usize> = Vec::new();
    let mut can_start_regex = true;

    let mut i = 0usize;
    while i < len {
        let Some(&ch) = chars.get(i) else {
            break;
        };

        if in_template_text {
            if ch == '\\'
                && let Some(&next) = chars.get(i + 1)
            {
                out.push(ch);
                out.push(next);
                i += 2;
                continue;
            }
            if ch == '`' {
                out.push(ch);
                in_template_text = false;
                can_start_regex = false;
                i += 1;
                continue;
            }
            if ch == '$' && chars.get(i + 1).copied() == Some('{') {
                out.push_str("${");
                in_template_text = false;
                template_expr_braces.push(0);
                can_start_regex = true;
                i += 2;
                continue;
            }
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '`' {
            out.push(ch);
            in_template_text = true;
            i += 1;
            continue;
        }

        if let Some(top) = template_expr_braces.last_mut() {
            if ch == '{' {
                *top += 1;
                out.push(ch);
                can_start_regex = true;
                i += 1;
                continue;
            }
            if ch == '}' {
                let top_val = *top;
                out.push(ch);
                i += 1;
                if top_val == 0 {
                    template_expr_braces.pop();
                    in_template_text = true;
                } else {
                    if let Some(slot) = template_expr_braces.last_mut() {
                        *slot = top_val - 1;
                    }
                    can_start_regex = false;
                }
                continue;
            }
        }

        if ch == '\'' || ch == '"' {
            let quote = ch;
            out.push(ch);
            i += 1;
            while let Some(&c) = chars.get(i) {
                if c == '\\'
                    && let Some(&next) = chars.get(i + 1)
                {
                    out.push(c);
                    out.push(next);
                    i += 2;
                    continue;
                }
                out.push(c);
                i += 1;
                if c == quote || c == '\n' {
                    break;
                }
            }
            can_start_regex = false;
            continue;
        }

        if ch == '/' && chars.get(i + 1).copied() == Some('/') {
            i += 2;
            while i < len && chars.get(i).copied() != Some('\n') {
                i += 1;
            }
            continue;
        }

        if ch == '/' && chars.get(i + 1).copied() == Some('*') {
            i += 2;
            let mut had_newline = false;
            while i < len {
                if chars.get(i).copied() == Some('*') && chars.get(i + 1).copied() == Some('/') {
                    i += 2;
                    break;
                }
                if chars.get(i).copied() == Some('\n') {
                    out.push('\n');
                    had_newline = true;
                }
                i += 1;
            }
            if !had_newline {
                out.push(' ');
            }
            continue;
        }

        if allow_regex_literals && ch == '/' && can_start_regex {
            let mut j = i + 1;
            let mut in_class = false;
            let mut closed = false;
            while let Some(&c) = chars.get(j) {
                if c == '\n' || c == '\r' {
                    break;
                }
                if c == '\\'
                    && let Some(&next) = chars.get(j + 1)
                {
                    if next == '\n' || next == '\r' {
                        break;
                    }
                    j += 2;
                    continue;
                }
                if c == '[' {
                    in_class = true;
                    j += 1;
                    continue;
                }
                if c == ']' && in_class {
                    in_class = false;
                    j += 1;
                    continue;
                }
                if c == '/' && !in_class {
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                for &rc in chars.get(i..j).unwrap_or(&[]) {
                    out.push(rc);
                }
                i = j;
                can_start_regex = false;
                continue;
            }
        }

        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let mut j = i + 1;
            while let Some(&c) = chars.get(j) {
                if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                    j += 1;
                } else {
                    break;
                }
            }
            let word: String = chars.get(i..j).unwrap_or(&[]).iter().collect();
            out.push_str(&word);
            can_start_regex = REGEX_PREV_KEYWORDS.contains(&word.as_str());
            i = j;
            continue;
        }

        if ch.is_ascii_digit() {
            let mut j = i + 1;
            while let Some(&c) = chars.get(j) {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                    j += 1;
                } else {
                    break;
                }
            }
            for &dc in chars.get(i..j).unwrap_or(&[]) {
                out.push(dc);
            }
            can_start_regex = false;
            i = j;
            continue;
        }

        out.push(ch);
        if !is_js_whitespace(ch) {
            if ch == '>' {
                can_start_regex = i > 0 && chars.get(i - 1).copied() == Some('=');
            } else {
                can_start_regex = !matches!(ch, ')' | ']' | '<');
            }
        }
        i += 1;
    }

    out
}

fn esm_alternatives(ext: &str) -> &'static [&'static str] {
    match ext {
        ".js" => &[".ts", ".tsx", ".mts", ".cts"],
        ".jsx" => &[".tsx", ".ts"],
        ".mjs" => &[".mts", ".ts"],
        ".cjs" => &[".cts", ".ts"],
        _ => &[],
    }
}

fn extension_candidates(base: &Path) -> Vec<PathBuf> {
    let base = base.to_path_buf();
    let mut cands = vec![base.clone()];
    let ext = base
        .extension()
        .and_then(|e| e.to_str())
        .map_or_else(String::new, |e| format!(".{}", e.to_ascii_lowercase()));
    let base_str = base.to_string_lossy();
    let alts = esm_alternatives(&ext);
    if !alts.is_empty() && base_str.len() >= ext.len() {
        let stem = &base_str[..base_str.len() - ext.len()];
        for alt in alts {
            cands.push(PathBuf::from(format!("{stem}{alt}")));
        }
    }
    if !EXT_CANDS.contains(&ext.as_str()) {
        for s in EXT_CANDS {
            cands.push(PathBuf::from(format!("{base_str}{s}")));
        }
    }
    for idx in IDX_CANDS {
        cands.push(base.join(idx));
    }
    cands
}

#[derive(Clone)]
struct ImportWorkspace {
    cwd: PathBuf,
    canon_cwd: PathBuf,
}

impl ImportWorkspace {
    fn new(cwd: &Path) -> Self {
        let cwd = cwd.to_path_buf();
        let canon_cwd = std::fs::canonicalize(&cwd).unwrap_or_else(|_| cwd.clone());
        Self { cwd, canon_cwd }
    }

    fn contained_existing(&self, cand: &Path) -> Option<PathBuf> {
        if !is_inside_dir(&self.cwd, cand) {
            return None;
        }
        let real = std::fs::canonicalize(cand).ok()?;
        if !is_inside_dir(&self.canon_cwd, &real) {
            return None;
        }
        Some(cand.to_path_buf())
    }

    fn contained_dir(&self, dir: &Path) -> Option<PathBuf> {
        if !is_inside_dir(&self.cwd, dir) {
            return None;
        }
        let real = std::fs::canonicalize(dir).ok()?;
        if !is_inside_dir(&self.canon_cwd, &real) {
            return None;
        }
        std::fs::metadata(&real)
            .ok()?
            .is_dir()
            .then(|| dir.to_path_buf())
    }

    fn contained_regular_file(&self, cand: &Path) -> Option<PathBuf> {
        self.contained_existing(cand)?;
        std::fs::metadata(cand)
            .ok()?
            .is_file()
            .then(|| cand.to_path_buf())
    }
}

fn first_existing_inside(cands: Vec<PathBuf>, ws: &ImportWorkspace) -> Option<PathBuf> {
    cands.into_iter().find(|c| {
        ws.contained_existing(c).is_some() && std::fs::metadata(c).is_ok_and(|m| m.is_file())
    })
}

fn resolve_existing_candidate(base: &Path, ws: &ImportWorkspace) -> Option<PathBuf> {
    if !is_inside_dir(&ws.cwd, base) {
        return None;
    }
    first_existing_inside(extension_candidates(base), ws)
}

fn resolve_local_import_sync(spec: &str, from_dir: &Path, ws: &ImportWorkspace) -> Option<PathBuf> {
    let trimmed = js_trim(spec);
    let cleaned = QUERY_HASH_RE.as_ref().map_or_else(
        || trimmed.to_string(),
        |re| re.replace(trimmed, "").into_owned(),
    );
    if cleaned.is_empty() {
        return None;
    }
    resolve_existing_candidate(&resolve_path(&cleaned, Some(from_dir)), ws)
}

/// Finds `name` in `start_dir` or its ancestors, stopping at the workspace root.
fn find_ancestor_manifest(start_dir: &Path, ws: &ImportWorkspace, name: &str) -> Option<PathBuf> {
    let mut cur = Some(start_dir);
    while let Some(dir) = cur {
        let cand = dir.join(name);
        if ws.contained_existing(&cand).is_some() && cand.is_file() {
            return Some(cand);
        }
        if dir == ws.cwd || dir == ws.canon_cwd {
            break;
        }
        cur = dir.parent().filter(|p| is_inside_dir(&ws.cwd, p));
    }
    None
}

fn strip_jsonc_trailing_commas(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string: Option<char> = None;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if let Some(quote) = in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == quote {
                in_string = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            in_string = Some(ch);
            out.push(ch);
            continue;
        }
        if ch == ',' {
            let mut lookahead = chars.clone();
            loop {
                match lookahead.next() {
                    Some(c) if c.is_whitespace() => {}
                    Some('}' | ']') => break,
                    _ => {
                        out.push(',');
                        break;
                    }
                }
            }
            continue;
        }
        out.push(ch);
    }
    out
}

fn parse_jsonc_value(raw: &str) -> Option<Value> {
    let cleaned = strip_comments_preserving_strings(raw, false);
    let cleaned = strip_jsonc_trailing_commas(&cleaned);
    serde_json::from_str(&cleaned).ok()
}

struct TsAliasConfig {
    cfg_dir: PathBuf,
    base_url: Option<PathBuf>,
    paths: Vec<(String, Vec<String>)>,
}

fn load_ts_alias_config(from_dir: &Path, ws: &ImportWorkspace) -> Option<TsAliasConfig> {
    let cfg_path = find_ancestor_manifest(from_dir, ws, "tsconfig.json")
        .or_else(|| find_ancestor_manifest(from_dir, ws, "jsconfig.json"))?;
    ws.contained_existing(&cfg_path)?;
    let cfg_dir = cfg_path.parent()?.to_path_buf();
    let bytes = read_regular_file_nofollow_bounded(&cfg_path, MAX_AUX_CONFIG_BYTES, false).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let value = parse_jsonc_value(&raw)?;
    let compiler = value.get("compilerOptions");
    let base_url = compiler
        .and_then(|c| c.get("baseUrl"))
        .and_then(Value::as_str)
        .map(|b| cfg_dir.join(b));
    let mut paths: Vec<(String, Vec<String>)> = Vec::new();
    if let Some(obj) = compiler
        .and_then(|c| c.get("paths"))
        .and_then(Value::as_object)
    {
        for (alias, subs_val) in obj {
            let subs: Vec<String> = subs_val
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect();
            if !subs.is_empty() {
                paths.push((alias.clone(), subs));
            }
        }
    }
    Some(TsAliasConfig {
        cfg_dir,
        base_url,
        paths,
    })
}

/// Resolves a bare (non-relative) TS/JS specifier through a preloaded
/// `tsconfig.json`/`jsconfig.json` `compilerOptions.baseUrl` and `compilerOptions.paths`.
fn resolve_ts_alias_specifier(
    spec: &str,
    config: Option<&TsAliasConfig>,
    ws: &ImportWorkspace,
) -> Option<PathBuf> {
    if spec.starts_with('.') || spec.starts_with('/') {
        return None;
    }
    let config = config?;
    let root = config
        .base_url
        .clone()
        .unwrap_or_else(|| config.cfg_dir.clone());
    for (alias, subs) in &config.paths {
        if alias.contains('*') || alias != spec {
            continue;
        }
        for sub in subs {
            let mapped = sub.replace('*', "");
            if let Some(hit) = resolve_existing_candidate(&root.join(mapped), ws) {
                return Some(hit);
            }
        }
    }
    for (alias, subs) in &config.paths {
        let Some(star) = alias.find('*') else {
            continue;
        };
        let (pre, post_raw) = alias.split_at(star);
        let post = post_raw.get(1..).unwrap_or("");
        if !spec.starts_with(pre)
            || !spec.ends_with(post)
            || spec.len() < pre.len().saturating_add(post.len())
        {
            continue;
        }
        let middle = spec.get(pre.len()..spec.len() - post.len()).unwrap_or("");
        for sub in subs {
            let mapped = sub.replace('*', middle);
            if let Some(hit) = resolve_existing_candidate(&root.join(mapped), ws) {
                return Some(hit);
            }
        }
    }
    if let Some(base) = config.base_url.as_ref()
        && let Some(hit) = resolve_existing_candidate(&base.join(spec), ws)
    {
        return Some(hit);
    }
    None
}

/// Finds the nearest `go.mod` module root and module path.
fn find_go_module(start_dir: &Path, ws: &ImportWorkspace) -> Option<(PathBuf, String)> {
    let go_mod = find_ancestor_manifest(start_dir, ws, "go.mod")?;
    ws.contained_existing(&go_mod)?;
    let bytes = read_regular_file_nofollow_bounded(&go_mod, MAX_AUX_CONFIG_BYTES, false).ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let module = raw.lines().find_map(|line| {
        line.trim()
            .strip_prefix("module ")
            .map(|rest| rest.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
    })?;
    Some((go_mod.parent()?.to_path_buf(), module))
}

fn go_files_in_dir(dir: &Path, deadline: StdInstant, complete: &mut bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in entries {
        if StdInstant::now() >= deadline {
            *complete = false;
            break;
        }
        let Ok(entry) = entry else {
            continue;
        };
        if entry.file_type().is_ok_and(|t| t.is_file()) {
            let path = entry.path();
            if path
                .extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("go"))
            {
                files.push(path);
            }
        }
    }
    files.sort_by_key(|p| to_posix_path(p));
    files
}

fn go_package_name(path: &Path, ws: &ImportWorkspace) -> Option<String> {
    ws.contained_existing(path)?;
    let bytes =
        crate::utils::fs_utils::read_regular_file_nofollow_prefix(path, MAX_GO_PACKAGE_PROBE_BYTES)
            .ok()?;
    let raw = String::from_utf8_lossy(&bytes);
    let caps = GO_PACKAGE_RE.as_ref()?.captures(&raw)?;
    Some(caps.get(1)?.as_str().to_string())
}

/// Resolves a Go import path against preloaded `go.mod` module metadata.
fn resolve_go_import(
    import_path: &str,
    module_info: Option<&(PathBuf, String)>,
    ws: &ImportWorkspace,
    deadline: StdInstant,
    complete: &mut bool,
) -> Vec<PathBuf> {
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    let Some((root, module)) = module_info else {
        return Vec::new();
    };
    let rel = if import_path == module {
        ""
    } else {
        let prefix = format!("{module}/");
        match import_path.strip_prefix(&prefix) {
            Some(rest) => rest,
            None => return Vec::new(),
        }
    };
    let dir = if rel.is_empty() {
        root.clone()
    } else {
        root.join(rel)
    };
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    let Some(dir) = ws.contained_dir(&dir) else {
        return Vec::new();
    };
    if StdInstant::now() >= deadline {
        *complete = false;
        return Vec::new();
    }
    go_files_in_dir(&dir, deadline, complete)
}

fn extract_go_import_paths(content: &str) -> Vec<String> {
    let mut paths = IndexMap::<String, ()>::new();
    if let Some(re) = GO_SINGLE_IMPORT_RE.as_ref() {
        for caps in re.captures_iter(content) {
            if let Some(m) = caps.get(1) {
                paths.insert(m.as_str().to_string(), ());
            }
        }
    }
    if let (Some(block_re), Some(path_re)) =
        (GO_IMPORT_BLOCK_RE.as_ref(), GO_QUOTED_PATH_RE.as_ref())
    {
        for block in block_re.captures_iter(content) {
            let Some(body) = block.get(1) else {
                continue;
            };
            for caps in path_re.captures_iter(body.as_str()) {
                if let Some(m) = caps.get(1) {
                    paths.insert(m.as_str().to_string(), ());
                }
            }
        }
    }
    paths.into_keys().collect()
}

/// Resolves a dotted Python module against the workspace root and common source layouts.
fn resolve_python_module(spec: &str, ws: &ImportWorkspace) -> Option<PathBuf> {
    let cleaned = js_trim(spec);
    if cleaned.is_empty() || cleaned.starts_with('.') {
        return None;
    }
    let rel = cleaned.replace('.', "/");
    for root in [
        ws.cwd.clone(),
        ws.cwd.join("src"),
        ws.cwd.join("lib"),
        ws.cwd.join("app"),
        ws.cwd.join("pkg"),
    ] {
        let base = root.join(&rel);
        for cand in [base.with_extension("py"), base.join("__init__.py")] {
            if ws.contained_regular_file(&cand).is_some() {
                return Some(cand);
            }
        }
    }
    None
}

fn extract_python_absolute_modules(content: &str) -> Vec<String> {
    let mut mods = IndexMap::<String, ()>::new();
    if let Some(re) = PY_FROM_ABS_RE.as_ref() {
        for caps in re.captures_iter(content) {
            if let Some(m) = caps.get(1) {
                mods.insert(m.as_str().to_string(), ());
            }
        }
    }
    if let Some(re) = PY_IMPORT_ABS_RE.as_ref() {
        for caps in re.captures_iter(content) {
            let Some(list) = caps.get(1) else {
                continue;
            };
            for part in list.as_str().split(',') {
                let first = PY_AS_RE
                    .as_ref()
                    .and_then(|as_re| as_re.split(js_trim(part)).next())
                    .unwrap_or("");
                let id = js_trim(first);
                if id.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') {
                    mods.insert(id.to_string(), ());
                }
            }
        }
    }
    mods.into_keys().collect()
}

fn rust_module_dir(target_abs: &Path) -> PathBuf {
    let parent = target_abs.parent().unwrap_or_else(|| Path::new("."));
    let stem = target_abs
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    if matches!(stem, "lib" | "main" | "mod") {
        parent.to_path_buf()
    } else {
        parent.join(stem)
    }
}

fn rust_crate_src_root(target_abs: &Path, ws: &ImportWorkspace) -> Option<PathBuf> {
    let mut cur = target_abs.parent();
    while let Some(dir) = cur {
        if !is_inside_dir(&ws.cwd, dir) && !is_inside_dir(&ws.canon_cwd, dir) {
            break;
        }
        if dir.join("Cargo.toml").is_file() {
            ws.contained_dir(dir)?;
            let src = dir.join("src");
            if src.is_dir() {
                return ws.contained_dir(&src);
            }
            return ws.contained_dir(dir);
        }
        cur = dir.parent();
    }
    None
}

fn resolve_rust_mod_decl(target_abs: &Path, name: &str, ws: &ImportWorkspace) -> Option<PathBuf> {
    let dir = rust_module_dir(target_abs);
    [
        dir.join(format!("{name}.rs")),
        dir.join(name).join("mod.rs"),
    ]
    .into_iter()
    .find(|c| ws.contained_existing(c).is_some() && c.is_file())
}

fn split_top_level_rust_use_items(inner: &str) -> Vec<String> {
    let mut items = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in inner.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let item = js_trim(inner.get(start..idx).unwrap_or(""));
                if !item.is_empty() {
                    items.push(item.to_string());
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = js_trim(inner.get(start..).unwrap_or(""));
    if !tail.is_empty() {
        items.push(tail.to_string());
    }
    items
}

fn expand_rust_use_branches(stmt: &str) -> Vec<String> {
    fn expand_use(prefix: &str, stmt: &str, out: &mut Vec<String>, depth: usize) {
        let trimmed = js_trim(stmt);
        if trimmed.is_empty() {
            return;
        }
        if depth > 8 {
            out.push(if prefix.is_empty() {
                trimmed.to_string()
            } else {
                format!("{prefix}::{trimmed}")
            });
            return;
        }
        if let Some(open) = trimmed.find('{') {
            let head = js_trim(trimmed.get(..open).unwrap_or(""));
            let head = head.strip_suffix("::").unwrap_or(head);
            let combined_prefix = match (prefix.is_empty(), head.is_empty()) {
                (true, true) => String::new(),
                (true, false) => head.to_string(),
                (false, true) => prefix.to_string(),
                (false, false) => format!("{prefix}::{head}"),
            };
            let close = trimmed.rfind('}').unwrap_or(trimmed.len());
            let inner = trimmed.get(open + 1..close).unwrap_or("");
            for item in split_top_level_rust_use_items(inner) {
                expand_use(&combined_prefix, &item, out, depth + 1);
            }
            return;
        }
        let base = js_trim(trimmed.split(" as ").next().unwrap_or(trimmed));
        if base.is_empty() {
            return;
        }
        if base == "self" {
            if !prefix.is_empty() {
                out.push(prefix.to_string());
            }
            return;
        }
        if prefix.is_empty() {
            out.push(base.to_string());
        } else if let Some(rest) = base.strip_prefix("self::") {
            out.push(format!("{prefix}::{rest}"));
        } else {
            out.push(format!("{prefix}::{base}"));
        }
    }
    let mut out = Vec::new();
    expand_use("", stmt, &mut out, 0);
    if out.is_empty() {
        out.push(stmt.to_string());
    }
    out
}

fn resolve_rust_use_stmt(target_abs: &Path, stmt: &str, ws: &ImportWorkspace) -> Vec<PathBuf> {
    let head = stmt.split('{').next().unwrap_or(stmt);
    let head = head.split(" as ").next().unwrap_or(head);
    let segs: Vec<&str> = head
        .split("::")
        .map(js_trim)
        .filter(|s| !s.is_empty())
        .collect();
    let Some(first) = segs.first().copied() else {
        return Vec::new();
    };
    let (mut base, rest) = match first {
        "crate" => match rust_crate_src_root(target_abs, ws) {
            Some(root) => (root, segs.get(1..).unwrap_or(&[])),
            None => return Vec::new(),
        },
        "self" => (rust_module_dir(target_abs), segs.get(1..).unwrap_or(&[])),
        "super" => match rust_module_dir(target_abs).parent() {
            Some(parent) => (parent.to_path_buf(), segs.get(1..).unwrap_or(&[])),
            None => return Vec::new(),
        },
        _ => match rust_crate_src_root(target_abs, ws) {
            Some(root) => (root, segs.as_slice()),
            None => return Vec::new(),
        },
    };
    let mut found = Vec::new();
    for seg in rest {
        if !is_inside_dir(&ws.cwd, &base) && !is_inside_dir(&ws.canon_cwd, &base) {
            break;
        }
        let hit = [
            base.join(format!("{seg}.rs")),
            base.join(seg).join("mod.rs"),
        ]
        .into_iter()
        .find(|c| ws.contained_existing(c).is_some() && c.is_file());
        if let Some(file) = hit {
            found.push(file);
        }
        base = base.join(seg);
    }
    found
}

fn extract_relative_specifiers(content: &str, ext: &str) -> Vec<String> {
    let mut specs = IndexMap::<String, ()>::new();
    if ext == ".py" || ext == ".pyi" {
        if let Some(re) = PY_FROM_REL_RE.as_ref() {
            for caps in re.captures_iter(content) {
                let dots = caps.get(1).map_or("", |m| m.as_str());
                let module = caps.get(2).map_or("", |m| m.as_str());
                let imports = caps.get(3).map_or("", |m| m.as_str());
                let pfx = if dots.len() == 1 {
                    ".".to_string()
                } else {
                    vec![".."; dots.len() - 1].join("/")
                };
                if module.is_empty() {
                    let cleaned = imports.replace(['(', ')'], "");
                    for part in cleaned.split(',') {
                        let first = PY_AS_RE
                            .as_ref()
                            .and_then(|as_re| as_re.split(js_trim(part)).next())
                            .unwrap_or("");
                        let id = js_trim(first);
                        if !id.is_empty() && PY_IDENT_RE.as_ref().is_some_and(|ir| ir.is_match(id))
                        {
                            specs.insert(format!("{pfx}/{id}"), ());
                        }
                    }
                } else {
                    specs.insert(format!("{pfx}/{}", module.replace('.', "/")), ());
                }
            }
        }
        return specs.into_keys().collect();
    }

    let clean = strip_comments_preserving_strings(content, JS_TS_EXTS.contains(&ext));
    for re in [
        &*ANY_FROM_SPEC_RE,
        &*ANY_IMPORT_SIDE_RE,
        &*ANY_CALL_SPEC_RE,
        &*REL_AT_IMPORT_RE,
    ]
    .into_iter()
    .flatten()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                specs.insert(m.as_str().to_string(), ());
            }
        }
    }
    if C_EXTS.contains(&ext)
        && let Some(re) = C_INCLUDE_RE.as_ref()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                let s = m.as_str();
                if s.starts_with('.') {
                    specs.insert(s.to_string(), ());
                } else {
                    specs.insert(format!("./{s}"), ());
                }
            }
        }
    }
    specs.into_keys().collect()
}

fn extract_any_module_specifiers(content: &str) -> Vec<String> {
    let clean = strip_comments_preserving_strings(content, true);
    let mut specs = IndexMap::<String, ()>::new();
    for re in [&*ANY_FROM_SPEC_RE, &*ANY_IMPORT_SIDE_RE, &*ANY_CALL_SPEC_RE]
        .into_iter()
        .flatten()
    {
        for caps in re.captures_iter(&clean) {
            if let Some(m) = caps.get(1) {
                specs.insert(m.as_str().to_string(), ());
            }
        }
    }
    specs.into_keys().collect()
}

fn find_local_imports_sync(
    target_abs: &Path,
    cwd: &Path,
    deadline: StdInstant,
) -> (Vec<String>, bool) {
    let ws = ImportWorkspace::new(cwd);
    let mut complete = true;
    if StdInstant::now() >= deadline {
        return (Vec::new(), false);
    }
    let Some(canon_target) = std::fs::canonicalize(target_abs)
        .ok()
        .filter(|p| is_inside_dir(&ws.canon_cwd, p))
    else {
        return (Vec::new(), complete);
    };
    let Ok(buf) = read_regular_file_nofollow_bounded(&canon_target, MAX_FILE_BYTES, false) else {
        return (Vec::new(), complete);
    };
    if is_likely_binary(&buf) {
        return (Vec::new(), complete);
    }
    let content = String::from_utf8_lossy(&buf);
    let ext = target_abs
        .extension()
        .and_then(|e| e.to_str())
        .map_or_else(String::new, |e| format!(".{}", e.to_ascii_lowercase()));
    let is_js_ts = JS_TS_EXTS.contains(&ext.as_str());
    let specs = if is_js_ts {
        extract_any_module_specifiers(&content)
    } else {
        extract_relative_specifiers(&content, &ext)
    };
    let from_dir = target_abs.parent().unwrap_or(&ws.cwd);
    let mut resolved = HashSet::new();
    for s in &specs {
        if StdInstant::now() >= deadline {
            complete = false;
            break;
        }
        if is_js_ts && !s.starts_with('.') {
            continue;
        }
        if let Some(p) = resolve_local_import_sync(s, from_dir, &ws)
            && p != target_abs
        {
            resolved.insert(to_posix_path(&relative_path(&ws.cwd, &p)));
        }
    }

    let mut extra: Vec<PathBuf> = Vec::new();
    match ext.as_str() {
        ".ts" | ".tsx" | ".mts" | ".cts" | ".js" | ".jsx" | ".mjs" | ".cjs" => {
            let ts_config = if StdInstant::now() < deadline {
                load_ts_alias_config(from_dir, &ws)
            } else {
                complete = false;
                None
            };
            for s in &specs {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                if s.starts_with('.') || s.starts_with('/') {
                    continue;
                }
                if let Some(p) = resolve_ts_alias_specifier(s, ts_config.as_ref(), &ws) {
                    extra.push(p);
                }
            }
        }
        ".go" => {
            let go_module = if StdInstant::now() < deadline {
                find_go_module(from_dir, &ws)
            } else {
                complete = false;
                None
            };
            for import_path in extract_go_import_paths(&content) {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                extra.extend(resolve_go_import(
                    &import_path,
                    go_module.as_ref(),
                    &ws,
                    deadline,
                    &mut complete,
                ));
            }
            if let Some(dir) = target_abs.parent() {
                if StdInstant::now() >= deadline {
                    complete = false;
                } else if ws.contained_dir(dir).is_some()
                    && let Some(pkg) = go_package_name(target_abs, &ws)
                {
                    let files = go_files_in_dir(dir, deadline, &mut complete);
                    for f in files {
                        if StdInstant::now() >= deadline {
                            complete = false;
                            break;
                        }
                        if f != target_abs
                            && go_package_name(&f, &ws).as_deref() == Some(pkg.as_str())
                        {
                            extra.push(f);
                        }
                    }
                }
            }
        }
        ".py" | ".pyi" => {
            for module in extract_python_absolute_modules(&content) {
                if StdInstant::now() >= deadline {
                    complete = false;
                    break;
                }
                if let Some(p) = resolve_python_module(&module, &ws) {
                    extra.push(p);
                }
            }
        }
        ".rs" => {
            if let Some(re) = RUST_MOD_DECL_RE.as_ref() {
                for caps in re.captures_iter(&content) {
                    if StdInstant::now() >= deadline {
                        complete = false;
                        break;
                    }
                    if let Some(name) = caps.get(1)
                        && let Some(p) = resolve_rust_mod_decl(target_abs, name.as_str(), &ws)
                    {
                        extra.push(p);
                    }
                }
            }
            if let Some(re) = RUST_USE_STMT_RE.as_ref() {
                for caps in re.captures_iter(&content) {
                    if StdInstant::now() >= deadline {
                        complete = false;
                        break;
                    }
                    if let Some(stmt) = caps.get(1) {
                        for branch in expand_rust_use_branches(stmt.as_str()) {
                            if StdInstant::now() >= deadline {
                                complete = false;
                                break;
                            }
                            extra.extend(resolve_rust_use_stmt(target_abs, &branch, &ws));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    for p in extra {
        if p != target_abs {
            resolved.insert(to_posix_path(&relative_path(&ws.cwd, &p)));
        }
    }

    let mut list: Vec<String> = resolved.into_iter().collect();
    list.sort_by(|a, b| cmp_utf16(a, b));
    (list, complete)
}

async fn find_reverse_importers(
    target_abs: &Path,
    rel_target: &str,
    cwd: &Path,
    base_cwd: &Path,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> Vec<String> {
    let ext = posix_extname(rel_target);
    let stem = posix_basename(rel_target, &ext);
    let parent_dir = posix_dirname(rel_target);
    let parent = posix_basename(parent_dir, "");
    let needle = if (stem == "index" || stem == "__init__") && !parent.is_empty() && parent != "." {
        parent
    } else {
        stem
    };
    if needle.is_empty() {
        return Vec::new();
    }

    let query = SearchQuery {
        query_type: SearchQueryType::Text,
        pattern: needle.to_string(),
        path: None,
        cwd: None,
        glob: None,
        file_type: None,
        multiline: None,
        enclosing: None,
        output_mode: OutputMode::Content,
        sort_by: None,
        case_sensitive: None,
        context_lines: Some(serde_json::Value::from(0)),
        max_results: Some(serde_json::Value::from(200)),
    };
    let files = match run_content_search_in_process(&query, search_root, base_cwd, budget).await {
        Ok(res) => res.files,
        Err(_) => return Vec::new(),
    };
    let seg_pat = format!(
        r"(?:^|[./:'\x22\\\s(]){}(?:$|[./:'\x22\\\s;,)])",
        regex::escape(needle)
    );
    let Ok(seg_re) = Regex::new(&seg_pat) else {
        return Vec::new();
    };
    let target_owned = target_abs.to_path_buf();
    let rel_owned = rel_target.to_string();
    let cwd_owned = cwd.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let ws = ImportWorkspace::new(&cwd_owned);
        let mut importers = HashSet::new();
        for fm in files {
            if fm.file == rel_owned {
                continue;
            }
            let file_abs = resolve_path(&fm.file, Some(&cwd_owned));
            let from_dir = file_abs.parent().unwrap_or(&cwd_owned);
            for line in &fm.lines {
                if !line.is_match {
                    continue;
                }
                let t = js_trim(&line.text);
                if t.is_empty()
                    || is_comment_line(t, Some(&fm.file))
                    || !IMPORT_LINE_RE.as_ref().is_some_and(|re| re.is_match(t))
                {
                    continue;
                }
                let rel_specs: Vec<&str> = QUOTED_REL_RE
                    .as_ref()
                    .map(|re| {
                        re.captures_iter(t)
                            .filter_map(|c| c.get(1).map(|m| m.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                if !rel_specs.is_empty() {
                    if rel_specs.iter().any(|sp| {
                        resolve_local_import_sync(sp, from_dir, &ws)
                            .is_some_and(|p| p == target_owned)
                    }) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                if PY_FROM_LINE_RE.as_ref().is_some_and(|re| re.is_match(t)) {
                    let py_specs = extract_relative_specifiers(t, ".py");
                    if py_specs.iter().any(|sp| {
                        resolve_local_import_sync(sp, from_dir, &ws)
                            .is_some_and(|p| p == target_owned)
                    }) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                let quoted: Vec<&str> = QUOTED_ANY_RE
                    .as_ref()
                    .map(|re| {
                        re.captures_iter(t)
                            .filter_map(|c| c.get(1).map(|m| m.as_str()))
                            .collect()
                    })
                    .unwrap_or_default();
                if !quoted.is_empty() {
                    if quoted.iter().any(|q| seg_re.is_match(q)) {
                        importers.insert(fm.file.clone());
                        break;
                    }
                    continue;
                }
                if seg_re.is_match(t) {
                    importers.insert(fm.file.clone());
                    break;
                }
            }
        }
        let mut list: Vec<String> = importers.into_iter().collect();
        list.sort_by(|a, b| cmp_utf16(a, b));
        list
    })
    .await
    .unwrap_or_default()
}

fn find_matching_tests_sync(rel_target: &str, cwd: &Path) -> Vec<String> {
    let dir_raw = posix_dirname(rel_target);
    let dir = if dir_raw == "." { "" } else { dir_raw };
    let ext = posix_extname(rel_target);
    let stem = posix_basename(rel_target, &ext);
    if stem.is_empty() {
        return Vec::new();
    }
    let esc = regex::escape(stem);
    let common_alts =
        format!(r"{esc}\.(?:test|spec)\.[^.]+|test_{esc}\.py|{esc}_test\.py|{esc}_test\.go");
    let Ok(std_re) = RegexBuilder::new(&format!(r"^(?:{common_alts})$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let Ok(test_dir_re) = RegexBuilder::new(&format!(r"^(?:{common_alts}|{esc}[^/]*\.rs)$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let Ok(dunder_re) = RegexBuilder::new(&format!(r"^{esc}(?:\.(?:test|spec))?\.[^.]+$"))
        .case_insensitive(true)
        .build()
    else {
        return Vec::new();
    };
    let is_test_dir = |d: &str| -> bool {
        d.split('/')
            .any(|seg| matches!(seg, "test" | "tests" | "__tests__" | "spec" | "specs"))
    };
    let stripped = STRIP_SRC_PREFIX_RE
        .as_ref()
        .map_or_else(|| dir.to_string(), |re| re.replace(dir, "").into_owned());

    let mut dirs: IndexMap<String, bool> = IndexMap::new(); // true = dunder_re
    let mut add = |d: String, is_dunder: bool| {
        let c = d.trim_matches('/').to_string();
        dirs.entry(c).or_insert(is_dunder);
    };
    add(dir.to_string(), false);
    add(
        if dir.is_empty() {
            "__tests__".to_string()
        } else {
            format!("{dir}/__tests__")
        },
        true,
    );
    for root in ["test", "tests", "__tests__", "spec", "specs"] {
        let is_dunder = root == "__tests__";
        add(root.to_string(), is_dunder);
        if !stripped.is_empty() && stripped != dir {
            add(format!("{root}/{stripped}"), is_dunder);
        }
        if !dir.is_empty() {
            add(format!("{root}/{dir}"), is_dunder);
        }
    }
    let ws = ImportWorkspace::new(cwd);
    if let Some(crate_root) = find_ancestor_manifest(&ws.cwd.join(dir), &ws, "Cargo.toml")
        .and_then(|p| p.parent().map(Path::to_path_buf))
    {
        let rel = to_posix_path(&relative_path(cwd, &crate_root));
        let tests_dir = if rel.is_empty() {
            "tests".to_string()
        } else {
            format!("{rel}/tests")
        };
        add(tests_dir, false);
    }

    let mut found: HashSet<String> = HashSet::new();
    let mut scan = |rel_dir: &str, re: &Regex| -> Vec<String> {
        let abs_dir = if rel_dir.is_empty() {
            cwd.to_path_buf()
        } else {
            resolve_path(rel_dir, Some(cwd))
        };
        if ws.contained_dir(&abs_dir).is_none() {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(abs_dir) else {
            return Vec::new();
        };
        let mut subs = Vec::new();
        for ent in entries.flatten() {
            let Ok(ft) = ent.file_type() else {
                continue;
            };
            let name = ent.file_name().to_string_lossy().into_owned();
            if ft.is_file() && re.is_match(&name) {
                let rf = if rel_dir.is_empty() {
                    name
                } else {
                    format!("{rel_dir}/{name}")
                };
                if rf != rel_target {
                    found.insert(rf);
                }
            } else if ft.is_dir()
                && (rel_dir == "test" || rel_dir == "tests")
                && !name.starts_with('.')
            {
                subs.push(format!("{rel_dir}/{name}"));
            }
        }
        subs
    };

    let mut extra: Vec<String> = Vec::new();
    for (d, &is_dunder) in &dirs {
        let re = if is_dunder {
            &dunder_re
        } else if is_test_dir(d) {
            &test_dir_re
        } else {
            &std_re
        };
        for sub in scan(d, re) {
            if !dirs.contains_key(&sub) && extra.len() < 12 {
                extra.push(sub);
            }
        }
    }
    for d in extra {
        let re = if is_test_dir(&d) {
            &test_dir_re
        } else {
            &std_re
        };
        scan(&d, re);
    }

    let mut list: Vec<String> = found.into_iter().collect();
    list.sort_by(|a, b| cmp_utf16(a, b));
    list
}

fn is_ignored_cochange_path(
    rel_file: &str,
    target_ignored_dirs: &HashSet<String>,
    target_is_lockfile: bool,
) -> bool {
    let segs: Vec<&str> = rel_file.split('/').collect();
    let base = segs.last().copied().unwrap_or("").to_ascii_lowercase();
    if !target_is_lockfile && COCHANGE_LOCKFILES.contains(&base.as_str()) {
        return true;
    }
    for seg in segs.iter().take(segs.len().saturating_sub(1)) {
        let lower = seg.to_ascii_lowercase();
        if (DEFAULT_IGNORE_DIRS.contains(seg) || DEFAULT_IGNORE_DIRS.contains(lower.as_str()))
            && !target_ignored_dirs.contains(&lower)
        {
            return true;
        }
    }
    false
}

async fn find_git_cochanges(rel_target: &str, cwd: &Path, remaining_ms: u64) -> Vec<String> {
    let args: Vec<String> = crate::utils::fs_utils::HARDENED_GIT_CONFIG_ARGS
        .iter()
        .copied()
        .chain([
            "--no-pager",
            "log",
            "--no-ext-diff",
            "--no-textconv",
            "--relative",
            "--full-diff",
            "-n",
            "50",
            "--name-only",
            "--format=%x1e",
            "--",
            rel_target,
        ])
        .map(str::to_string)
        .collect();
    if remaining_ms == 0 {
        return Vec::new();
    }
    let opts = ExecOptions {
        cwd: Some(cwd.to_path_buf()),
        timeout_ms: Some(remaining_ms.min(1_500)),
        max_output_bytes: Some(512 * 1024),
        env: Some(non_interactive_git_env()),
        cancel: None,
    };
    let res = exec_binary_async("git", &args, &opts).await;
    if res.error.is_some() || res.timed_out || res.exit_code != Some(0) || res.stdout.is_empty() {
        return Vec::new();
    }
    let chunks: Vec<&str> = res.stdout.split('\x1e').skip(1).collect();
    if chunks.is_empty() {
        return Vec::new();
    }
    let target_segs: Vec<&str> = rel_target.split('/').collect();
    let target_is_lockfile = COCHANGE_LOCKFILES.contains(
        &target_segs
            .last()
            .copied()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str(),
    );
    let target_ignored_dirs: HashSet<String> = target_segs
        .iter()
        .take(target_segs.len().saturating_sub(1))
        .map(|s| s.to_ascii_lowercase())
        .filter(|s| DEFAULT_IGNORE_DIRS.contains(s.as_str()))
        .collect();

    let mut counts: HashMap<String, usize> = HashMap::new();
    for chunk in &chunks {
        let mut seen: HashSet<&str> = HashSet::new();
        for raw in chunk.split('\n') {
            let f = raw.strip_suffix('\r').unwrap_or(raw);
            if f.is_empty() || f == rel_target || seen.contains(f) {
                continue;
            }
            if is_ignored_cochange_path(f, &target_ignored_dirs, target_is_lockfile) {
                continue;
            }
            seen.insert(f);
            *counts.entry(f.to_string()).or_insert(0) += 1;
        }
    }

    let mut ranked: Vec<(String, usize)> = counts.into_iter().collect();
    ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| cmp_utf16(&a.0, &b.0)));
    let chunk_count = chunks.len();
    let mut out = Vec::new();
    for (f, cnt) in ranked {
        if out.len() >= 5 {
            break;
        }
        let abs = resolve_path(&f, Some(cwd));
        if is_inside_dir(cwd, &abs) && std::fs::metadata(&abs).is_ok_and(|m| m.is_file()) {
            out.push(format!("{f} ({cnt}/{chunk_count})"));
        }
    }
    out
}

pub(crate) async fn run_related_query(
    header: String,
    pattern: &str,
    base_cwd: &Path,
    search_root: &Path,
    budget: &QueryBudgetContext,
) -> Result<RenderedSmartSection, String> {
    let trimmed = js_trim(pattern);
    if trimmed.is_empty() {
        return Err("Related query 'pattern' must be a non-empty file path".to_string());
    }

    let mut target_abs = resolve_path(trimmed, Some(base_cwd));
    let mut cwd = base_cwd.to_path_buf();
    if !is_inside_dir(&cwd, &target_abs) {
        let rc = tokio::fs::canonicalize(base_cwd).await.ok();
        let rt = tokio::fs::canonicalize(&target_abs).await.ok();
        let (Some(rc), Some(rt)) = (rc, rt) else {
            return Err(format!(
                "Target file does not exist or is outside cwd: {trimmed}"
            ));
        };
        if !is_inside_dir(&rc, &rt) {
            return Err(format!("Target file must be inside cwd: {trimmed}"));
        }
        cwd = rc;
        target_abs = rt;
    }

    let stat = match tokio::fs::metadata(&target_abs).await {
        Ok(s) => s,
        Err(err) => {
            if err.kind() == std::io::ErrorKind::NotFound {
                let ta = target_abs.clone();
                let c = cwd.clone();
                let hint = tokio::task::spawn_blocking(move || {
                    format_did_you_mean_suffix_sync(&ta, &c, false)
                })
                .await
                .unwrap_or_default();
                return Err(format!("Target file does not exist: {trimmed}{hint}"));
            }
            return Err(format!("Cannot access target file '{trimmed}': {err}"));
        }
    };
    if !stat.is_file() {
        return Err(format!(
            "Target path is a directory, expected a file: {trimmed}"
        ));
    }

    let rel_target = to_posix_path(&relative_path(&cwd, &target_abs));
    let remaining_ms = budget.remaining_ms();
    let imports_deadline = StdInstant::now() + Duration::from_millis(remaining_ms);

    let ta1 = target_abs.clone();
    let cwd1 = cwd.clone();
    let imports_fut =
        tokio::task::spawn_blocking(move || find_local_imports_sync(&ta1, &cwd1, imports_deadline));

    let rt3 = rel_target.clone();
    let cwd3 = cwd.clone();
    let tests_fut = tokio::task::spawn_blocking(move || find_matching_tests_sync(&rt3, &cwd3));

    let (imports_res, imported_by, tests_res, co_changes) = tokio::join!(
        imports_fut,
        find_reverse_importers(
            &target_abs,
            &rel_target,
            &cwd,
            base_cwd,
            search_root,
            budget
        ),
        tests_fut,
        find_git_cochanges(&rel_target, &cwd, remaining_ms),
    );
    let (imports, imports_complete) = imports_res.unwrap_or((Vec::new(), false));
    let tests = tests_res.unwrap_or_default();

    let secs: Vec<(&'static str, Vec<String>)> = vec![
        ("Imports:", imports),
        ("Imported by:", imported_by),
        ("Tests:", tests),
        ("Git co-change:", co_changes),
    ];

    let render_fn = move |cb: usize, bb: usize| -> Option<String> {
        let bounded = cb < usize::MAX || bb < usize::MAX;
        let fmt = |cnts: &[usize]| -> String {
            let mut out = vec![header.clone()];
            for (i, (label, items)) in secs.iter().enumerate() {
                if items.is_empty() {
                    if i == 0 && !imports_complete {
                        out.push(format!("{label} (incomplete - scan budget reached)"));
                    } else {
                        out.push(format!("{label} (none)"));
                    }
                    continue;
                }
                let take_n = cnts.get(i).copied().unwrap_or(0);
                out.push((*label).to_string());
                for item in items.iter().take(take_n) {
                    out.push(format!("  {item}"));
                }
                if i == 0 && !imports_complete {
                    out.push(String::from(
                        "  ... (import scan incomplete - scan budget reached)",
                    ));
                }
                if items.len() > take_n {
                    out.push(format!("  ... (+{} more)", items.len() - take_n));
                }
            }
            out.join("\n")
        };

        let all_cnts: Vec<usize> = secs.iter().map(|(_, items)| items.len()).collect();
        let full = fmt(&all_cnts);
        if !bounded || (utf16_len(&full) <= cb && full.len() <= bb) {
            return Some(full);
        }
        let mut cnts = vec![0usize; secs.len()];
        let mut best = fmt(&cnts);
        if utf16_len(&best) > cb || best.len() > bb {
            return None;
        }
        loop {
            let mut moved = false;
            for i in 0..secs.len() {
                let len_i = secs.get(i).map_or(0, |(_, items)| items.len());
                let cur = cnts.get(i).copied().unwrap_or(0);
                if cur >= len_i {
                    continue;
                }
                if let Some(slot) = cnts.get_mut(i) {
                    *slot = cur + 1;
                }
                let cand = fmt(&cnts);
                if utf16_len(&cand) <= cb && cand.len() <= bb {
                    best = cand;
                    moved = true;
                } else if let Some(slot) = cnts.get_mut(i) {
                    *slot = cur;
                }
            }
            if !moved {
                break;
            }
        }
        Some(best)
    };

    let text = render_fn(usize::MAX, usize::MAX).unwrap_or_default();
    Ok(RenderedSmartSection {
        text,
        custom_fit: Some(Box::new(render_fn)),
    })
}
