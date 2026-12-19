# agy-fast Tool Routing & Latency Hygiene Rules

Built-in `read_file` is locally allowlisted (0 cloud review, ~7ms, 46 KB / 800 lines). MCP tools, edits and shell commands get serial cloud review (~1.1-1.5s), so batch N ops into 1 `agy-fast_fast` call to cut review count to `1/N`.

## Route

| Task | Preferred Tool |
| :--- | :--- |
| `1-2` known-small files `<=800` lines (cap `<=3` core files, no blind fan-out) | Built-in `read_file` (parallel, whole file) |
| Known ranges (4-8 scattered) or `>800`-line sections | `read_file` with `StartLine`/`EndLine` (`<=200` pinpoint, 400-800 contiguous) |
| Unknown-length, `>800` lines, or `>=3` files to explore (prefer 5-8 medium/large, max 40) | `quick_outline` (`mode: "skeleton"`) or `batch_search` first, then ranged `read_file` (`read_slices` for `symbols` or `<=120`-line slices) |
| `>=2` `text`/`regex`/`symbol`/`related`/`glob`/`fuzzy`/read-only `git` queries | `batch_search` (pack all same-turn queries; `<=8.8 KB`) |
| `>=2` hunks in 1 file, `>=2` files, or any edit + inline `verify` | `apply_edits` (`bestEffort: true` for `>=3` files; omit bounds on unique blocks) |
| `>=2` independent checks, builds or lints (or 1 command emitting `>10 KB` noise) | `run_checks` (`outputMode: "compact"` default) |

## Rules

1. **Direct call, `toolSummary`, `cwd`.** Use `mcp_agy-fast_fast_*` when eager, else `call_mcp_tool` with `ServerName: "agy-fast_fast"` (never read `mcp/agy-fast_fast/*.json`). Pass a concise `toolSummary` and explicit `cwd`, keep commands scoped to it, and avoid 2 parallel calls to the same tool.
2. **No blind reads, no `batch=1`.** Read the `SessionStart` snapshot before `ls`/`git status`. Outline or search before dumping unknown-length files. Pack `>=2` queries into `batch_search`; start broad scans with `files_with_matches`/`count`. When output says `Full output saved:`, read the spill with ranged `read_file` or `batch_search`.
3. **Image hygiene.** 1-2 UI screenshots are fine below 150k tokens. In `>150k`-token sessions or bulk image audits, delegate to a subagent that returns text-only findings (full image context causes a 3-7x TTFT cliff).
4. **Context, cache, SSE.** Keep subagent reports short; delegate noisy exploration. Keep `verify`/`run_checks` fast (`<=45s`; no servers or watchers; defer `>60s` suites). `run_checks` defaults to `CI=1`; override with an empty `CI=`: `CI= <cmd>` (POSIX) or `set "CI=" && <cmd>` (cmd). Avoid mid-session model, effort or Plan-Mode toggles and solo `update_steps`/`update_focus` turns. Split large writes (~4-6k output tokens per turn) to stay under 120s SSE drops. Past ~150k-250k tokens, suggest `/compact` or a fresh session.
5. **Batched edits.** Never write in Plan Mode. Writes stay inside `cwd` by default. Omit `startLine`/`endLine` on unique blocks. On nested-arg corruption (`boolean`/`null` or empty `edits`), do not retry; fall back to parallel `edit_file`/`write_file`.
6. **Subagent and swarm briefs.** Swarm workers get no MCP, rules or `SessionStart`. Brief every codebase/QA subagent with image delegation, outline/search before reading, and `agy-fast-mcp --cli ...` when MCP is not mounted (`--cli --help`; modifiers precede their query): `check --compact "c1" "c2"`, `search --path src --text "foo" --git "status --short"`, `outline a.ts b.ts`, `edit --best-effort --from-file edits.json`.

## Schemas

Full tool schemas come from MCP `tools/list` (also available in lazy mode from the MCP server). Required argument shapes:

- `batch_search`: `{queries: [{type: "text"|"regex"|"glob"|"fuzzy"|"git"|"symbol"|"related", pattern: string, ...}]}` (1-20 queries)
- `apply_edits`: `{edits: [{path: string, create?: string, hunks?: [{target: string, replacement: string, startLine?: int, endLine?: int, replaceAll?: bool}], overwrite?: bool}]}` (1-50 edits). On hosts with string-mode schema compatibility (Antigravity CLI 1.5.0-1.5.7), pass `edits` as a JSON array string and follow the compatibility notice.
- `quick_outline`: `{paths: [string], mode?: "outline"|"skeleton"}` (1-40 paths)
- `read_slices`: `{lineRanges?: [string], symbols?: [string], outlines?: [string], slices?: [{path: string, ranges: [[int, int]]}]}`
- `run_checks`: `{commands: [{command: string, name?: string, cwd?: string, timeoutSec?: int}], outputMode?: "compact"|"full", failFast?: bool, concurrency?: int}` (1-12 commands)

All tools accept optional `cwd` (absolute path when `roots/list` is unavailable). `maxChars` ranges: `batch_search`/`run_checks` 500-8,800, `quick_outline`/`read_slices` 1,000-8,800; `apply_edits` uses `maxVerifyChars` 300-7,500 and `verifyTimeoutSec` within the shared call budget.

> Overrides: `rules/AGENTS.local.md` with `---\ntrigger: always_on\n---` frontmatter (gitignored, kept on updates).
