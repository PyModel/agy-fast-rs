#!/usr/bin/env python3
"""Shared GitHub REST client and contributor-collection helpers for release automation."""

from __future__ import annotations

import json
import re
import urllib.error
import urllib.parse
import urllib.request
from typing import Any

DEFAULT_API_BASE = "https://api.github.com"
HTTP_TIMEOUT_SEC = 30
COMPARE_PAGES_CAP = 3
COMMIT_LIST_PAGES_CAP = 10
MAX_REVIEW_PAGES = 5
FALLBACK_COMMIT_FETCH_CAP = 50
REVIEW_CREDIT_STATES = frozenset({"APPROVED", "CHANGES_REQUESTED", "COMMENTED"})

KNOWN_BOT_LOGINS = frozenset(
    {
        "dependabot",
        "dependabot-preview",
        "github-actions",
        "pymodel-release-bot",
        "pythinker-release-bot",
        "pythinker-desktop-release-bot",
        "release-please",
        "coderabbitai",
        "renovate",
        "copilot",
        "codecov",
        "mergify",
        "pre-commit-ci",
    }
)

GITHUB_NOREPLY_RE = re.compile(
    r"^(?:\d+\+)?([A-Za-z0-9](?:[A-Za-z0-9-]{0,37}[A-Za-z0-9])?)@users\.noreply\.github\.com$",
    re.IGNORECASE,
)
CO_AUTHOR_RE = re.compile(r"^Co-authored-by:\s*(.+?)\s*<([^>]+)>\s*$", re.IGNORECASE | re.MULTILINE)
PR_SUBJECT_SUFFIX_RE = re.compile(r"\(#([1-9][0-9]*)\)\s*$")
MERGE_PR_SUBJECT_RE = re.compile(r"^Merge pull request #([1-9][0-9]*)\b")
CLOSING_KEYWORD_RE = re.compile(
    r"\b(?:close[sd]?|fix(?:e[sd])?|resolve[sd]?)\s+"
    r"(?:(?:([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+))?#([1-9][0-9]*)|"
    r"https?://github\.com/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)/issues/([1-9][0-9]*))",
    re.IGNORECASE,
)


class GitHubApiError(RuntimeError):
    """Structured error raised on non-2xx GitHub REST responses."""

    def __init__(self, status: int, message: str) -> None:
        super().__init__(f"GitHub API HTTP {status}: {message}")
        self.status = status
        self.detail = message


def encode_ref_path(ref: str) -> str:
    """URL-encode a git ref while keeping path separators readable."""
    return "/".join(urllib.parse.quote(part, safe="") for part in ref.split("/"))


def github_request(
    api_base: str,
    token: str,
    method: str,
    path: str,
    payload: dict[str, Any] | None = None,
) -> Any:
    """Execute a GitHub REST API request using Python stdlib only."""
    base = (api_base or DEFAULT_API_BASE).rstrip("/")
    url = path if path.startswith("http://") or path.startswith("https://") else f"{base}{path}"
    data = json.dumps(payload).encode("utf-8") if payload is not None else None
    headers = {
        "Accept": "application/vnd.github+json",
        "Authorization": f"Bearer {token}",
        "X-GitHub-Api-Version": "2022-11-28",
        "User-Agent": "agy-fast-rs-release-bot",
    }
    if data is not None:
        headers["Content-Type"] = "application/json; charset=utf-8"

    req = urllib.request.Request(url, data=data, headers=headers, method=method.upper())
    try:
        with urllib.request.urlopen(req, timeout=HTTP_TIMEOUT_SEC) as resp:
            raw = resp.read().decode("utf-8")
            return json.loads(raw) if raw.strip() else None
    except urllib.error.HTTPError as err:
        body = ""
        try:
            body = err.read().decode("utf-8", errors="replace").strip()
        except Exception:
            body = str(err.reason)
        raise GitHubApiError(err.code, body[:400] or str(err.reason)) from err


def is_bot_login(login: str | None, user_type: str | None = None) -> bool:
    """Return True when the GitHub account is an automation bot."""
    if user_type and user_type.lower() == "bot":
        return True
    if not login:
        return True
    clean = login.strip().lstrip("@").lower()
    if not clean:
        return True
    if clean.endswith("[bot]") or clean.endswith("-bot"):
        return True
    return clean in KNOWN_BOT_LOGINS


def dedupe_logins(logins: list[str], *, sort: bool = False) -> list[str]:
    """Deduplicate GitHub logins case-insensitively while stripping bots and `@`."""
    seen: dict[str, str] = {}
    for raw in logins:
        if not raw or not isinstance(raw, str):
            continue
        clean = raw.strip().lstrip("@")
        if not clean or is_bot_login(clean):
            continue
        key = clean.lower()
        if key not in seen:
            seen[key] = clean
    values = list(seen.values())
    return sorted(values, key=str.lower) if sort else values


def extract_co_author_logins(message: str | None) -> list[str]:
    """Extract verified human GitHub logins from Co-authored-by noreply trailers."""
    if not message:
        return []
    found: list[str] = []
    for match in CO_AUTHOR_RE.finditer(message):
        email = match.group(2).strip()
        noreply = GITHUB_NOREPLY_RE.match(email)
        if noreply:
            login = noreply.group(1)
            if not is_bot_login(login):
                found.append(login)
    return dedupe_logins(found)


def parse_pr_number_from_subject(subject: str | None) -> int | None:
    """Extract a pull request number from a squash or merge commit subject."""
    if not subject:
        return None
    first_line = subject.splitlines()[0].strip()
    m = PR_SUBJECT_SUFFIX_RE.search(first_line)
    if m:
        return int(m.group(1))
    m = MERGE_PR_SUBJECT_RE.match(first_line)
    return int(m.group(1)) if m else None


def parse_closing_issue_numbers(text: str | None, repo: str) -> list[int]:
    """Extract issue numbers closed by Fixes/Closes/Resolves references in this repo."""
    if not text:
        return []
    repo_lower = repo.strip().lower()
    issues: set[int] = set()
    for match in CLOSING_KEYWORD_RE.finditer(text):
        ref_repo = match.group(1) or match.group(3)
        num_str = match.group(2) or match.group(4)
        if not num_str:
            continue
        if ref_repo and ref_repo.strip().lower() != repo_lower:
            continue
        issues.add(int(num_str))
    return sorted(issues)


def _fetch_range_commits(
    repo: str,
    base_tag: str | None,
    head_ref: str,
    api_base: str,
    token: str,
) -> list[dict[str, Any]]:
    commits: list[dict[str, Any]] = []
    if base_tag:
        for page in range(1, COMPARE_PAGES_CAP + 1):
            try:
                data = github_request(
                    api_base,
                    token,
                    "GET",
                    f"/repos/{repo}/compare/{encode_ref_path(base_tag)}...{encode_ref_path(head_ref)}?per_page=100&page={page}",
                )
            except GitHubApiError as err:
                if err.status in (404, 422):
                    break
                raise
            batch = data.get("commits", []) if isinstance(data, dict) else []
            if not batch:
                break
            commits.extend(batch)
            if len(batch) < 100:
                break
        if commits:
            return commits

    for page in range(1, COMMIT_LIST_PAGES_CAP + 1):
        batch = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/commits?sha={encode_ref_path(head_ref)}&per_page=100&page={page}",
        )
        if not isinstance(batch, list) or not batch:
            break
        commits.extend(batch)
        if len(batch) < 100:
            break
    return commits


def _find_new_contributors(
    repo: str,
    base_tag: str | None,
    contributors: list[str],
    earliest_pr_by_author: dict[str, int],
    api_base: str,
    token: str,
) -> list[dict[str, Any]]:
    if not base_tag or not contributors:
        return []
    new_list: list[dict[str, Any]] = []
    for login in dedupe_logins(contributors, sort=True):
        try:
            prior = github_request(
                api_base,
                token,
                "GET",
                f"/repos/{repo}/commits?sha={encode_ref_path(base_tag)}&author={urllib.parse.quote(login)}&per_page=1",
            )
        except GitHubApiError as err:
            if err.status in (404, 422):
                continue
            raise
        if isinstance(prior, list) and len(prior) == 0:
            new_list.append(
                {
                    "login": login,
                    "prNumber": earliest_pr_by_author.get(login.lower()),
                }
            )
    return new_list


def collect_release_contributors(
    *,
    repo: str,
    base_tag: str | None,
    head_ref: str,
    referenced_shas: list[str],
    api_base: str,
    token: str,
    include_new_contributors: bool = True,
) -> dict[str, Any]:
    """Collect human code contributors, reviewers, issue reporters, and PR/issue metadata."""
    commits = _fetch_range_commits(repo, base_tag, head_ref, api_base, token)
    by_sha: dict[str, dict[str, Any]] = {}
    for item in commits:
        sha = str(item.get("sha") or "")
        if sha:
            by_sha[sha.lower()] = item

    fetched_extra = 0
    for sha in referenced_shas:
        low = sha.lower()
        if any(k.startswith(low) for k in by_sha) or fetched_extra >= FALLBACK_COMMIT_FETCH_CAP:
            continue
        try:
            item = github_request(api_base, token, "GET", f"/repos/{repo}/commits/{urllib.parse.quote(sha)}")
            if isinstance(item, dict) and item.get("sha"):
                by_sha[str(item["sha"]).lower()] = item
                fetched_extra += 1
        except GitHubApiError as err:
            if err.status in (404, 422):
                continue
            raise

    raw_code: list[str] = []
    commit_authors: dict[str, str] = {}
    pr_numbers: set[int] = set()
    closing_issues: set[int] = set()
    earliest_pr_by_author: dict[str, int] = {}

    for sha, item in by_sha.items():
        author_obj = item.get("author") or {}
        login = author_obj.get("login")
        user_type = author_obj.get("type")
        msg = str((item.get("commit") or {}).get("message") or "")
        pr_num = parse_pr_number_from_subject(msg)
        if pr_num:
            pr_numbers.add(pr_num)
        for issue_num in parse_closing_issue_numbers(msg, repo):
            closing_issues.add(issue_num)

        if login and not is_bot_login(login, user_type):
            raw_code.append(login)
            commit_authors[sha] = login
            commit_authors[sha[:7]] = login
            if pr_num and login.lower() not in earliest_pr_by_author:
                earliest_pr_by_author[login.lower()] = pr_num
        for co_login in extract_co_author_logins(msg):
            raw_code.append(co_login)
            if pr_num and co_login.lower() not in earliest_pr_by_author:
                earliest_pr_by_author[co_login.lower()] = pr_num

    code_contributors = dedupe_logins(raw_code, sort=True)
    code_lower = {u.lower() for u in code_contributors}

    raw_reviewers: list[str] = []
    pr_meta: dict[int, dict[str, Any]] = {}
    for pr_num in sorted(pr_numbers):
        try:
            pr = github_request(api_base, token, "GET", f"/repos/{repo}/pulls/{pr_num}")
        except GitHubApiError as err:
            if err.status in (404, 410):
                continue
            raise
        if not isinstance(pr, dict):
            continue
        user = pr.get("user") or {}
        pr_author = user.get("login") if not is_bot_login(user.get("login"), user.get("type")) else None
        pr_author_low = pr_author.lower() if pr_author else None
        if pr_author and pr_author_low not in earliest_pr_by_author:
            earliest_pr_by_author[pr_author_low] = pr_num
        pr_closing = [n for n in parse_closing_issue_numbers(str(pr.get("body") or ""), repo) if n not in pr_numbers]
        closing_issues.update(pr_closing)
        pr_meta[pr_num] = {"author": pr_author, "closingIssues": pr_closing}

        merged_by = pr.get("merged_by") or {}
        mb_login = merged_by.get("login")
        if mb_login and not is_bot_login(mb_login, merged_by.get("type")) and mb_login.lower() != pr_author_low:
            raw_reviewers.append(mb_login)

        for page in range(1, MAX_REVIEW_PAGES + 1):
            try:
                reviews = github_request(
                    api_base,
                    token,
                    "GET",
                    f"/repos/{repo}/pulls/{pr_num}/reviews?per_page=100&page={page}",
                )
            except GitHubApiError as err:
                if err.status in (404, 410):
                    break
                raise
            if not isinstance(reviews, list) or not reviews:
                break
            for review in reviews:
                if str(review.get("state") or "").upper() not in REVIEW_CREDIT_STATES:
                    continue
                r_user = review.get("user") or {}
                r_login = r_user.get("login")
                if r_login and not is_bot_login(r_login, r_user.get("type")) and r_login.lower() != pr_author_low:
                    raw_reviewers.append(r_login)
            if len(reviews) < 100:
                break

    all_reviewers = dedupe_logins(raw_reviewers, sort=True)
    reviewers = [u for u in all_reviewers if u.lower() not in code_lower]
    reviewer_lower = {u.lower() for u in all_reviewers}

    raw_reporters: list[str] = []
    issue_meta: dict[int, dict[str, Any]] = {}
    for issue_num in sorted(closing_issues - pr_numbers):
        try:
            issue = github_request(api_base, token, "GET", f"/repos/{repo}/issues/{issue_num}")
        except GitHubApiError as err:
            if err.status in (404, 410):
                continue
            raise
        if not isinstance(issue, dict) or issue.get("pull_request"):
            continue
        i_user = issue.get("user") or {}
        reporter = i_user.get("login") if not is_bot_login(i_user.get("login"), i_user.get("type")) else None
        state = str(issue.get("state") or "unknown").lower()
        issue_meta[issue_num] = {"reporter": reporter, "state": state}
        if reporter:
            raw_reporters.append(reporter)

    all_reporters = dedupe_logins(raw_reporters, sort=True)
    reporters = [u for u in all_reporters if u.lower() not in code_lower and u.lower() not in reviewer_lower]

    new_contributors = (
        _find_new_contributors(repo, base_tag, code_contributors, earliest_pr_by_author, api_base, token)
        if include_new_contributors
        else []
    )

    return {
        "codeContributors": code_contributors,
        "reviewers": reviewers,
        "reporters": reporters,
        "newContributors": new_contributors,
        "commitAuthors": commit_authors,
        "prMeta": pr_meta,
        "issueMeta": issue_meta,
    }
