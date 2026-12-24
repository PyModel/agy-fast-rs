//! Code-aware identifier tokenization shared by `batch_search` deduplication and BM25 ranking.

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharKind {
    Lower,
    Upper,
    Digit,
    Other,
}

fn classify_char(ch: char) -> CharKind {
    if ch.is_uppercase() {
        CharKind::Upper
    } else if ch.is_lowercase() {
        CharKind::Lower
    } else if ch.is_numeric() {
        CharKind::Digit
    } else {
        CharKind::Other
    }
}

fn flush_term(current: &mut String, out: &mut Vec<String>) {
    if current.is_empty() {
        return;
    }
    let token = std::mem::take(current);
    if token.chars().count() < 2 || token.chars().all(|ch| ch.is_ascii_digit()) {
        return;
    }
    out.push(token);
}

/// Lowercases and splits code identifiers into searchable terms while preserving multiplicity.
///
/// Splits `snake_case`, `camelCase`, acronym runs (`HTTPServer` -> `http`, `server`),
/// and digit transitions, dropping 1-character fragments and pure numeric literals.
#[must_use]
pub fn tokenize_code_terms(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut current = String::new();
    let mut previous: Option<CharKind> = None;

    for (idx, &ch) in chars.iter().enumerate() {
        if !ch.is_alphanumeric() {
            flush_term(&mut current, &mut out);
            previous = None;
            continue;
        }
        let kind = classify_char(ch);
        let next_is_lower = chars.get(idx + 1).is_some_and(|next| next.is_lowercase());
        let acronym_end = previous == Some(CharKind::Upper)
            && kind == CharKind::Upper
            && next_is_lower
            && !current.is_empty();
        let boundary = acronym_end
            || matches!(
                (previous, kind),
                (Some(CharKind::Lower | CharKind::Upper), CharKind::Digit)
                    | (Some(CharKind::Lower | CharKind::Digit), CharKind::Upper)
                    | (Some(CharKind::Digit), CharKind::Lower)
            );
        if boundary {
            flush_term(&mut current, &mut out);
        }
        current.extend(ch.to_lowercase());
        previous = Some(kind);
    }
    flush_term(&mut current, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::tokenize_code_terms;

    #[test]
    fn splits_camel_snake_acronyms_and_digit_transitions() {
        let terms = tokenize_code_terms("let HTTPServer2 = build_http_client(42, v2Api);");
        assert!(terms.contains(&"http".to_owned()));
        assert!(terms.contains(&"server".to_owned()));
        assert!(terms.contains(&"build".to_owned()));
        assert!(terms.contains(&"client".to_owned()));
        assert!(terms.contains(&"api".to_owned()));
        assert!(!terms.contains(&"42".to_owned()));
        assert!(!terms.contains(&"v".to_owned()));
    }
}
