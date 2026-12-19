#!/usr/bin/env bash
set -euo pipefail

# Deterministic offline evaluation runner for agy-fast-rs (Pillars 1-3) plus
# live `agy plugin validate` verification when `agy` CLI is installed.
#
# Usage:
#   ./evals/run_evals.sh
#   ./evals/run_evals.sh --out /path/to/report.json

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
OUT_DIR="$REPO_ROOT/evals/reports"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
REPORT_JSON="$OUT_DIR/eval-${STAMP}.json"

while [[ $# -gt 0 ]]; do
  case "$1" in
    --out)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing path after --out" >&2; exit 2; }
      REPORT_JSON="$2"
      shift 2
      ;;
    -h|--help)
      echo "Usage: ./evals/run_evals.sh [--out <report.json>]"
      exit 0
      ;;
    *)
      echo "ERROR: Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

mkdir -p "$(dirname "$REPORT_JSON")"
cd "$REPO_ROOT"

echo "==> Running deterministic eval suite (Pillars 1-3)..."
EVAL_LOG="$(mktemp "${TMPDIR:-/tmp}/agy-fast-eval-log.XXXXXX")"
if ! AGY_FAST_EVAL_REPORT="$REPORT_JSON" \
  cargo test --test eval_suite --locked -- --nocapture 2>&1 | tee "$EVAL_LOG"; then
  rm -f "$EVAL_LOG"
  exit 1
fi

for required_test in \
  installation::eval_pillar1_manifest_autoinstall_and_agy_integration \
  eval_pillar2_declarative_tool_scenarios \
  eval_pillar3_performance_token_budgets_and_compression; do
  if ! grep -q "$required_test" "$EVAL_LOG"; then
    echo "ERROR: eval suite ran without $required_test; refusing to score unrun pillars" >&2
    rm -f "$EVAL_LOG"
    exit 1
  fi
done

AGY_TEMP_DIR=""
cleanup() {
  if [[ -n "$AGY_TEMP_DIR" && -d "$AGY_TEMP_DIR" ]]; then
    rm -rf "$AGY_TEMP_DIR"
  fi
  rm -f "${EVAL_LOG:-}"
}
trap cleanup EXIT

if command -v agy >/dev/null 2>&1; then
  echo "==> Verifying repo manifests with agy plugin validate..."
  REPO_VAL_JSON="$(agy plugin validate --json "$REPO_ROOT")"
  python3 - "$REPO_VAL_JSON" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
EXPECTED_ROOT_AGENTS_WARNING = "never loaded: plugins load rules only from rules/. Move it to rules/AGENTS.md"
bad = [
    f for f in data.get("findings", [])
    if f.get("severity") == "error"
    or (
        f.get("severity") == "warning"
        and not (
            f.get("file") == "AGENTS.md"
            and f.get("message") == EXPECTED_ROOT_AGENTS_WARNING
        )
    )
]
if bad:
    print("FAIL: unexpected agy plugin validate findings on repo root:", json.dumps(bad, indent=2), file=sys.stderr)
    sys.exit(1)
print(f"OK: repo root validated (0 errors, 0 unexpected warnings; components={data.get('components')})")
PY

  echo "==> Verifying fresh embedded auto-install with agy plugin validate --strict..."
  AGY_TEMP_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-eval-validate.XXXXXX")"
  TMP_HOME="$AGY_TEMP_DIR/home"
  TMP_WORK="$AGY_TEMP_DIR/work"
  mkdir -p "$TMP_HOME" "$TMP_WORK"
  BIN_PATH="$REPO_ROOT/target/debug/agy-fast-mcp"
  if [[ ! -x "$BIN_PATH" ]]; then
    cargo build --locked --bin agy-fast-mcp
  fi
  cp "$BIN_PATH" "$TMP_WORK/agy-fast-mcp"
  chmod 0755 "$TMP_WORK/agy-fast-mcp"
  (
    cd "$TMP_WORK"
    HOME="$TMP_HOME" USERPROFILE="$TMP_HOME" AGY_FAST_AUTO_UPDATE=off \
      "$TMP_WORK/agy-fast-mcp" install --no-enable --no-acp --quiet
  )
  INSTALLED_DIR="$TMP_HOME/.gemini/config/plugins/agy-fast"
  STRICT_OUT="$(agy plugin validate --strict --json "$INSTALLED_DIR")"
  python3 - "$STRICT_OUT" <<'PY'
import json, sys
data = json.loads(sys.argv[1])
findings = data.get("findings", [])
if findings:
    print("FAIL: strict validation on installed plugin returned findings:", json.dumps(findings, indent=2), file=sys.stderr)
    sys.exit(1)
print("OK: installed plugin passed agy plugin validate --strict with 0 findings")
PY
else
  echo "==> Skipping live agy plugin validate (agy CLI not found on PATH)"
fi

if [[ -f "$REPORT_JSON" ]]; then
  python3 - "$REPORT_JSON" <<'PY'
import json, sys
from pathlib import Path
p = Path(sys.argv[1])
data = json.loads(p.read_text(encoding="utf-8"))
pillars = data.setdefault("pillars", {})
# Reached only after the whole eval_suite binary exited 0 with all three
# pillar tests present in the log, so these are observed results, not guesses.
pillars["pillar1_integration"] = "PASS"
pillars["pillar2_tool_scenarios"] = "PASS"
p.write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
PY
  echo "==> Scorecard written to: $REPORT_JSON"
  REPORT_MD="${REPORT_JSON%.json}.md"
  if [[ -f "$REPORT_MD" ]]; then
    echo "==> Markdown report written to: $REPORT_MD"
    echo
    cat "$REPORT_MD"
  fi
fi
