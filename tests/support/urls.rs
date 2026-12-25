pub const ALLOWED_ISSUE_ORIGIN: &str = "https://github.com/PyModel/agy-fast-rs/issues";

pub fn assert_only_allowed_https_urls(body: &str, path: &str, allowed: &[&str]) {
    let mut found = Vec::new();
    let mut rest = body;
    while let Some(idx) = rest.find("https://") {
        let candidate = &rest[idx..];
        let delimiter = rest[..idx].chars().next_back();
        let url = match delimiter {
            Some(quote @ ('"' | '\'' | '`')) => candidate.split(quote).next().unwrap_or_default(),
            _ => candidate.split_whitespace().next().unwrap_or_default(),
        };
        assert!(
            allowed.contains(&url),
            "unexpected https:// URL {url:?} in {path}; allowed: {allowed:?}"
        );
        found.push(url);
        rest = &candidate["https://".len()..];
    }
    if !allowed.is_empty() {
        assert!(
            !found.is_empty(),
            "expected pinned issue origin in {path}, found none"
        );
    }
}
