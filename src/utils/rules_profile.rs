//! Port of `src/utils/rules-profile.ts` (exact pure-Rust mirror of gated `rules-profile-rs`).

use crate::utils::utf16::js_trim;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RulesProfile {
    Default,
    Compact,
}

impl RulesProfile {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Compact => "compact",
        }
    }
}

pub const COMPACT_RULES_MARKER: &str = "<!-- agy-fast:rules-profile=compact -->";

pub fn parse_rules_profile(raw: Option<&str>) -> Option<RulesProfile> {
    let s = raw?;
    match js_trim(s).to_lowercase().as_str() {
        "default" => Some(RulesProfile::Default),
        "compact" => Some(RulesProfile::Compact),
        _ => None,
    }
}

pub fn detect_installed_rules_profile(content: Option<&str>) -> RulesProfile {
    if content.is_some_and(|s| s.contains(COMPACT_RULES_MARKER)) {
        RulesProfile::Compact
    } else {
        RulesProfile::Default
    }
}

pub fn render_compact_plugin_rules() -> String {
    [
        "# agy-fast tool routing",
        COMPACT_RULES_MARKER,
        "",
        "Read only lines that you need. Each MCP, edit or shell call costs a model turn and can wait seconds for review, so put the work of one turn into one `mcp_agy-fast_fast_<tool>` call with an absolute `cwd`. If the tool is not listed, use `call_mcp_tool` with `ServerName: \"agy-fast_fast\"`, and never open its schema files.",
        "",
        "- 2+ searches: `batch_search {queries: [{type: text|regex|glob|fuzzy|symbol|related|bm25|impact|git, pattern, path?}]}`",
        "- 3+ or large files: `quick_outline {paths, mode: \"skeleton\"}`, ranged `read_file`; bodies/ranges/pack: `read_slices {symbols, lineRanges, delta?}` or `{pack: {query}}`.",
        "- 2+ hunks: `apply_edits {\"edits\":[{\"path\":\"a\",\"hunks\":[{\"target\":\"old\",\"replacement\":\"new\"}]},{\"path\":\"b\",\"create\":\"text\"}]}`. String schema only: pass `edits` or `slices` as a JSON array string, e.g. `\"[{\\\"path\\\":\\\"b\\\",\\\"create\\\":\\\"text\\\"}]\"`. If `edits` arrives as `[]` or `null`, use `edit_file`.",
        "- 2+ checks: `run_checks {commands: [{command}]}`",
        "",
        "Tools missing: `agy-fast-mcp --cli search --text foo --git \"status --short\"`, `agy-fast-mcp --cli pack \"q\"`, `outline a b`, `check \"c1\" \"c2\"`. Never write in Plan Mode.",
        "",
    ]
    .join("\n")
}
