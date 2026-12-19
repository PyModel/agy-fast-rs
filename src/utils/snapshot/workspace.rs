use super::{
    Map, PNPM_PACKAGES_TOP_RE, Path, Value, YAML_SEQ_ITEM_RE, relative_path, resolve_path,
};

// --- JSONC & pnpm-workspace.yaml helpers ---

pub(super) fn parse_snapshot_jsonc(raw: &str) -> Option<Map<String, Value>> {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let chars: Vec<char> = s.chars().collect();
    let skip_ws_and_comments = |mut j: usize| -> usize {
        while let Some(&c) = chars.get(j) {
            if matches!(c, ' ' | '\t' | '\r' | '\n') {
                j += 1;
                continue;
            }
            if c == '/' && chars.get(j + 1) == Some(&'/') {
                j += 2;
                while let Some(&x) = chars.get(j) {
                    if x == '\n' {
                        break;
                    }
                    j += 1;
                }
                continue;
            }
            if c == '/' && chars.get(j + 1) == Some(&'*') {
                j += 2;
                while j < chars.len() {
                    if chars.get(j) == Some(&'*') && chars.get(j + 1) == Some(&'/') {
                        j += 2;
                        break;
                    }
                    j += 1;
                }
                continue;
            }
            break;
        }
        j
    };

    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while let Some(&ch) = chars.get(i) {
        if ch == '"' {
            out.push(ch);
            i += 1;
            while let Some(&c) = chars.get(i) {
                if c == '\\'
                    && let Some(&n) = chars.get(i + 1)
                {
                    out.push(c);
                    out.push(n);
                    i += 2;
                    continue;
                }
                out.push(c);
                i += 1;
                if c == '"' || c == '\n' {
                    break;
                }
            }
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'/') {
            i += 2;
            while let Some(&x) = chars.get(i) {
                if x == '\n' {
                    break;
                }
                i += 1;
            }
            continue;
        }
        if ch == '/' && chars.get(i + 1) == Some(&'*') {
            i += 2;
            while j_in_bounds(i, chars.len()) {
                if chars.get(i) == Some(&'*') && chars.get(i + 1) == Some(&'/') {
                    i += 2;
                    break;
                }
                if chars.get(i) == Some(&'\n') {
                    out.push('\n');
                }
                i += 1;
            }
            continue;
        }
        if ch == ',' {
            let next_idx = skip_ws_and_comments(i + 1);
            if matches!(chars.get(next_idx), Some('}' | ']')) {
                i += 1;
                continue;
            }
        }
        out.push(ch);
        i += 1;
    }
    serde_json::from_str::<Value>(&out)
        .ok()
        .and_then(|v| v.as_object().cloned())
}

const fn j_in_bounds(i: usize, len: usize) -> bool {
    i < len
}

fn unquote_yaml_scalar(raw: &str) -> String {
    let t = raw.trim();
    if let Some(inner) = t
        .strip_prefix('"')
        .and_then(|s| s.strip_suffix('"'))
        .or_else(|| t.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
    {
        return inner.trim().to_owned();
    }
    t.to_owned()
}

fn strip_yaml_inline_comment(line: &str) -> &str {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while let Some(&(byte_idx, ch)) = chars.get(i) {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' && i + 1 < chars.len() {
                i += 2;
                continue;
            }
            if ch == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            i += 1;
            continue;
        }
        if ch == '#' && (i == 0 || chars.get(i - 1).is_some_and(|&(_, p)| p.is_whitespace())) {
            return line.get(..byte_idx).unwrap_or(line);
        }
        i += 1;
    }
    line
}

pub(super) fn parse_pnpm_workspace_packages(raw: &str) -> Vec<String> {
    let s = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let mut found = Vec::new();
    let mut in_pkgs = false;

    for raw_line in s.lines() {
        let line = strip_yaml_inline_comment(raw_line);
        if !in_pkgs {
            let Some(caps) = PNPM_PACKAGES_TOP_RE.as_ref().and_then(|r| r.captures(line)) else {
                continue;
            };
            let inline = caps.get(1).map_or("", |m| m.as_str()).trim();
            if let Some(rest) = inline.strip_prefix('[') {
                let inner = rest
                    .find(']')
                    .map_or(rest, |idx| rest.get(..idx).unwrap_or(rest));
                for item in inner.split(',') {
                    let val = unquote_yaml_scalar(item);
                    if !val.is_empty() {
                        found.push(val);
                    }
                }
                break;
            }
            in_pkgs = true;
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        if let Some(caps) = YAML_SEQ_ITEM_RE.as_ref().and_then(|r| r.captures(line))
            && let Some(m) = caps.get(1)
        {
            let val = unquote_yaml_scalar(m.as_str());
            if !val.is_empty() {
                found.push(val);
            }
            continue;
        }
        if line.chars().next().is_some_and(|c| !c.is_whitespace()) {
            break;
        }
    }
    found
}

pub(super) fn sanitize_workspace_pattern(raw_pat: &str) -> Option<String> {
    let trimmed = raw_pat.trim().replace('\\', "/");
    if trimmed.is_empty()
        || trimmed.contains(['\0', '\r', '\n'])
        || trimmed.starts_with('!')
        || trimmed.starts_with('/')
    {
        return None;
    }
    let bytes = trimmed.as_bytes();
    if bytes.len() >= 2
        && bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
    {
        return None;
    }
    let mut clean = trimmed.as_str();
    while let Some(rest) = clean.strip_prefix("./") {
        clean = rest;
    }
    clean = clean.trim_end_matches('/');
    if clean.is_empty() || clean == "." || clean == ".." {
        return None;
    }
    for seg in clean.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(clean.to_owned())
}

pub(super) fn is_strictly_inside_dir(candidate_abs: &Path, root_abs: &Path) -> bool {
    let resolved = resolve_path(&candidate_abs.to_string_lossy(), None);
    let rel = relative_path(root_abs, &resolved);
    let rel_str = rel.to_string_lossy();
    let sep = std::path::MAIN_SEPARATOR;
    !rel_str.is_empty()
        && rel_str != "."
        && rel_str != ".."
        && !rel_str.starts_with(&format!("..{sep}"))
        && !rel.is_absolute()
}
