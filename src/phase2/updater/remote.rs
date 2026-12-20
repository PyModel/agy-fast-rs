use std::cmp::Ordering;
use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::phase2::installer::has_control_chars;
use crate::utils::fs_utils::resolve_path;

use super::checksum::{compare_semver, parse_semver};
use super::http::{HttpClient, UreqHttpClient, percent_encode_component};
use super::types::{
    EnvMap, GITHUB_SLUG_RE, InstallKind, REPO_FILE_RE, REPO_LOCAL_RE, REPO_SCHEME_RE, REPO_SCP_RE,
    RemoteVersionInfo, RemoteVersionSource, UpdateChannel,
};

const GH_HEADERS: &[(&str, &str)] = &[
    ("Accept", "application/vnd.github+json"),
    ("User-Agent", "agy-fast-updater"),
];

#[must_use]
pub fn detect_install_kind(plugin_dir: &Path, _env: &EnvMap) -> InstallKind {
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
    let is_pdir = norm.ends_with("/plugins/agy-fast") || norm.contains("/plugins/agy-fast/");
    if resolved.join(".git").exists() {
        return if is_pdir {
            InstallKind::GitClone
        } else {
            InstallKind::DevSource
        };
    }
    if !is_pdir && resolved.join("src").exists() {
        InstallKind::DevSource
    } else {
        InstallKind::Copied
    }
}

pub fn extract_github_slug(repo_url: &str) -> Option<String> {
    let slug = GITHUB_SLUG_RE
        .as_ref()?
        .captures(repo_url.trim())?
        .get(1)?
        .as_str();
    (!slug.contains("..")).then(|| slug.into())
}

pub fn build_github_release_url(
    repo: &str,
    git_ref: Option<&str>,
    sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo)?;
    let r = git_ref.map(str::trim).filter(|s| !s.is_empty());
    if let Some(t) = r.filter(|x| parse_semver(x).is_some()) {
        return Some(format!(
            "https://github.com/{slug}/releases/tag/{}",
            percent_encode_component(t)
        ));
    }
    if let Some(s) = sha.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(format!(
            "https://github.com/{slug}/commit/{}",
            percent_encode_component(s)
        ));
    }
    if let Some(t) = r {
        return Some(format!(
            "https://github.com/{slug}/tree/{}",
            percent_encode_component(t)
        ));
    }
    Some(format!("https://github.com/{slug}/releases"))
}

pub fn build_github_compare_url(
    repo: &str,
    from_ver: &str,
    to_ref: Option<&str>,
    to_sha: Option<&str>,
) -> Option<String> {
    let slug = extract_github_slug(repo)?;
    let (a, b, c) = parse_semver(from_ver)?;
    let from = format!("v{a}.{b}.{c}");
    let r = to_ref.map(str::trim).filter(|s| !s.is_empty());
    let to = r
        .filter(|x| parse_semver(x).is_some())
        .or_else(|| to_sha.map(str::trim).filter(|s| !s.is_empty()))
        .or(r)?;
    (to != from).then(|| {
        format!(
            "https://github.com/{slug}/compare/{}...{}",
            percent_encode_component(&from),
            percent_encode_component(to)
        )
    })
}

fn sanitize_gh_url(raw: Option<&str>, fb: Option<String>) -> Option<String> {
    raw.map(str::trim)
        .filter(|t| {
            t.get(..19)
                .is_some_and(|p| p.eq_ignore_ascii_case("https://github.com/"))
        })
        .map(str::to_string)
        .or(fb)
}

pub fn is_valid_repo_url_format(trimmed: &str) -> bool {
    !trimmed.is_empty()
        && !trimmed.starts_with('-')
        && !has_control_chars(trimmed)
        && [&REPO_SCHEME_RE, &REPO_FILE_RE, &REPO_SCP_RE, &REPO_LOCAL_RE]
            .iter()
            .any(|re| re.as_ref().is_some_and(|r| r.is_match(trimmed)))
}

pub fn validate_repo_url(raw: &str) -> Result<String, String> {
    let t = raw.trim();
    is_valid_repo_url_format(t)
        .then(|| t.into())
        .ok_or_else(|| format!("Invalid update repository URL: {raw}"))
}

fn gh_get_json(
    http: &dyn HttpClient,
    url: &str,
    timeout_ms: u64,
    label: &str,
    slug: &str,
) -> Result<Option<Value>, String> {
    let res = http.get(url, GH_HEADERS, timeout_ms)?;
    if (200..300).contains(&res.status) {
        return serde_json::from_str(&res.body)
            .map(Some)
            .map_err(|e| e.to_string());
    }
    if label == "releases" && res.status == 404 {
        return Ok(None);
    }
    Err(format!(
        "GitHub {label} API returned HTTP {} for {slug}",
        res.status
    ))
}

fn resolve_tag_commits(
    http: &dyn HttpClient,
    slug: &str,
    tag: &str,
    timeout_ms: u64,
) -> (Option<String>, Option<String>) {
    let enc = super::percent_encode_component(tag);
    let url = format!("https://api.github.com/repos/{slug}/git/ref/tags/{enc}");
    let Ok(Some(rf)) = gh_get_json(http, &url, timeout_ms, "git ref", slug) else {
        return (None, None);
    };
    let Some(obj_sha) = rf.pointer("/object/sha").and_then(Value::as_str) else {
        return (None, None);
    };
    if rf.pointer("/object/type").and_then(Value::as_str) == Some("tag") {
        let tu = format!(
            "https://api.github.com/repos/{slug}/git/tags/{}",
            super::percent_encode_component(obj_sha)
        );
        if let Ok(Some(to)) = gh_get_json(http, &tu, timeout_ms, "git tag", slug)
            && let Some(csha) = to.pointer("/object/sha").and_then(Value::as_str)
        {
            return (Some(csha.to_string()), Some(obj_sha.to_string()));
        }
        return (None, Some(obj_sha.to_string()));
    }
    (Some(obj_sha.to_string()), None)
}

pub fn fetch_latest_remote_version(
    repo_url: &str,
    channel: UpdateChannel,
    timeout_ms: u64,
    _env: &EnvMap,
    client: Option<&dyn HttpClient>,
) -> Result<RemoteVersionInfo, String> {
    let repo = validate_repo_url(repo_url)?;
    let slug = extract_github_slug(&repo)
        .ok_or_else(|| format!("Native updater requires a GitHub repository URL: {repo}"))?;
    let default_client = UreqHttpClient;
    let http = client.unwrap_or(&default_client);

    if channel == UpdateChannel::Main {
        let json = gh_get_json(
            http,
            &format!("https://api.github.com/repos/{slug}/commits/main"),
            timeout_ms,
            "commits",
            &slug,
        )?
        .ok_or_else(|| format!("GitHub commits API returned empty response for {slug}"))?;
        let sha = json
            .get("sha")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("GitHub commits API missing sha for {slug}"))?
            .to_string();
        let fb = format!("https://github.com/{slug}/tree/main");
        return Ok(RemoteVersionInfo {
            git_ref: "main".into(),
            version: None,
            commit_sha: Some(sha),
            tag_object_sha: None,
            release_url: sanitize_gh_url(json.get("html_url").and_then(Value::as_str), Some(fb)),
            published_at: None,
            source: RemoteVersionSource::GithubApi,
        });
    }

    if let Some(json) = gh_get_json(
        http,
        &format!("https://api.github.com/repos/{slug}/releases/latest"),
        timeout_ms,
        "releases",
        &slug,
    )? && let Some(tag_raw) = json.get("tag_name").and_then(Value::as_str)
        && let Some((a, b, c)) = parse_semver(tag_raw)
    {
        let tag = tag_raw.trim().to_string();
        let (commit_sha, tag_object_sha) = resolve_tag_commits(http, &slug, &tag, timeout_ms);
        let fb = build_github_release_url(&repo, Some(&tag), commit_sha.as_deref());
        return Ok(RemoteVersionInfo {
            git_ref: tag,
            version: Some(format!("{a}.{b}.{c}")),
            commit_sha,
            tag_object_sha,
            release_url: sanitize_gh_url(json.get("html_url").and_then(Value::as_str), fb),
            published_at: json
                .get("published_at")
                .and_then(Value::as_str)
                .map(str::to_string),
            source: RemoteVersionSource::GithubApi,
        });
    }

    let tags = gh_get_json(
        http,
        &format!("https://api.github.com/repos/{slug}/tags?per_page=30"),
        timeout_ms,
        "tags",
        &slug,
    )?;
    let arr = tags
        .as_ref()
        .and_then(Value::as_array)
        .ok_or_else(|| format!("Invalid GitHub tags API response for {slug}"))?;
    let mut best: Option<(String, String, Option<String>)> = None;
    for item in arr {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let Some((a, b, c)) = parse_semver(name) else {
            continue;
        };
        let ver = format!("{a}.{b}.{c}");
        if best
            .as_ref()
            .is_none_or(|x| compare_semver(&ver, &x.1) == Ordering::Greater)
        {
            let sha = item
                .pointer("/commit/sha")
                .and_then(Value::as_str)
                .map(str::to_string);
            best = Some((name.trim().into(), ver, sha));
        }
    }
    best.map(|(tag, version, sha)| RemoteVersionInfo {
        release_url: build_github_release_url(&repo, Some(&tag), sha.as_deref()),
        git_ref: tag,
        version: Some(version),
        commit_sha: sha,
        tag_object_sha: None,
        published_at: None,
        source: RemoteVersionSource::GithubApi,
    })
    .ok_or_else(|| format!("No semver release tags found for {slug}"))
}
