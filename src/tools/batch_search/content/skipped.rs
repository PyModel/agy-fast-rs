//! Files that a content search covers but could not search. An answer names them, because "no
//! matches" would otherwise claim something about files that nobody read.

use std::fmt::Write as _;

use super::MAX_CONTENT_FILE_BYTES;

/// Names shown per query. The rest are counted.
const MAX_NAMED: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SkipReason {
    PermissionDenied,
    TooLarge,
    /// The scan used up the bytes or the time that it may spend on large files.
    LargeFileLimit,
    /// UTF-16, or bytes that no supported encoding explains.
    Encoding,
    /// Reported only for a file that the query names. A directory search passes over binaries.
    Binary,
    Unreadable,
}

impl SkipReason {
    fn describe(self) -> String {
        match self {
            Self::PermissionDenied => "permission denied".to_owned(),
            Self::TooLarge => format!("larger than {} MiB", MAX_CONTENT_FILE_BYTES / (1024 * 1024)),
            Self::LargeFileLimit => "limit for large files reached, search it by path".to_owned(),
            Self::Encoding => "unsupported text encoding".to_owned(),
            Self::Binary => "binary".to_owned(),
            Self::Unreadable => "cannot be read".to_owned(),
        }
    }
}

/// One file that a query could not search.
#[derive(Debug, Clone)]
pub(crate) struct SkippedFile {
    pub(crate) file: String,
    pub(crate) reason: SkipReason,
}

/// The files that one query could not search, in display order.
#[derive(Debug, Clone, Default)]
pub struct SkippedFiles {
    named: Vec<SkippedFile>,
    count: usize,
}

impl SkippedFiles {
    pub(crate) fn add(&mut self, skipped: SkippedFile) {
        self.count += 1;
        if self.named.len() < MAX_NAMED {
            self.named.push(skipped);
        }
    }

    pub(super) fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The line that follows the answer. Empty when every file was searched.
    pub(crate) fn warning(&self) -> String {
        if self.is_empty() {
            return String::new();
        }
        let mut out = format!("\n[warning: {} file(s) not searched: ", self.count);
        for (n, skipped) in self.named.iter().enumerate() {
            let separator = if n == 0 { "" } else { ", " };
            let reason = skipped.reason.describe();
            let _ = write!(out, "{separator}{} ({reason})", skipped.file);
        }
        let unnamed = self.count.saturating_sub(self.named.len());
        if unnamed > 0 {
            let _ = write!(out, ", +{unnamed} more");
        }
        out.push(']');
        out
    }
}
