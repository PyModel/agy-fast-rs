use super::{RE_GO_RECEIVER_QUERY, RE_IMPL_FOR, RE_IMPL_REF_PREFIX, RE_IMPL_WHERE, js_trim};

fn strip_leading_angle_generics(raw: &str) -> &str {
    let trimmed = js_trim(raw);
    if !trimmed.starts_with('<') {
        return trimmed;
    }
    let mut angle = 0usize;
    for (byte_idx, ch) in trimmed.char_indices() {
        if ch == '<' {
            angle += 1;
        } else if ch == '>' {
            angle = angle.saturating_sub(1);
            if angle == 0 {
                return js_trim(trimmed.get(byte_idx + ch.len_utf8()..).unwrap_or(""));
            }
        }
    }
    trimmed
}

fn strip_trailing_angle_generics(raw: &str) -> &str {
    let trimmed = js_trim(raw);
    if let Some(lt_idx) = trimmed.find('<')
        && lt_idx > 0
    {
        js_trim(trimmed.get(..lt_idx).unwrap_or(""))
    } else {
        trimmed
    }
}

fn strip_impl_ref_and_generics(raw: &str) -> String {
    let mut s = js_trim(raw).to_string();
    if let Some(re) = RE_IMPL_REF_PREFIX.as_ref() {
        s = js_trim(&re.replace(&s, "")).to_string();
    }
    strip_trailing_angle_generics(&s).to_string()
}

pub(super) fn extract_container_names(kind: &str, raw_name: &str) -> Vec<String> {
    let mut name = js_trim(raw_name).to_string();
    let mut names: Vec<String> = Vec::new();
    let mut push_with_last_seg = |cand: String| {
        if cand.is_empty() {
            return;
        }
        let last_seg = cand
            .rsplit("::")
            .next()
            .filter(|seg| !seg.is_empty() && *seg != cand.as_str())
            .map(str::to_string);
        if !names.contains(&cand) {
            names.push(cand);
        }
        if let Some(seg) = last_seg
            && !names.contains(&seg)
        {
            names.push(seg);
        }
    };

    if kind == "impl" {
        name = strip_leading_angle_generics(&name).to_string();
        if let Some(re) = RE_IMPL_WHERE.as_ref() {
            name = js_trim(&re.replace(&name, "")).to_string();
        }
        if let Some(re) = RE_IMPL_FOR.as_ref()
            && let Some(m) = re.find(&name)
            && let Some(caps) = re.captures(&name)
            && let Some(ty_m) = caps.get(1)
        {
            let trait_part = js_trim(name.get(..m.start()).unwrap_or(""));
            let type_part = strip_impl_ref_and_generics(ty_m.as_str());
            push_with_last_seg(type_part);
            let trait_clean = strip_impl_ref_and_generics(trait_part);
            push_with_last_seg(trait_clean);
            return names;
        }
        push_with_last_seg(strip_impl_ref_and_generics(&name));
        return names;
    }
    push_with_last_seg(strip_trailing_angle_generics(&name).to_string());
    names
}

pub(super) fn is_container_symbol_kind(kind: &str) -> bool {
    matches!(
        kind,
        "class" | "interface" | "struct" | "impl" | "trait" | "mod" | "namespace" | "module"
    )
}

pub(super) fn normalize_qualified_sep(name: &str) -> String {
    name.replace("::", ".")
}

pub(super) fn normalize_symbol_query(raw: &str) -> String {
    let trimmed = js_trim(raw);
    if let Some(re) = RE_GO_RECEIVER_QUERY.as_ref()
        && let Some(caps) = re.captures(trimmed)
        && let (Some(recv), Some(method)) = (caps.get(1), caps.get(2))
    {
        return format!("{}.{}", recv.as_str(), js_trim(method.as_str()));
    }
    if let Some(rest) = trimmed.strip_prefix('*')
        && rest.contains('.')
    {
        return rest.to_string();
    }
    trimmed.to_string()
}

fn is_ascii_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

pub(super) fn contains_word_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let h_bytes = haystack.as_bytes();
    let n_bytes = needle.as_bytes();
    let lead_word = n_bytes.first().is_some_and(|&b| is_ascii_word_byte(b));
    let trail_word = n_bytes.last().is_some_and(|&b| is_ascii_word_byte(b));
    let mut start = 0usize;
    while let Some(rel) = haystack.get(start..).and_then(|s| s.find(needle)) {
        let pos = start + rel;
        let end = pos + needle.len();
        let lead_ok =
            !lead_word || pos == 0 || h_bytes.get(pos - 1).is_none_or(|&b| !is_ascii_word_byte(b));
        let trail_ok = !trail_word
            || end >= h_bytes.len()
            || h_bytes.get(end).is_none_or(|&b| !is_ascii_word_byte(b));
        if lead_ok && trail_ok {
            return true;
        }
        start = pos + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}
