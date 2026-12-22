//! Port of `src/utils/host-compat.ts`.

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::utils::output_filter::DEFAULT_INLINE_MAX_BYTES;
use crate::utils::saved_settings::saved_setting;

pub const MCP_CALL_BUDGET_SEC: u64 = 150;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSurface {
    Cli,
    Desktop,
    Ide,
    Acp,
    Unknown,
}

impl HostSurface {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Desktop => "desktop",
            Self::Ide => "ide",
            Self::Acp => "acp",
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

pub const HOST_COMPAT_RULES: &[HostCompatRule] = &[
    HostCompatRule {
        id: "agy-cli-1.5-call-mcp-tool-empty-edits",
        surface: HostSurface::Cli,
        min_version: Some("1.5.0"),
        max_version_exclusive: Some("1.5.8"),
        edits_format: Some(ResolvedEditsFormat::String),
        call_budget_sec: None,
        inline_max_bytes: None,
        reason: "Pre-eager Antigravity CLI 1.5.0-1.5.7 loads tools lazily via call_mcp_tool where long native edits arrays can drop to []; JSON array string avoids payload loss",
    },
    HostCompatRule {
        id: "agy-acp-1.5-call-mcp-tool-empty-edits",
        surface: HostSurface::Acp,
        min_version: Some("1.5.0"),
        max_version_exclusive: Some("1.5.8"),
        edits_format: Some(ResolvedEditsFormat::String),
        call_budget_sec: None,
        inline_max_bytes: None,
        reason: "Antigravity ACP 1.5.0-1.5.7 loads tools lazily via call_mcp_tool where long native edits arrays can drop to []; JSON array string avoids payload loss",
    },
    HostCompatRule {
        id: "agy-cli-1.6-mcp-tools-disabled",
        surface: HostSurface::Cli,
        min_version: Some("1.6.0"),
        max_version_exclusive: None,
        edits_format: None,
        call_budget_sec: None,
        inline_max_bytes: None,
        reason: "Antigravity CLI 1.6+ may withhold plugin MCP tools from the model; use `agy-fast-mcp --cli` fallback instead of retrying disabled MCP tool calls",
    },
];

struct ParsedSemver {
    major: u64,
    minor: u64,
    patch: u64,
    prerelease: Option<String>,
}

fn strip_opt_sep(s: &str) -> &str {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if matches!(c, '-' | '_') || c.is_whitespace() => chars.as_str(),
        _ => s,
    }
}

fn is_third_party_boundary(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .next()
            .is_some_and(|c| matches!(c, '-' | '_') || c.is_whitespace())
}

fn is_ls_boundary(s: &str) -> bool {
    s.is_empty()
        || s.chars()
            .next()
            .is_some_and(|c| matches!(c, '-' | '_' | '/' | '@') || c.is_whitespace())
}

fn is_claude_code_name(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.len() < 10 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower
        .strip_prefix("claude")
        .is_some_and(|rest| strip_opt_sep(rest) == "code")
}

fn is_third_party_client_name(raw: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "claude",
        "cursor",
        "windsurf",
        "vscode",
        "codex",
        "zed",
        "cline",
        "continue",
        "opencode",
        "aider",
        "goose",
        "jetbrains",
        "neovim",
        "nvim",
        "emacs",
    ];
    let lower = raw.to_ascii_lowercase();
    if PREFIXES
        .iter()
        .any(|p| lower.strip_prefix(p).is_some_and(is_third_party_boundary))
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("mcp")
        && strip_opt_sep(rest)
            .strip_prefix("inspector")
            .is_some_and(is_third_party_boundary)
    {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("roo")
        && strip_opt_sep(rest).starts_with("code")
    {
        return true;
    }
    if let Some(after_visual) = lower.strip_prefix("visual") {
        let trimmed1 =
            after_visual.trim_start_matches(|c: char| matches!(c, '-' | '_') || c.is_whitespace());
        if trimmed1.len() < after_visual.len()
            && let Some(after_studio) = trimmed1.strip_prefix("studio")
        {
            let trimmed2 = after_studio
                .trim_start_matches(|c: char| matches!(c, '-' | '_') || c.is_whitespace());
            if trimmed2.len() < after_studio.len() && trimmed2.starts_with("code") {
                return true;
            }
        }
    }
    false
}

fn scan_ascii_digits(bytes: &[u8], start: usize) -> Option<(u64, usize)> {
    let mut end = start;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end == start {
        return None;
    }
    let text = std::str::from_utf8(bytes.get(start..end)?).ok()?;
    let val = text.parse::<u64>().ok()?;
    Some((val, end))
}

fn parse_semver_parts(raw: &str) -> Option<ParsedSemver> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    for (idx, ch) in s.char_indices() {
        if idx > 0
            && bytes
                .get(idx - 1)
                .is_some_and(|&b| b.is_ascii_digit() || b == b'.')
        {
            continue;
        }
        let digit_start = if ch == 'v' {
            idx + 1
        } else if ch.is_ascii_digit() {
            idx
        } else {
            continue;
        };
        let Some((major, p1)) = scan_ascii_digits(bytes, digit_start) else {
            continue;
        };
        if bytes.get(p1) != Some(&b'.') {
            continue;
        }
        let Some((minor, p2)) = scan_ascii_digits(bytes, p1 + 1) else {
            continue;
        };
        if bytes.get(p2) != Some(&b'.') {
            continue;
        }
        let Some((patch, mut pos)) = scan_ascii_digits(bytes, p2 + 1) else {
            continue;
        };
        if bytes.get(pos) == Some(&b'.') && bytes.get(pos + 1).is_some_and(u8::is_ascii_digit) {
            pos += 1;
            while bytes.get(pos).is_some_and(u8::is_ascii_digit) {
                pos += 1;
            }
        }
        let prerelease = if bytes.get(pos) == Some(&b'-')
            && bytes
                .get(pos + 1)
                .is_some_and(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
        {
            let pre_start = pos + 1;
            pos = pre_start;
            while bytes
                .get(pos)
                .is_some_and(|&b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
            {
                pos += 1;
            }
            s.get(pre_start..pos).map(ToOwned::to_owned)
        } else {
            None
        };
        if bytes
            .get(pos)
            .is_some_and(|&b| b.is_ascii_digit() || b == b'.')
        {
            continue;
        }
        if major > 999_999 || minor > 999_999 || patch > 999_999 {
            return None;
        }
        return Some(ParsedSemver {
            major,
            minor,
            patch,
            prerelease,
        });
    }
    None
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

/// Extracts the normalized `SemVer` (preserving any `-prerelease` suffix) from a version string.
#[must_use]
pub(crate) fn extract_host_semver(raw: &str) -> Option<String> {
    parse_semver_parts(raw).map(|p| format_semver_parts(&p))
}

/// Extracts a CLI `SemVer` from `ANTIGRAVITY_LS_VERSION`, ignoring Desktop/IDE/ACP surface labels.
#[must_use]
pub(crate) fn parse_cli_ls_version(raw: &str) -> Option<String> {
    let (surface, version) = parse_ls_version(Some(raw))?;
    if surface.is_none() || surface == Some(HostSurface::Cli) {
        version
    } else {
        None
    }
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
    let (head, version_rest) = match trimmed
        .char_indices()
        .find(|&(_, c)| matches!(c, '@' | '-' | '/') || c.is_whitespace())
    {
        Some((idx, sep)) => {
            let head = trimmed.get(..idx)?;
            let tail = trimmed.get(idx + sep.len_utf8()..)?;
            if tail.is_empty() || tail.contains('\n') {
                return None;
            }
            (head, Some(tail))
        }
        None => (trimmed.as_str(), None),
    };
    let surface = match head {
        "cli" => HostSurface::Cli,
        "ide" => HostSurface::Ide,
        "acp" => HostSurface::Acp,
        "unknown" => HostSurface::Unknown,
        "desktop" | "app" | "antigravity" => HostSurface::Desktop,
        _ => return None,
    };
    if let Some(v) = version_rest {
        let parts = parse_semver_parts(v)?;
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
    client_name.is_some_and(is_claude_code_name)
}

fn parse_surface_from_client_name(raw: Option<&str>) -> Option<HostSurface> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() || s.starts_with("agy-fast") {
        return None;
    }
    if s == "agy"
        || s.strip_prefix("agy")
            .is_some_and(|r| strip_opt_sep(r) == "cli")
    {
        return Some(HostSurface::Cli);
    }
    if s.strip_prefix("agy")
        .is_some_and(|r| strip_opt_sep(r) == "acp")
    {
        return Some(HostSurface::Acp);
    }
    if s == "hub" {
        return Some(HostSurface::Desktop);
    }
    let rest = s.strip_prefix("google").map_or(s.as_str(), strip_opt_sep);
    if let Some(after_agy) = rest.strip_prefix("antigravity") {
        if after_agy.is_empty() {
            return Some(HostSurface::Desktop);
        }
        let tail = strip_opt_sep(after_agy);
        if tail == "cli" {
            return Some(HostSurface::Cli);
        }
        if tail == "acp" {
            return Some(HostSurface::Acp);
        }
        if tail == "ide" {
            return Some(HostSurface::Ide);
        }
        if matches!(tail, "2.0" | "app" | "desktop" | "hub") {
            return Some(HostSurface::Desktop);
        }
    }
    None
}

fn parse_ls_version(raw: Option<&str>) -> Option<(Option<HostSurface>, Option<String>)> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let version = parse_semver_parts(trimmed).map(|p| format_semver_parts(&p));
    let lower = trimmed.to_ascii_lowercase();
    let after_opt_agy = lower
        .strip_prefix("antigravity")
        .map_or(lower.as_str(), strip_opt_sep);
    if after_opt_agy
        .strip_prefix("cli")
        .is_some_and(is_ls_boundary)
    {
        return Some((Some(HostSurface::Cli), version));
    }
    if after_opt_agy
        .strip_prefix("acp")
        .is_some_and(is_ls_boundary)
    {
        return Some((Some(HostSurface::Acp), version));
    }
    if after_opt_agy
        .strip_prefix("ide")
        .is_some_and(is_ls_boundary)
    {
        return Some((Some(HostSurface::Ide), version));
    }
    if after_opt_agy
        .strip_prefix("desktop")
        .or_else(|| after_opt_agy.strip_prefix("app"))
        .is_some_and(is_ls_boundary)
        || lower
            .strip_prefix("antigravity")
            .is_some_and(is_ls_boundary)
    {
        return Some((Some(HostSurface::Desktop), version));
    }
    version.map(|v| (None, Some(v)))
}

fn is_antigravity_data_child(seg: &str) -> bool {
    matches!(
        seg,
        "brain"
            | "logs"
            | "log"
            | "conversations"
            | "cache"
            | "config"
            | "artifacts"
            | "implicit"
            | "annotations"
            | "global_workflows"
            | "mcp"
    )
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
    // Match the deepest `.gemini/<surface>` data root first so an unrelated ancestor named
    // `antigravity-acp` cannot shadow `.gemini/antigravity-cli`.
    for pair in segs.windows(2).rev() {
        if pair.first().map(String::as_str) == Some(".gemini") {
            match pair.get(1).map(String::as_str) {
                Some("antigravity-cli") => return Some(HostSurface::Cli),
                Some("antigravity-ide") => return Some(HostSurface::Ide),
                Some("antigravity") => return Some(HostSurface::Desktop),
                Some("antigravity-acp") => return Some(HostSurface::Acp),
                _ => {}
            }
        }
    }
    // Isolated ACP profiles (e.g. `<provider>/<id>/antigravity-acp/brain/...`) live outside
    // `.gemini`; match `antigravity-acp` only when followed by an Antigravity data-root child.
    for pair in segs.windows(2).rev() {
        if pair.first().map(String::as_str) == Some("antigravity-acp")
            && pair
                .get(1)
                .map(String::as_str)
                .is_some_and(is_antigravity_data_child)
        {
            return Some(HostSurface::Acp);
        }
    }
    if allow_trailing {
        match segs.last().map(String::as_str) {
            Some("antigravity-cli") => return Some(HostSurface::Cli),
            Some("antigravity-ide") => return Some(HostSurface::Ide),
            Some("antigravity") => return Some(HostSurface::Desktop),
            Some("antigravity-acp") => return Some(HostSurface::Acp),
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
        .is_some_and(is_third_party_client_name)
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

    let (surface, source) = if client_surface == Some(HostSurface::Cli)
        && (hook_surface == Some(HostSurface::Acp) || app_data_surface == Some(HostSurface::Acp))
    {
        // ACP hosts run the CLI language server binary (`clientInfo=google-antigravity-cli`
        // and `ANTIGRAVITY_LS_VERSION=cli-*`) inside an `antigravity-acp` app-data root.
        let src = if hook_surface == Some(HostSurface::Acp) {
            "hook:path"
        } else {
            "env:app-data-dir"
        };
        (HostSurface::Acp, src)
    } else if let Some(cs) = client_surface {
        (cs, "mcp:client-info")
    } else if let Some(hs) = hook_surface {
        (hs, "hook:path")
    } else if app_data_surface == Some(HostSurface::Acp) {
        (HostSurface::Acp, "env:app-data-dir")
    } else if let Some((Some(ls), _)) = &ls_info {
        (*ls, "env:ls-version")
    } else if let Some(ad) = app_data_surface {
        (ad, "env:app-data-dir")
    } else {
        (HostSurface::Unknown, "unknown")
    };

    let version = if (client_surface == Some(surface)
        || (surface == HostSurface::Acp && client_surface == Some(HostSurface::Cli)))
        && client_version.is_some()
    {
        client_version
    } else if surface != HostSurface::Unknown
        && let Some((ls_surf, Some(ls_ver))) = ls_info
        && (ls_surf.is_none()
            || ls_surf == Some(surface)
            || (surface == HostSurface::Acp && ls_surf == Some(HostSurface::Cli)))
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
    let mut notes = Vec::new();
    if compat.edits_format == ResolvedEditsFormat::String {
        notes.push(
            "pass apply_edits.edits as a JSON array string, because call_mcp_tool drops native arrays.",
        );
    }
    if compat
        .matched_rule_ids
        .iter()
        .any(|id| id == "agy-cli-1.6-mcp-tools-disabled")
    {
        notes.push("if MCP tools are not enabled, use `agy-fast-mcp --cli` and do not retry them.");
    }
    if notes.is_empty() {
        return None;
    }
    let host_label = format_host_label(&compat.identity);
    Some(format!(
        "[agy-fast compat] {host_label}: {}",
        notes.join(" ")
    ))
}

#[expect(
    clippy::implicit_hasher,
    reason = "callers pass Option::None without hasher turbofish"
)]
pub fn read_saved_edits_format_sync(
    env: Option<&HashMap<String, String>>,
) -> Option<EditsFormatMode> {
    saved_setting(env, "editsFormat", |v| parse_edits_format_mode(v.as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regex_free_host_matchers_preserve_behavior() {
        let empty_env = HashMap::new();
        assert_eq!(parse_host_semver("v1.5.7-rc.1"), Some((1, 5, 7)));
        assert_eq!(parse_host_semver("1.2.3.4"), Some((1, 2, 3)));
        assert_eq!(
            parse_host_override(Some("cli@1.5.3")),
            Some((HostSurface::Cli, Some("1.5.3".to_owned())))
        );
        assert!(should_always_load_tools(
            Some("Claude-Code"),
            Some(&empty_env)
        ));
        assert!(!should_always_load_tools(
            Some("antigravity-cli"),
            Some(&empty_env)
        ));
        let third = detect_host_identity(&HostSignals {
            client_name: Some("Visual Studio Code".to_owned()),
            env: Some(HashMap::new()),
            ..HostSignals::default()
        });
        assert_eq!(third.surface, HostSurface::Unknown);
        let cli = detect_host_identity(&HostSignals {
            client_name: Some("google-antigravity-cli".to_owned()),
            client_version: Some("1.5.4".to_owned()),
            env: Some(HashMap::new()),
            ..HostSignals::default()
        });
        assert_eq!(cli.surface, HostSurface::Cli);
        assert_eq!(cli.version.as_deref(), Some("1.5.4"));
    }
}
