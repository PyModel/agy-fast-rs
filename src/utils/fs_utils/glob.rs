//! Glob to regex translation shared by every path filter.

use regex::Regex;

fn find_closing_bracket(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut i = open_idx + 1;
    if matches!(chars.get(i).copied(), Some('!' | '^')) {
        i += 1;
    }
    if chars.get(i).copied() == Some(']') {
        i += 1;
    }
    while let Some(&c) = chars.get(i) {
        if c == ']' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_matching_brace(chars: &[char], open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_idx;
    while let Some(&c) = chars.get(i) {
        if c == '['
            && let Some(close) = find_closing_bracket(chars, i)
        {
            i = close + 1;
            continue;
        }
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth = depth.saturating_sub(1);
            if depth == 0 {
                return Some(i);
            }
        }
        i += 1;
    }
    None
}

fn split_brace_alternatives(inner: &str) -> Vec<String> {
    let chars: Vec<char> = inner.chars().collect();
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    let mut i = 0usize;
    while let Some(&c) = chars.get(i) {
        if c == '['
            && let Some(close) = find_closing_bracket(&chars, i)
        {
            i = close + 1;
            continue;
        }
        if c == '{' {
            depth += 1;
        } else if c == '}' {
            depth = depth.saturating_sub(1);
        } else if c == ',' && depth == 0 {
            parts.push(chars.get(start..i).unwrap_or(&[]).iter().collect());
            start = i + 1;
        }
        i += 1;
    }
    parts.push(chars.get(start..).unwrap_or(&[]).iter().collect());
    parts
}

fn collapse_stars(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut star_run = 0usize;
    for ch in s.chars() {
        if ch == '*' {
            star_run += 1;
            if star_run <= 2 {
                out.push('*');
            }
        } else {
            star_run = 0;
            out.push(ch);
        }
    }
    while out.contains("**/**/") {
        out = out.replace("**/**/", "**/");
    }
    out
}

const MAX_GLOB_BRACE_DEPTH: usize = 16;

fn escape_glob_char_class_inner(rest: &str) -> String {
    let chars: Vec<char> = rest.chars().collect();
    let mut out = String::with_capacity(rest.len());
    for (idx, &ch) in chars.iter().enumerate() {
        match ch {
            '\\' | ']' | '[' | '&' | '~' => {
                out.push('\\');
                out.push(ch);
            }
            '-' => {
                let at_edge = idx == 0 || idx + 1 == chars.len();
                let repeated = (idx > 0 && chars.get(idx - 1) == Some(&'-'))
                    || chars.get(idx + 1) == Some(&'-');
                if at_edge || repeated {
                    out.push('\\');
                }
                out.push('-');
            }
            other => out.push(other),
        }
    }
    out
}

fn compile_glob_body(normalized: &str, depth: usize) -> Result<String, String> {
    let chars: Vec<char> = normalized.chars().collect();
    let mut re = String::new();
    let mut i = 0usize;
    while let Some(&ch) = chars.get(i) {
        if ch == '*' {
            if chars.get(i + 1).copied() == Some('*') {
                if chars.get(i + 2).copied() == Some('/') {
                    re.push_str("(?:.*/)?");
                    i += 3;
                } else {
                    re.push_str(".*");
                    i += 2;
                }
            } else {
                re.push_str("[^/]*");
                i += 1;
            }
        } else if ch == '?' {
            re.push_str("[^/]");
            i += 1;
        } else if ch == '[' {
            if let Some(close) = find_closing_bracket(&chars, i) {
                let raw_inner: String = chars.get(i + 1..close).unwrap_or(&[]).iter().collect();
                let (negated, rest) = if let Some(r) = raw_inner.strip_prefix('!') {
                    (true, r)
                } else if let Some(r) = raw_inner.strip_prefix('^') {
                    (true, r)
                } else {
                    (false, raw_inner.as_str())
                };
                let escaped = escape_glob_char_class_inner(rest);
                if negated {
                    // Rewrite TS `(?!/)[^{inner}]` without lookahead.
                    re.push_str("[^/");
                    re.push_str(&escaped);
                    re.push(']');
                } else {
                    re.push('[');
                    re.push_str(&escaped);
                    re.push(']');
                }
                i = close + 1;
            } else {
                re.push_str("\\[");
                i += 1;
            }
        } else if ch == '{' {
            if let Some(close) = find_matching_brace(&chars, i) {
                if depth >= MAX_GLOB_BRACE_DEPTH {
                    return Err(format!(
                        "Glob brace nesting exceeds maximum depth of {MAX_GLOB_BRACE_DEPTH}"
                    ));
                }
                let inner: String = chars.get(i + 1..close).unwrap_or(&[]).iter().collect();
                let parts = split_brace_alternatives(&inner);
                let mut compiled = Vec::with_capacity(parts.len());
                for part in &parts {
                    compiled.push(compile_glob_body(&collapse_stars(part), depth + 1)?);
                }
                re.push_str("(?:");
                re.push_str(&compiled.join("|"));
                re.push(')');
                i = close + 1;
            } else {
                re.push_str("\\{");
                i += 1;
            }
        } else if ".+^$()|\\".contains(ch) {
            re.push('\\');
            re.push(ch);
            i += 1;
        } else {
            re.push(ch);
            i += 1;
        }
    }
    Ok(re)
}

pub fn glob_to_regex(pattern: &str) -> Result<Regex, String> {
    let trimmed = pattern.trim().replace('\\', "/");
    let no_dot = trimmed.strip_prefix("./").unwrap_or(&trimmed);
    let normalized = collapse_stars(no_dot);
    let body = compile_glob_body(&normalized, 0)
        .map_err(|e| format!("Invalid glob pattern '{pattern}': {e}"))?;
    let full = format!("^{body}$");
    Regex::new(&full).map_err(|e| format!("Invalid glob pattern '{pattern}': {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_char_class_and_brace_depth_limits() {
        let re = glob_to_regex("a[x[]b");
        assert!(re.is_ok(), "expected a[x[]b to compile: {re:?}");
        if let Ok(r) = re {
            assert!(r.is_match("a[b"));
            assert!(r.is_match("axb"));
            assert!(!r.is_match("ab"));
        }
        assert!(glob_to_regex("a[a--z]b").is_ok());
        assert!(glob_to_regex("a[a&&b]b").is_ok());
        assert!(glob_to_regex("a[a~~b]b").is_ok());

        let ok_nested = format!("{}x{}", "{".repeat(16), "}".repeat(16));
        assert!(glob_to_regex(&ok_nested).is_ok());
        let too_deep = format!("{}x{}", "{".repeat(17), "}".repeat(17));
        assert!(glob_to_regex(&too_deep).is_err());
    }
}
