//! Bounded transcript-tail detection for consecutive native `read_file` and `edit_file` streaks.
//!
//! Runs inside the existing `PreInvocation` hook without adding any `PostToolUse` matchers in
//! `hooks.json`. Reads at most [`STREAK_TAIL_BYTES`] from the tail of `transcriptPath` (fail-open
//! on missing, symlinked, or unreadable files), skips `GENERIC` tool result lines via fast byte
//! prefiltering, and tracks a per-conversation byte-offset anchor (`<conversation>.streak`) so the
//! same streak never fires twice and later thresholds double alongside shell-search reminders.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::de::{self, Deserialize, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

use super::MAX_REMINDER_BYTES;
use crate::utils::fs_utils::{
    open_regular_file_sync, read_regular_file_nofollow_bounded, write_regular_file_nofollow,
};

const READ_STREAK_BASE: usize = 3;
const EDIT_STREAK_BASE: usize = 2;
const STREAK_TAIL_BYTES: u64 = 256 * 1024;
const FINGERPRINT_BYTES: u64 = 64;
const MAX_ANCHOR_BYTES: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreakKind {
    Read,
    Edit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StreakAnchor {
    offset: u64,
    head_hash: u64,
    tail_hash: u64,
    dev: u64,
    ino: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct DueStreak {
    pub(super) kind: StreakKind,
    pub(super) count: usize,
    pub(super) next_anchor: StreakAnchor,
}

/// Zero-allocation detector for `SYSTEM_MESSAGE` steps emitted by `agy-fast`.
#[derive(Default)]
struct AgyFastContent(bool);

impl<'de> Deserialize<'de> for AgyFastContent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct ContentVisitor;

        impl<'de> Visitor<'de> for ContentVisitor {
            type Value = AgyFastContent;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("any JSON value")
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                let trimmed = v.trim_start();
                Ok(AgyFastContent(
                    trimmed.starts_with("agy-fast:") || trimmed.starts_with("[agy-fast"),
                ))
            }

            fn visit_bool<E: de::Error>(self, _: bool) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_i64<E: de::Error>(self, _: i64) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_u64<E: de::Error>(self, _: u64) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_f64<E: de::Error>(self, _: f64) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
                Ok(AgyFastContent(false))
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                while seq.next_element::<IgnoredAny>()?.is_some() {}
                Ok(AgyFastContent(false))
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                while map.next_entry::<IgnoredAny, IgnoredAny>()?.is_some() {}
                Ok(AgyFastContent(false))
            }
        }

        deserializer.deserialize_any(ContentVisitor)
    }
}

#[derive(serde::Deserialize)]
struct TailStep<'a> {
    #[serde(rename = "type", default, borrow)]
    step_type: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    status: Option<Cow<'a, str>>,
    #[serde(default)]
    content: AgyFastContent,
    #[serde(default)]
    tool_calls: Option<Vec<TailToolCall<'a>>>,
}

#[derive(serde::Deserialize)]
struct TailToolCall<'a> {
    #[serde(default, borrow)]
    name: Option<Cow<'a, str>>,
}

const fn required_threshold(kind: StreakKind, reminders: usize) -> usize {
    let base = match kind {
        StreakKind::Read => READ_STREAK_BASE,
        StreakKind::Edit => EDIT_STREAK_BASE,
    };
    let shift = if reminders >= usize::BITS as usize {
        return usize::MAX;
    } else {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "guarded by reminders < usize::BITS"
        )]
        {
            reminders as u32
        }
    };
    match base.checked_shl(shift) {
        Some(n) => n,
        None => usize::MAX,
    }
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn file_dev_ino(meta: &std::fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        (0, 0)
    }
}

pub(super) fn transcript_path(payload: &Value) -> Option<&Path> {
    payload
        .get("transcriptPath")
        .or_else(|| payload.get("transcript_path"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(Path::new)
}

fn read_anchor(path: &Path) -> Option<StreakAnchor> {
    let raw = read_regular_file_nofollow_bounded(path, MAX_ANCHOR_BYTES, true).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let mut parts = text.split_whitespace();
    let offset = parts.next()?.parse::<u64>().ok()?;
    let head_hash = u64::from_str_radix(parts.next()?, 16).ok()?;
    let tail_hash = u64::from_str_radix(parts.next()?, 16).ok()?;
    let dev = parts.next()?.parse::<u64>().ok()?;
    let ino = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(StreakAnchor {
        offset,
        head_hash,
        tail_hash,
        dev,
        ino,
    })
}

pub(super) fn save_anchor(state_dir: Option<&Path>, conversation: &str, anchor: StreakAnchor) {
    let Some(dir) = state_dir else {
        return;
    };
    let text = format!(
        "{} {:016x} {:016x} {} {}\n",
        anchor.offset, anchor.head_hash, anchor.tail_hash, anchor.dev, anchor.ino
    );
    let _ =
        write_regular_file_nofollow(&dir.join(format!("{conversation}.streak")), text.as_bytes());
}

fn read_exact_slice(file: &mut std::fs::File, start: u64, len: u64) -> Option<Vec<u8>> {
    let need = usize::try_from(len).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; need];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn anchor_hashes(file: &mut std::fs::File, end_offset: u64) -> Option<(u64, u64)> {
    let head_len = end_offset.min(FINGERPRINT_BYTES);
    let head = read_exact_slice(file, 0, head_len)?;
    let tail_start = end_offset.saturating_sub(FINGERPRINT_BYTES);
    let tail_len = end_offset.saturating_sub(tail_start);
    let tail = if tail_start == 0 && tail_len == head_len {
        head.clone()
    } else {
        read_exact_slice(file, tail_start, tail_len)?
    };
    Some((fnv1a64(&head), fnv1a64(&tail)))
}

fn validated_min_offset(
    file: &mut std::fs::File,
    file_len: u64,
    dev: u64,
    ino: u64,
    saved: Option<StreakAnchor>,
) -> u64 {
    let Some(anchor) = saved else {
        return 0;
    };
    if anchor.dev != dev || anchor.ino != ino || anchor.offset == 0 || anchor.offset > file_len {
        return 0;
    }
    let Some((head_hash, tail_hash)) = anchor_hashes(file, anchor.offset) else {
        return 0;
    };
    if head_hash == anchor.head_hash && tail_hash == anchor.tail_hash {
        anchor.offset
    } else {
        0
    }
}

fn classify_tool_name(name: Option<&str>) -> Option<StreakKind> {
    match name? {
        "read_file" => Some(StreakKind::Read),
        "edit_file" => Some(StreakKind::Edit),
        _ => None,
    }
}

fn detect_streak_in_tail(tail: &[u8]) -> Option<(StreakKind, usize)> {
    let mut active: Option<StreakKind> = None;
    let mut count = 0usize;

    'lines: for raw_line in tail.rsplit(|&b| b == b'\n') {
        let line = raw_line.trim_ascii();
        if line.is_empty() {
            continue;
        }
        if memchr::memmem::find(line, b"PLANNER_RESPONSE").is_none()
            && memchr::memmem::find(line, b"USER_INPUT").is_none()
            && memchr::memmem::find(line, b"CHECKPOINT").is_none()
            && memchr::memmem::find(line, b"SYSTEM_MESSAGE").is_none()
        {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<TailStep<'_>>(line) else {
            continue;
        };
        match step.step_type.as_deref() {
            Some("USER_INPUT" | "CHECKPOINT") => break,
            Some("SYSTEM_MESSAGE") => {
                if step.content.0 {
                    break;
                }
            }
            Some("PLANNER_RESPONSE") => {
                if step
                    .status
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case("error"))
                {
                    break;
                }
                let calls = step.tool_calls.as_deref().unwrap_or(&[]);
                if calls.is_empty() {
                    break;
                }
                for call in calls.iter().rev() {
                    let Some(kind) = classify_tool_name(call.name.as_deref()) else {
                        break 'lines;
                    };
                    match active {
                        None => {
                            active = Some(kind);
                            count = 1;
                        }
                        Some(prev) if prev == kind => count += 1,
                        Some(_) => break 'lines,
                    }
                }
            }
            _ => {}
        }
    }

    active.map(|kind| (kind, count))
}

/// Inspects the bounded transcript tail for a due consecutive `read_file` (3+) or `edit_file` (2+)
/// streak since the last reminder anchor. Fails open (`None`) on any missing, symlinked, or
/// unreadable transcript.
pub(super) fn detect_due_streak(
    payload: &Value,
    state_dir: Option<&Path>,
    conversation: &str,
    reminders: usize,
) -> Option<DueStreak> {
    let path = transcript_path(payload)?;
    let (mut file, meta) = open_regular_file_sync(path, true).ok()?;
    let file_len = meta.len();
    if file_len == 0 {
        return None;
    }
    let (dev, ino) = file_dev_ino(&meta);
    let saved = state_dir.and_then(|dir| read_anchor(&dir.join(format!("{conversation}.streak"))));
    let min_offset = validated_min_offset(&mut file, file_len, dev, ino, saved);
    if min_offset >= file_len {
        return None;
    }

    let read_start = min_offset.max(file_len.saturating_sub(STREAK_TAIL_BYTES));
    let want = file_len.saturating_sub(read_start).min(STREAK_TAIL_BYTES);
    if want == 0 {
        return None;
    }
    file.seek(SeekFrom::Start(read_start)).ok()?;
    let mut buf = Vec::new();
    file.by_ref().take(want).read_to_end(&mut buf).ok()?;
    let actual_end = read_start.saturating_add(u64::try_from(buf.len()).unwrap_or(0));

    let slice = if read_start > min_offset {
        let first_nl = memchr::memchr(b'\n', &buf)?;
        buf.get(first_nl + 1..).unwrap_or_default()
    } else {
        buf.as_slice()
    };

    let (kind, count) = detect_streak_in_tail(slice)?;
    if count < required_threshold(kind, reminders) {
        return None;
    }

    let (head_hash, tail_hash) = anchor_hashes(&mut file, actual_end)?;
    Some(DueStreak {
        kind,
        count,
        next_anchor: StreakAnchor {
            offset: actual_end,
            head_hash,
            tail_hash,
            dev,
            ino,
        },
    })
}

pub(super) fn reminder_text(kind: StreakKind, count: usize, cli: &str, lacks_mcp: bool) -> String {
    match (kind, lacks_mcp) {
        (StreakKind::Read, true) => {
            let full = |c: &str| {
                format!(
                    "agy-fast: {count} consecutive `read_file` calls. Batch targeted symbol/outline reads in one command: `{c} slice file.rs::sym` or `{c} outline a.rs b.rs`."
                )
            };
            let text = full(cli);
            if text.len() < MAX_REMINDER_BYTES {
                return text;
            }
            let short = format!(
                "agy-fast: {count} consecutive `read_file` calls. Batch them: `{cli} slice file.rs::sym`."
            );
            if short.len() < MAX_REMINDER_BYTES {
                return short;
            }
            full("agy-fast-mcp --cli")
        }
        (StreakKind::Read, false) => {
            let full = format!(
                "agy-fast: {count} consecutive `read_file` calls. Batch targeted symbol/outline/pack reads in one `read_slices` or `quick_outline` call (no MCP? `{cli} slice`)."
            );
            if full.len() < MAX_REMINDER_BYTES {
                return full;
            }
            let short = format!(
                "agy-fast: {count} consecutive `read_file` calls. Use `read_slices` / `quick_outline` or `{cli} slice`."
            );
            if short.len() < MAX_REMINDER_BYTES {
                return short;
            }
            format!(
                "agy-fast: {count} consecutive `read_file` calls. Batch targeted symbol/outline/pack reads in `read_slices` or `quick_outline`."
            )
        }
        (StreakKind::Edit, true) => {
            let full = |c: &str| {
                format!(
                    "agy-fast: {count} consecutive `edit_file` calls. Batch multi-hunk or multi-file edits in one command: `{c} edit --path file.rs --old a --new b`."
                )
            };
            let text = full(cli);
            if text.len() < MAX_REMINDER_BYTES {
                return text;
            }
            let short = format!(
                "agy-fast: {count} consecutive `edit_file` calls. Batch them: `{cli} edit --path file.rs --old a --new b`."
            );
            if short.len() < MAX_REMINDER_BYTES {
                return short;
            }
            full("agy-fast-mcp --cli")
        }
        (StreakKind::Edit, false) => {
            let full = format!(
                "agy-fast: {count} consecutive `edit_file` calls. Batch multi-hunk or multi-file edits in one `apply_edits` call (no MCP? `{cli} edit`)."
            );
            if full.len() < MAX_REMINDER_BYTES {
                return full;
            }
            let short = format!(
                "agy-fast: {count} consecutive `edit_file` calls. Use `apply_edits` or `{cli} edit`."
            );
            if short.len() < MAX_REMINDER_BYTES {
                return short;
            }
            format!(
                "agy-fast: {count} consecutive `edit_file` calls. Batch multi-hunk or multi-file edits in one `apply_edits` call."
            )
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn planner(tools: &[&str]) -> String {
        let calls: Vec<Value> = tools
            .iter()
            .map(|name| json!({"name": name, "args": {"Path": "src/lib.rs"}}))
            .collect();
        json!({"type": "PLANNER_RESPONSE", "tool_calls": calls}).to_string()
    }

    fn generic(body: &str) -> String {
        json!({"type": "GENERIC", "content": body}).to_string()
    }

    #[test]
    fn detects_read_and_edit_streaks_and_stops_at_boundaries() {
        let three_reads = [
            json!({"type": "USER_INPUT", "content": "check files"}).to_string(),
            planner(&["read_file"]),
            generic("PLANNER_RESPONSE mentioned inside tool output"),
            planner(&["read_file"]),
            generic("ok"),
            planner(&["read_file"]),
            generic("ok"),
        ]
        .join("\n");
        assert_eq!(
            detect_streak_in_tail(three_reads.as_bytes()),
            Some((StreakKind::Read, 3))
        );

        let two_edits = [
            planner(&["read_file"]),
            planner(&["edit_file"]),
            generic("ok"),
            planner(&["edit_file"]),
            generic("ok"),
        ]
        .join("\n");
        assert_eq!(
            detect_streak_in_tail(two_edits.as_bytes()),
            Some((StreakKind::Edit, 2))
        );

        let same_turn_edits = planner(&["edit_file", "edit_file"]);
        assert_eq!(
            detect_streak_in_tail(same_turn_edits.as_bytes()),
            Some((StreakKind::Edit, 2))
        );

        // Unrelated system message does not break a streak; agy-fast system message does.
        let with_host_sys = [
            planner(&["edit_file"]),
            json!({"type": "SYSTEM_MESSAGE", "content": "Timer notification"}).to_string(),
            planner(&["edit_file"]),
        ]
        .join("\n");
        assert_eq!(
            detect_streak_in_tail(with_host_sys.as_bytes()),
            Some((StreakKind::Edit, 2))
        );

        let with_agy_sys = [
            planner(&["edit_file"]),
            json!({"type": "SYSTEM_MESSAGE", "content": "agy-fast: 2 consecutive `edit_file` calls."}).to_string(),
            planner(&["edit_file"]),
        ]
        .join("\n");
        assert_eq!(
            detect_streak_in_tail(with_agy_sys.as_bytes()),
            Some((StreakKind::Edit, 1))
        );

        // USER_INPUT, CHECKPOINT, empty PLANNER_RESPONSE, ERROR, or other tool breaks the streak.
        for breaker in [
            json!({"type": "USER_INPUT", "content": "next"}).to_string(),
            json!({"type": "CHECKPOINT"}).to_string(),
            json!({"type": "PLANNER_RESPONSE", "response": "done"}).to_string(),
            json!({"type": "PLANNER_RESPONSE", "status": "ERROR", "tool_calls": [{"name": "edit_file"}]}).to_string(),
            planner(&["mcp_agy-fast_fast_read_slices"]),
        ] {
            let broken = [planner(&["edit_file"]), planner(&["edit_file"]), breaker].join("\n");
            assert_eq!(detect_streak_in_tail(broken.as_bytes()), None);
        }
    }

    #[test]
    fn anchor_deduplicates_unchanged_transcript_and_resumes_on_append()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let transcript = tmp.path().join("transcript.jsonl");
        let state_dir = tmp.path().join("state");
        std::fs::create_dir_all(&state_dir)?;
        let conv = "conv-anchor";
        let payload = json!({"transcriptPath": transcript.to_string_lossy()});

        let initial = format!(
            "{}\n{}\n{}\n",
            planner(&["read_file"]),
            planner(&["read_file"]),
            planner(&["read_file"]),
        );
        std::fs::write(&transcript, &initial)?;

        let first = detect_due_streak(&payload, Some(&state_dir), conv, 0)
            .ok_or("expected initial read streak")?;
        assert_eq!((first.kind, first.count), (StreakKind::Read, 3));
        save_anchor(Some(&state_dir), conv, first.next_anchor);

        // Unchanged file never fires twice.
        assert_eq!(detect_due_streak(&payload, Some(&state_dir), conv, 1), None);

        // Appending 5 more reads stays below the doubled threshold (6).
        let five_more = format!("{}\n", planner(&["read_file"])).repeat(5);
        std::fs::write(&transcript, format!("{initial}{five_more}"))?;
        assert_eq!(detect_due_streak(&payload, Some(&state_dir), conv, 1), None);

        // Appending the 6th read crosses the doubled threshold (6).
        let six_more = format!("{five_more}{}\n", planner(&["read_file"]));
        std::fs::write(&transcript, format!("{initial}{six_more}"))?;
        let second = detect_due_streak(&payload, Some(&state_dir), conv, 1)
            .ok_or("expected second read streak after 6 new reads")?;
        assert_eq!((second.kind, second.count), (StreakKind::Read, 6));
        Ok(())
    }

    #[test]
    fn streak_reminders_stay_compact_and_single_line_for_all_cli_lengths() {
        let long = format!("\"/{}/agy-fast-mcp\" --cli", "d".repeat(300));
        let ultra = format!("\"/{}/agy-fast-mcp\" --cli", "d".repeat(420));
        for kind in [StreakKind::Read, StreakKind::Edit] {
            for lacks_mcp in [false, true] {
                for cli in ["agy-fast-mcp --cli", long.as_str(), ultra.as_str()] {
                    let msg = reminder_text(kind, 4, cli, lacks_mcp);
                    assert!(msg.starts_with("agy-fast: "), "{msg}");
                    assert!(!msg.contains('\n'), "{msg}");
                    assert!(msg.len() < MAX_REMINDER_BYTES, "{}: {msg}", msg.len());
                    if lacks_mcp {
                        assert!(!msg.contains("read_slices"), "{msg}");
                        assert!(!msg.contains("quick_outline"), "{msg}");
                        assert!(!msg.contains("apply_edits"), "{msg}");
                    }
                }
            }
        }
    }
}
