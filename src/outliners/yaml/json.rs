use crate::outliners::lex::next_char_len;
use crate::outliners::types::SymbolEntry;
use crate::utils::utf16::is_js_whitespace;

enum JsonKeyScan {
    Colon(usize),
    Pending(usize),
    NotKey,
}

/// Scan whitespace and JSON5 comments after a root key candidate, stopping at the colon
/// that confirms it, at trivia that continues onto another line, or at a non-key token.
fn scan_json_key_trivia(text: &str, mut pos: usize) -> JsonKeyScan {
    let bytes = text.as_bytes();
    loop {
        while let Some(ch) = text.get(pos..).and_then(|s| s.chars().next()) {
            if !is_js_whitespace(ch) {
                break;
            }
            pos += ch.len_utf8();
        }
        if pos >= bytes.len() {
            return JsonKeyScan::Pending(pos);
        }
        if bytes[pos] == b':' {
            return JsonKeyScan::Colon(pos);
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'/') {
            return JsonKeyScan::Pending(pos);
        }
        if bytes[pos] == b'/' && bytes.get(pos + 1) == Some(&b'*') {
            let mut end = pos + 2;
            let mut closed = None;
            while end < bytes.len() {
                if bytes[end] == b'*' && bytes.get(end + 1) == Some(&b'/') {
                    closed = Some(end + 2);
                    break;
                }
                end += 1;
            }
            if let Some(next) = closed {
                pos = next;
                continue;
            }
            return JsonKeyScan::Pending(pos);
        }
        return JsonKeyScan::NotKey;
    }
}

pub(super) fn extract_json_symbols(lines: &[String]) -> Vec<SymbolEntry> {
    let mut symbols: Vec<SymbolEntry> = Vec::new();
    // Track structural JSON container depth (`{` vs `[`) outside strings and JSONC/JSON5
    // comments so 0-indent, 2/4-space, and tab-formatted root objects emit exact root keys
    // while root arrays skip element duplicates.
    let mut stack: Vec<u8> = Vec::new();
    let mut active_sym_idx: Option<usize> = None;
    let mut string_quote: Option<u8> = None;
    let mut escape = false;
    let mut in_block_comment = false;
    let mut pending_key: Option<(String, usize)> = None;

    for (i, line) in lines.iter().enumerate() {
        let bytes = line.as_bytes();
        let mut c = 0usize;
        while c < bytes.len() {
            let ch = bytes[c];
            if in_block_comment {
                if ch == b'*' && bytes.get(c + 1).copied() == Some(b'/') {
                    in_block_comment = false;
                    c += 2;
                } else {
                    c += if ch < 0x80 { 1 } else { next_char_len(line, c) };
                }
                continue;
            }
            if escape {
                escape = false;
                c += next_char_len(line, c);
                continue;
            }
            if let Some(q) = string_quote {
                if ch == b'\\' {
                    escape = true;
                } else if ch == q {
                    string_quote = None;
                }
                c += if ch < 0x80 { 1 } else { next_char_len(line, c) };
                continue;
            }
            // JSONC / JSON5 line and block comments
            if ch == b'/' && bytes.get(c + 1).copied() == Some(b'/') {
                break;
            }
            if ch == b'/' && bytes.get(c + 1).copied() == Some(b'*') {
                in_block_comment = true;
                c += 2;
                continue;
            }
            if pending_key.is_some() {
                if let Some(wc) = line.get(c..).and_then(|s| s.chars().next())
                    && is_js_whitespace(wc)
                {
                    c += wc.len_utf8();
                    continue;
                }
                if ch == b':' {
                    if let Some((key_name, key_line)) = pending_key.take() {
                        if let Some(idx) = active_sym_idx
                            && let Some(sym) = symbols.get_mut(idx)
                        {
                            sym.end_line = sym.start_line.max(i);
                        }
                        let new_idx = symbols.len();
                        symbols.push(SymbolEntry {
                            kind: "key".to_string(),
                            name: key_name,
                            start_line: key_line,
                            end_line: key_line,
                            depth: 0,
                            detail: None,
                        });
                        active_sym_idx = Some(new_idx);
                    }
                    c += 1;
                    continue;
                }
                pending_key = None;
            }
            if ch == b'"' || ch == b'\'' {
                if stack.len() == 1 && stack.first().copied() == Some(b'{') {
                    let mut end_quote = c + 1;
                    let mut str_esc = false;
                    while end_quote < bytes.len() {
                        let sc = bytes[end_quote];
                        if str_esc {
                            str_esc = false;
                            end_quote += next_char_len(line, end_quote);
                        } else if sc == b'\\' {
                            str_esc = true;
                            end_quote += 1;
                        } else if sc == ch {
                            break;
                        } else {
                            end_quote += if sc < 0x80 {
                                1
                            } else {
                                next_char_len(line, end_quote)
                            };
                        }
                    }
                    if end_quote < bytes.len() {
                        let key_name = line.get(c + 1..end_quote).unwrap_or("");
                        match scan_json_key_trivia(line, end_quote + 1) {
                            JsonKeyScan::Colon(colon_idx) => {
                                if let Some(idx) = active_sym_idx
                                    && let Some(sym) = symbols.get_mut(idx)
                                {
                                    sym.end_line = sym.start_line.max(i);
                                }
                                let new_idx = symbols.len();
                                symbols.push(SymbolEntry {
                                    kind: "key".to_string(),
                                    name: key_name.to_string(),
                                    start_line: i + 1,
                                    end_line: i + 1,
                                    depth: 0,
                                    detail: None,
                                });
                                active_sym_idx = Some(new_idx);
                                c = colon_idx + 1;
                                continue;
                            }
                            JsonKeyScan::Pending(pos) => {
                                pending_key = Some((key_name.to_string(), i + 1));
                                c = pos;
                                continue;
                            }
                            JsonKeyScan::NotKey => {}
                        }
                    }
                }
                string_quote = Some(ch);
                c += 1;
                continue;
            }
            // JSON5 unquoted root keys (`foo: ...`)
            if stack.len() == 1
                && stack.first().copied() == Some(b'{')
                && (ch.is_ascii_alphabetic() || ch == b'_' || ch == b'$')
                && active_sym_idx.is_none()
            {
                let mut key_end = c + 1;
                while bytes
                    .get(key_end)
                    .copied()
                    .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                {
                    key_end += 1;
                }
                match scan_json_key_trivia(line, key_end) {
                    JsonKeyScan::Colon(colon_idx) => {
                        let key_name = line.get(c..key_end).unwrap_or("");
                        let new_idx = symbols.len();
                        symbols.push(SymbolEntry {
                            kind: "key".to_string(),
                            name: key_name.to_string(),
                            start_line: i + 1,
                            end_line: i + 1,
                            depth: 0,
                            detail: None,
                        });
                        active_sym_idx = Some(new_idx);
                        c = colon_idx + 1;
                        continue;
                    }
                    JsonKeyScan::Pending(pos) => {
                        pending_key = Some((line.get(c..key_end).unwrap_or("").to_string(), i + 1));
                        c = pos;
                        continue;
                    }
                    JsonKeyScan::NotKey => {}
                }
            }
            if ch == b'{' || ch == b'[' {
                stack.push(ch);
                if stack.len() == 1 {
                    active_sym_idx = None;
                }
            } else if ch == b'}' || ch == b']' {
                if stack.len() == 1
                    && let Some(idx) = active_sym_idx.take()
                    && let Some(sym) = symbols.get_mut(idx)
                {
                    let candidate = if i + 1 > sym.start_line { i } else { i + 1 };
                    sym.end_line = sym.start_line.max(candidate);
                }
                stack.pop();
            } else if ch == b','
                && stack.len() == 1
                && let Some(idx) = active_sym_idx.take()
                && let Some(sym) = symbols.get_mut(idx)
            {
                sym.end_line = i + 1;
            }
            c += if ch < 0x80 { 1 } else { next_char_len(line, c) };
        }
        if escape {
            // A trailing backslash escapes the line break in a JSON5 string, not the first
            // character of the next line.
            escape = false;
        }
    }

    if let Some(idx) = active_sym_idx
        && let Some(sym) = symbols.get_mut(idx)
    {
        sym.end_line = sym.start_line.max(lines.len());
    }
    symbols
}
