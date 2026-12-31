//! A verified byte position in a transcript, kept in one small file per conversation.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use crate::utils::fs_utils::{read_regular_file_nofollow_bounded, write_regular_file_nofollow};

const FINGERPRINT_BYTES: u64 = 64;
const MAX_ANCHOR_BYTES: u64 = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct TranscriptAnchor {
    pub(super) offset: u64,
    pub(super) head_hash: u64,
    pub(super) tail_hash: u64,
    pub(super) dev: u64,
    pub(super) ino: u64,
}

impl TranscriptAnchor {
    /// The position `offset` in the open transcript.
    pub(super) fn at(
        file: &mut std::fs::File,
        meta: &std::fs::Metadata,
        offset: u64,
    ) -> Option<Self> {
        let (head_hash, tail_hash) = hashes(file, offset)?;
        let (dev, ino) = file_dev_ino(meta);
        Some(Self {
            offset,
            head_hash,
            tail_hash,
            dev,
            ino,
        })
    }

    /// Reads `<conversation>.<extension>`. `None` for a missing or damaged file.
    pub(super) fn read(dir: &Path, conversation: &str, extension: &str) -> Option<Self> {
        let path = dir.join(format!("{conversation}.{extension}"));
        let raw = read_regular_file_nofollow_bounded(&path, MAX_ANCHOR_BYTES, true).ok()?;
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
        Some(Self {
            offset,
            head_hash,
            tail_hash,
            dev,
            ino,
        })
    }

    /// Whether the position was written.
    pub(super) fn save(self, dir: &Path, conversation: &str, extension: &str) -> bool {
        let text = format!(
            "{} {:016x} {:016x} {} {}\n",
            self.offset, self.head_hash, self.tail_hash, self.dev, self.ino
        );
        let path = dir.join(format!("{conversation}.{extension}"));
        write_regular_file_nofollow(&path, text.as_bytes()).is_ok()
    }

    /// Whether the open transcript still holds the bytes that this position was taken in.
    pub(super) fn is_valid_in(self, file: &mut std::fs::File, meta: &std::fs::Metadata) -> bool {
        (self.dev, self.ino) == file_dev_ino(meta)
            && self.offset != 0
            && self.offset <= meta.len()
            && hashes(file, self.offset) == Some((self.head_hash, self.tail_hash))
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

fn read_exact_slice(file: &mut std::fs::File, start: u64, len: u64) -> Option<Vec<u8>> {
    let need = usize::try_from(len).ok()?;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; need];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

fn hashes(file: &mut std::fs::File, end_offset: u64) -> Option<(u64, u64)> {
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

#[cfg(test)]
mod tests {
    use super::*;

    /// `scripts/reminder_trial.py` computes the same hashes, and its tests hold this value too.
    #[test]
    fn the_hash_is_the_one_that_the_trial_script_computes() {
        assert_eq!(format!("{:016x}", fnv1a64(b"a")), "af63dc4c8601ec8c");
    }
}
