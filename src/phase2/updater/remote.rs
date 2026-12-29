use std::cmp::Ordering;
use std::collections::HashSet;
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

mod git_clone;
mod git_config_guard;
pub use git_clone::is_clean_plugin_git_clone;
pub(crate) use git_clone::is_clean_plugin_git_clone_with_env;

const GH_HEADERS: &[(&str, &str)] = &[
    ("Accept", "application/vnd.github+json"),
    ("User-Agent", "agy-fast-updater"),
];
const MAX_GITHUB_TAG_PAGES: usize = 10;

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
    let is_pdir = norm.ends_with("/plugins/agy-fast") || norm.contains("/plugins/agy-fast/");
    if fs::symlink_metadata(resolved.join(".git")).is_ok() {
        return if is_pdir {
            if is_clean_plugin_git_clone_with_env(&resolved, env) {
                InstallKind::GitClone
            } else {
                InstallKind::GitDirty
            }
        } else {
            InstallKind::DevSource
        };
    }
    if is_pdir {
        if resolved.join("Cargo.toml").exists() && resolved.join("src").exists() {
            InstallKind::DevSource
        } else {
            InstallKind::Copied
        }
    } else if resolved.join("src").exists() {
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

fn api_error(label: &str, slug: &str, status: u16, body: &str) -> String {
    let mut message = format!("GitHub {label} API returned HTTP {status} for {slug}");
    let body = body.to_ascii_lowercase();
    if matches!(status, 403 | 429) && body.contains("secondary rate limit") {
        message.push_str(": GitHub slows down your network address. Try again in some minutes");
    } else if matches!(status, 403 | 429) && body.contains("rate limit") {
        message.push_str(
            ": GitHub allows 60 anonymous requests per hour from one network address, and yours has used them. Try again in an hour. The one-line installer from the README does not use this API, but it checks only the published checksum, not whether the release tag moved",
        );
    }
    message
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
    if matches!(label, "releases" | "git ref" | "git tag") && res.status == 404 {
        return Ok(None);
    }
    Err(api_error(label, slug, res.status, &res.body))
}

fn gh_get_json_with_link(
    http: &dyn HttpClient,
    url: &str,
    timeout_ms: u64,
    label: &str,
    slug: &str,
) -> Result<(Option<Value>, Option<String>), String> {
    let res = http.get_with_link(url, GH_HEADERS, timeout_ms)?;
    if (200..300).contains(&res.status) {
        let val = serde_json::from_str(&res.body).map_err(|e| e.to_string())?;
        return Ok((Some(val), res.link));
    }
    if label == "releases" && res.status == 404 {
        return Ok((None, None));
    }
    Err(api_error(label, slug, res.status, &res.body))
}

fn split_link_entries(header: &str) -> Vec<&str> {
    let (mut entries, mut start, mut in_quotes, mut escaped, mut in_angle) =
        (Vec::new(), 0usize, false, false, false);
    for (idx, ch) in header.char_indices() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_quotes = false;
            }
        } else {
            match ch {
                '"' => in_quotes = true,
                '<' => in_angle = true,
                '>' => in_angle = false,
                ',' if !in_angle => {
                    entries.push(header[start..idx].trim());
                    start = idx + 1;
                }
                _ => {}
            }
        }
    }
    let tail = header[start..].trim();
    if !tail.is_empty() {
        entries.push(tail);
    }
    entries
}

fn extract_next_link(header: &str) -> Option<String> {
    for entry in split_link_entries(header) {
        let rest = entry.strip_prefix('<')?;
        let gt = rest.find('>')?;
        let url = rest[..gt].trim();
        let params = &rest[gt + 1..];
        let is_next = params.split(';').skip(1).any(|param| {
            let Some((k, v)) = param.split_once('=') else {
                return false;
            };
            if !k.trim().eq_ignore_ascii_case("rel") {
                return false;
            }
            let vt = v.trim();
            let unquoted = vt
                .strip_prefix('"')
                .and_then(|s| s.strip_suffix('"'))
                .unwrap_or(vt);
            unquoted
                .split_ascii_whitespace()
                .any(|tok| tok.eq_ignore_ascii_case("next"))
        });
        if is_next && !url.is_empty() {
            return Some(url.to_string());
        }
    }
    None
}

fn validate_tags_next_url(raw: &str, slug: &str) -> Result<String, String> {
    let validated = super::http::validate_redirect_url(raw, &["api.github.com"])?;
    let after_scheme = validated
        .get(8..)
        .ok_or_else(|| format!("Invalid GitHub tags pagination URL for {slug}: {validated}"))?;
    let path_start = after_scheme.find('/').ok_or_else(|| {
        format!("Invalid GitHub tags pagination URL path for {slug}: {validated}")
    })?;
    let rest = &after_scheme[path_start..];
    let path = &rest[..rest.find(['?', '#']).unwrap_or(rest.len())];
    let expected_repo_path = format!("/repos/{slug}/tags");
    let is_repo_tags = path.eq_ignore_ascii_case(&expected_repo_path);
    let is_repo_id_tags = path
        .strip_prefix("/repositories/")
        .and_then(|r| r.strip_suffix("/tags"))
        .is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
    if is_repo_tags || is_repo_id_tags {
        Ok(validated)
    } else {
        Err(format!(
            "Refusing unexpected GitHub tags pagination URL for {slug}: {validated}"
        ))
    }
}

/// Returns the commit of `tag` and, for an annotated tag, the id of the tag object.
///
/// A failed request is an error of its own. Without it, the check for moved tags would only see
/// a missing commit and report a security problem.
fn resolve_tag_commits(
    http: &dyn HttpClient,
    slug: &str,
    tag: &str,
    timeout_ms: u64,
) -> Result<(Option<String>, Option<String>), String> {
    let enc = super::percent_encode_component(tag);
    let url = format!("https://api.github.com/repos/{slug}/git/ref/tags/{enc}");
    let Some(rf) = gh_get_json(http, &url, timeout_ms, "git ref", slug)? else {
        return Ok((None, None));
    };
    let Some(obj_sha) = rf.pointer("/object/sha").and_then(Value::as_str) else {
        return Ok((None, None));
    };
    if rf.pointer("/object/type").and_then(Value::as_str) == Some("tag") {
        let tu = format!(
            "https://api.github.com/repos/{slug}/git/tags/{}",
            super::percent_encode_component(obj_sha)
        );
        let commit = gh_get_json(http, &tu, timeout_ms, "git tag", slug)?
            .and_then(|to| Some(to.pointer("/object/sha")?.as_str()?.to_string()));
        return Ok((commit, Some(obj_sha.to_string())));
    }
    Ok((Some(obj_sha.to_string()), None))
}

#[optimize(size)]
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
        let (commit_sha, tag_object_sha) = resolve_tag_commits(http, &slug, &tag, timeout_ms)?;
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

    let mut next_url = Some(format!(
        "https://api.github.com/repos/{slug}/tags?per_page=100"
    ));
    let mut visited = HashSet::new();
    let mut best: Option<(String, String, Option<String>)> = None;
    let mut pages_fetched = 0usize;
    let mut truncated = false;
    while let Some(url) = next_url.take() {
        if !visited.insert(url.clone()) {
            break;
        }
        let (tags, link_hdr) = gh_get_json_with_link(http, &url, timeout_ms, "tags", &slug)?;
        pages_fetched += 1;
        let arr = tags
            .as_ref()
            .and_then(Value::as_array)
            .ok_or_else(|| format!("Invalid GitHub tags API response for {slug}"))?;
        if arr.is_empty() {
            break;
        }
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
        if let Some(raw_next) = link_hdr.as_deref().and_then(extract_next_link) {
            let validated = validate_tags_next_url(&raw_next, &slug)?;
            if pages_fetched >= MAX_GITHUB_TAG_PAGES {
                truncated = true;
                break;
            }
            next_url = Some(validated);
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
    .ok_or_else(|| {
        if truncated {
            format!(
                "No semver release tags found for {slug} within the first {MAX_GITHUB_TAG_PAGES} tag pages"
            )
        } else {
            format!("No semver release tags found for {slug}")
        }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use serde_json::json;

    use super::super::http::{HttpPageResponse, HttpResponse};
    use super::*;

    struct PagedMockHttp {
        pages: BTreeMap<String, HttpPageResponse>,
    }

    impl HttpClient for PagedMockHttp {
        fn get(&self, url: &str, _h: &[(&str, &str)], _t: u64) -> Result<HttpResponse, String> {
            let p = self
                .pages
                .get(url)
                .ok_or_else(|| format!("unexpected URL: {url}"))?;
            Ok(HttpResponse {
                status: p.status,
                body: p.body.clone(),
            })
        }

        fn get_with_link(
            &self,
            url: &str,
            _h: &[(&str, &str)],
            _t: u64,
        ) -> Result<HttpPageResponse, String> {
            self.pages
                .get(url)
                .cloned()
                .ok_or_else(|| format!("unexpected URL: {url}"))
        }
    }

    #[test]
    fn a_used_up_rate_limit_names_the_cause_and_the_way_out() -> Result<(), String> {
        let url = "https://api.github.com/repos/example/repo/releases/latest";
        let error = |status, body: &str| {
            let page = HttpPageResponse {
                status,
                body: body.into(),
                link: None,
            };
            let http = PagedMockHttp {
                pages: BTreeMap::from([(url.into(), page)]),
            };
            gh_get_json(&http, url, 1_000, "releases", "example/repo")
                .err()
                .ok_or_else(|| format!("HTTP {status} must be an error"))
        };
        let limited = r#"{"message":"API rate limit exceeded for 192.0.2.1."}"#;
        for status in [403, 429] {
            let message = error(status, limited)?;
            assert!(message.contains("60 anonymous requests"), "{message}");
            assert!(message.contains("one-line installer"), "{message}");
            assert!(!message.contains("192.0.2.1"), "{message}");
        }
        let slowed = error(
            403,
            r#"{"message":"You have exceeded a secondary rate limit."}"#,
        )?;
        assert!(slowed.contains("some minutes"), "{slowed}");
        assert!(!slowed.contains("60 anonymous"), "{slowed}");
        let other = error(403, r#"{"message":"Forbidden"}"#)?;
        assert_eq!(
            other,
            "GitHub releases API returned HTTP 403 for example/repo"
        );
        Ok(())
    }

    #[test]
    fn a_tag_lookup_that_fails_names_its_cause() -> Result<(), String> {
        let api = "https://api.github.com/repos/example/repo";
        let page = |status, body: &str| HttpPageResponse {
            status,
            body: body.into(),
            link: None,
        };
        let release = page(200, r#"{"tag_name":"v1.2.3"}"#);
        let annotated = page(200, r#"{"object":{"sha":"abc","type":"tag"}}"#);
        let limited = page(403, r#"{"message":"API rate limit exceeded"}"#);
        let latest = |extra: Vec<(String, HttpPageResponse)>| {
            let mut pages = BTreeMap::from([(format!("{api}/releases/latest"), release.clone())]);
            pages.extend(extra);
            fetch_latest_remote_version(
                "https://github.com/example/repo",
                UpdateChannel::Release,
                1_000,
                &BTreeMap::new(),
                Some(&PagedMockHttp { pages }),
            )
        };
        let reference = format!("{api}/git/ref/tags/v1.2.3");
        let object = format!("{api}/git/tags/abc");

        for pages in [
            vec![(reference.clone(), limited.clone())],
            vec![(reference.clone(), annotated), (object, limited)],
        ] {
            let message = latest(pages)
                .err()
                .ok_or("a used-up limit must be an error")?;
            assert!(message.contains("60 anonymous requests"), "{message}");
        }
        let offline = latest(Vec::new())
            .err()
            .ok_or("a failed request must be an error")?;
        assert!(offline.contains("unexpected URL"), "{offline}");

        let unknown = latest(vec![(reference, page(404, "{}"))])?;
        assert_eq!(unknown.commit_sha, None);
        Ok(())
    }

    #[test]
    fn tags_fallback_follows_next_link_across_pages() -> Result<(), Box<dyn std::error::Error>> {
        let mut pages = BTreeMap::new();
        pages.insert(
            "https://api.github.com/repos/example/repo/releases/latest".into(),
            HttpPageResponse {
                status: 404,
                body: "{}".into(),
                link: None,
            },
        );
        pages.insert(
            "https://api.github.com/repos/example/repo/tags?per_page=100".into(),
            HttpPageResponse {
                status: 200,
                body: json!([{ "name": "v0.5.0", "commit": { "sha": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" } }]).to_string(),
                link: Some(r#"<https://api.github.com/repositories/42/tags?per_page=100&page=2>; rel="next", <https://api.github.com/repositories/42/tags?per_page=100&page=2>; rel="last""#.into()),
            },
        );
        pages.insert(
            "https://api.github.com/repositories/42/tags?per_page=100&page=2".into(),
            HttpPageResponse {
                status: 200,
                body: json!([{ "name": "v0.9.0", "commit": { "sha": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb" } }]).to_string(),
                link: Some(r#"<https://api.github.com/repositories/42/tags?per_page=100&page=1>; rel="prev""#.into()),
            },
        );
        let client = PagedMockHttp { pages };
        let res = fetch_latest_remote_version(
            "https://github.com/example/repo",
            UpdateChannel::Release,
            5000,
            &EnvMap::new(),
            Some(&client),
        )?;
        assert_eq!(res.git_ref, "v0.9.0");
        assert_eq!(res.version.as_deref(), Some("0.9.0"));
        Ok(())
    }

    #[test]
    fn tags_pagination_rejects_untrusted_links_and_caps_pages()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(validate_tags_next_url("https://evil.example/repos/a/b/tags", "a/b").is_err());
        assert!(validate_tags_next_url("https://api.github.com/users/foo", "a/b").is_err());
        assert!(
            validate_tags_next_url(
                "https://api.github.com/repos/a/b/tags?per_page=100&page=2",
                "a/b"
            )
            .is_ok()
        );
        assert!(
            validate_tags_next_url(
                "https://api.github.com/repositories/99/tags?per_page=100&page=2",
                "a/b"
            )
            .is_ok()
        );
        assert_eq!(
            extract_next_link(
                r#"<https://api.github.com/repos/a/b/tags?page=2>; title="a,b"; rel="PREV next""#
            )
            .as_deref(),
            Some("https://api.github.com/repos/a/b/tags?page=2")
        );

        let mut pages = BTreeMap::new();
        pages.insert(
            "https://api.github.com/repos/example/repo/releases/latest".into(),
            HttpPageResponse {
                status: 404,
                body: "{}".into(),
                link: None,
            },
        );
        for page in 1..=MAX_GITHUB_TAG_PAGES {
            let url = if page == 1 {
                "https://api.github.com/repos/example/repo/tags?per_page=100".to_string()
            } else {
                format!("https://api.github.com/repos/example/repo/tags?per_page=100&page={page}")
            };
            let next = format!(
                "https://api.github.com/repos/example/repo/tags?per_page=100&page={}",
                page + 1
            );
            pages.insert(
                url,
                HttpPageResponse {
                    status: 200,
                    body: json!([{ "name": format!("nightly-{page}"), "commit": { "sha": "cccccccccccccccccccccccccccccccccccccccc" } }]).to_string(),
                    link: Some(format!(r#"<{next}>; rel="next""#)),
                },
            );
        }
        let client = PagedMockHttp { pages };
        let err = fetch_latest_remote_version(
            "https://github.com/example/repo",
            UpdateChannel::Release,
            5000,
            &EnvMap::new(),
            Some(&client),
        )
        .err()
        .ok_or("expected page-bound error")?;
        assert!(
            err.contains(&format!(
                "within the first {MAX_GITHUB_TAG_PAGES} tag pages"
            )),
            "unexpected error: {err}"
        );
        Ok(())
    }
}
