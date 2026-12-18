#!/usr/bin/env bash
set -euo pipefail

# Reversible, atomic cutover helper for the agy-fast pure-Rust standalone binary.
# Usage:
#   ./scripts/cutover.sh             # interactive walkthrough
#   ./scripts/cutover.sh --yes       # non-interactive install + config switch
#   ./scripts/cutover.sh --rollback  # restore *.node.bak configs (back to Node.js)

AUTO_YES=0
ROLLBACK=0
for arg in "$@"; do
  case "$arg" in
    --yes|-y) AUTO_YES=1 ;;
    --rollback) ROLLBACK=1 ;;
    -h|--help)
      sed -n '4,8p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: unknown option: $arg" >&2
      exit 2
      ;;
  esac
done

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
RELEASE_BIN="$REPO_ROOT/target/release/agy-fast-mcp"
LIVE_PLUGIN_DIR="${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast"
LIVE_BIN="$LIVE_PLUGIN_DIR/bin/agy-fast-mcp"

reject_symlink() {
  local path="$1"
  if [[ -L "$path" ]]; then
    echo "ERROR: Refusing to operate on symlink: $path" >&2
    exit 1
  fi
}

validate_no_symlinks() {
  reject_symlink "$LIVE_PLUGIN_DIR"
  reject_symlink "$LIVE_PLUGIN_DIR/bin"
  reject_symlink "$LIVE_PLUGIN_DIR/mcp_config.json"
  reject_symlink "$LIVE_PLUGIN_DIR/hooks.json"
  local bak
  for bak in "$LIVE_PLUGIN_DIR"/*.node.bak; do
    [[ -e "$bak" || -L "$bak" ]] || continue
    reject_symlink "$bak"
  done
}

if [[ "$ROLLBACK" -eq 1 ]]; then
  echo "=== agy-fast Cutover Rollback ==="
  echo "Live plugin dir: $LIVE_PLUGIN_DIR"
  validate_no_symlinks
  restored=0
  for f in mcp_config.json hooks.json; do
    bak="$LIVE_PLUGIN_DIR/$f.node.bak"
    dst="$LIVE_PLUGIN_DIR/$f"
    if [[ -L "$bak" ]]; then
      echo "ERROR: Refusing to restore symlink backup: $bak" >&2
      exit 1
    fi
    if [[ -L "$dst" ]]; then
      echo "ERROR: Refusing to overwrite symlink destination: $dst" >&2
      exit 1
    fi
    if [[ ! -L "$bak" && -f "$bak" ]]; then
      mv -f "$bak" "$dst"
      echo "  [ok] restored $dst from $bak"
      restored=$((restored + 1))
    else
      echo "  [skip] backup not found: $bak"
    fi
  done
  removed=0
  if [[ -d "$LIVE_PLUGIN_DIR/bin" && ! -L "$LIVE_PLUGIN_DIR/bin" ]]; then
    if [[ -d "$LIVE_PLUGIN_DIR/bin/agy-fast" && ! -L "$LIVE_PLUGIN_DIR/bin/agy-fast" ]]; then
      echo "ERROR: Refusing to remove directory: $LIVE_PLUGIN_DIR/bin/agy-fast" >&2
      exit 1
    fi
    if [[ -L "$LIVE_PLUGIN_DIR/bin/agy-fast" || -e "$LIVE_PLUGIN_DIR/bin/agy-fast" ]]; then
      rm -f "$LIVE_PLUGIN_DIR/bin/agy-fast"
      echo "  [ok] removed $LIVE_PLUGIN_DIR/bin/agy-fast"
      removed=$((removed + 1))
    fi
    reject_symlink "$LIVE_BIN"
    if [[ -d "$LIVE_BIN" ]]; then
      echo "ERROR: Refusing to remove directory: $LIVE_BIN" >&2
      exit 1
    fi
    if [[ -f "$LIVE_BIN" ]]; then
      rm -f "$LIVE_BIN"
      echo "  [ok] removed $LIVE_BIN"
      removed=$((removed + 1))
    fi
    rmdir "$LIVE_PLUGIN_DIR/bin" 2>/dev/null || true
  fi
  if [[ "$restored" -eq 0 && "$removed" -eq 0 ]]; then
    echo "Nothing restored."
  else
    echo "Rollback complete. Restart Antigravity to pick up Node.js again."
  fi
  exit 0
fi

echo "=== agy-fast Pure-Rust Cutover Helper ==="
echo "Repo root:       $REPO_ROOT"
echo "Release binary:  $RELEASE_BIN"
echo "Live plugin dir: $LIVE_PLUGIN_DIR"
echo

if [[ ! -f "$RELEASE_BIN" || ! -x "$RELEASE_BIN" ]]; then
  echo "ERROR: Release binary not found or not executable at: $RELEASE_BIN" >&2
  echo "Build it first with:" >&2
  echo "  cargo build --manifest-path \"$REPO_ROOT/Cargo.toml\" --release" >&2
  exit 1
fi

reject_symlink "$LIVE_PLUGIN_DIR"
if [[ ! -d "$LIVE_PLUGIN_DIR" ]]; then
  echo "ERROR: Live plugin directory not found: $LIVE_PLUGIN_DIR" >&2
  exit 1
fi
validate_no_symlinks

confirm() {
  local prompt="$1"
  if [[ "$AUTO_YES" -eq 1 ]]; then
    echo "$prompt [auto-yes]"
    return 0
  fi
  local ans
  read -r -p "$prompt [y/N] " ans
  [[ "${ans:-N}" =~ ^[Yy]$ ]]
}

echo "Step 1: Smoke-test the release binary (read-only, does NOT touch live plugin)."
if [[ "$AUTO_YES" -eq 0 ]]; then
  read -r -p "Press Enter to run smoke tests (or Ctrl-C to abort)..."
fi
"$RELEASE_BIN" --help >/dev/null && echo "  [ok] --help"
"$RELEASE_BIN" --cli --help >/dev/null && echo "  [ok] --cli --help"
"$RELEASE_BIN" --cli outline "$REPO_ROOT/src/main.rs" >/dev/null && echo "  [ok] --cli outline"
printf '{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"cutover","version":"1.0"}}}\n{"jsonrpc":"2.0","id":2,"method":"tools/list"}\n' \
  | "$RELEASE_BIN" | grep -q '"batch_search"' && echo "  [ok] MCP initialize + tools/list"
python3 -c 'import json, sys; print(json.dumps({"cwd": sys.argv[1]}))' "$REPO_ROOT" \
  | "$RELEASE_BIN" session-start | grep -q '{' && echo "  [ok] session-start"
"$RELEASE_BIN" doctor --help >/dev/null 2>&1 || true
echo

echo "Step 2: Side-by-side atomic binary install inside $LIVE_PLUGIN_DIR/bin/"
echo "  Original legacy Node runtime files are KEPT untouched for instant rollback."
if confirm "Install binary copy + symlinks to $LIVE_PLUGIN_DIR/bin/?"; then
  validate_no_symlinks
  mkdir -p "$LIVE_PLUGIN_DIR/bin"
  reject_symlink "$LIVE_PLUGIN_DIR/bin"
  reject_symlink "$LIVE_BIN"
  if [[ -d "$LIVE_BIN" ]]; then
    echo "ERROR: $LIVE_BIN is a directory, cannot replace with binary." >&2
    exit 1
  fi
  if [[ -d "$LIVE_PLUGIN_DIR/bin/agy-fast" && ! -L "$LIVE_PLUGIN_DIR/bin/agy-fast" ]]; then
    echo "ERROR: $LIVE_PLUGIN_DIR/bin/agy-fast is a directory, cannot replace with symlink." >&2
    exit 1
  fi
  tmp_bin=""
  tmp_dir=""
  cleanup_step2() {
    rm -f "${tmp_bin:-}"
    if [[ -n "${tmp_dir:-}" ]]; then
      rm -rf "$tmp_dir"
    fi
  }
  trap cleanup_step2 EXIT
  tmp_bin="$(mktemp "$LIVE_PLUGIN_DIR/bin/.agy-fast-mcp.tmp.XXXXXX")"
  cp "$RELEASE_BIN" "$tmp_bin"
  chmod 0755 "$tmp_bin"
  mv -f "$tmp_bin" "$LIVE_BIN"
  tmp_bin=""
  tmp_dir="$(mktemp -d "$LIVE_PLUGIN_DIR/bin/.agy-fast.tmp.XXXXXX")"
  ln -s "agy-fast-mcp" "$tmp_dir/agy-fast"
  mv -f "$tmp_dir/agy-fast" "$LIVE_PLUGIN_DIR/bin/agy-fast"
  rm -rf "$tmp_dir"
  tmp_dir=""
  trap - EXIT
  echo "  [ok] Installed atomically: $LIVE_BIN (and symlink agy-fast)"
else
  echo "  [skip] Skipped binary install."
fi
echo

echo "Step 3: Switch mcp_config.json and hooks.json atomically (backs up originals to *.node.bak)."
echo "  Preserves existing mcpServers.fast keys (including lazy mode, --tools, --schema-compat, env)."
echo "  Merges agy-fast-snapshot into hooks.json without dropping unrelated hook keys."
echo "  To roll back at any time, run: ./scripts/cutover.sh --rollback"
if confirm "Switch mcp_config.json and hooks.json now?"; then
  validate_no_symlinks
  reject_symlink "$LIVE_BIN"
  if [[ ! -f "$LIVE_BIN" || ! -x "$LIVE_BIN" ]]; then
    echo "ERROR: Cannot switch config because $LIVE_BIN does not exist or is not executable." >&2
    exit 1
  fi
  for f in mcp_config.json hooks.json; do
    src="$LIVE_PLUGIN_DIR/$f"
    bak="$LIVE_PLUGIN_DIR/$f.node.bak"
    reject_symlink "$src"
    reject_symlink "$bak"
    if [[ -f "$src" && ! -f "$bak" ]]; then
      cp "$src" "$bak"
      echo "  [ok] Backed up $f -> $f.node.bak"
    fi
  done

  python3 - "$LIVE_PLUGIN_DIR/mcp_config.json" "$LIVE_PLUGIN_DIR/hooks.json" "$LIVE_BIN" <<'PY'
import json
import math
import os
import stat
import sys
import tempfile
from pathlib import Path

mcp_path = Path(sys.argv[1])
hooks_path = Path(sys.argv[2])
bin_path = sys.argv[3]


def read_json_nofollow(path: Path):
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        fd = os.open(path, flags)
    except FileNotFoundError:
        return {}, 0o644
    except OSError as exc:
        raise SystemExit(f"ERROR: Refusing to open symlink or unreadable file: {path}: {exc}") from exc

    try:
        fh = os.fdopen(fd, "r", encoding="utf-8")
    except BaseException:
        os.close(fd)
        raise

    with fh:
        st = os.fstat(fh.fileno())
        if not stat.S_ISREG(st.st_mode):
            raise SystemExit(f"ERROR: Not a regular file: {path}")
        mode = stat.S_IMODE(st.st_mode) or 0o644
        raw = fh.read()

    data = json.loads(raw)
    if not isinstance(data, dict):
        raise SystemExit(f"ERROR: Expected JSON object root in {path}")
    return data, mode


def atomic_write_text(path: Path, content: str, mode: int) -> None:
    if path.is_symlink():
        raise SystemExit(f"ERROR: Refusing to overwrite symlink: {path}")
    tmp_name = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w",
            encoding="utf-8",
            prefix=f".{path.name}.tmp.",
            dir=str(path.parent),
            delete=False,
        ) as fh:
            tmp_name = fh.name
            fh.write(content)
            fh.flush()
            os.fsync(fh.fileno())
        os.chmod(tmp_name, mode)
        os.replace(tmp_name, path)
    except BaseException:
        if tmp_name is not None:
            try:
                os.unlink(tmp_name)
            except OSError:
                pass
        raise


# Read, validate, and prepare BOTH configs in memory before writing either file.
mcp_data, mcp_mode = read_json_nofollow(mcp_path)
servers = mcp_data.get("mcpServers")
if servers is None:
    servers = {}
    mcp_data["mcpServers"] = servers
elif not isinstance(servers, dict):
    raise SystemExit(f"ERROR: Expected 'mcpServers' to be a JSON object in {mcp_path}")

fast = servers.get("fast")
if fast is None:
    fast = {}
    servers["fast"] = fast
elif not isinstance(fast, dict):
    raise SystemExit(f"ERROR: Expected 'mcpServers.fast' to be a JSON object in {mcp_path}")

old_args = fast.get("args") if isinstance(fast.get("args"), list) else []
kept_args = [
    a for a in old_args
    if not (isinstance(a, str) and (a.endswith(".mjs") or a.endswith("/mcp-server.js")))
]
fast["command"] = bin_path
fast["args"] = kept_args

hooks_data, hooks_mode = read_json_nofollow(hooks_path)
existing_timeout = 5
snap = hooks_data.get("agy-fast-snapshot")
if isinstance(snap, dict) and isinstance(snap.get("SessionStart"), list) and snap["SessionStart"]:
    first = snap["SessionStart"][0]
    if isinstance(first, dict):
        t = first.get("timeout")
        if not isinstance(t, bool) and isinstance(t, (int, float)) and math.isfinite(t):
            existing_timeout = t

hook_cmd = (
    'for d in "${PLUGIN_ROOT:-}" "${AGY_PLUGIN_ROOT:-}" '
    '"${GEMINI_HOME:+$GEMINI_HOME/config/plugins/agy-fast}" '
    '"${HOME:+$HOME/.gemini/config/plugins/agy-fast}" '
    '".agents/plugins/agy-fast"; do '
    '[ -n "$d" ] && [ -f "$d/bin/agy-fast-mcp" ] && [ -x "$d/bin/agy-fast-mcp" ] '
    '&& [ -f "$d/plugin.json" ] && exec "$d/bin/agy-fast-mcp" session-start; '
    'done; printf \'{}\''
)
hooks_data["agy-fast-snapshot"] = {
    "SessionStart": [
        {
            "type": "command",
            "command": hook_cmd,
            "timeout": existing_timeout,
        }
    ]
}

mcp_payload = json.dumps(mcp_data, indent=2, allow_nan=False) + "\n"
hooks_payload = json.dumps(hooks_data, indent=2, allow_nan=False) + "\n"

atomic_write_text(mcp_path, mcp_payload, mcp_mode)
atomic_write_text(hooks_path, hooks_payload, hooks_mode)
PY
  echo "  [ok] Updated $LIVE_PLUGIN_DIR/mcp_config.json (atomic, preserved keys & CLI flags)"
  echo "  [ok] Updated $LIVE_PLUGIN_DIR/hooks.json (atomic merge, [ -f ] + [ -x ] shell probe)"
  echo "  Restart Antigravity to pick up the pure-Rust binary."
else
  echo "  [skip] Skipped config switch. Live plugin remains on Node.js."
fi
echo
echo "Done."
