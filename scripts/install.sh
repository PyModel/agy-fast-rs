#!/usr/bin/env bash
set -euo pipefail

# Cross-platform Unix (macOS / Linux) auto-installer for agy-fast-rs.
# Downloads a verified GitHub Release binary (or uses a local binary/archive/source),
# installs the Antigravity plugin (~/.gemini/config/plugins/agy-fast), syncs PATH
# bin shims (~/.local/bin/{agy-fast,agy-fast-mcp}), enables via `agy` CLI when
# present, and runs post-install `doctor` verification.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash
#   curl -fsSL https://raw.githubusercontent.com/PyModel/agy-fast-rs/main/scripts/install.sh | bash -s -- --profile readonly --rules-profile compact
#   ./scripts/install.sh --from-source
#   ./scripts/install.sh --archive ./agy-fast-rs-aarch64-apple-darwin.tar.gz --checksum ./agy-fast-rs-aarch64-apple-darwin.tar.gz.sha256
#   ./scripts/install.sh --uninstall

REPO="${AGY_FAST_REPO:-PyModel/agy-fast-rs}"
VERSION="${AGY_FAST_VERSION:-latest}"
LOCAL_BIN=""
LOCAL_ARCHIVE=""
LOCAL_CHECKSUM=""
FROM_SOURCE=0
UNINSTALL=0
QUIET=0
DRY_RUN=0
USE_EMBEDDED_BUNDLE=0
HAS_PATH_FORWARD_ARG=0
FORWARD_ARGS=()

usage() {
  cat <<'EOF'
agy-fast-rs auto-installer (macOS / Linux)

Usage:
  install.sh [installer-options] [agy-fast-options]

Bootstrap options:
  --version <vX.Y.Z|latest>   Release tag to install (default: latest; env: AGY_FAST_VERSION)
  --repo <owner/repo>         GitHub repository (default: PyModel/agy-fast-rs; env: AGY_FAST_REPO)
  --bin <path>                Install directly from a local agy-fast-mcp binary
  --archive <path.tar.gz>     Install from a local release archive (requires --checksum)
  --checksum <path.sha256>    SHA-256 checksum file matching --archive
  --from-source               Build release binary from local checkout and install
  --uninstall                 Remove installed agy-fast plugin and managed PATH shims
  -h, --help                  Show this help

Forwarded agy-fast install options:
  --project [dir]             Install into <dir>/.agents/plugins/agy-fast
  --target, --dir <dir>       Install into a custom plugin directory
  --bin-shim-dir <dir>        Custom PATH shim directory (default: ~/.local/bin)
  --tool-loading eager|lazy   MCP tool loading mode (default: eager)
  --profile full|readonly|minimal
  --rules-profile default|compact
  --auto-update notify|auto|off
  --channel release|main
  --edits-format auto|array|string
  --spill on|off
  --swarm-rules on|off
  --no-enable                 Skip 'agy plugin enable agy-fast'
  --no-acp                    Skip syncing isolated T3 Code ACP / GEMINI_HOME profiles
  --dry-run                   Preview actions without modifying files
  --force                     Force re-apply
  -q, --quiet                 Reduce output
EOF
}

log() {
  if [[ "$QUIET" -eq 0 ]]; then
    printf '%s\n' "$*"
  fi
}

die() {
  printf 'ERROR: %s\n' "$*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help)
      usage
      exit 0
      ;;
    --version)
      [[ $# -ge 2 ]] || die "Missing value after --version"
      VERSION="$2"
      shift 2
      ;;
    --version=*)
      VERSION="${1#--version=}"
      shift
      ;;
    --repo)
      [[ $# -ge 2 ]] || die "Missing value after --repo"
      REPO="$2"
      shift 2
      ;;
    --repo=*)
      REPO="${1#--repo=}"
      shift
      ;;
    --bin)
      [[ $# -ge 2 ]] || die "Missing value after --bin"
      LOCAL_BIN="$2"
      shift 2
      ;;
    --bin=*)
      LOCAL_BIN="${1#--bin=}"
      shift
      ;;
    --archive)
      [[ $# -ge 2 ]] || die "Missing value after --archive"
      LOCAL_ARCHIVE="$2"
      shift 2
      ;;
    --archive=*)
      LOCAL_ARCHIVE="${1#--archive=}"
      shift
      ;;
    --checksum)
      [[ $# -ge 2 ]] || die "Missing value after --checksum"
      LOCAL_CHECKSUM="$2"
      shift 2
      ;;
    --checksum=*)
      LOCAL_CHECKSUM="${1#--checksum=}"
      shift
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    --uninstall)
      UNINSTALL=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      FORWARD_ARGS+=("$1")
      shift
      ;;
    -q|--quiet)
      QUIET=1
      FORWARD_ARGS+=("$1")
      shift
      ;;
    --project|--project=*|--target|--target=*|--dir|--dir=*|--bin-shim-dir|--bin-shim-dir=*)
      HAS_PATH_FORWARD_ARG=1
      FORWARD_ARGS+=("$1")
      shift
      ;;
    *)
      FORWARD_ARGS+=("$1")
      shift
      ;;
  esac
done

detect_target_triple() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      if [[ "$arch" == "x86_64" || "$arch" == "amd64" ]]; then
        if [[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || true)" == "1" ]]; then
          arch="arm64"
        fi
      fi
      case "$arch" in
        arm64|aarch64) printf 'aarch64-apple-darwin' ;;
        x86_64|amd64)  printf 'x86_64-apple-darwin' ;;
        *) die "Unsupported macOS architecture: $arch" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64)  printf 'x86_64-unknown-linux-musl' ;;
        arm64|aarch64) printf 'aarch64-unknown-linux-musl' ;;
        *) die "Unsupported Linux architecture: $arch" ;;
      esac
      ;;
    *)
      die "Unsupported operating system: $os (use scripts/install.ps1 on Windows)"
      ;;
  esac
}

compute_sha256() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{print tolower($1)}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{print tolower($1)}'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{print tolower($NF)}'
  else
    die "No SHA-256 tool found (expected sha256sum, shasum, or openssl)"
  fi
}

verify_sha256() {
  local archive="$1"
  local checksum_file="$2"
  [[ -f "$archive" ]] || die "Archive not found: $archive"
  [[ -f "$checksum_file" ]] || die "Checksum file not found: $checksum_file"

  local expected actual
  expected="$(awk 'NF >= 1 { print tolower($1); exit }' "$checksum_file")"
  [[ "$expected" =~ ^[0-9a-f]{64}$ ]] || die "Invalid SHA-256 checksum format in $checksum_file"
  actual="$(compute_sha256 "$archive")"
  if [[ "$actual" != "$expected" ]]; then
    die "SHA-256 checksum mismatch for $archive (expected $expected, got $actual)"
  fi
  log "Verified SHA-256 checksum: ${actual:0:16}..."
}

# Fail closed on archive entries that escape the extraction dir or that are
# links/device nodes, then extract without preserving owner/permissions when tar supports it.
extract_archive_safely() {
  local archive="$1"
  local dest="$2"
  local listing types
  listing="$(tar -tzf "$archive")" || die "Failed to list archive: $archive"
  if printf '%s\n' "$listing" | grep -Eq '(^/|(^|/)\.\.(/|$))'; then
    die "Archive contains unsafe path entries: $archive"
  fi
  types="$(LC_ALL=C tar -tvzf "$archive")" || die "Failed to inspect archive members: $archive"
  if printf '%s\n' "$types" | grep -Eq '^[^d-]'; then
    die "Archive contains links or special files: $archive"
  fi
  if tar --no-same-owner --no-same-permissions -xzf "$archive" -C "$dest" 2>/dev/null; then
    return 0
  fi
  tar -xzf "$archive" -C "$dest"
}

download_release_file() {
  local url="$1"
  local dest="$2"
  local http_code=""
  rm -f "$dest"
  if ! http_code="$(curl --proto '=https' --tlsv1.2 -sSL --retry 3 --retry-delay 2 --connect-timeout 15 -w '%{http_code}' -o "$dest" "$url")"; then
    rm -f "$dest"
    printf '000'
    return 0
  fi
  if [[ ! "$http_code" =~ ^2[0-9][0-9]$ ]]; then
    rm -f "$dest"
  fi
  printf '%s' "${http_code:-000}"
}

linux_host_supports_glibc() {
  if command -v ldd >/dev/null 2>&1; then
    if ldd --version 2>&1 | grep -qiE 'glibc|gnu libc'; then
      return 0
    fi
  fi
  if [[ -e /lib64/ld-linux-x86-64.so.2 || -e /lib/ld-linux-aarch64.so.1 || -e /lib/x86_64-linux-gnu/libc.so.6 || -e /lib/aarch64-linux-gnu/libc.so.6 ]]; then
    return 0
  fi
  return 1
}

find_latest_tag_with_assets() {
  local repo="$1"
  local archive_name="$2"
  local checksum_name="$3"
  local api_url="https://api.github.com/repos/${repo}/releases?per_page=10"
  local payload=""
  payload="$(curl --proto '=https' --tlsv1.2 -fsSL --connect-timeout 10 --max-time 15 \
    -H 'Accept: application/vnd.github+json' \
    -H 'User-Agent: agy-fast-installer' \
    "$api_url" 2>/dev/null || true)"
  if [[ -z "$payload" ]]; then
    return 0
  fi
  if command -v python3 >/dev/null 2>&1; then
    printf '%s' "$payload" | python3 -c '
import json, sys
archive, checksum = sys.argv[1], sys.argv[2]
try:
    releases = json.load(sys.stdin)
except Exception:
    sys.exit(0)
if not isinstance(releases, list):
    sys.exit(0)
for rel in releases:
    if not isinstance(rel, dict) or rel.get("draft") or rel.get("prerelease"):
        continue
    names = {a.get("name") for a in rel.get("assets", []) if isinstance(a, dict)}
    if archive in names and checksum in names:
        tag = rel.get("tag_name")
        if isinstance(tag, str) and tag:
            sys.stdout.write(tag)
            sys.exit(0)
' "$archive_name" "$checksum_name" 2>/dev/null || true
  elif command -v jq >/dev/null 2>&1; then
    printf '%s' "$payload" | jq -r --arg a "$archive_name" --arg c "$checksum_name" \
      '[.[] | select((.draft | not) and (.prerelease | not)) | select((.assets | map(.name) | index($a)) != null and (.assets | map(.name) | index($c)) != null)][0].tag_name // empty' \
      2>/dev/null || true
  fi
}

if [[ "$UNINSTALL" -eq 1 ]]; then
  LIVE_BIN="${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast/bin/agy-fast-mcp"
  if [[ -n "$LOCAL_BIN" && -x "$LOCAL_BIN" ]]; then
    exec "$LOCAL_BIN" uninstall --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
  elif [[ -x "$LIVE_BIN" ]]; then
    exec "$LIVE_BIN" uninstall --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
  elif command -v agy-fast-mcp >/dev/null 2>&1; then
    exec agy-fast-mcp uninstall --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
  else
    die "agy-fast-mcp binary not found; remove ${GEMINI_HOME:-$HOME/.gemini}/config/plugins/agy-fast manually if present."
  fi
fi

WORK_DIR=""
cleanup() {
  if [[ -n "$WORK_DIR" && -d "$WORK_DIR" ]]; then
    rm -rf "$WORK_DIR"
  fi
}
trap cleanup EXIT

RESOLVED_BIN=""

if [[ -n "$LOCAL_BIN" ]]; then
  [[ -f "$LOCAL_BIN" && -x "$LOCAL_BIN" ]] || die "Local binary not found or not executable: $LOCAL_BIN"
  RESOLVED_BIN="$LOCAL_BIN"
elif [[ "$FROM_SOURCE" -eq 1 ]]; then
  SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
  REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
  [[ -f "$REPO_ROOT/Cargo.toml" ]] || die "--from-source must be run from an agy-fast-rs checkout"
  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] Would run: cargo build --manifest-path \"$REPO_ROOT/Cargo.toml\" --release --locked --bin agy-fast-mcp"
    log "[dry-run] Would run: \"$REPO_ROOT/target/release/agy-fast-mcp\" install --bin-shim ${FORWARD_ARGS[*]:-}"
    exit 0
  fi
  command -v cargo >/dev/null 2>&1 || die "cargo not found on PATH"
  log "Building agy-fast-mcp release binary from $REPO_ROOT..."
  cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --release --locked --bin agy-fast-mcp
  RESOLVED_BIN="$REPO_ROOT/target/release/agy-fast-mcp"
elif [[ -n "$LOCAL_ARCHIVE" ]]; then
  [[ -n "$LOCAL_CHECKSUM" ]] || die "--archive requires --checksum for fail-closed SHA-256 verification"
  verify_sha256 "$LOCAL_ARCHIVE" "$LOCAL_CHECKSUM"
  WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-install.XXXXXX")"
  extract_archive_safely "$LOCAL_ARCHIVE" "$WORK_DIR"
  RESOLVED_BIN="$(find "$WORK_DIR" -type f -name 'agy-fast-mcp' | head -n 1 || true)"
  [[ -n "$RESOLVED_BIN" ]] || die "Archive did not contain an agy-fast-mcp binary"
  chmod 0755 "$RESOLVED_BIN"
  USE_EMBEDDED_BUNDLE=1
else
  command -v curl >/dev/null 2>&1 || die "curl is required to download release artifacts"
  command -v tar >/dev/null 2>&1 || die "tar is required to extract release artifacts"
  TRIPLE="$(detect_target_triple)"
  ARCHIVE_NAME="agy-fast-rs-${TRIPLE}.tar.gz"
  CHECKSUM_NAME="${ARCHIVE_NAME}.sha256"
  if [[ "$VERSION" == "latest" ]]; then
    BASE_URL="https://github.com/${REPO}/releases/latest/download"
  else
    TAG="$VERSION"
    [[ "$TAG" == v* ]] || TAG="v${TAG}"
    BASE_URL="https://github.com/${REPO}/releases/download/${TAG}"
  fi
  ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}"
  CHECKSUM_URL="${BASE_URL}/${CHECKSUM_NAME}"

  if [[ "$DRY_RUN" -eq 1 ]]; then
    log "[dry-run] Would download ${ARCHIVE_URL}"
    log "[dry-run] Would verify SHA-256 against ${CHECKSUM_URL}"
    log "[dry-run] Would run: agy-fast-mcp install --bin-shim ${FORWARD_ARGS[*]:-}"
    exit 0
  fi

  WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/agy-fast-install.XXXXXX")"
  log "Downloading ${ARCHIVE_NAME} (${VERSION}) from ${REPO}..."
  HTTP_CODE="$(download_release_file "$ARCHIVE_URL" "$WORK_DIR/$ARCHIVE_NAME")"

  if [[ "$HTTP_CODE" == "404" && "$VERSION" == "latest" ]]; then
    if [[ "$TRIPLE" == *-unknown-linux-musl ]] && linux_host_supports_glibc; then
      GNU_TRIPLE="${TRIPLE%-musl}-gnu"
      GNU_ARCHIVE_NAME="agy-fast-rs-${GNU_TRIPLE}.tar.gz"
      GNU_CHECKSUM_NAME="${GNU_ARCHIVE_NAME}.sha256"
      GNU_HTTP_CODE="$(download_release_file "${BASE_URL}/${GNU_ARCHIVE_NAME}" "$WORK_DIR/$GNU_ARCHIVE_NAME")"
      if [[ "$GNU_HTTP_CODE" =~ ^2[0-9][0-9]$ ]]; then
        TRIPLE="$GNU_TRIPLE"
        ARCHIVE_NAME="$GNU_ARCHIVE_NAME"
        CHECKSUM_NAME="$GNU_CHECKSUM_NAME"
        ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}"
        CHECKSUM_URL="${BASE_URL}/${CHECKSUM_NAME}"
        HTTP_CODE="$GNU_HTTP_CODE"
      fi
    fi
  fi

  if [[ "$HTTP_CODE" == "404" && "$VERSION" == "latest" ]]; then
    FALLBACK_TAG="$(find_latest_tag_with_assets "$REPO" "$ARCHIVE_NAME" "$CHECKSUM_NAME")"
    if [[ -z "$FALLBACK_TAG" && "$TRIPLE" == *-unknown-linux-musl ]] && linux_host_supports_glibc; then
      GNU_TRIPLE="${TRIPLE%-musl}-gnu"
      GNU_ARCHIVE_NAME="agy-fast-rs-${GNU_TRIPLE}.tar.gz"
      GNU_CHECKSUM_NAME="${GNU_ARCHIVE_NAME}.sha256"
      FALLBACK_TAG="$(find_latest_tag_with_assets "$REPO" "$GNU_ARCHIVE_NAME" "$GNU_CHECKSUM_NAME")"
      if [[ -n "$FALLBACK_TAG" ]]; then
        TRIPLE="$GNU_TRIPLE"
        ARCHIVE_NAME="$GNU_ARCHIVE_NAME"
        CHECKSUM_NAME="$GNU_CHECKSUM_NAME"
      fi
    fi
    if [[ -n "$FALLBACK_TAG" ]]; then
      log "Latest release is missing ${ARCHIVE_NAME}; falling back to ${FALLBACK_TAG}..."
      BASE_URL="https://github.com/${REPO}/releases/download/${FALLBACK_TAG}"
      ARCHIVE_URL="${BASE_URL}/${ARCHIVE_NAME}"
      CHECKSUM_URL="${BASE_URL}/${CHECKSUM_NAME}"
      HTTP_CODE="$(download_release_file "$ARCHIVE_URL" "$WORK_DIR/$ARCHIVE_NAME")"
    fi
  fi

  if [[ ! "$HTTP_CODE" =~ ^2[0-9][0-9]$ ]]; then
    if [[ "$HTTP_CODE" == "404" ]]; then
      if [[ "$VERSION" == "latest" ]]; then
        die "Release asset not found (HTTP 404): ${ARCHIVE_URL}
  No published release in ${REPO} currently contains ${ARCHIVE_NAME}.
  Check https://github.com/${REPO}/releases (a release build may still be in progress),
  pass --version <tag>, or install from a checkout with: ./scripts/install.sh --from-source"
      else
        die "Release asset not found (HTTP 404): ${ARCHIVE_URL}
  Verify tag ${TAG} and available assets at https://github.com/${REPO}/releases/tag/${TAG}"
      fi
    fi
    die "Failed to download ${ARCHIVE_URL} (HTTP ${HTTP_CODE})"
  fi

  CHECKSUM_CODE="$(download_release_file "$CHECKSUM_URL" "$WORK_DIR/$CHECKSUM_NAME")"
  if [[ ! "$CHECKSUM_CODE" =~ ^2[0-9][0-9]$ ]]; then
    die "Failed to download SHA-256 checksum ${CHECKSUM_URL} (HTTP ${CHECKSUM_CODE})"
  fi
  verify_sha256 "$WORK_DIR/$ARCHIVE_NAME" "$WORK_DIR/$CHECKSUM_NAME"

  extract_archive_safely "$WORK_DIR/$ARCHIVE_NAME" "$WORK_DIR"
  RESOLVED_BIN="$(find "$WORK_DIR" -type f -name 'agy-fast-mcp' | head -n 1 || true)"
  [[ -n "$RESOLVED_BIN" ]] || die "Downloaded archive did not contain agy-fast-mcp"
  chmod 0755 "$RESOLVED_BIN"
  USE_EMBEDDED_BUNDLE=1
fi

log "Running agy-fast-mcp install --bin-shim..."
if [[ "$USE_EMBEDDED_BUNDLE" -eq 1 ]]; then
  if [[ "$HAS_PATH_FORWARD_ARG" -eq 0 && -n "$WORK_DIR" ]]; then
    mkdir -p "$WORK_DIR/run-cwd"
    (
      cd "$WORK_DIR/run-cwd"
      exec env -u PLUGIN_ROOT -u AGY_PLUGIN_ROOT AGY_FAST_PLUGIN_SOURCE=embedded "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
    )
  else
    env -u PLUGIN_ROOT -u AGY_PLUGIN_ROOT AGY_FAST_PLUGIN_SOURCE=embedded "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
  fi
else
  "$RESOLVED_BIN" install --bin-shim ${FORWARD_ARGS[@]+"${FORWARD_ARGS[@]}"}
fi
