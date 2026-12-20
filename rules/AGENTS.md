# agy-fast Tool Routing & Latency Hygiene Rules

Built-in `read_file` is locally allowlisted (0 cloud review, ~7ms, 46 KB / 800 lines). MCP tools, edits, and shell commands get serial cloud review (~1.1-1.5s), so batch N ops into 1 `agy-fast_fast` call to cut review count to `1/N`.

## Route

| Task | Preferred Tool |
| :--- | :--- |
| `1-2` known-small files `<=800` lines (cap `<=3`, no blind fan-out) | Built-in `read_file` (parallel, whole file) |
| Known ranges (4-8 scattered) or `>800`-line sections | `read_file` with `StartLine`/`EndLine` (`<=200` pinpoint, 400-800 contiguous) |
| Unknown-length, `>800` lines, or `>=3` files (prefer 5-8, max 40) | `quick_outline` (`mode: "skeleton"`) or `batch_search` first, then ranged `read_file` (`read_slices` for `symbols` or `<=120`-line slices) |
| `>=2` `text`/`regex`/`symbol`/`related`/`glob`/`fuzzy`/read-only `git` queries | `batch_search` (pack all same-turn queries; `<=8.8 KB`) |
| `>=2` hunks in 1 file, `>=2` files, or edit + inline `verify` | `apply_edits` (`bestEffort: true` for `>=3` files; omit bounds on unique blocks) |
| `>=2` independent checks, builds, or lints (or 1 cmd emitting `>10 KB` noise) | `run_checks` (`outputMode: "compact"` default) |

## Rules

1. **Direct call, `toolSummary`, `cwd`.** Use `mcp_agy-fast_fast_*` when eager, else `call_mcp_tool` (`ServerName: "agy-fast_fast"`; never read `mcp/agy-fast_fast/*.json`). If MCP tools are unavailable or `not enabled`, switch immediately to `agy-fast-mcp --cli` without retrying. Pass a brief `toolSummary` and explicit `cwd`; avoid 2 parallel calls to the same tool.
2. **No blind reads, no `batch=1`.** Read the `SessionStart` snapshot before `ls`/`git status`. Outline or search before dumping unknown-length files. Pack `>=2` queries into `batch_search`; start broad scans with `files_with_matches`/`count`. Read `Full output saved:` spill paths with ranged `read_file` or `batch_search`.
3. **Image hygiene.** 1-2 screenshots are fine under 150k tokens. Past 150k tokens or on bulk image audits, delegate to a subagent returning text-only findings (avoids a 3-7x TTFT cliff).
4. **Context, cache, SSE.** Keep subagent reports concise and checks fast (`<=45s`; no servers/watchers; defer `>60s` suites). `run_checks` sets `CI=1`; override with empty `CI=`: `CI= <cmd>` or `set "CI=" && <cmd>`. Avoid mid-session model/effort/Plan-Mode toggles and solo `update_steps` turns. Split large writes (~4-6k output tokens/turn) to stay under 120s SSE drops. Past ~150k-250k tokens, suggest `/compact` or a fresh session.
5. **Batched edits.** Never write in Plan Mode; writes stay inside `cwd`. Omit `startLine`/`endLine` on unique targets. On nested-arg corruption (`boolean`/`null` or empty `edits`), do not retry; fall back to parallel `edit_file`/`write_file`.
6. **Subagents & swarm.** Workers lack MCP, rules, and `SessionStart`. Brief them on image delegation, outline/search first, and `agy-fast-mcp --cli ...` (`--cli --help`; modifiers precede query): `check --compact "c1" "c2"`, `search --path src --text "foo" --git "status --short"`, `outline a.ts b.ts`, `edit --best-effort --from-file edits.json`.

## Schemas

Full schemas come from MCP `tools/list` (including lazy mode). Core shapes (all accept optional `cwd`; `maxChars` up to 8,800):

- `batch_search`: `{queries: [{type: "text"|"regex"|"glob"|"fuzzy"|"git"|"symbol"|"related", pattern, ...}]}` (1-20)
- `apply_edits`: `{edits: [{path, create? XOR hunks?: [{target, replacement, startLine?, endLine?, replaceAll?}], overwrite?}], dryRun?, bestEffort?, diff?, verify?}` (1-50; on string-mode hosts CLI 1.5.0-1.5.7 pass `edits` as a JSON array string)
- `quick_outline`: `{paths, mode?: "outline"|"skeleton"}` (1-40)
- `read_slices`: `{lineRanges?, symbols?, outlines?, slices?: [{path, ranges: [[s, e]]}]}`
- `run_checks`: `{commands: [{command, name?, cwd?, timeoutSec?}], outputMode?: "compact"|"full", failFast?, concurrency?}` (1-12)

> Overrides: `rules/AGENTS.local.md` with `---\ntrigger: always_on\n---` frontmatter (gitignored, preserved on updates).
