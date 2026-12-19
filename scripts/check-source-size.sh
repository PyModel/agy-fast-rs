#!/usr/bin/env bash
set -euo pipefail

# Apply the limit as legacy files are touched. Only maintained code belongs here.
base=${GITHUB_BASE_REF:-main}
if [[ ${GITHUB_EVENT_NAME:-} == push ]]; then
  base=${PUSH_BASE:?Missing previous commit}
  if [[ $base =~ ^[0-9a-f]{40}$ ]] && ! git cat-file -e "$base^{commit}" 2>/dev/null; then
    git fetch --no-tags origin "$base"
  fi
elif git rev-parse --verify --quiet "origin/$base" >/dev/null; then
  base="origin/$base"
fi
if git merge-base "$base" HEAD >/dev/null 2>&1; then
  base=$(git merge-base "$base" HEAD)
else
  echo "Missing base for source size check: $base" >&2
  exit 1
fi
paths=('src/*.rs' 'tests/*.rs' 'scripts/*.sh' 'scripts/*.py' 'evals/*.sh' 'evals/*.py')
files=$(mktemp)
trap 'rm -f "$files"' EXIT
git diff --name-only --diff-filter=ACMRT -z "$base" -- "${paths[@]}" >"$files"
git ls-files --others --exclude-standard -z -- "${paths[@]}" >>"$files"
status=0
while IFS= read -r -d '' file; do
  if [[ -f $file ]] && (( $(awk 'END { print NR }' "$file") > 1000 )); then
    echo "$file exceeds 1000 lines" >&2
    status=1
  fi
done <"$files"
exit "$status"
