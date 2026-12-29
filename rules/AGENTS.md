# agy-fast routing

Batch independent calls in 1 turn; read only needed lines.

- 2-20 searches/git: `batch_search {queries: [{type: bm25|impact|symbol|text|regex|glob|fuzzy|related|git, pattern, path?, glob?}]}` (prefer `bm25`/`impact`/`symbol`).
- Known multi-file ranges >150 lines or 1-2 small files: parallel `read_file`. 3+/large: `quick_outline {paths, mode: "skeleton"}`, ranged `read_file`. Symbols/packs: `read_slices {symbols: ["path::name"], lineRanges, delta?}` or `{pack: {query}}`.
- 2+ hunks: `apply_edits {"edits":[{"path":"a","hunks":[{"target":"old","replacement":"new"}]},{"path":"b","create":"text"}]}` (`bestEffort: true` multi-file). `call_mcp_tool`/string schema: `edits`/`slices` as JSON array string, e.g. `"[{\"path\":\"b\",\"create\":\"text\"}]"`. Unique target/bounds; `verify`: cmd or omit.
- 2-12 checks: `run_checks {commands: [{command}]}` (`<=45s`, no servers).

Existing abs `cwd`. Use `mcp_agy-fast_fast_<tool>` or `call_mcp_tool` (`ServerName: "agy-fast_fast"`); never open schema files.

No MCP? `agy-fast-mcp --cli search --path src --text foo --bm25 "q" --impact @changed --git "status --short"`, `agy-fast-mcp --cli pack "q"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use startup snapshot, not `ls`/`git status`.
- Collapsed edits (`[]`/`true`/`null`): `edit_file`, never retry.
- Never write in Plan Mode; mode/model switches drop cache.
- At 180k, delegate image audits and suggest `/compact`.
