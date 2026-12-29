//! One message when the context of a session gets large.
//!
//! Each turn sends the whole context again, and `agy` compacts by itself only close to the limit of
//! the model: at about 507k tokens on 435 measured checkpoints. No hook can start a compaction, so
//! the message asks the model to pass the advice on to the person who can.

use std::borrow::Cow;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use crate::utils::fs_utils::{
    open_regular_file_sync, read_regular_file_nofollow_bounded, write_regular_file_nofollow,
};

/// Context size at which the message is due.
const NOTICE_TOKENS: u64 = 180_000;
/// A later context below this size was compacted, so the message can be due again.
const REARM_TOKENS: u64 = 100_000;
/// In 620 sessions, the last turn with token counts was at most 82 KB from the end.
const TAIL_BYTES: u64 = 256 * 1024;
/// The largest of 619 measured transcripts had 28 MB.
const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;
/// Leading and trailing bytes hashed to validate an incremental scan offset without re-reading.
const TAIL_VERIFY_BYTES: u64 = 64;
const MAX_CURSOR_BYTES: u64 = 256;

pub(super) const NOTICED: u8 = b'c';
pub(super) const REARMED: u8 = b'k';

/// What the context size means for a conversation with these markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Notify(u64),
    Rearm,
    Nothing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: u128,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ScanCursor {
    offset: u64,
    seen: u8,
    head_hash: u64,
    tail_hash: u64,
    stamp: FileStamp,
}

fn file_stamp(meta: &std::fs::Metadata) -> FileStamp {
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos());
    FileStamp {
        dev,
        ino,
        size: meta.len(),
        mtime_ns,
    }
}

pub(super) fn step(markers: &[u8], tokens: Option<u64>) -> Step {
    let noticed = markers
        .iter()
        .rev()
        .find(|m| matches!(**m, NOTICED | REARMED))
        == Some(&NOTICED);
    match tokens {
        Some(n) if n >= NOTICE_TOKENS && !noticed => Step::Notify(n),
        Some(n) if n < REARM_TOKENS && noticed => Step::Rearm,
        _ => Step::Nothing,
    }
}

pub(super) fn text(tokens: u64) -> String {
    format!(
        "agy-fast: the context holds about {}k tokens, and every turn sends all of it again. If a person reads your next message, suggest `/compact` in it. Read only the line ranges that you need.",
        tokens / 1000
    )
}

/// The context size of the last finished turn, or `None` when it is unknown or was just compacted.
pub(super) fn tokens(payload: &Value) -> Option<u64> {
    let path = payload.get("transcriptPath").and_then(Value::as_str)?;
    tokens_in_tail(&read_tail(Path::new(path))?)
}

/// Whether the transcript holds a second user message. Most sessions with one message are one-shot
/// runs: their answer can go to a program, and nobody is there to compact the session.
///
/// When `cursor_path` is provided, persists the last complete-line scan offset, seen count, and
/// trailing fingerprint so repeated `PreInvocation` calls scan only newly appended bytes.
pub(super) fn user_came_back(payload: &Value, cursor_path: Option<&Path>) -> bool {
    payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .and_then(|path| open_regular_file_sync(Path::new(path), true).ok())
        .is_some_and(|(file, meta)| {
            scan_user_messages(file, meta.len(), file_stamp(&meta), cursor_path)
        })
}

#[derive(Deserialize)]
struct StepType<'a> {
    #[serde(rename = "type", borrow)]
    name: Cow<'a, str>,
}

fn is_user_input_line(line: &[u8]) -> bool {
    memchr::memmem::find(line, b"USER_INPUT").is_some()
        && serde_json::from_slice::<StepType>(line).is_ok_and(|step| step.name == "USER_INPUT")
}

fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn append_tail(buf: &mut Vec<u8>, chunk: &[u8]) {
    let keep = usize::try_from(TAIL_VERIFY_BYTES).unwrap_or(64);
    if chunk.len() >= keep {
        buf.clear();
        if let Some(slice) = chunk.get(chunk.len() - keep..) {
            buf.extend_from_slice(slice);
        }
        return;
    }
    let total = buf.len() + chunk.len();
    if total > keep {
        buf.drain(..total - keep);
    }
    buf.extend_from_slice(chunk);
}

fn append_head(buf: &mut Vec<u8>, chunk: &[u8]) {
    let keep = usize::try_from(TAIL_VERIFY_BYTES).unwrap_or(64);
    if buf.len() >= keep {
        return;
    }
    let need = keep - buf.len();
    let take = need.min(chunk.len());
    if let Some(slice) = chunk.get(..take) {
        buf.extend_from_slice(slice);
    }
}

fn read_cursor(path: &Path) -> Option<ScanCursor> {
    let raw = read_regular_file_nofollow_bounded(path, MAX_CURSOR_BYTES, true).ok()?;
    let text = std::str::from_utf8(&raw).ok()?;
    let mut parts = text.split_whitespace();
    let offset = parts.next()?.parse::<u64>().ok()?;
    let seen = parts.next()?.parse::<u8>().ok()?;
    let head_hash = u64::from_str_radix(parts.next()?, 16).ok()?;
    let tail_hash = u64::from_str_radix(parts.next()?, 16).ok()?;
    let dev = parts.next()?.parse::<u64>().ok()?;
    let ino = parts.next()?.parse::<u64>().ok()?;
    let size = parts.next()?.parse::<u64>().ok()?;
    let mtime_ns = parts.next()?.parse::<u128>().ok()?;
    if parts.next().is_some() || seen > 2 || offset > MAX_SCAN_BYTES || offset > size {
        return None;
    }
    Some(ScanCursor {
        offset,
        seen,
        head_hash,
        tail_hash,
        stamp: FileStamp {
            dev,
            ino,
            size,
            mtime_ns,
        },
    })
}

fn write_cursor(path: &Path, cursor: ScanCursor) {
    let text = format!(
        "{} {} {:016x} {:016x} {} {} {} {}\n",
        cursor.offset,
        cursor.seen,
        cursor.head_hash,
        cursor.tail_hash,
        cursor.stamp.dev,
        cursor.stamp.ino,
        cursor.stamp.size,
        cursor.stamp.mtime_ns,
    );
    let _ = write_regular_file_nofollow(path, text.as_bytes());
}

fn resume_if_valid(
    file: &mut std::fs::File,
    file_len: u64,
    stamp: FileStamp,
    saved: ScanCursor,
) -> Option<(Vec<u8>, Vec<u8>)> {
    // Reject cursors from a replaced file (different Unix dev/ino), any truncation below the
    // previously observed length, or a same-length in-place rewrite whose mtime changed.
    if saved.stamp.dev != stamp.dev || saved.stamp.ino != stamp.ino {
        return None;
    }
    if file_len < saved.stamp.size || saved.offset > file_len || saved.offset > MAX_SCAN_BYTES {
        return None;
    }
    if file_len == saved.stamp.size && saved.stamp.mtime_ns != stamp.mtime_ns {
        return None;
    }
    if saved.offset == 0 {
        return (saved.seen == 0
            && saved.head_hash == fnv1a64(&[])
            && saved.tail_hash == fnv1a64(&[]))
        .then_some((Vec::new(), Vec::new()));
    }
    let head_need = usize::try_from(saved.offset.min(TAIL_VERIFY_BYTES)).ok()?;
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut head_buf = vec![0u8; head_need];
    file.read_exact(&mut head_buf).ok()?;
    if fnv1a64(&head_buf) != saved.head_hash {
        return None;
    }
    let tail_start = saved.offset.saturating_sub(TAIL_VERIFY_BYTES);
    let tail_need = usize::try_from(saved.offset - tail_start).ok()?;
    file.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail_buf = vec![0u8; tail_need];
    file.read_exact(&mut tail_buf).ok()?;
    if tail_buf.last() != Some(&b'\n') || fnv1a64(&tail_buf) != saved.tail_hash {
        return None;
    }
    Some((head_buf, tail_buf))
}

fn scan_user_messages(
    mut file: std::fs::File,
    file_len: u64,
    stamp: FileStamp,
    cursor_path: Option<&Path>,
) -> bool {
    let saved = cursor_path.and_then(read_cursor);
    let (mut offset, mut seen, mut head_buf, mut tail_buf, prev_cursor) = if let Some(c) = saved
        && let Some((hbuf, tbuf)) = resume_if_valid(&mut file, file_len, stamp, c)
    {
        if c.seen >= 2 {
            return true;
        }
        if file_len == c.offset {
            return false;
        }
        (c.offset, c.seen, hbuf, tbuf, Some(c))
    } else {
        if file.seek(SeekFrom::Start(0)).is_err() {
            return false;
        }
        (0u64, 0u8, Vec::new(), Vec::new(), None)
    };

    let remaining_limit = MAX_SCAN_BYTES.saturating_sub(offset);
    let mut reader = BufReader::new(file.take(remaining_limit));
    let mut line = Vec::new();
    let mut found_two = seen >= 2;
    while reader.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        let complete = line.ends_with(b"\n");
        let is_user = is_user_input_line(&line);
        if complete {
            offset = offset.saturating_add(u64::try_from(line.len()).unwrap_or(0));
            append_head(&mut head_buf, &line);
            append_tail(&mut tail_buf, &line);
            if is_user {
                seen = seen.saturating_add(1).min(2);
                if seen >= 2 {
                    found_two = true;
                    break;
                }
            }
        } else if is_user && seen.saturating_add(1) >= 2 {
            found_two = true;
            break;
        }
        line.clear();
    }

    if let Some(cp) = cursor_path {
        let mut next_stamp = stamp;
        next_stamp.size = next_stamp.size.max(offset);
        let next = ScanCursor {
            offset,
            seen,
            head_hash: fnv1a64(&head_buf),
            tail_hash: fnv1a64(&tail_buf),
            stamp: next_stamp,
        };
        if prev_cursor != Some(next) {
            write_cursor(cp, next);
        }
    }
    found_two
}

#[cfg(test)]
fn has_two_user_messages(mut transcript: impl BufRead) -> bool {
    let (mut line, mut seen) = (Vec::new(), 0);
    while transcript.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        // The search is fast, and only few lines are left to parse.
        if is_user_input_line(&line) {
            seen += 1;
            if seen == 2 {
                return true;
            }
        }
        line.clear();
    }
    false
}

fn read_tail(path: &Path) -> Option<Vec<u8>> {
    let (mut file, meta) = open_regular_file_sync(path, true).ok()?;
    let start = meta.len().saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut tail = Vec::new();
    file.take(TAIL_BYTES).read_to_end(&mut tail).ok()?;
    Some(tail)
}

fn tokens_in_tail(tail: &[u8]) -> Option<u64> {
    // A cut first line is not valid JSON, so it is skipped like any other unreadable line.
    for line in tail.rsplit(|b| *b == b'\n') {
        // Tool results can be long, and they never hold the counts.
        if memchr::memmem::find(line, b"_tokens\"").is_none()
            && memchr::memmem::find(line, b"\"CHECKPOINT\"").is_none()
        {
            continue;
        }
        let Ok(step) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        match step.get("type").and_then(Value::as_str) {
            Some("CHECKPOINT") => return None,
            Some("PLANNER_RESPONSE") => {
                let count = |key: &str| step.get(key).and_then(Value::as_u64).unwrap_or(0);
                let total = count("input_tokens").saturating_add(count("cache_read_tokens"));
                if total > 0 {
                    return Some(total);
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_notice_until_the_context_was_compacted() {
        assert_eq!(step(b"", Some(179_999)), Step::Nothing);
        assert_eq!(step(b"ss", Some(180_000)), Step::Notify(180_000));
        assert_eq!(step(b"", Some(200_000)), Step::Notify(200_000));
        assert_eq!(step(b"sscs", Some(250_000)), Step::Nothing);
        assert_eq!(step(b"c", Some(100_000)), Step::Nothing);
        assert_eq!(step(b"c", Some(99_999)), Step::Rearm);
        assert_eq!(step(b"ck", Some(99_999)), Step::Nothing);
        assert_eq!(step(b"ck", Some(200_000)), Step::Notify(200_000));
        assert_eq!(step(b"c", None), Step::Nothing);
    }

    #[test]
    fn only_steps_of_the_user_count_as_user_messages() {
        let user = r#"{"step_index":0,"type":"USER_INPUT","content":"USER_INPUT"}"#;
        let quoted = r#"{"type":"GENERIC","content":"{\"type\":\"USER_INPUT\"}"}"#;
        let nested = r#"{"type":"GENERIC","args":{"type":"USER_INPUT"}}"#;
        let one = format!("{user}\n{quoted}\n{nested}\nUSER_INPUT\n");
        assert!(!has_two_user_messages(one.as_bytes()));
        assert!(has_two_user_messages(format!("{one}{user}").as_bytes()));
        assert!(!has_two_user_messages(&b""[..]));
    }

    #[test]
    fn incremental_cursor_resumes_and_invalidates_on_rewrite()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let transcript = tmp.path().join("transcript.jsonl");
        let cursor = tmp.path().join("conv.ctx");
        let user = r#"{"type":"USER_INPUT","content":"hello"}"#;
        let generic = r#"{"type":"GENERIC","content":"tool result"}"#;
        let payload = serde_json::json!({"transcriptPath": transcript.to_string_lossy()});

        // Initial 1-user transcript writes cursor at complete-line boundary.
        std::fs::write(&transcript, format!("{user}\n{generic}\n"))?;
        assert!(!user_came_back(&payload, Some(&cursor)));
        let first = read_cursor(&cursor).ok_or("expected saved cursor")?;
        assert_eq!(first.seen, 1);
        assert_eq!(
            first.offset,
            u64::try_from(format!("{user}\n{generic}\n").len()).unwrap_or(0)
        );

        // Unchanged transcript stays false and leaves cursor intact.
        assert!(!user_came_back(&payload, Some(&cursor)));
        assert_eq!(read_cursor(&cursor), Some(first));

        // Unterminated trailing line does not advance saved offset.
        std::fs::write(
            &transcript,
            format!("{user}\n{generic}\n{{\"type\":\"GENERIC\""),
        )?;
        assert!(!user_came_back(&payload, Some(&cursor)));
        assert_eq!(
            read_cursor(&cursor).map(|c| (c.offset, c.seen)),
            Some((first.offset, first.seen))
        );

        // Appending a second complete USER_INPUT flips true and persists seen=2.
        std::fs::write(&transcript, format!("{user}\n{generic}\n{user}\n"))?;
        assert!(user_came_back(&payload, Some(&cursor)));
        let second = read_cursor(&cursor).ok_or("expected updated cursor")?;
        assert_eq!(second.seen, 2);

        // Rewriting the file with different bytes invalidates the old cursor cleanly.
        std::fs::write(
            &transcript,
            format!("{generic}\n{generic}\n{generic}\n{generic}\n{generic}\n{generic}\n"),
        )?;
        assert!(!user_came_back(&payload, Some(&cursor)));
        let reset = read_cursor(&cursor).ok_or("expected reset cursor")?;
        assert_eq!(reset.seen, 0);

        // Same-length rewrite before the final 64 bytes (even with identical tail) must
        // invalidate the cursor and discover the newly inserted USER_INPUT record.
        let long_tail = format!(
            r#"{{"type":"PLANNER_RESPONSE","input_tokens":1000,"cache_read_tokens":320000,"pad":"{}"}}"#,
            "x".repeat(80)
        );
        let rec_generic = r#"{"type":"GENERIC",   "content":"first"}"#;
        let rec_user_eq = r#"{"type":"USER_INPUT","content":"first"}"#;
        assert_eq!(rec_generic.len(), rec_user_eq.len());
        let before = format!("{rec_generic}\n{user}\n{long_tail}\n");
        let after = format!("{rec_user_eq}\n{user}\n{long_tail}\n");
        assert_eq!(before.len(), after.len());
        std::fs::write(&transcript, &before)?;
        assert!(!user_came_back(&payload, Some(&cursor)));
        std::fs::write(&transcript, &after)?;
        assert!(
            user_came_back(&payload, Some(&cursor)),
            "same-length rewrite before the trailing 64 bytes must invalidate cursor"
        );

        // Atomic replacement with identical head, tail, and file length (middle record swapped)
        // must also invalidate via Unix file identity (dev/ino).
        #[cfg(unix)]
        {
            let head_pad = format!(r#"{{"type":"USER_INPUT","content":"{}"}}"#, "a".repeat(70));
            let mid_generic = r#"{"type":"GENERIC",   "content":"middle"}"#;
            let mid_user_eq = r#"{"type":"USER_INPUT","content":"middle"}"#;
            assert_eq!(mid_generic.len(), mid_user_eq.len());
            let before_mid = format!("{head_pad}\n{mid_generic}\n{long_tail}\n");
            let after_mid = format!("{head_pad}\n{mid_user_eq}\n{long_tail}\n");
            assert_eq!(before_mid.len(), after_mid.len());
            std::fs::write(&transcript, &before_mid)?;
            assert!(!user_came_back(&payload, Some(&cursor)));
            let replacement = tmp.path().join("replacement.jsonl");
            std::fs::write(&replacement, &after_mid)?;
            std::fs::rename(&replacement, &transcript)?;
            assert!(
                user_came_back(&payload, Some(&cursor)),
                "atomic file replacement with identical head/tail/length must invalidate cursor"
            );
        }
        Ok(())
    }

    #[test]
    fn the_last_turn_gives_the_size() {
        let turn = |input: u64, cached: u64| {
            format!(
                r#"{{"type":"PLANNER_RESPONSE","input_tokens":{input},"cache_read_tokens":{cached}}}"#
            )
        };
        let result = r#"{"type":"GENERIC","content":"\"input_tokens\": 9"}"#;
        let read = |lines: &[&str]| tokens_in_tail(lines.join("\n").as_bytes());
        let (old, new) = (turn(5, 100), turn(10_000, 300_000));
        assert_eq!(read(&[&old, &new, result, ""]), Some(310_000));
        assert_eq!(
            read(&[&new, r#"{"type":"CHECKPOINT"}"#, result]),
            None,
            "a compaction makes the older size wrong"
        );
        assert_eq!(read(&[&new, &turn(0, 0)]), Some(310_000));
        assert_eq!(read(&[&new[20..], result]), None, "a cut line");
        assert_eq!(read(&[]), None);
    }
}
