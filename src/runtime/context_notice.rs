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

use crate::utils::fs_utils::open_regular_file_sync;

/// Context size at which the message is due.
const NOTICE_TOKENS: u64 = 300_000;
/// A later context below this size was compacted, so the message can be due again.
const REARM_TOKENS: u64 = 150_000;
/// In 620 sessions, the last turn with token counts was at most 82 KB from the end.
const TAIL_BYTES: u64 = 256 * 1024;
/// The largest of 619 measured transcripts had 28 MB.
const MAX_SCAN_BYTES: u64 = 64 * 1024 * 1024;

pub(super) const NOTICED: u8 = b'c';
pub(super) const REARMED: u8 = b'k';

/// What the context size means for a conversation with these markers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    Notify(u64),
    Rearm,
    Nothing,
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
pub(super) fn user_came_back(payload: &Value) -> bool {
    payload
        .get("transcriptPath")
        .and_then(Value::as_str)
        .and_then(|path| open_regular_file_sync(Path::new(path), true).ok())
        .is_some_and(|(file, _)| has_two_user_messages(BufReader::new(file.take(MAX_SCAN_BYTES))))
}

#[derive(Deserialize)]
struct StepType<'a> {
    #[serde(rename = "type", borrow)]
    name: Cow<'a, str>,
}

fn has_two_user_messages(mut transcript: impl BufRead) -> bool {
    let (mut line, mut seen) = (Vec::new(), 0);
    while transcript.read_until(b'\n', &mut line).is_ok_and(|n| n > 0) {
        // The search is fast, and only few lines are left to parse.
        if memchr::memmem::find(&line, b"USER_INPUT").is_some()
            && serde_json::from_slice::<StepType>(&line).is_ok_and(|step| step.name == "USER_INPUT")
        {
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
        assert_eq!(step(b"", Some(299_999)), Step::Nothing);
        assert_eq!(step(b"ss", Some(300_000)), Step::Notify(300_000));
        assert_eq!(step(b"sscs", Some(400_000)), Step::Nothing);
        assert_eq!(step(b"c", Some(150_000)), Step::Nothing);
        assert_eq!(step(b"c", Some(149_999)), Step::Rearm);
        assert_eq!(step(b"ck", Some(149_999)), Step::Nothing);
        assert_eq!(step(b"ck", Some(310_000)), Step::Notify(310_000));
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
