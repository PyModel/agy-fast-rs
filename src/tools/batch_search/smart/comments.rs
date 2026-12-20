use crate::utils::utf16::is_js_whitespace;

use super::REGEX_PREV_KEYWORDS;

/// Single-pass comment stripper preserving strings, template literals, and regex literals.
#[must_use]
pub(crate) fn strip_comments_preserving_strings(
    content: &str,
    allow_regex_literals: bool,
) -> String {
    let chars: Vec<char> = content.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(content.len());
    let mut in_template_text = false;
    let mut template_expr_braces: Vec<usize> = Vec::new();
    let mut can_start_regex = true;

    let mut i = 0usize;
    while i < len {
        let Some(&ch) = chars.get(i) else {
            break;
        };

        if in_template_text {
            if ch == '\\'
                && let Some(&next) = chars.get(i + 1)
            {
                out.push(ch);
                out.push(next);
                i += 2;
                continue;
            }
            if ch == '`' {
                out.push(ch);
                in_template_text = false;
                can_start_regex = false;
                i += 1;
                continue;
            }
            if ch == '$' && chars.get(i + 1).copied() == Some('{') {
                out.push_str("${");
                in_template_text = false;
                template_expr_braces.push(0);
                can_start_regex = true;
                i += 2;
                continue;
            }
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '`' {
            out.push(ch);
            in_template_text = true;
            i += 1;
            continue;
        }

        if let Some(top) = template_expr_braces.last_mut() {
            if ch == '{' {
                *top += 1;
                out.push(ch);
                can_start_regex = true;
                i += 1;
                continue;
            }
            if ch == '}' {
                let top_val = *top;
                out.push(ch);
                i += 1;
                if top_val == 0 {
                    template_expr_braces.pop();
                    in_template_text = true;
                } else {
                    if let Some(slot) = template_expr_braces.last_mut() {
                        *slot = top_val - 1;
                    }
                    can_start_regex = false;
                }
                continue;
            }
        }

        if ch == '\'' || ch == '"' {
            let quote = ch;
            out.push(ch);
            i += 1;
            while let Some(&c) = chars.get(i) {
                if c == '\\'
                    && let Some(&next) = chars.get(i + 1)
                {
                    out.push(c);
                    out.push(next);
                    i += 2;
                    continue;
                }
                out.push(c);
                i += 1;
                if c == quote || c == '\n' {
                    break;
                }
            }
            can_start_regex = false;
            continue;
        }

        if ch == '/' && chars.get(i + 1).copied() == Some('/') {
            i += 2;
            while i < len && chars.get(i).copied() != Some('\n') {
                i += 1;
            }
            continue;
        }

        if ch == '/' && chars.get(i + 1).copied() == Some('*') {
            i += 2;
            let mut had_newline = false;
            while i < len {
                if chars.get(i).copied() == Some('*') && chars.get(i + 1).copied() == Some('/') {
                    i += 2;
                    break;
                }
                if chars.get(i).copied() == Some('\n') {
                    out.push('\n');
                    had_newline = true;
                }
                i += 1;
            }
            if !had_newline {
                out.push(' ');
            }
            continue;
        }

        if allow_regex_literals && ch == '/' && can_start_regex {
            let mut j = i + 1;
            let mut in_class = false;
            let mut closed = false;
            while let Some(&c) = chars.get(j) {
                if c == '\n' || c == '\r' {
                    break;
                }
                if c == '\\'
                    && let Some(&next) = chars.get(j + 1)
                {
                    if next == '\n' || next == '\r' {
                        break;
                    }
                    j += 2;
                    continue;
                }
                if c == '[' {
                    in_class = true;
                    j += 1;
                    continue;
                }
                if c == ']' && in_class {
                    in_class = false;
                    j += 1;
                    continue;
                }
                if c == '/' && !in_class {
                    j += 1;
                    closed = true;
                    break;
                }
                j += 1;
            }
            if closed {
                for &rc in chars.get(i..j).unwrap_or(&[]) {
                    out.push(rc);
                }
                i = j;
                can_start_regex = false;
                continue;
            }
        }

        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let mut j = i + 1;
            while let Some(&c) = chars.get(j) {
                if c.is_ascii_alphanumeric() || c == '_' || c == '$' {
                    j += 1;
                } else {
                    break;
                }
            }
            let word: String = chars.get(i..j).unwrap_or(&[]).iter().collect();
            out.push_str(&word);
            can_start_regex = REGEX_PREV_KEYWORDS.contains(&word.as_str());
            i = j;
            continue;
        }

        if ch.is_ascii_digit() {
            let mut j = i + 1;
            while let Some(&c) = chars.get(j) {
                if c.is_ascii_alphanumeric() || c == '_' || c == '.' {
                    j += 1;
                } else {
                    break;
                }
            }
            for &dc in chars.get(i..j).unwrap_or(&[]) {
                out.push(dc);
            }
            can_start_regex = false;
            i = j;
            continue;
        }

        out.push(ch);
        if !is_js_whitespace(ch) {
            if ch == '>' {
                can_start_regex = i > 0 && chars.get(i - 1).copied() == Some('=');
            } else {
                can_start_regex = !matches!(ch, ')' | ']' | '<');
            }
        }
        i += 1;
    }

    out
}
