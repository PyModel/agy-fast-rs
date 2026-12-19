//! Port of `src/utils/symbol-shorthand.ts` (mirrors gated `symbol-shorthand-rs`).

use std::path::Path;

use crate::utils::utf16::js_trim;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SymbolShorthandSpec {
    pub file_path: String,
    pub names_part: String,
}

#[must_use]
pub fn split_symbol_shorthand_spec(raw: &str) -> Option<SymbolShorthandSpec> {
    let trimmed = js_trim(raw);
    if trimmed.is_empty() {
        return None;
    }

    let (split_at, sep_len) = if let Some(sep_idx) = trimmed.find("::") {
        let prefix = trimmed.get(..sep_idx).unwrap_or("");
        let hash_before_sep = prefix.rfind('#');
        let last_slash_before_sep = prefix.rfind(['/', '\\']);
        if let Some(h) = hash_before_sep {
            let after_slash = last_slash_before_sep.is_none_or(|s| h > s);
            if after_slash {
                let between = js_trim(trimmed.get(h + 1..sep_idx).unwrap_or(""));
                let base_start = last_slash_before_sep.map_or(0, |s| s + 1);
                let base_before_hash = trimmed.get(base_start..h).unwrap_or("");
                let between_starts_like_ident = between
                    .bytes()
                    .next()
                    .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_' || b == b'$');
                if between_starts_like_ident
                    && (!between.contains('.') || base_before_hash.contains('.'))
                {
                    (Some(h), 1)
                } else {
                    (Some(sep_idx), 2)
                }
            } else {
                (Some(sep_idx), 2)
            }
        } else {
            (Some(sep_idx), 2)
        }
    } else {
        let after_slash = trimmed.rfind(['/', '\\']).map_or(0, |s| s + 1);
        let tail = trimmed.get(after_slash..).unwrap_or("");
        let mut first_after_slash = None;
        let mut first_with_extension = None;
        for (rel, _) in tail.match_indices('#') {
            if rel == 0 {
                continue;
            }
            let pos = after_slash + rel;
            first_after_slash.get_or_insert(pos);
            if Path::new(trimmed.get(..pos).unwrap_or(""))
                .extension()
                .is_some()
            {
                first_with_extension = Some(pos);
                break;
            }
        }
        (
            first_with_extension
                .or(first_after_slash)
                .or_else(|| trimmed.rfind('#')),
            1,
        )
    };

    let pos = split_at?;
    if pos == 0 {
        return None;
    }
    let file_path = js_trim(trimmed.get(..pos).unwrap_or(""));
    if file_path.is_empty() {
        return None;
    }
    let names_part = trimmed.get(pos + sep_len..).unwrap_or("");
    Some(SymbolShorthandSpec {
        file_path: file_path.to_string(),
        names_part: names_part.to_string(),
    })
}
