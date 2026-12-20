use std::io::Read;
use std::net::IpAddr;
use std::time::Duration;

use super::types::{
    ALLOWED_GITHUB_ASSET_HOSTS, MAX_CHECKSUMS_BYTES, MAX_GITHUB_API_BYTES, MAX_HTTP_ERROR_BYTES,
    MAX_HTTP_REDIRECTS,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpPageResponse {
    pub status: u16,
    pub body: String,
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpBytesResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

pub trait HttpClient: Send + Sync {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, String>;

    fn get_with_link(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpPageResponse, String> {
        let res = self.get(url, headers, timeout_ms)?;
        Ok(HttpPageResponse {
            status: res.status,
            body: res.body,
            link: None,
        })
    }

    fn get_bytes(
        &self,
        _url: &str,
        _headers: &[(&str, &str)],
        _timeout_ms: u64,
        _max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        Err("Binary HTTP downloads are not supported by this HttpClient".into())
    }
}

pub fn validate_redirect_url(location: &str, allowed_hosts: &[&str]) -> Result<String, String> {
    if location.chars().any(char::is_control) {
        return Err("Redirect URL contains control characters".into());
    }
    let trimmed = location.trim();
    if trimmed.is_empty() {
        return Err("Redirect URL is empty".into());
    }
    let host = parse_https_host(trimmed).map_err(|()| {
        "Redirect URL must use https:// on port 443 without credentials or IP literals".to_string()
    })?;
    if !allowed_hosts.iter().any(|a| a.eq_ignore_ascii_case(&host)) {
        return Err(format!("Refusing redirect to untrusted host: {host}"));
    }
    Ok(trimmed.into())
}

fn body_cap_for(url: &str) -> usize {
    if let Ok(host) = parse_https_host(url) {
        if host == "api.github.com" {
            return MAX_GITHUB_API_BYTES;
        }
        let low = url.to_ascii_lowercase();
        if matches!(
            host.as_str(),
            "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
        ) || low.contains("sha256.sum")
            || low.ends_with(".sha256")
        {
            return MAX_CHECKSUMS_BYTES;
        }
    }
    MAX_GITHUB_API_BYTES
}

fn fetch_with_redirects(
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
    fixed_cap: Option<usize>,
) -> Result<(u16, Vec<u8>, Option<String>), String> {
    let timeout = Duration::from_millis(timeout_ms);
    let agent = ureq::AgentBuilder::new()
        .https_only(true)
        .redirects(0)
        .timeout_connect(timeout)
        .build();
    let mut cur = validate_redirect_url(url, ALLOWED_GITHUB_ASSET_HOSTS)?;
    let init_host = parse_https_host(&cur).unwrap_or_default();
    let mut cap = fixed_cap.unwrap_or_else(|| body_cap_for(&cur));

    for hop in 0..=MAX_HTTP_REDIRECTS {
        let cross = !parse_https_host(&cur)
            .unwrap_or_default()
            .eq_ignore_ascii_case(&init_host);
        let mut req = agent.get(&cur).timeout(timeout);
        for &(k, v) in headers {
            if !(cross
                && (k.eq_ignore_ascii_case("authorization") || k.eq_ignore_ascii_case("cookie")))
            {
                req = req.set(k, v);
            }
        }
        match req.call() {
            Ok(resp) => {
                let st = resp.status();
                if matches!(st, 301 | 302 | 303 | 307 | 308) {
                    if hop == MAX_HTTP_REDIRECTS {
                        return Err(format!(
                            "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
                        ));
                    }
                    let loc = resp
                        .header("location")
                        .ok_or_else(|| format!("HTTP {st} redirect missing Location header"))?;
                    let next = validate_redirect_url(loc, ALLOWED_GITHUB_ASSET_HOSTS)?;
                    if fixed_cap.is_none() {
                        cap = cap.min(body_cap_for(&next));
                    }
                    cur = next;
                    continue;
                }
                let link = resp.header("link").map(str::to_string);
                let lim = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
                let mut buf = Vec::with_capacity(cap.min(64 * 1024));
                resp.into_reader()
                    .take(lim)
                    .read_to_end(&mut buf)
                    .map_err(|e| e.to_string())?;
                if buf.len() > cap {
                    return Err(format!(
                        "HTTP response body exceeds maximum allowed size ({cap} bytes)"
                    ));
                }
                return Ok((st, buf, link));
            }
            Err(ureq::Error::Status(st, resp)) => {
                let mut buf = Vec::new();
                let _ = resp
                    .into_reader()
                    .take(MAX_HTTP_ERROR_BYTES as u64)
                    .read_to_end(&mut buf);
                return Ok((st, buf, None));
            }
            Err(ureq::Error::Transport(e)) => return Err(e.to_string()),
        }
    }
    Err(format!(
        "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
    ))
}

#[derive(Debug, Default, Clone, Copy)]
pub struct UreqHttpClient;

impl HttpClient for UreqHttpClient {
    fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpResponse, String> {
        let page = self.get_with_link(url, headers, timeout_ms)?;
        Ok(HttpResponse {
            status: page.status,
            body: page.body,
        })
    }

    fn get_with_link(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
    ) -> Result<HttpPageResponse, String> {
        let (status, buf, link) = fetch_with_redirects(url, headers, timeout_ms, None)?;
        let body = if (200..300).contains(&status) {
            String::from_utf8(buf).map_err(|e| e.to_string())?
        } else {
            String::from_utf8_lossy(&buf).into_owned()
        };
        Ok(HttpPageResponse { status, body, link })
    }

    fn get_bytes(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
        max_bytes: usize,
    ) -> Result<HttpBytesResponse, String> {
        let (status, body, _) = fetch_with_redirects(url, headers, timeout_ms, Some(max_bytes))?;
        Ok(HttpBytesResponse { status, body })
    }
}

pub(crate) fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric()
            || matches!(
                b,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            )
        {
            out.push(char::from(b));
        } else {
            let _ = std::fmt::Write::write_fmt(&mut out, format_args!("%{b:02X}"));
        }
    }
    out
}

fn parse_https_host(raw_url: &str) -> Result<String, ()> {
    if raw_url.chars().any(char::is_control) {
        return Err(());
    }
    let t = raw_url.trim();
    if !t
        .get(..8)
        .is_some_and(|p| p.eq_ignore_ascii_case("https://"))
    {
        return Err(());
    }
    let rest = t.get(8..).ok_or(())?;
    let auth = rest
        .get(..rest.find(['/', '?', '#']).unwrap_or(rest.len()))
        .ok_or(())?;
    if auth.is_empty()
        || auth.contains(['@', '\\', '[', ']'])
        || auth.chars().any(char::is_whitespace)
    {
        return Err(());
    }
    let host = match auth.rsplit_once(':') {
        Some((h, "443")) if !h.contains(':') => h,
        Some(_) => return Err(()),
        None => auth,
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
    let low = host.to_ascii_lowercase();
    if low == "localhost" || low.ends_with(".localhost") {
        return Err(());
    }
    Ok(low)
}
