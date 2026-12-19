//! Process output decoding (UTF-8 first with per-line Windows codepage fallback).

use std::path::PathBuf;
use std::sync::LazyLock;

use encoding_rs::Encoding;
use regex::Regex;

static CODEPAGE_RE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)([0-9]{3,5})(?-u:\b)").ok());

/// Resolves a binary inside `%SystemRoot%\System32` on Windows (or bare name if unset).
pub(crate) fn get_windows_system32_binary(name: &str) -> (PathBuf, PathBuf) {
    let system_root = std::env::var("SystemRoot")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("WINDIR").ok().filter(|s| !s.is_empty()));
    if let Some(root) = system_root {
        let root_path = PathBuf::from(&root);
        let bin = root_path.join("System32").join(name);
        return (bin, root_path);
    }
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    (PathBuf::from(name), cwd)
}

/// Maps the output of Windows `chcp.com` to an `encoding_rs` label, returning `None`
/// for UTF-8 (65001) or unknown/unmapped codepages.
pub fn parse_windows_code_page(output: &str) -> Option<&'static str> {
    let re = CODEPAGE_RE.as_ref()?;
    let caps = re.captures(output)?;
    let cp: u32 = caps.get(1)?.as_str().parse().ok()?;
    let label = match cp {
        866 => "ibm866",
        874 => "windows-874",
        932 => "shift_jis",
        936 | 54936 => "gb18030",
        949 => "euc-kr",
        950 => "big5",
        1250 => "windows-1250",
        1251 => "windows-1251",
        1252 => "windows-1252",
        1253 => "windows-1253",
        1254 => "windows-1254",
        1255 => "windows-1255",
        1256 => "windows-1256",
        1257 => "windows-1257",
        1258 => "windows-1258",
        _ => return None,
    };
    Some(label)
}

/// Strips a trailing incomplete multi-byte UTF-8 sequence (caused by byte-level truncation).
pub(crate) fn strip_trailing_incomplete_utf8(buf: &[u8]) -> &[u8] {
    if buf.is_empty() {
        return buf;
    }
    let min_idx = buf.len().saturating_sub(4);
    let mut i = buf.len() - 1;
    while i >= min_idx {
        let Some(&b) = buf.get(i) else {
            return buf;
        };
        if (b & 0xc0) != 0x80 {
            break;
        }
        if i == 0 {
            return buf;
        }
        i -= 1;
    }
    if i < min_idx {
        return buf;
    }
    let Some(&lead) = buf.get(i) else {
        return buf;
    };
    let expected_len = match lead {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => return buf,
    };
    let present = buf.get(i..).unwrap_or(&[]);
    if present.len() >= expected_len {
        return buf;
    }
    if let Some(&second) = present.get(1) {
        let second_ok = match lead {
            0xe0 => (0xa0..=0xbf).contains(&second),
            0xed => (0x80..=0x9f).contains(&second),
            0xf0 => (0x90..=0xbf).contains(&second),
            0xf4 => (0x80..=0x8f).contains(&second),
            _ => (0x80..=0xbf).contains(&second),
        };
        if !second_ok {
            return buf;
        }
    }
    buf.get(..i).unwrap_or(buf)
}

#[cfg(windows)]
fn get_windows_fallback_encoding() -> Option<&'static str> {
    use std::os::windows::process::CommandExt;
    use std::sync::OnceLock;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    static CACHED: OnceLock<Option<&'static str>> = OnceLock::new();

    *CACHED.get_or_init(|| {
        let (chcp_bin, cwd) = get_windows_system32_binary("chcp.com");
        let output = std::process::Command::new(chcp_bin)
            .current_dir(cwd)
            .creation_flags(CREATE_NO_WINDOW)
            .stdin(std::process::Stdio::null())
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let latin1: String = output.stdout.iter().map(|&b| char::from(b)).collect();
        parse_windows_code_page(&latin1)
    })
}

#[cfg(not(windows))]
const fn get_windows_fallback_encoding() -> Option<&'static str> {
    None
}

/// Decodes child-process stdout/stderr bytes as strict UTF-8 first, falling back on
/// Windows to the active console codepage per line so valid UTF-8 lines in mixed-encoding
/// output are not corrupted.
#[must_use]
pub(crate) fn decode_process_output(bytes: &[u8], truncated: bool) -> String {
    decode_process_output_with_fallback(bytes, truncated, None)
}

/// Decodes child-process output bytes with an optional explicit fallback encoding label.
#[must_use]
pub(crate) fn decode_process_output_with_fallback(
    bytes: &[u8],
    truncated: bool,
    fallback_encoding: Option<&str>,
) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    let candidate = if truncated {
        strip_trailing_incomplete_utf8(bytes)
    } else {
        bytes
    };
    if let Ok(text) = std::str::from_utf8(candidate) {
        return text.to_owned();
    }

    let label: Option<&str> = match fallback_encoding {
        Some(s) => Some(s),
        None => get_windows_fallback_encoding(),
    };
    let Some(label) = label.filter(|l| !l.eq_ignore_ascii_case("utf-8")) else {
        return String::from_utf8_lossy(candidate).into_owned();
    };
    let Some(encoding) = Encoding::for_label(label.as_bytes()) else {
        return String::from_utf8_lossy(candidate).into_owned();
    };

    if memchr::memchr(b'\n', bytes).is_none() {
        return encoding.decode_without_bom_handling(bytes).0.into_owned();
    }

    let mut out = String::with_capacity(bytes.len());
    let mut offset = 0;
    while offset < bytes.len() {
        let rest = bytes.get(offset..).unwrap_or(&[]);
        let end = memchr::memchr(b'\n', rest).map_or(bytes.len(), |pos| offset + pos + 1);
        let line = bytes.get(offset..end).unwrap_or(&[]);
        let line_candidate = if truncated && end == bytes.len() {
            strip_trailing_incomplete_utf8(line)
        } else {
            line
        };
        if let Ok(valid) = std::str::from_utf8(line_candidate) {
            out.push_str(valid);
        } else {
            out.push_str(&encoding.decode_without_bom_handling(line).0);
        }
        offset = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codepage_parses_latin1_gbk_fullwidth_colon() {
        assert_eq!(
            parse_windows_code_page("\u{00a3}\u{00ba}936\r\n"),
            Some("gb18030")
        );
        assert_eq!(parse_windows_code_page("Active code page: 65001\r\n"), None);
        assert_eq!(
            parse_windows_code_page("Active code page: 932\r\n"),
            Some("shift_jis")
        );
    }

    #[test]
    fn truncated_utf8_fallback_uses_stripped_candidate() {
        // Invalid byte mid-stream plus trailing incomplete 3-byte UTF-8 sequence.
        let bytes = b"hi\x80ok\xe4\xb8";
        let decoded = decode_process_output_with_fallback(bytes, true, Some("utf-8"));
        assert_eq!(decoded, "hi\u{fffd}ok");
    }
}
