//! Size of the skill descriptions that can hide every MCP tool from `agy` CLI sessions.
//!
//! `agy` 1.6.1 stops declaring `call_mcp_tool` when the skills in `<gemini>/antigravity-cli/skills`
//! have too much description text. The servers stay listed, so the model tries tools that it cannot
//! call. The text size decides, not the number of skills: 200 skills with 20 KB and 100 skills with
//! 45.6 KB kept the tools; 60 skills with 51.8 KB lost them, with or without other plugins and
//! servers. Skills in `<gemini>/config/skills` do not have this effect.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Instant;

use crate::utils::fs_utils::read_regular_file_nofollow_prefix;

/// App data directory of the `agy` CLI below the Gemini root.
pub(crate) const CLI_APP_DIR: &str = "antigravity-cli";
/// Descriptions of this size are a risk. The real limit is between 45,560 and 51,780 bytes.
pub(crate) const CLI_SKILLS_WARN_BYTES: u64 = 46_000;

const MAX_SKILLS: usize = 5_000;
/// Front matter comes first in the file, so its head is enough.
const MAX_FRONT_MATTER_BYTES: u64 = 16 * 1024;

/// Skills found in the CLI skills directory and the size of their descriptions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CliSkills {
    pub dir: PathBuf,
    pub skills: usize,
    pub description_bytes: u64,
    /// The scan stopped early, so the real numbers are higher.
    pub partial: bool,
}

impl CliSkills {
    pub(crate) const fn may_hide_mcp_tools(&self) -> bool {
        self.description_bytes >= CLI_SKILLS_WARN_BYTES
    }
}

/// Bytes of the `description` value in the YAML front matter, with folded lines included.
fn description_bytes(head: &str) -> usize {
    let mut lines = head.lines();
    if lines.next().map(str::trim_end) != Some("---") {
        return 0;
    }
    let mut total = 0usize;
    let mut in_description = false;
    for line in lines {
        if line.trim_end() == "---" {
            break;
        }
        if line.starts_with([' ', '\t']) || line.trim().is_empty() {
            if in_description {
                total += line.trim().len();
            }
            continue;
        }
        let value = line.strip_prefix("description:").map(str::trim);
        in_description = value.is_some();
        // A block marker such as `>-` is not text.
        total += value.map_or(0, |v| {
            if v.starts_with(['>', '|']) {
                0
            } else {
                v.len()
            }
        });
    }
    total
}

/// Measures `<app_dir>/skills`; `None` when the directory does not exist.
///
/// `stop_at` ends the scan once that many description bytes are found, for callers that only need
/// the verdict.
pub(crate) fn measure_cli_skills(
    app_dir: &Path,
    deadline: Instant,
    stop_at: Option<u64>,
) -> Option<CliSkills> {
    let dir = app_dir.join("skills");
    let entries = std::fs::read_dir(&dir).ok()?;
    let mut found = CliSkills {
        dir,
        skills: 0,
        description_bytes: 0,
        partial: false,
    };
    for (seen, entry) in entries.enumerate() {
        if seen >= MAX_SKILLS
            || Instant::now() >= deadline
            || stop_at.is_some_and(|limit| found.description_bytes >= limit)
        {
            found.partial = true;
            break;
        }
        // Skill managers link each skill directory, so the entry type says nothing here.
        let Ok(head) = entry.and_then(|e| {
            read_regular_file_nofollow_prefix(&e.path().join("SKILL.md"), MAX_FRONT_MATTER_BYTES)
        }) else {
            continue;
        };
        found.skills += 1;
        let bytes = description_bytes(&String::from_utf8_lossy(&head));
        found.description_bytes = found
            .description_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
    }
    Some(found)
}

/// Whether the CLI session that writes `transcript` probably has no MCP tools.
///
/// The transcript path names the Gemini root in use, which `HOME` does not when the host runs with
/// another one. Other hosts keep their transcripts elsewhere, so they give `false`.
pub(crate) fn cli_session_may_lack_mcp(transcript: &Path, deadline: Instant) -> bool {
    transcript
        .ancestors()
        .find(|dir| dir.file_name() == Some(OsStr::new("brain")))
        .and_then(Path::parent)
        .filter(|app| app.is_absolute() && app.file_name() == Some(OsStr::new(CLI_APP_DIR)))
        .and_then(|app| measure_cli_skills(app, deadline, Some(CLI_SKILLS_WARN_BYTES)))
        .is_some_and(|skills| skills.may_hide_mcp_tools())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn description_bytes_reads_the_front_matter_only() {
        assert_eq!(description_bytes("---\ndescription: abc\n---\n"), 3);
        assert_eq!(description_bytes("---\r\ndescription: abc\r\n---\r\n"), 3);
        assert_eq!(
            description_bytes("---\ndescription: |\n  ab\n\n  cd\nname: x\n  y\n---\n"),
            4
        );
        assert_eq!(
            description_bytes("---\nname: abc\n---\ndescription: x\n"),
            0
        );
        assert_eq!(description_bytes("description: abc\n"), 0);
        assert_eq!(description_bytes(""), 0);
    }

    #[test]
    fn only_a_transcript_of_the_cli_is_checked() {
        let soon = Instant::now();
        for path in [
            "relative/antigravity-cli/brain/x/transcript_full.jsonl",
            "/g/antigravity/brain/x/transcript_full.jsonl",
            "/g/antigravity-cli/transcript_full.jsonl",
            "",
        ] {
            assert!(!cli_session_may_lack_mcp(Path::new(path), soon), "{path}");
        }
    }
}
