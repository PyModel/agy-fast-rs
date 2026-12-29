//! Keep the complete slice for spill and the locations of its rendered ranges for previews.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use super::preload::LoadedFile;
use crate::utils::fs_utils::{home_dir, to_posix_path};
use crate::utils::output_filter::compute_water_fill_budgets;
use crate::utils::utf16::{is_js_whitespace, slice_safe_chars, slice_utf8_bytes, utf16_len};

struct Block {
    bytes: std::ops::Range<usize>,
    lines: Option<(usize, usize)>,
}

pub(super) struct SliceSection {
    pub(super) text: String,
    path: PathBuf,
    header_len: usize,
    blocks: Vec<Block>,
}

impl SliceSection {
    pub(super) fn new(header: String, path: PathBuf) -> Self {
        Self {
            header_len: header.len(),
            text: header,
            path,
            blocks: Vec::new(),
        }
    }

    pub(super) fn message(&mut self, text: impl AsRef<str>) {
        self.text.push('\n');
        let start = self.text.len();
        self.text.push_str(text.as_ref());
        self.blocks.push(Block {
            bytes: start..self.text.len(),
            lines: None,
        });
    }

    pub(super) fn range(&mut self, file: &LoadedFile, start: usize, end: usize) -> &str {
        self.text.push('\n');
        let offset = self.text.len();
        let width = end.to_string().len();
        let _ = write!(
            self.text,
            "--- L{start}-L{end} (of {}) ---",
            file.total_lines
        );
        for n in start..=end {
            let line = file.lines.get(n - 1).map_or("", String::as_str);
            let _ = write!(self.text, "\n{n:>width$}: {line}");
        }
        self.blocks.push(Block {
            bytes: offset..self.text.len(),
            lines: Some((start, end)),
        });
        &self.text[offset..]
    }

    pub(super) fn answer_bytes(&self) -> usize {
        let lines: usize = self
            .blocks
            .iter()
            .filter(|block| block.lines.is_some())
            .map(|block| block.bytes.len() + 1)
            .sum();
        if lines == 0 {
            0
        } else {
            self.header_len + lines
        }
    }

    pub(super) fn fit(self, chars: usize, bytes: usize) -> String {
        // Leave tiny budgets and unrepresentable paths to the outer head truncator.
        self.preview(chars, bytes).unwrap_or(self.text)
    }

    fn preview(&self, chars: usize, bytes: usize) -> Option<String> {
        let header = self.text.get(..self.header_len)?;
        let remaining_chars = chars.checked_sub(utf16_len(header) + self.blocks.len())?;
        let remaining_bytes = bytes.checked_sub(header.len() + self.blocks.len())?;
        let path = continuation_path(&self.path)?;
        let sizes: Vec<_> = self.blocks.iter().map(|b| b.bytes.len()).collect();
        let byte_budgets = compute_water_fill_budgets(&sizes, remaining_bytes);
        let units = if self.text.is_ascii() {
            sizes
        } else {
            self.blocks
                .iter()
                .map(|b| utf16_len(&self.text[b.bytes.clone()]))
                .collect()
        };
        let char_budgets = compute_water_fill_budgets(&units, remaining_chars);
        // The input limit counts file requests. Keep every continuation for this file in one.
        let hint_prefix = format!("\nlineRanges: {path}:");
        let mut continuation = String::new();
        let mut result = String::with_capacity(bytes);
        result.push_str(header);
        for (i, block) in self.blocks.iter().enumerate() {
            let text = self.text.get(block.bytes.clone())?;
            result.push('\n');
            let (chars, bytes) = (char_budgets[i], byte_budgets[i]);
            if text.len() <= bytes && units[i] <= chars {
                result.push_str(text);
            } else {
                let (start, end) = block.lines?;
                let separator = if continuation.is_empty() {
                    &hint_prefix
                } else {
                    ","
                };
                let (preview, hint) = preview_range(text, separator, start, end, chars, bytes)?;
                result.push_str(&preview);
                continuation.push_str(&hint);
            }
        }
        result.push_str(&continuation);
        Some(result)
    }
}

// The next MCP request can have a different default root. Keep the home prefix private.
pub(super) fn continuation_path(path: &Path) -> Option<String> {
    anchored_path(path, home_dir().as_deref())
}

fn anchored_path(path: &Path, home: Option<&Path>) -> Option<String> {
    let raw = path.to_str()?;
    if !path.is_absolute() || raw.contains(char::is_control) || raw.ends_with(is_js_whitespace) {
        return None;
    }
    if let Some(relative) = home.and_then(|dir| path.strip_prefix(dir).ok()) {
        return Some(format!("~/{}", to_posix_path(relative)));
    }
    Some(raw.to_owned())
}

fn preview_range(
    text: &str,
    separator: &str,
    start: usize,
    end: usize,
    chars: usize,
    bytes: usize,
) -> Option<(String, String)> {
    let prefix = |footer: &str| {
        let clipped = slice_utf8_bytes(text, bytes.checked_sub(footer.len())?);
        Some(slice_safe_chars(
            clipped,
            chars.checked_sub(utf16_len(footer))?,
        ))
    };
    let notice = |next| format!("\n[truncated: L{next}-L{end} omitted]");
    let hint = |next| format!("{separator}{next}-{end}");
    let reserved = notice(end) + &hint(end);
    // One heading, then one numbered row per source line. Only complete rows advance the hint.
    if let Some((shown, _)) = prefix(&reserved).and_then(|p| p.rsplit_once('\n')) {
        let rows = memchr::memchr_iter(b'\n', shown.as_bytes()).count();
        if rows > 0 {
            let next = start + rows;
            return Some((format!("{shown}{}", notice(next)), hint(next)));
        }
    }
    // A retry cannot advance if even the first row does not fit. Keep the other ranges visible.
    let notice = format!("\n[truncated: L{start}-L{end} incomplete]");
    let partial = prefix(&notice)?;
    partial
        .contains('\n')
        .then(|| (format!("{partial}{notice}"), String::new()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn continuation_only_shortens_a_complete_home_prefix() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let home = dir.path().join("home");
        let file = home.join("work folder").join("read me.txt");
        assert_eq!(
            anchored_path(&file, Some(&home)).as_deref(),
            Some("~/work folder/read me.txt")
        );
        let other = dir.path().join("home2").join("a.txt");
        assert_eq!(
            anchored_path(&other, Some(&home)).as_deref(),
            other.to_str()
        );
        assert!(anchored_path(&home.join("x\ny"), Some(&home)).is_none());
        assert!(anchored_path(&home.join("x "), Some(&home)).is_none());
        Ok(())
    }
}
