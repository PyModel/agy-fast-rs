use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::utils::fs_utils::read_regular_file_nofollow_bounded;
use crate::utils::host_compat::compare_host_semver;

use super::get_env;
use super::types::{
    ChecksumVerifyResult, EnvMap, FULL_COMMIT_SHA_RE, MAX_KNOWN_TAG_COMMITS, MAX_STAGED_FILE_BYTES,
    ParsedSha256Sums, SEMVER_RE, SHA256_COMMIT_RE, SHA256_HEX_RE, SHA256_LINE_RE, SHA256_TAG_RE,
    SemverTag, UPDATER_OPTIONAL_FILES, UPDATER_RUNTIME_FILES, UpdateState,
};

pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let caps = SEMVER_RE.as_ref()?.captures(raw.trim())?;
    let major = caps.get(1)?.as_str().parse::<u64>().ok()?;
    let minor = caps.get(2)?.as_str().parse::<u64>().ok()?;
    let patch = caps.get(3)?.as_str().parse::<u64>().ok()?;
    Some((major, minor, patch))
}

#[must_use]
pub fn compare_semver(a: &str, b: &str) -> Ordering {
    if let (Some(pa), Some(pb)) = (parse_semver(a), parse_semver(b)) {
        pa.cmp(&pb)
    } else {
        compare_host_semver(a, b)
    }
}

#[must_use]
pub fn pick_latest_semver_tag(ls_remote_output: &str) -> Option<SemverTag> {
    struct Candidate {
        tag: String,
        version: String,
        direct_sha: Option<String>,
        peeled_sha: Option<String>,
    }

    let mut candidates: BTreeMap<String, Candidate> = BTreeMap::new();
    for raw_line in ls_remote_output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(sha), Some(git_ref)) = (parts.next(), parts.next()) else {
            continue;
        };
        let Some(rest) = git_ref.strip_prefix("refs/tags/") else {
            continue;
        };
        let (tag, is_peeled) = match rest.strip_suffix("^{}") {
            Some(stripped) => (stripped, true),
            None => (rest, false),
        };
        let Some((maj, min, pat)) = parse_semver(tag) else {
            continue;
        };
        let version = format!("{maj}.{min}.{pat}");
        let entry = candidates
            .entry(tag.to_string())
            .or_insert_with(|| Candidate {
                tag: tag.to_string(),
                version,
                direct_sha: None,
                peeled_sha: None,
            });
        if is_peeled {
            entry.peeled_sha = Some(sha.to_string());
        } else {
            entry.direct_sha = Some(sha.to_string());
        }
    }

    let mut best: Option<SemverTag> = None;
    for cand in candidates.into_values() {
        let Some(commit_sha) = cand.peeled_sha.clone().or_else(|| cand.direct_sha.clone()) else {
            continue;
        };
        let is_newer = best
            .as_ref()
            .is_none_or(|b| compare_semver(&cand.version, &b.version) == Ordering::Greater);
        if is_newer {
            let tag_object_sha = match (&cand.peeled_sha, &cand.direct_sha) {
                (Some(p), Some(d)) if d != p => Some(d.clone()),
                _ => None,
            };
            best = Some(SemverTag {
                tag: cand.tag,
                version: cand.version,
                commit_sha,
                tag_object_sha,
            });
        }
    }
    best
}

pub fn normalize_commit_sha(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim().to_ascii_lowercase();
    if FULL_COMMIT_SHA_RE.as_ref()?.is_match(&trimmed) {
        Some(trimmed)
    } else {
        None
    }
}

pub(super) fn short_sha(sha: &str, len: usize) -> &str {
    sha.get(..len).unwrap_or(sha)
}

pub fn detect_tag_hijack(
    prev_state: &UpdateState,
    tag: &str,
    observed_commit_sha: Option<&str>,
    observed_tag_object_sha: Option<&str>,
) -> Option<String> {
    let norm_observed = normalize_commit_sha(observed_commit_sha)?;
    let (maj, min, pat) = parse_semver(tag)?;
    let trimmed_tag = tag.trim();
    let normalized_ver = format!("{maj}.{min}.{pat}");

    if let Some(map) = &prev_state.known_tag_commits
        && let Some(recorded) = normalize_commit_sha(map.get(trimmed_tag).map(String::as_str))
    {
        if recorded != norm_observed {
            return Some(format!(
                "Security check failed: release tag '{trimmed_tag}' moved from previously observed commit {} to {} (possible tag hijack or force re-tag). Refusing update; inspect the repository before taking action.",
                short_sha(&recorded, 12),
                short_sha(&norm_observed, 12),
            ));
        }
        return None;
    }

    let recorded_from_applied = if prev_state.latest_ref.as_deref() == Some(trimmed_tag)
        && prev_state.last_applied_version.as_deref() == Some(normalized_ver.as_str())
    {
        normalize_commit_sha(prev_state.last_applied_commit.as_deref())
    } else {
        None
    };
    let recorded_from_available = if prev_state.available_ref.as_deref() == Some(trimmed_tag) {
        normalize_commit_sha(prev_state.available_commit.as_deref())
    } else {
        None
    };

    let legacy_sha = recorded_from_applied.or(recorded_from_available)?;
    if legacy_sha == norm_observed {
        return None;
    }
    if let Some(norm_tag_obj) = normalize_commit_sha(observed_tag_object_sha)
        && legacy_sha == norm_tag_obj
    {
        return None;
    }

    Some(format!(
        "Security check failed: release tag '{trimmed_tag}' moved from previously observed commit {} to {} (possible tag hijack or force re-tag). Refusing update; inspect the repository before taking action.",
        short_sha(&legacy_sha, 12),
        short_sha(&norm_observed, 12),
    ))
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
    let mut next: BTreeMap<String, String> = BTreeMap::new();
    if let Some(map) = existing {
        for (k, v) in map {
            if let Some(valid) = normalize_commit_sha(Some(v.as_str()))
                && parse_semver(k).is_some()
            {
                next.insert(k.clone(), valid);
            }
        }
    }
    next.insert(tag.trim().to_string(), norm_sha);
    if next.len() > MAX_KNOWN_TAG_COMMITS {
        let mut keys: Vec<String> = next.keys().cloned().collect();
        keys.sort_by(|a, b| compare_semver(a, b));
        let keep_start = keys.len().saturating_sub(MAX_KNOWN_TAG_COMMITS);
        let keep: BTreeSet<String> = keys.into_iter().skip(keep_start).collect();
        next.retain(|k, _| keep.contains(k));
    }
    Some(next)
}

pub(super) fn is_checksums_required(env: &EnvMap) -> bool {
    let norm = get_env(env, "AGY_FAST_REQUIRE_CHECKSUMS")
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    !matches!(norm.as_str(), "0" | "false" | "no" | "off")
}

pub fn parse_sha256_sums(content: &str) -> Result<ParsedSha256Sums, String> {
    let mut entries: BTreeMap<String, String> = BTreeMap::new();
    let mut tag: Option<String> = None;
    let mut commit: Option<String> = None;
    let stripped = content.strip_prefix('\u{feff}').unwrap_or(content);

    for raw_line in stripped.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('#') {
            if let Some(caps) = SHA256_TAG_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(m) = caps.get(1)
            {
                tag = Some(m.as_str().trim().to_string());
            }
            if let Some(caps) = SHA256_COMMIT_RE.as_ref().and_then(|re| re.captures(line))
                && let Some(m) = caps.get(1)
            {
                commit = Some(m.as_str().to_ascii_lowercase());
            }
            continue;
        }
        let Some(caps) = SHA256_LINE_RE.as_ref().and_then(|re| re.captures(line)) else {
            let preview: String = line.chars().take(80).collect();
            return Err(format!("Malformed line in SHA256SUMS.txt: {preview}"));
        };
        let digest = caps
            .get(1)
            .map(|m| m.as_str().to_ascii_lowercase())
            .unwrap_or_default();
        let rel_path = caps.get(2).map(|m| m.as_str().trim()).unwrap_or_default();
        let rel_bytes = rel_path.as_bytes();
        let has_drive_letter = rel_bytes.len() >= 2
            && rel_bytes.first().is_some_and(u8::is_ascii_alphabetic)
            && rel_bytes.get(1) == Some(&b':');
        if rel_path.is_empty()
            || has_drive_letter
            || rel_path.starts_with('/')
            || rel_path.contains('\\')
            || rel_path.contains('\0')
            || rel_path
                .split('/')
                .any(|seg| seg.is_empty() || seg == "." || seg == "..")
        {
            return Err(format!(
                "Unsafe relative path in SHA256SUMS.txt: {rel_path}"
            ));
        }
        if let Some(prev) = entries.get(rel_path)
            && prev != &digest
        {
            return Err(format!("Conflicting SHA256SUMS.txt digest for {rel_path}"));
        }
        entries.insert(rel_path.to_string(), digest);
    }

    Ok(ParsedSha256Sums {
        tag,
        commit,
        entries,
    })
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn verify_staged_checksums(
    staging_dir: &Path,
    checksums_text: &str,
    expected_tag: Option<&str>,
    expected_commit_sha: Option<&str>,
) -> ChecksumVerifyResult {
    let parsed = match parse_sha256_sums(checksums_text) {
        Ok(p) => p,
        Err(reason) => {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(reason),
            };
        }
    };

    if parsed.entries.is_empty() {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some("SHA256SUMS.txt contains no file entries".to_string()),
        };
    }
    if let (Some(exp), Some(got)) = (expected_tag, parsed.tag.as_deref())
        && got != exp.trim()
    {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some(format!(
                "SHA256SUMS.txt tag mismatch: expected '{exp}', got '{got}'"
            )),
        };
    }
    if let (Some(exp), Some(got)) = (
        normalize_commit_sha(expected_commit_sha),
        parsed.commit.as_deref(),
    ) && got != exp
    {
        return ChecksumVerifyResult {
            ok: false,
            verified_count: 0,
            reason: Some(format!(
                "SHA256SUMS.txt commit mismatch: expected {}, got {}",
                short_sha(&exp, 12),
                short_sha(got, 12),
            )),
        };
    }

    for &required_rel in UPDATER_RUNTIME_FILES {
        if !parsed.entries.contains_key(required_rel) {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(format!(
                    "SHA256SUMS.txt is missing required runtime file: {required_rel}"
                )),
            };
        }
    }

    for &opt_rel in UPDATER_OPTIONAL_FILES {
        if fs::symlink_metadata(staging_dir.join(opt_rel)).is_ok()
            && !parsed.entries.contains_key(opt_rel)
        {
            return ChecksumVerifyResult {
                ok: false,
                verified_count: 0,
                reason: Some(format!(
                    "SHA256SUMS.txt is missing staged optional file: {opt_rel}"
                )),
            };
        }
    }

    let mut verified_count = 0usize;
    for (rel_path, expected_hex) in &parsed.entries {
        if !SHA256_HEX_RE
            .as_ref()
            .is_some_and(|re| re.is_match(expected_hex))
        {
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!("Invalid SHA-256 digest for {rel_path}")),
            };
        }
        let full_path = staging_dir.join(rel_path);
        let buf = match read_regular_file_nofollow_bounded(&full_path, MAX_STAGED_FILE_BYTES, false)
        {
            Ok(data) => data,
            Err(err) => {
                return ChecksumVerifyResult {
                    ok: false,
                    verified_count,
                    reason: Some(format!(
                        "SHA256SUMS.txt target unreadable in staged release: {rel_path} ({err})"
                    )),
                };
            }
        };
        let actual_bytes = Sha256::digest(&buf);
        let Ok(expected_bytes) = hex::decode(expected_hex) else {
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!("Invalid SHA-256 digest for {rel_path}")),
            };
        };
        if !constant_time_eq(&actual_bytes, &expected_bytes) {
            let actual_hex = hex::encode(actual_bytes);
            return ChecksumVerifyResult {
                ok: false,
                verified_count,
                reason: Some(format!(
                    "SHA-256 checksum mismatch for {rel_path} (expected {}, got {})",
                    short_sha(expected_hex, 12),
                    short_sha(&actual_hex, 12),
                )),
            };
        }
        verified_count += 1;
    }

    ChecksumVerifyResult {
        ok: true,
        verified_count,
        reason: None,
    }
}
