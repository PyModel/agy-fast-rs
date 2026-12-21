#!/usr/bin/env bash
set -euo pipefail

# Cross-compile Clippy check for Windows (`x86_64-pc-windows-gnu`) from macOS/Linux.
# Catches Windows-only compile errors, missing/unused `#[cfg(windows)]`/`#[cfg(not(unix))]`
# imports, and Windows-only Clippy pedantic lints BEFORE pushing to GitHub Actions.
#
# Modes:
#   - Default (local): runs if the `x86_64-pc-windows-gnu` rustup target and either
#     `zig` or `x86_64-w64-mingw32-gcc` are installed; skips with a clear hint otherwise.
#   - Strict (`CHECK_REQUIRE_WINDOWS_CLIPPY=1`): fails if toolchain prerequisites are missing.
#   - On native Windows hosts: skips (native `cargo clippy` already checks Windows).

case "$(uname -s 2>/dev/null || echo unknown)" in
  MINGW*|MSYS*|CYGWIN*|Windows_NT)
    echo "==> Skipping Windows cross-target Clippy (already running on Windows)"
    exit 0
    ;;
esac

if [[ -d "${HOME:-}/.cargo/bin" ]]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

TARGET="x86_64-pc-windows-gnu"
STRICT="${CHECK_REQUIRE_WINDOWS_CLIPPY:-0}"

require_or_skip() {
  local reason="$1"
  if [[ "$STRICT" == "1" ]]; then
    echo "error: Windows cross-target Clippy required (CHECK_REQUIRE_WINDOWS_CLIPPY=1), but ${reason}" >&2
    exit 1
  fi
  echo "==> Skipping Windows cross-target Clippy (${reason})"
  exit 0
}

if ! command -v rustup >/dev/null 2>&1; then
  require_or_skip "rustup is not installed"
fi

if ! grep -Fxq "$TARGET" <<<"$(rustup target list --installed)"; then
  require_or_skip "rustup target '${TARGET}' is not installed (run: rustup target add ${TARGET})"
fi

WRAPPER_DIR=""
cleanup() {
  if [[ -n "$WRAPPER_DIR" && -d "$WRAPPER_DIR" ]]; then
    rm -rf "$WRAPPER_DIR" || true
  fi
}
trap cleanup EXIT

if command -v x86_64-w64-mingw32-gcc >/dev/null 2>&1; then
  export CC_x86_64_pc_windows_gnu="x86_64-w64-mingw32-gcc"
  if command -v x86_64-w64-mingw32-ar >/dev/null 2>&1; then
    export AR_x86_64_pc_windows_gnu="x86_64-w64-mingw32-ar"
  fi
elif command -v zig >/dev/null 2>&1; then
  WRAPPER_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-win-cc.XXXXXX")"
  cat >"${WRAPPER_DIR}/cc" <<'EOF'
#!/usr/bin/env bash
out=()
skip_next=0
for arg in "$@"; do
  if [[ $skip_next -eq 1 ]]; then
    skip_next=0
    continue
  fi
  case "$arg" in
    --target=*) continue ;;
    -target) skip_next=1; continue ;;
    *) out+=("$arg") ;;
  esac
done
exec zig cc -target x86_64-windows-gnu "${out[@]}"
EOF
  cat >"${WRAPPER_DIR}/ar" <<'EOF'
#!/usr/bin/env bash
exec zig ar "$@"
EOF
  chmod +x "${WRAPPER_DIR}/cc" "${WRAPPER_DIR}/ar"
  export CC_x86_64_pc_windows_gnu="${WRAPPER_DIR}/cc"
  export AR_x86_64_pc_windows_gnu="${WRAPPER_DIR}/ar"
else
  require_or_skip "neither x86_64-w64-mingw32-gcc nor zig is installed (brew install zig or apt install gcc-mingw-w64-x86-64)"
fi

exec cargo clippy --all-targets --all-features --locked --target "$TARGET" -- -D warnings
