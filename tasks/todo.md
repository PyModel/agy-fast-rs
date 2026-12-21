# MCP Visibility in agy CLI Sessions and Lone-Search Reminders

Branch: `fix/cli-mcp-visibility` (from `origin/main` `4fdf38c`).

## Acceptance Criteria

- [x] `S1` `doctor` warns when the skill descriptions in `<gemini>/antigravity-cli/skills` can hide every MCP tool from `agy` CLI sessions (`hostHygiene.cliSkills`, tuning id `cli-skills-hide-mcp`), and when a telemetry source has many session starts and `--cli` calls but hardly any MCP calls (`mcpRarelyUsed`, tuning id `mcp-tools-unused`). `ok` does not change.
- [x] `S2` The routing hook counts a command only when it has exactly one search. A pipeline is one search. `benchmark analyze` keeps its definition.
- [x] `S3` The reminder names only the `--cli` command when the CLI session of the `transcriptPath` has the `S1` condition. Other sessions keep `batch_search` first.
- [x] `S5` `rules/AGENTS.md` no longer says that `agy -p` has no MCP tools.

## Evidence

- Isolated `agy` 1.6.1 homes (`--gemini_dir`), one real `call_mcp_tool` request each. Tools offered: 20 skills / 10.0 KB, 57 / 17.6 KB, 200 / 20.5 KB, 100 / 45.6 KB. Tools missing: 60 / 51.8 KB (also with agy-fast as the only plugin and server), 170 / 54.2 KB, 150 / 69.6 KB, 200 / 91.4 KB, 300 / 124.4 KB, 617 / 225.6 KB. `doctor` gives the matching verdict for each of them.
- The size decides, not the number of skills, so the check measures description bytes.
- Replay of 172 recorded sessions through both hook binaries: 185 reminders before, 76 after.

## Open

- `S4` (candidate) The "1-1.5 s review" figure in the rules needs a timing per permission mode.
- `S6` (candidate) One `session_start` event with `no_payload` needs a log of the hook input.
