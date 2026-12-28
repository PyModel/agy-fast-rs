"""Keep a release's upgrade instructions in sync across Release Please outputs."""

from __future__ import annotations

import json
import re
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
REVIEWS = ROOT / ".github" / "release-notes"
RELEASE = re.compile(r"^## \[\d+\.\d+\.\d+\].*/compare/(v[0-9]+\.[0-9]+\.[0-9]+)\.\.\.v[0-9]+\.[0-9]+\.[0-9]+\)")
BREAKING = "### ⚠ BREAKING CHANGES"
FOOTER = re.compile(r"^BREAKING[ -]CHANGE:", re.MULTILINE)
PROJECT = re.escape("https://github.com/PyModel/agy-fast-rs")
COMMIT = re.compile(PROJECT + r"/commit/([a-f0-9]{40})\)")
PR_LINK = re.compile(PROJECT + r"/(?:issues|pull)/(\d+)\)")


def _unique_keys(pairs: list[tuple[str, str]]) -> dict[str, str]:
    data = dict(pairs)
    if len(pairs) != len(data):
        raise ValueError("Duplicate source bullet in release notes")
    return data


def _replacements(path: Path) -> dict[str, str]:
    """Use the exact generated bullet as the key. Never match on position or scope."""
    data = json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=_unique_keys)
    if not isinstance(data, dict) or not data or not all(
        isinstance(s, str) and s and s.strip() == s and len(s.splitlines()) == 1
        for s in (*data, *data.values())
    ):
        raise ValueError(f"Map each generated bullet to one line of upgrade instructions in {path.name}")
    if len(set(data.values())) != len(data) or any(data.get(v, v) != v for v in data.values()):
        raise ValueError(f"Duplicate or chained replacements in {path.name}")
    return data


def _check_squashes(root: Path, release: str, bullets: set[str]) -> None:
    # A squash can contain superseded BREAKING CHANGE footers. Release Please selects just one.
    shas = sorted(set(COMMIT.findall(release)))
    if not shas:
        return
    log = subprocess.run(
        ["git", "log", "--no-walk", "-z", "--format=%B", *shas, "--"],
        cwd=root, capture_output=True, encoding="utf-8", errors="replace", timeout=15,
    )
    if log.returncode:
        raise ValueError("Cannot read the linked release commits. Fetch the full Git history and retry.")
    linked = set(PR_LINK.findall("\n".join(bullets)))
    for message in log.stdout.split("\0"):
        if len(FOOTER.findall(message)) < 2:
            continue
        pr = re.search(r"\(#(\d+)\)$", message.splitlines()[0])
        if pr and pr[1] not in linked:
            raise ValueError(f"PR #{pr[1]} has several breaking change declarations. "
                             "Describe the shipped behavior and link that PR in the upgrade notes.")


def render_notes(text: str, reviews: Path = REVIEWS, *, check_root: Path | None = None) -> str:
    """Render only the newest release. Leave new bullets visible for the PR gate."""
    lines = text.splitlines(keepends=True)
    for start, line in enumerate(lines):
        match = RELEASE.match(line)
        if match:
            base = match[1]
            break
        if line.startswith("## [") and not line.startswith("## [Unreleased]"):
            raise ValueError("Missing version and base tag in release notes")
    else:
        if check_root is not None or BREAKING in text:
            raise ValueError("Missing version and base tag in release notes")
        return text
    end = next((i for i in range(start + 1, len(lines)) if lines[i].startswith("## ")), len(lines))
    sections = [i for i in range(start, end) if lines[i].rstrip() == BREAKING]
    path = reviews / f"{base}.json"
    if not sections and not path.exists():
        return text
    if len(sections) != 1:
        raise ValueError(f"Expected one breaking changes section for {path.name}")

    reviewed = _replacements(path) if path.exists() else {}
    seen: set[str] = set()
    stop = end
    for i in range(sections[0] + 1, end):
        line = lines[i].rstrip("\r\n")
        if line.startswith("### ") or line == "---":
            stop = i
            break
        if not line.strip() or (line.startswith("<!--") and line.endswith("-->")):
            continue
        if not line.startswith("* "):
            raise ValueError(f"Expected one Markdown bullet per breaking change for {path.name}")
        note = reviewed.get(line[2:], line[2:])
        if note in seen:
            raise ValueError(f"Duplicate breaking change for {path.name}")
        seen.add(note)
        lines[i] = "* " + note + lines[i][len(line):]

    if check_root is not None:
        if not seen or not seen.issuperset(reviewed.values()):
            raise ValueError(f"Missing upgrade instructions from .github/release-notes/{path.name}")
        other_lines = lines[start:sections[0]] + lines[stop:end]
        subjects = {
            line[2:].partition(" ([")[0] for line in other_lines
            if line.startswith("* ") and "/commit/" in line
        }
        if any(note.partition(" ([")[0] in subjects for note in seen):
            raise ValueError(f"A breaking change repeats a commit title. In .github/release-notes/{path.name}, "
                             "map the generated bullet without '* ' to the upgrade instructions.")
        _check_squashes(check_root, "".join(lines[start:end]), seen)
    return "".join(lines)


def check_changelog(path: Path, reviews: Path = REVIEWS) -> None:
    current = path.read_text(encoding="utf-8")
    if render_notes(current, reviews, check_root=path.parent) != current:
        raise ValueError("CHANGELOG.md still contains generated breaking changes. "
                         "Regenerate the release PR with the reviewed upgrade instructions.")


if __name__ == "__main__":
    try:
        check_changelog(ROOT / "CHANGELOG.md")
    except (OSError, ValueError, subprocess.TimeoutExpired) as error:
        raise SystemExit(f"Release notes check failed: {error}") from error
