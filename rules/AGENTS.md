# agy-fast tool routing

Read only needed lines. Batch each turn's calls.

- 2-20 searches/git reads: `batch_search {queries: [{type: text|regex|glob|fuzzy|symbol|related|bm25|impact|git, pattern, path?, glob?, dedup?, groupNoisy?, enclosing?}]}`
- 1-2 small files: parallel `read_file`. 3+/large: `quick_outline {paths, mode: "skeleton"}`, ranged `read_file`; bodies/ranges/pack: `read_slices {symbols: ["path::name"], lineRanges: ["path:s-e"], delta?}` or `{pack: {query}}`.
- 2+ hunks: `apply_edits {"edits":[{"path":"a","hunks":[{"target":"old","replacement":"new"}]},{"path":"b","create":"text"}]}`. String schema only: pass `edits` or `slices` as a JSON array string, e.g. `"[{\"path\":\"b\",\"create\":\"text\"}]"`. Copy unique `target`.
- 2-12 checks: `run_checks {commands: [{command}]}`. Each `<=45s`, no servers.

Call `mcp_agy-fast_fast_<tool>`, or `call_mcp_tool` with `ServerName: "agy-fast_fast"` and an absolute `cwd`. Never open its schema files.

No tools? Skip `--help`: `agy-fast-mcp --cli search --path src --text foo --bm25 "q" --impact @changed --git "status --short"`, `agy-fast-mcp --cli pack "q"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use the startup snapshot, not `ls` or `git status`.
- If `edits` arrives as `[]`, `true` or `null`, do not retry: use `edit_file`.
- Never write in Plan Mode; mode/model switches drop prompt cache.
- Past 150k tokens, delegate image audits and suggest `/compact`.
