//! One more reminder after each compaction, for a conversation that used its first reminders.
//! Only a trial build gives it, until the trial shows that it helps (`trial`).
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
/// The transcript of an unused compaction is gone, so that compaction allows nothing.
pub(super) const RESTARTED: u8 = b'q';
/// Searches before a reminder that a compaction allows. It doubles after each such reminder that
/// no agy-fast call followed.
pub(super) const REARM_THRESHOLD: usize = 12;

const EXTENSION: &str = "compact";
/// The hook runs before every model call, so a new checkpoint is close to the end. The largest of
/// 142 measured checkpoints had 51 KB.
const TAIL_BYTES: u64 = 256 * 1024;

/// What the transcript shows since the baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Change {
    None,
    Compacted,
    /// The transcript is missing, or it is not the file of the baseline. An old checkpoint would
    /// look like a new one, so the current end has to become the baseline.
    Restarted,
}

#[derive(Deserialize)]
struct StepType<'a> {
    #[serde(rename = "type", default, borrow)]
    name: Option<Cow<'a, str>>,
}

/// Makes the current end of the transcript the position after which a compaction counts, and
/// returns it. `None` when it could not be saved: then an old checkpoint still counts.
pub(super) fn set_baseline(
    dir: &Path,
    conversation: &str,
    payload: &Value,
) -> Option<TranscriptAnchor> {
    let (mut file, meta) = open_regular_file_sync(transcript_path(payload)?, true).ok()?;
    let anchor = TranscriptAnchor::at(&mut file, &meta, meta.len())?;
    anchor.save(dir, conversation, EXTENSION).then_some(anchor)
}

pub(super) fn change_since_baseline(dir: &Path, conversation: &str, payload: &Value) -> Change {
    let Some((mut file, meta)) =
        transcript_path(payload).and_then(|path| open_regular_file_sync(path, true).ok())
    else {
        return Change::Restarted;
    };
    let baseline = TranscriptAnchor::read(dir, conversation, EXTENSION)
        .filter(|anchor| anchor.is_valid_in(&mut file, &meta));
    let Some(baseline) = baseline else {
        return Change::Restarted;
    };
    let start = baseline.offset.max(meta.len().saturating_sub(TAIL_BYTES));
    let mut tail = Vec::new();
    let read = file.seek(SeekFrom::Start(start)).is_ok()
        && file.take(TAIL_BYTES).read_to_end(&mut tail).is_ok();
    if read && has_checkpoint(&tail) {
        Change::Compacted
    } else {
        Change::None
    }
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
        let change = || change_since_baseline(dir, CONV, &payload);
        let baseline = || set_baseline(dir, CONV, &payload);
        assert_eq!(change(), Change::Restarted, "no transcript");
        assert_eq!(baseline(), None);

        // A session that reached its limit before this version has no baseline.
        let old = format!("{{\"type\":\"USER_INPUT\"}}\n{CHECKPOINT}");
        std::fs::write(&path, &old)?;
        assert_eq!(change(), Change::Restarted);
        assert_eq!(baseline().map(|a| a.offset), u64::try_from(old.len()).ok());
        assert_eq!(change(), Change::None, "the old checkpoint must not count");

        let grown = format!("{old}{{\"type\":\"GENERIC\"}}\n{CHECKPOINT}");
        std::fs::write(&path, &grown)?;
        assert_eq!(change(), Change::Compacted);
        assert!(baseline().is_some());
        assert_eq!(change(), Change::None, "each checkpoint counts once");

        // First shorter, then longer with other bytes: neither is the file of the baseline.
        std::fs::write(&path, CHECKPOINT)?;
        assert_eq!(change(), Change::Restarted);
        assert!(baseline().is_some());
        std::fs::write(&path, format!("{{\"type\":\"GENERIC\"}}\n{old}{grown}"))?;
        assert_eq!(change(), Change::Restarted);
        assert!(baseline().is_some());

        // A checkpoint at the end is found when more was appended than one read holds.
        let far = format!(
            "{{\"type\":\"GENERIC\",\"content\":\"{}\"}}\n",
            "x".repeat(300_000)
        );
        let now = std::fs::read_to_string(&path)?;
        std::fs::write(&path, format!("{now}{far}{CHECKPOINT}"))?;
        assert_eq!(change(), Change::Compacted);

        // A baseline that was not saved is no success, because the checkpoint still counts.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let saved = dir.join("conv.compact");
            std::fs::set_permissions(&saved, std::fs::Permissions::from_mode(0o400))?;
            // Root can write it anyway.
            if std::fs::OpenOptions::new()
                .write(true)
                .open(&saved)
                .is_err()
            {
                assert_eq!(baseline(), None);
                assert_eq!(change(), Change::Compacted);
            }
        }
        Ok(())
    }
}
