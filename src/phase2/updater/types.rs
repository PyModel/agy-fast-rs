use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use regex::Regex;
use serde::{Deserialize, Serialize};

use serde_json::Value;

use crate::utils::rules_profile::RulesProfile;

use super::http::HttpClient;
use super::state::parse_update_channel;

pub const DEFAULT_REPO_URL: &str = "https://github.com/PyModel/agy-fast-rs.git";
pub const DEFAULT_GITHUB_SLUG: &str = "PyModel/agy-fast-rs";
pub const DEFAULT_CHECK_INTERVAL_HOURS: f64 = 4.0;
pub const LOCK_STALE_MS: u64 = 10 * 60 * 1000;

pub(super) const MAX_KNOWN_TAG_COMMITS: usize = 24;
pub(super) const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
pub(super) const MAX_GITHUB_API_BYTES: usize = 256 * 1024;
pub(super) const MAX_HTTP_ERROR_BYTES: usize = 8 * 1024;
pub(super) const MAX_HTTP_REDIRECTS: usize = 5;
pub(super) const MAX_STAGED_FILE_BYTES: u64 = 32 * 1024 * 1024;
pub(super) const MAX_CHILD_PIPE_BYTES: u64 = 512 * 1024;
pub(super) const PIPE_JOIN_TIMEOUT: Duration = Duration::from_secs(1);
pub(super) const NATIVE_RELEASES_URL: &str = "https://github.com/PyModel/agy-fast-rs/releases";
pub(super) const ALLOWED_GITHUB_ASSET_HOSTS: &[&str] = &[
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
    pub(super) fn apply_to(self, state: &mut UpdateState) {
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

pub(super) fn redact_url_userinfo(url: &str) -> String {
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

pub(super) static SEMVER_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^v?(\d+)\.(\d+)\.(\d+)$").ok());
pub(super) static FULL_COMMIT_SHA_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{40}$").ok());
pub(super) static SHA256_HEX_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^[0-9a-f]{64}$").ok());
pub(super) static SHA256_TAG_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^#\s*tag:\s*(\S+)$").ok());
pub(super) static SHA256_COMMIT_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^#\s*commit:\s*([0-9a-f]{40})$").ok());
pub(super) static SHA256_LINE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^([0-9a-f]{64})[ \t]+\*?(.+)$").ok());
pub(super) static GITHUB_SLUG_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:https?://|ssh://git@|git@)github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?$").ok()
});
pub(super) static REPO_SCHEME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:https?|ssh|git)://\S+$").ok());
pub(super) static REPO_FILE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^file://.+$").ok());
pub(super) static REPO_SCP_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[^@\s/:]+@[^:\s/]+:\S+$").ok());
pub(super) static REPO_LOCAL_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:/|\.\.?[\\/]|~[\\/]|[A-Za-z]:[\\/]|\\\\)").ok());

pub(super) const POSIX_HOOK_TAIL_MARKER: &str = r#"; [ -n "$N" ] && exec "$N" "#;
pub(super) const POSIX_HOOK_END_SUFFIX: &str = " || printf '{}'";
