# agy-fast tool routing

Read only lines you need. Each MCP, edit or shell call costs a turn and can wait for review, so batch one turn's work into one call:

- 2-20 searches or git reads: `batch_search {queries: [{type: text|regex|glob|fuzzy|symbol|related|bm25|impact|git, pattern, path?, glob?, dedup?, groupNoisy?, enclosing?}]}`
- 1-2 small files: `read_file` in parallel. Large/3+ files: `quick_outline {paths, mode: "skeleton"}`, then ranged `read_file`. Bodies or budgeted context: `read_slices {symbols: ["path::name"], delta?}` or `{pack: {query}}`
- 2+ hunks or files: `apply_edits {edits: [{path, hunks: [{target, replacement, replaceAll?}]} | {path, create}], verify?}`. Copy unique `target` from a fresh read.
- 2-12 checks: `run_checks {commands: [{command}]}`. Each `<=45s`, no servers.

Call `mcp_agy-fast_fast_<tool>`, or `call_mcp_tool` with `ServerName: "agy-fast_fast"` and an absolute `cwd`. Never open its schema files.

Tools missing? Run without `--help`: `agy-fast-mcp --cli search --path src --text foo --bm25 "q" --impact @changed --git "status --short"`, `agy-fast-mcp --cli pack "q"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use the startup snapshot instead of `ls` and `git status`.
- If `edits` arrives as `[]`, `true` or `null`, do not retry: use `edit_file`.
- Never write in Plan Mode. A model or mode switch drops the prompt cache.
- Past 150k tokens, give image audits to a subagent and suggest `/compact`.
