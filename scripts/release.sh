#!/usr/bin/env bash
set -euo pipefail

# SemVer release helper (manual fallback to Release Please).
# Validates exact next patch/minor/major progression, restores mutated files on any failure,
# and never pushes commits or tags automatically.

usage() {
  cat <<'EOF'
Usage: scripts/release.sh [--dry-run] [--next | --version X.Y.Z]

Bumps Cargo.toml, plugin.json, .release-please-manifest.json, site/index.html, and Cargo.lock
in strict SemVer steps, runs scripts/check.sh, and creates a local release
commit + annotated vX.Y.Z tag without pushing.

Options:
  --next             Bump minor version by +1 (default: X.Y.Z -> X.(Y+1).0)
  --version X.Y.Z    Explicit next SemVer (next patch, minor, or major)
  --dry-run          Print planned version and files without mutating git or disk
  -h, --help         Show this help
EOF
}

DRY_RUN=0
EXPLICIT_VERSION=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    --next)
      EXPLICIT_VERSION=""
      shift
      ;;
    --version)
      if [[ $# -lt 2 ]]; then
        echo "error: --version requires a value (e.g. 0.2.0)" >&2
        exit 2
      fi
      EXPLICIT_VERSION="$2"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

if [[ -d "${HOME:-}/.cargo/bin" ]]; then
  export PATH="${HOME}/.cargo/bin:${PATH}"
fi

CURRENT="$(sed -nE 's/^version = "([0-9]+\.[0-9]+\.[0-9]+)"$/\1/p' Cargo.toml | head -n1)"
if [[ ! "$CURRENT" =~ ^([0-9]+)\.([0-9]+)\.([0-9]+)$ ]]; then
  echo "error: expected Cargo.toml version in X.Y.Z SemVer format, found '${CURRENT}'" >&2
  exit 1
fi
CUR_MAJOR="${BASH_REMATCH[1]}"
CUR_MINOR="${BASH_REMATCH[2]}"
CUR_PATCH="${BASH_REMATCH[3]}"
NEXT_PATCH="${CUR_MAJOR}.${CUR_MINOR}.$((CUR_PATCH + 1))"
NEXT_MINOR="${CUR_MAJOR}.$((CUR_MINOR + 1)).0"
NEXT_MAJOR="$((CUR_MAJOR + 1)).0.0"

if [[ -n "$EXPLICIT_VERSION" ]]; then
  if [[ "$EXPLICIT_VERSION" != "$NEXT_PATCH" && "$EXPLICIT_VERSION" != "$NEXT_MINOR" && "$EXPLICIT_VERSION" != "$NEXT_MAJOR" ]]; then
    echo "error: release version must advance to ${NEXT_PATCH}, ${NEXT_MINOR}, or ${NEXT_MAJOR}, got '${EXPLICIT_VERSION}'" >&2
    exit 2
  fi
  TARGET="$EXPLICIT_VERSION"
else
  TARGET="$NEXT_MINOR"
fi

TAG="v${TARGET}"
if git rev-parse "refs/tags/${TAG}" >/dev/null 2>&1; then
  echo "error: git tag ${TAG} already exists" >&2
  exit 1
fi

if [[ "$DRY_RUN" -eq 1 ]]; then
  echo "dry-run: current=${CURRENT} target=${TARGET} tag=${TAG}"
  echo "dry-run: would update Cargo.toml, Cargo.lock, plugin.json, .release-please-manifest.json, site/index.html"
  exit 0
fi

BRANCH="$(git branch --show-current)"
if [[ "$BRANCH" != "main" ]]; then
  echo "error: releases must be cut from 'main' (current branch: '${BRANCH}')" >&2
  exit 1
fi

if [[ -n "$(git status --porcelain)" ]]; then
  echo "error: working tree is not clean; commit or stash changes before cutting a release" >&2
  exit 1
fi

BACKUP_DIR="$(mktemp -d)"
MUTATED=(Cargo.toml Cargo.lock plugin.json .release-please-manifest.json site/index.html)
mkdir "$BACKUP_DIR/site"
for f in "${MUTATED[@]}"; do
  cp "$f" "$BACKUP_DIR/$f"
done

COMMITTED=0
restore_on_error() {
  local rc=$?
  if [[ "$COMMITTED" -eq 0 ]]; then
    for f in "${MUTATED[@]}"; do
      if [[ -f "$BACKUP_DIR/$f" ]]; then
        cp "$BACKUP_DIR/$f" "$f"
      fi
    done
  fi
  rm -rf "$BACKUP_DIR"
  return "$rc"
}
trap restore_on_error EXIT

python3 - "$CURRENT" "$TARGET" <<'PY'
import json
import re
import sys
from pathlib import Path

cur, nxt = sys.argv[1], sys.argv[2]

cargo = Path("Cargo.toml").read_text(encoding="utf-8")
updated_cargo, count = re.subn(
    rf'^(version\s*=\s*"){re.escape(cur)}(")$',
    rf'\g<1>{nxt}\g<2>',
    cargo,
    count=1,
    flags=re.MULTILINE,
)
if count != 1:
    raise SystemExit("failed to bump Cargo.toml version")
Path("Cargo.toml").write_text(updated_cargo, encoding="utf-8")

plugin_path = Path("plugin.json")
plugin_data = json.loads(plugin_path.read_text(encoding="utf-8"))
plugin_data["version"] = nxt
plugin_path.write_text(json.dumps(plugin_data, indent=2, ensure_ascii=False) + "\n", encoding="utf-8")

manifest_path = Path(".release-please-manifest.json")
manifest_data = json.loads(manifest_path.read_text(encoding="utf-8"))
manifest_data["."] = nxt
manifest_path.write_text(json.dumps(manifest_data, indent=2) + "\n", encoding="utf-8")

page_path = Path("site/index.html")
page = page_path.read_text(encoding="utf-8")
badge = '<span class="brand-version">v{}</span>'
if page.count(badge.format(cur)) != 1:
    raise SystemExit("failed to bump the version in site/index.html")
page_path.write_text(page.replace(badge.format(cur), badge.format(nxt)), encoding="utf-8")
PY

cargo update --workspace --offline
./scripts/check.sh

git add "${MUTATED[@]}"
git commit -m "chore(release): ${TAG}"
git tag -a "${TAG}" -m "Release ${TAG}"
COMMITTED=1

echo "Created local release commit and annotated tag ${TAG}."
echo "Review with 'git show ${TAG}', then push with 'git push origin main ${TAG}'."
