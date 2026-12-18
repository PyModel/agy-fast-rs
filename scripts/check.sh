#!/usr/bin/env bash
set -euo pipefail

# Put rustup's cargo ahead of Homebrew's when both are installed.
if [[ -d "${HOME:-}/.cargo/bin" ]]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

echo "==> Shell syntax checks"
bash -n scripts/check.sh scripts/cutover.sh

echo "==> Formatting"
cargo fmt --all -- --check

echo "==> Clippy (all targets, all features)"
cargo clippy --all-targets --all-features --locked -- -D warnings

echo "==> cargo-deny"
if [[ -n "${CI:-}" ]]; then
  cargo deny --locked check
else
  if ! cargo deny --locked check; then
    echo "warning: cargo deny online fetch failed; retrying with --offline --frozen" >&2
    cargo deny --locked --offline check
  fi
fi

echo "==> Rustdoc"
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked

echo "==> Tests"
cargo test --locked

echo "==> MSRV 1.88.0 check"
MSRV_DIR="target/msrv-1.88"
cargo +1.88.0 check --locked --target-dir "$MSRV_DIR"
rm -rf "$MSRV_DIR"

echo "==> All checks passed."
