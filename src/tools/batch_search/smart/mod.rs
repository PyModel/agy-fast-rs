//! Port of `src/utils/smart-search.ts` (`symbol`, `enclosing`, `related`).

use std::path::Path;
use std::sync::LazyLock;

use regex::Regex;

use crate::utils::fs_utils::{relative_path, to_posix_path};

mod comments;
mod enclosing;
pub(crate) mod impact;
mod imports;
pub(crate) mod ranked;
mod related;
mod symbol;

pub(crate) use comments::strip_comments_preserving_strings;
pub(super) use enclosing::build_enclosing_section;
pub(crate) use enclosing::{EnclosingSectionOpts, SymbolModeOpts};
pub(crate) use impact::run_impact_query;
pub(crate) use ranked::run_bm25_query;
pub(crate) use related::{run_related_queries_fused, run_related_query};
pub(crate) use symbol::{SymbolSectionOpts, build_symbol_section};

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

fn is_inside_dir(root: &Path, cand: &Path) -> bool {
    let rel = relative_path(root, cand);
    let s = to_posix_path(&rel);
    s != ".." && !s.starts_with("../") && !rel.is_absolute()
}
