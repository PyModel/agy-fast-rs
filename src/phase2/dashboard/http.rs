//! HTTP/1.1 request parser, loopback Host/Origin validator, query decoder, and SSE writers.

#![forbid(unsafe_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::time::{Duration, Instant, UNIX_EPOCH};

use crate::phase2::benchmark::{
    ParseTimeFilterOptions, SessionKind, parse_positive_int, parse_time_filter,
};
use crate::utils::telemetry::TelemetrySurface;

use super::{DashboardQueryFilter, DashboardTimeWindow};

const MAX_HEADER_BYTES: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const LINGER_TIMEOUT: Duration = Duration::from_millis(500);
const LINGER_MAX_BYTES: usize = 256 * 1024;
pub(super) const LIVE_CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";
pub(super) const SSE_RESPONSE_HEADER: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nContent-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-cache\r\nX-Accel-Buffering: no\r\nConnection: keep-alive\r\n\r\n";

pub(super) struct ParsedRequest {
    pub(super) method: String,
    pub(super) path: String,
    pub(super) query: String,
    host: Option<String>,
    origin: Option<String>,
    sec_fetch_site: Option<String>,
}

#[inline(never)]
pub(super) fn read_http_request(
    stream: &mut TcpStream,
) -> Result<Option<ParsedRequest>, &'static str> {
    let deadline = Instant::now() + READ_TIMEOUT;
    let _ = stream.set_read_timeout(Some(READ_TIMEOUT));
    let max_read = u64::try_from(MAX_HEADER_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let limited = stream
        .try_clone()
        .map_err(|_| "500 Internal Server Error")?
        .take(max_read);
    let mut reader = BufReader::new(limited);
    let mut total_bytes = 0usize;
    let mut lines = Vec::new();
    loop {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            return Err("408 Request Timeout");
        };
        let _ = reader
            .get_ref()
            .get_ref()
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))));
        let mut buf = Vec::new();
        let read = reader
            .read_until(b'\n', &mut buf)
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock => {
                    "408 Request Timeout"
                }
                _ => "400 Bad Request",
            })?;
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
        let line = std::str::from_utf8(&buf).map_err(|_| "400 Bad Request")?;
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
    let (mut host, mut origin, mut sec_fetch_site) = (None, None, None);
    for line in lines.iter().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            if key.eq_ignore_ascii_case("host") {
                host = Some(v.trim().to_owned());
            } else if key.eq_ignore_ascii_case("origin") {
                origin = Some(v.trim().to_owned());
            } else if key.eq_ignore_ascii_case("sec-fetch-site") {
                sec_fetch_site = Some(v.trim().to_owned());
            }
        }
    }
    Ok(Some(ParsedRequest {
        method: method.to_owned(),
        path: path.to_owned(),
        query: query.to_owned(),
        host,
        origin,
        sec_fetch_site,
    }))
}

fn is_loopback_host_port(host: &str, port: u16) -> bool {
    let Some((name, port_str)) = host.trim().rsplit_once(':') else {
        return false;
    };
    port_str.parse::<u16>().ok() == Some(port)
        && (name.eq_ignore_ascii_case("127.0.0.1")
            || name.eq_ignore_ascii_case("localhost")
            || name.eq_ignore_ascii_case("[::1]"))
}

fn is_allowed_host(host: &str, port: u16) -> bool {
    is_loopback_host_port(host, port)
}

fn is_allowed_origin(origin: &str, port: u16) -> bool {
    let t = origin.trim();
    t.get(..7)
        .is_some_and(|p| p.eq_ignore_ascii_case("http://"))
        && t.get(7..).is_some_and(|h| is_loopback_host_port(h, port))
}

pub(super) fn validate_local_request(req: &ParsedRequest, port: u16) -> Result<(), &'static str> {
    let Some(host) = req.host.as_deref() else {
        return Err("403 Forbidden");
    };
    if !is_allowed_host(host, port) {
        return Err("403 Forbidden");
    }
    if let Some(origin) = req.origin.as_deref()
        && !is_allowed_origin(origin, port)
    {
        return Err("403 Forbidden");
    }
    if req
        .sec_fetch_site
        .as_deref()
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

fn resolve_relative_days_window(
    days: u64,
    until_ms: Option<i64>,
    default_window: DashboardTimeWindow,
) -> DashboardTimeWindow {
    let now = std::time::SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0);
    // Quantize relative windows to whole minutes so repeated queries reuse cache slots.
    let bucketed_now = now - now.rem_euclid(60_000);
    let expected_since = bucketed_now.saturating_sub(
        i64::try_from(days)
            .unwrap_or(i64::MAX)
            .saturating_mul(86_400_000),
    );
    if until_ms.is_none()
        && default_window.days == Some(days)
        && default_window.until_ms.is_none()
        && default_window
            .since_ms
            .is_some_and(|s| expected_since.abs_diff(s) < 60_000)
    {
        default_window
    } else {
        DashboardTimeWindow {
            since_ms: Some(expected_since),
            until_ms,
            days: Some(days),
        }
    }
}

#[inline(never)]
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
        if let Some(d) = days {
            resolve_relative_days_window(d, until_ms, default_window)
        } else {
            if let (Some(s), Some(u)) = (since_ms, until_ms)
                && s > u
            {
                return Err("since must be <= until".to_owned());
            }
            DashboardTimeWindow {
                since_ms,
                until_ms,
                days,
            }
        }
    } else if let Some(d) = default_window.days
        && default_window.until_ms.is_none()
    {
        // Keep bare `/api/snapshot` aligned with explicit `?days=N` so open tabs never
        // drift to stale launch-time bounds or ping-pong the shared RelativeDays cache slot.
        resolve_relative_days_window(d, None, default_window)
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

/// Closes a connection without losing the response already written to it.
///
/// Closing a socket that still holds unread input (a request rejected before
/// it was read in full) sends RST instead of FIN, and Windows then discards
/// the response the client has not read yet (WSAECONNRESET, os error 10054;
/// seen on a CI runner for 1 in about 4600 rejected requests). So send FIN
/// first, then discard input until the client closes, for at most
/// `LINGER_TIMEOUT` and `LINGER_MAX_BYTES`.
pub(super) fn finish_connection(mut stream: TcpStream) {
    if stream.shutdown(Shutdown::Write).is_err() {
        return;
    }
    let deadline = Instant::now() + LINGER_TIMEOUT;
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    while drained < LINGER_MAX_BYTES {
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            break;
        };
        if stream
            .set_read_timeout(Some(remaining.max(Duration::from_millis(1))))
            .is_err()
        {
            break;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained = drained.saturating_add(n),
        }
    }
}

/// [`finish_connection`] for the accept thread, which must not block: drains
/// only the input that has already arrived. Input that arrives later can
/// still reset the connection; this path runs only at the connection cap.
pub(super) fn finish_rejected_connection_nonblocking(mut stream: TcpStream) {
    if stream.shutdown(Shutdown::Write).is_err() || stream.set_nonblocking(true).is_err() {
        return;
    }
    let mut buf = [0u8; 8192];
    let mut drained = 0usize;
    while drained < LINGER_MAX_BYTES {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => drained = drained.saturating_add(n),
        }
    }
}

#[inline(never)]
pub(super) fn respond_text(stream: &mut TcpStream, status: &str, body: &[u8], head_only: bool) {
    let _ = write_simple_response(stream, status, "text/plain; charset=utf-8", body, head_only);
}

pub(super) fn write_json_error(stream: &mut TcpStream, msg: &str, head_only: bool) {
    let escaped = serde_json::to_string(msg).unwrap_or_else(|_| "\"bad request\"".to_owned());
    let body = format!("{{\"error\":{escaped}}}");
    let _ = write_simple_response(
        stream,
        "400 Bad Request",
        "application/json; charset=utf-8",
        body.as_bytes(),
        head_only,
    );
}

#[inline(never)]
pub(super) fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) -> std::io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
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
