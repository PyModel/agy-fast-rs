#!/usr/bin/env bash
set -euo pipefail
# Unix (macOS / Linux) bootstrap installer -> verifies SHA-256 and delegates to `agy-fast-mcp install`.
REPO="${AGY_FAST_REPO:-PyModel/agy-fast-rs}" VERSION="${AGY_FAST_VERSION:-latest}"
LOCAL_BIN="" LOCAL_ARCHIVE="" LOCAL_CHECKSUM="" FROM_SOURCE=0 UNINSTALL=0 QUIET=0 DRY_RUN=0 USE_EMBEDDED_BUNDLE=0 HAS_PATH_FORWARD_ARG=0
FORWARD_ARGS=()
usage() { printf 'agy-fast-rs installer (macOS / Linux)\nUsage: install.sh [--version <tag|latest>] [--repo <owner/repo>] [--bin <path>] [--archive <tar.gz> --checksum <sha256>] [--from-source] [--uninstall] [agy-fast install flags]\n'; }
log() { if [[ "$QUIET" -eq 0 ]]; then printf '%s\n' "$*"; fi; }
die() { printf 'ERROR: %s\n' "$*" >&2; exit 1; }
while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    --version) [[ $# -ge 2 ]] || die "Missing value after --version"; VERSION="$2"; shift 2 ;;
    --version=*) VERSION="${1#--version=}"; shift ;;
    --repo) [[ $# -ge 2 ]] || die "Missing value after --repo"; REPO="$2"; shift 2 ;;
    --repo=*) REPO="${1#--repo=}"; shift ;;
    --bin) [[ $# -ge 2 ]] || die "Missing value after --bin"; LOCAL_BIN="$2"; shift 2 ;;
    --bin=*) LOCAL_BIN="${1#--bin=}"; shift ;;
    --archive) [[ $# -ge 2 ]] || die "Missing value after --archive"; LOCAL_ARCHIVE="$2"; shift 2 ;;
    --archive=*) LOCAL_ARCHIVE="${1#--archive=}"; shift ;;
    --checksum) [[ $# -ge 2 ]] || die "Missing value after --checksum"; LOCAL_CHECKSUM="$2"; shift 2 ;;
    --checksum=*) LOCAL_CHECKSUM="${1#--checksum=}"; shift ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --dry-run) DRY_RUN=1; FORWARD_ARGS+=("$1"); shift ;;
    -q|--quiet) QUIET=1; FORWARD_ARGS+=("$1"); shift ;;
    --project|--project=*|--target|--target=*|--dir|--dir=*|--bin-shim-dir|--bin-shim-dir=*) HAS_PATH_FORWARD_ARG=1; FORWARD_ARGS+=("$1"); shift ;;
    *) FORWARD_ARGS+=("$1"); shift ;;
  esac
done
detect_target_triple() {
  local os arch; os="$(uname -s)"; arch="$(uname -m)"
  case "$os" in
    Darwin)
      if [[ ("$arch" == "x86_64" || "$arch" == "amd64") && "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" == "1" ]]; then arch="arm64"; fi
      case "$arch" in arm64|aarch64) printf 'aarch64-apple-darwin' ;; x86_64|amd64) printf 'x86_64-apple-darwin' ;; *) die "Unsupported macOS arch: $arch" ;; esac ;;
    Linux) case "$arch" in x86_64|amd64) printf 'x86_64-unknown-linux-musl' ;; arm64|aarch64) printf 'aarch64-unknown-linux-musl' ;; *) die "Unsupported Linux arch: $arch" ;; esac ;;
    *) die "Unsupported OS: $os (use scripts/install.ps1 on Windows)" ;;
  esac
}
make_work_dir() { mktemp -d "${TMPDIR:-/tmp}/agy-fast-install.XXXXXX" 2>/dev/null || mktemp -d /tmp/agy-fast-install.XXXXXX || die "Cannot create a temporary directory in ${TMPDIR:-/tmp} or /tmp"; }
# Gatekeeper kills a quarantined binary, so say why before the install fails without a cause.
assert_not_quarantined() {
  if [[ "$(uname -s)" == "Darwin" ]] && xattr -p com.apple.quarantine "$1" >/dev/null 2>&1; then
    die "macOS quarantined $1, because a browser or Finder unpacked it, and will not run it. Use the one-line installer from the README, or pass the downloaded .tar.gz with --archive and --checksum."
  fi
}
verify_sha256() {
  local archive="$1" checksum_file="$2" expected actual
  [[ -f "$archive" ]] || die "Archive not found: $archive"
  [[ -f "$checksum_file" ]] || die "Checksum file not found: $checksum_file"
  expected="$(awk 'NF >= 1 { print tolower($1); exit }' "$checksum_file")"
  [[ "$expected" =~ ^[0-9a-f]{64}$ ]] || die "Invalid SHA-256 checksum format in $checksum_file"
  if command -v sha256sum >/dev/null 2>&1; then actual="$(sha256sum "$archive" | awk '{print tolower($1)}')"
  elif command -v shasum >/dev/null 2>&1; then actual="$(shasum -a 256 "$archive" | awk '{print tolower($1)}')"
  elif command -v openssl >/dev/null 2>&1; then actual="$(openssl dgst -sha256 "$archive" | awk '{print tolower($NF)}')"
  else die "No SHA-256 tool found (expected sha256sum, shasum, or openssl)"; fi
  [[ "$actual" == "$expected" ]] || die "SHA-256 checksum mismatch for $archive (expected $expected, got $actual)"
  log "Verified SHA-256 checksum: ${actual:0:16}..."
}
extract_archive_safely() {
  local archive="$1" dest="$2" listing types
  listing="$(tar -tzf "$archive")" || die "Failed to list archive: $archive"
  # Only a count of 0 passes. grep -q stops at the first match, and pipefail then reports the killed printf as no match.
  [[ "$(printf '%s\n' "$listing" | grep -Ec '(^/|(^|/)\.\.(/|$))')" == 0 ]] || die "Archive contains unsafe path entries: $archive"
  types="$(LC_ALL=C tar -tvzf "$archive")" || die "Failed to inspect archive members: $archive"
  [[ "$(printf '%s\n' "$types" | grep -Ec '^[^d-]')" == 0 ]] || die "Archive contains links or special files: $archive"
  tar --no-same-owner --no-same-permissions -xzf "$archive" -C "$dest" 2>/dev/null || tar -xzf "$archive" -C "$dest"
}
download_release_file() {
  local url="$1" dest="$2" code=""; rm -f "$dest"
  if ! code="$(curl --proto '=https' --tlsv1.2 -sSL --retry 3 --retry-delay 2 --connect-timeout 15 -w '%{http_code}' -o "$dest" "$url")"; then rm -f "$dest"; printf '000'; return 0; fi
  if [[ ! "$code" =~ ^2[0-9][0-9]$ ]]; then rm -f "$dest"; fi
  printf '%s' "${code:-000}"
}
linux_host_supports_glibc() { [[ "$(ldd --version 2>&1 || true)" =~ (GLIBC|glibc|GNU libc) ]] || [[ -e /lib64/ld-linux-x86-64.so.2 || -e /lib/ld-linux-aarch64.so.1 || -e /lib/x86_64-linux-gnu/libc.so.6 || -e /lib/aarch64-linux-gnu/libc.so.6 ]]; }
find_latest_tag_with_assets() {
  local payload=""
  payload="$(curl --proto '=https' --tlsv1.2 -fsSL --connect-timeout 10 --max-time 15 -H 'Accept: application/vnd.github+json' -H 'User-Agent: agy-fast-installer' "https://api.github.com/repos/$1/releases?per_page=10" 2>/dev/null || true)"
  [[ -n "$payload" ]] || return 0
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$payload" | python3 -c 'import json,sys;a,c=sys.argv[1:3];print(next((r["tag_name"] for r in json.load(sys.stdin) if isinstance(r,dict) and not r.get("draft") and not r.get("prerelease") and {x.get("name") for x in r.get("assets",[]) if isinstance(x,dict)}>={a,c} and isinstance(r.get("tag_name"),str) and r["tag_name"]),""),end="")' "$2" "$3" 2>/dev/null || true
  elif command -v jq >/dev/null 2>&1; then
    printf '%s' "$payload" | jq -r --arg a "$2" --arg c "$3" '[.[]|select((.draft|not) and (.prerelease|not) and (.assets|map(.name)|index($a))!=null and (.assets|map(.name)|index($c))!=null)][0].tag_name//empty' 2>/dev/null || true
  fi
}
# Sets SELECTED_DIR to the plugin directory that --project, --target or --dir selects, as the CLI reads them.
SELECTED_DIR="" SELECTED_KIND=""
select_dir() {
  local arg prev=""
  for arg in ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"} ""; do
    case "$prev" in
      --project) SELECTED_KIND=project SELECTED_DIR="."; if [[ -n "$arg" && "$arg" != -* ]]; then SELECTED_DIR="$arg"; fi ;;
      --target|--dir) SELECTED_KIND=target SELECTED_DIR="$arg" ;;
    esac
    case "$arg" in
      --project=*) SELECTED_KIND=project SELECTED_DIR="${arg#--project=}" ;;
      --target=*|--dir=*) SELECTED_KIND=target SELECTED_DIR="${arg#--*=}" ;;
    esac
    prev="$arg"
  done
  case "$SELECTED_DIR" in '~') SELECTED_DIR="$HOME" ;; '~/'*) SELECTED_DIR="$HOME/${SELECTED_DIR#"~/"}" ;; esac
  if [[ "$SELECTED_KIND" == project ]]; then SELECTED_DIR="$SELECTED_DIR/.agents/plugins/agy-fast"; fi
}
if [[ "$UNINSTALL" -eq 1 ]]; then
  # The CLI installs in ~/.gemini and copies the plugin into the profile that GEMINI_HOME names.
  GLOBAL_DIR="$HOME/.gemini/config/plugins/agy-fast" PROFILE_DIR="${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast" UNINSTALLER=""
  select_dir
  if [[ -n "$LOCAL_BIN" && -x "$LOCAL_BIN" ]]; then UNINSTALLER="$LOCAL_BIN"
  elif [[ -x "$GLOBAL_DIR/bin/agy-fast-mcp" ]]; then UNINSTALLER="$GLOBAL_DIR/bin/agy-fast-mcp"
  elif [[ -x "$PROFILE_DIR/bin/agy-fast-mcp" ]]; then UNINSTALLER="$PROFILE_DIR/bin/agy-fast-mcp"
  elif command -v agy-fast-mcp >/dev/null 2>&1; then UNINSTALLER="agy-fast-mcp"
  elif [[ "$SELECTED_KIND" == target && -x "$SELECTED_DIR/bin/agy-fast-mcp" ]]; then UNINSTALLER="$SELECTED_DIR/bin/agy-fast-mcp"; fi
  if [[ -n "$UNINSTALLER" ]]; then exec "$UNINSTALLER" uninstall --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}; fi
  PLUGIN_DIR="${SELECTED_DIR:-$GLOBAL_DIR}"; if [[ -z "$SELECTED_DIR" && ! -e "$PLUGIN_DIR" ]]; then PLUGIN_DIR="$PROFILE_DIR"; fi
  if [[ ! -e "$PLUGIN_DIR" && ! -L "$PLUGIN_DIR" ]]; then log "Nothing to remove (agy-fast is not installed in $PLUGIN_DIR)."; exit 0; fi
  if [[ "$SELECTED_KIND" == project ]]; then die "No agy-fast-mcp outside the project, and the one in $PLUGIN_DIR is not started, because a project can bring its own. Pass a program that you trust with --bin, or delete $PLUGIN_DIR."; fi
  die "agy-fast-mcp binary not found; run the installer again and then --uninstall, or remove $PLUGIN_DIR manually."
fi
WORK_DIR="" RESOLVED_BIN=""
trap 'if [[ -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then rm -rf "$WORK_DIR"; fi' EXIT
if [[ -n "$LOCAL_BIN" ]]; then
  [[ -f "$LOCAL_BIN" && -x "$LOCAL_BIN" ]] || die "Local binary not found or not executable: $LOCAL_BIN"; assert_not_quarantined "$LOCAL_BIN"; RESOLVED_BIN="$LOCAL_BIN"
elif [[ "$FROM_SOURCE" -eq 1 ]]; then
  REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"; [[ -f "$REPO_ROOT/Cargo.toml" ]] || die "--from-source must be run from an agy-fast-rs checkout"
  if [[ "$DRY_RUN" -eq 1 ]]; then log "[dry-run] Would run: cargo build --manifest-path \"$REPO_ROOT/Cargo.toml\" --release --locked --bin agy-fast-mcp"; log "[dry-run] Would run: \"$REPO_ROOT/target/release/agy-fast-mcp\" install --bin-shim ${FORWARD_ARGS[*]:-}"; exit 0; fi
  command -v cargo >/dev/null 2>&1 || die "cargo not found on PATH"
  log "Building agy-fast-mcp release binary from $REPO_ROOT..."
  cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --release --locked --bin agy-fast-mcp; RESOLVED_BIN="$REPO_ROOT/target/release/agy-fast-mcp"
elif [[ -n "$LOCAL_ARCHIVE" ]]; then
  [[ -n "$LOCAL_CHECKSUM" ]] || die "--archive requires --checksum for fail-closed SHA-256 verification"
  verify_sha256 "$LOCAL_ARCHIVE" "$LOCAL_CHECKSUM"; WORK_DIR="$(make_work_dir)"
  extract_archive_safely "$LOCAL_ARCHIVE" "$WORK_DIR"; RESOLVED_BIN="$(find "$WORK_DIR" -type f -name 'agy-fast-mcp' | head -n 1 || true)"
  [[ -n "$RESOLVED_BIN" ]] || die "Archive did not contain an agy-fast-mcp binary"; chmod 0755 "$RESOLVED_BIN"; USE_EMBEDDED_BUNDLE=1
else
  command -v curl >/dev/null 2>&1 || die "curl is required"; command -v tar >/dev/null 2>&1 || die "tar is required"
  TRIPLE="$(detect_target_triple)" ARCHIVE_NAME="agy-fast-rs-${TRIPLE}.tar.gz" CHECKSUM_NAME="agy-fast-rs-${TRIPLE}.tar.gz.sha256"
  if [[ "$VERSION" == "latest" ]]; then BASE_URL="https://github.com/${REPO}/releases/latest/download"
  else TAG="$VERSION"; if [[ "$TAG" != v* ]]; then TAG="v${TAG}"; fi; BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"; fi
  ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}" CHECKSUM_URL="${BASE_URL}/${CHECKSUM_NAME}"
  if [[ "$DRY_RUN" -eq 1 ]]; then log "[dry-run] Would download ${ARCHIVE_URL}"; log "[dry-run] Would verify SHA-256 against ${CHECKSUM_URL}"; log "[dry-run] Would run: agy-fast-mcp install --bin-shim ${FORWARD_ARGS[*]:-}"; exit 0; fi
  WORK_DIR="$(make_work_dir)"; log "Downloading ${ARCHIVE_NAME} (${VERSION}) from ${REPO}..."
  HTTP_CODE="$(download_release_file "$ARCHIVE_URL" "$WORK_DIR/$ARCHIVE_NAME")"
  if [[ "$HTTP_CODE" == "404" && "$VERSION" == "latest" && "$TRIPLE" == *-unknown-linux-musl ]] && linux_host_supports_glibc; then
    GNU_TRIPLE="${TRIPLE%-musl}-gnu" GNU_ARCHIVE="agy-fast-rs-${GNU_TRIPLE}.tar.gz"; GNU_CODE="$(download_release_file "${BASE_URL}/${GNU_ARCHIVE}" "$WORK_DIR/$GNU_ARCHIVE")"
    if [[ "$GNU_CODE" =~ ^2[0-9][0-9]$ ]]; then TRIPLE="$GNU_TRIPLE" ARCHIVE_NAME="$GNU_ARCHIVE" CHECKSUM_NAME="${GNU_ARCHIVE}.sha256" ARCHIVE_URL="${BASE_URL}/${GNU_ARCHIVE}" CHECKSUM_URL="${BASE_URL}/${GNU_ARCHIVE}.sha256" HTTP_CODE="$GNU_CODE"; fi
  fi
  if [[ "$HTTP_CODE" == "404" && "$VERSION" == "latest" ]]; then
    FALLBACK_TAG="$(find_latest_tag_with_assets "$REPO" "$ARCHIVE_NAME" "$CHECKSUM_NAME")"
    if [[ -z "$FALLBACK_TAG" && "$TRIPLE" == *-unknown-linux-musl ]] && linux_host_supports_glibc; then
      GNU_TRIPLE="${TRIPLE%-musl}-gnu" GNU_ARCHIVE="agy-fast-rs-${GNU_TRIPLE}.tar.gz"; FALLBACK_TAG="$(find_latest_tag_with_assets "$REPO" "$GNU_ARCHIVE" "${GNU_ARCHIVE}.sha256")"
      if [[ -n "$FALLBACK_TAG" ]]; then TRIPLE="$GNU_TRIPLE" ARCHIVE_NAME="$GNU_ARCHIVE" CHECKSUM_NAME="${GNU_ARCHIVE}.sha256"; fi
    fi
    if [[ -n "$FALLBACK_TAG" ]]; then
      log "Latest release is missing ${ARCHIVE_NAME}; falling back to ${FALLBACK_TAG}..."
      BASE_URL="https://github.com/${REPO}/releases/download/${FALLBACK_TAG}" ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}" CHECKSUM_URL="${BASE_URL}/${CHECKSUM_NAME}"
      HTTP_CODE="$(download_release_file "$ARCHIVE_URL" "$WORK_DIR/$ARCHIVE_NAME")"
    fi
  fi
  if [[ ! "$HTTP_CODE" =~ ^2[0-9][0-9]$ ]]; then
    if [[ "$HTTP_CODE" == "404" ]]; then
      if [[ "$VERSION" == "latest" ]]; then die "Release asset not found (HTTP 404): ${ARCHIVE_URL} — check https://github.com/${REPO}/releases or pass --version <tag>"
      else die "Release asset not found (HTTP 404): ${ARCHIVE_URL} — check https://github.com/${REPO}/releases/tag/${TAG}"; fi
    fi
    if [[ "$HTTP_CODE" == "000" ]]; then die "Cannot reach ${ARCHIVE_URL}. Check the network and proxy settings, or install offline with --archive <tar.gz> --checksum <sha256 file>."; fi
    die "Failed to download ${ARCHIVE_URL} (HTTP ${HTTP_CODE})"
  fi
  CHECKSUM_CODE="$(download_release_file "$CHECKSUM_URL" "$WORK_DIR/$CHECKSUM_NAME")"
  [[ "$CHECKSUM_CODE" =~ ^2[0-9][0-9]$ ]] || die "Failed to download SHA-256 checksum ${CHECKSUM_URL} (HTTP ${CHECKSUM_CODE})"
  verify_sha256 "$WORK_DIR/$ARCHIVE_NAME" "$WORK_DIR/$CHECKSUM_NAME"; extract_archive_safely "$WORK_DIR/$ARCHIVE_NAME" "$WORK_DIR"
  RESOLVED_BIN="$(find "$WORK_DIR" -type f -name 'agy-fast-mcp' | head -n 1 || true)"
  [[ -n "$RESOLVED_BIN" ]] || die "Downloaded archive did not contain agy-fast-mcp"; chmod 0755 "$RESOLVED_BIN"; USE_EMBEDDED_BUNDLE=1
fi
log "Running agy-fast-mcp install --bin-shim..."
if [[ "$USE_EMBEDDED_BUNDLE" -eq 1 ]]; then
  if [[ "$HAS_PATH_FORWARD_ARG" -eq 0 && -n "$WORK_DIR" ]]; then
    mkdir -p "$WORK_DIR/run-cwd"
    (cd "$WORK_DIR/run-cwd" && exec env -u PLUGIN_ROOT -u AGY_PLUGIN_ROOT AGY_FAST_PLUGIN_SOURCE=embedded "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"})
  else env -u PLUGIN_ROOT -u AGY_PLUGIN_ROOT AGY_FAST_PLUGIN_SOURCE=embedded "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}; fi
else "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}; fi
