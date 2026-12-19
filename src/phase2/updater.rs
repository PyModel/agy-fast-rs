//! Port of `src/updater.ts` and `src/utils/updater-core.ts`.
//!
//! Pure-Rust plugin updater covering CLI argument parsing, update-channel/URL validation,
//! semver comparison, lock management, state/config persistence, tag-hijack detection,
//! `SHA256SUMS.txt` verification, offline-mockable GitHub API access, staged verification,
//! and atomic runtime file sync.

#![forbid(unsafe_code)]

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
#[cfg(unix)]
use std::fs::File;
#[cfg(not(unix))]
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use jiff::Timestamp;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::utils::fs_utils::{
    HARDENED_GIT_CONFIG_ARGS, create_strict_dir_0700, home_dir, is_native_rust_plugin_install,
    random_hex_bytes, read_regular_file_nofollow_bounded, resolve_path,
};
use crate::utils::host_compat::compare_host_semver;
use crate::utils::rules_profile::{
    COMPACT_RULES_MARKER, RulesProfile, parse_rules_profile, render_compact_plugin_rules,
};

pub const DEFAULT_REPO_URL: &str = "https://github.com/PyModel/agy-fast-rs.git";
pub const DEFAULT_GITHUB_SLUG: &str = "PyModel/agy-fast-rs";
pub const DEFAULT_CHECK_INTERVAL_HOURS: f64 = 4.0;
pub const LOCK_STALE_MS: u64 = 10 * 60 * 1000;

const MAX_KNOWN_TAG_COMMITS: usize = 24;
const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
const MAX_GITHUB_API_BYTES: usize = 256 * 1024;
const MAX_HTTP_ERROR_BYTES: usize = 8 * 1024;
const MAX_HTTP_REDIRECTS: usize = 5;
const MAX_STAGED_FILE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_CHILD_PIPE_BYTES: u64 = 512 * 1024;
const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
const NATIVE_RELEASES_URL: &str = "https://github.com/PyModel/agy-fast-rs/releases";
const ALLOWED_GITHUB_ASSET_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub const UPDATER_RUNTIME_FILES: &[&str] = &[
    "plugin.json",
    "mcp_config.json",
    "hooks.json",
    "rules/AGENTS.md",
    "assets/logo.svg",
    "LICENSE",
    "README.md",
];

pub const UPDATER_OPTIONAL_FILES: &[&str] = &[
    "assets/logo-light.svg",
    "assets/logo-dark.svg",
    "CHANGELOG.md",
    "CONTRIBUTING.md",
    "SECURITY.md",
    "docs/CLI_AND_CONFIG.md",
];

pub const EAGER_MCP_TOOLS: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

pub type EnvMap = BTreeMap<String, String>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum AutoUpdateMode {
    Auto,
    Notify,
    Off,
}

impl AutoUpdateMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Notify => "notify",
            Self::Off => "off",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateChannel {
    Release,
    Main,
}

impl UpdateChannel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Main => "main",
        }
    }

    #[must_use]
    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match parse_update_channel(raw)? {
            "release" => Some(Self::Release),
            "main" => Some(Self::Main),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolLoadingMode {
    Eager,
    Lazy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolProfile {
    Full,
    Readonly,
    Minimal,
}

impl ToolProfile {
    #[must_use]
    pub const fn tools(self) -> &'static [&'static str] {
        match self {
            Self::Full => EAGER_MCP_TOOLS,
            Self::Readonly => &["batch_search", "quick_outline", "read_slices"],
            Self::Minimal => &["batch_search", "apply_edits", "run_checks"],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum InstallKind {
    Copied,
    GitClone,
    GitDirty,
    Symlink,
    DevSource,
}

impl InstallKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Copied => "copied",
            Self::GitClone => "git-clone",
            Self::GitDirty => "git-dirty",
            Self::Symlink => "symlink",
            Self::DevSource => "dev-source",
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdaterConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_update: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check_interval_hours: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edits_format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_loading: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rules_profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node_path: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ResolvedUpdaterSettings {
    pub mode: AutoUpdateMode,
    pub check_interval_hours: f64,
    pub check_interval_ms: u64,
    pub channel: UpdateChannel,
    pub repo_url: String,
    pub tool_loading: ToolLoadingMode,
    pub tool_profile: ToolProfile,
    pub rules_profile: RulesProfile,
    pub node_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_check_attempt_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_install_kind: Option<InstallKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub available_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_from: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_applied_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_applied_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_available_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notified_available_commit: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub known_tag_commits: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct UpdateStatePatch {
    pub last_check_at: Option<Option<String>>,
    pub last_check_attempt_at: Option<Option<String>>,
    pub latest_version: Option<Option<String>>,
    pub latest_ref: Option<Option<String>>,
    pub available_version: Option<Option<String>>,
    pub available_ref: Option<Option<String>>,
    pub available_commit: Option<Option<String>>,
    pub available_release_url: Option<Option<String>>,
    pub available_install_kind: Option<Option<InstallKind>>,
    pub available_reason: Option<Option<String>>,
    pub skipped_version: Option<Option<String>>,
    pub last_applied_version: Option<Option<String>>,
    pub last_applied_from: Option<Option<String>>,
    pub last_applied_at: Option<Option<String>>,
    pub last_applied_commit: Option<Option<String>>,
    pub notified_applied_version: Option<Option<String>>,
    pub notified_available_version: Option<Option<String>>,
    pub notified_available_commit: Option<Option<String>>,
    pub known_tag_commits: Option<Option<BTreeMap<String, String>>>,
    pub last_error: Option<Option<String>>,
}

impl UpdateStatePatch {
    fn apply_to(self, state: &mut UpdateState) {
        if let Some(v) = self.last_check_at {
            state.last_check_at = v;
        }
        if let Some(v) = self.last_check_attempt_at {
            state.last_check_attempt_at = v;
        }
        if let Some(v) = self.latest_version {
            state.latest_version = v;
        }
        if let Some(v) = self.latest_ref {
            state.latest_ref = v;
        }
        if let Some(v) = self.available_version {
            state.available_version = v;
        }
        if let Some(v) = self.available_ref {
            state.available_ref = v;
        }
        if let Some(v) = self.available_commit {
            state.available_commit = v;
        }
        if let Some(v) = self.available_release_url {
            state.available_release_url = v;
        }
        if let Some(v) = self.available_install_kind {
            state.available_install_kind = v;
        }
        if let Some(v) = self.available_reason {
            state.available_reason = v;
        }
        if let Some(v) = self.skipped_version {
            state.skipped_version = v;
        }
        if let Some(v) = self.last_applied_version {
            state.last_applied_version = v;
        }
        if let Some(v) = self.last_applied_from {
            state.last_applied_from = v;
        }
        if let Some(v) = self.last_applied_at {
            state.last_applied_at = v;
        }
        if let Some(v) = self.last_applied_commit {
            state.last_applied_commit = v;
        }
        if let Some(v) = self.notified_applied_version {
            state.notified_applied_version = v;
        }
        if let Some(v) = self.notified_available_version {
            state.notified_available_version = v;
        }
        if let Some(v) = self.notified_available_commit {
            state.notified_available_commit = v;
        }
        if let Some(v) = self.known_tag_commits {
            state.known_tag_commits = v;
        }
        if let Some(v) = self.last_error {
            state.last_error = v;
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterPaths {
    pub cache_dir: PathBuf,
    pub state_file: PathBuf,
    pub config_file: PathBuf,
    pub lock_file: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteVersionSource {
    GitTags,
    GitMain,
    GithubApi,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteVersionInfo {
    #[serde(rename = "ref")]
    pub git_ref: String,
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_object_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub source: RemoteVersionSource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpBytesResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

/// Minimal HTTP client abstraction so updater tests can mock GitHub API responses offline.
pub trait HttpClient: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, String>;

    fn get_bytes(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
        _max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        Err("Binary HTTP downloads are not supported by this HttpClient".to_string())
    }
}

/// Validates that a redirect target URL uses `https://` on the default port (`443`),
/// contains no credentials, control characters, whitespace, or IP literals, and targets
/// a host in `allowed_hosts`.
pub fn validate_redirect_url(location: &str, allowed_hosts: &[&str]) -> Result<String, String> {
    if location.chars().any(char::is_control) {
        return Err("Redirect URL contains control characters".to_string());
    }
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err("Redirect URL is empty".to_string());
    }
    let host = parse_https_host(trimmed).map_err(|()| {
        "Redirect URL must use https:// on port 443 without credentials or IP literals".to_string()
    })?;
    if !allowed_hosts
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&host))
    {
        return Err(format!("Refusing redirect to untrusted host: {host}"));
    }
    Ok(trimmed.to_string())
}

fn response_body_cap_for_url(url: &str) -> usize {
    if let Ok(host) = parse_https_host(url) {
        if host == "api.github.com" {
            return MAX_GITHUB_API_BYTES;
        }
        if host == "objects.githubusercontent.com"
            || host == "release-assets.githubusercontent.com"
            || url.contains("SHA256SUMS.txt")
        {
            return MAX_CHECKSUMS_BYTES;
        }
    }
    MAX_GITHUB_API_BYTES
}

fn read_bounded_response_body(resp: ureq::Response, max_bytes: usize) -> Result<String, String> {
    let cap_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    let limit = cap_u64.saturating_add(1);
    let mut buf = Vec::with_capacity(max_bytes.min(16 * 1024));
    resp.into_reader()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| err.to_string())?;
    if buf.len() > max_bytes {
        return Err(format!(
            "HTTP response body exceeds maximum allowed size ({max_bytes} bytes)"
        ));
    }
    String::from_utf8(buf).map_err(|err| err.to_string())
}

/// Shared `ureq::Agent` cache keyed by per-request timeout, preserving connection and TLS
/// session reuse while bounding the connect phase by the same budget as the request.
static SHARED_UREQ_AGENTS: LazyLock<Mutex<BTreeMap<u64, Arc<ureq::Agent>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

fn shared_ureq_agent(timeout_ms: u64) -> Arc<ureq::Agent> {
    if let Ok(guard) = SHARED_UREQ_AGENTS.lock()
        && let Some(agent) = guard.get(&timeout_ms)
    {
        return Arc::clone(agent);
    }
    let built = Arc::new(
        ureq::AgentBuilder::new()
            .https_only(true)
            .redirects(0)
            .timeout_connect(Duration::from_millis(timeout_ms))
            .build(),
    );
    if let Ok(mut guard) = SHARED_UREQ_AGENTS.lock() {
        Arc::clone(
            guard
                .entry(timeout_ms)
                .or_insert_with(|| Arc::clone(&built)),
        )
    } else {
        built
    }
}

/// Default `ureq`-backed HTTP client (TLS via rustls, zero OpenSSL).
#[derive(Debug, Default, Clone, Copy)]
pub struct UreqHttpClient;

impl HttpClient for UreqHttpClient {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        let timeout = Duration::from_millis(timeout_ms);
        let agent = shared_ureq_agent(timeout_ms);
        let mut current_url = validate_redirect_url(url, ALLOWED_GITHUB_ASSET_HOSTS)?;
        let initial_host = parse_https_host(&current_url).unwrap_or_default();
        let mut body_cap = response_body_cap_for_url(&current_url);

        for hop in 0..=MAX_HTTP_REDIRECTS {
            let current_host = parse_https_host(&current_url).unwrap_or_default();
            let cross_host = !current_host.eq_ignore_ascii_case(&initial_host);
            let mut req = agent.get(&current_url).timeout(timeout);
            for &(key, val) in headers {
                if cross_host
                    && (key.eq_ignore_ascii_case("authorization")
                        || key.eq_ignore_ascii_case("cookie"))
                {
                    continue;
                }
                req = req.set(key, val);
            }
            match req.call() {
                Ok(resp) => {
                    let status = resp.status();
                    if matches!(status, 301 | 302 | 303 | 307 | 308) {
                        if hop == MAX_HTTP_REDIRECTS {
                            return Err(format!(
                                "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
                            ));
                        }
                        let Some(location) = resp.header("location") else {
                            return Err(format!("HTTP {status} redirect missing Location header"));
                        };
                        let next_url = validate_redirect_url(location, ALLOWED_GITHUB_ASSET_HOSTS)?;
                        body_cap = body_cap.min(response_body_cap_for_url(&next_url));
                        current_url = next_url;
                        continue;
                    }
                    let body = read_bounded_response_body(resp, body_cap)?;
                    return Ok(HttpResponse { status, body });
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let cap_u64 = u64::try_from(MAX_HTTP_ERROR_BYTES).unwrap_or(u64::MAX);
                    let mut buf = Vec::new();
                    let _ = resp.into_reader().take(cap_u64).read_to_end(&mut buf);
                    let body = String::from_utf8_lossy(&buf).into_owned();
                    return Ok(HttpResponse { status, body });
                }
                Err(ureq::Error::Transport(err)) => return Err(err.to_string()),
            }
        }
        Err(format!(
            "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
        ))
    }

    fn get_bytes(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
        max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        let timeout = Duration::from_millis(timeout_ms);
        let agent = shared_ureq_agent(timeout_ms);
        let mut current_url = validate_redirect_url(url, ALLOWED_GITHUB_ASSET_HOSTS)?;
        let initial_host = parse_https_host(&current_url).unwrap_or_default();

        for hop in 0..=MAX_HTTP_REDIRECTS {
            let current_host = parse_https_host(&current_url).unwrap_or_default();
            let cross_host = !current_host.eq_ignore_ascii_case(&initial_host);
            let mut req = agent.get(&current_url).timeout(timeout);
            for &(key, val) in headers {
                if cross_host
                    && (key.eq_ignore_ascii_case("authorization")
                        || key.eq_ignore_ascii_case("cookie"))
                {
                    continue;
                }
                req = req.set(key, val);
            }
            match req.call() {
                Ok(resp) => {
                    let status = resp.status();
                    if matches!(status, 301 | 302 | 303 | 307 | 308) {
                        if hop == MAX_HTTP_REDIRECTS {
                            return Err(format!(
                                "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
                            ));
                        }
                        let Some(location) = resp.header("location") else {
                            return Err(format!("HTTP {status} redirect missing Location header"));
                        };
                        current_url = validate_redirect_url(location, ALLOWED_GITHUB_ASSET_HOSTS)?;
                        continue;
                    }
                    let cap_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
                    let limit = cap_u64.saturating_add(1);
                    let mut buf = Vec::with_capacity(max_bytes.min(64 * 1024));
                    resp.into_reader()
                        .take(limit)
                        .read_to_end(&mut buf)
                        .map_err(|err| err.to_string())?;
                    if buf.len() > max_bytes {
                        return Err(format!(
                            "HTTP binary response exceeds maximum allowed size ({max_bytes} bytes)"
                        ));
                    }
                    return Ok(HttpBytesResponse { status, body: buf });
                }
                Err(ureq::Error::Status(status, resp)) => {
                    let cap_u64 = u64::try_from(MAX_HTTP_ERROR_BYTES).unwrap_or(u64::MAX);
                    let mut buf = Vec::new();
                    let _ = resp.into_reader().take(cap_u64).read_to_end(&mut buf);
                    return Ok(HttpBytesResponse { status, body: buf });
                }
                Err(ureq::Error::Transport(err)) => return Err(err.to_string()),
            }
        }
        Err(format!(
            "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
        ))
    }
}

#[derive(Default)]
pub struct UpdateRunOptions<'a> {
    pub plugin_dir: PathBuf,
    pub check_only: bool,
    pub force: bool,
    pub background: bool,
    pub channel: Option<UpdateChannel>,
    pub repo_url: Option<String>,
    pub timeout_ms: Option<u64>,
    pub env: Option<&'a EnvMap>,
    pub http_client: Option<&'a dyn HttpClient>,
    pub checksums_text: Option<String>,
}

impl std::fmt::Debug for UpdateRunOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateRunOptions")
            .field("plugin_dir", &self.plugin_dir)
            .field("check_only", &self.check_only)
            .field("force", &self.force)
            .field("background", &self.background)
            .field("channel", &self.channel)
            .field(
                "repo_url",
                &self.repo_url.as_deref().map(redact_url_userinfo),
            )
            .field("timeout_ms", &self.timeout_ms)
            .field("env", &self.env.map(|_| "<env>"))
            .field("http_client", &self.http_client.map(|_| "<HttpClient>"))
            .field(
                "checksums_text",
                &self.checksums_text.as_deref().map(str::len),
            )
            .finish()
    }
}

fn redact_url_userinfo(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        return url.to_owned();
    };
    let rest_start = scheme_end + 3;
    let rest = url.get(rest_start..).unwrap_or("");
    let auth_end = rest.find('/').unwrap_or(rest.len());
    let authority = rest.get(..auth_end).unwrap_or("");
    let Some(at_pos) = authority.rfind('@') else {
        return url.to_owned();
    };
    let prefix = url.get(..rest_start).unwrap_or("");
    let host_and_path = rest.get(at_pos + 1..).unwrap_or("");
    format!("{prefix}<redacted>@{host_and_path}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum UpdateRunStatus {
    UpToDate,
    Available,
    Updated,
    SkippedDisabled,
    SkippedLocked,
    ManualUpdateRequired,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateRunResult {
    pub status: UpdateRunStatus,
    pub current_version: String,
    pub latest_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compare_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checksum_verified: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published_at: Option<String>,
    pub install_kind: InstallKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipUpdateResult {
    pub version: String,
    pub state: UpdateState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SemverTag {
    pub tag: String,
    pub version: String,
    pub commit_sha: String,
    pub tag_object_sha: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSha256Sums {
    pub tag: Option<String>,
    pub commit: Option<String>,
    pub entries: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChecksumVerifyResult {
    pub ok: bool,
    pub verified_count: usize,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChecksumsAssetResult {
    Found(String),
    Missing,
    Error { reason: String, fatal: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedVerifyResult {
    pub ok: bool,
    pub version: String,
    pub reason: Option<String>,
}

static SEMVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)$").ok());
static FULL_COMMIT_SHA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{40}$").ok());
static SHA256_HEX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{64}$").ok());
static SHA256_TAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^#\s*tag:\s*(\S+)$").ok());
static SHA256_COMMIT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^#\s*commit:\s*([0-9a-f]{40})$").ok());
static SHA256_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^([0-9a-f]{64})[ \t]+\*?(.+)$").ok());
static GITHUB_SLUG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:https?://|ssh://git@|git@)github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?$").ok()
});
static REPO_SCHEME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|ssh|git)://\S+$").ok());
static REPO_FILE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^file://.+$").ok());
static REPO_SCP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[^@\s/:]+@[^:\s/]+:\S+$").ok());
static REPO_LOCAL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:/|\.\.?[\\/]|~[\\/]|[A-Za-z]:[\\/]|\\\\)").ok());

const POSIX_HOOK_TAIL_MARKER: &str = r#"; [ -n "$N" ] && exec "$N" "#;
const POSIX_HOOK_END_SUFFIX: &str = " || printf '{}'";

#[must_use]
pub fn current_env() -> EnvMap {
    std::env::vars().collect()
}

fn has_control_chars(value: &str) -> bool {
    value.contains('\0') || value.contains('\r') || value.contains('\n')
}

fn get_env<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    if let Some(val) = env.get(key) {
        return Some(val.as_str());
    }
    if cfg!(windows) {
        for (k, v) in env {
            if k.eq_ignore_ascii_case(key) {
                return Some(v.as_str());
            }
        }
    }
    None
}

fn now_epoch_ms() -> u64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    u64::try_from(millis).unwrap_or(u64::MAX)
}

fn now_iso() -> String {
    let now = Timestamp::now();
    let ts = Timestamp::from_millisecond(now.as_millisecond()).unwrap_or(now);
    format!("{ts:.3}")
}

pub(crate) fn get_home_dir(env: &EnvMap) -> PathBuf {
    if cfg!(windows) {
        if let Some(profile) = get_env(env, "USERPROFILE").map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
        if let (Some(drive), Some(path)) = (get_env(env, "HOMEDRIVE"), get_env(env, "HOMEPATH")) {
            let combined = format!("{drive}{path}");
            let trimmed = combined.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
        if let Some(home) = get_env(env, "HOME").map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
    } else {
        if let Some(home) = env.get("HOME").map(String::as_str).map(str::trim)
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
        if let Some(profile) = env.get("USERPROFILE").map(String::as_str).map(str::trim)
            && !profile.is_empty()
        {
            return PathBuf::from(profile);
        }
    }
    home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn canonicalize_path_for_state_key(target_path: &Path) -> String {
    let resolved = resolve_path(&target_path.to_string_lossy(), None);
    let mut tail: Vec<String> = Vec::new();
    let mut cur = resolved.as_path();
    let mut canonical = resolved.clone();

    loop {
        match fs::canonicalize(cur) {
            Ok(real) => {
                let mut joined = real;
                for part in tail.iter().rev() {
                    joined.push(part);
                }
                canonical = joined;
                break;
            }
            Err(err) => {
                let kind = err.kind();
                if kind != std::io::ErrorKind::NotFound && kind != std::io::ErrorKind::NotADirectory
                {
                    canonical.clone_from(&resolved);
                    break;
                }
                let Some(parent) = cur.parent() else {
                    canonical.clone_from(&resolved);
                    break;
                };
                if parent == cur {
                    canonical.clone_from(&resolved);
                    break;
                }
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_string_lossy().into_owned());
                }
                cur = parent;
            }
        }
    }

    let normalized = resolve_path(&canonical.to_string_lossy(), None)
        .to_string_lossy()
        .into_owned();
    if cfg!(any(windows, target_os = "macos")) {
        normalized.to_lowercase()
    } else {
        normalized
    }
}

pub(crate) fn get_updater_paths(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdaterPaths {
    let custom = get_env(env, "AGY_FAST_CACHE_DIR")
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let cache_dir = if let Some(dir) = custom {
        resolve_path(dir, None)
    } else {
        get_home_dir(env)
            .join(".gemini")
            .join("cache")
            .join("agy-fast")
    };

    let mut state_dir = cache_dir.clone();
    if custom.is_none()
        && let Some(pdir) = plugin_dir
        && !pdir.to_string_lossy().trim().is_empty()
    {
        let default_global = get_home_dir(env)
            .join(".gemini")
            .join("config")
            .join("plugins")
            .join("agy-fast");
        let canon_plugin = canonicalize_path_for_state_key(pdir);
        let canon_default = canonicalize_path_for_state_key(&default_global);
        if canon_plugin != canon_default {
            let digest = hex::encode(Sha256::digest(canon_plugin.as_bytes()));
            let install_key = digest.get(..16).unwrap_or(&digest);
            state_dir = cache_dir.join("installs").join(install_key);
        }
    }

    UpdaterPaths {
        state_file: state_dir.join("update-state.json"),
        config_file: cache_dir.join("config.json"),
        lock_file: state_dir.join("update.lock"),
        cache_dir,
    }
}

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let caps = SEMVER_RE.as_ref()?.captures(raw.trim())?;
    let major = caps.get(1)?.as_str().parse::<u64>().ok()?;
    let minor = caps.get(2)?.as_str().parse::<u64>().ok()?;
    let patch = caps.get(3)?.as_str().parse::<u64>().ok()?;
    Some((major, minor, patch))
}

#[must_use]
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    if let (Some(pa), Some(pb)) = (parse_semver(a), parse_semver(b)) {
        pa.cmp(&pb)
    } else {
        compare_host_semver(a, b)
    }
}

#[must_use]
pub fn pick_latest_semver_tag(ls_remote_output: &str) -> Option<SemverTag> {
    struct Candidate {
        tag: String,
        version: String,
        direct_sha: Option<String>,
        peeled_sha: Option<String>,
    }

    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    for raw_line in ls_remote_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(git_ref)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(rest) = git_ref.strip_prefix("refs/tags/") else {
            continue;
        };
        let (tag, is_peeled) = match rest.strip_suffix("^{}") {
            Some(stripped) => (stripped, true),
            None => (rest, false),
        };
        let Some((maj, min, pat)) = parse_semver(tag) else {
            continue;
        };
        let version = format!("{maj}.{min}.{pat}");
        let entry = candidates
            .entry(tag.to_string())
            .or_insert_with(|| Candidate {
                tag: tag.to_string(),
                version,
                direct_sha: None,
                peeled_sha: None,
            });
        if is_peeled {
            entry.peeled_sha = Some(sha.to_string());
        } else {
            entry.direct_sha = Some(sha.to_string());
        }
    }

    let mut best: Option<SemverTag> = None;
    for cand in candidates.into_values() {
        let Some(commit_sha) = cand.peeled_sha.clone().or_else(|| cand.direct_sha.clone()) else {
            continue;
        };
        let is_newer = best
            .as_ref()
            .is_none_or(|b| compare_semver(&cand.version, &b.version) == Ordering::Greater);
        if is_newer {
            let tag_object_sha = match (&cand.peeled_sha, &cand.direct_sha) {
                (Some(p), Some(d)) if d != p => Some(d.clone()),
                _ => None,
            };
            best = Some(SemverTag {
                tag: cand.tag,
                version: cand.version,
                commit_sha,
                tag_object_sha,
            });
        }
    }
    best
}

pub fn normalize_commit_sha(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().to_ascii_lowercase();
    if FULL_COMMIT_SHA_RE.as_ref()?.is_match(&trimmed) {
        Some(trimmed)
    } else {
        None
    }
}

fn short_sha(sha: &str, len: usize) -> &str {
    sha.get(..len).unwrap_or(sha)
}

pub fn detect_tag_hijack(
    prev_state: &UpdateState,
    tag: &str,
    observed_commit_sha: Option<&str>,
    observed_tag_object_sha: Option<&str>,
) -> Option<String> {
    let norm_observed = normalize_commit_sha(observed_commit_sha)?;
    let (maj, min, pat) = parse_semver(tag)?;
    let trimmed_tag = tag.trim();
    let normalized_ver = format!("{maj}.{min}.{pat}");

    if let Some(map) = &prev_state.known_tag_commits
        && let Some(recorded) = normalize_commit_sha(map.get(trimmed_tag).map(String::as_str))
    {
        if recorded != norm_observed {
            return Some(format!(
                "Security check failed: release tag '{trimmed_tag}' moved from previously observed commit {} to {} (possible tag hijack or force re-tag). Refusing update; inspect the repository before taking action.",
                short_sha(&recorded, 12),
                short_sha(&norm_observed, 12),
            ));
        }
        return None;
    }

    let recorded_from_applied = if prev_state.latest_ref.as_deref() == Some(trimmed_tag)
        && prev_state.last_applied_version.as_deref() == Some(normalized_ver.as_str())
    {
        normalize_commit_sha(prev_state.last_applied_commit.as_deref())
    } else {
        None
    };
    let recorded_from_available = if prev_state.available_ref.as_deref() == Some(trimmed_tag) {
        normalize_commit_sha(prev_state.available_commit.as_deref())
    } else {
        None
    };

    let legacy_sha = recorded_from_applied.or(recorded_from_available)?;
    if legacy_sha == norm_observed {
        return None;
    }
    if let Some(norm_tag_obj) = normalize_commit_sha(observed_tag_object_sha)
        && legacy_sha == norm_tag_obj
    {
        return None;
    }

    Some(format!(
        "Security check failed: release tag '{trimmed_tag}' moved from previously observed commit {} to {} (possible tag hijack or force re-tag). Refusing update; inspect the repository before taking action.",
        short_sha(&legacy_sha, 12),
        short_sha(&norm_observed, 12),
    ))
}

pub(crate) fn merge_known_tag_commits(
    existing: Option<&BTreeMap<String, String>>,
    tag: &str,
    commit_sha: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    let Some(norm_sha) = normalize_commit_sha(commit_sha) else {
        return existing.cloned();
    };
    if parse_semver(tag).is_none() {
        return existing.cloned();
    }
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    if let Some(map) = existing {
        for (k, v) in map {
            if let Some(valid) = normalize_commit_sha(Some(v.as_str()))
                && parse_semver(k).is_some()
            {
                next.insert(k.clone(), valid);
            }
        }
    }
    next.insert(tag.trim().to_string(), norm_sha);
    if next.len() > MAX_KNOWN_TAG_COMMITS {
        let mut keys: Vec<String> = next.keys().cloned().collect();
        keys.sort_by(|a, b| compare_semver(a, b));
        let keep_start = keys.len().saturating_sub(MAX_KNOWN_TAG_COMMITS);
        let keep: BTreeSet<String> = keys.into_iter().skip(keep_start).collect();
        next.retain(|k, _| keep.contains(k));
    }
    Some(next)
}

fn is_checksums_required(env: &EnvMap) -> bool {
    let norm = get_env(env, "AGY_FAST_REQUIRE_CHECKSUMS")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    matches!(norm.as_str(), "1" | "true" | "yes" | "on")
}

pub fn parse_sha256_sums(content: &str) -> Result<ParsedSha256Sums, String> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut tag: Option<String> = None;
    let mut commit: Option<String> = None;
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);

    for raw_line in stripped.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(caps) = SHA256_TAG_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(m) = caps.get(1)
            {
                tag = Some(m.as_str().trim().to_string());
            }
            if let Some(caps) = SHA256_COMMIT_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(m) = caps.get(1)
            {
                commit = Some(m.as_str().to_ascii_lowercase());
            }
            continue;
        }
        let Some(caps) = SHA256_LINE_RE.as_ref().and_then(|re| re.captures(line)) else {
            let preview: String = line.chars().take(80).collect();
            return Err(format!("Malformed line in SHA256SUMS.txt: {preview}"));
        };
        let digest = caps
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let rel_path = caps.get(2).map(|m| m.as_str().trim()).unwrap_or_default();
        let rel_bytes = rel_path.as_bytes();
        let has_drive_letter = rel_bytes.len() >= 2
            && rel_bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && rel_bytes.get(1) == Some(&b':');
        if rel_path.is_empty()
            || has_drive_letter
            || rel_path.starts_with('/')
            || rel_path.contains('\\')
            || rel_path.contains('\0')
            || rel_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(format!(
                "Unsafe relative path in SHA256SUMS.txt: {rel_path}"
            ));
        }
        if let Some(prev) = entries.get(rel_path)
            && prev != &digest
        {
            return Err(format!("Conflicting SHA256SUMS.txt digest for {rel_path}"));
        }
        entries.insert(rel_path.to_string(), digest);
    }

    Ok(ParsedSha256Sums {
        tag,
        commit,
        entries,
    })
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn verify_staged_checksums(
    staging_dir: &Path,
    checksums_text: &str,
    expected_tag: Option<&str>,
    expected_commit_sha: Option<&str>,
) -> ChecksumVerifyResult {
    let parsed = match parse_sha256_sums(checksums_text) {
        Ok(p) => p,
        Err(reason) => {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(reason),
            };
        }
    };

    if parsed.entries.is_empty() {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some("SHA256SUMS.txt contains no file entries".to_string()),
        };
    }
    if let (Some(exp), Some(got)) = (expected_tag, parsed.tag.as_deref())
        && got != exp.trim()
    {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some(format!(
                "SHA256SUMS.txt tag mismatch: expected '{exp}', got '{got}'"
            )),
        };
    }
    if let (Some(exp), Some(got)) = (
        normalize_commit_sha(expected_commit_sha),
        parsed.commit.as_deref(),
    ) && got != exp
    {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some(format!(
                "SHA256SUMS.txt commit mismatch: expected {}, got {}",
                short_sha(&exp, 12),
                short_sha(got, 12),
            )),
        };
    }

    for &required_rel in UPDATER_RUNTIME_FILES {
        if !parsed.entries.contains_key(required_rel) {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(format!(
                    "SHA256SUMS.txt is missing required runtime file: {required_rel}"
                )),
            };
        }
    }

    for &opt_rel in UPDATER_OPTIONAL_FILES {
        if fs::symlink_metadata(staging_dir.join(opt_rel)).is_ok()
            && !parsed.entries.contains_key(opt_rel)
        {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(format!(
                    "SHA256SUMS.txt is missing staged optional file: {opt_rel}"
                )),
            };
        }
    }

    let mut verified_count = 0usize;
    for (rel_path, expected_hex) in &parsed.entries {
        if !SHA256_HEX_RE
            .as_ref()
            .is_some_and(|re| re.is_match(expected_hex))
        {
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!("Invalid SHA-256 digest for {rel_path}")),
            };
        }
        let full_path = staging_dir.join(rel_path);
        let buf = match read_regular_file_nofollow_bounded(&full_path, MAX_STAGED_FILE_BYTES, false)
        {
            Ok(data) => data,
            Err(err) => {
                return ChecksumVerifyResult {
                    ok: false,
                    verified_count,
                    reason: Some(format!(
                        "SHA256SUMS.txt target unreadable in staged release: {rel_path} ({err})"
                    )),
                };
            }
        };
        let actual_bytes = Sha256::digest(&buf);
        let Ok(expected_bytes) = hex::decode(expected_hex) else {
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!("Invalid SHA-256 digest for {rel_path}")),
            };
        };
        if !constant_time_eq(&actual_bytes, &expected_bytes) {
            let actual_hex = hex::encode(actual_bytes);
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!(
                    "SHA-256 checksum mismatch for {rel_path} (expected {}, got {})",
                    short_sha(expected_hex, 12),
                    short_sha(&actual_hex, 12),
                )),
            };
        }
        verified_count += 1;
    }

    ChecksumVerifyResult {
        ok: true,
        verified_count,
        reason: None,
    }
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        let is_unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if is_unreserved {
            out.push(char::from(byte));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{byte:02X}"));
        }
    }
    out
}

fn parse_https_host(raw_url: &str) -> Result<String, ()> {
    if raw_url.chars().any(char::is_control) {
        return Err(());
    }
    let trimmed = raw_url.trim();
    let prefix = trimmed.get(..8).ok_or(())?;
    if !prefix.eq_ignore_ascii_case("https://") {
        return Err(());
    }
    let rest = trimmed.get(8..).ok_or(())?;
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end).ok_or(())?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('\\')
        || authority.contains('[')
        || authority.contains(']')
        || authority.chars().any(char::is_whitespace)
    {
        return Err(());
    }
    let host = if let Some((h, port)) = authority.rsplit_once(':') {
        if port != "443" || h.contains(':') {
            return Err(());
        }
        h
    } else {
        authority
    };
    if host.is_empty()
        || host.parse::<IpAddr>().is_ok()
        || host.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err(());
    }
    let lower = host.to_ascii_lowercase();
    if lower == "localhost" || lower.ends_with(".localhost") {
        return Err(());
    }
    Ok(lower)
}

pub fn fetch_release_checksums_asset(
    repo_url: &str,
    tag: &str,
    timeout_ms: u64,
    client: &dyn HttpClient,
) -> ChecksumsAssetResult {
    let Some(slug) = extract_github_slug(repo_url) else {
        return ChecksumsAssetResult::Missing;
    };
    let gh_headers = [
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let url = format!(
        "https://api.github.com/repos/{slug}/releases/tags/{}",
        percent_encode_component(tag)
    );
    let rel_res = match client.get(&url, &gh_headers, timeout_ms) {
        Ok(res) => res,
        Err(reason) => {
            return ChecksumsAssetResult::Error {
                reason,
                fatal: false,
            };
        }
    };
    if rel_res.status == 404 {
        return ChecksumsAssetResult::Missing;
    }
    if !(200..300).contains(&rel_res.status) {
        return ChecksumsAssetResult::Error {
            reason: format!(
                "GitHub release asset lookup returned HTTP {} for {tag}",
                rel_res.status
            ),
            fatal: false,
        };
    }
    let rel_json: Value = match serde_json::from_str(&rel_res.body) {
        Ok(v) => v,
        Err(err) => {
            return ChecksumsAssetResult::Error {
                reason: err.to_string(),
                fatal: false,
            };
        }
    };
    let Some(assets) = rel_json.get("assets").and_then(Value::as_array) else {
        return ChecksumsAssetResult::Missing;
    };
    let sum_asset = assets.iter().find(|a| {
        a.get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| n.trim() == "SHA256SUMS.txt")
    });
    let Some(asset) = sum_asset else {
        return ChecksumsAssetResult::Missing;
    };
    let Some(download_url) = asset.get("browser_download_url").and_then(Value::as_str) else {
        return ChecksumsAssetResult::Missing;
    };

    let Ok(host) = parse_https_host(download_url) else {
        return ChecksumsAssetResult::Error {
            reason: "Invalid SHA256SUMS.txt asset URL".to_string(),
            fatal: true,
        };
    };
    if !ALLOWED_GITHUB_ASSET_HOSTS.contains(&host.as_str()) {
        return ChecksumsAssetResult::Error {
            reason: format!("Refusing to download SHA256SUMS.txt from untrusted host: {host}"),
            fatal: true,
        };
    }
    if let Some(size) = asset.get("size").and_then(Value::as_u64)
        && size > u64::try_from(MAX_CHECKSUMS_BYTES).unwrap_or(u64::MAX)
    {
        return ChecksumsAssetResult::Error {
            reason: "SHA256SUMS.txt exceeds maximum allowed size".to_string(),
            fatal: true,
        };
    }

    let dl_res = match client.get(
        download_url,
        &[("User-Agent", "agy-fast-updater")],
        timeout_ms,
    ) {
        Ok(res) => res,
        Err(reason) => {
            return ChecksumsAssetResult::Error {
                reason,
                fatal: true,
            };
        }
    };
    if !(200..300).contains(&dl_res.status) {
        return ChecksumsAssetResult::Error {
            reason: format!(
                "Downloading SHA256SUMS.txt failed with HTTP {}",
                dl_res.status
            ),
            fatal: true,
        };
    }
    if dl_res.body.len() > MAX_CHECKSUMS_BYTES {
        return ChecksumsAssetResult::Error {
            reason: "Downloaded SHA256SUMS.txt exceeds maximum allowed size".to_string(),
            fatal: true,
        };
    }
    ChecksumsAssetResult::Found(dl_res.body)
}

#[must_use]
pub fn parse_auto_update_mode(raw: &str) -> Option<AutoUpdateMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" | "on" | "1" | "true" => Some(AutoUpdateMode::Auto),
        "notify" | "check" => Some(AutoUpdateMode::Notify),
        "off" | "0" | "false" | "disabled" => Some(AutoUpdateMode::Off),
        _ => None,
    }
}

fn parse_auto_update_mode_value(raw: Option<&Value>) -> Option<AutoUpdateMode> {
    match raw? {
        Value::Bool(b) => Some(if *b {
            AutoUpdateMode::Auto
        } else {
            AutoUpdateMode::Off
        }),
        Value::String(s) => parse_auto_update_mode(s),
        _ => None,
    }
}

#[must_use]
pub fn parse_update_channel(raw: &str) -> Option<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "release" | "stable" => Some("release"),
        "main" | "nightly" | "edge" => Some("main"),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_loading_mode(raw: &str) -> Option<ToolLoadingMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "eager" => Some(ToolLoadingMode::Eager),
        "lazy" => Some(ToolLoadingMode::Lazy),
        _ => None,
    }
}

#[must_use]
pub fn parse_tool_profile(raw: &str) -> Option<ToolProfile> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "full" => Some(ToolProfile::Full),
        "readonly" => Some(ToolProfile::Readonly),
        "minimal" => Some(ToolProfile::Minimal),
        _ => None,
    }
}

const MAX_UPDATER_JSON_BYTES: u64 = 1024 * 1024;

fn read_json_map_nofollow(
    file_path: &Path,
    require_current_user: bool,
) -> Option<serde_json::Map<String, Value>> {
    let bytes =
        read_regular_file_nofollow_bounded(file_path, MAX_UPDATER_JSON_BYTES, require_current_user)
            .ok()?;
    let raw = std::str::from_utf8(&bytes).ok()?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<Value>(stripped).ok()? {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

fn read_json_object<T: for<'de> Deserialize<'de>>(file_path: &Path) -> Option<T> {
    let map = read_json_map_nofollow(file_path, false)?;
    serde_json::from_value(Value::Object(map)).ok()
}

fn read_staged_json_map(file_path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    let bytes = read_regular_file_nofollow_bounded(file_path, MAX_STAGED_FILE_BYTES, false)
        .map_err(|err| format!("Failed to read {}: {err}", file_path.display()))?;
    let raw = std::str::from_utf8(&bytes)
        .map_err(|err| format!("Invalid UTF-8 in {}: {err}", file_path.display()))?;
    let stripped = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    match serde_json::from_str::<Value>(stripped)
        .map_err(|err| format!("Invalid JSON in {}: {err}", file_path.display()))?
    {
        Value::Object(map) => Ok(map),
        _ => Err(format!(
            "{} must contain a JSON object",
            file_path.display()
        )),
    }
}

fn parse_updater_config_per_key(map: &serde_json::Map<String, Value>) -> UpdaterConfig {
    let opt_str = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    UpdaterConfig {
        auto_update: map
            .get("autoUpdate")
            .filter(|v| v.is_string() || v.is_boolean())
            .cloned(),
        check_interval_hours: map
            .get("checkIntervalHours")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite()),
        channel: opt_str("channel"),
        repo_url: opt_str("repoUrl"),
        edits_format: opt_str("editsFormat"),
        tool_loading: opt_str("toolLoading"),
        tool_profile: opt_str("toolProfile"),
        rules_profile: opt_str("rulesProfile"),
        node_path: opt_str("nodePath"),
    }
}

fn parse_update_state_per_key(map: &serde_json::Map<String, Value>) -> UpdateState {
    let opt_str = |key: &str| map.get(key).and_then(Value::as_str).map(str::to_string);
    let available_install_kind = map
        .get("availableInstallKind")
        .and_then(|v| serde_json::from_value::<InstallKind>(v.clone()).ok());
    let known_tag_commits = map
        .get("knownTagCommits")
        .and_then(Value::as_object)
        .map(|obj| {
            let mut out = BTreeMap::new();
            for (k, v) in obj {
                if let Some(s) = v.as_str() {
                    out.insert(k.clone(), s.to_string());
                }
            }
            out
        });
    UpdateState {
        last_check_at: opt_str("lastCheckAt"),
        last_check_attempt_at: opt_str("lastCheckAttemptAt"),
        latest_version: opt_str("latestVersion"),
        latest_ref: opt_str("latestRef"),
        available_version: opt_str("availableVersion"),
        available_ref: opt_str("availableRef"),
        available_commit: opt_str("availableCommit"),
        available_release_url: opt_str("availableReleaseUrl"),
        available_install_kind,
        available_reason: opt_str("availableReason"),
        skipped_version: opt_str("skippedVersion"),
        last_applied_version: opt_str("lastAppliedVersion"),
        last_applied_from: opt_str("lastAppliedFrom"),
        last_applied_at: opt_str("lastAppliedAt"),
        last_applied_commit: opt_str("lastAppliedCommit"),
        notified_applied_version: opt_str("notifiedAppliedVersion"),
        notified_available_version: opt_str("notifiedAvailableVersion"),
        notified_available_commit: opt_str("notifiedAvailableCommit"),
        known_tag_commits,
        last_error: opt_str("lastError"),
    }
}

fn ensure_private_cache_dir(dir: &Path) -> Result<PathBuf, String> {
    create_strict_dir_0700(dir, &[dir.to_path_buf()]).ok_or_else(|| {
        format!(
            "Refusing to access unsafe or non-owned cache directory: {}",
            dir.display()
        )
    })
}

fn write_bytes_atomically_inner(
    file_path: &Path,
    bytes: &[u8],
    private_cache: bool,
) -> Result<(), String> {
    let parent = file_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if private_cache {
        let _ = ensure_private_cache_dir(parent)?;
    } else {
        fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    if let Ok(meta) = fs::symlink_metadata(file_path)
        && meta.file_type().is_symlink()
    {
        return Err(format!(
            "Refusing to overwrite symlinked file: {}",
            file_path.display()
        ));
    }
    let mut tmp = tempfile::Builder::new()
        .prefix(".agy-tmp-")
        .tempfile_in(parent)
        .map_err(|err| err.to_string())?;
    #[cfg(unix)]
    if private_cache {
        use std::os::unix::fs::PermissionsExt;
        let _ = tmp
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600));
    }
    tmp.write_all(bytes).map_err(|err| err.to_string())?;
    tmp.flush().map_err(|err| err.to_string())?;
    tmp.persist(file_path)
        .map_err(|err| err.error.to_string())?;
    Ok(())
}

fn write_bytes_atomically(file_path: &Path, bytes: &[u8]) -> Result<(), String> {
    write_bytes_atomically_inner(file_path, bytes, false)
}

fn write_text_atomically(file_path: &Path, content: &str) -> Result<(), String> {
    write_bytes_atomically(file_path, content.as_bytes())
}

fn write_json_atomically<T: Serialize>(file_path: &Path, data: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(data).map_err(|err| err.to_string())?;
    text.push('\n');
    write_text_atomically(file_path, &text)
}

fn write_private_json_atomically<T: Serialize>(file_path: &Path, data: &T) -> Result<(), String> {
    let mut text = serde_json::to_string_pretty(data).map_err(|err| err.to_string())?;
    text.push('\n');
    if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_UPDATER_JSON_BYTES {
        return Err(format!(
            "Refusing to write {}: serialized JSON exceeds {MAX_UPDATER_JSON_BYTES} bytes",
            file_path.display()
        ));
    }
    write_bytes_atomically_inner(file_path, text.as_bytes(), true)
}

#[must_use]
pub fn read_updater_config(env: &EnvMap) -> UpdaterConfig {
    let paths = get_updater_paths(env, None);
    read_json_map_nofollow(&paths.config_file, true)
        .map(|m| parse_updater_config_per_key(&m))
        .unwrap_or_default()
}

pub fn write_updater_config(
    patch: &serde_json::Map<String, Value>,
    env: &EnvMap,
) -> Result<UpdaterConfig, String> {
    let paths = get_updater_paths(env, None);
    let mut existing: serde_json::Map<String, Value> =
        read_json_map_nofollow(&paths.config_file, true).unwrap_or_default();
    for (k, v) in patch {
        if v.is_null() {
            existing.remove(k);
        } else {
            existing.insert(k.clone(), v.clone());
        }
    }
    write_private_json_atomically(&paths.config_file, &existing)?;
    Ok(parse_updater_config_per_key(&existing))
}

#[must_use]
pub fn read_update_state(env: &EnvMap, plugin_dir: Option<&Path>) -> UpdateState {
    let paths = get_updater_paths(env, plugin_dir);
    read_json_map_nofollow(&paths.state_file, true)
        .map(|m| parse_update_state_per_key(&m))
        .unwrap_or_default()
}

pub fn write_update_state(
    patch: UpdateStatePatch,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    let paths = get_updater_paths(env, plugin_dir);
    let mut merged = read_json_map_nofollow(&paths.state_file, true)
        .map(|m| parse_update_state_per_key(&m))
        .unwrap_or_default();
    patch.apply_to(&mut merged);
    write_private_json_atomically(&paths.state_file, &merged)?;
    Ok(merged)
}

pub fn skip_update_version(
    raw_version: &str,
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<SkipUpdateResult, String> {
    let Some((maj, min, pat)) = parse_semver(raw_version) else {
        return Err(format!(
            "Invalid version '{raw_version}'. Expected semver like 0.3.1 or v0.3.1."
        ));
    };
    let version = format!("{maj}.{min}.{pat}");
    let state = write_update_state(
        UpdateStatePatch {
            skipped_version: Some(Some(version.clone())),
            notified_available_version: Some(Some(version.clone())),
            ..UpdateStatePatch::default()
        },
        env,
        plugin_dir,
    )?;
    Ok(SkipUpdateResult { version, state })
}

pub fn clear_skipped_version(
    env: &EnvMap,
    plugin_dir: Option<&Path>,
) -> Result<UpdateState, String> {
    write_update_state(
        UpdateStatePatch {
            skipped_version: Some(None),
            notified_available_version: Some(None),
            ..UpdateStatePatch::default()
        },
        env,
        plugin_dir,
    )
}

fn parse_node_path_preference(raw: Option<&str>, env: &EnvMap) -> String {
    let Some(s) = raw else {
        return String::new();
    };
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return String::new();
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower == "auto" {
        return "auto".to_string();
    }
    if lower == "node" || lower == "bare" {
        return "node".to_string();
    }
    let expanded = if trimmed == "~" {
        get_home_dir(env)
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        get_home_dir(env).join(rest)
    } else if cfg!(windows)
        && let Some(rest) = trimmed.strip_prefix("~\\")
    {
        get_home_dir(env).join(rest)
    } else {
        PathBuf::from(trimmed)
    };
    let exp_str = expanded.to_string_lossy();
    if exp_str.is_empty() || has_control_chars(&exp_str) || !expanded.is_absolute() {
        return String::new();
    }
    crate::utils::fs_utils::normalize_lexical(&expanded)
        .to_string_lossy()
        .into_owned()
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && (meta.permissions().mode() & 0o111) != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

fn resolve_node_command_for_plugin(
    mode_or_path: &str,
    env: &EnvMap,
    existing_command: Option<&str>,
) -> String {
    let parsed = parse_node_path_preference(Some(mode_or_path), env);
    let mode = if parsed.is_empty() {
        "auto"
    } else {
        parsed.as_str()
    };
    if mode == "node" {
        return "node".to_string();
    }
    if mode != "auto" && is_executable_file(Path::new(mode)) {
        return mode.to_string();
    }
    if let Some(existing) = existing_command.map(str::trim)
        && !existing.is_empty()
        && existing != "node"
        && !is_agy_fast_native_binary(Path::new(existing))
        && is_executable_file(Path::new(existing))
    {
        return existing.to_string();
    }
    "node".to_string()
}

fn is_agy_fast_native_binary(path: &Path) -> bool {
    let raw = path.to_string_lossy();
    let Some(file_name) = raw.rsplit(['/', '\\']).find(|seg| !seg.is_empty()) else {
        return false;
    };
    let lower = file_name.to_ascii_lowercase();
    let stem = lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .or_else(|| lower.strip_suffix(".bat"))
        .unwrap_or(&lower);
    stem == "agy-fast-mcp" || stem == "agy-fast"
}

fn extract_session_start_node_args(command: &str) -> Option<String> {
    let trimmed = command.trim();
    if let Some(rest) = trimmed.strip_prefix("node")
        && rest.starts_with(char::is_whitespace)
    {
        let args = rest.trim_start();
        if !args.is_empty() {
            return Some(args.to_string());
        }
    }
    if let Some(rest) = trimmed.strip_prefix("call")
        && rest.starts_with(char::is_whitespace)
    {
        let after_call = rest.trim_start();
        if let Some(after_quote) = after_call.strip_prefix('"')
            && let Some(end_quote) = after_quote.find('"')
        {
            let tail = after_quote.get(end_quote + 1..).unwrap_or("").trim_start();
            if !tail.is_empty() {
                return Some(tail.to_string());
            }
        }
    }
    if let Some(marker_idx) = trimmed.find(POSIX_HOOK_TAIL_MARKER)
        && trimmed.ends_with(POSIX_HOOK_END_SUFFIX)
    {
        let start = marker_idx + POSIX_HOOK_TAIL_MARKER.len();
        let end = trimmed.len().saturating_sub(POSIX_HOOK_END_SUFFIX.len());
        if end > start {
            return Some(trimmed.get(start..end).unwrap_or("").to_string());
        }
    }
    None
}

fn render_session_start_hook_command(
    node_args: &str,
    node_command: &str,
) -> Result<String, String> {
    if node_command == "node" {
        return Ok(format!("node {node_args}"));
    }
    if has_control_chars(node_command) {
        return Err(format!(
            "Unsafe control character in Node executable path: {node_command}"
        ));
    }
    if cfg!(windows) {
        if node_command.contains('"') {
            return Err(format!(
                "Unsafe quote character in Windows Node executable path: {node_command}"
            ));
        }
        return Ok(format!("call \"{node_command}\" {node_args}"));
    }
    let quoted = format!("'{}'", node_command.replace('\'', "'\\''"));
    Ok(format!(
        "N={quoted}; \
         [ -f \"$N\" ] && [ -x \"$N\" ] || {{ \
         N=''; \
         for c in \"$(command -v node 2>/dev/null || true)\" /opt/homebrew/bin/node /usr/local/bin/node /home/linuxbrew/.linuxbrew/bin/node /opt/local/bin/node /usr/bin/node \"${{HOME:+$HOME/.local/bin/node}}\" \"${{HOME:+$HOME/.volta/bin/node}}\" \"${{HOME:+$HOME/.local/share/fnm/aliases/default/bin/node}}\" \"${{HOME:+$HOME/.nvm/current/bin/node}}\" \"${{ANTIGRAVITY_NODE_PATH:-}}\" \"${{HOME:+$HOME/Library/Application Support/Antigravity/bin/agy-node}}\"; do \
         [ -n \"$c\" ] && [ -f \"$c\" ] && [ -x \"$c\" ] && N=\"$c\" && break; \
         done; :; }}; \
         [ -n \"$N\" ] && exec \"$N\" {node_args}{POSIX_HOOK_END_SUFFIX}"
    ))
}

pub fn apply_tool_loading_to_mcp_config(
    plugin_dir: &Path,
    mode: ToolLoadingMode,
    profile: ToolProfile,
    node_command: Option<&str>,
) -> Result<bool, String> {
    let mcp_path = plugin_dir.join("mcp_config.json");
    let mut cfg = read_staged_json_map(&mcp_path)?;
    let Some(servers) = cfg.get_mut("mcpServers").and_then(Value::as_object_mut) else {
        return Ok(false);
    };
    let Some(fast_obj) = servers.get_mut("fast").and_then(Value::as_object_mut) else {
        return Ok(false);
    };

    let enabled_tools = profile.tools();
    if !is_native_rust_plugin_install(plugin_dir)
        && let Some(cmd) = node_command.map(str::trim)
        && !cmd.is_empty()
    {
        fast_obj.insert("command".to_string(), Value::String(cmd.to_string()));
    }

    if let Some(args) = fast_obj.get("args").and_then(Value::as_array) {
        let mut cleaned: Vec<Value> = Vec::with_capacity(args.len() + 2);
        let mut i = 0usize;
        while i < args.len() {
            let arg = args.get(i);
            if arg.and_then(Value::as_str) == Some("--tools") {
                i += 2;
                continue;
            }
            if arg
                .and_then(Value::as_str)
                .is_some_and(|s| s.starts_with("--tools="))
            {
                i += 1;
                continue;
            }
            if let Some(v) = arg {
                cleaned.push(v.clone());
            }
            i += 1;
        }
        if profile != ToolProfile::Full {
            cleaned.push(Value::String("--tools".to_string()));
            cleaned.push(Value::String(enabled_tools.join(",")));
        }
        fast_obj.insert("args".to_string(), Value::Array(cleaned));
    }

    if mode == ToolLoadingMode::Lazy {
        fast_obj.remove("tools");
    } else {
        let mut tools_map = serde_json::Map::new();
        for &tool in enabled_tools {
            let mut entry = serde_json::Map::new();
            entry.insert("eager".to_string(), Value::Bool(true));
            tools_map.insert(tool.to_string(), Value::Object(entry));
        }
        fast_obj.insert("tools".to_string(), Value::Object(tools_map));
    }

    write_json_atomically(&mcp_path, &cfg)?;
    Ok(true)
}

pub fn apply_node_command_to_hooks_config(
    plugin_dir: &Path,
    node_command: &str,
) -> Result<bool, String> {
    if is_native_rust_plugin_install(plugin_dir) {
        return Ok(false);
    }
    let hooks_path = plugin_dir.join("hooks.json");
    let mut cfg = read_staged_json_map(&hooks_path)?;
    let Some(snapshot) = cfg
        .get_mut("agy-fast-snapshot")
        .and_then(Value::as_object_mut)
    else {
        return Ok(false);
    };
    let Some(session_start) = snapshot
        .get_mut("SessionStart")
        .and_then(Value::as_array_mut)
    else {
        return Ok(false);
    };
    if session_start.is_empty() {
        return Ok(false);
    }

    let mut changed = false;
    for entry in session_start.iter_mut() {
        let Some(obj) = entry.as_object_mut() else {
            continue;
        };
        let Some(cmd) = obj.get("command").and_then(Value::as_str) else {
            continue;
        };
        let Some(node_args) = extract_session_start_node_args(cmd) else {
            continue;
        };
        let next_cmd = render_session_start_hook_command(&node_args, node_command)?;
        if next_cmd != cmd {
            obj.insert("command".to_string(), Value::String(next_cmd));
            changed = true;
        }
    }
    if changed {
        write_json_atomically(&hooks_path, &cfg)?;
    }
    Ok(true)
}

pub fn resolve_updater_settings(env: &EnvMap) -> ResolvedUpdaterSettings {
    let cfg = read_updater_config(env);
    let env_mode = get_env(env, "AGY_FAST_AUTO_UPDATE").and_then(parse_auto_update_mode);
    let cfg_mode = parse_auto_update_mode_value(cfg.auto_update.as_ref());
    let mode = env_mode.or(cfg_mode).unwrap_or(AutoUpdateMode::Notify);

    let env_hours = get_env(env, "AGY_FAST_UPDATE_INTERVAL_HOURS")
        .and_then(|s| s.trim().parse::<f64>().ok())
        .filter(|h| h.is_finite() && *h >= 0.01);
    let cfg_hours = cfg
        .check_interval_hours
        .filter(|h| h.is_finite() && *h >= 0.01);
    let raw_hours = env_hours
        .or(cfg_hours)
        .unwrap_or(DEFAULT_CHECK_INTERVAL_HOURS);
    let check_interval_hours = raw_hours.clamp(0.01, 24.0 * 30.0);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "check_interval_hours is clamped to [0.01, 720.0], so ms fits well within u64"
    )]
    let check_interval_ms = (check_interval_hours * 3_600_000.0).round() as u64;

    let env_chan = get_env(env, "AGY_FAST_UPDATE_CHANNEL").and_then(UpdateChannel::from_str_opt);
    let cfg_chan = cfg.channel.as_deref().and_then(UpdateChannel::from_str_opt);
    let channel = env_chan.or(cfg_chan).unwrap_or(UpdateChannel::Release);

    let env_loading = get_env(env, "AGY_FAST_TOOL_LOADING").and_then(parse_tool_loading_mode);
    let cfg_loading = cfg
        .tool_loading
        .as_deref()
        .and_then(parse_tool_loading_mode);
    let tool_loading = env_loading
        .or(cfg_loading)
        .unwrap_or(ToolLoadingMode::Eager);

    let env_profile = get_env(env, "AGY_FAST_PROFILE").and_then(parse_tool_profile);
    let cfg_profile = cfg.tool_profile.as_deref().and_then(parse_tool_profile);
    let tool_profile = env_profile.or(cfg_profile).unwrap_or(ToolProfile::Full);

    let env_rules = parse_rules_profile(get_env(env, "AGY_FAST_RULES_PROFILE"));
    let cfg_rules = parse_rules_profile(cfg.rules_profile.as_deref());
    let rules_profile = env_rules.or(cfg_rules).unwrap_or(RulesProfile::Default);

    let env_node_bin = parse_node_path_preference(get_env(env, "AGY_FAST_NODE_PATH"), env);
    let cfg_node_bin = parse_node_path_preference(cfg.node_path.as_deref(), env);
    let node_path = if !env_node_bin.is_empty() {
        env_node_bin
    } else if !cfg_node_bin.is_empty() {
        cfg_node_bin
    } else {
        "auto".to_string()
    };

    let repo_url = get_env(env, "AGY_FAST_REPO")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .or_else(|| {
            cfg.repo_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or(DEFAULT_REPO_URL)
        .to_string();

    ResolvedUpdaterSettings {
        mode,
        check_interval_hours,
        check_interval_ms,
        channel,
        repo_url,
        tool_loading,
        tool_profile,
        rules_profile,
        node_path,
    }
}

#[must_use]
pub fn read_installed_version(plugin_dir: &Path) -> String {
    let manifest =
        read_json_object::<serde_json::Map<String, Value>>(&plugin_dir.join("plugin.json"));
    manifest
        .and_then(|m| {
            m.get("version")
                .and_then(Value::as_str)
                .map(str::trim)
                .map(str::to_string)
        })
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "0.0.0".to_string())
}

fn parse_iso_ms(raw: Option<&str>) -> Option<i64> {
    raw?.trim()
        .parse::<Timestamp>()
        .ok()
        .map(Timestamp::as_millisecond)
}

#[must_use]
pub fn should_trigger_background_check(state: &UpdateState, now_ms: i64, interval_ms: i64) -> bool {
    if let Some(last_completed) = parse_iso_ms(state.last_check_at.as_deref())
        && now_ms.saturating_sub(last_completed) < interval_ms
    {
        return false;
    }
    if let Some(last_attempt) = parse_iso_ms(state.last_check_attempt_at.as_deref())
        && now_ms.saturating_sub(last_attempt) < interval_ms.min(5 * 60 * 1000)
    {
        return false;
    }
    true
}

fn versions_equivalent(a: &str, b: &str) -> bool {
    a == b || compare_semver(a, b) == Ordering::Equal
}

pub fn consume_snapshot_update_notice(
    plugin_dir: &Path,
    current_version: &str,
    env: &EnvMap,
) -> Option<String> {
    let state = read_update_state(env, Some(plugin_dir));

    if let (Some(applied), Some(from)) = (
        state.last_applied_version.as_deref(),
        state.last_applied_from.as_deref(),
    ) && versions_equivalent(applied, current_version)
        && !versions_equivalent(from, current_version)
        && !state
            .notified_applied_version
            .as_deref()
            .is_some_and(|notified| versions_equivalent(notified, current_version))
    {
        let _ = write_update_state(
            UpdateStatePatch {
                notified_applied_version: Some(Some(current_version.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        return Some(format!(
            "[agy-fast] Auto-updated v{from} -> v{current_version} (rules/hooks active now; reload Desktop/IDE window if MCP was already running)."
        ));
    }

    let is_native = is_native_rust_plugin_install(plugin_dir);
    let installer_path = plugin_dir.join("scripts").join("install.mjs");
    let installer_str = installer_path.to_string_lossy();
    let is_manual = matches!(
        state.available_install_kind,
        Some(InstallKind::Symlink | InstallKind::DevSource | InstallKind::GitDirty)
    );
    let effective_native_kind = state
        .available_install_kind
        .unwrap_or_else(|| detect_install_kind(plugin_dir, env));
    let is_native_auto_eligible = is_native
        && effective_native_kind == InstallKind::Copied
        && !state
            .available_reason
            .as_deref()
            .is_some_and(|r| r.contains("manual update required"));

    if let Some(ver) = state.available_version.as_deref()
        && compare_semver(ver, current_version) == Ordering::Greater
    {
        if state
            .skipped_version
            .as_deref()
            .is_some_and(|skipped| versions_equivalent(skipped, ver))
            || state
                .notified_available_version
                .as_deref()
                .is_some_and(|notified| versions_equivalent(notified, ver))
        {
            return None;
        }
        let _ = write_update_state(
            UpdateStatePatch {
                notified_available_version: Some(Some(ver.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        let reason = state
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url_suffix = state
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        if is_native_auto_eligible {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Run: agy-fast update --prompt (or --skip-version {ver}){url_suffix}"
            ));
        }
        if is_native {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release`, or skip: agy-fast-mcp updater --skip-version {ver}{url_suffix}"
            ));
        }
        if is_manual {
            return Some(format!(
                "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Pull & build in repo, or skip: node \"{installer_str}\" update --skip-version {ver}{url_suffix}"
            ));
        }
        return Some(format!(
            "[agy-fast] Update available: v{current_version} -> v{ver}{reason}. Run: node \"{installer_str}\" update --prompt (or --skip-version {ver}){url_suffix}"
        ));
    }

    if state.available_version.is_none()
        && let Some(commit) = state.available_commit.as_deref()
        && !commit.is_empty()
        && state.last_applied_commit.as_deref() != Some(commit)
        && state.notified_available_commit.as_deref() != Some(commit)
    {
        let _ = write_update_state(
            UpdateStatePatch {
                notified_available_commit: Some(Some(commit.to_string())),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        );
        let ref_label = state
            .available_ref
            .as_deref()
            .filter(|r| !r.is_empty())
            .unwrap_or("main");
        let short = short_sha(commit, 7);
        let reason = state
            .available_reason
            .as_deref()
            .filter(|r| !r.is_empty())
            .map_or_else(String::new, |r| format!(" ({r})"));
        let url_suffix = state
            .available_release_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .map_or_else(String::new, |u| format!(" | {u}"));
        if is_native {
            return Some(format!(
                "[agy-fast] Update available on {ref_label} ({short}){reason}. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and re-run `./scripts/cutover.sh --yes`.{url_suffix}"
            ));
        }
        if is_manual {
            return Some(format!(
                "[agy-fast] Update available on {ref_label} ({short}){reason}. Pull & build in repo.{url_suffix}"
            ));
        }
        return Some(format!(
            "[agy-fast] Update available on {ref_label} ({short}){reason}. Run: node \"{installer_str}\" update --prompt{url_suffix}"
        ));
    }

    None
}

pub(crate) struct ExecResult {
    pub(crate) exit_code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
    pub(crate) timed_out: bool,
    pub(crate) error: Option<String>,
}

fn non_interactive_git_env(base: &EnvMap) -> EnvMap {
    let mut out = base.clone();
    out.insert("GIT_TERMINAL_PROMPT".to_string(), "0".to_string());
    out.insert("GIT_ASKPASS".to_string(), String::new());
    out.insert("SSH_ASKPASS".to_string(), String::new());
    out.insert(
        "GIT_SSH_COMMAND".to_string(),
        base.get("GIT_SSH_COMMAND")
            .cloned()
            .unwrap_or_else(|| "ssh -o BatchMode=yes".to_string()),
    );
    out
}

fn spawn_bounded_pipe_reader<R: Read + Send + 'static>(pipe: Option<R>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(reader) = pipe {
            let _ = reader.take(MAX_CHILD_PIPE_BYTES).read_to_end(&mut buf);
        }
        let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
    });
    rx
}

pub(crate) fn exec_binary_with_timeout(
    bin: &str,
    args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> ExecResult {
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            return ExecResult {
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                error: Some(err.to_string()),
            };
        }
    };

    let stdout_rx = spawn_bounded_pipe_reader(child.stdout.take());
    let stderr_rx = spawn_bounded_pipe_reader(child.stderr.take());

    let mut timed_out = false;
    let exit_code = match super::installer::agy_cli::wait_child_with_timeout(
        &mut child,
        Duration::from_millis(timeout_ms),
    ) {
        super::installer::agy_cli::ChildWaitOutcome::Exited(status) => status.code(),
        super::installer::agy_cli::ChildWaitOutcome::TimedOut => {
            timed_out = true;
            None
        }
        super::installer::agy_cli::ChildWaitOutcome::Error(_) => None,
    };

    let join_deadline = Instant::now() + PIPE_JOIN_TIMEOUT;
    let stdout = stdout_rx
        .recv_timeout(join_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    let stderr = stderr_rx
        .recv_timeout(join_deadline.saturating_duration_since(Instant::now()))
        .unwrap_or_default();
    ExecResult {
        exit_code,
        stdout,
        stderr,
        timed_out,
        error: None,
    }
}

fn exec_hardened_git_with_timeout(
    git_args: &[&str],
    cwd: &Path,
    timeout_ms: u64,
    env: &EnvMap,
) -> ExecResult {
    let mut full_args: Vec<&str> =
        Vec::with_capacity(HARDENED_GIT_CONFIG_ARGS.len() + 4 + git_args.len());
    full_args.extend_from_slice(HARDENED_GIT_CONFIG_ARGS);
    full_args.extend_from_slice(&[
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.ext.allow=never",
    ]);
    full_args.extend_from_slice(git_args);
    exec_binary_with_timeout("git", &full_args, cwd, timeout_ms, env)
}

#[must_use]
pub fn detect_install_kind(plugin_dir: &Path, env: &EnvMap) -> InstallKind {
    let resolved = resolve_path(&plugin_dir.to_string_lossy(), None);
    let Ok(lst) = fs::symlink_metadata(&resolved) else {
        return InstallKind::Copied;
    };
    if lst.file_type().is_symlink() {
        return InstallKind::Symlink;
    }

    let norm = resolved
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    let is_plugin_install_dir =
        norm.ends_with("/plugins/agy-fast") || norm.contains("/plugins/agy-fast/");

    if resolved.join(".git").exists() {
        let git_env = non_interactive_git_env(env);
        let status_res =
            exec_hardened_git_with_timeout(&["status", "--porcelain"], &resolved, 4_000, &git_env);
        if status_res.error.is_some()
            || status_res.timed_out
            || status_res.exit_code != Some(0)
            || !status_res.stdout.trim().is_empty()
        {
            return InstallKind::GitDirty;
        }
        return if is_plugin_install_dir {
            InstallKind::GitClone
        } else {
            InstallKind::DevSource
        };
    }

    if !is_plugin_install_dir && resolved.join("src").exists() {
        return InstallKind::DevSource;
    }
    InstallKind::Copied
}

pub fn extract_github_slug(repo_url: &str) -> Option<String> {
    let caps = GITHUB_SLUG_RE.as_ref()?.captures(repo_url.trim())?;
    let slug = caps.get(1)?.as_str();
    if slug.contains("..") {
        return None;
    }
    Some(slug.to_string())
}

pub fn build_github_release_url(
    repo_url: &str,
    git_ref: Option<&str>,
    commit_sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo_url)?;
    let trimmed_ref = git_ref.map(str::trim).filter(|s| !s.is_empty());
    if let Some(r) = trimmed_ref
        && parse_semver(r).is_some()
    {
        return Some(format!(
            "https://github.com/{slug}/releases/tag/{}",
            percent_encode_component(r)
        ));
    }
    if let Some(sha) = commit_sha.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!(
            "https://github.com/{slug}/commit/{}",
            percent_encode_component(sha)
        ));
    }
    if let Some(r) = trimmed_ref {
        return Some(format!(
            "https://github.com/{slug}/tree/{}",
            percent_encode_component(r)
        ));
    }
    Some(format!("https://github.com/{slug}/releases"))
}

pub fn build_github_compare_url(
    repo_url: &str,
    from_version: &str,
    to_ref: Option<&str>,
    to_commit_sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo_url)?;
    let (maj, min, pat) = parse_semver(from_version)?;
    let from_tag = format!("v{maj}.{min}.{pat}");
    let trimmed_ref = to_ref.map(str::trim).filter(|s| !s.is_empty());
    let to_target = if let Some(r) = trimmed_ref
        && parse_semver(r).is_some()
    {
        Some(r)
    } else {
        to_commit_sha
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(trimmed_ref)
    }?;
    if to_target == from_tag {
        return None;
    }
    Some(format!(
        "https://github.com/{slug}/compare/{}...{}",
        percent_encode_component(&from_tag),
        percent_encode_component(to_target)
    ))
}

fn sanitize_github_html_url(raw: Option<&str>, fallback: Option<String>) -> Option<String> {
    if let Some(s) = raw {
        let trimmed = s.trim();
        if trimmed
            .get(..19)
            .is_some_and(|p| p.eq_ignore_ascii_case("https://github.com/"))
        {
            return Some(trimmed.to_string());
        }
    }
    fallback
}

pub fn is_valid_repo_url_format(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.starts_with('-') || has_control_chars(trimmed) {
        return false;
    }
    REPO_SCHEME_RE
        .as_ref()
        .is_some_and(|re| re.is_match(trimmed))
        || REPO_FILE_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_SCP_RE.as_ref().is_some_and(|re| re.is_match(trimmed))
        || REPO_LOCAL_RE
            .as_ref()
            .is_some_and(|re| re.is_match(trimmed))
}

pub fn validate_repo_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim();
    if !is_valid_repo_url_format(trimmed) {
        return Err(format!("Invalid update repository URL: {raw}"));
    }
    Ok(trimmed.to_string())
}

pub fn fetch_latest_remote_version(
    repo_url: &str,
    channel: UpdateChannel,
    timeout_ms: u64,
    env: &EnvMap,
    client: Option<&dyn HttpClient>,
) -> Result<RemoteVersionInfo, String> {
    let safe_repo_url = validate_repo_url(repo_url)?;
    let git_env = non_interactive_git_env(env);
    let slug = extract_github_slug(&safe_repo_url);
    let gh_headers = [
        ("Accept", "application/vnd.github+json"),
        ("User-Agent", "agy-fast-updater"),
    ];
    let tmp_dir = std::env::temp_dir();
    let mut git_unavailable_or_failed = false;

    if channel == UpdateChannel::Release {
        let mut confirmed_untagged = false;
        let tags_res = exec_hardened_git_with_timeout(
            &["ls-remote", "--tags", "--", &safe_repo_url],
            &tmp_dir,
            timeout_ms,
            &git_env,
        );
        if tags_res.error.is_none() && !tags_res.timed_out && tags_res.exit_code == Some(0) {
            if let Some(latest) = pick_latest_semver_tag(&tags_res.stdout) {
                let release_url = build_github_release_url(
                    &safe_repo_url,
                    Some(&latest.tag),
                    Some(&latest.commit_sha),
                );
                return Ok(RemoteVersionInfo {
                    git_ref: latest.tag,
                    version: Some(latest.version),
                    commit_sha: Some(latest.commit_sha),
                    tag_object_sha: latest.tag_object_sha,
                    release_url,
                    published_at: None,
                    source: RemoteVersionSource::GitTags,
                });
            }
            confirmed_untagged = true;
        } else {
            git_unavailable_or_failed = true;
            let (Some(slug_str), Some(http)) = (slug.as_deref(), client) else {
                let stderr = tags_res.stderr.trim();
                let msg = if !stderr.is_empty() {
                    stderr.to_string()
                } else if let Some(err) = tags_res.error {
                    err
                } else if tags_res.timed_out {
                    format!("Timed out checking releases from: {safe_repo_url}")
                } else {
                    format!("Unable to reach update source: {safe_repo_url}")
                };
                return Err(msg);
            };

            let rel_url = format!("https://api.github.com/repos/{slug_str}/releases/latest");
            let rel_res = http.get(&rel_url, &gh_headers, timeout_ms)?;
            let check_tags_api = if (200..300).contains(&rel_res.status) {
                let json: Value =
                    serde_json::from_str(&rel_res.body).map_err(|err| err.to_string())?;
                if let Some(tag_name) = json.get("tag_name").and_then(Value::as_str)
                    && let Some((maj, min, pat)) = parse_semver(tag_name)
                {
                    let tag = tag_name.trim().to_string();
                    let fallback = build_github_release_url(&safe_repo_url, Some(&tag), None);
                    return Ok(RemoteVersionInfo {
                        git_ref: tag,
                        version: Some(format!("{maj}.{min}.{pat}")),
                        commit_sha: None,
                        tag_object_sha: None,
                        release_url: sanitize_github_html_url(
                            json.get("html_url").and_then(Value::as_str),
                            fallback,
                        ),
                        published_at: json
                            .get("published_at")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        source: RemoteVersionSource::GithubApi,
                    });
                }
                true
            } else if rel_res.status == 404 {
                true
            } else {
                return Err(format!(
                    "GitHub releases API returned HTTP {} for {slug_str}",
                    rel_res.status
                ));
            };

            if check_tags_api {
                let tags_url = format!("https://api.github.com/repos/{slug_str}/tags?per_page=30");
                let tags_api_res = http.get(&tags_url, &gh_headers, timeout_ms)?;
                if !(200..300).contains(&tags_api_res.status) {
                    return Err(format!(
                        "GitHub tags API returned HTTP {} for {slug_str}",
                        tags_api_res.status
                    ));
                }
                let raw_tags: Value =
                    serde_json::from_str(&tags_api_res.body).map_err(|err| err.to_string())?;
                let Some(arr) = raw_tags.as_array() else {
                    return Err(format!("Invalid GitHub tags API response for {slug_str}"));
                };
                let mut best: Option<(String, String, Option<String>)> = None;
                for item in arr {
                    let Some(name) = item.get("name").and_then(Value::as_str) else {
                        continue;
                    };
                    let Some((maj, min, pat)) = parse_semver(name) else {
                        continue;
                    };
                    let version = format!("{maj}.{min}.{pat}");
                    let is_newer = best
                        .as_ref()
                        .is_none_or(|b| compare_semver(&version, &b.1) == Ordering::Greater);
                    if is_newer {
                        let sha = item
                            .get("commit")
                            .and_then(|c| c.get("sha"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        best = Some((name.trim().to_string(), version, sha));
                    }
                }
                if let Some((tag, version, commit_sha)) = best {
                    let release_url =
                        build_github_release_url(&safe_repo_url, Some(&tag), commit_sha.as_deref());
                    return Ok(RemoteVersionInfo {
                        git_ref: tag,
                        version: Some(version),
                        commit_sha,
                        tag_object_sha: None,
                        release_url,
                        published_at: None,
                        source: RemoteVersionSource::GithubApi,
                    });
                }
                confirmed_untagged = true;
            }
        }

        if !confirmed_untagged {
            return Err(format!(
                "Unable to determine release version from: {safe_repo_url}"
            ));
        }
    }

    let mut head_err = String::new();
    if !git_unavailable_or_failed {
        let head_res = exec_hardened_git_with_timeout(
            &["ls-remote", "--", &safe_repo_url, "refs/heads/main", "HEAD"],
            &tmp_dir,
            timeout_ms,
            &git_env,
        );
        if head_res.error.is_none() && !head_res.timed_out && head_res.exit_code == Some(0) {
            let mut entries: Vec<(&str, &str)> = Vec::new();
            for line in head_res.stdout.lines() {
                let mut parts = line.split_whitespace();
                if let (Some(sha), Some(r)) = (parts.next(), parts.next())
                    && !sha.is_empty()
                {
                    entries.push((sha, r));
                }
            }
            let main_entry = entries
                .iter()
                .find(|&&(_, r)| r == "refs/heads/main")
                .copied();
            if let Some((sha, _)) = main_entry.or_else(|| entries.first().copied()) {
                let git_ref = if main_entry.is_some() { "main" } else { "HEAD" };
                return Ok(RemoteVersionInfo {
                    git_ref: git_ref.to_string(),
                    version: None,
                    commit_sha: Some(sha.to_string()),
                    tag_object_sha: None,
                    release_url: build_github_release_url(&safe_repo_url, Some(git_ref), Some(sha)),
                    published_at: None,
                    source: RemoteVersionSource::GitMain,
                });
            }
        }
        let stderr = head_res.stderr.trim();
        if !stderr.is_empty() {
            head_err = stderr.to_string();
        } else if let Some(err) = head_res.error {
            head_err = err;
        } else if head_res.timed_out {
            head_err = format!("Timed out checking main branch from: {safe_repo_url}");
        }
    }

    if let (Some(slug_str), Some(http)) = (slug.as_deref(), client) {
        let url = format!("https://api.github.com/repos/{slug_str}/commits/main");
        let commit_res = http.get(&url, &gh_headers, timeout_ms)?;
        if !(200..300).contains(&commit_res.status) {
            return Err(format!(
                "GitHub commits API returned HTTP {} for {slug_str}",
                commit_res.status
            ));
        }
        let json: Value = serde_json::from_str(&commit_res.body).map_err(|err| err.to_string())?;
        if let Some(sha) = json
            .get("sha")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let published_at = json
                .pointer("/commit/committer/date")
                .or_else(|| json.pointer("/commit/author/date"))
                .and_then(Value::as_str)
                .map(str::to_string);
            let fallback = build_github_release_url(&safe_repo_url, Some("main"), Some(sha));
            return Ok(RemoteVersionInfo {
                git_ref: "main".to_string(),
                version: None,
                commit_sha: Some(sha.to_string()),
                tag_object_sha: None,
                release_url: sanitize_github_html_url(
                    json.get("html_url").and_then(Value::as_str),
                    fallback,
                ),
                published_at,
                source: RemoteVersionSource::GithubApi,
            });
        }
    }

    Err(if head_err.is_empty() {
        format!("Unable to reach update source: {safe_repo_url}")
    } else {
        head_err
    })
}

pub(crate) fn run_mcp_smoke_check(
    target_path: &Path,
    is_native_binary: bool,
    env: &EnvMap,
) -> bool {
    let mut clean_env = env.clone();
    if cfg!(windows) {
        clean_env.retain(|k, _| !k.eq_ignore_ascii_case("AGY_FAST_TOOLS"));
    } else {
        clean_env.remove("AGY_FAST_TOOLS");
    }

    let mut cmd = if is_native_binary {
        Command::new(target_path)
    } else {
        let node_bin = resolve_node_command_for_plugin("auto", &clean_env, None);
        let mut c = Command::new(node_bin);
        c.arg(target_path);
        c
    };
    cmd.env_clear()
        .envs(&clean_env)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let Ok(mut child) = cmd.spawn() else {
        return false;
    };

    if let Some(mut stdin) = child.stdin.take() {
        let init_msg = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"updater","version":"1"}}}"#;
        let list_msg = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let _ = writeln!(stdin, "{init_msg}\n{list_msg}");
    }

    let stdout_rx = spawn_bounded_pipe_reader(child.stdout.take());

    let ok_exit = matches!(
        super::installer::agy_cli::wait_child_with_timeout(&mut child, Duration::from_secs(6)),
        super::installer::agy_cli::ChildWaitOutcome::Exited(status) if status.success()
    );

    let stdout = stdout_rx
        .recv_timeout(PIPE_JOIN_TIMEOUT)
        .unwrap_or_default();
    if !ok_exit {
        return false;
    }

    for line in stdout.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if val.get("id").and_then(Value::as_i64) == Some(2)
            && let Some(tools) = val.pointer("/result/tools").and_then(Value::as_array)
        {
            return tools.len() >= 4;
        }
    }
    false
}

pub fn verify_staged_plugin(staging_dir: &Path, env: &EnvMap) -> StagedVerifyResult {
    for &rel in UPDATER_RUNTIME_FILES {
        if !staging_dir.join(rel).exists() {
            return StagedVerifyResult {
                ok: false,
                version: "0.0.0".to_string(),
                reason: Some(format!("Missing required file: {rel}")),
            };
        }
    }

    let manifest =
        read_json_object::<serde_json::Map<String, Value>>(&staging_dir.join("plugin.json"));
    let Some(m) = manifest else {
        return StagedVerifyResult {
            ok: false,
            version: "0.0.0".to_string(),
            reason: Some("Invalid staged plugin.json manifest".to_string()),
        };
    };
    let name_ok = m.get("name").and_then(Value::as_str) == Some("agy-fast");
    let version = m
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| parse_semver(v).is_some())
        .map(str::to_string);
    let (true, Some(ver)) = (name_ok, version) else {
        return StagedVerifyResult {
            ok: false,
            version: "0.0.0".to_string(),
            reason: Some("Invalid staged plugin.json manifest".to_string()),
        };
    };

    let native_bin_name = if cfg!(windows) {
        "agy-fast-mcp.exe"
    } else {
        "agy-fast-mcp"
    };
    let native_bin_path = staging_dir.join("bin").join(native_bin_name);
    let has_native_bin = fs::symlink_metadata(&native_bin_path)
        .is_ok_and(|meta| !meta.file_type().is_symlink() && meta.is_file());
    let (smoke_ok, smoke_reason) = if has_native_bin {
        (
            run_mcp_smoke_check(&native_bin_path, true, env),
            "Staged native MCP server smoke check failed",
        )
    } else if is_native_rust_plugin_install(staging_dir) {
        (false, "Missing native MCP server binary in staged plugin")
    } else {
        let legacy_entry = staging_dir
            .join("dist")
            .join("mcp-server")
            .with_extension("mjs");
        if legacy_entry.is_file() {
            (
                run_mcp_smoke_check(&legacy_entry, false, env),
                "Staged MCP server smoke check failed",
            )
        } else {
            (false, "Missing MCP server entrypoint in staged plugin")
        }
    };
    if !smoke_ok {
        return StagedVerifyResult {
            ok: false,
            version: ver,
            reason: Some(smoke_reason.to_string()),
        };
    }

    StagedVerifyResult {
        ok: true,
        version: ver,
        reason: None,
    }
}

fn rollback_synced_files(applied: Vec<(PathBuf, Option<PathBuf>)>) {
    for (prev_dst, prev_backup) in applied.into_iter().rev() {
        if let Some(backup) = prev_backup {
            #[cfg(windows)]
            let _ = fs::remove_file(&prev_dst);
            let _ = fs::rename(&backup, &prev_dst);
        } else {
            let _ = fs::remove_file(&prev_dst);
        }
    }
}

pub fn sync_runtime_files_atomically(src_root: &Path, dst_root: &Path) -> Result<(), String> {
    fs::create_dir_all(dst_root).map_err(|err| err.to_string())?;
    let mut to_copy: Vec<&str> = UPDATER_RUNTIME_FILES
        .iter()
        .copied()
        .filter(|&rel| rel != "plugin.json")
        .collect();
    for &opt in UPDATER_OPTIONAL_FILES {
        if fs::symlink_metadata(src_root.join(opt)).is_ok() {
            to_copy.push(opt);
        }
    }
    to_copy.push("plugin.json");

    let backup_dir = tempfile::Builder::new()
        .prefix(".agy-backup-")
        .tempdir_in(dst_root)
        .map_err(|err| err.to_string())?;
    let mut applied: Vec<(PathBuf, Option<PathBuf>)> = Vec::with_capacity(to_copy.len());

    let sync_result: Result<(), String> = (|| {
        for (seq, rel) in to_copy.into_iter().enumerate() {
            let src = src_root.join(rel);
            let dst = dst_root.join(rel);
            let bytes = read_regular_file_nofollow_bounded(&src, MAX_STAGED_FILE_BYTES, false)
                .map_err(|err| format!("Failed reading staged file {rel}: {err}"))?;
            let parent = dst
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(dst_root);
            fs::create_dir_all(parent).map_err(|err| err.to_string())?;

            let mut tmp = tempfile::Builder::new()
                .prefix(".agy-tmp-")
                .tempfile_in(parent)
                .map_err(|err| err.to_string())?;
            tmp.write_all(&bytes).map_err(|err| err.to_string())?;
            tmp.flush().map_err(|err| err.to_string())?;

            let backup = if fs::symlink_metadata(&dst).is_ok() {
                let backup_path = backup_dir.path().join(seq.to_string());
                fs::rename(&dst, &backup_path).map_err(|err| err.to_string())?;
                Some(backup_path)
            } else {
                None
            };

            if let Err(persist_err) = tmp.persist(&dst) {
                if let Some(backup_path) = backup {
                    let _ = fs::rename(&backup_path, &dst);
                }
                return Err(persist_err.error.to_string());
            }
            applied.push((dst, backup));
        }
        Ok(())
    })();

    if let Err(err) = sync_result {
        rollback_synced_files(applied);
        return Err(err);
    }
    drop(backup_dir);
    Ok(())
}

struct UpdateLockGuard {
    #[cfg(not(unix))]
    lock_path: PathBuf,
    #[cfg(not(unix))]
    token: String,
    #[cfg(unix)]
    _file: File,
}

#[cfg(not(unix))]
impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        if let Some(info) = read_json_object::<serde_json::Map<String, Value>>(&self.lock_path)
            && info.get("token").and_then(Value::as_str) == Some(self.token.as_str())
        {
            let _ = fs::remove_file(&self.lock_path);
        }
    }
}

fn acquire_update_lock_checked(lock_path: &Path) -> Result<Option<UpdateLockGuard>, String> {
    if let Some(parent) = lock_path.parent() {
        ensure_private_cache_dir(parent)?;
    }
    Ok(acquire_update_lock_after_validation(lock_path))
}

#[cfg(test)]
fn acquire_update_lock(lock_path: &Path) -> Option<UpdateLockGuard> {
    acquire_update_lock_checked(lock_path).ok().flatten()
}

fn acquire_update_lock_after_validation(lock_path: &Path) -> Option<UpdateLockGuard> {
    let pid = std::process::id();
    let token = format!("{pid}-{}-{}", now_epoch_ms(), random_hex_bytes(16));

    #[cfg(unix)]
    {
        use rustix::fs::{FlockOperation, Mode, OFlags, flock, open};

        let fd = open(
            lock_path,
            OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .ok()?;
        let mut file = File::from(fd);
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        flock(&file, FlockOperation::NonBlockingLockExclusive).ok()?;
        let payload = serde_json::json!({
            "pid": pid,
            "token": token,
            "createdAt": now_iso(),
        });
        let write_res = file
            .set_len(0)
            .and_then(|()| file.write_all(payload.to_string().as_bytes()))
            .and_then(|()| file.flush());
        if write_res.is_err() {
            let _ = fs::remove_file(lock_path);
            return None;
        }
        // Keep the locked `File` alive inside `UpdateLockGuard` so the OS releases
        // `flock` automatically on drop or process crash without an unlink race.
        Some(UpdateLockGuard { _file: file })
    }

    #[cfg(not(unix))]
    {
        for _ in 0..2 {
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(lock_path)
            {
                Ok(mut file) => {
                    let payload = serde_json::json!({
                        "pid": pid,
                        "token": token,
                        "createdAt": now_iso(),
                    });
                    let write_ok = file
                        .write_all(payload.to_string().as_bytes())
                        .and_then(|()| file.flush())
                        .is_ok();
                    drop(file);
                    if !write_ok {
                        let _ = fs::remove_file(lock_path);
                        return None;
                    }
                    return Some(UpdateLockGuard {
                        lock_path: lock_path.to_path_buf(),
                        token,
                    });
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                    let Ok(meta) = fs::symlink_metadata(lock_path) else {
                        continue;
                    };
                    if meta.file_type().is_symlink() {
                        return None;
                    }
                    let mtime_ms = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
                    let stale_by_age = now_epoch_ms().saturating_sub(mtime_ms) > LOCK_STALE_MS;
                    let stale_by_pid =
                        read_json_object::<serde_json::Map<String, Value>>(lock_path)
                            .and_then(|info| {
                                info.get("pid")
                                    .and_then(Value::as_u64)
                                    .and_then(|p| u32::try_from(p).ok())
                            })
                            .is_some_and(|lock_pid| lock_pid == 0);
                    if stale_by_age || stale_by_pid {
                        // Avoid renaming a potentially live lock file; remove stale lock and retry `create_new`.
                        let _ = fs::remove_file(lock_path);
                        continue;
                    }
                    return None;
                }
                Err(_) => return None,
            }
        }
        None
    }
}

pub fn run_plugin_update(opts: &UpdateRunOptions<'_>) -> UpdateRunResult {
    let owned_env;
    let env = if let Some(e) = opts.env {
        e
    } else {
        owned_env = current_env();
        &owned_env
    };
    let default_client = UreqHttpClient;
    let client: &dyn HttpClient = opts.http_client.unwrap_or(&default_client);

    let plugin_dir = resolve_path(&opts.plugin_dir.to_string_lossy(), None);
    let paths = get_updater_paths(env, Some(&plugin_dir));
    let settings = resolve_updater_settings(env);
    let repo_url = opts
        .repo_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&settings.repo_url)
        .to_string();
    let channel = opts.channel.unwrap_or(settings.channel);
    let timeout_ms = opts.timeout_ms.unwrap_or(12_000);

    let current_version = read_installed_version(&plugin_dir);
    let install_kind = detect_install_kind(&plugin_dir, env);

    if opts.background && settings.mode == AutoUpdateMode::Off {
        return UpdateRunResult {
            status: UpdateRunStatus::SkippedDisabled,
            current_version,
            latest_version: None,
            latest_ref: None,
            commit_sha: None,
            release_url: None,
            compare_url: None,
            checksum_verified: None,
            published_at: None,
            install_kind,
            message: "Auto-update is disabled.".to_string(),
            error: None,
        };
    }

    let lock_guard = match acquire_update_lock_checked(&paths.lock_file) {
        Ok(Some(guard)) => guard,
        Ok(None) => {
            return UpdateRunResult {
                status: UpdateRunStatus::SkippedLocked,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: "Another update check is already in progress.".to_string(),
                error: None,
            };
        }
        Err(err) => {
            return UpdateRunResult {
                status: UpdateRunStatus::Error,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: format!("Cannot acquire update lock: {err}"),
                error: Some(err),
            };
        }
    };

    let timestamp = now_iso();
    let mut staging_dir: Option<PathBuf> = None;

    let outcome = run_plugin_update_inner(
        opts,
        env,
        client,
        &plugin_dir,
        &paths,
        &settings,
        &repo_url,
        channel,
        timeout_ms,
        &current_version,
        install_kind,
        &timestamp,
        &mut staging_dir,
    );

    let preserve_staging = matches!(&outcome, Err(msg) if msg.contains("rollback incomplete"));
    if let Some(dir) = staging_dir
        && !preserve_staging
    {
        let _ = fs::remove_dir_all(dir);
    }

    let final_result = match outcome {
        Ok(res) => res,
        Err(err_msg) => {
            let truncated: String = err_msg.chars().take(300).collect();
            let _ = write_update_state(
                UpdateStatePatch {
                    last_check_at: Some(Some(timestamp)),
                    last_error: Some(Some(truncated)),
                    ..UpdateStatePatch::default()
                },
                env,
                Some(&plugin_dir),
            );
            UpdateRunResult {
                status: UpdateRunStatus::Error,
                current_version,
                latest_version: None,
                latest_ref: None,
                commit_sha: None,
                release_url: None,
                compare_url: None,
                checksum_verified: None,
                published_at: None,
                install_kind,
                message: format!("Update check failed: {err_msg}"),
                error: Some(err_msg),
            }
        }
    };
    drop(lock_guard);
    final_result
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirrors runPluginUpdate try-block context cleanly"
)]
fn run_plugin_update_inner(
    opts: &UpdateRunOptions<'_>,
    env: &EnvMap,
    client: &dyn HttpClient,
    plugin_dir: &Path,
    paths: &UpdaterPaths,
    settings: &ResolvedUpdaterSettings,
    repo_url: &str,
    channel: UpdateChannel,
    timeout_ms: u64,
    current_version: &str,
    install_kind: InstallKind,
    timestamp: &str,
    staging_dir_out: &mut Option<PathBuf>,
) -> Result<UpdateRunResult, String> {
    let remote = fetch_latest_remote_version(repo_url, channel, timeout_ms, env, Some(client))?;
    let prev_state = read_update_state(env, Some(plugin_dir));
    if let Some(hijack_err) = detect_tag_hijack(
        &prev_state,
        &remote.git_ref,
        remote.commit_sha.as_deref(),
        remote.tag_object_sha.as_deref(),
    ) {
        return Err(hijack_err);
    }

    let compare_url = build_github_compare_url(
        repo_url,
        current_version,
        Some(&remote.git_ref),
        remote.commit_sha.as_deref(),
    );
    let updated_known_tags = merge_known_tag_commits(
        prev_state.known_tag_commits.as_ref(),
        &remote.git_ref,
        remote.commit_sha.as_deref(),
    );

    let has_newer_semver = remote
        .version
        .as_deref()
        .is_some_and(|v| compare_semver(v, current_version) == Ordering::Greater);
    let has_newer_main = remote.version.is_none()
        && remote.commit_sha.as_deref().is_some_and(|sha| {
            !sha.is_empty() && prev_state.last_applied_commit.as_deref() != Some(sha)
        });

    if !opts.force && !has_newer_semver && !has_newer_main {
        let clear_stale_skip = prev_state
            .skipped_version
            .as_deref()
            .is_some_and(|s| compare_semver(s, current_version) != Ordering::Greater);
        let latest = remote
            .version
            .clone()
            .unwrap_or_else(|| current_version.to_string());
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(Some(latest.clone())),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(None),
                available_ref: Some(None),
                available_commit: Some(None),
                available_release_url: Some(None),
                available_install_kind: Some(None),
                available_reason: Some(None),
                known_tag_commits: Some(updated_known_tags),
                skipped_version: if clear_stale_skip { Some(None) } else { None },
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::UpToDate,
            current_version: current_version.to_string(),
            latest_version: Some(latest),
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message: format!("agy-fast v{current_version} is already up to date."),
            error: None,
        });
    }

    let is_skipped_bg = opts.background
        && !opts.force
        && remote
            .version
            .as_deref()
            .is_some_and(|v| prev_state.skipped_version.as_deref() == Some(v));

    let effective_notify_only = opts.check_only
        || is_skipped_bg
        || (opts.background && settings.mode == AutoUpdateMode::Notify)
        || matches!(
            install_kind,
            InstallKind::Symlink | InstallKind::GitDirty | InstallKind::DevSource
        );

    if effective_notify_only {
        let reason = match install_kind {
            InstallKind::Symlink => Some("linked dev install"),
            InstallKind::GitDirty => Some("uncommitted local changes"),
            InstallKind::DevSource => Some("local source repo"),
            InstallKind::Copied | InstallKind::GitClone => {
                if is_skipped_bg {
                    Some("skipped by user")
                } else if settings.mode == AutoUpdateMode::Notify {
                    Some("notify mode")
                } else {
                    None
                }
            }
        };

        let should_clear_skip = prev_state.skipped_version.as_deref().is_some_and(|skip| {
            remote
                .version
                .as_deref()
                .is_some_and(|rv| compare_semver(rv, skip) == Ordering::Greater)
                || compare_semver(skip, current_version) != Ordering::Greater
        });

        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(remote.version.clone()),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(remote.version.clone()),
                available_ref: Some(Some(remote.git_ref.clone())),
                available_commit: Some(remote.commit_sha.clone()),
                available_release_url: Some(remote.release_url.clone()),
                available_install_kind: Some(Some(install_kind)),
                available_reason: Some(reason.map(str::to_string)),
                known_tag_commits: Some(updated_known_tags),
                skipped_version: if should_clear_skip { Some(None) } else { None },
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;

        let reason_suffix = reason.map_or_else(String::new, |r| format!(" ({r})"));
        let message = if let Some(ver) = &remote.version {
            format!("Update available: v{current_version} -> v{ver}{reason_suffix}.")
        } else {
            format!(
                "Update available on branch '{}'{reason_suffix}.",
                remote.git_ref
            )
        };
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::Available,
            current_version: current_version.to_string(),
            latest_version: remote.version,
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message,
            error: None,
        });
    }

    if is_native_rust_plugin_install(plugin_dir) {
        let safe_repo_url = validate_repo_url(repo_url)?;
        if install_kind == InstallKind::Copied
            && remote.version.is_some()
            && let Some(slug) = extract_github_slug(&safe_repo_url)
            && !super::native_update::candidate_release_archive_names().is_empty()
        {
            let staging_dir = paths.cache_dir.join(format!(
                "staging-native-{}-{}",
                std::process::id(),
                now_epoch_ms()
            ));
            *staging_dir_out = Some(staging_dir.clone());
            return super::native_update::apply_native_release_update(
                &super::native_update::NativeUpdateContext {
                    plugin_dir,
                    staging_dir: &staging_dir,
                    slug: &slug,
                    remote: &remote,
                    current_version,
                    install_kind,
                    updated_known_tags,
                    compare_url,
                    explicit_checksums: opts.checksums_text.as_deref(),
                    timeout_ms,
                    timestamp,
                    env,
                    client,
                },
            );
        }

        let native_reason = "native Rust install; manual update required";
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(remote.version.clone()),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(remote.version.clone()),
                available_ref: Some(Some(remote.git_ref.clone())),
                available_commit: Some(remote.commit_sha.clone()),
                available_release_url: Some(remote.release_url.clone()),
                available_install_kind: Some(Some(install_kind)),
                available_reason: Some(Some(native_reason.to_string())),
                known_tag_commits: Some(updated_known_tags),
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        let version_label = remote.version.as_deref().map_or_else(
            || format!("branch '{}'", remote.git_ref),
            |ver| format!("v{current_version} -> v{ver}"),
        );
        let message = format!(
            "Update available ({version_label}), but automatic updates for native installs require a published GitHub release tag on a copied install. Update via GitHub Releases ({NATIVE_RELEASES_URL}) or rebuild with `cargo build --release` and re-run `./scripts/cutover.sh --yes`."
        );
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::ManualUpdateRequired,
            current_version: current_version.to_string(),
            latest_version: remote.version,
            latest_ref: Some(remote.git_ref),
            commit_sha: remote.commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at,
            install_kind,
            message,
            error: None,
        });
    }

    let staging_dir =
        paths
            .cache_dir
            .join(format!("staging-{}-{}", std::process::id(), now_epoch_ms()));
    *staging_dir_out = Some(staging_dir.clone());
    let _ = ensure_private_cache_dir(&paths.cache_dir)?;
    let git_env = non_interactive_git_env(env);
    let safe_repo_url = validate_repo_url(repo_url)?;
    let staging_str = staging_dir.to_string_lossy().into_owned();

    let clone_args: Vec<&str> = if remote.git_ref == "HEAD" {
        vec![
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "clone",
            "--depth",
            "1",
            "--",
            &safe_repo_url,
            &staging_str,
        ]
    } else {
        vec![
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.eol=lf",
            "clone",
            "--depth",
            "1",
            "--branch",
            &remote.git_ref,
            "--",
            &safe_repo_url,
            &staging_str,
        ]
    };

    let clone_res = exec_hardened_git_with_timeout(
        &clone_args,
        &paths.cache_dir,
        timeout_ms.max(30_000),
        &git_env,
    );
    if clone_res.error.is_some() || clone_res.timed_out || clone_res.exit_code != Some(0) {
        let stderr = clone_res.stderr.trim();
        return Err(if !stderr.is_empty() {
            stderr.to_string()
        } else if let Some(err) = clone_res.error {
            err
        } else {
            format!("git clone failed for {}", remote.git_ref)
        });
    }

    let head_rev =
        exec_hardened_git_with_timeout(&["rev-parse", "HEAD"], &staging_dir, 5_000, &git_env);
    let staged_commit_sha =
        if head_rev.error.is_none() && !head_rev.timed_out && head_rev.exit_code == Some(0) {
            normalize_commit_sha(Some(&head_rev.stdout))
        } else {
            None
        };
    let expected_commit_sha = normalize_commit_sha(remote.commit_sha.as_deref());
    if let Some(exp) = expected_commit_sha.as_deref()
        && staged_commit_sha.as_deref() != Some(exp)
    {
        return Err(if let Some(got) = staged_commit_sha.as_deref() {
            format!(
                "Security check failed: cloned '{}' resolved to commit {}, expected {} (possible tag hijack during fetch).",
                remote.git_ref,
                short_sha(got, 12),
                short_sha(exp, 12),
            )
        } else {
            format!(
                "Security check failed: unable to verify cloned HEAD commit for '{}' (expected {}).",
                remote.git_ref,
                short_sha(exp, 12),
            )
        });
    }
    if let Some(hijack_err) = detect_tag_hijack(
        &prev_state,
        &remote.git_ref,
        staged_commit_sha.as_deref(),
        remote.tag_object_sha.as_deref(),
    ) {
        return Err(hijack_err);
    }

    let effective_commit_sha = staged_commit_sha
        .or(expected_commit_sha)
        .or(remote.commit_sha.clone());
    let final_known_tags = merge_known_tag_commits(
        updated_known_tags.as_ref(),
        &remote.git_ref,
        effective_commit_sha.as_deref(),
    );

    let mut checksum_verified = false;
    let require_checksums = is_checksums_required(env);
    let mut checksums_text = opts.checksums_text.clone();
    if checksums_text.is_none() {
        if remote.version.is_none() {
            if require_checksums {
                return Err(format!(
                    "SHA256SUMS.txt verification required (AGY_FAST_REQUIRE_CHECKSUMS=1), but ref '{}' has no release tag or SHA256SUMS.txt asset.",
                    remote.git_ref
                ));
            }
        } else if extract_github_slug(&safe_repo_url).is_some() {
            match fetch_release_checksums_asset(&safe_repo_url, &remote.git_ref, timeout_ms, client)
            {
                ChecksumsAssetResult::Found(text) => checksums_text = Some(text),
                ChecksumsAssetResult::Error { reason, fatal } if fatal || require_checksums => {
                    return Err(if require_checksums {
                        format!(
                            "SHA256SUMS.txt verification required (AGY_FAST_REQUIRE_CHECKSUMS=1): {reason}"
                        )
                    } else {
                        format!("Security check failed: {reason}")
                    });
                }
                ChecksumsAssetResult::Missing | ChecksumsAssetResult::Error { .. }
                    if require_checksums =>
                {
                    return Err(format!(
                        "SHA256SUMS.txt verification required (AGY_FAST_REQUIRE_CHECKSUMS=1), but release '{}' has no SHA256SUMS.txt asset.",
                        remote.git_ref
                    ));
                }
                ChecksumsAssetResult::Missing | ChecksumsAssetResult::Error { .. } => {}
            }
        } else if require_checksums {
            return Err(format!(
                "SHA256SUMS.txt verification required (AGY_FAST_REQUIRE_CHECKSUMS=1), but update source '{safe_repo_url}' does not publish GitHub release checksums."
            ));
        }
    }

    if let Some(text) = checksums_text.as_deref() {
        let sum_check = verify_staged_checksums(
            &staging_dir,
            text,
            remote.version.as_ref().map(|_| remote.git_ref.as_str()),
            effective_commit_sha.as_deref(),
        );
        if !sum_check.ok {
            return Err(format!(
                "Security check failed: {}",
                sum_check
                    .reason
                    .unwrap_or_else(|| "SHA256SUMS.txt verification failed".to_string())
            ));
        }
        checksum_verified = true;
    }

    let staged_check = verify_staged_plugin(&staging_dir, env);
    if !staged_check.ok {
        return Err(staged_check
            .reason
            .unwrap_or_else(|| "Staged plugin validation failed".to_string()));
    }

    if !opts.force
        && remote.version.is_none()
        && (compare_semver(&staged_check.version, current_version) == Ordering::Less
            || (compare_semver(&staged_check.version, current_version) == Ordering::Equal
                && prev_state.last_applied_commit.is_none()))
    {
        write_update_state(
            UpdateStatePatch {
                last_check_at: Some(Some(timestamp.to_string())),
                latest_version: Some(Some(staged_check.version.clone())),
                latest_ref: Some(Some(remote.git_ref.clone())),
                available_version: Some(None),
                available_ref: Some(None),
                available_commit: Some(None),
                available_release_url: Some(None),
                available_install_kind: Some(None),
                available_reason: Some(None),
                last_applied_commit: Some(effective_commit_sha.clone()),
                known_tag_commits: Some(final_known_tags),
                last_error: Some(None),
                ..UpdateStatePatch::default()
            },
            env,
            Some(plugin_dir),
        )?;
        return Ok(UpdateRunResult {
            status: UpdateRunStatus::UpToDate,
            current_version: current_version.to_string(),
            latest_version: Some(staged_check.version),
            latest_ref: Some(remote.git_ref),
            commit_sha: effective_commit_sha,
            release_url: remote.release_url,
            compare_url,
            checksum_verified: Some(checksum_verified),
            published_at: remote.published_at,
            install_kind,
            message: format!("agy-fast v{current_version} is already up to date."),
            error: None,
        });
    }

    if install_kind == InstallKind::GitClone {
        let fetch_res = exec_hardened_git_with_timeout(
            &["fetch", "--depth", "1", &staging_str, "HEAD"],
            plugin_dir,
            timeout_ms.max(20_000),
            &git_env,
        );
        if fetch_res.error.is_some() || fetch_res.timed_out || fetch_res.exit_code != Some(0) {
            let stderr = fetch_res.stderr.trim();
            return Err(if !stderr.is_empty() {
                stderr.to_string()
            } else if let Some(err) = fetch_res.error {
                err
            } else if fetch_res.timed_out {
                "git fetch timed out in plugin clone".to_string()
            } else {
                "git fetch failed in plugin clone".to_string()
            });
        }
        let checkout_res = exec_hardened_git_with_timeout(
            &["checkout", "-q", "FETCH_HEAD"],
            plugin_dir,
            10_000,
            &git_env,
        );
        if checkout_res.error.is_some()
            || checkout_res.timed_out
            || checkout_res.exit_code != Some(0)
        {
            let stderr = checkout_res.stderr.trim();
            return Err(if !stderr.is_empty() {
                stderr.to_string()
            } else if let Some(err) = checkout_res.error {
                err
            } else if checkout_res.timed_out {
                "git checkout timed out in plugin clone".to_string()
            } else {
                "git checkout failed in plugin clone".to_string()
            });
        }
    } else {
        let existing_mcp =
            read_json_object::<serde_json::Map<String, Value>>(&plugin_dir.join("mcp_config.json"));
        let existing_cmd = existing_mcp
            .as_ref()
            .and_then(|m| m.get("mcpServers"))
            .and_then(|s| s.get("fast"))
            .and_then(|f| f.get("command"))
            .and_then(Value::as_str);
        let resolved_node = resolve_node_command_for_plugin(&settings.node_path, env, existing_cmd);
        apply_tool_loading_to_mcp_config(
            &staging_dir,
            settings.tool_loading,
            settings.tool_profile,
            Some(&resolved_node),
        )?;
        apply_node_command_to_hooks_config(&staging_dir, &resolved_node)?;

        let mut default_rules_backup: Option<String> = None;
        if settings.rules_profile == RulesProfile::Compact {
            let staged_rules_path = staging_dir.join("rules").join("AGENTS.md");
            if let Ok(staged_default) = fs::read_to_string(&staged_rules_path)
                && !staged_default.contains(COMPACT_RULES_MARKER)
            {
                default_rules_backup = Some(staged_default);
            }
            write_text_atomically(&staged_rules_path, &render_compact_plugin_rules())?;
        }
        sync_runtime_files_atomically(&staging_dir, plugin_dir)?;
        let backup_path = plugin_dir.join("scripts").join(".rules-default.md");
        if settings.rules_profile == RulesProfile::Compact
            && let Some(backup) = default_rules_backup
        {
            write_text_atomically(&backup_path, &backup)?;
        } else if settings.rules_profile == RulesProfile::Default {
            let _ = fs::remove_file(&backup_path);
        }
    }

    write_update_state(
        UpdateStatePatch {
            last_check_at: Some(Some(timestamp.to_string())),
            latest_version: Some(Some(staged_check.version.clone())),
            latest_ref: Some(Some(remote.git_ref.clone())),
            available_version: Some(None),
            available_ref: Some(None),
            available_commit: Some(None),
            available_release_url: Some(None),
            available_install_kind: Some(None),
            available_reason: Some(None),
            skipped_version: Some(None),
            last_applied_version: Some(Some(staged_check.version.clone())),
            last_applied_from: Some(Some(current_version.to_string())),
            last_applied_at: Some(Some(timestamp.to_string())),
            last_applied_commit: Some(effective_commit_sha.clone()),
            known_tag_commits: Some(final_known_tags),
            // Keep the SessionStart reload reminder pending; the direct updater command does
            // not deliver reload guidance on its own.
            notified_applied_version: Some(None),
            last_error: Some(None),
            ..UpdateStatePatch::default()
        },
        env,
        Some(plugin_dir),
    )?;

    let verified_suffix = if checksum_verified {
        ", SHA-256 verified"
    } else {
        ""
    };
    Ok(UpdateRunResult {
        status: UpdateRunStatus::Updated,
        current_version: current_version.to_string(),
        latest_version: Some(staged_check.version.clone()),
        latest_ref: Some(remote.git_ref),
        commit_sha: effective_commit_sha,
        release_url: remote.release_url,
        compare_url,
        checksum_verified: Some(checksum_verified),
        published_at: remote.published_at,
        install_kind,
        message: format!(
            "Updated agy-fast v{current_version} -> v{} ({}{verified_suffix}).",
            staged_check.version,
            install_kind.as_str(),
        ),
        error: None,
    })
}

#[must_use]
pub fn spawn_background_update_check(plugin_dir: &Path, env: &EnvMap) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let mut cmd = Command::new(exe);
    cmd.arg("updater")
        .arg("--background")
        .arg("--plugin-dir")
        .arg(plugin_dir)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        cmd.creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    }

    cmd.spawn().is_ok()
}

// ---------------------------------------------------------------------------
// CLI entrypoint (port of src/updater.ts)
// ---------------------------------------------------------------------------

struct CliOptions {
    plugin_dir: PathBuf,
    background: bool,
    check_only: bool,
    force: bool,
    json: bool,
    help: bool,
    skip_version: Option<String>,
    clear_skip: bool,
    channel: Option<UpdateChannel>,
    repo_url: Option<String>,
}

fn match_flag(arg: &str, flag: &str) -> bool {
    arg == flag
        || arg
            .strip_prefix(flag)
            .is_some_and(|rest| rest.starts_with('='))
}

fn consume_flag_value(args: &[String], idx: usize, flag: &str) -> Result<(String, usize), String> {
    let arg = args.get(idx).map_or("", String::as_str);
    let eq_prefix = format!("{flag}=");
    let (is_equals, value, next_idx) = if let Some(rest) = arg.strip_prefix(&eq_prefix) {
        (true, Some(rest), idx)
    } else {
        (false, args.get(idx + 1).map(String::as_str), idx + 1)
    };
    let Some(val) = value else {
        return Err(format!("Missing value after {flag}"));
    };
    if val.trim().is_empty() || (!is_equals && val.starts_with('-')) {
        return Err(format!("Missing value after {flag}"));
    }
    if has_control_chars(val) {
        return Err(format!("Invalid control character in value for {flag}"));
    }
    Ok((val.to_string(), next_idx))
}

fn default_plugin_dir() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
    {
        if parent.join("plugin.json").exists() {
            return parent.to_path_buf();
        }
        if let Some(grand) = parent.parent() {
            return grand.to_path_buf();
        }
        return parent.to_path_buf();
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

fn parse_cli_args(args: &[String]) -> Result<CliOptions, String> {
    let mut opts = CliOptions {
        plugin_dir: default_plugin_dir(),
        background: false,
        check_only: false,
        force: false,
        json: false,
        help: false,
        skip_version: None,
        clear_skip: false,
        channel: None,
        repo_url: None,
    };

    let mut i = 0usize;
    while i < args.len() {
        let a = args.get(i).map_or("", String::as_str);
        if a == "--help" || a == "-h" {
            opts.help = true;
        } else if a == "--background" {
            opts.background = true;
        } else if a == "--check" {
            opts.check_only = true;
        } else if a == "--force" {
            opts.force = true;
        } else if a == "--json" {
            opts.json = true;
        } else if a == "--clear-skip" {
            opts.clear_skip = true;
        } else if match_flag(a, "--skip-version") {
            let (value, next_idx) = consume_flag_value(args, i, "--skip-version")?;
            let trimmed = value.trim();
            if trimmed.starts_with('-') {
                return Err("Missing value after --skip-version".to_string());
            }
            opts.skip_version = Some(trimmed.to_string());
            i = next_idx;
        } else if match_flag(a, "--plugin-dir") {
            let (value, next_idx) = consume_flag_value(args, i, "--plugin-dir")?;
            opts.plugin_dir = resolve_path(&value, None);
            i = next_idx;
        } else if match_flag(a, "--channel") {
            let (value, next_idx) = consume_flag_value(args, i, "--channel")?;
            let Some(parsed) = UpdateChannel::from_str_opt(&value) else {
                return Err("Invalid --channel value (expected 'release' or 'main')".to_string());
            };
            opts.channel = Some(parsed);
            i = next_idx;
        } else if match_flag(a, "--repo") {
            let (value, next_idx) = consume_flag_value(args, i, "--repo")?;
            opts.repo_url = Some(validate_repo_url(&value)?);
            i = next_idx;
        } else {
            return Err(format!("Unknown updater option: {a}"));
        }
        i += 1;
    }

    Ok(opts)
}

fn print_updater_help() {
    let text = [
        "Usage: agy-fast updater [options]",
        "",
        "Options:",
        "  --check                    Check for available updates without installing",
        "  --force                    Bypass check interval / skipped version checks",
        "  --background               Run silently in background mode",
        "  --json                     Emit structured JSON result on stdout",
        "  --plugin-dir <dir>         Target installed plugin directory",
        "  --channel <release|main>   Override update channel for this run",
        "  --repo <url>               Override git repository URL for this run",
        "  --skip-version <semver>    Skip notifications for a specific release version",
        "  --clear-skip               Clear skipped version preference",
        "  -h, --help                 Show this help message",
        "",
    ]
    .join("\n");
    print!("{text}");
}

fn emit_cli_error(err_msg: &str, args: &[String]) -> u8 {
    if args.iter().any(|a| a == "--background") {
        return 0;
    }
    if args.iter().any(|a| a == "--json") {
        let payload = serde_json::json!({
            "status": "error",
            "message": err_msg,
            "error": err_msg,
        });
        if let Ok(text) = serde_json::to_string_pretty(&payload) {
            println!("{text}");
        }
    } else {
        eprintln!("Error: {err_msg}");
    }
    1
}

#[must_use]
pub fn run_updater_cli(args: &[String]) -> u8 {
    let opts = match parse_cli_args(args) {
        Ok(o) => o,
        Err(err) => return emit_cli_error(&err, args),
    };

    if opts.help {
        print_updater_help();
        return 0;
    }

    let env = current_env();

    if opts.clear_skip {
        if let Err(err) = clear_skipped_version(&env, Some(&opts.plugin_dir)) {
            return emit_cli_error(&err, args);
        }
        let message = "Cleared skipped agy-fast version preference.";
        if opts.json {
            let payload = serde_json::json!({
                "status": "cleared-skip",
                "message": message,
            });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                println!("{text}");
            }
        } else {
            println!("{message}");
        }
        return 0;
    }

    if let Some(skip_ver) = &opts.skip_version {
        let skipped = match skip_update_version(skip_ver, &env, Some(&opts.plugin_dir)) {
            Ok(res) => res,
            Err(err) => return emit_cli_error(&err, args),
        };
        let message = format!(
            "Skipped agy-fast v{}. You will be notified again when a newer release is published.",
            skipped.version
        );
        if opts.json {
            let payload = serde_json::json!({
                "status": "skipped-version",
                "skippedVersion": skipped.version,
                "message": message,
            });
            if let Ok(text) = serde_json::to_string_pretty(&payload) {
                println!("{text}");
            }
        } else {
            println!("{message}");
        }
        return 0;
    }

    let result = run_plugin_update(&UpdateRunOptions {
        plugin_dir: opts.plugin_dir,
        background: opts.background,
        check_only: opts.check_only,
        force: opts.force,
        channel: opts.channel,
        repo_url: opts.repo_url,
        timeout_ms: None,
        env: Some(&env),
        http_client: None,
        checksums_text: None,
    });

    if opts.background {
        return 0;
    }

    if opts.json {
        if let Ok(text) = serde_json::to_string_pretty(&result) {
            println!("{text}");
        }
    } else {
        println!("{}", result.message);
    }

    u8::from(result.status == UpdateRunStatus::Error)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockHttpClient {
        responses: BTreeMap<String, Result<HttpResponse, String>>,
    }

    impl HttpClient for MockHttpClient {
        fn get(
            &self,
            url: &str,
            _headers: &[(&str, &str)],
            _timeout_ms: u64,
        ) -> Result<HttpResponse, String> {
            self.responses
                .get(url)
                .cloned()
                .unwrap_or_else(|| Err(format!("unexpected mock URL: {url}")))
        }
    }

    #[test]
    fn channel_and_repo_validation() {
        assert_eq!(parse_update_channel("release"), Some("release"));
        assert_eq!(parse_update_channel("STABLE"), Some("release"));
        assert_eq!(parse_update_channel("nightly"), Some("main"));
        assert_eq!(parse_update_channel("edge"), Some("main"));
        assert_eq!(parse_update_channel("beta"), None);

        assert!(validate_repo_url("https://github.com/PyModel/agy-fast-rs.git").is_ok());
        assert!(validate_repo_url("git@github.com:PyModel/agy-fast-rs.git").is_ok());
        assert!(validate_repo_url("--upload-pack=evil").is_err());
        assert!(validate_repo_url("https://example.com/a\nb").is_err());
    }

    #[test]
    fn semver_ordering_and_tag_hijack() {
        assert_eq!(compare_semver("v0.3.2", "0.3.10"), Ordering::Less);
        assert_eq!(compare_semver("1.0.0", "v1.0.0"), Ordering::Equal);
        assert_eq!(compare_semver("2.0.0", "1.9.9"), Ordering::Greater);

        let sha_a = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let sha_b = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let mut known = BTreeMap::new();
        known.insert("v0.4.0".to_string(), sha_a.to_string());
        let state = UpdateState {
            known_tag_commits: Some(known),
            ..UpdateState::default()
        };
        assert!(detect_tag_hijack(&state, "v0.4.0", Some(sha_a), None).is_none());
        assert!(detect_tag_hijack(&state, "v0.4.0", Some(sha_b), None).is_some());
    }

    #[test]
    fn skip_and_clear_version_roundtrip() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut env = EnvMap::new();
        env.insert(
            "AGY_FAST_CACHE_DIR".to_string(),
            dir.path().to_string_lossy().into_owned(),
        );
        let skipped = skip_update_version("v0.4.1", &env, None)?;
        assert_eq!(skipped.version, "0.4.1");
        assert_eq!(skipped.state.skipped_version.as_deref(), Some("0.4.1"));

        let cleared = clear_skipped_version(&env, None)?;
        assert!(cleared.skipped_version.is_none());
        assert!(skip_update_version("not-a-semver", &env, None).is_err());
        Ok(())
    }

    #[test]
    fn checksums_asset_rejects_untrusted_host() {
        let mut responses = BTreeMap::new();
        responses.insert(
            "https://api.github.com/repos/PyModel/agy-fast-rs/releases/tags/v0.4.0".to_string(),
            Ok(HttpResponse {
                status: 200,
                body: r#"{"assets":[{"name":"SHA256SUMS.txt","browser_download_url":"https://evil.example/SHA256SUMS.txt"}]}"#.to_string(),
            }),
        );
        let client = MockHttpClient { responses };
        let res = fetch_release_checksums_asset(DEFAULT_REPO_URL, "v0.4.0", 1_000, &client);
        assert!(matches!(
            res,
            ChecksumsAssetResult::Error { fatal: true, .. }
        ));
    }

    #[test]
    fn now_iso_matches_millisecond_utc_rfc3339() {
        let iso = now_iso();
        assert_eq!(iso.len(), 24, "unexpected now_iso format: {iso}");
        assert!(iso.ends_with('Z'), "expected trailing Z: {iso}");
        assert_eq!(iso.as_bytes().get(4), Some(&b'-'));
        assert_eq!(iso.as_bytes().get(7), Some(&b'-'));
        assert_eq!(iso.as_bytes().get(10), Some(&b'T'));
        assert_eq!(iso.as_bytes().get(13), Some(&b':'));
        assert_eq!(iso.as_bytes().get(16), Some(&b':'));
        assert_eq!(iso.as_bytes().get(19), Some(&b'.'));
        assert!(parse_iso_ms(Some(&iso)).is_some());
    }

    #[test]
    fn resolve_node_ignores_native_agy_fast_binary_and_redacts_url() {
        assert!(is_agy_fast_native_binary(Path::new(
            "/usr/local/bin/agy-fast-mcp"
        )));
        assert!(is_agy_fast_native_binary(Path::new(
            "C:\\bin\\agy-fast.exe"
        )));
        assert!(!is_agy_fast_native_binary(Path::new("/usr/local/bin/node")));
        let env = EnvMap::new();
        assert_eq!(
            resolve_node_command_for_plugin(
                "auto",
                &env,
                Some("/Users/x/.gemini/bin/agy-fast-mcp")
            ),
            "node"
        );
        assert_eq!(
            redact_url_userinfo("https://user:ghp_secret@github.com/org/repo"),
            "https://<redacted>@github.com/org/repo"
        );
        assert_eq!(
            redact_url_userinfo("https://github.com/org/repo"),
            "https://github.com/org/repo"
        );
    }

    #[test]
    fn redirect_url_validation_hardening() {
        assert!(
            validate_redirect_url(
                "https://objects.githubusercontent.com/bucket/SHA256SUMS.txt",
                ALLOWED_GITHUB_ASSET_HOSTS,
            )
            .is_ok()
        );
        assert!(
            validate_redirect_url(
                "https://api.github.com:443/repos/PyModel/agy-fast-rs",
                ALLOWED_GITHUB_ASSET_HOSTS,
            )
            .is_ok()
        );
        for bad in [
            "",
            "http://github.com/PyModel/agy-fast-rs",
            "https://github.com:8443/PyModel/agy-fast-rs",
            "https://evil.example/SHA256SUMS.txt",
            "https://user:pass@github.com/PyModel/agy-fast-rs",
            "https://127.0.0.1/SHA256SUMS.txt",
            "https://[::1]/SHA256SUMS.txt",
            "https://localhost/SHA256SUMS.txt",
            "https://github.com/foo\r\nX-Injected: 1",
            "https://github.com/foo\n",
            "/relative/path",
            "//evil.example/foo",
        ] {
            assert!(
                validate_redirect_url(bad, ALLOWED_GITHUB_ASSET_HOSTS).is_err(),
                "expected rejection for: {bad:?}"
            );
        }
        assert_eq!(
            response_body_cap_for_url("https://api.github.com/repos/PyModel/agy-fast-rs/releases"),
            MAX_GITHUB_API_BYTES
        );
        assert_eq!(
            response_body_cap_for_url("https://objects.githubusercontent.com/abc"),
            MAX_CHECKSUMS_BYTES
        );
        assert_eq!(
            response_body_cap_for_url(
                "https://github.com/PyModel/agy-fast-rs/releases/download/v1.0.0/SHA256SUMS.txt"
            ),
            MAX_CHECKSUMS_BYTES
        );
    }

    #[test]
    fn checksum_parser_rejects_drive_letters_and_verify_checks_optional_files() -> Result<(), String>
    {
        let sha = "a".repeat(64);
        assert!(parse_sha256_sums(&format!("{sha}  C:/Windows/System32/cmd.exe\n")).is_err());
        assert!(parse_sha256_sums(&format!("{sha}  d:relative.txt\n")).is_err());

        let staging = tempfile::tempdir().map_err(|e| e.to_string())?;
        let mut sums = String::new();
        for &rel in UPDATER_RUNTIME_FILES {
            let p = staging.path().join(rel);
            if let Some(parent) = p.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let data = format!("content-{rel}");
            fs::write(&p, data.as_bytes()).map_err(|e| e.to_string())?;
            let digest = hex::encode(Sha256::digest(data.as_bytes()));
            let _ = std::fmt::Write::write_fmt(&mut sums, format_args!("{digest}  {rel}\n"));
        }
        let ok_res = verify_staged_checksums(staging.path(), &sums, None, None);
        assert!(ok_res.ok, "expected valid checksums: {:?}", ok_res.reason);

        // Adding an unchecksummed optional file must fail closed.
        let opt_path = staging.path().join("CHANGELOG.md");
        fs::write(&opt_path, b"unverified").map_err(|e| e.to_string())?;
        let bad_res = verify_staged_checksums(staging.path(), &sums, None, None);
        assert!(!bad_res.ok);

        #[cfg(unix)]
        {
            let _ = fs::remove_file(&opt_path);
            let license_path = staging.path().join("LICENSE");
            let outside = tempfile::NamedTempFile::new().map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&license_path);
            std::os::unix::fs::symlink(outside.path(), &license_path).map_err(|e| e.to_string())?;
            let sym_res = verify_staged_checksums(staging.path(), &sums, None, None);
            assert!(!sym_res.ok);
        }
        Ok(())
    }

    #[test]
    fn sync_rolls_back_on_missing_staged_file() -> Result<(), String> {
        let src = tempfile::tempdir().map_err(|e| e.to_string())?;
        let dst = tempfile::tempdir().map_err(|e| e.to_string())?;
        fs::write(dst.path().join("mcp_config.json"), b"{\"old\":true}")
            .map_err(|e| e.to_string())?;
        // Provide the first two runtime files (replacing one, creating one), then omit the third.
        fs::write(src.path().join("mcp_config.json"), b"{\"new\":true}")
            .map_err(|e| e.to_string())?;
        fs::write(src.path().join("hooks.json"), b"{}").map_err(|e| e.to_string())?;

        assert!(sync_runtime_files_atomically(src.path(), dst.path()).is_err());
        let after = fs::read(dst.path().join("mcp_config.json")).map_err(|e| e.to_string())?;
        assert_eq!(after, b"{\"old\":true}");
        assert!(!dst.path().join("hooks.json").exists());
        Ok(())
    }

    #[test]
    fn native_install_preserves_mcp_and_hooks_and_lock_is_exclusive() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let bin_dir = dir.path().join("bin");
        fs::create_dir_all(&bin_dir).map_err(|e| e.to_string())?;
        let bin_name = if cfg!(windows) {
            "agy-fast-mcp.exe"
        } else {
            "agy-fast-mcp"
        };
        let bin_path = bin_dir.join(bin_name);
        fs::write(&bin_path, b"bin").map_err(|e| e.to_string())?;
        let mcp_json = serde_json::json!({
            "mcpServers": {
                "fast": {
                    "command": bin_path.to_string_lossy(),
                    "args": []
                }
            }
        });
        fs::write(dir.path().join("mcp_config.json"), mcp_json.to_string())
            .map_err(|e| e.to_string())?;
        let hooks_json = serde_json::json!({
            "agy-fast-snapshot": {
                "SessionStart": [{ "command": "agy-fast-mcp session-start" }]
            }
        });
        fs::write(dir.path().join("hooks.json"), hooks_json.to_string())
            .map_err(|e| e.to_string())?;

        apply_tool_loading_to_mcp_config(
            dir.path(),
            ToolLoadingMode::Lazy,
            ToolProfile::Full,
            Some("node"),
        )?;
        let updated_mcp: Value = serde_json::from_str(
            &fs::read_to_string(dir.path().join("mcp_config.json")).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        assert_eq!(
            updated_mcp
                .pointer("/mcpServers/fast/command")
                .and_then(Value::as_str),
            Some(bin_path.to_string_lossy().as_ref())
        );
        assert!(!apply_node_command_to_hooks_config(dir.path(), "node")?);

        let lock_path = dir.path().join("update.lock");
        let guard = acquire_update_lock(&lock_path).ok_or("expected initial lock")?;
        assert!(acquire_update_lock(&lock_path).is_none());
        drop(guard);
        assert!(acquire_update_lock(&lock_path).is_some());
        Ok(())
    }
}
