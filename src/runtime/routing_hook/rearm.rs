//! One more reminder after each compaction, for a conversation that used its first reminders.
//!
//! A compaction drops the earlier reminders from the context. `agy` appends a `CHECKPOINT` step to
//! the transcript for each one, which this module looks for after the position of the last
//! reminder. The large-context markers cannot serve here: they exist only after a notice was shown.

use std::borrow::Cow;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::anchor::TranscriptAnchor;
use super::streak::transcript_path;
use crate::utils::fs_utils::open_regular_file_sync;

/// A compaction since the last reminder.
pub(super) const COMPACTED: u8 = b'p';
/// Searches before a reminder that a compaction allows. It doubles after each such reminder that
/// no agy-fast call followed.
pub(super) const REARM_THRESHOLD: usize = 12;

const EXTENSION: &str = "compact";
/// The hook runs before every model call, so a new checkpoint is close to the end. The largest of
/// 142 measured checkpoints had 51 KB.
const TAIL_BYTES: u64 = 256 * 1024;

#[derive(Deserialize)]
struct StepType<'a> {
    #[serde(rename = "type", default, borrow)]
    name: Option<Cow<'a, str>>,
}

/// Makes the current end of the transcript the position after which a compaction counts, and
/// returns it.
pub(super) fn set_baseline(dir: &Path, conversation: &str, payload: &Value) -> Option<u64> {
    let (mut file, meta) = open_regular_file_sync(transcript_path(payload)?, true).ok()?;
    let anchor = TranscriptAnchor::at(&mut file, &meta, meta.len())?;
    anchor.save(dir, conversation, EXTENSION);
    Some(anchor.offset)
}

/// Whether the transcript has a checkpoint after the baseline. Without a baseline that fits this
/// file, an old checkpoint looks like a new one, so the current end becomes the baseline.
pub(super) fn compacted_since_baseline(dir: &Path, conversation: &str, payload: &Value) -> bool {
    let Some((mut file, meta)) =
        transcript_path(payload).and_then(|path| open_regular_file_sync(path, true).ok())
    else {
        return false;
    };
    let baseline = TranscriptAnchor::read(dir, conversation, EXTENSION)
        .filter(|anchor| anchor.is_valid_in(&mut file, &meta));
    let Some(baseline) = baseline else {
        set_baseline(dir, conversation, payload);
        return false;
    };
    let start = baseline.offset.max(meta.len().saturating_sub(TAIL_BYTES));
    let mut tail = Vec::new();
    file.seek(SeekFrom::Start(start)).is_ok()
        && file.take(TAIL_BYTES).read_to_end(&mut tail).is_ok()
        && has_checkpoint(&tail)
}

fn has_checkpoint(tail: &[u8]) -> bool {
    // A cut first line is not valid JSON, so it is skipped like any other unreadable line.
    tail.split(|&b| b == b'\n').any(|line| {
        memchr::memmem::find(line, b"CHECKPOINT").is_some()
            && serde_json::from_slice::<StepType>(line)
                .is_ok_and(|step| step.name.as_deref() == Some("CHECKPOINT"))
    })
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const CONV: &str = "conv";
    const CHECKPOINT: &str = "{\"type\":\"CHECKPOINT\",\"content\":\"# Resuming\"}\n";

    #[test]
    fn only_a_checkpoint_step_counts() {
        assert!(has_checkpoint(CHECKPOINT.as_bytes()));
        for other in [
            r#"{"type":"GENERIC","content":"{\"type\":\"CHECKPOINT\"}"}"#,
            r#"{"type":"GENERIC","args":{"type":"CHECKPOINT"}}"#,
            r#"{"type":"CHECKPOINT","content":"cut"#,
            "CHECKPOINT",
            "",
        ] {
            assert!(!has_checkpoint(other.as_bytes()), "{other}");
        }
    }

    #[test]
    fn a_checkpoint_counts_only_after_a_baseline_in_the_same_file()
    -> Result<(), Box<dyn std::error::Error>> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let path = dir.join("transcript.jsonl");
        let payload = json!({"transcriptPath": path});
        let compacted = || compacted_since_baseline(dir, CONV, &payload);
        assert!(!compacted(), "no transcript");

        // A session that reached its limit before this version has no baseline.
        let old = format!("{{\"type\":\"USER_INPUT\"}}\n{CHECKPOINT}");
        std::fs::write(&path, &old)?;
        assert!(!compacted(), "the old checkpoint must not count");
        assert!(!compacted());

        let grown = format!("{old}{{\"type\":\"GENERIC\"}}\n{CHECKPOINT}");
        std::fs::write(&path, &grown)?;
        assert!(compacted());
        assert!(set_baseline(dir, CONV, &payload).is_some());
        assert!(!compacted(), "each checkpoint counts once");

        // First shorter, then longer with other bytes: neither is the file of the baseline.
        std::fs::write(&path, CHECKPOINT)?;
        assert!(!compacted());
        std::fs::write(&path, format!("{{\"type\":\"GENERIC\"}}\n{old}{grown}"))?;
        assert!(!compacted());

        // A checkpoint at the end is found when more was appended than one read holds.
        let far = format!(
            "{{\"type\":\"GENERIC\",\"content\":\"{}\"}}\n",
            "x".repeat(300_000)
        );
        let now = std::fs::read_to_string(&path)?;
        std::fs::write(&path, format!("{now}{far}{CHECKPOINT}"))?;
        assert!(compacted());
        Ok(())
    }
}
