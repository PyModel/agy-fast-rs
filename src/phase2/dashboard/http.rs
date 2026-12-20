//! HTTP/1.1 request parser, loopback Host/Origin validator, query decoder, and SSE writers.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::time::{Duration, UNIX_EPOCH};

use crate::phase2::benchmark::{
    ParseTimeFilterOptions, SessionKind, parse_positive_int, parse_time_filter,
};
use crate::utils::telemetry::TelemetrySurface;

use super::{DashboardQueryFilter, DashboardTimeWindow};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
pub(super) const LIVE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

pub(super) struct ParsedRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: String,
    headers: HashMap<String, String>,
}

pub(super) fn read_http_request(
    stream: &mut TcpStream,
) -> Result<Option<ParsedRequest>, &'static str> {
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let mut reader = BufReader::new(
        stream
            .try_clone()
            .map_err(|_| "500 Internal Server Error")?,
    );
    let mut total_bytes = 0usize;
    let mut lines = Vec::new();
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line).map_err(|_| "400 Bad Request")?;
        if read == 0 {
            return if lines.is_empty() {
                Ok(None)
            } else {
                Err("400 Bad Request")
            };
        }
        total_bytes = total_bytes.saturating_add(read);
        if total_bytes > MAX_HEADER_BYTES {
            return Err("431 Request Header Fields Too Large");
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        lines.push(trimmed.to_owned());
    }
    let Some(req_line) = lines.first() else {
        return Ok(None);
    };
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(proto)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("400 Bad Request");
    };
    if !proto.starts_with("HTTP/1.") {
        return Err("400 Bad Request");
    }
    let (path, query) = target.split_once('?').map_or((target, ""), |(p, q)| (p, q));
    let mut headers = HashMap::new();
    for line in lines.iter().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }
    Ok(Some(ParsedRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        headers,
    }))
}

fn is_allowed_host(host: &str, port: u16) -> bool {
    let h = host.trim().to_ascii_lowercase();
    h == format!("127.0.0.1:{port}")
        || h == format!("localhost:{port}")
        || h == format!("[::1]:{port}")
}

fn is_allowed_origin(origin: &str, port: u16) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    o == format!("http://127.0.0.1:{port}")
        || o == format!("http://localhost:{port}")
        || o == format!("http://[::1]:{port}")
}

pub(super) fn validate_local_request(req: &ParsedRequest, port: u16) -> Result<(), &'static str> {
    let Some(host) = req.headers.get("host") else {
        return Err("403 Forbidden");
    };
    if !is_allowed_host(host, port) {
        return Err("403 Forbidden");
    }
    if let Some(origin) = req.headers.get("origin")
        && !is_allowed_origin(origin, port)
    {
        return Err("403 Forbidden");
    }
    if req
        .headers
        .get("sec-fetch-site")
        .is_some_and(|v| v.eq_ignore_ascii_case("cross-site"))
    {
        return Err("403 Forbidden");
    }
    Ok(())
}

fn pct_decode(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'+' {
            out.push(b' ');
            i += 1;
        } else if b == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((h << 4) | l);
            i += 3;
        } else {
            out.push(b);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(10 + b - b'a'),
        b'A'..=b'F' => Some(10 + b - b'A'),
        _ => None,
    }
}

pub(super) fn parse_query_filter(
    query: &str,
    default_window: DashboardTimeWindow,
) -> Result<(DashboardQueryFilter, bool), String> {
    let mut has_window_override = false;
    let mut days: Option<u64> = None;
    let mut since_ms: Option<i64> = None;
    let mut until_ms: Option<i64> = None;
    let mut tool = None;
    let mut telemetry_surface = None;
    let mut host_surface = None;
    let mut model = None;
    let mut session_kind = None;
    let mut sync = false;

    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').map_or((pair, ""), |(k, v)| (k, v));
        let key = pct_decode(k);
        let val = pct_decode(v);
        let trimmed = val.trim();
        if trimmed.is_empty() {
            continue;
        }
        match key.as_str() {
            "days" => {
                has_window_override = true;
                if trimmed.eq_ignore_ascii_case("all") {
                    days = None;
                    since_ms = None;
                } else {
                    let parsed = parse_positive_int(trimmed, 3_650)
                        .ok_or_else(|| format!("Invalid days '{trimmed}'"))?;
                    days = Some(parsed);
                }
            }
            "since" => {
                has_window_override = true;
                let ms = parse_time_filter(trimmed, ParseTimeFilterOptions::default())
                    .ok_or_else(|| format!("Invalid since '{trimmed}'"))?;
                since_ms = Some(ms);
            }
            "until" => {
                has_window_override = true;
                let ms = parse_time_filter(
                    trimmed,
                    ParseTimeFilterOptions {
                        end_of_day_if_date_only: true,
                        ..ParseTimeFilterOptions::default()
                    },
                )
                .ok_or_else(|| format!("Invalid until '{trimmed}'"))?;
                until_ms = Some(ms);
            }
            "tool" => tool = Some(trimmed.to_owned()),
            "telemetrySurface" => {
                telemetry_surface = Some(match trimmed.to_ascii_lowercase().as_str() {
                    "mcp" => TelemetrySurface::Mcp,
                    "cli" => TelemetrySurface::Cli,
                    "hook" => TelemetrySurface::Hook,
                    _ => return Err(format!("Invalid telemetrySurface '{trimmed}'")),
                });
            }
            "surface" => match trimmed.to_ascii_lowercase().as_str() {
                "mcp" => telemetry_surface = Some(TelemetrySurface::Mcp),
                "cli" => telemetry_surface = Some(TelemetrySurface::Cli),
                "hook" => telemetry_surface = Some(TelemetrySurface::Hook),
                _ => host_surface = Some(trimmed.to_owned()),
            },
            "hostSurface" => host_surface = Some(trimmed.to_owned()),
            "model" => model = Some(trimmed.to_owned()),
            "sessionKind" => {
                session_kind = Some(match trimmed.to_ascii_lowercase().as_str() {
                    "main" => SessionKind::Main,
                    "subagent" => SessionKind::Subagent,
                    "swarm" => SessionKind::Swarm,
                    _ => return Err(format!("Invalid sessionKind '{trimmed}'")),
                });
            }
            "sync" => sync = matches!(trimmed, "1" | "true" | "yes"),
            _ => {}
        }
    }

    let window = if has_window_override {
        if days.is_some() && since_ms.is_some() {
            return Err("Cannot combine days and since".to_owned());
        }
        let resolved_since = if let Some(d) = days {
            let now = std::time::SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .ok()
                .and_then(|dur| i64::try_from(dur.as_millis()).ok())
                .unwrap_or(0);
            Some(now.saturating_sub(i64::try_from(d).unwrap_or(7).saturating_mul(86_400_000)))
        } else {
            since_ms
        };
        if let (Some(s), Some(u)) = (resolved_since, until_ms)
            && s > u
        {
            return Err("since must be <= until".to_owned());
        }
        DashboardTimeWindow {
            since_ms: resolved_since,
            until_ms,
            days,
        }
    } else {
        default_window
    };

    Ok((
        DashboardQueryFilter {
            window,
            tool,
            telemetry_surface,
            host_surface,
            model,
            session_kind,
        },
        sync,
    ))
}

pub(super) fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Content-Security-Policy: {LIVE_CSP}\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Cache-Control: no-store\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        stream.write_all(body)?;
    }
    stream.flush()
}

pub(super) fn write_sse_event(
    stream: &mut TcpStream,
    event: &str,
    json_data: &str,
) -> std::io::Result<()> {
    let frame = format!("event: {event}\ndata: {json_data}\n\n");
    stream.write_all(frame.as_bytes())?;
    stream.flush()
}
