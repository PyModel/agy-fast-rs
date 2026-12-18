//! Port of `src/utils/host-compat.ts`.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::Value;

use crate::utils::fs_utils::{
    read_regular_file_nofollow_bounded, resolve_path, verify_real_dir_owned,
};
use crate::utils::output_filter::DEFAULT_INLINE_MAX_BYTES;

pub const MCP_CALL_BUDGET_SEC: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSurface {
    Cli,
    Desktop,
    Ide,
    Unknown,
}

impl HostSurface {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
            Self::Ide => "ide",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditsFormatMode {
    Auto,
    Array,
    String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResolvedEditsFormat {
    Array,
    String,
}

impl ResolvedEditsFormat {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Array => "array",
            Self::String => "string",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct HostSignals {
    pub client_name: Option<String>,
    pub client_version: Option<String>,
    pub transcript_path: Option<String>,
    pub artifact_directory_path: Option<String>,
    pub model_name: Option<String>,
    pub env: Option<HashMap<String, String>>,
    pub config_edits_format: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostIdentity {
    pub surface: HostSurface,
    pub version: Option<String>,
    pub source: &'static str,
    pub raw_client_name: Option<String>,
    pub raw_client_version: Option<String>,
    pub model_name: Option<String>,
}

#[derive(Debug, Clone)]
pub struct HostCompatRule {
    pub id: &'static str,
    pub surface: HostSurface,
    pub min_version: Option<&'static str>,
    pub max_version_exclusive: Option<&'static str>,
    pub edits_format: Option<ResolvedEditsFormat>,
    pub call_budget_sec: Option<u64>,
    pub inline_max_bytes: Option<usize>,
    pub reason: &'static str,
}

#[derive(Debug, Clone)]
pub struct ResolvedHostCompat {
    pub identity: HostIdentity,
    pub edits_format: ResolvedEditsFormat,
    pub edits_format_source: &'static str,
    pub call_budget_sec: u64,
    pub inline_max_bytes: usize,
    pub matched_rule_ids: Vec<String>,
    pub reason: String,
}

pub const HOST_COMPAT_RULES: &[HostCompatRule] = &[HostCompatRule {
    id: "agy-cli-1.5-call-mcp-tool-empty-edits",
    surface: HostSurface::Cli,
    min_version: Some("1.5.0"),
    max_version_exclusive: Some("1.5.8"),
    edits_format: Some(ResolvedEditsFormat::String),
    call_budget_sec: None,
    inline_max_bytes: None,
    reason: "Pre-eager Antigravity CLI 1.5.0-1.5.7 loads tools lazily via call_mcp_tool where long native edits arrays can drop to []; JSON array string avoids payload loss",
}];

static SEMVER_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?:^|[^0-9.])v?([0-9]+)\.([0-9]+)\.([0-9]+)(?:\.[0-9]+)?(?:-([0-9A-Za-z.-]+))?(?:$|[^0-9.])").ok()
});
static OVERRIDE_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(cli|desktop|app|antigravity|ide|unknown)(?:[@\-/\s](.+))?$").ok()
});
static THIRD_PARTY_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)^(?:claude(?:[-_\s]|$)|cursor(?:[-_\s]|$)|windsurf(?:[-_\s]|$)|vscode(?:[-_\s]|$)|visual[\s_-]+studio[\s_-]+code|codex(?:[-_\s]|$)|zed(?:[-_\s]|$)|cline(?:[-_\s]|$)|roo[-_\s]?code|continue(?:[-_\s]|$)|opencode(?:[-_\s]|$)|aider(?:[-_\s]|$)|goose(?:[-_\s]|$)|jetbrains(?:[-_\s]|$)|neovim(?:[-_\s]|$)|nvim(?:[-_\s]|$)|emacs(?:[-_\s]|$)|mcp[-_\s]?inspector(?:[-_\s]|$))").ok()
});
static CLAUDE_CODE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^claude[-_\s]?code$").ok());
static CLI_NAME_1: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:google[-_\s]?)?antigravity[-_\s]?cli$").ok());
static CLI_NAME_2: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^agy(?:[-_\s]?cli)?$").ok());
static IDE_NAME_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^(?:google[-_\s]?)?antigravity[-_\s]?ide$").ok());
static DESKTOP_NAME_RE: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^(?:google[-_\s]?)?antigravity(?:[-_\s]?(?:2\.0|app|desktop|hub))?$").ok()
});
static LS_CLI_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:antigravity[-_\s]?)?cli(?:[-_/@\s]|$)").ok());
static LS_IDE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:antigravity[-_\s]?)?ide(?:[-_/@\s]|$)").ok());
static LS_DESK_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:antigravity[-_\s]?)?(?:desktop|app)(?:[-_/@\s]|$)").ok());
static LS_AGY_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)^antigravity(?:[-_/@\s]|$)").ok());

struct ParsedSemver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn parse_semver_parts(raw: &str) -> Option<ParsedSemver> {
    let caps = SEMVER_RE.as_ref()?.captures(raw.trim())?;
    let major: u64 = caps.get(1)?.as_str().parse().ok()?;
    let minor: u64 = caps.get(2)?.as_str().parse().ok()?;
    let patch: u64 = caps.get(3)?.as_str().parse().ok()?;
    if major > 999_999 || minor > 999_999 || patch > 999_999 {
        return None;
    }
    let prerelease = caps.get(4).map(|m| m.as_str().to_string());
    Some(ParsedSemver {
        major,
        minor,
        patch,
        prerelease,
    })
}

fn format_semver_parts(p: &ParsedSemver) -> String {
    match &p.prerelease {
        Some(pre) => format!("{}.{}.{}-{pre}", p.major, p.minor, p.patch),
        None => format!("{}.{}.{}", p.major, p.minor, p.patch),
    }
}

#[must_use]
pub fn parse_host_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let p = parse_semver_parts(raw)?;
    Some((p.major, p.minor, p.patch))
}

fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut ai = a.split('.');
    let mut bi = b.split('.');
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                if x == y {
                    continue;
                }
                let x_num = !x.is_empty() && x.bytes().all(|c| c.is_ascii_digit());
                let y_num = !y.is_empty() && y.bytes().all(|c| c.is_ascii_digit());
                match (x_num, y_num) {
                    (true, true) => {
                        let xn = x.parse::<u128>().unwrap_or(0);
                        let yn = y.parse::<u128>().unwrap_or(0);
                        let ord = xn.cmp(&yn);
                        if ord != Ordering::Equal {
                            return ord;
                        }
                    }
                    (true, false) => return Ordering::Less,
                    (false, true) => return Ordering::Greater,
                    (false, false) => return x.cmp(y),
                }
            }
        }
    }
}

#[must_use]
pub fn compare_host_semver(a: &str, b: &str) -> Ordering {
    let (Some(pa), Some(pb)) = (parse_semver_parts(a), parse_semver_parts(b)) else {
        return a.cmp(b);
    };
    pa.major
        .cmp(&pb.major)
        .then_with(|| pa.minor.cmp(&pb.minor))
        .then_with(|| pa.patch.cmp(&pb.patch))
        .then_with(|| match (&pa.prerelease, &pb.prerelease) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(x), Some(y)) => compare_prerelease(x, y),
        })
}

#[must_use]
pub fn parse_edits_format_mode(raw: Option<&str>) -> Option<EditsFormatMode> {
    match raw?.trim().to_ascii_lowercase().as_str() {
        "auto" => Some(EditsFormatMode::Auto),
        "array" => Some(EditsFormatMode::Array),
        "string" => Some(EditsFormatMode::String),
        _ => None,
    }
}

pub fn parse_host_override(raw: Option<&str>) -> Option<(HostSurface, Option<String>)> {
    let trimmed = raw?.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let caps = OVERRIDE_RE.as_ref()?.captures(&trimmed)?;
    let surface = match caps.get(1)?.as_str() {
        "cli" => HostSurface::Cli,
        "ide" => HostSurface::Ide,
        "unknown" => HostSurface::Unknown,
        _ => HostSurface::Desktop,
    };
    if let Some(v) = caps.get(2) {
        let parts = parse_semver_parts(v.as_str())?;
        return Some((surface, Some(format_semver_parts(&parts))));
    }
    Some((surface, None))
}

fn env_get(env: Option<&HashMap<String, String>>, key: &str) -> Option<String> {
    match env {
        Some(map) => map.get(key).cloned(),
        None => std::env::var(key).ok(),
    }
}

#[must_use]
#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn should_always_load_tools(
    client_name: Option<&str>,
    env: Option<&HashMap<String, String>>,
) -> bool {
    if let Some(raw) = env_get(env, "AGY_FAST_ALWAYS_LOAD") {
        match raw.trim().to_ascii_lowercase().as_str() {
            "0" | "false" | "off" | "no" => return false,
            "1" | "true" | "on" | "yes" => return true,
            _ => {}
        }
    }
    client_name.is_some_and(|n| {
        CLAUDE_CODE_RE
            .as_ref()
            .is_some_and(|r| r.is_match(n.trim()))
    })
}

fn parse_surface_from_client_name(raw: Option<&str>) -> Option<HostSurface> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() || s.starts_with("agy-fast") {
        return None;
    }
    if CLI_NAME_1.as_ref().is_some_and(|r| r.is_match(&s))
        || CLI_NAME_2.as_ref().is_some_and(|r| r.is_match(&s))
    {
        return Some(HostSurface::Cli);
    }
    if IDE_NAME_RE.as_ref().is_some_and(|r| r.is_match(&s)) {
        return Some(HostSurface::Ide);
    }
    if s == "hub" || DESKTOP_NAME_RE.as_ref().is_some_and(|r| r.is_match(&s)) {
        return Some(HostSurface::Desktop);
    }
    None
}

fn parse_ls_version(raw: Option<&str>) -> Option<(Option<HostSurface>, Option<String>)> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let version = parse_semver_parts(trimmed).map(|p| format_semver_parts(&p));
    if LS_CLI_RE.as_ref().is_some_and(|r| r.is_match(trimmed)) {
        return Some((Some(HostSurface::Cli), version));
    }
    if LS_IDE_RE.as_ref().is_some_and(|r| r.is_match(trimmed)) {
        return Some((Some(HostSurface::Ide), version));
    }
    if LS_DESK_RE.as_ref().is_some_and(|r| r.is_match(trimmed))
        || LS_AGY_RE.as_ref().is_some_and(|r| r.is_match(trimmed))
    {
        return Some((Some(HostSurface::Desktop), version));
    }
    version.map(|v| (None, Some(v)))
}

fn parse_surface_from_path(raw: Option<&str>, allow_trailing: bool) -> Option<HostSurface> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    let norm = s.replace('\\', "/");
    let segs: Vec<String> = norm
        .split('/')
        .filter(|seg| !seg.is_empty())
        .map(str::to_ascii_lowercase)
        .collect();
    for pair in segs.windows(2) {
        if pair.first().map(String::as_str) == Some(".gemini") {
            match pair.get(1).map(String::as_str) {
                Some("antigravity-cli") => return Some(HostSurface::Cli),
                Some("antigravity-ide") => return Some(HostSurface::Ide),
                Some("antigravity") => return Some(HostSurface::Desktop),
                _ => {}
            }
        }
    }
    if allow_trailing {
        match segs.last().map(String::as_str) {
            Some("antigravity-cli") => return Some(HostSurface::Cli),
            Some("antigravity-ide") => return Some(HostSurface::Ide),
            Some("antigravity") => return Some(HostSurface::Desktop),
            _ => {}
        }
    }
    None
}

pub fn detect_host_identity(signals: &HostSignals) -> HostIdentity {
    let env = signals.env.as_ref();
    let raw_client_name = signals
        .client_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let raw_client_version = signals
        .client_version
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let model_name = signals
        .model_name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    if let Some((surface, version)) = parse_host_override(env_get(env, "AGY_FAST_HOST").as_deref())
    {
        return HostIdentity {
            surface,
            version,
            source: "override",
            raw_client_name,
            raw_client_version,
            model_name,
        };
    }

    if raw_client_name
        .as_deref()
        .is_some_and(|n| THIRD_PARTY_RE.as_ref().is_some_and(|r| r.is_match(n)))
    {
        return HostIdentity {
            surface: HostSurface::Unknown,
            version: None,
            source: "mcp:client-info",
            raw_client_name,
            raw_client_version,
            model_name,
        };
    }

    let client_surface = parse_surface_from_client_name(raw_client_name.as_deref());
    let client_version = if client_surface.is_some() {
        raw_client_version
            .as_deref()
            .and_then(parse_semver_parts)
            .map(|p| format_semver_parts(&p))
    } else {
        None
    };

    let hook_surface = parse_surface_from_path(signals.transcript_path.as_deref(), false)
        .or_else(|| parse_surface_from_path(signals.artifact_directory_path.as_deref(), false));
    let ls_raw = env_get(env, "ANTIGRAVITY_LS_VERSION");
    let ls_info = parse_ls_version(ls_raw.as_deref());
    let app_data_raw = env_get(env, "ANTIGRAVITY_APP_DATA_DIR");
    let app_data_surface = parse_surface_from_path(app_data_raw.as_deref(), true);

    let (surface, source) = if let Some(cs) = client_surface {
        (cs, "mcp:client-info")
    } else if let Some(hs) = hook_surface {
        (hs, "hook:path")
    } else if let Some((Some(ls), _)) = &ls_info {
        (*ls, "env:ls-version")
    } else if let Some(ad) = app_data_surface {
        (ad, "env:app-data-dir")
    } else {
        (HostSurface::Unknown, "unknown")
    };

    let version = if client_surface == Some(surface) && client_version.is_some() {
        client_version
    } else if surface != HostSurface::Unknown
        && let Some((ls_surf, Some(ls_ver))) = ls_info
        && (ls_surf.is_none() || ls_surf == Some(surface))
    {
        Some(ls_ver)
    } else {
        None
    };

    HostIdentity {
        surface,
        version,
        source,
        raw_client_name,
        raw_client_version,
        model_name,
    }
}

fn rule_matches(rule: &HostCompatRule, identity: &HostIdentity) -> bool {
    if rule.surface != identity.surface {
        return false;
    }
    if rule.min_version.is_some() || rule.max_version_exclusive.is_some() {
        let Some(ver) = identity.version.as_deref() else {
            return false;
        };
        if let Some(min_v) = rule.min_version
            && compare_host_semver(ver, min_v) == Ordering::Less
        {
            return false;
        }
        if let Some(max_v) = rule.max_version_exclusive
            && compare_host_semver(ver, max_v) != Ordering::Less
        {
            return false;
        }
    }
    true
}

#[must_use]
pub fn resolve_host_compat(signals: &HostSignals) -> ResolvedHostCompat {
    let identity = detect_host_identity(signals);
    let mut rule_edits_format: Option<ResolvedEditsFormat> = None;
    let mut call_budget_sec = MCP_CALL_BUDGET_SEC;
    let mut inline_max_bytes = DEFAULT_INLINE_MAX_BYTES;
    let mut matched_rule_ids = Vec::new();
    let mut first_reason: Option<&str> = None;

    for rule in HOST_COMPAT_RULES {
        if !rule_matches(rule, &identity) {
            continue;
        }
        matched_rule_ids.push(rule.id.to_string());
        if let Some(ef) = rule.edits_format {
            rule_edits_format = Some(ef);
        }
        if let Some(cb) = rule.call_budget_sec {
            call_budget_sec = cb;
        }
        if let Some(ib) = rule.inline_max_bytes {
            inline_max_bytes = ib;
        }
        if first_reason.is_none() && !rule.reason.is_empty() {
            first_reason = Some(rule.reason);
        }
    }

    let env_raw = env_get(signals.env.as_ref(), "AGY_FAST_EDITS_FORMAT");
    let env_mode = parse_edits_format_mode(env_raw.as_deref());
    let cfg_mode = parse_edits_format_mode(signals.config_edits_format.as_deref());

    let mut edits_format = ResolvedEditsFormat::Array;
    let mut edits_format_source = "token-saving-default";
    let mut reason = first_reason
        .unwrap_or("Defaulting to native array edits for lower output token usage (~2.6-3.3x cheaper than double-escaped JSON strings)")
        .to_string();

    match env_mode {
        Some(EditsFormatMode::Array) => {
            edits_format = ResolvedEditsFormat::Array;
            edits_format_source = "env-override";
            reason = "Forced by AGY_FAST_EDITS_FORMAT=array".to_string();
        }
        Some(EditsFormatMode::String) => {
            edits_format = ResolvedEditsFormat::String;
            edits_format_source = "env-override";
            reason = "Forced by AGY_FAST_EDITS_FORMAT=string".to_string();
        }
        _ => {
            if env_mode != Some(EditsFormatMode::Auto)
                && matches!(
                    cfg_mode,
                    Some(EditsFormatMode::Array | EditsFormatMode::String)
                )
            {
                let resolved = if cfg_mode == Some(EditsFormatMode::String) {
                    ResolvedEditsFormat::String
                } else {
                    ResolvedEditsFormat::Array
                };
                edits_format = resolved;
                edits_format_source = "config-override";
                reason = format!(
                    "Configured in agy-fast config.json (editsFormat={})",
                    resolved.as_str()
                );
            } else if let Some(ref_ef) = rule_edits_format {
                edits_format = ref_ef;
                edits_format_source = "compat-rule";
            }
        }
    }

    ResolvedHostCompat {
        identity,
        edits_format,
        edits_format_source,
        call_budget_sec,
        inline_max_bytes,
        matched_rule_ids,
        reason,
    }
}

#[must_use]
pub fn format_host_label(identity: &HostIdentity) -> String {
    match &identity.version {
        Some(v) => format!("{}@{v}", identity.surface.as_str()),
        None => identity.surface.as_str().to_string(),
    }
}

#[must_use]
pub fn format_session_start_compat_notice(compat: &ResolvedHostCompat) -> Option<String> {
    if compat.edits_format != ResolvedEditsFormat::String {
        return None;
    }
    let host_label = format_host_label(&compat.identity);
    Some(format!(
        "[agy-fast compat] host={host_label} | apply_edits.edits (lazy call_mcp_tool mode): pass as JSON array string (not native array) to avoid call_mcp_tool [] drops."
    ))
}

const CACHE_CONFIG_MAX_BYTES: u64 = 65_536;

fn resolve_cache_config_dirs(
    env: Option<&HashMap<String, String>>,
) -> Option<(PathBuf, Vec<PathBuf>)> {
    if let Some(custom) = env_get(env, "AGY_FAST_CACHE_DIR") {
        if custom.chars().any(char::is_control) {
            return None;
        }
        let trimmed = custom.trim();
        if !trimmed.is_empty() {
            let cache_dir = resolve_path(trimmed, None);
            return Some((cache_dir.clone(), vec![cache_dir]));
        }
    }
    let gemini_home_override = match env_get(env, "GEMINI_HOME") {
        Some(gh) => {
            if gh.chars().any(char::is_control) {
                return None;
            }
            let trimmed = gh.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(resolve_path(trimmed, None))
            }
        }
        None => None,
    };
    let gemini_home = if let Some(dir) = gemini_home_override {
        dir
    } else {
        let home = if cfg!(windows) {
            env_get(env, "USERPROFILE").or_else(|| env_get(env, "HOME"))
        } else {
            env_get(env, "HOME").or_else(|| env_get(env, "USERPROFILE"))
        }?;
        if home.chars().any(char::is_control) {
            return None;
        }
        let trimmed = home.trim();
        if trimmed.is_empty() {
            return None;
        }
        resolve_path(trimmed, None).join(".gemini")
    };
    let cache_parent = gemini_home.join("cache");
    let cache_dir = cache_parent.join("agy-fast");
    Some((
        cache_dir.clone(),
        vec![gemini_home, cache_parent, cache_dir],
    ))
}

#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn read_saved_edits_format_sync(
    env: Option<&HashMap<String, String>>,
) -> Option<EditsFormatMode> {
    let (cache_dir, strict_dirs) = resolve_cache_config_dirs(env)?;
    for dir in &strict_dirs {
        if !verify_real_dir_owned(dir) {
            return None;
        }
    }
    let real_cache = std::fs::canonicalize(&cache_dir).ok()?;
    if !verify_real_dir_owned(&real_cache) {
        return None;
    }
    let config_path = real_cache.join("config.json");
    let raw =
        read_regular_file_nofollow_bounded(&config_path, CACHE_CONFIG_MAX_BYTES, true).ok()?;
    let parsed: Value = serde_json::from_slice(&raw).ok()?;
    parse_edits_format_mode(parsed.get("editsFormat").and_then(Value::as_str))
}
