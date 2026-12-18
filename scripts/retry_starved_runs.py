#!/usr/bin/env python3
"""Rerun failed workflow jobs ONLY when every failure is hosted runner starvation."""

from __future__ import annotations

import json
import os
import re
import sys
import urllib.parse
from pathlib import Path
from typing import Any

from release_github import DEFAULT_API_BASE, github_request

STARVED_PATTERN = re.compile(r"not acquired by Runner", re.IGNORECASE)
PASSING_CONCLUSIONS = frozenset({"success", "skipped", "neutral"})


def decide_starved_rerun(
    *,
    run: dict[str, Any],
    jobs: list[dict[str, Any]],
    annotations: dict[int, list[str]],
    aggregate_jobs: list[str] | None = None,
    max_attempts: int = 3,
    current_head_sha: str | None = None,
) -> dict[str, Any]:
    """Pure decision: rerun only if all non-passing jobs failed from runner starvation."""
    conclusion = run.get("conclusion")
    if conclusion != "failure":
        return {"rerun": False, "reason": f"run concluded {conclusion or 'unknown'}"}

    attempt = int(run.get("run_attempt") or 1)
    if attempt >= max_attempts:
        return {"rerun": False, "reason": f"attempt {attempt} reached cap {max_attempts}"}

    if current_head_sha and current_head_sha != run.get("head_sha"):
        return {"rerun": False, "reason": "a newer commit superseded this run"}

    aggregates = set(aggregate_jobs or [])
    starved: list[str] = []
    for job in jobs:
        name = str(job.get("name") or "")
        status = job.get("status")
        if status != "completed":
            return {"rerun": False, "reason": f'job "{name}" is still {status}'}
        job_conclusion = str(job.get("conclusion") or "")
        if job_conclusion in PASSING_CONCLUSIONS or name in aggregates:
            continue
        messages = annotations.get(int(job.get("id") or 0), [])
        if job_conclusion == "cancelled" and any(STARVED_PATTERN.search(m) for m in messages):
            starved.append(name)
            continue
        return {"rerun": False, "reason": f'job "{name}" {job_conclusion} for another reason'}

    if not starved:
        return {"rerun": False, "reason": "no job failed from runner starvation"}
    return {
        "rerun": True,
        "reason": f"runner never acquired: {', '.join(starved)}",
        "starved": starved,
    }


def _list_jobs(repo: str, run: dict[str, Any], api_base: str, token: str) -> list[dict[str, Any]]:
    jobs: list[dict[str, Any]] = []
    run_id = run["id"]
    attempt = int(run.get("run_attempt") or 1)
    for page in range(1, 11):
        res = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}",
        )
        batch = res.get("jobs", []) if isinstance(res, dict) else []
        jobs.extend(batch)
        total = int(res.get("total_count") or 0) if isinstance(res, dict) else 0
        if not batch or len(jobs) >= total:
            return jobs
    raise RuntimeError(f"run {run_id} returned more jobs than supported")


def _current_head(repo: str, run: dict[str, Any], api_base: str, token: str) -> str | None:
    prs = run.get("pull_requests") or []
    if prs and prs[0].get("number"):
        pr = github_request(api_base, token, "GET", f"/repos/{repo}/pulls/{prs[0]['number']}")
        return (pr.get("head") or {}).get("sha") if isinstance(pr, dict) else None
    if run.get("event") == "push" and (run.get("head_repository") or {}).get("full_name") == repo:
        branch = str(run.get("head_branch") or "")
        if branch:
            data = github_request(
                api_base,
                token,
                "GET",
                f"/repos/{repo}/branches/{urllib.parse.quote(branch, safe='')}",
            )
            return (data.get("commit") or {}).get("sha") if isinstance(data, dict) else None
    return None


def main() -> int:
    repo = os.environ.get("GITHUB_REPOSITORY", "").strip()
    token = os.environ.get("GITHUB_TOKEN", "").strip()
    event_path = os.environ.get("GITHUB_EVENT_PATH", "").strip()
    api_base = os.environ.get("GITHUB_API_URL", DEFAULT_API_BASE).strip() or DEFAULT_API_BASE
    aggregate_raw = os.environ.get("AGGREGATE_JOBS", "")
    aggregate_jobs = [s.strip() for s in aggregate_raw.split(",") if s.strip()]
    max_attempts = int(os.environ.get("MAX_ATTEMPTS", "3"))

    if not repo or not token or not event_path:
        print("error: GITHUB_REPOSITORY, GITHUB_TOKEN, and GITHUB_EVENT_PATH are required", file=sys.stderr)
        return 1

    event = json.loads(Path(event_path).read_text(encoding="utf-8"))
    run = event.get("workflow_run")
    if not isinstance(run, dict):
        print("No workflow_run payload found; exiting.")
        return 0

    jobs = _list_jobs(repo, run, api_base, token)
    annotations: dict[int, list[str]] = {}
    for job in jobs:
        if job.get("conclusion") != "cancelled" or job.get("name") in aggregate_jobs:
            continue
        notes = github_request(api_base, token, "GET", f"/repos/{repo}/check-runs/{job['id']}/annotations")
        annotations[int(job["id"])] = [str(n.get("message") or "") for n in (notes or [])]

    head_sha = _current_head(repo, run, api_base, token)
    decision = decide_starved_rerun(
        run=run,
        jobs=jobs,
        annotations=annotations,
        aggregate_jobs=aggregate_jobs,
        max_attempts=max_attempts,
        current_head_sha=head_sha,
    )
    print(f"run {run['id']} attempt {run.get('run_attempt', 1)}: {decision['reason']}")
    if decision["rerun"]:
        github_request(api_base, token, "POST", f"/repos/{repo}/actions/runs/{run['id']}/rerun-failed-jobs", {})
        print(f"run {run['id']}: requested rerun of failed jobs")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
