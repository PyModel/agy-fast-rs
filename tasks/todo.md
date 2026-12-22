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

- Interactive mode (`--prompt-interactive`) gives the same results: tools offered with 99 linked skills (32 KB) plus 619 in `config/skills`, missing with 617 linked skills.

## Review Fixes (PR #44)

- [x] `R1` The `--cli`-only reminder keeps a long resolved path in a shorter text before it uses the bare name.
- [x] `R2` `cliSkills.partial` is `true` when an entry or the directory cannot be read, and when the front matter is longer than the 16 KiB prefix.
- Declined: record the reminder only after the skill scan. A stalled disk would then delay every model call; now it can delay at most three calls per conversation.

## Open

- [x] `S4` The "1-1.5 s review" figure was wrong. `agy` 1.6.1 needs 0.40 s for a trivial shell call with automatic approval (n = 10) and 4.73 s with `--mode auto` (n = 11, one session each). The rules now give no number. `evals/measure_docs_benchmarks.sh` and the site still use about 1.3 s.
- [x] `S6` One of 246 `session_start` events had `no_payload`. An empty input gives a valid `{}` and exit 0, so a user sees no fault. The caller is not proven: a session started 0.3 s before, and direct test runs were active at that time.
