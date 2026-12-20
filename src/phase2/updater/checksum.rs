use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::utils::host_compat::compare_host_semver;

use super::types::{FULL_COMMIT_SHA_RE, MAX_KNOWN_TAG_COMMITS, SEMVER_RE, UpdateState};

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let c = SEMVER_RE.as_ref()?.captures(raw.trim())?;
    Some((
        c.get(1)?.as_str().parse().ok()?,
        c.get(2)?.as_str().parse().ok()?,
        c.get(3)?.as_str().parse().ok()?,
    ))
}

#[must_use]
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    match (parse_semver(a), parse_semver(b)) {
        (Some(pa), Some(pb)) => pa.cmp(&pb),
        _ => compare_host_semver(a, b),
    }
}

pub fn normalize_commit_sha(raw: Option<&str>) -> Option<String> {
    let t = raw?.trim().to_ascii_lowercase();
    FULL_COMMIT_SHA_RE.as_ref()?.is_match(&t).then_some(t)
}

fn tag_hijack_msg(tag: &str, prev: &str, obs: &str) -> String {
    format!(
        "Security check failed: release tag '{tag}' moved from previously observed commit {} to {} (possible tag hijack or force re-tag). Refusing update; inspect the repository before taking action.",
        prev.get(..12).unwrap_or(prev),
        obs.get(..12).unwrap_or(obs),
    )
}

pub fn detect_tag_hijack(
    prev_state: &UpdateState,
    tag: &str,
    obs_sha: Option<&str>,
    obs_tag_sha: Option<&str>,
) -> Option<String> {
    let Some(norm_obs) = normalize_commit_sha(obs_sha) else {
        if let Some((a, b, c)) = parse_semver(tag) {
            let t = tag.trim();
            let ver = format!("{a}.{b}.{c}");
            let known = prev_state
                .known_tag_commits
                .as_ref()
                .and_then(|m| normalize_commit_sha(m.get(t).map(String::as_str)))
                .is_some()
                || (prev_state.latest_ref.as_deref() == Some(t)
                    && prev_state.last_applied_version.as_deref() == Some(ver.as_str())
                    && normalize_commit_sha(prev_state.last_applied_commit.as_deref()).is_some())
                || (prev_state.available_ref.as_deref() == Some(t)
                    && normalize_commit_sha(prev_state.available_commit.as_deref()).is_some());
            if known {
                return Some(format!(
                    "Security check failed: could not verify commit SHA for previously observed release tag '{t}'. Refusing update."
                ));
            }
        }
        return None;
    };
    let (a, b, c) = parse_semver(tag)?;
    let (t, ver) = (tag.trim(), format!("{a}.{b}.{c}"));
    if let Some(rec) = prev_state
        .known_tag_commits
        .as_ref()
        .and_then(|m| normalize_commit_sha(m.get(t).map(String::as_str)))
    {
        return (rec != norm_obs).then(|| tag_hijack_msg(t, &rec, &norm_obs));
    }
    let from_app = (prev_state.latest_ref.as_deref() == Some(t)
        && prev_state.last_applied_version.as_deref() == Some(ver.as_str()))
    .then(|| normalize_commit_sha(prev_state.last_applied_commit.as_deref()))
    .flatten();
    let from_av = (prev_state.available_ref.as_deref() == Some(t))
        .then(|| normalize_commit_sha(prev_state.available_commit.as_deref()))
        .flatten();
    let prev = from_app.or(from_av)?;
    if prev == norm_obs || normalize_commit_sha(obs_tag_sha).is_some_and(|x| prev == x) {
        return None;
    }
    Some(tag_hijack_msg(t, &prev, &norm_obs))
}

pub(crate) fn merge_known_tag_commits(
    existing: Option<&BTreeMap<String, String>>,
    tag: &str,
    commit_sha: Option<&str>,
) -> Option<BTreeMap<String, String>> {
    let Some(norm_sha) = normalize_commit_sha(commit_sha) else {
        return existing.cloned();
    };
    if parse_semver(tag).is_none() {
        return existing.cloned();
    }
    let mut next: BTreeMap<String, String> = existing
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| {
            parse_semver(k)?;
            Some((k.clone(), normalize_commit_sha(Some(v.as_str()))?))
        })
        .collect();
    next.insert(tag.trim().into(), norm_sha);
    if next.len() > MAX_KNOWN_TAG_COMMITS {
        let mut keys: Vec<String> = next.keys().cloned().collect();
        keys.sort_by(|a, b| compare_semver(a, b));
        let keep: BTreeSet<String> = keys
            .into_iter()
            .skip(next.len() - MAX_KNOWN_TAG_COMMITS)
            .collect();
        next.retain(|k, _| keep.contains(k));
    }
    Some(next)
}

pub fn parse_archive_checksums(text: &str) -> Result<BTreeMap<String, String>, String> {
    let mut entries = BTreeMap::new();
    for (idx, raw) in text
        .strip_prefix('\u{feff}')
        .unwrap_or(text)
        .lines()
        .enumerate()
    {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some(dig) = line.split_whitespace().next() else {
            continue;
        };
        if dig.len() != 64 || !dig.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(format!(
                "Invalid SHA-256 digest on checksum line {}",
                idx + 1
            ));
        }
        let rest = line
            .get(dig.len()..)
            .unwrap_or("")
            .trim_start_matches([' ', '\t']);
        let name = rest.strip_prefix('*').unwrap_or(rest).trim();
        let name = name.strip_prefix("./").unwrap_or(name);
        if name.is_empty() || name.contains(['/', '\\', '\0']) {
            return Err(format!(
                "Invalid archive filename on checksum line {}",
                idx + 1
            ));
        }
        let lower = dig.to_ascii_lowercase();
        if entries.get(name).is_some_and(|p| p != &lower) {
            return Err(format!("Conflicting SHA-256 entries for archive '{name}'"));
        }
        entries.insert(name.into(), lower);
    }
    Ok(entries)
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b.iter())
            .fold(0u8, |acc, (&x, &y)| acc | (x ^ y))
            == 0
}
