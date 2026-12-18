#!/usr/bin/env bash
set -euo pipefail

# Opt-in Pillar 4 live `agy` CLI routing evaluation harness.
# Runs `agy -p --output-format json` across evals/datasets/agent_routing_tasks.json
# in an isolated temporary workspace for K trials per task, computing pass@1, pass@k,
# and pass^k. Never runs inside offline `cargo test` or unauthenticated CI.
#
# Usage:
#   ./evals/run_live_agy_eval.sh [--trials 3] [--filter <substr>] [--model <model>]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
DATASET="$REPO_ROOT/evals/datasets/agent_routing_tasks.json"
OUT_DIR="$REPO_ROOT/evals/reports"
TRIALS=3
FILTER=""
MODEL=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --trials)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --trials" >&2; exit 2; }
      TRIALS="$2"
      shift 2
      ;;
    --filter)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --filter" >&2; exit 2; }
      FILTER="$2"
      shift 2
      ;;
    --model)
      [[ $# -ge 2 ]] || { echo "ERROR: Missing value after --model" >&2; exit 2; }
      MODEL="$2"
      shift 2
      ;;
    -h|--help)
      sed -n '4,10p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
      exit 0
      ;;
    *)
      echo "ERROR: Unknown option: $1" >&2
      exit 2
      ;;
  esac
done

command -v agy >/dev/null 2>&1 || { echo "ERROR: 'agy' CLI not found on PATH." >&2; exit 1; }
command -v python3 >/dev/null 2>&1 || { echo "ERROR: 'python3' not found on PATH." >&2; exit 1; }
[[ -f "$DATASET" ]] || { echo "ERROR: Dataset not found: $DATASET" >&2; exit 1; }

mkdir -p "$OUT_DIR"
STAMP="$(date -u +%Y%m%dT%H%M%SZ)"
REPORT_PATH="$OUT_DIR/live-agy-eval-${STAMP}.json"

WORK_ROOT="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-live-eval.XXXXXX")"
cleanup() {
  rm -rf "$WORK_ROOT"
}
trap cleanup EXIT

python3 - "$DATASET" "$WORK_ROOT" "$TRIALS" "$FILTER" "$MODEL" "$REPORT_PATH" <<'PY'
import json
import os
import shutil
import subprocess
import sys
from pathlib import Path

dataset_path = Path(sys.argv[1])
work_root = Path(sys.argv[2])
trials = int(sys.argv[3])
substr_filter = sys.argv[4]
model = sys.argv[5]
report_path = Path(sys.argv[6])

dataset = json.loads(dataset_path.read_text(encoding="utf-8"))
tasks = [
    t for t in dataset["tasks"]
    if not substr_filter or substr_filter in t["id"] or substr_filter in t.get("category", "")
]
if not tasks:
    print("No tasks matched filter.", file=sys.stderr)
    sys.exit(2)


def seed_workspace(ws: Path) -> None:
    (ws / "src").mkdir(parents=True, exist_ok=True)
    (ws / "src" / "router.ts").write_text(
        "export const DEFAULT_TIMEOUT_MS = 5000;\n"
        "export function calculateInvoiceTotal(a: number, b: number) { return a + b; }\n"
        "export function registerRoutes() { return ['/health', '/invoice']; }\n",
        encoding="utf-8",
    )
    (ws / "src" / "lib.rs").write_text(
        "pub struct BillingEngine { pub rate: f64 }\n"
        "pub fn compute_tax(amount: f64) -> f64 { amount * 0.1 }\n",
        encoding="utf-8",
    )
    (ws / "src" / "worker.py").write_text(
        "MAX_RETRIES = 3\n"
        "def process_batch(items):\n"
        "    return [item for item in items]\n",
        encoding="utf-8",
    )
    (ws / "config.yaml").write_text("service: billing-api\nport: 8080\n", encoding="utf-8")
    subprocess.run(["git", "init", "-q"], cwd=ws, check=True)
    subprocess.run(["git", "config", "user.email", "eval@example.com"], cwd=ws, check=True)
    subprocess.run(["git", "config", "user.name", "Eval"], cwd=ws, check=True)
    subprocess.run(["git", "add", "."], cwd=ws, check=True)
    subprocess.run(["git", "commit", "-q", "-m", "initial fixture"], cwd=ws, check=True)


def extract_tool_names(raw_text: str) -> list[str]:
    names: list[str] = []
    for key in ["batch_search", "apply_edits", "quick_outline", "read_slices", "run_checks", "read_file", "edit_file", "write_file", "run_command"]:
        if key in raw_text:
            names.append(key)
    return names


results = []
for task in tasks:
    trial_passes = []
    for k in range(1, trials + 1):
        ws = work_root / f"{task['id']}-trial-{k}"
        if ws.exists():
            shutil.rmtree(ws)
        seed_workspace(ws)
        cmd = ["agy", "-p", task["prompt"], "--output-format", "json", "--print-timeout", "120s"]
        if task.get("mode"):
            cmd.extend(["--mode", task["mode"]])
        if model:
            cmd.extend(["--model", model])
        proc = subprocess.run(cmd, cwd=ws, capture_output=True, text=True)
        combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
        observed = extract_tool_names(combined)
        expected_ok = all(t in observed for t in task.get("expectedTools", []))
        forbidden_ok = all(t not in observed for t in task.get("forbiddenTools", []))
        passed = proc.returncode == 0 and expected_ok and forbidden_ok
        trial_passes.append({
            "trial": k,
            "exitCode": proc.returncode,
            "observedTools": observed,
            "passed": passed,
        })
    n_pass = sum(1 for t in trial_passes if t["passed"])
    results.append({
        "id": task["id"],
        "category": task.get("category"),
        "trials": trial_passes,
        "passAt1": trial_passes[0]["passed"],
        "passAtK": n_pass >= 1,
        "passPowK": n_pass == trials,
        "passRate": round(n_pass / trials, 3),
    })

summary = {
    "trialsPerTask": trials,
    "taskCount": len(results),
    "passAt1Rate": round(sum(1 for r in results if r["passAt1"]) / len(results), 3),
    "passAtKRate": round(sum(1 for r in results if r["passAtK"]) / len(results), 3),
    "passPowKRate": round(sum(1 for r in results if r["passPowK"]) / len(results), 3),
    "results": results,
}
report_path.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
print(json.dumps({k: v for k, v in summary.items() if k != "results"}, indent=2))
print(f"Full report saved to: {report_path}")
PY
