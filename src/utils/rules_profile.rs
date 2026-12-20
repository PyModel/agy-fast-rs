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
        "# agy-fast Compact Rules",
        COMPACT_RULES_MARKER,
        "",
        "Every extra round-trip replays context and adds ~1.1-1.5s cloud review per MCP/edit/shell call (`read_file` is local, ~7ms, 46 KB/800 lines). Minimize turns, batch work, keep outputs tight.",
        "",
        "## 1. Parallelism & Hygiene",
        "- **Parallelize & reuse snapshot**: Issue independent reads/searches/checks in one turn. Reuse `[agy-fast startup snapshot]` instead of `ls`/`git status`. Merge shell probes into one compound or inline heredoc `run_command` (no write-then-run).",
        "- **Avoid spills & empty turns**: Print counts/failure summaries (`git status --short && git diff --stat`). Read `Full output saved:` spill paths via ranged `read_file`/`batch_search`. Piggyback `update_steps` on real tool calls (never solo turns) and stop once checks pass.",
        "",
        "## 2. `agy-fast` Routing (8800B cap)",
        "Call `mcp_agy-fast_fast_*` directly with brief `toolSummary` when eager (or `call_mcp_tool` with `ServerName: \"agy-fast_fast\"` when lazy; never read `mcp/agy-fast_fast/*.json`; if MCP tools are disabled/unavailable, use `agy-fast-mcp --cli`). Pass abs `cwd`; avoid 2 parallel calls to the same tool:",
        "- **`batch_search`**: Pack `>=2` text/regex/symbol/related/glob/fuzzy/read-only git queries. Use `files_with_matches`/`count` for broad scans, `type: \"symbol\"` (`enclosing: true` for defs), `type: \"related\"` for importers/tests.",
        "- **`quick_outline` + `read_file`**: Known-small `<=800`-line files (cap `<=3`, no `glob` fan-out) -> parallel whole `read_file`. Unknown/`>800`-line/`>=3` files -> `quick_outline(mode: \"skeleton\")` or `batch_search` first, then ranged `read_file` (`<=200` pinpoint, `400-800` contiguous; no re-reads). `read_slices` only for `symbols` or `<=120`-line slices.",
        "- **`apply_edits`**: Pack `>=2` files, `>=2` hunks, or edit + `<=45s` `verify`. **Omit `startLine`/`endLine` on unique targets** (bounds only for duplicates). `bestEffort: true` for `>=3` files; skip in Plan Mode; 1 small edit -> `edit_file`. On nested corruption (`boolean`/`null`/empty `edits`), **do NOT retry**—fall back to `edit_file`/`write_file`.",
        "- **`run_checks`**: Pack `>=2` independent non-interactive checks (`outputMode: \"compact\"`, `CI=1`, `<=45s`; `outputMode: \"full\"` only for exit-0 warnings). Single cmds / stdout probes -> `run_command`.",
        "",
        "## 3. Images & Subagents",
        "- **`>150k` / bulk images**: Delegate image audits to a subagent returning text-only findings.",
        "- **Subagents / Swarm (no MCP/rules)**: Brief with `agy-fast-mcp --cli` (never MCP names alone; modifiers precede query): `--cli outline --skeleton`, `--cli search --path <dir> --text`, `--cli slice`, `--cli edit --best-effort --from-file|--stdin`, `--cli check --compact|--full`.",
        "",
        "> Personal overrides: `rules/AGENTS.local.md` (`---\\ntrigger: always_on\\n---`, preserved on updates).",
        "",
    ]
    .join("\n")
}
