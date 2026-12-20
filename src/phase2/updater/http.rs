use std::collections::BTreeMap;
use std::io::Read;
use std::net::IpAddr;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use serde_json::Value;

use super::remote::extract_github_slug;
use super::types::{
    ALLOWED_GITHUB_ASSET_HOSTS, ChecksumsAssetResult, MAX_CHECKSUMS_BYTES, MAX_GITHUB_API_BYTES,
    MAX_HTTP_ERROR_BYTES, MAX_HTTP_REDIRECTS,
};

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

pub(super) fn response_body_cap_for_url(url: &str) -> usize {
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

pub(super) fn percent_encode_component(raw: &str) -> String {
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

pub(super) fn parse_https_host(raw_url: &str) -> Result<String, ()> {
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
