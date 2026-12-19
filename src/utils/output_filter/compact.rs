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
        r"(?-u:\b)[1-9][0-9]*\s+(?:(?i-u:passed|passing)|(?i-u:tests?)\s+(?i-u:passed))(?-u:\b)|^(?:ℹ|#)\s+(?i-u:pass)\s+[1-9][0-9]*$|^\s*[1-9][0-9]*\s+(?i-u:pass)$",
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

fn is_valid_trailing_zero_suffix(rest: &str) -> bool {
    let trimmed = rest.trim_start_matches(is_js_whitespace);
    let Some(first) = trimmed.as_bytes().first().copied() else {
        return true;
    };
    if matches!(first, b',' | b';' | b')' | b']' | b'|') {
        return true;
    }
    if first == b'.' {
        return !trimmed.as_bytes().get(1).is_some_and(u8::is_ascii_digit);
    }
    // `0` is a word char, so `\b` before a keyword requires at least one whitespace char.
    if rest.len() == trimmed.len() {
        return false;
    }
    re_is_match(&BENIGN_TRAILING_KEYWORD_RE, trimmed)
}

fn contains_ascii_no_word(line: &str) -> bool {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i + 2 < bytes.len() {
        if bytes[i].eq_ignore_ascii_case(&b'n')
            && bytes[i + 1].eq_ignore_ascii_case(&b'o')
            && bytes[i + 2].is_ascii_whitespace()
            && (i == 0 || (!bytes[i - 1].is_ascii_alphanumeric() && bytes[i - 1] != b'_'))
        {
            return true;
        }
        i += 1;
    }
    false
}

fn strip_benign_zero_counts(line: &str) -> Cow<'_, str> {
    if memchr::memchr(b'0', line.as_bytes()).is_none() && !contains_ascii_no_word(line) {
        return Cow::Borrowed(line);
    }
    let after_leading = if let Some(re) = BENIGN_ZERO_COUNT_LEADING_CORE_RE.as_ref() {
        let mut out = String::new();
        let mut last = 0usize;
        let mut changed = false;
        for m in re.find_iter(line) {
            let rest = line.get(m.end()..).unwrap_or("");
            let valid_end = rest.chars().next().is_none_or(|ch| {
                is_js_whitespace(ch) || matches!(ch, ',' | ';' | '.' | ')' | ']' | '|')
            });
            if !valid_end {
                continue;
            }
            let prefix_start = floor_boundary(line, m.start().saturating_sub(24));
            let prefix = line.get(prefix_start..m.start()).unwrap_or("");
            if re_is_match(&ZERO_INDEXED_ENTITY_RE, prefix) {
                continue;
            }
            if !changed {
                out.reserve(line.len());
                changed = true;
            }
            out.push_str(line.get(last..m.start()).unwrap_or(""));
            out.push(' ');
            last = m.end();
        }
        if changed {
            out.push_str(line.get(last..).unwrap_or(""));
            Cow::Owned(out)
        } else {
            Cow::Borrowed(line)
        }
    } else {
        Cow::Borrowed(line)
    };

    let Some(re) = BENIGN_ZERO_COUNT_TRAILING_CORE_RE.as_ref() else {
        return after_leading;
    };
    let src = after_leading.as_ref();
    let mut out = String::new();
    let mut last = 0usize;
    let mut changed = false;
    for m in re.find_iter(src) {
        let is_paren = m.as_str().ends_with(')');
        if !is_paren {
            let rest = src.get(m.end()..).unwrap_or("");
            if !is_valid_trailing_zero_suffix(rest) {
                continue;
            }
        }
        if !changed {
            out.reserve(src.len());
            changed = true;
        }
        out.push_str(src.get(last..m.start()).unwrap_or(""));
        out.push(' ');
        last = m.end();
    }
    if changed {
        out.push_str(src.get(last..).unwrap_or(""));
        Cow::Owned(out)
    } else {
        after_leading
    }
}

fn matches_error_line_pattern(cleaned: &str) -> bool {
    if re_is_match(&ERROR_LINE_MAIN_RE, cleaned) {
        return true;
    }
    if let Some(re) = ERROR_BULLET_RE.as_ref()
        && let Some(caps) = re.captures(cleaned)
        && let Some(m) = caps.get(1)
    {
        return !re_is_match(&ERROR_BULLET_EXCLUDE_RE, m.as_str());
    }
    false
}

fn is_root_cause_header_line(line: &str) -> bool {
    re_is_match(&ROOT_CAUSE_HEADER_PATTERN, line)
        || re_is_match(&PYTEST_ROOT_CAUSE_LINE_PATTERN, line)
}

fn is_error_line(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    matches_error_line_pattern(&cleaned)
}

fn has_fold_danger_token(line: &str) -> bool {
    let cleaned = strip_benign_zero_counts(line);
    matches_error_line_pattern(&cleaned) || re_is_match(&FOLD_DANGER_TOKEN_PATTERN, &cleaned)
}

fn is_failure_noise_line(line: &str) -> bool {
    if re_set_is_match(&ALWAYS_NOISE_LINE_PATTERNS, line) {
        return true;
    }
    if re_set_is_match(&JSON_INFO_LOG_PATTERNS, line) {
        let cleaned = strip_benign_zero_counts(line);
        return !re_is_match(&JSON_INFO_LOG_ERROR_RE, &cleaned);
    }
    false
}

fn is_summary_line(inner: &str) -> bool {
    if re_is_match(&SUMMARY_LINE_MAIN_RE, inner) {
        return true;
    }
    if let Some(re) = SUMMARY_LABEL_COUNT_RE.as_ref() {
        for m in re.find_iter(inner) {
            let rest = inner.get(m.end()..).unwrap_or("");
            if !re_is_match(&SUMMARY_DURATION_SUFFIX_RE, rest) {
                return true;
            }
        }
    }
    false
}

fn strip_monorepo_prefix(line: &str) -> (String, &str) {
    let Some(m) = MONOREPO_PREFIX_PATTERN
        .as_ref()
        .and_then(|re| re.find(line))
    else {
        return (String::new(), line);
    };
    let inner = js_trim(line.get(m.end()..).unwrap_or(""));
    if inner.is_empty() {
        return (String::new(), line);
    }
    let prefix = format!("{} ", m.as_str().trim_end_matches(is_js_whitespace));
    (prefix, inner)
}

fn is_unambiguous_test_pass_line(trimmed: &str) -> bool {
    if trimmed.is_empty() || re_is_match(&FAIL_GLYPH_RE, trimmed) {
        return false;
    }
    if re_is_match(&CHECKMARK_NON_EMPTY_RE, trimmed)
        && !re_is_match(&CHECKMARK_BUILD_SUMMARY_RE, trimmed)
    {
        return true;
    }
    re_set_is_match(&UNAMBIGUOUS_TEST_PASS_OTHER_PATTERNS, trimmed)
}

fn is_green_build_or_pass_line(line: &str) -> bool {
    let trimmed = js_trim(line);
    if trimmed.is_empty() {
        return false;
    }
    if is_unambiguous_test_pass_line(trimmed) {
        return true;
    }

    let (prefix, inner) = strip_monorepo_prefix(trimmed);
    if !prefix.is_empty() && is_unambiguous_test_pass_line(inner) {
        return true;
    }

    if has_fold_danger_token(trimmed) {
        return false;
    }

    if re_set_is_match(&GREEN_BUILD_OR_PASS_PATTERNS, trimmed) {
        return true;
    }

    if !prefix.is_empty() {
        if inner == "Done" {
            return true;
        }
        return re_set_is_match(&GREEN_BUILD_OR_PASS_PATTERNS, inner);
    }

    false
}

fn format_last_collapsed_preview(line: &str) -> String {
    let trimmed = js_trim(line);
    if utf16_len(trimmed) <= 120 {
        return trimmed.to_owned();
    }
    format!("{}...", slice_safe_chars(trimmed, 117))
}

fn fold_green_build_phase_lines(lines: Vec<String>) -> (Vec<String>, usize) {
    let foldable_end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    if foldable_end < MIN_FOLD_RUN_LINES {
        return (lines, 0);
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut collapsed_lines = 0usize;
    let mut i = 0usize;

    while i < foldable_end {
        let Some(cur_line) = lines.get(i) else {
            break;
        };
        if !is_green_build_or_pass_line(cur_line) {
            out.push(cur_line.clone());
            i += 1;
            continue;
        }

        let start = i;
        let mut last_green = i;
        let mut green_count = 1usize;
        i += 1;

        while i < foldable_end {
            let Some(cur) = lines.get(i) else {
                break;
            };
            if is_green_build_or_pass_line(cur) {
                last_green = i;
                green_count += 1;
                i += 1;
            } else if js_trim(cur).is_empty() {
                i += 1;
            } else {
                break;
            }
        }

        if green_count >= MIN_FOLD_RUN_LINES {
            let run_len = last_green - start + 1;
            let last_line = lines.get(last_green).map_or("", String::as_str);
            let placeholder = format!(
                "... (collapsed {run_len} build/pass lines; last: {})",
                format_last_collapsed_preview(last_line)
            );
            let mut original_run_chars = run_len - 1;
            for line in lines.get(start..=last_green).unwrap_or(&[]) {
                original_run_chars += utf16_len(line);
            }
            if utf16_len(&placeholder) < original_run_chars {
                out.push(placeholder);
                collapsed_lines += run_len;
            } else {
                for line in lines.get(start..=last_green).unwrap_or(&[]) {
                    out.push(line.clone());
                }
            }
        } else {
            for line in lines.get(start..=last_green).unwrap_or(&[]) {
                out.push(line.clone());
            }
        }
        i = last_green + 1;
    }

    for line in lines.get(foldable_end..).unwrap_or(&[]) {
        out.push(line.clone());
    }

    (out, collapsed_lines)
}

fn format_omitted_lines_marker(omitted: usize, mark_truncated: bool) -> String {
    if mark_truncated {
        format!("... [truncated: {omitted} lines omitted] ...")
    } else {
        format!("... ({omitted} lines omitted) ...")
    }
}

fn render_selected_indices(
    lines: &[String],
    indices: &[usize],
    leading_omission: bool,
    mark_truncated: bool,
) -> String {
    let Some(&first) = indices.first() else {
        return String::new();
    };
    let mut out: Vec<String> = Vec::with_capacity(indices.len() + 2);
    if leading_omission && first > 0 {
        out.push(format_omitted_lines_marker(first, mark_truncated));
    }
    let mut prev: Option<usize> = None;
    for &idx in indices {
        if let Some(p) = prev
            && idx > p + 1
        {
            out.push(format_omitted_lines_marker(idx - p - 1, mark_truncated));
        }
        if let Some(line) = lines.get(idx) {
            out.push(line.clone());
        }
        prev = Some(idx);
    }
    out.join("\n")
}

fn pack_tail_indices(
    lines: &[String],
    candidates: &[usize],
    budget: usize,
    leading_omission: bool,
    mark_truncated: bool,
) -> PackedTail {
    if candidates.is_empty() || budget == 0 {
        return PackedTail {
            indices: Vec::new(),
            text: String::new(),
        };
    }

    let mut chosen_rev: Vec<usize> = Vec::new();
    let mut used_chars = 0usize;

    for &idx in candidates.iter().rev() {
        let line_len = lines.get(idx).map_or(0, |l| utf16_len(l));
        let add = match chosen_rev.last().copied() {
            Some(next_idx) if next_idx > idx + 1 => {
                let gap_marker_len =
                    format_omitted_lines_marker(next_idx - idx - 1, mark_truncated).len();
                line_len + 1 + gap_marker_len + 1
            }
            Some(_) => line_len + 1,
            None => line_len,
        };
        let header_len = if leading_omission && idx > 0 {
            format_omitted_lines_marker(idx, mark_truncated).len() + 1
        } else {
            0
        };

        if used_chars + add + header_len <= budget {
            chosen_rev.push(idx);
            used_chars += add;
        } else {
            break;
        }
    }

    chosen_rev.reverse();
    let text = render_selected_indices(lines, &chosen_rev, leading_omission, mark_truncated);
    PackedTail {
        indices: chosen_rev,
        text,
    }
}

fn compact_single_oversized_error_line(line: &str, line_idx: usize, limit: usize) -> String {
    let raw_prefix = if line_idx > 0 {
        format!("{}\n", format_omitted_lines_marker(line_idx, true))
    } else {
        String::new()
    };
    let prefix = if limit.saturating_sub(raw_prefix.len()) >= 40 {
        raw_prefix
    } else {
        String::new()
    };
    let avail = limit.saturating_sub(prefix.len());
    let line_len = utf16_len(line);
    if line_len <= avail {
        return format!("{prefix}{line}");
    }

    let max_folded_marker_len = format!(" ... [truncated: folded {line_len} chars] ... ").len();
    if avail >= max_folded_marker_len + 24 {
        let content_avail = avail - max_folded_marker_len;
        let head_chars = 8.max(content_avail.saturating_mul(28) / 100);
        let tail_chars = 16.max(content_avail.saturating_sub(head_chars));
        let head = slice_safe_chars(line, head_chars);
        let tail = slice_safe_chars_tail(line, tail_chars);
        let omitted = 1.max(
            line_len
                .saturating_sub(utf16_len(head))
                .saturating_sub(utf16_len(tail)),
        );
        return format!("{prefix}{head} ... [truncated: folded {omitted} chars] ... {tail}");
    }

    let joiner = " ... ";
    if avail <= joiner.len() + 2 {
        return format!("{prefix}{}", slice_safe_chars_tail(line, avail));
    }
    let content_avail = avail - joiner.len();
    let head_chars = 1.max(content_avail.saturating_mul(28) / 100);
    let tail_chars = 1.max(content_avail.saturating_sub(head_chars));
    format!(
        "{prefix}{}{joiner}{}",
        slice_safe_chars(line, head_chars),
        slice_safe_chars_tail(line, tail_chars)
    )
}

fn compact_long_failure_lines(lines: &[String], max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let limit = max_chars;
    let full_text = lines.join("\n");
    if utf16_len(&full_text) <= limit {
        return full_text;
    }

    if limit < 80 {
        if limit <= 3 {
            return slice_safe_chars_tail(&full_text, limit).to_owned();
        }
        return format!("...{}", slice_safe_chars_tail(&full_text, limit - 3));
    }

    let mut first_error_line_idx: Option<usize> = None;
    let mut keep_indices: BTreeSet<usize> = BTreeSet::new();
    let last_possible = lines.len().saturating_sub(1);

    for (i, line) in lines.iter().enumerate() {
        let trimmed = js_trim(line);
        let mono_match = MONOREPO_PREFIX_PATTERN
            .as_ref()
            .and_then(|re| re.find(trimmed));
        let mono_inner = mono_match.map_or("", |m| js_trim(trimmed.get(m.end()..).unwrap_or("")));
        if is_unambiguous_test_pass_line(trimmed)
            || (!mono_inner.is_empty() && is_unambiguous_test_pass_line(mono_inner))
        {
            continue;
        }
        let is_root = is_root_cause_header_line(line);
        let is_err = !is_root
            && (is_error_line(line)
                || (!mono_inner.is_empty()
                    && mono_match.is_some_and(|m| {
                        !m.as_str()
                            .trim_end_matches(is_js_whitespace)
                            .chars()
                            .any(is_js_whitespace)
                    })
                    && is_error_line(mono_inner)));
        if is_root || is_err {
            let mut from = i.saturating_sub(1);
            let mut to = last_possible.min(i + if is_root { 8 } else { 3 });

            // Go test failures print assertion/diff lines immediately before `--- FAIL:`.
            if re_is_match(&GO_FAIL_LINE_RE, line) {
                let min_back = i.saturating_sub(GO_FAIL_LOOKBACK_LINES);
                let mut back = i;
                while back > min_back {
                    let prev_idx = back - 1;
                    let prev_line = lines.get(prev_idx).map_or("", String::as_str);
                    if re_is_match(&GO_BOUNDARY_LINE_RE, prev_line) {
                        break;
                    }
                    back = prev_idx;
                }
                from = from.min(back);
            }

            // Preserve ESLint/Biome file headers separated by blank lines before diagnostics.
            if i >= 2 && lines.get(i - 1).is_some_and(|l| js_trim(l).is_empty()) {
                let mut probe = i - 1;
                let mut blanks = 0usize;
                while probe > 0
                    && blanks < MAX_HEADER_BLANK_GAP
                    && lines.get(probe).is_some_and(|l| js_trim(l).is_empty())
                {
                    probe -= 1;
                    blanks += 1;
                }
                if let Some(hdr) = lines.get(probe) {
                    let hdr_trim = js_trim(hdr);
                    let looks_like_file_hdr = !hdr_trim.is_empty()
                        && !hdr.starts_with(char::is_whitespace)
                        && !is_unambiguous_test_pass_line(hdr_trim)
                        && (hdr_trim.contains('/')
                            || hdr_trim.contains('\\')
                            || hdr_trim.contains('.'));
                    if looks_like_file_hdr {
                        from = from.min(probe);
                    }
                }
            }

            // Capture full rustc diagnostic gutter blocks (`-->`, `|`, `= note:`, `= help:`).
            let has_rustc_gutter = (i + 1..=last_possible.min(i + 2)).any(|k| {
                lines
                    .get(k)
                    .is_some_and(|l| re_is_match(&RUSTC_GUTTER_START_RE, l))
            });
            if has_rustc_gutter {
                let max_gutter = last_possible.min(i + MAX_RUSTC_GUTTER_EXTEND_LINES);
                let mut g = i + 1;
                while g <= max_gutter {
                    let cur = lines.get(g).map_or("", String::as_str);
                    let is_cont = re_is_match(&RUSTC_GUTTER_CONT_RE, cur)
                        || (js_trim(cur).is_empty()
                            && g < max_gutter
                            && lines
                                .get(g + 1)
                                .is_some_and(|nxt| re_is_match(&RUSTC_GUTTER_CONT_RE, nxt)));
                    if is_cont {
                        to = to.max(g);
                        g += 1;
                    } else {
                        break;
                    }
                }
            }

            // The diagnostic itself is the required line; Go lookback and file headers
            // included via `from` are optional context around it.
            first_error_line_idx.get_or_insert(i);
            for j in from..=to {
                keep_indices.insert(j);
            }
        }
    }

    let tail_start = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    for i in tail_start..lines.len() {
        keep_indices.insert(i);
    }

    let Some(first_err_idx) = first_error_line_idx else {
        let all_indices: Vec<usize> = (0..lines.len()).collect();
        let tail_packed = pack_tail_indices(lines, &all_indices, limit, true, true);
        if !tail_packed.text.is_empty() {
            return tail_packed.text;
        }
        let last_line = lines.get(last_possible).map_or("", String::as_str);
        return compact_single_oversized_error_line(last_line, last_possible, limit);
    };

    let candidate_indices: Vec<usize> = keep_indices.into_iter().collect();
    let full_candidates_text = render_selected_indices(lines, &candidate_indices, true, true);
    if utf16_len(&full_candidates_text) <= limit {
        return full_candidates_text;
    }

    let tail_only = pack_tail_indices(lines, &candidate_indices, limit, true, true);
    if tail_only
        .indices
        .first()
        .is_some_and(|&first| first <= first_err_idx)
    {
        return tail_only.text;
    }

    if candidate_indices.last() == Some(&first_err_idx) {
        let first_line = lines.get(first_err_idx).map_or("", String::as_str);
        return compact_single_oversized_error_line(first_line, first_err_idx, limit);
    }

    let max_sep_len = format!("\n{}\n", format_omitted_lines_marker(lines.len(), true)).len();
    let usable_for_split = limit.saturating_sub(max_sep_len);
    let head_budget = usable_for_split.saturating_mul(28) / 100;

    let first_pos_in_candidates = candidate_indices
        .iter()
        .position(|&idx| idx == first_err_idx);
    let mut head_indices: Vec<usize> = Vec::new();

    if head_budget >= 24
        && let Some(first_pos) = first_pos_in_candidates
    {
        let context_before = candidate_indices.get(..first_pos).unwrap_or(&[]);
        let mut with_context: Vec<usize> = context_before.to_vec();
        with_context.push(first_err_idx);
        if utf16_len(&render_selected_indices(lines, &with_context, true, true)) <= head_budget {
            head_indices = with_context;
        } else if first_err_idx > 0 {
            let prev_idx = first_err_idx - 1;
            let lead_if_prev = if prev_idx > 0 {
                format_omitted_lines_marker(prev_idx, true).len() + 1
            } else {
                0
            };
            let prev_len = lines.get(prev_idx).map_or(0, |l| utf16_len(l));
            let first_len = lines.get(first_err_idx).map_or(0, |l| utf16_len(l));
            if prev_len <= head_budget.saturating_mul(35) / 100
                && lead_if_prev + prev_len + 1 + first_len <= head_budget
            {
                head_indices.push(prev_idx);
            }
        }

        for &idx in candidate_indices.get(first_pos..).unwrap_or(&[]) {
            if head_indices.contains(&idx) {
                continue;
            }
            if head_indices.last().is_some_and(|&last| idx > last + 1) {
                break;
            }
            let mut trial = head_indices.clone();
            trial.push(idx);
            let rendered = render_selected_indices(lines, &trial, true, true);
            if utf16_len(&rendered) <= head_budget {
                head_indices.push(idx);
            } else {
                break;
            }
        }
    }

    if head_indices.is_empty() {
        let remaining_candidates: Vec<usize> = candidate_indices
            .iter()
            .copied()
            .filter(|&idx| idx > first_err_idx)
            .collect();
        let min_head_reserve = 40.max(head_budget);
        let max_tail_budget = limit
            .saturating_sub(min_head_reserve)
            .saturating_sub(max_sep_len);
        let tail_packed =
            pack_tail_indices(lines, &remaining_candidates, max_tail_budget, false, true);
        if let Some(&first_tail_idx) = tail_packed.indices.first() {
            let omitted = first_tail_idx.saturating_sub(first_err_idx + 1);
            let sep = if omitted > 0 {
                format!("\n{}\n", format_omitted_lines_marker(omitted, true))
            } else {
                "\n".to_owned()
            };
            let avail_for_first = limit
                .saturating_sub(utf16_len(&tail_packed.text))
                .saturating_sub(sep.len());
            if avail_for_first >= 24 {
                let first_line = lines.get(first_err_idx).map_or("", String::as_str);
                let first_rendered =
                    compact_single_oversized_error_line(first_line, first_err_idx, avail_for_first);
                let combined_result = format!("{first_rendered}{sep}{}", tail_packed.text);
                return cap_utf16(combined_result, limit);
            }
        }
        if let Some(&last_idx) = remaining_candidates.last() {
            let omitted = last_idx.saturating_sub(first_err_idx + 1);
            let sep = if omitted > 0 {
                format!("\n{}\n", format_omitted_lines_marker(omitted, true))
            } else {
                "\n... [truncated: folded middle] ...\n".to_owned()
            };
            let avail = limit.saturating_sub(sep.len());
            if avail >= 24 {
                let head_share = 10.max(avail.saturating_mul(28) / 100);
                let tail_share = 14.max(avail.saturating_sub(head_share));
                let first_line = lines.get(first_err_idx).map_or("", String::as_str);
                let last_line = lines.get(last_idx).map_or("", String::as_str);
                let head_part = format!(
                    "{}...",
                    slice_safe_chars(first_line, 1.max(head_share.saturating_sub(3)))
                );
                let tail_part = format!(
                    "...{}",
                    slice_safe_chars_tail(last_line, 1.max(tail_share.saturating_sub(3)))
                );
                let combined_result = format!("{head_part}{sep}{tail_part}");
                return cap_utf16(combined_result, limit);
            }
        }
        if !tail_only.text.is_empty() {
            return tail_only.text;
        }
        let first_line = lines.get(first_err_idx).map_or("", String::as_str);
        return compact_single_oversized_error_line(first_line, first_err_idx, limit);
    }

    let head_text = render_selected_indices(lines, &head_indices, true, true);
    let head_text_len = utf16_len(&head_text);
    let head_last_idx = head_indices.last().copied().unwrap_or(first_err_idx);
    let remaining_candidates: Vec<usize> = candidate_indices
        .iter()
        .copied()
        .filter(|&idx| idx > head_last_idx)
        .collect();
    let tail_budget = limit
        .saturating_sub(head_text_len)
        .saturating_sub(max_sep_len);
    let tail_packed = pack_tail_indices(lines, &remaining_candidates, tail_budget, false, true);

    if let Some(&first_tail_idx) = tail_packed.indices.first() {
        let omitted = first_tail_idx.saturating_sub(head_last_idx + 1);
        let sep = if omitted > 0 {
            format!("\n{}\n", format_omitted_lines_marker(omitted, true))
        } else {
            "\n".to_owned()
        };
        let combined_result = format!("{head_text}{sep}{}", tail_packed.text);
        return cap_utf16(combined_result, limit);
    }

    if let Some(&last_idx) = remaining_candidates.last()
        && tail_budget > 6
    {
        let omitted = last_idx.saturating_sub(head_last_idx + 1);
        let sep = if omitted > 0 {
            format!("\n{}\n", format_omitted_lines_marker(omitted, true))
        } else {
            "\n".to_owned()
        };
        let avail_tail = limit
            .saturating_sub(head_text_len)
            .saturating_sub(sep.len());
        if avail_tail > 3 {
            let last_line = lines.get(last_idx).map_or("", String::as_str);
            let tail_slice = format!("...{}", slice_safe_chars_tail(last_line, avail_tail - 3));
            let combined_result = format!("{head_text}{sep}{tail_slice}");
            return cap_utf16(combined_result, limit);
        }
    }

    cap_utf16(head_text, limit)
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

fn is_invocation_banner_line(inner: &str) -> bool {
    re_is_match(&INVOCATION_BANNER_LINE_PATTERN, inner)
}

fn is_individual_test_case_line(inner: &str) -> bool {
    if re_is_match(&INDIVIDUAL_TEST_LINE_PATTERN, inner)
        || re_is_match(&SOURCE_FILE_PROGRESS_PATTERN, inner)
        || re_is_match(&PYTEST_VERBOSE_PASS_PATTERN, inner)
        || re_is_match(&CHECKMARK_TEST_FILE_LINE_PATTERN, inner)
    {
        return true;
    }
    if re_is_match(&CHECKMARK_PREFIX_RE, inner) {
        return !re_is_match(&CHECKMARK_SUMMARY_ALLOW_PATTERN, inner);
    }
    false
}

fn format_node_test_summary_fields(fields: &HashMap<String, String>) -> String {
    let mut parts: Vec<String> = Vec::new();
    for key in ["tests", "pass", "fail"] {
        if let Some(val) = fields.get(key) {
            parts.push(format!("{key} {val}"));
        }
    }
    for key in ["skipped", "cancelled", "todo"] {
        if let Some(val) = fields.get(key)
            && val != "0"
        {
            parts.push(format!("{key} {val}"));
        }
    }
    parts.join(" | ")
}

fn collapse_node_test_summary_blocks(lines: &[&str]) -> Vec<PassSummaryCandidate> {
    let mut out: Vec<PassSummaryCandidate> = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let Some(&line) = lines.get(i) else {
            break;
        };
        let (prefix, inner) = strip_monorepo_prefix(line);
        let first_match = NODE_TEST_SUMMARY_LINE_PATTERN
            .as_ref()
            .and_then(|re| re.captures(inner));
        if first_match.is_none() {
            out.push(PassSummaryCandidate {
                text: line.to_owned(),
                is_node_test_summary: false,
            });
            i += 1;
            continue;
        }

        let block_start = i;
        let mut fields: HashMap<String, String> = HashMap::new();
        while i < lines.len() {
            let Some(&cur) = lines.get(i) else {
                break;
            };
            let (cur_prefix, cur_inner) = strip_monorepo_prefix(cur);
            if cur_prefix != prefix {
                break;
            }
            let Some(caps) = NODE_TEST_SUMMARY_LINE_PATTERN
                .as_ref()
                .and_then(|re| re.captures(cur_inner))
            else {
                break;
            };
            let Some(key_m) = caps.get(1) else {
                break;
            };
            let Some(val_m) = caps.get(2) else {
                break;
            };
            let key = key_m.as_str().to_owned();
            if fields.contains_key(&key) {
                break;
            }
            fields.insert(key, js_trim(val_m.as_str()).to_owned());
            i += 1;
        }

        if fields.contains_key("tests")
            && (fields.contains_key("pass") || fields.contains_key("fail"))
        {
            let formatted = format_node_test_summary_fields(&fields);
            out.push(PassSummaryCandidate {
                text: if prefix.is_empty() {
                    formatted
                } else {
                    format!("{prefix}{formatted}")
                },
                is_node_test_summary: true,
            });
        } else {
            for &raw_line in lines.get(block_start..i).unwrap_or(&[]) {
                out.push(PassSummaryCandidate {
                    text: raw_line.to_owned(),
                    is_node_test_summary: false,
                });
            }
        }
    }

    out
}

fn clean_pass_summary_line(inner: &str) -> &str {
    let bytes = inner.as_bytes();
    let mut start = 0usize;
    while bytes.get(start) == Some(&b'=') {
        start += 1;
    }
    let mut end = bytes.len();
    while end > start && bytes.get(end - 1) == Some(&b'=') {
        end -= 1;
    }
    if start < 3 {
        start = 0;
    }
    if bytes.len() - end < 3 {
        end = bytes.len();
    }
    let trimmed = js_trim(inner.get(start..end).unwrap_or(inner));
    if trimmed.is_empty() { inner } else { trimmed }
}

fn has_nonzero_warnings_count(text: &str) -> bool {
    let bytes = text.as_bytes();
    let Some(re) = NONZERO_WARNINGS_COUNT_RE.as_ref() else {
        return false;
    };
    re.find_iter(text)
        .any(|m| m.start() == 0 || !matches!(bytes.get(m.start() - 1), Some(b':' | b'0'..=b'9')))
}

fn extract_exit_zero_signals(lines: &[&str], summary_text: &str) -> Option<String> {
    let mut zero_tests_detected = false;
    let mut positive_tests_passed = false;
    let mut hidden_skipped_count = 0usize;
    let mut warning_lines: Vec<&str> = Vec::new();

    for &line in lines {
        let (_, inner) = strip_monorepo_prefix(line);
        if is_invocation_banner_line(inner) || re_is_match(&EXIT0_TEST_HEADER_LINE_PATTERN, inner) {
            continue;
        }
        if is_unambiguous_test_pass_line(inner)
            && !re_is_match(&CHECKMARK_SUMMARY_ALLOW_PATTERN, inner)
        {
            if re_is_match(&ZERO_TESTS_RAN_PATTERN, inner) {
                zero_tests_detected = true;
            } else if re_is_match(&INDIVIDUAL_PASS_PROOF_RE, inner) {
                positive_tests_passed = true;
            }
            continue;
        }

        if re_is_match(&POSITIVE_TESTS_PASSED_PATTERN, inner) {
            positive_tests_passed = true;
        }
        if re_is_match(&ZERO_TESTS_RAN_PATTERN, inner) {
            zero_tests_detected = true;
        }
        if let Some(re) = NONZERO_SKIPPED_PATTERN.as_ref() {
            for caps in re.captures_iter(inner) {
                if let Some(n) = caps
                    .get(1)
                    .or_else(|| caps.get(2))
                    .and_then(|m| m.as_str().parse::<usize>().ok())
                {
                    // Scope is not established across repeated summary lines; keep a
                    // conservative maximum instead of double-counting the same skipped tests.
                    hidden_skipped_count = hidden_skipped_count.max(n);
                }
            }
        }
        if re_is_match(&EXIT0_WARNING_LINE_PATTERN, inner)
            && !re_is_match(&ZERO_WARNINGS_LINE_PATTERN, inner)
        {
            warning_lines.push(line);
        }
    }

    let visible_summary_prefix = if utf16_len(summary_text) > 240 {
        slice_safe_chars(summary_text, 240)
    } else {
        summary_text
    };
    let mut notes: Vec<String> = Vec::new();
    if zero_tests_detected && !positive_tests_passed {
        notes.push("WARNING: 0 tests ran!".to_owned());
    }
    if hidden_skipped_count > 0 && !re_is_match(&SKIPPED_WORD_RE, visible_summary_prefix) {
        notes.push(format!("{hidden_skipped_count} skipped"));
    }
    if let Some(&first_warn) = warning_lines.first()
        && !has_nonzero_warnings_count(visible_summary_prefix)
        && !(warning_lines.len() == 1
            && re_is_match(&EXIT0_WARNING_LINE_PATTERN, visible_summary_prefix))
    {
        let sample = if utf16_len(first_warn) > 96 {
            format!("{}...", slice_safe_chars(first_warn, 93))
        } else {
            first_warn.to_owned()
        };
        let suffix = if warning_lines.len() == 1 { "" } else { "s" };
        notes.push(format!(
            "{} warning{suffix} (e.g. {sample})",
            warning_lines.len()
        ));
    }

    if notes.is_empty() {
        None
    } else {
        Some(notes.join("; "))
    }
}

struct SummarizedPass {
    kind: PreparedOutputKind,
    body_text: String,
    pass_base_text: Option<String>,
    pass_signals: Option<String>,
}

fn finalize_pass_summary(lines: &[&str], base_summary: String) -> SummarizedPass {
    if let Some(signals) = extract_exit_zero_signals(lines, &base_summary) {
        SummarizedPass {
            kind: PreparedOutputKind::PassSummary,
            body_text: format!("{base_summary} [{signals}]"),
            pass_base_text: Some(base_summary),
            pass_signals: Some(signals),
        }
    } else {
        SummarizedPass {
            kind: PreparedOutputKind::PassSummary,
            body_text: base_summary,
            pass_base_text: None,
            pass_signals: None,
        }
    }
}

fn summarize_passing_output(combined: &str) -> SummarizedPass {
    let lines: Vec<&str> = combined
        .split('\n')
        .map(js_trim)
        .filter(|l| !l.is_empty())
        .collect();
    if lines.is_empty() {
        return SummarizedPass {
            kind: PreparedOutputKind::PassEmpty,
            body_text: "OK".to_owned(),
            pass_base_text: None,
            pass_signals: None,
        };
    }

    let non_banner_lines: Vec<&str> = lines
        .iter()
        .copied()
        .filter(|l| !is_invocation_banner_line(strip_monorepo_prefix(l).1))
        .collect();
    if non_banner_lines.is_empty() {
        let base = if lines.len() <= 2 {
            lines.join(" | ")
        } else {
            lines.last().copied().unwrap_or("").to_owned()
        };
        return finalize_pass_summary(&lines, base);
    }

    let candidates = collapse_node_test_summary_blocks(&non_banner_lines);
    let summary_entries: Vec<&PassSummaryCandidate> = candidates
        .iter()
        .filter(|c| {
            if c.is_node_test_summary {
                return true;
            }
            let (_, inner) = strip_monorepo_prefix(&c.text);
            !re_is_match(&TIMING_BREAKDOWN_LINE_PATTERN, inner)
                && !is_individual_test_case_line(inner)
                && is_summary_line(inner)
        })
        .collect();

    if let Some(&last) = summary_entries.last() {
        if last.is_node_test_summary {
            let prev = if summary_entries.len() >= 2 {
                summary_entries.get(summary_entries.len() - 2).copied()
            } else {
                None
            };
            let base = if let Some(p) = prev
                && p.is_node_test_summary
            {
                format!("{} | {}", p.text, last.text)
            } else {
                last.text.clone()
            };
            return finalize_pass_summary(&lines, base);
        }
        let start = summary_entries.len().saturating_sub(2);
        let picked: Vec<String> = summary_entries
            .get(start..)
            .unwrap_or(&[])
            .iter()
            .map(|entry| {
                let (prefix, inner) = strip_monorepo_prefix(&entry.text);
                let cleaned = clean_pass_summary_line(inner);
                if prefix.is_empty() {
                    cleaned.to_owned()
                } else {
                    format!("{prefix}{cleaned}")
                }
            })
            .collect();
        return finalize_pass_summary(&lines, picked.join(" | "));
    }

    let base = if candidates.len() <= 2 {
        candidates
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<&str>>()
            .join(" | ")
    } else {
        candidates.last().map_or("", |c| c.text.as_str()).to_owned()
    };
    finalize_pass_summary(&lines, base)
}

fn get_tail_lines(text: &str, count: usize) -> String {
    if text.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = text.split('\n').collect();
    let start = lines.len().saturating_sub(count);
    lines.get(start..).unwrap_or(&[]).join("\n")
}

/// Normalize, classify, and fold command output prior to budget rendering.
/// (`params.max_chars` is ignored here and applied by [`render_prepared_compact_command_output`].)
pub fn prepare_compact_command_output(
    params: &FormatCompactCommandOutputParams,
) -> PreparedCompactCommandOutput {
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
        PreparedOutputKind::PassSummary => {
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

static TEMPLATE_TS_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?-u:\b)\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:?\d{2})?(?-u:\b)|(?-u:\b)\d{2}:\d{2}:\d{2}(?:\.\d+)?(?-u:\b)").ok()
});
static TEMPLATE_UUID_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\b)[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}(?-u:\b)")
        .ok()
});
static TEMPLATE_HEX_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i-u:\b)0x[0-9a-f]+(?-u:\b)|(?i-u:\b)[0-9a-f]{8,}(?-u:\b)").ok()
});
static TEMPLATE_DUR_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)\d+(?:\.\d+)?(?:ns|us|µs|ms|s|m)(?-u:\b)").ok());
static TEMPLATE_NUM_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)\d+(?:\.\d+)*(?-u:\b)").ok());
static TEMPLATE_SOURCE_PATH_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?:^|[\s(\[])[^\s:\[\]()]+:\d+(?::\d+)?(?:\b|:|\s|$)").ok());

fn normalize_log_template(line: &str) -> String {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let s1 = TEMPLATE_TS_RE
        .as_ref()
        .map_or(Cow::Borrowed(trimmed), |r| r.replace_all(trimmed, "<TS>"));
    let s2 = TEMPLATE_UUID_RE
        .as_ref()
        .map_or(Cow::Borrowed(s1.as_ref()), |r| r.replace_all(&s1, "<UUID>"));
    let s3 = TEMPLATE_HEX_RE
        .as_ref()
        .map_or(Cow::Borrowed(s2.as_ref()), |r| r.replace_all(&s2, "<HEX>"));
    let s4 = TEMPLATE_DUR_RE
        .as_ref()
        .map_or(Cow::Borrowed(s3.as_ref()), |r| r.replace_all(&s3, "<DUR>"));
    match TEMPLATE_NUM_RE.as_ref() {
        Some(r) => r.replace_all(&s4, "<NUM>").into_owned(),
        None => s4.into_owned(),
    }
}

fn is_protected_from_template_fold(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return true;
    }
    if trimmed.starts_with("... (collapsed ")
        || trimmed.starts_with("... (folded ")
        || trimmed.starts_with("... [truncated")
    {
        return true;
    }
    is_root_cause_header_line(trimmed)
        || re_is_match(&TEMPLATE_SOURCE_PATH_RE, trimmed)
        || re_is_match(&ERROR_LINE_MAIN_RE, trimmed)
}

/// Linear repetitive log template folder: normalizes volatile tokens (`<TS>`, `<UUID>`, `<HEX>`,
/// `<DUR>`, `<NUM>`) and folds repeating 2..=6-line blocks (>= 3 reps) and >= 4-line runs while
/// preserving root causes, `file:line` diagnostics, protected tail lines, and never expanding length.
#[must_use]
pub fn fold_repetitive_log_templates(lines: Vec<String>) -> (Vec<String>, usize) {
    const MIN_BLOCK_PERIOD: usize = 2;
    const MAX_BLOCK_PERIOD: usize = 6;
    const MIN_BLOCK_REPS: usize = 3;
    const MIN_SINGLE_RUN: usize = 4;
    const MAX_SCAN_LINES: usize = 20_000;

    if lines.len() <= PROTECTED_TAIL_LINES + MIN_SINGLE_RUN || lines.len() > MAX_SCAN_LINES {
        return (lines, 0);
    }
    let fold_end = lines.len().saturating_sub(PROTECTED_TAIL_LINES);
    let templates: Vec<Option<String>> = lines
        .iter()
        .take(fold_end)
        .map(|l| (!is_protected_from_template_fold(l)).then(|| normalize_log_template(l)))
        .collect();

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut folded_count = 0usize;
    let mut i = 0usize;
    while i < fold_end {
        let Some(cur_tpl) = templates.get(i).and_then(Option::as_deref) else {
            if let Some(line) = lines.get(i) {
                out.push(line.clone());
            }
            i += 1;
            continue;
        };

        // 1. Check repeating single-line template run (>= 4 consecutive matching lines).
        let mut single_end = i + 1;
        while single_end < fold_end
            && templates
                .get(single_end)
                .and_then(Option::as_deref)
                .is_some_and(|t| t == cur_tpl)
        {
            single_end += 1;
        }
        let run_len = single_end - i;
        if run_len >= MIN_SINGLE_RUN {
            let omitted = run_len - 1;
            let first_line = lines.get(i).map_or("", String::as_str);
            let marker = format!("... (folded {omitted} similar lines)");
            let orig_bytes: usize = lines
                .get(i..single_end)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            if first_line.len() + 1 + marker.len() + 1 < orig_bytes {
                out.push(first_line.to_owned());
                out.push(marker);
                folded_count += omitted;
                i = single_end;
                continue;
            }
        }

        // 2. Check repeating multi-line block (period 2..=6, >= 3 consecutive reps).
        let mut matched_block: Option<(usize, usize)> = None;
        for period in MIN_BLOCK_PERIOD..=MAX_BLOCK_PERIOD {
            if i + period * MIN_BLOCK_REPS > fold_end {
                break;
            }
            let block_valid =
                (0..period).all(|k| templates.get(i + k).and_then(Option::as_ref).is_some());
            if !block_valid {
                continue;
            }
            let mut reps = 1usize;
            while i + (reps + 1) * period <= fold_end {
                let matches_next = (0..period).all(|k| {
                    templates.get(i + k).and_then(Option::as_ref)
                        == templates
                            .get(i + reps * period + k)
                            .and_then(Option::as_ref)
                });
                if !matches_next {
                    break;
                }
                reps += 1;
            }
            if reps >= MIN_BLOCK_REPS {
                matched_block = Some((period, reps));
                break;
            }
        }
        if let Some((period, reps)) = matched_block {
            let total_lines = period * reps;
            let omitted_lines = total_lines - period;
            let marker = format!(
                "... (folded {} repeated {period}-line blocks; {omitted_lines} lines)",
                reps - 1
            );
            let first_bytes: usize = lines
                .get(i..i + period)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            let orig_bytes: usize = lines
                .get(i..i + total_lines)
                .unwrap_or(&[])
                .iter()
                .map(|l| l.len() + 1)
                .sum();
            if first_bytes + marker.len() + 1 < orig_bytes {
                out.extend_from_slice(lines.get(i..i + period).unwrap_or(&[]));
                out.push(marker);
                folded_count += omitted_lines;
                i += total_lines;
                continue;
            }
        }

        if let Some(line) = lines.get(i) {
            out.push(line.clone());
        }
        i += 1;
    }

    if folded_count == 0 {
        return (lines, 0);
    }
    out.extend_from_slice(lines.get(fold_end..).unwrap_or(&[]));
    (out, folded_count)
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
