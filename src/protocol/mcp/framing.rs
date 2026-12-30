use std::borrow::Cow;

use super::{
    Arc, BUFFER_COMPACT_THRESHOLD, BUFFER_SHRINK_THRESHOLD, JoinSet, MAX_HEADER_BYTES,
    OutgoingFrame, READ_CHUNK_BYTES, ServerInner, Value, dispatch_raw_json, js_trim, jsonrpc_error,
    mpsc,
};

#[derive(Default)]
pub(super) struct FrameBuffer {
    bytes: Vec<u8>,
    offset: usize,
    scan_pos: usize,
}

impl FrameBuffer {
    pub(super) fn as_slice(&self) -> &[u8] {
        self.bytes.get(self.offset..).unwrap_or(b"")
    }

    pub(super) fn len(&self) -> usize {
        self.bytes.len().saturating_sub(self.offset)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.offset >= self.bytes.len()
    }

    pub(super) fn extend_from_slice(&mut self, slice: &[u8]) {
        self.bytes.extend_from_slice(slice);
    }

    pub(super) fn consume(&mut self, n: usize) {
        self.offset = self.offset.saturating_add(n).min(self.bytes.len());
        self.scan_pos = self.offset;
        if self.offset >= self.bytes.len() {
            self.clear();
        } else if self.offset >= BUFFER_COMPACT_THRESHOLD && self.offset >= self.bytes.len() / 2 {
            self.bytes.drain(..self.offset);
            self.offset = 0;
            self.scan_pos = 0;
        }
    }

    pub(super) fn clear(&mut self) {
        self.bytes.clear();
        self.offset = 0;
        self.scan_pos = 0;
        if self.bytes.capacity() > BUFFER_SHRINK_THRESHOLD {
            self.bytes.shrink_to(READ_CHUNK_BYTES * 4);
        }
    }

    fn find_newline_incremental(&mut self) -> Option<usize> {
        let start = self.scan_pos.max(self.offset);
        let tail = self.bytes.get(start..).unwrap_or(b"");
        if let Some(rel) = memchr::memchr(b'\n', tail) {
            Some((start - self.offset) + rel)
        } else {
            self.scan_pos = self.bytes.len();
            None
        }
    }
}

#[derive(Default)]
pub(super) struct FramingState {
    pub(super) discarding_oversized_line: bool,
    pub(super) discarding_content_bytes: usize,
    pub(super) stream_desynced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ContentLengthError {
    Invalid,
    OutOfBounds,
}

pub(super) async fn send_frame(
    tx: &mpsc::Sender<OutgoingFrame>,
    payload: Value,
    use_content_length: bool,
) {
    let _ = tx
        .send(OutgoingFrame {
            deliveries: Vec::new(),
            payload,
            use_content_length,
        })
        .await;
}

pub(super) fn starts_with_ignore_ascii_case(haystack: &[u8], needle: &[u8]) -> bool {
    haystack
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

fn decode_frame_text(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}

fn find_header_separator(slice: &[u8]) -> Option<(usize, usize)> {
    let mut offset = 0;
    while let Some(rel) = memchr::memchr2(b'\r', b'\n', slice.get(offset..)?) {
        let i = offset + rel;
        let rest = slice.get(i..)?;
        if rest.starts_with(b"\r\n\r\n") {
            return Some((i, 4));
        }
        if rest.starts_with(b"\r\n\n") || rest.starts_with(b"\n\r\n") {
            return Some((i, 3));
        }
        if rest.starts_with(b"\n\n") {
            return Some((i, 2));
        }
        offset = i + 1;
    }
    None
}

#[optimize(speed)]
pub(super) fn parse_single_content_length(
    header_bytes: &[u8],
) -> Result<usize, ContentLengthError> {
    const PREFIX: &[u8] = b"content-length:";
    let mut found: Option<usize> = None;

    for raw_line in header_bytes.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        if !starts_with_ignore_ascii_case(line, PREFIX) {
            continue;
        }
        if found.is_some() {
            return Err(ContentLengthError::Invalid);
        }
        let rest = line.get(PREFIX.len()..).unwrap_or(b"");
        let start = rest
            .iter()
            .position(|&b| b != b' ' && b != b'\t')
            .unwrap_or(rest.len());
        let end = rest
            .iter()
            .rposition(|&b| b != b' ' && b != b'\t')
            .map_or(start, |idx| idx + 1);
        let digits = rest.get(start..end).unwrap_or(b"");
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return Err(ContentLengthError::Invalid);
        }
        let value = std::str::from_utf8(digits)
            .map_err(|_| ContentLengthError::Invalid)?
            .parse::<usize>()
            .map_err(|_| ContentLengthError::OutOfBounds)?;
        found = Some(value);
    }

    found.ok_or(ContentLengthError::Invalid)
}

pub(super) async fn drain_buffer(
    inner: &Arc<ServerInner>,
    buffer: &mut FrameBuffer,
    framing: &mut FramingState,
    out_tx: &mpsc::Sender<OutgoingFrame>,
    join_set: &mut JoinSet<()>,
) {
    let max_frame_bytes = inner.max_frame_bytes;

    if framing.stream_desynced {
        buffer.clear();
        return;
    }

    while !buffer.is_empty() {
        if framing.stream_desynced {
            buffer.clear();
            break;
        }

        if framing.discarding_content_bytes > 0 {
            let drop_len = framing.discarding_content_bytes.min(buffer.len());
            buffer.consume(drop_len);
            framing.discarding_content_bytes -= drop_len;
            continue;
        }

        if framing.discarding_oversized_line {
            if let Some(nl_idx) = memchr::memchr(b'\n', buffer.as_slice()) {
                framing.discarding_oversized_line = false;
                buffer.consume(nl_idx + 1);
                continue;
            }
            buffer.clear();
            break;
        }

        // Trim leading blank lines / CR / LF.
        let lead_skip = buffer
            .as_slice()
            .iter()
            .take_while(|&&b| matches!(b, b'\n' | b'\r'))
            .count();
        if lead_skip > 0 {
            buffer.consume(lead_skip);
            if buffer.is_empty() {
                break;
            }
        }

        // Check for optional Content-Length / Content-Type LSP-style header framing.
        let data = buffer.as_slice();
        let probe = data.get(..data.len().min(16)).unwrap_or(b"");
        if starts_with_ignore_ascii_case(probe, b"content-length:")
            || starts_with_ignore_ascii_case(probe, b"content-type:")
        {
            let scan_len = data.len().min(MAX_HEADER_BYTES);
            let header_scan = data.get(..scan_len).unwrap_or(b"");
            let Some((sep_idx, sep_len)) = find_header_separator(header_scan) else {
                if data.len() >= MAX_HEADER_BYTES {
                    send_frame(
                        out_tx,
                        jsonrpc_error(Value::Null, -32600, "Invalid Request: header too large"),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                }
                break;
            };

            let header_bytes = data.get(..sep_idx).unwrap_or(b"");
            let content_length = match parse_single_content_length(header_bytes) {
                Ok(n) => n,
                Err(ContentLengthError::Invalid) => {
                    send_frame(
                        out_tx,
                        jsonrpc_error(
                            Value::Null,
                            -32600,
                            "Invalid Request: invalid Content-Length header",
                        ),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                    break;
                }
                Err(ContentLengthError::OutOfBounds) => {
                    send_frame(
                        out_tx,
                        jsonrpc_error(
                            Value::Null,
                            -32600,
                            "Invalid Request: Content-Length out of bounds",
                        ),
                        true,
                    )
                    .await;
                    framing.stream_desynced = true;
                    buffer.clear();
                    break;
                }
            };

            let body_start = sep_idx + sep_len;
            if content_length > max_frame_bytes {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: Content-Length out of bounds",
                    ),
                    true,
                )
                .await;
                buffer.consume(body_start);
                framing.discarding_content_bytes = content_length;
                continue;
            }

            let Some(body_end) = body_start.checked_add(content_length) else {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: Content-Length out of bounds",
                    ),
                    true,
                )
                .await;
                framing.stream_desynced = true;
                buffer.clear();
                break;
            };
            if data.len() < body_end {
                break;
            }

            {
                let body_text = decode_frame_text(data.get(body_start..body_end).unwrap_or(b""));
                dispatch_raw_json(inner, &body_text, true, out_tx, join_set).await;
            }
            buffer.consume(body_end);
            continue;
        }

        // Standard MCP stdio newline-delimited JSON framing (incremental scan cursor).
        let Some(nl_idx) = buffer.find_newline_incremental() else {
            let slice = buffer.as_slice();
            let pending_len = if slice.last() == Some(&b'\r') {
                slice.len().saturating_sub(1)
            } else {
                slice.len()
            };
            if pending_len > max_frame_bytes {
                send_frame(
                    out_tx,
                    jsonrpc_error(
                        Value::Null,
                        -32600,
                        "Invalid Request: NDJSON message exceeds maximum allowed size",
                    ),
                    false,
                )
                .await;
                framing.discarding_oversized_line = true;
                buffer.clear();
            }
            break;
        };

        let slice = buffer.as_slice();
        let line_len = if nl_idx > 0 && slice.get(nl_idx - 1) == Some(&b'\r') {
            nl_idx - 1
        } else {
            nl_idx
        };
        if line_len > max_frame_bytes {
            send_frame(
                out_tx,
                jsonrpc_error(
                    Value::Null,
                    -32600,
                    "Invalid Request: NDJSON message exceeds maximum allowed size",
                ),
                false,
            )
            .await;
            buffer.consume(nl_idx + 1);
            continue;
        }

        {
            let line_raw = decode_frame_text(slice.get(..nl_idx).unwrap_or(b""));
            let trimmed = js_trim(&line_raw);
            if !trimmed.is_empty() {
                dispatch_raw_json(inner, trimmed, false, out_tx, join_set).await;
            }
        }
        buffer.consume(nl_idx + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_frame_text_borrows_valid_utf8_without_copying() {
        let valid = br#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let decoded = decode_frame_text(valid);
        assert!(matches!(decoded, Cow::Borrowed(_)));
        assert_eq!(
            decoded.as_ptr(),
            valid.as_ptr(),
            "valid UTF-8 frame must borrow directly from the read buffer"
        );

        let invalid = b"{\"msg\":\"bad\xffbyte\"}";
        let lossy = decode_frame_text(invalid);
        assert!(matches!(lossy, Cow::Owned(_)));
        assert!(lossy.contains('\u{fffd}'));
    }

    #[test]
    fn find_header_separator_handles_all_line_ending_variants() {
        assert_eq!(find_header_separator(b""), None);
        assert_eq!(find_header_separator(b"Content-Length: 5\r\n"), None);
        assert_eq!(find_header_separator(b"Content-Length: 5\r\n\r"), None);
        assert_eq!(
            find_header_separator(b"Content-Length: 5\r\n\r\n{}"),
            Some((17, 4))
        );
        assert_eq!(
            find_header_separator(b"Content-Type: a\r\nContent-Length: 5\r\n\r\n"),
            Some((34, 4))
        );
        assert_eq!(find_header_separator(b"a\r\n\nb"), Some((1, 3)));
        assert_eq!(find_header_separator(b"a\n\r\nb"), Some((1, 3)));
        assert_eq!(find_header_separator(b"a\n\nb"), Some((1, 2)));
        assert_eq!(find_header_separator(b"a\r\r\n\nb"), Some((2, 3)));
    }
}
