use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::utils::rules_profile::RulesProfile;

use super::checksum::compare_semver;
use super::http::HttpClient;
use super::state::parse_update_channel;

pub const DEFAULT_REPO_URL: &str = "https://github.com/PyModel/agy-fast-rs.git";
pub const DEFAULT_GITHUB_SLUG: &str = "PyModel/agy-fast-rs";
pub const DEFAULT_CHECK_INTERVAL_HOURS: f64 = 4.0;
pub const EAGER_MCP_TOOLS: &[&str] = &[
    "batch_search",
    "apply_edits",
    "read_slices",
    "quick_outline",
    "run_checks",
];

pub(super) const MAX_KNOWN_TAG_COMMITS: usize = 24;
pub(super) const MAX_CHECKSUMS_BYTES: usize = 64 * 1024;
pub(super) const MAX_GITHUB_API_BYTES: usize = 256 * 1024;
pub(super) const MAX_HTTP_ERROR_BYTES: usize = 8 * 1024;
pub(super) const MAX_HTTP_REDIRECTS: usize = 5;
pub(super) const NATIVE_RELEASES_URL: &str = "https://github.com/PyModel/agy-fast-rs/releases";
pub(super) const ALLOWED_GITHUB_ASSET_HOSTS: &[&str] = &[
    "github.com",
    "api.github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

pub type EnvMap = BTreeMap<String, String>;

macro_rules! kebab_enum {
    ($name:ident { $($v:ident => $s:literal),+ $(,)? }) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        pub enum $name { $($v),+ }
        impl $name {
            #[must_use]
            pub const fn as_str(self) -> &'static str { match self { $(Self::$v => $s),+ } }
        }
    };
}

kebab_enum!(AutoUpdateMode { Auto => "auto", Notify => "notify", Off => "off" });
kebab_enum!(UpdateChannel { Release => "release", Main => "main" });
kebab_enum!(ToolLoadingMode { Eager => "eager", Lazy => "lazy" });
kebab_enum!(ToolProfile { Full => "full", Readonly => "readonly", Minimal => "minimal" });
kebab_enum!(InstallKind { Copied => "copied", GitClone => "git-clone", GitDirty => "git-dirty", Symlink => "symlink", DevSource => "dev-source" });
kebab_enum!(RemoteVersionSource { GitTags => "git-tags", GitMain => "git-main", GithubApi => "github-api" });
kebab_enum!(UpdateRunStatus { UpToDate => "up-to-date", Available => "available", Updated => "updated", SkippedDisabled => "skipped-disabled", SkippedLocked => "skipped-locked", ManualUpdateRequired => "manual-update-required", Error => "error" });

impl UpdateChannel {
    #[must_use]
    pub fn from_str_opt(raw: &str) -> Option<Self> {
        match parse_update_channel(raw)? {
            "release" => Some(Self::Release),
            "main" => Some(Self::Main),
            _ => None,
        }
    }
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct UpdaterConfig {
    pub auto_update: Option<Value>,
    pub check_interval_hours: Option<f64>,
    pub channel: Option<String>,
    pub repo_url: Option<String>,
    pub edits_format: Option<String>,
    pub tool_loading: Option<String>,
    pub tool_profile: Option<String>,
    pub rules_profile: Option<String>,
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
}

macro_rules! state_struct {
    ($($f:ident => $k:literal),+ $(,)?) => {
        #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "camelCase")]
        pub struct UpdateState {
            $(#[serde(default, skip_serializing_if = "Option::is_none")] pub $f: Option<String>,)+
            #[serde(default, skip_serializing_if = "Option::is_none")] pub available_install_kind: Option<InstallKind>,
            #[serde(default, skip_serializing_if = "Option::is_none")] pub known_tag_commits: Option<BTreeMap<String, String>>,
        }
        #[derive(Debug, Clone, Default)]
        pub struct UpdateStatePatch {
            $(pub $f: Option<Option<String>>,)+
            pub available_install_kind: Option<Option<InstallKind>>,
            pub known_tag_commits: Option<Option<BTreeMap<String, String>>>,
        }
        impl UpdateState {
            pub(super) fn from_json_map(m: &Map<String, Value>) -> Self {
                Self {
                    $($f: m.get($k).and_then(Value::as_str).map(str::to_string),)+
                    available_install_kind: m.get("availableInstallKind").and_then(|v| serde_json::from_value(v.clone()).ok()),
                    known_tag_commits: m.get("knownTagCommits").and_then(Value::as_object).map(|o| {
                        o.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.into()))).collect()
                    }),
                }
            }
        }
        impl UpdateStatePatch {
            pub(super) fn apply_to(self, st: &mut UpdateState) {
                $(if let Some(v) = self.$f { st.$f = v; })+
                if let Some(v) = self.available_install_kind { st.available_install_kind = v; }
                if let Some(v) = self.known_tag_commits { st.known_tag_commits = v; }
            }
        }
    };
}

state_struct! {
    last_check_at => "lastCheckAt", last_check_attempt_at => "lastCheckAttemptAt",
    latest_version => "latestVersion", latest_ref => "latestRef",
    available_version => "availableVersion", available_ref => "availableRef",
    available_commit => "availableCommit", available_release_url => "availableReleaseUrl",
    available_reason => "availableReason", skipped_version => "skippedVersion",
    last_applied_version => "lastAppliedVersion", last_applied_from => "lastAppliedFrom",
    last_applied_at => "lastAppliedAt", last_applied_commit => "lastAppliedCommit",
    notified_applied_version => "notifiedAppliedVersion",
    notified_available_version => "notifiedAvailableVersion",
    notified_available_commit => "notifiedAvailableCommit", last_error => "lastError",
    homebrew_checked_version => "homebrewCheckedVersion",
}

impl UpdateState {
    /// The user skipped a release that `installed` already contains, so the choice has no more use.
    /// When a clean git clone is still pending same-version conversion (`pending_conversion`),
    /// keep an equal-version skip until conversion completes, the user clears it, or a newer
    /// release supersedes it.
    pub(crate) fn skip_is_spent(&self, installed: &str, pending_conversion: bool) -> bool {
        self.skipped_version.as_deref().is_some_and(|skipped| {
            match compare_semver(skipped, installed) {
                Ordering::Less => true,
                Ordering::Equal => !pending_conversion,
                Ordering::Greater => false,
            }
        })
    }
}

impl UpdateStatePatch {
    pub(crate) fn for_check(
        ts: &str,
        latest_ver: Option<String>,
        remote: &RemoteVersionInfo,
        known_tags: Option<BTreeMap<String, String>>,
        avail: Option<(InstallKind, Option<&str>)>,
        clear_skip: bool,
    ) -> Self {
        let mut p = Self {
            last_check_at: Some(Some(ts.into())),
            latest_version: Some(latest_ver),
            latest_ref: Some(Some(remote.git_ref.clone())),
            known_tag_commits: Some(known_tags),
            skipped_version: clear_skip.then_some(None),
            last_error: Some(None),
            ..Self::default()
        };
        if let Some((kind, reason)) = avail {
            p.available_version = Some(remote.version.clone());
            p.available_ref = Some(Some(remote.git_ref.clone()));
            p.available_commit = Some(remote.commit_sha.clone());
            p.available_release_url = Some(remote.release_url.clone());
            p.available_install_kind = Some(Some(kind));
            p.available_reason = Some(reason.map(str::to_string));
        } else {
            p.available_version = Some(None);
            p.available_ref = Some(None);
            p.available_commit = Some(None);
            p.available_release_url = Some(None);
            p.available_install_kind = Some(None);
            p.available_reason = Some(None);
        }
        p
    }

    pub(crate) fn for_applied(
        ts: &str,
        from: &str,
        next: &str,
        remote: &RemoteVersionInfo,
        tags: Option<BTreeMap<String, String>>,
        clear_skip: bool,
    ) -> Self {
        let mut p = Self::for_check(ts, Some(next.into()), remote, tags, None, clear_skip);
        p.last_applied_version = Some(Some(next.into()));
        p.last_applied_from = Some(Some(from.into()));
        p.last_applied_at = Some(Some(ts.into()));
        p.last_applied_commit = Some(remote.commit_sha.clone());
        p.notified_applied_version = Some(None);
        p.notified_available_version = Some(None);
        p.notified_available_commit = Some(None);
        p
    }
}

/// Paths for an updater cache and its installation state.
///
/// ```
/// use agy_fast::phase2::updater::UpdaterPaths;
/// use std::path::PathBuf;
///
/// let cache_dir = PathBuf::from("cache");
/// let paths = UpdaterPaths {
///     state_file: cache_dir.join("update-state.json"),
///     config_file: cache_dir.join("config.json"),
///     lock_file: cache_dir.join("update.lock"),
///     cache_dir,
/// };
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterPaths {
    pub cache_dir: PathBuf,
    pub state_file: PathBuf,
    pub config_file: PathBuf,
    pub lock_file: PathBuf,
}

impl UpdaterPaths {
    pub(crate) fn default_installs_parent(&self) -> Option<&Path> {
        // A custom cache holds state directly, even if its own path ends in installs/<id>.
        // Only the default layout creates both files below the cache root.
        let state_dir = self.state_file.parent()?;
        let parent = state_dir.parent()?;
        (self.lock_file.parent() == Some(state_dir) && parent == self.cache_dir.join("installs"))
            .then_some(parent)
    }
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
    pub is_custom_target: bool,
    pub is_project: bool,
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
            .field("is_custom_target", &self.is_custom_target)
            .field("is_project", &self.is_project)
            .field("channel", &self.channel)
            .field(
                "repo_url",
                &self.repo_url.as_deref().map(redact_url_userinfo),
            )
            .field("timeout_ms", &self.timeout_ms)
            .finish_non_exhaustive()
    }
}

pub(crate) fn redact_url_userinfo(url: &str) -> String {
    let Some(i) = url.find("://") else {
        return url.to_owned();
    };
    let rest = url.get(i + 3..).unwrap_or("");
    let auth = rest
        .get(..rest.find('/').unwrap_or(rest.len()))
        .unwrap_or("");
    let Some(at) = auth.rfind('@') else {
        return url.to_owned();
    };
    format!(
        "{}<redacted>@{}",
        url.get(..i + 3).unwrap_or(""),
        rest.get(at + 1..).unwrap_or("")
    )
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

impl UpdateRunResult {
    pub(crate) fn from_remote(
        status: UpdateRunStatus,
        current_version: String,
        latest_version: Option<String>,
        remote: &RemoteVersionInfo,
        compare_url: Option<String>,
        install_kind: InstallKind,
        message: String,
    ) -> Self {
        Self {
            status,
            current_version,
            latest_version,
            latest_ref: Some(remote.git_ref.clone()),
            commit_sha: remote.commit_sha.clone(),
            release_url: remote.release_url.clone(),
            compare_url,
            checksum_verified: None,
            published_at: remote.published_at.clone(),
            install_kind,
            message,
            error: None,
        }
    }

    pub(crate) fn simple(
        status: UpdateRunStatus,
        current_version: String,
        install_kind: InstallKind,
        message: String,
        error: Option<String>,
    ) -> Self {
        Self {
            status,
            current_version,
            latest_version: None,
            latest_ref: None,
            commit_sha: None,
            release_url: None,
            compare_url: None,
            checksum_verified: None,
            published_at: None,
            install_kind,
            message,
            error,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkipUpdateResult {
    pub version: String,
    pub state: UpdateState,
}

macro_rules! lazy_re {
    ($($name:ident => $pat:literal),+ $(,)?) => {
        $(pub(super) static $name: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new($pat).ok());)+
    };
}

lazy_re! {
    SEMVER_RE => r"^v?(\d+)\.(\d+)\.(\d+)$",
    FULL_COMMIT_SHA_RE => r"(?i)^[0-9a-f]{40}$",
    GITHUB_SLUG_RE => r"(?i)^(?:https?://|ssh://git@|git@)github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?/?$",
    REPO_SCHEME_RE => r"(?i)^(?:https?|ssh|git)://\S+$",
    REPO_FILE_RE => r"(?i)^file://.+$",
    REPO_SCP_RE => r"^[^@\s/:]+@[^:\s/]+:\S+$",
    REPO_LOCAL_RE => r"^(?:/|\.\.?[\\/]|~[\\/]|[A-Za-z]:[\\/]|\\\\)",
}
