#!/usr/bin/env python3
"""Post one idempotent thank-you comment on each human-authored PR and closed issue in a release."""

from __future__ import annotations

import os
import sys
import urllib.parse
from typing import Any

from credit_release_contributors import extract_referenced_commit_shas, parse_compare_base_tag
from release_github import (
    DEFAULT_API_BASE,
    collect_release_contributors,
    github_request,
    is_bot_login,
)

MAX_COMMENT_PAGES = 5


def release_marker(tag_name: str) -> str:
    """Return the hidden HTML marker used to keep thank-you comments idempotent."""
    return f"<!-- agy-fast-release-thanks:{tag_name} -->"


def has_release_marker(comments: list[dict[str, Any]], tag_name: str) -> bool:
    """Return True if any existing comment already carries the marker for tag_name."""
    marker = release_marker(tag_name)
    return any(marker in str(c.get("body") or "") for c in comments)


def build_release_comment(
    *,
    tag_name: str,
    release_url: str,
    recipient: str | None,
    kind: str,
) -> str:
    """Format the release thank-you comment for a merged PR or closed issue."""
    tag_label = f"[`{tag_name}`]({release_url})" if release_url else f"`{tag_name}`"
    if kind == "issue":
        lead = f"Addressed and released in {tag_label}!"
        thanks = (
            f"Thank you @{recipient} for reporting this issue."
            if recipient and not is_bot_login(recipient)
            else "Thank you for reporting this issue."
        )
    else:
        lead = f"Released in {tag_label}!"
        thanks = (
            f"Thank you @{recipient} for contributing to this release."
            if recipient and not is_bot_login(recipient)
            else "Thank you for contributing to this release."
        )
    upgrade = (
        "Upgrade with `agy-fast update`. "
        "With Homebrew, run `brew upgrade pymodel/tap/agy-fast-rs` first."
    )
    return f"{release_marker(tag_name)}\n{lead}\n\n{thanks}\n\n{upgrade}"


def _list_issue_comments(
    repo: str,
    number: int,
    api_base: str,
    token: str,
) -> tuple[list[dict[str, Any]], bool]:
    comments: list[dict[str, Any]] = []
    for page in range(1, MAX_COMMENT_PAGES + 1):
        batch = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/issues/{number}/comments?per_page=100&page={page}",
        )
        if not isinstance(batch, list) or not batch:
            return comments, False
        comments.extend(batch)
        if len(batch) < 100:
            return comments, False
    return comments, True


def notify_released_items(
    *,
    repo: str,
    tag_name: str,
    api_base: str,
    token: str,
) -> dict[str, Any]:
    """Notify every human-authored PR and linked closed issue included in tag_name."""
    release = github_request(
        api_base,
        token,
        "GET",
        f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag_name, safe='')}",
    )
    release_url = str(
        (release or {}).get("html_url")
        or f"https://github.com/{repo}/releases/tag/{urllib.parse.quote(tag_name, safe='')}"
    )
    body = str((release or {}).get("body") or "")
    base_tag = parse_compare_base_tag(body)
    if not base_tag:
        recent = github_request(api_base, token, "GET", f"/repos/{repo}/releases?per_page=10")
        if isinstance(recent, list):
            tags = [str(r.get("tag_name") or "") for r in recent if r.get("tag_name")]
            if tag_name in tags:
                idx = tags.index(tag_name)
                if idx + 1 < len(tags):
                    base_tag = tags[idx + 1]
            elif tags:
                base_tag = tags[0]

    collected = collect_release_contributors(
        repo=repo,
        base_tag=base_tag,
        head_ref=tag_name,
        referenced_shas=extract_referenced_commit_shas(body),
        api_base=api_base,
        token=token,
        include_new_contributors=False,
    )

    notified_prs: list[int] = []
    notified_issues: list[int] = []
    skipped: list[int] = []

    for pr_num, meta in sorted(collected["prMeta"].items()):
        author = meta.get("author")
        if not author or is_bot_login(author):
            skipped.append(pr_num)
            continue
        comments, truncated = _list_issue_comments(repo, pr_num, api_base, token)
        if truncated or has_release_marker(comments, tag_name):
            skipped.append(pr_num)
            continue
        comment_body = build_release_comment(
            tag_name=tag_name,
            release_url=release_url,
            recipient=author,
            kind="pr",
        )
        github_request(api_base, token, "POST", f"/repos/{repo}/issues/{pr_num}/comments", {"body": comment_body})
        notified_prs.append(pr_num)

    for issue_num, meta in sorted(collected["issueMeta"].items()):
        reporter = meta.get("reporter")
        if not reporter or is_bot_login(reporter) or meta.get("state") != "closed":
            skipped.append(issue_num)
            continue
        comments, truncated = _list_issue_comments(repo, issue_num, api_base, token)
        if truncated or has_release_marker(comments, tag_name):
            skipped.append(issue_num)
            continue
        comment_body = build_release_comment(
            tag_name=tag_name,
            release_url=release_url,
            recipient=reporter,
            kind="issue",
        )
        github_request(api_base, token, "POST", f"/repos/{repo}/issues/{issue_num}/comments", {"body": comment_body})
        notified_issues.append(issue_num)

    return {
        "tagName": tag_name,
        "notifiedPrs": notified_prs,
        "notifiedIssues": notified_issues,
        "skipped": skipped,
    }


def main() -> int:
    repo = os.environ.get("GITHUB_REPOSITORY", "").strip()
    token = (os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or "").strip()
    api_base = os.environ.get("GITHUB_API_URL", DEFAULT_API_BASE).strip() or DEFAULT_API_BASE
    tag_name = os.environ.get("TAG", "").strip()
    if not repo or not token or not tag_name:
        print("error: GITHUB_REPOSITORY, GITHUB_TOKEN, and TAG are required", file=sys.stderr)
        return 1

    res = notify_released_items(repo=repo, tag_name=tag_name, api_base=api_base, token=token)
    prs = ",".join(str(n) for n in res["notifiedPrs"]) or "none"
    issues = ",".join(str(n) for n in res["notifiedIssues"]) or "none"
    skipped = ",".join(str(n) for n in res["skipped"]) or "none"
    print(f"Release {res['tagName']} notifications: prs={prs} issues={issues} skipped={skipped}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
