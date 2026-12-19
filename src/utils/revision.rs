use sha2::{Digest, Sha256};

/// Short read/edit token. Commit checks still compare the full original bytes.
pub(crate) fn content_rev(text: &str) -> String {
    let mut digest = Sha256::new();
    for line in text.split_inclusive('\n') {
        if let Some(body) = line.strip_suffix("\r\n") {
            digest.update(body);
            digest.update(b"\n");
        } else {
            digest.update(line);
        }
    }
    hex::encode(digest.finalize().get(..6).unwrap_or_default())
}

#[test]
fn revision_uses_normalized_sha256_prefix() {
    assert_eq!(content_rev("abc"), "ba7816bf8f01");
    assert_eq!(content_rev("abc\r\n"), "edeaaff3f177");
    assert_eq!(content_rev("abc\r\n"), content_rev("abc\n"));
}
