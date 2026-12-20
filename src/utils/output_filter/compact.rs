//! Compact command output summarization, error/root-cause extraction, and
//! exit-code diagnostics ported from `src/utils/output-filter.ts`.

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::sync::LazyLock;

use regex::{Regex, RegexSet};

use crate::utils::output_filter::{
    normalize_terminal_output, truncate_head_tail_with_notice, truncate_with_notice,
};
use crate::utils::utf16::{
    floor_boundary, is_js_whitespace, js_trim, slice_safe_chars, slice_safe_chars_tail, utf16_len,
};

const MIN_FOLD_RUN_LINES: usize = 4;
const PROTECTED_TAIL_LINES: usize = 15;
const MAX_RUSTC_GUTTER_EXTEND_LINES: usize = 32;
const GO_FAIL_LOOKBACK_LINES: usize = 6;
const MAX_HEADER_BLANK_GAP: usize = 3;

fn re_is_match(re: &LazyLock<Option<Regex>>, text: &str) -> bool {
    re.as_ref().is_some_and(|r| r.is_match(text))
}

fn re_set_is_match(set: &LazyLock<Option<RegexSet>>, text: &str) -> bool {
    set.as_ref().is_some_and(|s| s.is_match(text))
}

static ZERO_INDEXED_ENTITY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?i-u:worker|task|step|job|shard|rank|stage|attempt|node|process|test|check|thread|agent|container|pod|case|suite|phase|index|slot|cpu|gpu|core|port|channel|client|server|host|peer)(?:\s+#?|-)\s*$").ok()
});

// Site 1 rewrite: `(?=$|[\s,;.)\]|])` validated manually after `find_iter`.
static BENIGN_ZERO_COUNT_LEADING_CORE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?i-u:0|no)\s+(?i-u:errors?|warnings?|fail(?:ed|ures?|ing)?)(?i-u:\(s\))?")
        .ok()
});

// Site 2 rewrite: trailing `(?=$|\s*(?:...|...))` with nested `\.(?!\d)` validated manually.
static BENIGN_ZERO_COUNT_TRAILING_CORE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)(?i-u:errors|error\(s\)|warnings|warning\(s\)|failures|failure\(s\)|failed|failing)\s*(?:[:=]\s*0|\(\s*0\s*\))").ok()
});

static BENIGN_TRAILING_KEYWORD_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?-u:\b)(?i-u:skipped|warnings?|errors?|failures?|total|ignored|pending)(?-u:\b)")
        .ok()
});

// Site 3 rewrite: `●\s+(?!Console\s*$|\((?:SSG|Static|Dynamic|ISR)\)(?:\s|$))\S` extracted below.
static ERROR_LINE_MAIN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:",
        r"(?-u:\b)(?i-u:err!)",
        r"|(?-u:\b)(?i-u:errors?|fail(?:ed|ing|ure|ures)?|exception|traceback|panic(?:s|ked|king)?|fatal|assertion|syntaxerror|typeerror|referenceerror|zoderror|validationerror|ts[0-9]{4}|e[0-9]{4}|cannot find|not found|unexpected|undefined)(?-u:\b)",
        r"|^\s*(?:(?i-u:not ok)(?-u:\b)|[✖✕✘✗×]\s+\S)",
        r"|(?i-u:caused by:|application failed to start|compilation error|warning:\s*data race)",
        r"|(?:^|\s)\S+\.go:[0-9]+:[0-9]+:",
        r"|(?:^|\s)\S+:[0-9]+:[0-9]+:\s+[A-Z]{1,4}[0-9]{3,4}(?-u:\b)",
        r"|(?:^|\s)\S+:[0-9]+:[0-9]+\s+lint/\S+",
        r"|<<<\s*(?i-u:failure|error)",
        r"|找不到符号|符号:|位置:",
        r")",
    ))
    .ok()
});

static ERROR_BULLET_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*●\s+(\S.*)").ok());

static ERROR_BULLET_EXCLUDE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?i-u:console)\s*$|\((?i-u:ssg|static|dynamic|isr)\)(?:\s|$))").ok()
});

static ROOT_CAUSE_HEADER_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:^\s*(?i-u:description|action):",
        r"|(?i-u:caused by:|application failed to start|warning:\s*data race)",
        r"|(?i-u:thread)\s+'[^']+'\s+(?i-u:panicked at)",
        r"|⎯\s*(?i-u:failed tests)",
        r"|(?i-u:compilation error)",
        r"|^={3,}\s*(?i-u:failures|errors)\s*={3,}\s*$)",
    ))
    .ok()
});

static PYTEST_ROOT_CAUSE_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^E\s{2,}(?:assert(?-u:\b)|Failed:|where(?-u:\b)|[+\-]\s|(?:[A-Za-z_][A-Za-z0-9_.]*)?(?:Error|Exception)(?:Group)?(?-u:\b))",
    )
    .ok()
});

static RUSTC_GUTTER_START_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*(?:-->\s+\S|[0-9]*\s*\|)").ok());

static RUSTC_GUTTER_CONT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:-->\s+\S|[0-9]*\s*\||=\s*(?:note|help):|(?:note|help):\s|\.\.\.\s*$)").ok()
});

static GO_FAIL_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*---\s+FAIL:\s+\S").ok());

static GO_BOUNDARY_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\s*(?:---\s+(?:PASS|FAIL):|===\s+RUN\s)").ok());

static FOLD_DANGER_TOKEN_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:",
        r"(?-u:\b)(?i-u:err!)",
        r"|(?-u:\b)(?i-u:errors?|fail(?:ed|ing|ure|ures)?|warns?|warnings?|exceptions?|tracebacks?|panic(?:s|ked|king)?|fatals?|assertions?|syntaxerror|typeerror|referenceerror|zoderror|validationerror|ts[0-9]{4}|e[0-9]{4}|cannot find|not found|unexpected|undefined|compilation error|killed|sigkill|sigsegv|sigabrt|oom|out of memory|timed out|timeout|refused|denied|permission|unhandled|mismatched|mismatch)(?-u:\b)",
        r"|(?-u:\b)(?i-u:exit)\s+(?i-u:status|code)\s+[1-9][0-9]*(?-u:\b)",
        r"|(?i-u:caused by:|application failed to start|warning:\s*data race)",
        r"|(?:^|\s)\S+\.go:[0-9]+:[0-9]+:",
        r"|(?:^|\s)\S+:[0-9]+:[0-9]+:\s+[A-Z]{1,4}[0-9]{3,4}(?-u:\b)",
        r"|(?:^|\s)\S+:[0-9]+:[0-9]+\s+lint/\S+",
        r"|<<<\s*(?i-u:failure|error)",
        r"|[✖✕✘✗×]\s+",
        r"|找不到符号|符号:|位置:|错误|失败|异常|警告",
        r")",
    ))
    .ok()
});

static JSON_INFO_LOG_PATTERNS: LazyLock<Option<RegexSet>> = LazyLock::new(|| {
    RegexSet::new([
        r#"^\s*\{"level":(?:10|20|30)(?-u:\b)"#,
        r#"^\s*\{[^}]*"(?i-u:level)"\s*:\s*"(?i-u:trace|debug|info)""#,
    ])
    .ok()
});

static JSON_INFO_LOG_ERROR_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r#""(?i-u:statuscode)"\s*:\s*5[0-9]{2}|(?-u:\b)(?i-u:error|exception|failed|fatal)(?-u:\b)"#,
    )
    .ok()
});

static ALWAYS_NOISE_LINE_PATTERNS: LazyLock<Option<RegexSet>> = LazyLock::new(|| {
    RegexSet::new([
        r"^(?i-u:\[error\])\s*(?:(?i-u:to see the full stack trace|re-run maven using the -x|for more information about the errors)|(?i-u:\[help )[0-9]+\]|->\s*(?i-u:\[help )[0-9]+\])",
        r"^\(node:[0-9]+\)\s*ExperimentalWarning:",
        r"^\(Use `node --trace-warnings",
    ])
    .ok()
});

static INVOCATION_BANNER_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:>\s+\S|\$\s+\S|(?i-u:yarn run v)[0-9]|(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_./-]+\s+[A-Za-z][A-Za-z0-9_.-]*\$\s+\S|•\s+(?:(?i-u:packages in scope:)|(?i-u:running)\s+\S))").ok()
});

static INDIVIDUAL_TEST_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?i-u:test)\s+\S+\s+\.\.\.\s+(?i-u:ok)(?-u:\b)|---\s+(?i-u:pass:)\s+\S|(?i-u:ok)\s+[0-9]+\s+-\s+\S|(?i-u:pass)\s+\S+\.(?i-u:[cm]?[jt]sx?|py|go|rs|rb|java|kt|cs|php|vue|svelte)(?-u:\b)|(?i-u:running)\s+[0-9]+\s+(?i-u:tests?)$|(?i-u:ran all test suites)\.?$)").ok()
});

static CHECKMARK_TEST_FILE_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[✓✔]\s+(?:\|[^|\r\n]+\|\s+)?\S+\.(?i-u:[cm]?[jt]sx?|py|go|rs|rb|java|kt)(?:\s|$)")
        .ok()
});

static CHECKMARK_SUMMARY_ALLOW_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^[✓✔]\s+(?:",
        r"(?i-u:built)(?:\s|$)",
        r"|(?i-u:build)\s+(?i-u:success(?:ful)?|succeeded|completed|finished|passed)(?-u:\b)",
        r"|(?i-u:compiled)(?-u:\b)",
        r"|(?i-u:bundle)\s+(?i-u:created)(?-u:\b)",
        r"|(?i-u:done)\s+(?i-u:in)(?-u:\b)",
        r"|(?i-u:finished)(?-u:\b)",
        r"|(?i-u:passed|succeeded|successful)(?:\s+(?i-u:in)\s+[0-9]|$|[.!])",
        r"|(?i-u:all)\s+(?:(?i-u:passed|succeeded|successful|ok|done)|[0-9]+\s+(?i-u:tests?|specs?|suites?|checks?|files?|builds?|packages?|tasks?)|(?i-u:tests?|specs?|suites?|checks?|files?|builds?|packages?|tasks?))(?-u:\b)",
        r"|(?i-u:0|no)\s+(?i-u:warnings?|errors?|failures?|failed|issues?)(?-u:\b)",
        r"|[0-9]+\s+(?i-u:tests?|specs?|suites?|files?|modules?|checks?|tasks?|packages?|passing|passed|warnings?|errors?)(?-u:\b)",
        r"|(?:(?i-u:tests?)|(?i-u:test)\s+(?i-u:files?|suites?)|(?i-u:specs?|suites?|checks?|tasks?|lint(?:ing)?|typecheck(?:ing)?|types?|format(?:ting)?|validation|verify|verification))(?:\s+(?i-u:passed|succeeded|successful|completed|ok)(?-u:\b)|:)",
        r")",
    ))
    .ok()
});

static CHECKMARK_PREFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[✓✔]\s+").ok());

static TIMING_BREAKDOWN_LINE_PATTERN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?i-u:duration)[\s:]+[0-9]").ok());

static SOURCE_FILE_PROGRESS_PATTERN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^\S+\.(?:py|[cm]?[jt]sx?|go|rs|rb|java|kt)\s").ok());

static NODE_TEST_SUMMARY_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"^(?:ℹ|#)\s+(tests|suites|pass|fail|cancelled|skipped|todo|files|duration_ms)\s+(\S.*)$",
    )
    .ok()
});

// Site 4 rewrite: `\d+(?![\d.]|\s{0,2}(?:ms|s)\b)` extracted into separate suffix check.
static SUMMARY_LINE_MAIN_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?:",
        r"^(?:(?i-u:\[info\])\s*)?(?:(?i-u:ok)(?:\s+\S|$)|(?:[✓✔]\s*)?(?:(?i-u:built)(?-u:\b)|(?i-u:build success(?:ful)?)(?-u:\b)))",
        r"|(?-u:\b)(?i-u:passed|passing|succeeded|successful|compiled|done in|finished|built in)(?-u:\b)",
        r"|(?-u:\b)(?i-u:0|no)\s+(?i-u:warnings?|errors?|failures?|failed)(?-u:\b)",
        r"|(?-u:\b)[0-9]+\s+(?i-u:warnings?|errors?|tests?|specs?|suites?|pass|fail|skipped)(?-u:\b)",
        r")",
    ))
    .ok()
});

static SUMMARY_LABEL_COUNT_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)(?i-u:warnings?|errors?|tests?|specs?|suites?|pass|fail|skipped)[\s:=]+[0-9]+",
    )
    .ok()
});

static SUMMARY_DURATION_SUFFIX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:[0-9.]|\s{0,2}(?i-u:ms|s)(?-u:\b))").ok());

static MONOREPO_PREFIX_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9.][A-Za-z0-9_./-]*(?::[A-Za-z][A-Za-z0-9_.-]*){1,3}|(?:@[A-Za-z0-9_.-]+/[A-Za-z0-9_./-]+|[A-Za-z0-9.][A-Za-z0-9_.-]*/[A-Za-z0-9_./-]+|\.)\s+[A-Za-z][A-Za-z0-9_.-]*):\s+").ok()
});

const PYTEST_VERBOSE_PASS_SRC: &str = r"^(?:[A-Za-z]:)?[^\s:]+\.py::[^\s\[]+(?:\[(?:[^\[\]\r\n]|\[[^\[\]\r\n]*\])+\])?\s+PASSED(?:\s+\[\s*[0-9]+%\])?$";
const PYTEST_DOT_PASS_SRC: &str = r"^\S+\.py\s+\.+(?:\s+\[\s*[0-9]+%\])?$";

static PYTEST_VERBOSE_PASS_PATTERN: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(PYTEST_VERBOSE_PASS_SRC).ok());

static GREEN_BUILD_OR_PASS_PATTERNS: LazyLock<Option<RegexSet>> = LazyLock::new(|| {
    RegexSet::new([
        // Vite / Rollup / esbuild / Webpack / bundler banners & asset size lines
        r"^(?i-u:vite|rollup|esbuild|webpack|rspack|parcel|tsup|rolldown)\s+(?i-u:v)?[0-9][A-Za-z0-9_.-]*(?-u:\b)",
        r"^(?i-u:transforming)(?:\.\.\.|\s*\([0-9]+\).*|\s+[0-9]+\s+(?i-u:modules?))?$",
        r"^(?:[✓✔]\s*)?[0-9]+\s+(?i-u:modules?)\s+(?i-u:transformed)\.?$",
        r"^(?:(?i-u:rendering chunks)|(?i-u:computing )(?i-u:gzip|brotli)(?i-u: size)|(?i-u:building )(?i-u:for |ssr )?(?i-u:production)|(?i-u:bundling|minifying|emitting assets))(?:\.{0,3})$",
        r"^(?:\.\.?/)?(?i-u:dist|build|out|\.next|\.output|public|assets|lib)/\S+\s+[0-9]+(?:\.[0-9]+)?\s*(?i-u:b|kb|mb|gb|kib|mib|bytes)(?-u:\b)",
        r"^\S+\.(?i-u:m?js|cjs|css|html|svg|png|woff2?|json|map|wasm)\s+[0-9]+(?:\.[0-9]+)?\s*(?i-u:b|kb|mb|gb|kib|mib)(?:\s+[│|]\s*(?i-u:gzip|brotli|map):|\s*$)",
        r"^(?:[✓✔⚡]\s*)?(?i-u:built)(?-u:\b).*(?:(?-u:\b)(?i-u:in)\s{1,4}[0-9]+(?:\.[0-9]+)?\s{0,4}(?i-u:ms|s|m)(?-u:\b)|\(\s{0,4}[0-9]+(?:\.[0-9]+)?\s{0,4}(?i-u:b|kb|mb|gb|kib|mib)\s{0,4}\))",
        r"^(?:[✓✔⚡]\s*)?(?:(?i-u:done in)\s+[0-9]+(?:\.[0-9]+)?\s*(?i-u:ms|s|m)\.?|(?i-u:build )(?i-u:succeeded|completed|finished)(?-u:\b)|(?i-u:compiled successfully)(?-u:\b)|(?i-u:bundle created)(?-u:\b))",
        r"^(?i-u:asset|chunk|orphan modules|runtime modules|cacheable modules)\s+\S.*(?-u:\b)(?i-u:bytes|kib|mib|kb|mb|modules?)(?-u:\b)",
        // npm / pnpm / yarn / turbo script & workspace banners
        r"^>\s+(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_.-]+@[A-Za-z0-9_.+-]+(?:\s|$)",
        r"^>\s+(?:vite|tsc|esbuild|rollup|webpack|rspack|tsup|unbuild|next|nuxt|astro|svelte-kit|vitest|jest|mocha|pnpm|npm|yarn|turbo|nx|node|tsx)(?-u:\b)",
        r"^(?:@[A-Za-z0-9_.-]+/)?[A-Za-z0-9_./-]+\s+[A-Za-z][A-Za-z0-9_.-]*\$\s+\S",
        r"^(?i-u:scope:)\s+[0-9]+\s+(?i-u:of)\s+[0-9]+\s+(?i-u:workspace projects)(?-u:\b)",
        r"^(?i-u:tasks:)\s+[0-9]+\s+(?i-u:successful)(?-u:\b)",
        r"^(?i-u:cached:)\s+[0-9]+\s+(?i-u:cached)(?-u:\b)",
        r"^(?i-u:cache hit,)\s+(?i-u:replaying logs)(?-u:\b)",
        r"^(?i-u:time:)\s+[0-9]+(?:\.[0-9]+)?\s*(?i-u:ms|s|m)(?-u:\b)",
        r"^(?:(?i-u:yarn run v)[0-9]|•\s+(?i-u:packages in scope:)|•\s+(?i-u:running)\s+\S+\s+(?i-u:in)\s+[0-9]+\s+(?i-u:packages))",
        // Test pass lines (Vitest / Jest / Mocha / Node / Go / Cargo / TAP / pytest)
        r"^[✓✔]\s+\S",
        r"^PASS\s+\S",
        r"^(?:---\s+PASS:\s*|===\s+(?:RUN|PAUSE|CONT)\s+)\S",
        r"^ok\t\S",
        r"^(?i-u:ok)\s+\S+\s+(?:[0-9]+(?:\.[0-9]+)?(?i-u:s)|\((?i-u:cached)\))",
        r"^ok\s+[0-9]+\s+-\s+\S",
        r"^test\s+\S+\s+\.\.\.\s+ok(?-u:\b)",
        r"^(?i-u:running)\s+[0-9]+\s+(?i-u:tests?)$",
        PYTEST_VERBOSE_PASS_SRC,
        PYTEST_DOT_PASS_SRC,
        r"^(?:(?i-u:test files|tests|suites|snapshots|start at|duration)|(?i-u:test result:)\s{0,4}(?i-u:ok\.))\s.*(?:(?-u:\b)(?i-u:passed)(?-u:\b)|(?-u:\b)(?i-u:total)(?-u:\b)|(?-u:\b)[0-9]+(?:\.[0-9]+)?(?i-u:ms|s)(?-u:\b)|(?-u:\b)(?i-u:ok\.))",
        // Rust / Go / Gradle / Maven progress (strictly scoped [INFO] whitelist)
        r"^(?:Compiling|Checking|Downloading|Downloaded|Updating|Fresh|Locking|Packaging|Documenting|Finished)\s+\S",
        r"^go:\s+downloading\s+\S",
        r"^>\s+Task\s+:[A-Za-z0-9_:.-]+\s+(?:UP-TO-DATE|FROM-CACHE|NO-SOURCE|SKIPPED)\s*$",
        r"^(?i-u:\[info\])\s*(?:---\s+\S|(?i-u:building)\s+\S|(?i-u:compiling)\s+\S|(?i-u:changes detected|nothing to compile)|(?i-u:copying)\s+[0-9]+|(?i-u:using)\s+'[^']+'\s+(?i-u:encoding)|(?i-u:downloading)(?-u:\b)|(?i-u:downloaded)(?-u:\b)|(?i-u:installing)\s+\S|(?i-u:packaging)\s+\S|(?i-u:tests run:)\s*[0-9]+,\s*(?i-u:failures:)\s*0,\s*(?i-u:errors:)\s*0(?-u:\b)|(?i-u:results:)|(?i-u:running)\s+\S|(?i-u:reactor summary|build success|total time:|finished at:)|-+\s*$|$)",
    ])
    .ok()
});

// Site 5 rewrite: `/^[✓✔]\s+(?!built\b|done\b|\d+\s+modules?\s+transformed\b)\S/` as 2-regex check.
static CHECKMARK_NON_EMPTY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[✓✔]\s+\S").ok());

static CHECKMARK_BUILD_SUMMARY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^[✓✔]\s+(?:built(?-u:\b)|done(?-u:\b)|[0-9]+\s+modules?\s+transformed(?-u:\b))")
        .ok()
});

static UNAMBIGUOUS_TEST_PASS_OTHER_PATTERNS: LazyLock<Option<RegexSet>> = LazyLock::new(|| {
    RegexSet::new([
        r"^---\s+PASS:\s+\S",
        r"^ok\s+[0-9]+\s+-\s+\S",
        r"^ok\t\S",
        r"^test\s+\S+\s+\.\.\.\s+ok\s*$",
        r"^PASS\s+\S+\.(?:[cm]?[jt]sx?|py|go|rs|rb|java|kt|cs|php|vue|svelte)(?-u:\b)",
        PYTEST_VERBOSE_PASS_SRC,
        PYTEST_DOT_PASS_SRC,
    ])
    .ok()
});

static INDIVIDUAL_PASS_PROOF_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:---\s+PASS:\s+\S|test\s+\S+\s+\.\.\.\s+ok\s*$|ok\t\S)").ok());

static FAIL_GLYPH_RE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"[✖✕✘✗×]").ok());

static ZERO_TESTS_RAN_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?-u:\b)(?:",
        r"(?i-u:ran|running)\s+0\s+(?i-u:tests?)",
        r"|(?i-u:test result:)\s+(?i-u:ok)\.\s+0\s+(?i-u:passed)\s*;\s*0\s+(?i-u:failed)",
        r"|(?i-u:collected)\s+0\s+(?i-u:items?)",
        r"|(?i-u:no)\s+(?i-u:tests?)\s+(?i-u:ran|found|executed|to run)",
        r"|0\s+(?i-u:tests?)\s+(?i-u:ran)",
        r"|(?i-u:test)\s+(?i-u:files?)\s*:\s*0",
        r")(?-u:\b)",
        r"|\[(?i-u:no test files)\]",
        r"|^(?:ℹ|#)\s+(?i-u:tests)\s+0$",
    ))
    .ok()
});

static POSITIVE_TESTS_PASSED_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)[1-9][0-9]*\s+(?:(?i-u:passed|passing)|(?i-u:tests?)\s+(?i-u:passed))(?-u:\b)|^(?:ℹ|#)\s+(?i-u:pass)\s+[1-9][0-9]*$|^\s*[1-9][0-9]*\s+(?i-u:pass)$|^ok\s+\S+\s+(?:[0-9.]+s|\(cached\))",
    )
    .ok()
});

static NONZERO_SKIPPED_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?-u:\b)([1-9][0-9]*)\s+(?i-u:skipped|skip|xfailed|todo)(?-u:\b)|^(?:ℹ|#)\s+(?i-u:skipped|todo)\s+([1-9][0-9]*)$",
    )
    .ok()
});

static EXIT0_WARNING_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(?:(?i-u:warning)(?:\s+(?i-u:ts)[0-9]+|\s*\[[^\]]+\]|\s*:)|(?i-u:warn)(?:\s*:|\s*\[)|(?i-u:deprecationwarning)\s*:|(?i-u:circular)\s+(?i-u:dependency)(?-u:\b))").ok()
});

static ZERO_WARNINGS_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)0\s+(?i-u:warnings?)(?-u:\b)|(?-u:\b)(?i-u:no)\s+(?i-u:warnings?)(?-u:\b)")
        .ok()
});

static EXIT0_TEST_HEADER_LINE_PATTERN: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:#\s+(?i-u:subtest:)\s|▶\s|===\s+(?i-u:run|pause|cont)\s)").ok()
});

static SKIPPED_WORD_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)(?i-u:skipped|skip|xfailed|todo)(?-u:\b)").ok());

// Site 6 rewrite: `(?<![:\d])\b[1-9]\d*\s+warnings?\b` checked via preceding byte.
static NONZERO_WARNINGS_COUNT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)[1-9][0-9]*\s+(?i-u:warnings?)(?-u:\b)").ok());

/// Input parameters for compact command output formatting.
#[derive(Debug, Clone, Default)]
pub struct FormatCompactCommandOutputParams {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: Option<i64>,
    pub signal: Option<String>,
    pub timed_out: bool,
    pub error: Option<String>,
    pub max_chars: usize,
}

/// Rendered compact command output paired with reduction metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactCommandOutputMeta {
    pub text: String,
    pub collapsed_lines: usize,
    pub truncated: bool,
    pub raw_lines: usize,
    pub raw_chars: usize,
}

/// Classification of a prepared command output prior to budget rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreparedOutputKind {
    Error,
    Timeout,
    PassEmpty,
    PassSummary,
    /// Passing output without any known summary line. `body_text` is only its last line.
    PassData,
    /// Passing output with a summary line and other lines that no known tool prints. `body_text` is
    /// the summary.
    PassMixed,
    FailEmpty,
    FailLines,
}

/// Intermediate compact command output ready to render into any `max_chars` budget.
#[derive(Debug, Clone)]
pub struct PreparedCompactCommandOutput {
    pub kind: PreparedOutputKind,
    pub body_text: String,
    pub pass_base_text: Option<String>,
    pub pass_signals: Option<String>,
    pub folded_lines: Option<Vec<String>>,
    pub collapsed_lines: usize,
    pub raw_lines: usize,
    pub raw_chars: usize,
}

struct PassSummaryCandidate {
    text: String,
    is_node_test_summary: bool,
}

struct PackedTail {
    indices: Vec<usize>,
    text: String,
}

fn cap_utf16(text: String, limit: usize) -> String {
    if utf16_len(&text) <= limit {
        text
    } else {
        slice_safe_chars(&text, limit).to_owned()
    }
}

fn describe_fatal_exit_code(exit_code: Option<i64>) -> Option<&'static str> {
    match exit_code? {
        137 => Some("exit 137 / SIGKILL - possible OOM"),
        139 => Some("exit 139 / SIGSEGV - segmentation fault"),
        134 => Some("exit 134 / SIGABRT - process aborted"),
        0xC000_0005 | -1_073_741_819 => Some("exit 0xC0000005 / STATUS_ACCESS_VIOLATION"),
        0xC000_00FD | -1_073_741_571 => Some("exit 0xC00000FD / STATUS_STACK_OVERFLOW"),
        0xC000_0409 | -1_073_740_791 => Some("exit 0xC0000409 / STATUS_STACK_BUFFER_OVERRUN"),
        _ => None,
    }
}

/// Format a human-readable label for a non-zero exit code or terminating signal.
#[must_use]
pub fn format_exit_failure_label(exit_code: Option<i64>, signal: Option<&str>) -> String {
    if let Some(sig) = signal
        && !sig.is_empty()
    {
        return match sig {
            "SIGKILL" => "SIGKILL - possible OOM".to_owned(),
            "SIGSEGV" => "SIGSEGV - segmentation fault".to_owned(),
            "SIGABRT" => "SIGABRT - process aborted".to_owned(),
            "SIGTERM" => "SIGTERM".to_owned(),
            other => other.to_owned(),
        };
    }
    if let Some(fatal) = describe_fatal_exit_code(exit_code) {
        return fatal.to_owned();
    }
    match exit_code {
        Some(code) => format!("exit {code}"),
        None => "exit err".to_owned(),
    }
}

/// Normalize, classify, and fold command output prior to budget rendering.
/// (`params.max_chars` is ignored here and applied by [`render_prepared_compact_command_output`].)
pub fn prepare_compact_command_output(
    params: &FormatCompactCommandOutputParams,
) -> PreparedCompactCommandOutput {
    let raw_input_bytes =
        u64::try_from(params.stdout.len().saturating_add(params.stderr.len())).unwrap_or(u64::MAX);
    crate::utils::telemetry::record_raw_bytes(raw_input_bytes);
    let out = normalize_terminal_output(&params.stdout);
    let err = normalize_terminal_output(&params.stderr);
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out,
        (true, false) => err,
        (false, false) => format!("{out}\n{err}"),
    };
    let raw_chars = utf16_len(&combined);
    let raw_lines = if combined.is_empty() {
        0
    } else {
        combined.split('\n').count()
    };

    if let Some(error) = params.error.as_deref()
        && !error.is_empty()
    {
        return PreparedCompactCommandOutput {
            kind: PreparedOutputKind::Error,
            body_text: format!("spawn error: {error}"),
            pass_base_text: None,
            pass_signals: None,
            folded_lines: None,
            collapsed_lines: 0,
            raw_lines,
            raw_chars,
        };
    }

    if params.timed_out {
        let tail = get_tail_lines(&combined, 20);
        return PreparedCompactCommandOutput {
            kind: PreparedOutputKind::Timeout,
            body_text: if tail.is_empty() {
                "TIMED OUT (no output)".to_owned()
            } else {
                format!("TIMED OUT\n{tail}")
            },
            pass_base_text: None,
            pass_signals: None,
            folded_lines: None,
            collapsed_lines: 0,
            raw_lines,
            raw_chars,
        };
    }

    if params.exit_code == Some(0) {
        if combined.is_empty() {
            return PreparedCompactCommandOutput {
                kind: PreparedOutputKind::PassEmpty,
                body_text: "OK".to_owned(),
                pass_base_text: None,
                pass_signals: None,
                folded_lines: None,
                collapsed_lines: 0,
                raw_lines: 0,
                raw_chars: 0,
            };
        }
        let summarized = summarize_passing_output(&combined);
        return PreparedCompactCommandOutput {
            kind: summarized.kind,
            body_text: summarized.body_text,
            pass_base_text: summarized.pass_base_text,
            pass_signals: summarized.pass_signals,
            folded_lines: None,
            collapsed_lines: 0,
            raw_lines,
            raw_chars,
        };
    }

    if combined.is_empty() {
        let signal = params.signal.as_deref().filter(|s| !s.is_empty());
        let fatal_exit_label = if signal.is_some() {
            None
        } else {
            describe_fatal_exit_code(params.exit_code)
        };
        let body_text = if let Some(sig) = signal {
            format!(
                "Terminated by {}",
                format_exit_failure_label(params.exit_code, Some(sig))
            )
        } else if let Some(fatal) = fatal_exit_label {
            format!("Terminated ({fatal})")
        } else {
            match params.exit_code {
                Some(code) => format!("Exited with code {code}"),
                None => "Exited with code unknown".to_owned(),
            }
        };
        return PreparedCompactCommandOutput {
            kind: PreparedOutputKind::FailEmpty,
            body_text,
            pass_base_text: None,
            pass_signals: None,
            folded_lines: None,
            collapsed_lines: 0,
            raw_lines: 0,
            raw_chars: 0,
        };
    }

    let split_lines: Vec<String> = combined.split('\n').map(str::to_owned).collect();
    let filtered_lines: Vec<String> = split_lines
        .iter()
        .filter(|line| !is_failure_noise_line(line))
        .cloned()
        .collect();
    let cleaned_lines = if filtered_lines.is_empty() {
        split_lines
    } else {
        filtered_lines
    };

    let (folded_green, green_collapsed) = fold_green_build_phase_lines(cleaned_lines);
    let (folded_lines, template_collapsed) = fold_repetitive_log_templates(folded_green);
    let collapsed_lines = green_collapsed.saturating_add(template_collapsed);
    let body_text = folded_lines.join("\n");
    PreparedCompactCommandOutput {
        kind: PreparedOutputKind::FailLines,
        body_text,
        pass_base_text: None,
        pass_signals: None,
        folded_lines: Some(folded_lines),
        collapsed_lines,
        raw_lines,
        raw_chars,
    }
}

/// Render a [`PreparedCompactCommandOutput`] within `max_chars` (`UTF-16` code units).
#[must_use]
pub fn render_prepared_compact_command_output(
    prepared: &PreparedCompactCommandOutput,
    max_chars: usize,
) -> CompactCommandOutputMeta {
    match prepared.kind {
        PreparedOutputKind::Error | PreparedOutputKind::FailEmpty => {
            let text = truncate_with_notice(&prepared.body_text, max_chars);
            CompactCommandOutputMeta {
                truncated: text != prepared.body_text,
                text,
                collapsed_lines: 0,
                raw_lines: prepared.raw_lines,
                raw_chars: prepared.raw_chars,
            }
        }
        PreparedOutputKind::Timeout => {
            let text = truncate_head_tail_with_notice(&prepared.body_text, max_chars);
            CompactCommandOutputMeta {
                truncated: text != prepared.body_text || prepared.raw_lines > 20,
                text,
                collapsed_lines: 0,
                raw_lines: prepared.raw_lines,
                raw_chars: prepared.raw_chars,
            }
        }
        PreparedOutputKind::PassEmpty => {
            let text = truncate_with_notice(&prepared.body_text, max_chars);
            CompactCommandOutputMeta {
                truncated: text != prepared.body_text,
                text,
                collapsed_lines: 0,
                raw_lines: 0,
                raw_chars: 0,
            }
        }
        PreparedOutputKind::PassSummary
        | PreparedOutputKind::PassData
        | PreparedOutputKind::PassMixed => {
            let cap = max_chars.min(320);
            if utf16_len(&prepared.body_text) <= cap {
                return CompactCommandOutputMeta {
                    text: prepared.body_text.clone(),
                    collapsed_lines: 0,
                    truncated: false,
                    raw_lines: prepared.raw_lines,
                    raw_chars: prepared.raw_chars,
                };
            }
            if let Some(pass_signals) = prepared.pass_signals.as_deref()
                && !pass_signals.is_empty()
                && let Some(pass_base_text) = prepared.pass_base_text.as_deref()
            {
                let mut signal_tag = format!("[{pass_signals}]");
                let min_base_reserve =
                    utf16_len(pass_base_text).min(12.max(cap.saturating_mul(3) / 10));
                if cap >= 20 && utf16_len(&signal_tag) + 1 + min_base_reserve > cap {
                    let max_signal_inner = cap
                        .saturating_sub(1)
                        .saturating_sub(min_base_reserve)
                        .saturating_sub(2);
                    if max_signal_inner >= 8 {
                        signal_tag = format!(
                            "[{}...]",
                            slice_safe_chars(pass_signals, max_signal_inner - 3)
                        );
                    }
                }
                let base_budget = cap.saturating_sub(utf16_len(&signal_tag)).saturating_sub(1);
                if base_budget >= 8 {
                    let base_part = if utf16_len(pass_base_text) <= base_budget {
                        pass_base_text.to_owned()
                    } else {
                        format!("{}...", slice_safe_chars(pass_base_text, base_budget - 3))
                    };
                    return CompactCommandOutputMeta {
                        text: format!("{base_part} {signal_tag}"),
                        collapsed_lines: 0,
                        truncated: true,
                        raw_lines: prepared.raw_lines,
                        raw_chars: prepared.raw_chars,
                    };
                }
            }
            let text = if cap <= 3 {
                slice_safe_chars(&prepared.body_text, cap).to_owned()
            } else {
                format!("{}...", slice_safe_chars(&prepared.body_text, cap - 3))
            };
            CompactCommandOutputMeta {
                text,
                collapsed_lines: 0,
                truncated: true,
                raw_lines: prepared.raw_lines,
                raw_chars: prepared.raw_chars,
            }
        }
        PreparedOutputKind::FailLines => {
            if utf16_len(&prepared.body_text) <= max_chars {
                return CompactCommandOutputMeta {
                    text: prepared.body_text.clone(),
                    collapsed_lines: prepared.collapsed_lines,
                    truncated: false,
                    raw_lines: prepared.raw_lines,
                    raw_chars: prepared.raw_chars,
                };
            }
            let text = compact_long_failure_lines(
                prepared.folded_lines.as_deref().unwrap_or(&[]),
                max_chars,
            );
            CompactCommandOutputMeta {
                text,
                collapsed_lines: prepared.collapsed_lines,
                truncated: true,
                raw_lines: prepared.raw_lines,
                raw_chars: prepared.raw_chars,
            }
        }
    }
}

/// Prepare and render compact command output with metadata.
#[must_use]
pub fn format_compact_command_output_with_meta(
    params: &FormatCompactCommandOutputParams,
) -> CompactCommandOutputMeta {
    let prepared = prepare_compact_command_output(params);
    render_prepared_compact_command_output(&prepared, params.max_chars)
}

/// Prepare and render compact command output, returning only the formatted string.
#[must_use]
pub fn format_compact_command_output(params: &FormatCompactCommandOutputParams) -> String {
    format_compact_command_output_with_meta(params).text
}

mod failures;
use failures::compact_long_failure_lines;
mod passing;
use passing::{get_tail_lines, summarize_passing_output};
mod templates;
pub use templates::fold_repetitive_log_templates;

mod classification;
use classification::{
    fold_green_build_phase_lines, is_error_line, is_failure_noise_line,
    is_green_build_or_pass_line, is_root_cause_header_line, is_summary_line,
    is_unambiguous_test_pass_line, strip_monorepo_prefix,
};
