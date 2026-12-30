# agy-fast routing

Batch independent calls. Glob unknown paths before reading.

- 2-20 searches/git: `batch_search {queries: [{type: bm25|impact|symbol|text|regex|glob|fuzzy|related|git, pattern, path?, glob?}]}`.
- Batch `read_slices {lineRanges:["a:1-8","b:1-5"],delta:true}` or `{symbols:["path::name"]}`. Reuse unchanged spans. >150 total lines: parallel `read_file`. Large files: `quick_outline {paths,mode:"skeleton"}` first.
- 2+ hunks: `apply_edits {"edits":[{"path":"a","hunks":[{"target":"old","replacement":"new"}]},{"path":"b","create":"text"}]}` (atomic default; `bestEffort: true` partial independent edits only). `call_mcp_tool`/string schema: `edits`/`slices` as JSON array string, e.g. `"[{\"path\":\"b\",\"create\":\"text\"}]"`. Unique target/bounds; `verify`: cmd or omit.
- 2-12 checks: `run_checks {commands: [{command}]}` (`<=45s`, no servers).

Abs `cwd`. Use `mcp_agy-fast_fast_<tool>` or `call_mcp_tool` (`ServerName:"agy-fast_fast", ToolName:"read_slices", Arguments: {…}`). Never open schema files.

MCP unavailable and CLI allowed? `agy-fast-mcp --cli search --glob "*.rs" --bm25 "q" --git "status --short"`, `agy-fast-mcp --cli pack "q"`, `outline --skeleton a b`, `edit --stdin`, `check "c1" "c2"`.

- Use startup snapshot, not `ls`/`git status`.
- Collapsed edits (`[]`/`true`/`null`): `edit_file`, never retry.
- Never write in Plan Mode; mode/model switches drop cache.
- At 180k, delegate image audits, suggest `/compact`.
