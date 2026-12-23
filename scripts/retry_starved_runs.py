#!/usr/bin/env python3
"""Rerun failed workflow jobs ONLY when every failure is hosted runner starvation."""

from __future__ import annotations

import json
import os
import re
import sys
from pathlib import Path
from typing import Any

from release_github import DEFAULT_API_BASE, GitHubApiError, encode_ref_path, github_request

STARVED_PATTERN = re.compile(r"not acquired by Runner", re.IGNORECASE)
RUNNER_LOST_PATTERN = re.compile(
    r"hosted runner lost communication with the server", re.IGNORECASE
)
# A lost machine costs up to 45 minutes, and the tested program could be the cause.
MAX_LOST_ATTEMPTS = 3
PASSING_CONCLUSIONS = frozenset({"success", "skipped", "neutral"})


def decide_starved_rerun(
    *,
    run: dict[str, Any],
    jobs: list[dict[str, Any]],
    annotations: dict[int, list[str]],
    aggregate_jobs: list[str] | None = None,
    max_attempts: int = 3,
    current_head_sha: str | None = None,
    ref_exists: bool = True,
) -> dict[str, Any]:
    """Pure decision: rerun only if all non-passing jobs failed from runner starvation."""
    conclusion = run.get("conclusion")
    if conclusion != "failure":
        return {"rerun": False, "reason": f"run concluded {conclusion or 'unknown'}"}

    attempt = int(run.get("run_attempt") or 1)
    if attempt >= max_attempts:
        return {"rerun": False, "reason": f"attempt {attempt} reached cap {max_attempts}"}

    if not ref_exists:
        return {"rerun": False, "reason": "target branch or tag no longer exists"}

    if current_head_sha and current_head_sha != run.get("head_sha"):
        return {"rerun": False, "reason": "a newer commit superseded this run"}

    aggregates = set(aggregate_jobs or [])
    starved: list[str] = []
    lost: list[str] = []
    for job in jobs:
        name = str(job.get("name") or "")
        status = job.get("status")
        if status != "completed":
            return {"rerun": False, "reason": f'job "{name}" is still {status}'}
        job_conclusion = str(job.get("conclusion") or "")
        messages = annotations.get(int(job.get("id") or 0), [])
        is_starved = job_conclusion == "cancelled" and any(
            STARVED_PATTERN.search(m) for m in messages
        )
        is_runner_lost = job_conclusion == "failure" and any(
            RUNNER_LOST_PATTERN.search(m) for m in messages
        )
        if is_starved or is_runner_lost:
            starved.append(name)
            if is_runner_lost:
                lost.append(name)
            continue
        if job_conclusion in PASSING_CONCLUSIONS or name in aggregates:
            continue
        return {"rerun": False, "reason": f'job "{name}" {job_conclusion} for another reason'}

    if not starved:
        return {"rerun": False, "reason": "no job failed from runner starvation"}
    if lost and attempt >= MAX_LOST_ATTEMPTS:
        return {
            "rerun": False,
            "reason": f"attempt {attempt} reached cap {MAX_LOST_ATTEMPTS} for lost runners: {', '.join(lost)}",
        }
    return {
        "rerun": True,
        "reason": f"hosted runner infra failure: {', '.join(starved)}",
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


def _is_valid_ref(ref: str) -> bool:
    parts = ref.split("/")
    return bool(ref) and not any(part in ("", ".", "..") for part in parts)


def _resolve_ref_sha(repo: str, full_ref: str, api_base: str, token: str) -> str | None:
    """Resolve a fully-qualified git ref to its commit SHA, peeling annotated tags."""
    try:
        data = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/commits/{encode_ref_path(full_ref)}",
        )
    except GitHubApiError as err:
        if err.status in (404, 422):
            return None
        raise
    return str(data["sha"]) if isinstance(data, dict) and data.get("sha") else None


def _current_head(
    repo: str,
    run: dict[str, Any],
    api_base: str,
    token: str,
) -> tuple[str | None, bool]:
    """Return (current_head_sha, ref_exists) for the run's PR, branch, or tag."""
    prs = run.get("pull_requests") or []
    if prs and prs[0].get("number"):
        try:
            pr = github_request(api_base, token, "GET", f"/repos/{repo}/pulls/{int(prs[0]['number'])}")
        except GitHubApiError as err:
            if err.status in (404, 410):
                return None, False
            raise
        if isinstance(pr, dict) and pr.get("state") == "closed":
            return None, False
        sha = (pr.get("head") or {}).get("sha") if isinstance(pr, dict) else None
        return (str(sha), True) if sha else (None, True)

    if run.get("event") == "pull_request":
        # GitHub lists no pull request for a run from a fork, and none after it was closed or merged.
        head_sha = str(run.get("head_sha") or "")
        found = github_request(api_base, token, "GET", f"/repos/{repo}/commits/{head_sha}/pulls") or []
        is_open = any(pr.get("state") == "open" and pr["head"]["sha"] == head_sha for pr in found)
        return (head_sha, True) if is_open else (None, False)

    if run.get("event") == "push" and (run.get("head_repository") or {}).get("full_name") == repo:
        ref = str(run.get("head_branch") or "").strip()
        if ref:
            if not _is_valid_ref(ref):
                return None, False
            if ref.startswith(("refs/heads/", "refs/tags/")):
                sha = _resolve_ref_sha(repo, ref, api_base, token)
                return (sha, True) if sha is not None else (None, False)
            head_sha = str(run.get("head_sha") or "")
            branch_sha = _resolve_ref_sha(repo, f"refs/heads/{ref}", api_base, token)
            if branch_sha is not None and branch_sha == head_sha:
                return branch_sha, True
            # Tag pushes report the tag name in workflow_run.head_branch; check
            # refs/tags/<ref> when no branch matched head_sha.
            tag_sha = _resolve_ref_sha(repo, f"refs/tags/{ref}", api_base, token)
            if tag_sha is not None and (branch_sha is None or tag_sha == head_sha):
                return tag_sha, True
            if branch_sha is not None:
                return branch_sha, True
            return None, False
    return None, True


def _list_annotations(repo: str, job_id: int, api_base: str, token: str) -> list[str]:
    messages: list[str] = []
    # Bound pagination while still reading past GitHub's default 30-item page when a failed
    # job emitted compiler or test annotations before the hosted runner disconnected.
    for page in range(1, 6):
        notes = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/check-runs/{job_id}/annotations?per_page=50&page={page}",
        )
        if not isinstance(notes, list) or not notes:
            break
        messages.extend(str(n.get("message") or "") for n in notes)
        if len(notes) < 50:
            break
    return messages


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
        if job.get("conclusion") not in ("cancelled", "failure"):
            continue
        annotations[int(job["id"])] = _list_annotations(repo, int(job["id"]), api_base, token)

    head_sha, ref_exists = _current_head(repo, run, api_base, token)
    decision = decide_starved_rerun(
        run=run,
        jobs=jobs,
        annotations=annotations,
        aggregate_jobs=aggregate_jobs,
        max_attempts=max_attempts,
        current_head_sha=head_sha,
        ref_exists=ref_exists,
    )
    print(f"run {run['id']} attempt {run.get('run_attempt', 1)}: {decision['reason']}")
    if decision["rerun"]:
        github_request(api_base, token, "POST", f"/repos/{repo}/actions/runs/{run['id']}/rerun-failed-jobs", {})
        print(f"run {run['id']}: requested rerun of failed jobs")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
