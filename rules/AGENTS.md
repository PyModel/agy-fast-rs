# agy-fast tool routing

Batch calls. Read only needed lines.

- 2-20 searches/git: `batch_search {queries: [{type: text|regex|glob|fuzzy|symbol|related|bm25|impact|git, pattern, path?, glob?, dedup?, groupNoisy?, enclosing?}]}`
- 1-2 small files: parallel `read_file`. 3+/large: `quick_outline {paths, mode: "skeleton"}`, ranged `read_file`; bodies/ranges/pack: `read_slices {symbols: ["path::name"], lineRanges: ["path:s-e"], delta?}` or `{pack: {query}}`.
- 2+ hunks: `apply_edits {"edits":[{"path":"a","hunks":[{"target":"old","replacement":"new"}]},{"path":"b","create":"text"}]}`. `call_mcp_tool` or string schema: encode `edits`/`slices` as a JSON array string, e.g. `"[{\"path\":\"b\",\"create\":\"text\"}]"`. Use a unique current target or line bounds. `verify`: command or omit.
- 2-12 checks: `run_checks {commands: [{command}]}`. Each `<=45s`, no servers.

Use existing absolute `cwd`. Call `mcp_agy-fast_fast_<tool>` or `call_mcp_tool` (`ServerName: "agy-fast_fast"`). Never open schema files.

No MCP? `agy-fast-mcp --cli search --path src --text foo --bm25 "q" --impact @changed --git "status --short"`, `agy-fast-mcp --cli pack "q"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use the startup snapshot instead of `ls` or `git status`.
- Collapsed edits (`[]`, `true`, `null`): use `edit_file`, never retry.
- Never write in Plan Mode; mode/model switches drop prompt cache.
- At 150k, delegate image audits and suggest `/compact`.
