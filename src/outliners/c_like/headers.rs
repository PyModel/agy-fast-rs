use crate::utils::utf16::{is_js_whitespace, js_trim};

use super::scan::{
    CLikeLineScan, CLikeScanState, find_c_like_block_end, is_clike_excluded_name,
    is_clike_modifier, is_cpp_op_byte, is_ident_lead_byte, is_ident_part_byte, is_space_byte,
    scan_c_like_line,
};
use super::{KW_FUNC_PREFIX_RE, MOD_RE, SIG_CONT_KW_RE, TEMPLATE_PREFIX_RE, TRAILING_WHERE_RE};

pub(super) fn strip_leading_c_like_attributes(code: &str) -> (&str, usize) {
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut pos = 0usize;

    while pos < len {
        while bytes.get(pos).copied().is_some_and(is_space_byte) {
            pos += 1;
        }
        let Some(&ch) = bytes.get(pos) else {
            break;
        };

        if ch == b'[' {
            let mut depth = 0usize;
            let mut next_pos = None;
            for k in pos..len {
                match bytes.get(k).copied() {
                    Some(b'[') => depth += 1,
                    Some(b']') => {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            next_pos = Some(k + 1);
                            break;
                        }
                    }
                    _ => {}
                }
            }
            let Some(np) = next_pos else {
                return ("", len);
            };
            pos = np;
            continue;
        }

        if ch == b'@' {
            let mut k = pos + 1;
            if !bytes.get(k).copied().is_some_and(is_ident_lead_byte) {
                break;
            }
            while bytes
                .get(k)
                .copied()
                .is_some_and(|b| is_ident_part_byte(b) || b == b'.' || b == b':')
            {
                k += 1;
            }
            let mut next_pos = k;
            while bytes.get(next_pos).copied().is_some_and(is_space_byte) {
                next_pos += 1;
            }
            if bytes.get(next_pos) == Some(&b'(') {
                let mut p_depth = 0usize;
                let mut closed = false;
                for m in next_pos..len {
                    match bytes.get(m).copied() {
                        Some(b'(') => p_depth += 1,
                        Some(b')') => {
                            p_depth = p_depth.saturating_sub(1);
                            if p_depth == 0 {
                                k = m + 1;
                                closed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if !closed {
                    return ("", len);
                }
            }
            pos = k;
            continue;
        }

        break;
    }

    (code.get(pos..).unwrap_or(""), pos)
}

pub(super) fn strip_inline_template_prefix(code: &str) -> (&str, usize, bool) {
    let Some(m) = TEMPLATE_PREFIX_RE.as_ref().and_then(|re| re.find(code)) else {
        return (code, 0, false);
    };
    let bytes = code.as_bytes();
    let mut angle = 0usize;
    let mut paren = 0usize;
    for i in (m.end().saturating_sub(1))..bytes.len() {
        match bytes.get(i).copied() {
            Some(b'(') => paren += 1,
            Some(b')') => paren = paren.saturating_sub(1),
            Some(b'<') if paren == 0 => angle += 1,
            Some(b'>') if paren == 0 => {
                angle = angle.saturating_sub(1);
                if angle == 0 {
                    return (code.get(i + 1..).unwrap_or(""), i + 1, true);
                }
            }
            _ => {}
        }
    }
    ("", bytes.len(), true)
}

/// Scan backwards from `end_idx` (exclusive) over an optional balanced `<...>`
/// generic argument list (bounded to `max_span` bytes).
fn skip_trailing_balanced_angle_backward(code: &str, end_idx: usize, max_span: usize) -> usize {
    let bytes = code.as_bytes();
    let mut p = end_idx.min(bytes.len());
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 || bytes.get(p - 1) != Some(&b'>') {
        return p;
    }
    let gt_idx = p - 1;
    let min_p = gt_idx.saturating_sub(max_span);
    let mut d = 0usize;
    for k in (min_p..=gt_idx).rev() {
        match bytes.get(k).copied() {
            Some(b'>') => d += 1,
            Some(b'<') => {
                d = d.saturating_sub(1);
                if d == 0 {
                    let mut q = k;
                    while q > 0 && bytes.get(q - 1).copied().is_some_and(is_space_byte) {
                        q -= 1;
                    }
                    return q;
                }
            }
            _ => {}
        }
    }
    gt_idx + 1
}

/// Check backwards from `end_idx` (exclusive) for a C++ `operator...` token.
fn match_cpp_operator_backward(code: &str, end_idx: usize) -> Option<(String, usize)> {
    let bytes = code.as_bytes();
    let mut p = end_idx.min(bytes.len());
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 {
        return None;
    }
    let last_idx = p - 1;
    let op_end = p;

    let op_start = if (bytes.get(last_idx) == Some(&b')')
        && last_idx > 0
        && bytes.get(last_idx - 1) == Some(&b'('))
        || (bytes.get(last_idx) == Some(&b']')
            && last_idx > 0
            && bytes.get(last_idx - 1) == Some(&b'['))
    {
        last_idx - 1
    } else if bytes.get(last_idx).copied().is_some_and(is_cpp_op_byte) {
        let min_op = last_idx.saturating_sub(4);
        let mut q = last_idx;
        while q > min_op && bytes.get(q - 1).copied().is_some_and(is_cpp_op_byte) {
            q -= 1;
        }
        q
    } else {
        return None;
    };

    let mut kw_end_excl = op_start;
    while kw_end_excl > 0
        && bytes
            .get(kw_end_excl - 1)
            .copied()
            .is_some_and(is_space_byte)
    {
        kw_end_excl -= 1;
    }
    let kw_start = kw_end_excl.checked_sub(8)?; // "operator".len() == 8
    if code.get(kw_start..kw_end_excl) != Some("operator") {
        return None;
    }
    if kw_start > 0 && !bytes.get(kw_start - 1).copied().is_some_and(is_space_byte) {
        return None;
    }

    let op_str = code.get(op_start..op_end)?;
    Some((format!("operator{op_str}"), kw_start))
}

fn is_callable_name_before_paren(code: &str, paren_idx: usize) -> bool {
    let bytes = code.as_bytes();
    let after_angle_end = skip_trailing_balanced_angle_backward(code, paren_idx, 512);
    let mut p = after_angle_end;
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_space_byte) {
        p -= 1;
    }
    if p == 0 {
        return false;
    }

    if match_cpp_operator_backward(code, p).is_some() {
        return true;
    }

    let ident_end = p;
    if !bytes
        .get(ident_end - 1)
        .copied()
        .is_some_and(is_ident_part_byte)
    {
        return false;
    }
    while p > 0 && bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
        p -= 1;
    }
    if p > 0 && bytes.get(p - 1) == Some(&b'~') {
        p -= 1;
    }
    let ident_start = p;
    let Some(&lead) = bytes.get(ident_start) else {
        return false;
    };
    if !(is_ident_lead_byte(lead) || lead == b'~') {
        return false;
    }

    let Some(word) = code.get(ident_start..ident_end) else {
        return false;
    };
    if word == "operator" {
        return false;
    }
    !is_clike_modifier(word)
}

fn has_disallowed_prefix_token(rem: &str) -> bool {
    let bytes = rem.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(b, b'=' | b';' | b'{' | b'}') {
            return true;
        }
        if (b == b'&' || b == b'|') && bytes.get(idx + 1) == Some(&b) {
            return true;
        }
    }
    false
}

pub(super) struct CallableHeader {
    pub(super) name: String,
    pub(super) open_paren_col: usize,
    pub(super) is_constructor: bool,
}

pub(super) fn match_c_like_callable_header(
    code: &str,
    in_type_scope: bool,
    current_type_name: Option<&str>,
) -> Option<CallableHeader> {
    let trimmed = code.trim_start_matches(is_js_whitespace);
    if trimmed.is_empty()
        || trimmed.starts_with('}')
        || trimmed.starts_with(';')
        || trimmed.starts_with(':')
    {
        return None;
    }

    let bytes = code.as_bytes();
    let mut angle = 0usize;
    let mut paren = 0usize;
    let mut cand_paren_col: Option<usize> = None;

    for (i, &ch) in bytes.iter().enumerate() {
        if ch == b'<' && paren == 0 {
            angle += 1;
        } else if ch == b'>' && paren == 0 && angle > 0 {
            angle -= 1;
        } else if ch == b'(' {
            if paren == 0 && angle == 0 && is_callable_name_before_paren(code, i) {
                cand_paren_col = Some(i);
                break;
            }
            paren += 1;
        } else if ch == b')' {
            paren = paren.saturating_sub(1);
        }
    }

    let cand_paren_col = cand_paren_col?;

    let mut head_end = skip_trailing_balanced_angle_backward(code, cand_paren_col, 512);
    while head_end > 0 && bytes.get(head_end - 1).copied().is_some_and(is_space_byte) {
        head_end -= 1;
    }
    if head_end == 0 {
        return None;
    }

    let (raw_name, name_start) = if let Some(op_back) = match_cpp_operator_backward(code, head_end)
    {
        op_back
    } else {
        let mut p = head_end;
        if !bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
            return None;
        }
        while p > 0 && bytes.get(p - 1).copied().is_some_and(is_ident_part_byte) {
            p -= 1;
        }
        if p > 0 && bytes.get(p - 1) == Some(&b'~') {
            p -= 1;
        }
        let mut seg_start = p;
        let &first_lead = bytes.get(seg_start)?;
        if !(is_ident_lead_byte(first_lead) || first_lead == b'~') {
            return None;
        }
        if first_lead == b'~'
            && (seg_start + 1 >= head_end
                || !bytes
                    .get(seg_start + 1)
                    .copied()
                    .is_some_and(is_ident_lead_byte))
        {
            return None;
        }

        let mut qual_segments: Vec<&str> = vec![code.get(seg_start..head_end)?];
        while seg_start >= 2
            && bytes.get(seg_start - 1) == Some(&b':')
            && bytes.get(seg_start - 2) == Some(&b':')
        {
            let q_end = skip_trailing_balanced_angle_backward(code, seg_start - 2, 512);
            let mut q = q_end;
            if q == 0 || !bytes.get(q - 1).copied().is_some_and(is_ident_part_byte) {
                break;
            }
            while q > 0 && bytes.get(q - 1).copied().is_some_and(is_ident_part_byte) {
                q -= 1;
            }
            let q_start = q;
            if !bytes.get(q_start).copied().is_some_and(is_ident_lead_byte) {
                break;
            }
            if let Some(seg) = code.get(q_start..q_end) {
                qual_segments.push(seg);
            }
            seg_start = q_start;
        }
        qual_segments.reverse();
        (qual_segments.join("::"), seg_start)
    };

    let parts: Vec<&str> = raw_name.split("::").collect();
    let short_name = parts.last().copied().unwrap_or("").trim_start_matches('~');
    if is_clike_excluded_name(&raw_name) || is_clike_excluded_name(short_name) {
        return None;
    }

    let mut rem = js_trim(code.get(..name_start).unwrap_or(""));
    while !rem.is_empty() {
        let (rest_attr, offset) = strip_leading_c_like_attributes(rem);
        if offset > 0 {
            rem = rest_attr.trim_start_matches(is_js_whitespace);
            continue;
        }
        if let Some(caps) = MOD_RE.as_ref().and_then(|re| re.captures(rem))
            && let Some(full) = caps.get(0)
            && let Some(mod_word) = caps.get(1)
            && is_clike_modifier(mod_word.as_str())
        {
            rem = rem
                .get(full.end()..)
                .unwrap_or("")
                .trim_start_matches(is_js_whitespace);
            continue;
        }
        break;
    }

    let is_destructor = raw_name.starts_with('~') || raw_name.contains("::~");
    let is_qualified_ctor =
        !is_destructor && parts.len() >= 2 && parts.last() == parts.get(parts.len() - 2);
    let is_in_class_ctor =
        !is_destructor && in_type_scope && current_type_name == Some(raw_name.as_str());

    if rem.is_empty() {
        if !is_destructor && !is_qualified_ctor && !is_in_class_ctor {
            return None;
        }
    } else {
        if has_disallowed_prefix_token(rem) {
            return None;
        }
        if !rem
            .bytes()
            .any(|b| b.is_ascii_alphabetic() || b == b'_' || b == b')')
        {
            return None;
        }
        if is_clike_excluded_name(rem) {
            return None;
        }
    }

    Some(CallableHeader {
        name: raw_name,
        open_paren_col: cand_paren_col,
        is_constructor: rem.is_empty() && (is_qualified_ctor || is_in_class_ctor),
    })
}

/// Match Kotlin `fun` and Swift `func` headers.
pub(super) fn match_c_like_kw_func_header(code: &str) -> Option<(String, usize)> {
    let m = KW_FUNC_PREFIX_RE.as_ref().and_then(|re| re.find(code))?;
    let bytes = code.as_bytes();
    let len = bytes.len();
    let mut pos = m.end();

    // Skip optional Kotlin leading generic type parameters: `fun <T : Any> identity(...)`
    if bytes.get(pos) == Some(&b'<') {
        let mut angle = 0usize;
        let max_end = len.min(pos.saturating_add(512));
        let mut next_pos = None;
        for k in pos..max_end {
            match bytes.get(k).copied() {
                Some(b'<') => angle += 1,
                Some(b'>') => {
                    angle = angle.saturating_sub(1);
                    if angle == 0 {
                        next_pos = Some(k + 1);
                        break;
                    }
                }
                _ => {}
            }
        }
        pos = next_pos?;
        while bytes.get(pos).copied().is_some_and(is_space_byte) {
            pos += 1;
        }
    }

    if !bytes.get(pos).copied().is_some_and(is_ident_lead_byte) {
        return None;
    }
    let first_start = pos;
    while bytes.get(pos).copied().is_some_and(is_ident_part_byte) {
        pos += 1;
    }
    let mut name = code.get(first_start..pos)?.to_owned();

    // Handle Kotlin extension receiver `fun Receiver<T>.methodName(...)`
    let mut probe = pos;
    if bytes.get(probe) == Some(&b'<') {
        let mut angle = 0usize;
        let max_end = len.min(probe.saturating_add(256));
        for k in probe..max_end {
            match bytes.get(k).copied() {
                Some(b'<') => angle += 1,
                Some(b'>') => {
                    angle = angle.saturating_sub(1);
                    if angle == 0 {
                        probe = k + 1;
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if bytes.get(probe) == Some(&b'?') && bytes.get(probe + 1) == Some(&b'.') {
        probe += 1;
    }
    if bytes.get(probe) == Some(&b'.') {
        let ext_start = probe + 1;
        if bytes
            .get(ext_start)
            .copied()
            .is_some_and(is_ident_lead_byte)
        {
            let mut ext_end = ext_start;
            while bytes.get(ext_end).copied().is_some_and(is_ident_part_byte) {
                ext_end += 1;
            }
            if let Some(ext) = code.get(ext_start..ext_end) {
                name = format!("{name}.{ext}");
                pos = ext_end;
            }
        }
    }

    Some((name, pos))
}

pub(super) fn find_c_like_kw_func_end(
    lines: &[String],
    start_idx: usize,
    after_name_col_in_scan_code: usize,
    first_line_scan: &CLikeLineScan,
    enclosing_end_line: Option<usize>,
) -> (usize, bool) {
    let mut state = CLikeScanState::default();
    let mut seen_paren = false;
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut last_sig_line = start_idx + 1;
    let mut prev_line_continues_sig = false;
    let limit = lines
        .len()
        .min(enclosing_end_line.unwrap_or(lines.len()))
        .min(start_idx.saturating_add(20));

    for i in start_idx..limit {
        let owned_scan;
        let scan = if i == start_idx {
            first_line_scan
        } else {
            let Some(line_str) = lines.get(i) else {
                break;
            };
            owned_scan = scan_c_like_line(line_str, &mut state);
            if owned_scan.is_preprocessor {
                continue;
            }
            &owned_scan
        };

        let code = scan.code.as_str();
        let bytes = code.as_bytes();
        let code_cols = &scan.code_cols;
        let start_col = if i == start_idx {
            after_name_col_in_scan_code
        } else {
            0
        };

        if i > start_idx {
            let trimmed = js_trim(code);
            if trimmed.is_empty() {
                continue;
            }
            if seen_paren && paren_depth == 0 {
                if trimmed.starts_with('}') {
                    return (last_sig_line, false);
                }
                let is_sig_continuation = prev_line_continues_sig
                    || trimmed.starts_with('{')
                    || trimmed.starts_with("->")
                    || trimmed.starts_with(':')
                    || trimmed.starts_with('=')
                    || SIG_CONT_KW_RE
                        .as_ref()
                        .is_some_and(|re| re.is_match(trimmed));
                if !is_sig_continuation {
                    return (last_sig_line, false);
                }
            }
        }

        let mut last_non_ws: Option<u8> = None;
        for c in start_col..bytes.len() {
            let Some(&ch) = bytes.get(c) else {
                break;
            };
            let next = bytes.get(c + 1).copied();

            if !seen_paren {
                if ch == b'<' {
                    angle_depth += 1;
                } else if ch == b'>' && angle_depth > 0 {
                    angle_depth -= 1;
                } else if angle_depth == 0 && ch == b'(' {
                    seen_paren = true;
                    paren_depth = 1;
                    last_sig_line = i + 1;
                    last_non_ws = Some(b'(');
                } else if angle_depth == 0 && ch == b'{' {
                    let raw_col = code_cols.get(c).copied().unwrap_or(0);
                    let blk = find_c_like_block_end(lines, start_idx, i, raw_col);
                    return (blk.end_line, blk.has_brace);
                } else if angle_depth == 0 && ch == b'}' {
                    return (last_sig_line, false);
                } else if angle_depth == 0 && ch == b';' {
                    return (i + 1, false);
                }
                continue;
            }

            if paren_depth > 0 {
                if ch == b'(' {
                    paren_depth += 1;
                } else if ch == b')' {
                    paren_depth -= 1;
                }
                last_sig_line = i + 1;
                if !is_space_byte(ch) {
                    last_non_ws = Some(ch);
                }
                continue;
            }

            if ch == b'{' {
                let raw_col = code_cols.get(c).copied().unwrap_or(0);
                let blk = find_c_like_block_end(lines, start_idx, i, raw_col);
                return (blk.end_line, blk.has_brace);
            }
            if ch == b'}' {
                return (last_sig_line, false);
            }
            if ch == b';' {
                return (i + 1, false);
            }
            if ch == b'='
                && next != Some(b'=')
                && next != Some(b'>')
                && (c == start_col || !matches!(bytes.get(c - 1), Some(b'!' | b'=' | b'<' | b'>')))
            {
                return (i + 1, false);
            }
            if !is_space_byte(ch) {
                last_sig_line = i + 1;
                last_non_ws = Some(ch);
            }
        }

        let trimmed_line = code
            .get(start_col..)
            .unwrap_or("")
            .trim_end_matches(is_js_whitespace);
        prev_line_continues_sig = last_non_ws == Some(b':')
            || last_non_ws == Some(b',')
            || trimmed_line.ends_with("->")
            || TRAILING_WHERE_RE
                .as_ref()
                .is_some_and(|re| re.is_match(trimmed_line));
    }

    (last_sig_line, false)
}
