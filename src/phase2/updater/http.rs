use std::io::{Read, Write};
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::Duration;

use sha2::{Digest, Sha256};

use crate::utils::workspace_cache::lock_recover;

use super::types::{
    ALLOWED_GITHUB_ASSET_HOSTS, MAX_CHECKSUMS_BYTES, MAX_GITHUB_API_BYTES, MAX_HTTP_ERROR_BYTES,
    MAX_HTTP_REDIRECTS,
};

const STREAM_CHUNK_BYTES: usize = 64 * 1024;
/// The updater uses few distinct timeouts, so this only bounds an unexpected caller.
const MAX_POOLED_AGENTS: usize = 4;

/// Returns the pooled value for `timeout`, building it on first use and dropping the oldest entry
/// when the pool is full.
fn pooled_by_timeout<T: Clone>(
    pool: &mut Vec<(Duration, T)>,
    timeout: Duration,
    build: impl FnOnce() -> T,
) -> T {
    if let Some((_, hit)) = pool.iter().find(|(t, _)| *t == timeout) {
        return hit.clone();
    }
    let value = build();
    if pool.len() >= MAX_POOLED_AGENTS {
        pool.remove(0);
    }
    pool.push((timeout, value.clone()));
    value
}

/// An agent whose connect timeout equals the request timeout, shared by all requests with that
/// timeout so they reuse its TLS configuration and connection pool.
///
/// In `ureq` 2 the connect timeout of an agent replaces the request deadline while connecting, and
/// it cannot be unset. One agent with a fixed connect timeout would therefore cut a longer request
/// timeout short, or let a shorter one run over.
fn agent_for(timeout: Duration) -> ureq::Agent {
    static AGENTS: Mutex<Vec<(Duration, ureq::Agent)>> = Mutex::new(Vec::new());
    pooled_by_timeout(&mut lock_recover(&AGENTS), timeout, || {
        ureq::AgentBuilder::new()
            .https_only(true)
            .redirects(0)
            .timeout_connect(timeout)
            .build()
    })
}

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

    /// Streams a binary response into `writer` while computing its lowercase hex SHA-256 digest,
    /// enforcing a strict `max_bytes` cap. Returns `(http_status, sha256_hex)`.
    fn download_to_writer(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
        max_bytes: usize,
        writer: &mut dyn Write,
    ) -> Result<(u16, String), String> {
        let dl = self.get_bytes(url, headers, timeout_ms, max_bytes)?;
        if dl.body.len() > max_bytes {
            return Err(format!(
                "HTTP response body exceeds maximum allowed size ({max_bytes} bytes)"
            ));
        }
        if (200..300).contains(&dl.status) {
            writer
                .write_all(&dl.body)
                .map_err(|e| format!("Failed to write downloaded body: {e}"))?;
            Ok((dl.status, hex::encode(Sha256::digest(&dl.body))))
        } else {
            Ok((dl.status, String::new()))
        }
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

enum RedirectOutcome {
    Response(Box<ureq::Response>),
    ErrorStatus(u16, Vec<u8>),
}

fn open_with_redirects(
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
    fixed_cap: Option<usize>,
) -> Result<(RedirectOutcome, usize), String> {
    let timeout = Duration::from_millis(timeout_ms);
    let agent = agent_for(timeout);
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
                return Ok((RedirectOutcome::Response(Box::new(resp)), cap));
            }
            Err(ureq::Error::Status(st, resp)) => {
                let mut buf = Vec::new();
                let _ = resp
                    .into_reader()
                    .take(MAX_HTTP_ERROR_BYTES as u64)
                    .read_to_end(&mut buf);
                return Ok((RedirectOutcome::ErrorStatus(st, buf), cap));
            }
            Err(ureq::Error::Transport(e)) => return Err(e.to_string()),
        }
    }
    Err(format!(
        "HTTP redirect limit exceeded (max {MAX_HTTP_REDIRECTS})"
    ))
}

fn fetch_with_redirects(
    url: &str,
    headers: &[(&str, &str)],
    timeout_ms: u64,
    fixed_cap: Option<usize>,
) -> Result<(u16, Vec<u8>, Option<String>), String> {
    match open_with_redirects(url, headers, timeout_ms, fixed_cap)? {
        (RedirectOutcome::ErrorStatus(st, buf), _) => Ok((st, buf, None)),
        (RedirectOutcome::Response(resp), cap) => {
            let st = resp.status();
            let link = resp.header("link").map(str::to_string);
            let lim = u64::try_from(cap).unwrap_or(u64::MAX).saturating_add(1);
            let mut buf = Vec::with_capacity(cap.min(STREAM_CHUNK_BYTES));
            resp.into_reader()
                .take(lim)
                .read_to_end(&mut buf)
                .map_err(|e| e.to_string())?;
            if buf.len() > cap {
                return Err(format!(
                    "HTTP response body exceeds maximum allowed size ({cap} bytes)"
                ));
            }
            Ok((st, buf, link))
        }
    }
}

fn copy_bounded_with_sha256(
    mut reader: impl Read,
    writer: &mut dyn Write,
    max_bytes: usize,
) -> Result<String, String> {
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; STREAM_CHUNK_BYTES];
    let mut total = 0u64;
    let cap_u64 = u64::try_from(max_bytes).unwrap_or(u64::MAX);
    loop {
        match crate::phase2::swap_utils::read_retry_eintr(&mut reader, &mut buf) {
            Ok(0) => break,
            Ok(n) => {
                total = total.saturating_add(u64::try_from(n).unwrap_or(u64::MAX));
                if total > cap_u64 {
                    return Err(format!(
                        "HTTP response body exceeds maximum allowed size ({max_bytes} bytes)"
                    ));
                }
                let chunk = buf.get(..n).unwrap_or_default();
                hasher.update(chunk);
                writer
                    .write_all(chunk)
                    .map_err(|e| format!("Failed to write downloaded body: {e}"))?;
            }
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(hex::encode(hasher.finalize()))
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

    fn download_to_writer(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        timeout_ms: u64,
        max_bytes: usize,
        writer: &mut dyn Write,
    ) -> Result<(u16, String), String> {
        match open_with_redirects(url, headers, timeout_ms, Some(max_bytes))? {
            (RedirectOutcome::ErrorStatus(st, _), _) => Ok((st, String::new())),
            (RedirectOutcome::Response(resp), cap) => {
                let st = resp.status();
                if !(200..300).contains(&st) {
                    return Ok((st, String::new()));
                }
                let sha = copy_bounded_with_sha256(resp.into_reader(), writer, cap)?;
                Ok((st, sha))
            }
        }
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use sha2::{Digest, Sha256};

    use std::time::Duration;

    use super::{
        HttpBytesResponse, HttpClient, HttpResponse, MAX_POOLED_AGENTS, STREAM_CHUNK_BYTES,
        agent_for, copy_bounded_with_sha256, pooled_by_timeout,
    };

    /// A client with only `get_bytes`, so it uses the default `download_to_writer`.
    struct BytesOnly(u16);

    impl HttpClient for BytesOnly {
        fn get(&self, _: &str, _: &[(&str, &str)], _: u64) -> Result<HttpResponse, String> {
            Err("not used".into())
        }

        fn get_bytes(
            &self,
            _: &str,
            _: &[(&str, &str)],
            _: u64,
            _: usize,
        ) -> Result<HttpBytesResponse, String> {
            Ok(HttpBytesResponse {
                status: self.0,
                body: b"body".to_vec(),
            })
        }
    }

    #[test]
    fn default_download_writes_only_a_successful_body_within_the_cap() {
        let download = |status: u16, cap: usize| {
            let mut sink = Vec::new();
            let result = BytesOnly(status).download_to_writer("", &[], 0, cap, &mut sink);
            (result, sink)
        };
        assert_eq!(
            download(200, 4),
            (
                Ok((200, hex::encode(Sha256::digest(b"body")))),
                b"body".to_vec()
            )
        );
        for status in [199, 300, 404, 503] {
            assert_eq!(
                download(status, 4),
                (Ok((status, String::new())), Vec::new())
            );
        }
        let (result, sink) = download(200, 3);
        assert!(result.is_err_and(|e| e.contains("exceeds maximum allowed size")));
        assert_eq!(sink, Vec::<u8>::new());
    }

    #[test]
    fn agent_connect_timeout_follows_the_request_timeout() {
        for secs in [3, 60] {
            let agent = format!("{:?}", agent_for(Duration::from_secs(secs)));
            assert!(
                agent.contains(&format!("timeout_connect: Some({secs}s)")),
                "{agent}"
            );
        }
    }

    #[test]
    fn pool_builds_once_per_timeout_and_drops_the_oldest_when_full() {
        let mut pool = Vec::new();
        let mut built = 0usize;
        let mut get = |pool: &mut Vec<(Duration, u64)>, secs: u64| {
            pooled_by_timeout(pool, Duration::from_secs(secs), || {
                built += 1;
                secs
            })
        };
        assert_eq!(get(&mut pool, 60), 60);
        assert_eq!(get(&mut pool, 60), 60);
        assert_eq!(get(&mut pool, 3), 3);
        let cap = u64::try_from(MAX_POOLED_AGENTS).unwrap_or(u64::MAX);
        for secs in 100..100 + cap {
            assert_eq!(get(&mut pool, secs), secs);
        }
        assert_eq!(pool.len(), MAX_POOLED_AGENTS);
        // 60 was the oldest entry, so it is built again.
        assert_eq!(get(&mut pool, 60), 60);
        assert_eq!(built, 3 + MAX_POOLED_AGENTS);
    }

    #[test]
    fn copy_bounded_with_sha256_streams_multi_chunk_and_enforces_cap()
    -> Result<(), Box<dyn std::error::Error>> {
        let payload: Vec<u8> = (0..(STREAM_CHUNK_BYTES * 2 + 123))
            .map(|i| u8::try_from(i % 251).unwrap_or(0))
            .collect();
        let expected_sha = hex::encode(Sha256::digest(&payload));

        let mut sink = Vec::new();
        let got_sha = copy_bounded_with_sha256(Cursor::new(&payload), &mut sink, payload.len())?;
        assert_eq!(sink, payload);
        assert_eq!(got_sha, expected_sha);

        let mut capped_sink = Vec::new();
        let err =
            copy_bounded_with_sha256(Cursor::new(&payload), &mut capped_sink, payload.len() - 1)
                .err()
                .ok_or("expected cap error")?;
        assert!(err.contains("exceeds maximum allowed size"), "{err}");
        Ok(())
    }
}
