"""Mirror recent official agy releases for installer and integration reviews."""

import argparse
import hashlib
import json
import re
import subprocess
from datetime import datetime
from pathlib import Path

REPO = "google-antigravity/antigravity-cli"
URL = f"https://github.com/{REPO}"
DEST = Path(__file__).resolve().parents[1] / "upstream"
RELEVANT = re.compile(
    r"`--[a-z0-9-]+|\b(?:MCP|AGENTS\.md|agy|plugins?|hooks?|sandbox|JSON|stream-json|"
    r"print mode|rules|quota|rate limits?|skills?)\b", re.I
)
VERSION = r"v?\d+\.\d+\.\d+"


def fetch(resource):
    return subprocess.check_output(
        ["gh", "api", "--hostname", "github.com", "-H", "Accept: application/vnd.github.raw+json",
         f"repos/{REPO}/{resource}"], timeout=45
    )


def snapshot(latest, releases, raw):
    sections = {}
    parts = re.split(r"^##[ \t]+([^\n]+)\n", raw.decode("utf-8"), flags=re.M)
    for heading, body in zip(parts[1::2], parts[2::2]):
        version = heading.strip().removeprefix("v")
        if version in sections:
            raise ValueError("Duplicate changelog heading")
        sections[version] = body.strip()

    tracked = []
    highlights = {}
    for release in [latest, *releases]:
        if release["draft"] or release["prerelease"]:
            continue
        tag = release["tag_name"]
        if not re.fullmatch(VERSION, tag, re.ASCII):
            raise ValueError("Invalid agy release tag")
        if any(row["tag"] == tag for row in tracked):
            continue
        published = datetime.fromisoformat(release["published_at"].replace("Z", "+00:00"))
        version = tag.removeprefix("v")
        notes = sections.get(version)
        if not notes:
            raise ValueError(f"Missing official changelog section for {tag}")
        bullets = re.findall(r"^- (.*(?:\n[ \t]+.*)*)", notes, re.M)
        if not bullets:
            raise ValueError(f"No changelog bullets for {tag}")
        highlights[tag] = [bullet for bullet in bullets if RELEVANT.search(bullet)]
        tracked.append({
            "version": version,
            "tag": tag,
            "publishedAt": published.isoformat().replace("+00:00", "Z"),
            "url": f"{URL}/releases/tag/{tag}",
            "highlightCount": len(highlights[tag]),
        })
        if len(tracked) == 10:
            break
    if not tracked or tracked[0]["tag"] != latest["tag_name"]:
        raise ValueError("Expected a stable latest release")

    first = tracked[0]
    state = {
        "upstreamRepo": REPO,
        "latestVersion": first["version"],
        "latestTag": first["tag"],
        "latestReleaseUrl": first["url"],
        "publishedAt": first["publishedAt"],
        "changelogSha256": hashlib.sha256(raw).hexdigest(),
        "trackedReleases": tracked,
    }
    lines = [
        "# Antigravity CLI release notes", "",
        f"Latest stable `agy` release: [{first['tag']}]({first['url']}) ({first['publishedAt'][:10]}).", "",
        f"Selected CLI, plugin and MCP changes from Google's [official changelog]({URL}/blob/main/CHANGELOG.md). "
        "Follow each version link for full notes. See the [project changelog](../CHANGELOG.md) for agy-fast.", "",
        "The [sync workflow](../.github/workflows/sync-agy-upstream.yml) checks every six hours. "
        "Run `python3 scripts/sync_agy_changelog.py --check` with GitHub CLI to check for changes. "
        "Omit `--check` to refresh both files.", "",
    ]
    for row in tracked:
        tag = row["tag"]
        lines.extend([f"## [{tag}]({row['url']}) · {row['publishedAt'][:10]}", ""])
        lines.extend(f"- {item}" for item in highlights[tag])
        if not highlights[tag]:
            lines.append("No matching changes in this release.")
        lines.append("")
    return {"agy-cli-state.json": json.dumps(state, indent=2) + "\n",
            "AGY_CLI_CHANGELOG.md": "\n".join(lines)}


def sync(directory, files, check):
    changed = False
    for name, content in files.items():
        path = directory / name
        if path.exists() and path.read_bytes() == content.encode():
            continue
        changed = True
        if not check:
            directory.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content.encode())
    return changed


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="exit 1 on drift without writing")
    args = parser.parse_args()
    latest = json.loads(fetch("releases/latest"))
    releases = json.loads(fetch("releases?per_page=15"))
    files = snapshot(latest, releases, fetch("contents/CHANGELOG.md?ref=main"))
    changed = sync(DEST, files, args.check)
    print(f"agy {latest['tag_name']}: {'changes detected' if changed else 'up to date'}")
    return int(changed and args.check)


if __name__ == "__main__":
    raise SystemExit(main())
