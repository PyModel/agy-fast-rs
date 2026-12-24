---
name: verify
description: Build agy-fast-mcp, install it into a throwaway home and drive its CLI and MCP server on test files, without Antigravity or a login. Use to see a change work in the real product, after scripts/check.sh passes.
---

# Verify the binary as a user runs it

Everything below runs in a temporary home and a temporary project. `run` starts each command with an
empty environment, so your own `~/.gemini`, `AGY_FAST_*` settings and installed `agy` are not read
or changed. Run every command from the repository root, in one shell.

## 1. Build and install

```sh
cargo build --locked --bin agy-fast-mcp
export WORK="$(cd "$(mktemp -d)" && pwd -P)"
mkdir -p "$WORK/home" "$WORK/project/src"
printf 'pub fn greet() -> &str {\n    "hello"\n}\n\npub fn part() -> &str {\n    "bye"\n}\n' > "$WORK/project/src/lib.rs"
run() { env -i HOME="$WORK/home" TMPDIR="$WORK" PATH=/usr/bin:/bin AGY_FAST_AUTO_UPDATE=off "$@"; }

run target/debug/agy-fast-mcp install --bin-shim --no-enable --no-acp
FAST="$WORK/home/.local/bin/agy-fast"
run "$FAST" --version          # prints the version from Cargo.toml
run "$FAST" doctor --no-acp; echo "exit=$?"
```

`doctor` must print `MCP server  : OK (5 tools: ...)`, `SessionStart: OK` and
`Bin shims   : agy-fast-mcp=ok, agy-fast=ok`, then `exit=0`.

## 2. Use the CLI

```sh
cd "$WORK/project"
run "$FAST" --cli search --path src --text hello
run "$FAST" --cli outline src/lib.rs
run "$FAST" --cli edit --path src/lib.rs --old '"hello"' --new '"hi"'; echo "exit=$?"
# Must fail: the target is in the file twice.
run "$FAST" --cli edit --path src/lib.rs --old '-> &str' --new '-> String'; echo "exit=$?"
# Must fail: the file is outside the project.
run "$FAST" --cli edit --path ../outside.txt --old a --new b; echo "exit=$?"
cat src/lib.rs
cd - >/dev/null
```

Expected output, in this order:

- `src/lib.rs` with `2:     "hello"`, then the outline with `greet` and `part`.
- `src/lib.rs: updated (1 match)` and `exit=0`.
- `Atomic edit aborted (0 files modified):`, `target matched 2 times (lines: 1, 5)` and `exit=1`.
- `Validation failed (0 files modified):`, `refusing to write outside workspace cwd` and `exit=1`.
- The file with `"hi"` and both `-> &str` unchanged.

## 3. Talk to the MCP server

Antigravity starts the installed copy and sends JSON-RPC on stdin, one message per line.

```sh
cd "$WORK/project"
printf '%s\n' \
  '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"verify","version":"1"}}}' \
  '{"jsonrpc":"2.0","method":"notifications/initialized"}' \
  '{"jsonrpc":"2.0","id":2,"method":"tools/list"}' \
  '{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"batch_search","arguments":{"queries":[{"type":"text","pattern":"bye"}]}}}' \
  | run "$WORK/home/.gemini/config/plugins/agy-fast/bin/agy-fast-mcp" | cut -c1-200
cd - >/dev/null
```

It prints three lines, with `id` 1, 2 and 3. The last one holds `src/lib.rs`, `"bye"` and
`"isError":false`. To exercise your own change, add a `tools/call` line for the tool that you changed.

## 4. Clean up

```sh
rm -rf "${WORK:?}"
```

A run in a real `agy` session needs a login and spends quota. Do it only when the task asks for it:
`./evals/run_live_agy_eval.sh --trials 1 --filter batch-search`.
