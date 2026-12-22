# agy-fast tool routing

`read_file` is local and free. Each MCP, edit or shell call costs a model turn and can wait seconds for review, so batch the work of one turn into one call:

- 2-20 searches or git reads: `batch_search {queries: [{type: text|regex|glob|fuzzy|symbol|related|git, pattern, path?, glob?, contextLines?, enclosing?}]}`
- 1-2 small files: `read_file` in parallel. Unknown length, `>800` lines or 3+ files: `quick_outline {paths, mode: "skeleton"}`, then `read_file` with a line range. Symbol bodies: `read_slices {symbols: ["path::name"]}`
- 2+ hunks or files: `apply_edits {edits: [{path, hunks: [{target, replacement, replaceAll?}]} | {path, create}], verify?}`. Copy `target` from a fresh read, unique in the file.
- 2-12 checks: `run_checks {commands: [{command}]}`. Each `<=45s`, no servers.

Call `mcp_agy-fast_fast_<tool>`, or `call_mcp_tool` with `ServerName: "agy-fast_fast"` and an absolute `cwd`. Never open its schema files.

Tools missing or disabled? Run the batch in the shell, without `--help` first: `agy-fast-mcp --cli search --path src --text foo --symbol Bar --git "status --short"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use the startup snapshot instead of `ls` and `git status`.
- If `edits` arrives as `[]`, `true` or `null`, do not retry: use `edit_file`.
- Never write in Plan Mode. A model or mode switch drops the prompt cache.
- Past 150k tokens, give image audits to a subagent and suggest `/compact`.
