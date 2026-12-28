#!/usr/bin/env python3
"""Credit and thank human contributors in Release Please PRs, CHANGELOG.md, and GitHub Releases."""

from __future__ import annotations

import argparse
import base64
import json
import os
import re
import sys
import urllib.parse
from typing import Any

from release_notes import render_notes
from release_github import (
    DEFAULT_API_BASE,
    GitHubApiError,
    collect_release_contributors,
    dedupe_logins,
    github_request,
    is_bot_login,
)

BLOCK_START = "<!-- agy-fast-contributors:start -->"
BLOCK_END = "<!-- agy-fast-contributors:end -->"
BLOCK_RE = re.compile(
    rf"\n*{re.escape(BLOCK_START)}.*?{re.escape(BLOCK_END)}\n*",
    re.DOTALL,
)
COMMIT_LINK_RE = re.compile(
    r"(\(\[[0-9a-f]{7,40}\]\([^)]+/commit/([0-9a-f]{7,40})\)\))(?!\s+by\s+@)",
    re.IGNORECASE,
)
COMPARE_URL_RE = re.compile(r"/compare/([^\s)]+?)\.\.\.([^\s)]+)")
PR_FOOTER_MARKER = "\n---\nThis PR was generated with"


def format_mention_list(logins: list[str]) -> str:
    """Format sorted GitHub `@login` mentions as an Oxford-comma list."""
    items = [f"@{u}" for u in dedupe_logins(logins, sort=True)]
    if not items:
        return ""
    if len(items) == 1:
        return items[0]
    if len(items) == 2:
        return f"{items[0]} and {items[1]}"
    return f"{', '.join(items[:-1])}, and {items[-1]}"


def format_thank_you_line(contributors: list[str]) -> str:
    """Format the release thank-you sentence."""
    mentions = format_mention_list(contributors)
    return f"Thanks to {mentions} for contributing to this release!" if mentions else ""


def parse_compare_base_tag(text: str | None) -> str | None:
    """Extract the base tag from a Release Please compare link."""
    if not text:
        return None
    m = COMPARE_URL_RE.search(text)
    return m.group(1) if m else None


def extract_referenced_commit_shas(text: str | None) -> list[str]:
    """Extract all commit SHAs linked inside markdown release notes."""
    if not text:
        return []
    seen: list[str] = []
    seen_low: set[str] = set()
    for match in re.finditer(r"/commit/([0-9a-f]{7,40})", text, re.IGNORECASE):
        sha = match.group(1)
        if sha.lower() not in seen_low:
            seen_low.add(sha.lower())
            seen.append(sha)
    return seen


def inject_commit_attributions(notes: str, commit_authors: dict[str, str]) -> str:
    """Append ` by @login` next to commit links idempotently."""
    if not notes or not commit_authors:
        return notes
    lookup = {k.lower(): v for k, v in commit_authors.items() if v and not is_bot_login(v)}

    def _replace(match: re.Match[str]) -> str:
        full_link = match.group(1)
        sha = match.group(2).lower()
        author = lookup.get(sha) or lookup.get(sha[:7])
        if not author:
            return full_link
        return f"{full_link} by @{author}"

    return COMMIT_LINK_RE.sub(_replace, notes)


def render_contributor_block(
    *,
    new_contributors: list[dict[str, Any]],
    code_contributors: list[str],
    reviewers: list[str],
    reporters: list[str],
) -> str:
    """Render marker-wrapped New Contributors and Contributors sections."""
    sections: list[str] = []

    cleaned_new: dict[str, dict[str, Any]] = {}
    for entry in new_contributors:
        login = str(entry.get("login") or "").strip().lstrip("@")
        if not login or is_bot_login(login):
            continue
        key = login.lower()
        if key not in cleaned_new:
            pr_num = entry.get("prNumber")
            cleaned_new[key] = {
                "login": login,
                "prNumber": pr_num if isinstance(pr_num, int) and pr_num > 0 else None,
            }
    if cleaned_new:
        bullets = []
        for item in sorted(cleaned_new.values(), key=lambda x: x["login"].lower()):
            if item["prNumber"]:
                bullets.append(f"* @{item['login']} made their first contribution in #{item['prNumber']}")
            else:
                bullets.append(f"* @{item['login']} made their first contribution")
        sections.append("### New Contributors\n\n" + "\n".join(bullets))

    all_thanks = dedupe_logins([*code_contributors, *reviewers, *reporters], sort=True)
    if all_thanks:
        lines = ["### Contributors", "", format_thank_you_line(all_thanks)]
        detail_lines: list[str] = []
        if reviewers:
            detail_lines.append(f"* Reviews & maintenance: {format_mention_list(reviewers)}")
        if reporters:
            detail_lines.append(f"* Issue reports: {format_mention_list(reporters)}")
        if detail_lines:
            lines.append("")
            lines.extend(detail_lines)
        sections.append("\n".join(lines))

    if not sections:
        return ""
    return f"{BLOCK_START}\n\n" + "\n\n".join(sections) + f"\n\n{BLOCK_END}"


def upsert_contributor_sections(
    notes: str,
    *,
    new_contributors: list[dict[str, Any]],
    code_contributors: list[str],
    reviewers: list[str],
    reporters: list[str],
) -> str:
    """Idempotently insert or replace the marker-wrapped contributor sections."""
    block = render_contributor_block(
        new_contributors=new_contributors,
        code_contributors=code_contributors,
        reviewers=reviewers,
        reporters=reporters,
    )
    stripped = BLOCK_RE.sub("\n\n", notes).strip()
    if not block:
        return stripped + ("\n" if notes.endswith("\n") else "")

    if PR_FOOTER_MARKER in stripped:
        head, tail = stripped.split(PR_FOOTER_MARKER, 1)
        return f"{head.rstrip()}\n\n{block}\n{PR_FOOTER_MARKER}{tail}" + ("\n" if notes.endswith("\n") else "")

    return f"{stripped}\n\n{block}" + ("\n" if notes.endswith("\n") else "")


def enrich_notes(notes: str, credits_data: dict[str, Any]) -> str:
    """Apply per-commit attribution and contributor thank-you sections idempotently."""
    attributed = inject_commit_attributions(render_notes(notes), credits_data.get("commitAuthors", {}))
    return upsert_contributor_sections(
        attributed,
        new_contributors=credits_data.get("newContributors", []),
        code_contributors=credits_data.get("codeContributors", []),
        reviewers=credits_data.get("reviewers", []),
        reporters=credits_data.get("reporters", []),
    )


def _update_changelog_on_branch(
    *,
    repo: str,
    branch: str,
    credits_data: dict[str, Any],
    api_base: str,
    token: str,
) -> bool:
    try:
        file_obj = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/contents/CHANGELOG.md?ref={urllib.parse.quote(branch, safe='')}",
        )
    except GitHubApiError as err:
        if err.status == 404:
            return False
        raise
    if not isinstance(file_obj, dict) or not file_obj.get("content") or not file_obj.get("sha"):
        return False

    current = base64.b64decode(file_obj["content"]).decode("utf-8")
    updated = inject_commit_attributions(render_notes(current), credits_data.get("commitAuthors", {}))
    if updated == current:
        return False

    github_request(
        api_base,
        token,
        "PUT",
        f"/repos/{repo}/contents/CHANGELOG.md",
        {
            "message": "chore(release): credit contributors in CHANGELOG.md",
            "content": base64.b64encode(updated.encode("utf-8")).decode("ascii"),
            "sha": file_obj["sha"],
            "branch": branch,
        },
    )
    return True


def _credit_release_pr(
    *,
    repo: str,
    pr_info: dict[str, Any],
    api_base: str,
    token: str,
) -> None:
    pr_number = pr_info.get("number")
    branch = pr_info.get("headBranchName")
    if not pr_number:
        return
    pr = github_request(api_base, token, "GET", f"/repos/{repo}/pulls/{pr_number}")
    if not isinstance(pr, dict):
        return
    body = str(pr.get("body") or "")
    head_ref = branch or str((pr.get("head") or {}).get("ref") or "main")
    base_tag = parse_compare_base_tag(body)
    credits_data = collect_release_contributors(
        repo=repo,
        base_tag=base_tag,
        head_ref=head_ref,
        referenced_shas=extract_referenced_commit_shas(body),
        api_base=api_base,
        token=token,
        include_new_contributors=True,
    )
    new_body = enrich_notes(body, credits_data)
    if new_body != body:
        github_request(api_base, token, "PATCH", f"/repos/{repo}/pulls/{pr_number}", {"body": new_body})
        print(f"Updated release PR #{pr_number} with contributor credits.")
    if branch and _update_changelog_on_branch(
        repo=repo,
        branch=branch,
        credits_data=credits_data,
        api_base=api_base,
        token=token,
    ):
        print(f"Updated CHANGELOG.md on branch {branch} with commit contributor credits.")


def _credit_github_release(
    *,
    repo: str,
    tag_name: str | None,
    release_id: str | None,
    api_base: str,
    token: str,
) -> None:
    if release_id:
        release = github_request(api_base, token, "GET", f"/repos/{repo}/releases/{release_id}")
    elif tag_name:
        release = github_request(
            api_base,
            token,
            "GET",
            f"/repos/{repo}/releases/tags/{urllib.parse.quote(tag_name, safe='')}",
        )
    else:
        return
    if not isinstance(release, dict) or not release.get("id"):
        return

    body = str(release.get("body") or "")
    resolved_tag = str(release.get("tag_name") or tag_name or "main")
    base_tag = parse_compare_base_tag(body)
    credits_data = collect_release_contributors(
        repo=repo,
        base_tag=base_tag,
        head_ref=resolved_tag,
        referenced_shas=extract_referenced_commit_shas(body),
        api_base=api_base,
        token=token,
        include_new_contributors=True,
    )
    new_body = enrich_notes(body, credits_data)
    if new_body != body:
        github_request(
            api_base,
            token,
            "PATCH",
            f"/repos/{repo}/releases/{release['id']}",
            {"body": new_body},
        )
        print(f"Updated GitHub Release {resolved_tag} with contributor credits.")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Credit human contributors in release PRs and notes.")
    parser.add_argument("--tag", help="Explicit release tag (e.g. v0.2.0) to credit idempotently")
    args = parser.parse_args(argv)

    repo = os.environ.get("GITHUB_REPOSITORY", "").strip()
    token = (os.environ.get("GITHUB_TOKEN") or os.environ.get("GH_TOKEN") or "").strip()
    api_base = os.environ.get("GITHUB_API_URL", DEFAULT_API_BASE).strip() or DEFAULT_API_BASE
    if not repo or not token:
        print("error: GITHUB_REPOSITORY and GITHUB_TOKEN are required", file=sys.stderr)
        return 1

    if args.tag:
        _credit_github_release(repo=repo, tag_name=args.tag, release_id=None, api_base=api_base, token=token)
        return 0

    if os.environ.get("PRS_CREATED", "").lower() == "true":
        pr_json = os.environ.get("PR_JSON", "").strip()
        if pr_json:
            _credit_release_pr(repo=repo, pr_info=json.loads(pr_json), api_base=api_base, token=token)

    if os.environ.get("RELEASE_CREATED", "").lower() == "true":
        _credit_github_release(
            repo=repo,
            tag_name=os.environ.get("TAG_NAME", "").strip() or None,
            release_id=os.environ.get("RELEASE_ID", "").strip() or None,
            api_base=api_base,
            token=token,
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
