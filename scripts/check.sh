#!/usr/bin/env bash
# The gate that must pass before a pull request. CI runs this script in the
# "Workspace Gate & MSRV" job. Only CI covers these, because they take minutes or
# need another system: the dist-profile build (5 min from a cold target directory),
# and Clippy and the tests on Windows and Intel macOS.

parse_cargo_rust_version() {
  local cargo_toml="${1:-Cargo.toml}"
  awk '
    /^\[package\]/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^[[:space:]]*rust-version[[:space:]]*=/ {
      if (match($0, /"[^"]+"/)) {
        print substr($0, RSTART + 1, RLENGTH - 2)
        exit
      }
      if (match($0, /\047[^\047]+\047/)) {
        print substr($0, RSTART + 1, RLENGTH - 2)
        exit
      }
    }
  ' "$cargo_toml"
}

parse_toolchain_channel() {
  local toolchain_toml="${1:-rust-toolchain.toml}"
  if [[ ! -f "$toolchain_toml" ]]; then
    return 0
  fi
  awk '
    /^\[toolchain\]/ { in_tc = 1; next }
    /^\[/ { in_tc = 0 }
    in_tc && /^[[:space:]]*channel[[:space:]]*=/ {
      if (match($0, /"[^"]+"/)) {
        print substr($0, RSTART + 1, RLENGTH - 2)
        exit
      }
      if (match($0, /\047[^\047]+\047/)) {
        print substr($0, RSTART + 1, RLENGTH - 2)
        exit
      }
    }
  ' "$toolchain_toml"
}

parse_rustc_version() {
  local version_line="${1:-}"
  if [[ "$version_line" =~ ^rustc[[:space:]]+([0-9]+\.[0-9]+\.[0-9]+)([[:space:]]|$) ]]; then
    printf '%s\n' "${BASH_REMATCH[1]}"
  fi
}

# The version of the compiler that cargo uses here, which these variables can replace.
active_rustc_version_line() {
  "${RUSTC:-${CARGO_BUILD_RUSTC:-rustc}}" --version 2>/dev/null || true
}

normalize_rust_version() {
  local ver="$1"
  if [[ "$ver" =~ ^[0-9]+\.[0-9]+$ ]]; then
    printf '%s.0\n' "$ver"
  else
    printf '%s\n' "$ver"
  fi
}

should_run_msrv_check() {
  local msrv_raw="${1:-}"
  local active_raw="${2:-}"
  local force="${3:-0}"
  if [[ "$force" == "1" ]]; then
    return 0
  fi
  if [[ -z "$msrv_raw" || -z "$active_raw" ]]; then
    return 0
  fi
  local msrv_norm active_norm
  msrv_norm="$(normalize_rust_version "$msrv_raw")"
  active_norm="$(normalize_rust_version "$active_raw")"
  if [[ "$msrv_norm" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ && "$msrv_norm" == "$active_norm" ]]; then
    return 1
  fi
  return 0
}

cleanup() {
  local rc=$?
  if [[ -n "${MSRV_DIR:-}" && ( -n "${GITHUB_ACTIONS:-}" || "${CHECK_CLEAN_MSRV:-0}" == "1" ) && -e "$MSRV_DIR" ]]; then
    rm -rf "$MSRV_DIR" || true
  fi
  return "$rc"
}

on_error() {
  local line="$1"
  local cmd="$2"
  local code="$3"
  if [[ "${ERROR_REPORTED:-0}" -eq 1 ]]; then
    return 0
  fi
  ERROR_REPORTED=1
  echo "error: gate failed in step '${CURRENT_STEP:-init}' at line ${line} (exit ${code}): ${cmd}" >&2
  if [[ -n "${GITHUB_ACTIONS:-}" ]]; then
    echo "::error title=Gate failed (${CURRENT_STEP:-init})::Line ${line} exited ${code}: ${cmd}"
  fi
}

on_signal() {
  local sig="$1"
  echo "warning: interrupted (${sig}) during '${CURRENT_STEP:-init}'; cleaning up..." >&2
  if [[ "$sig" == "INT" ]]; then
    exit 130
  fi
  exit 143
}

exec_with_timeout() {
  local timeout_sec="$1"
  shift
  if [[ -n "$TIMEOUT_BIN" && "$timeout_sec" -gt 0 ]]; then
    "$TIMEOUT_BIN" -k 15 "${timeout_sec}s" "$@"
  else
    "$@"
  fi
}

run_step() {
  local timeout_sec="$1"
  local label="$2"
  shift 2
  CURRENT_STEP="$label"
  local start="$SECONDS"
  echo "==> ${label}"
  exec_with_timeout "$timeout_sec" "$@"
  local elapsed=$((SECONDS - start))
  echo "✓ ${label} (${elapsed}s)"
}

retry_with_timeout() {
  local attempts="$1"
  local base_delay="$2"
  local timeout_sec="$3"
  shift 3
  local attempt=1
  local delay="$base_delay"
  while [[ "$attempt" -le "$attempts" ]]; do
    local rc
    if exec_with_timeout "$timeout_sec" "$@"; then
      return 0
    else
      rc=$?
    fi
    if [[ "$attempt" -ge "$attempts" ]]; then
      return "$rc"
    fi
    echo "warning: ${CURRENT_STEP} attempt ${attempt}/${attempts} failed (exit ${rc}); retrying in ${delay}s..." >&2
    sleep "$delay"
    delay=$((delay * 2))
    attempt=$((attempt + 1))
  done
  return 1
}

main() {
  set -euo pipefail
  set -E

  # Put rustup's cargo ahead of Homebrew's when both are installed.
  if [[ -d "${HOME:-}/.cargo/bin" ]]; then
    export PATH="${HOME}/.cargo/bin:${PATH}"
  fi

  REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
  cd "$REPO_ROOT"

  CURRENT_STEP="init"
  MSRV_RAW="$(parse_cargo_rust_version Cargo.toml)"
  if [[ -z "$MSRV_RAW" ]]; then
    echo "error: could not parse rust-version from Cargo.toml" >&2
    exit 1
  fi
  MSRV_TOOLCHAIN="$(normalize_rust_version "$MSRV_RAW")"
  ACTIVE_TOOLCHAIN="$(parse_rustc_version "$(active_rustc_version_line)")"
  MSRV_DIR="target/msrv-${MSRV_RAW}"
  TIMEOUT_BIN=""
  ERROR_REPORTED=0

  if [[ "${CHECK_TIMEOUT_DISABLE:-0}" != "1" ]]; then
    for candidate in timeout gtimeout; do
      if command -v "$candidate" >/dev/null 2>&1; then
        if "$candidate" -k 1 1 true >/dev/null 2>&1; then
          TIMEOUT_BIN="$candidate"
          break
        fi
      fi
    done
  fi

  trap cleanup EXIT
  trap 'on_error $LINENO "$BASH_COMMAND" $?' ERR
  trap 'on_signal INT' INT
  trap 'on_signal TERM' TERM

  run_step 60 "Shell syntax checks" bash -c 'for s in "$@"; do bash -n "$s" || exit 1; done' _ scripts/check.sh scripts/check-source-size.sh scripts/check-windows-target.sh scripts/install.sh scripts/release.sh evals/run_evals.sh evals/run_live_agy_eval.sh evals/measure_docs_benchmarks.sh
  run_step 60 "Windows portability guardrails" python3 scripts/check_windows_portability.py
  run_step 60 "Python release tooling tests" python3 -m unittest discover -s scripts -p 'test_*.py' -v
  run_step 30 "Release upgrade notes" python3 scripts/release_notes.py
  run_step 30 "Release helper dry-run" ./scripts/release.sh --dry-run
  run_step 60 "Maintained source size" bash scripts/check-source-size.sh
  run_step 120 "Formatting" cargo fmt --all -- --check
  run_step 600 "Clippy (all targets, all features)" cargo clippy --all-targets --all-features --locked -- -D warnings
  run_step 600 "Windows cross-target Clippy" ./scripts/check-windows-target.sh

  CURRENT_STEP="cargo-deny"
  local deny_start="$SECONDS"
  echo "==> cargo-deny"
  if [[ -n "${CI:-}" ]]; then
    retry_with_timeout 3 5 180 cargo deny --locked check
  else
    if ! retry_with_timeout 2 3 180 cargo deny --locked check; then
      echo "warning: cargo deny online fetch failed; retrying with --offline" >&2
      exec_with_timeout 180 cargo deny --locked --offline check
    fi
  fi
  echo "✓ cargo-deny ($((SECONDS - deny_start))s)"

  run_step 300 "Rustdoc" env RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --locked
  # cargo-nextest runs each test in its own process with the per-test timeout in
  # .config/nextest.toml; NEXTEST_PROFILE=ci (set by CI) adds bounded retries.
  # nextest does not run doctests, so they run separately.
  if cargo nextest --version >/dev/null 2>&1; then
    # A report left by an earlier run must not stand in for this one. The marker
    # lets CI tell "tests never started" from "tests ran but wrote no report".
    local NEXTEST_STORE="target/nextest/${NEXTEST_PROFILE:-default}"
    rm -f "$NEXTEST_STORE/junit.xml" "$NEXTEST_STORE/tests-passed"
    mkdir -p "$NEXTEST_STORE" && : > "$NEXTEST_STORE/tests-started"
    # 900 s stays above the ci profile's 11 min global timeout plus the build.
    # Doctests run even when nextest fails, so one run reports both; the gate then
    # fails with the nextest status.
    local tests_label="Tests (lib, bin, integration; nextest profile ${NEXTEST_PROFILE:-default})"
    # Not run_step: in a `||` or `if` context bash turns off `set -e` inside the
    # function, so run_step would report success. Test the command itself.
    CURRENT_STEP="$tests_label"
    echo "==> ${tests_label}"
    local tests_start="$SECONDS"
    local tests_rc=0
    if exec_with_timeout 900 cargo nextest run --locked --no-fail-fast --no-tests=fail; then
      echo "✓ ${tests_label} ($((SECONDS - tests_start))s)"
      : > "$NEXTEST_STORE/tests-passed"
    else
      tests_rc=$?
      echo "error: ${tests_label} failed (exit ${tests_rc}); running doctests before failing the gate" >&2
    fi
    run_step 300 "Doctests" cargo test --doc --locked
    if [[ "$tests_rc" -ne 0 ]]; then
      CURRENT_STEP="$tests_label"
      exit "$tests_rc"
    fi
  elif [[ "${CHECK_REQUIRE_NEXTEST:-0}" == "1" ]]; then
    CURRENT_STEP="Tests"
    echo "error: CHECK_REQUIRE_NEXTEST=1 is set, but cargo-nextest is not installed" >&2
    exit 1
  else
    run_step 600 "Tests (lib, bin, integration, doc)" cargo test --locked --no-fail-fast
  fi

  # The reminder trial exists only in a build with this variable. Its own target directory keeps
  # that build out of `target/debug`.
  run_step 600 "Reminder trial tests (trial build)" env AGY_FAST_REMINDER_TRIAL=1 \
    cargo test --locked --target-dir target/reminder-trial --test routing_hook_rearm -- --include-ignored

  if should_run_msrv_check "$MSRV_RAW" "$ACTIVE_TOOLCHAIN" "${CHECK_FORCE_MSRV:-0}"; then
    run_step 600 "MSRV ${MSRV_TOOLCHAIN} check" env -u RUSTC -u CARGO_BUILD_RUSTC cargo +"${MSRV_TOOLCHAIN}" check --locked --target-dir "$MSRV_DIR"
    if [[ -n "${GITHUB_ACTIONS:-}" || "${CHECK_CLEAN_MSRV:-0}" == "1" ]]; then
      rm -rf "$MSRV_DIR"
    fi
  else
    echo "==> Skipping separate MSRV ${MSRV_TOOLCHAIN} check (already verified on matching toolchain ${ACTIVE_TOOLCHAIN}; set CHECK_FORCE_MSRV=1 to force)"
  fi

  if command -v dist >/dev/null 2>&1; then
    run_step 120 "cargo-dist workflow sync" dist generate --check
  elif [[ "${CHECK_REQUIRE_DIST:-0}" == "1" ]]; then
    CURRENT_STEP="cargo-dist workflow sync"
    echo "error: CHECK_REQUIRE_DIST=1 is set, but 'dist' is not installed on PATH" >&2
    exit 1
  else
    echo "==> Skipping cargo-dist workflow sync (dist not installed)"
  fi

  echo "==> All checks passed (${SECONDS}s total)."
}

if [[ "${BASH_SOURCE[0]}" == "$0" ]]; then
  main "$@"
fi
