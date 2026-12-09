//! SHA-256 content hashing.
//!
//! SHA-256 is fixed for v0. It is used for every content hash, every ledger
//! row link, every receipt handle and every artifact reference. BLAKE3 is
//! never mixed in.

use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

const HEX_CHARS: &[u8; 16] = b"0123456789abcdef";

fn encode_hex(digest: &[u8]) -> String {
    let mut out = String::with_capacity(digest.len() * 2);
    for &byte in digest {
        out.push(HEX_CHARS[(byte >> 4) as usize] as char);
        out.push(HEX_CHARS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// Lower-case hex SHA-256 of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    encode_hex(&digest)
}

/// Handle form: `sha256:<lower-case hex>`.
pub fn sha256_handle(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(7 + 64);
    out.push_str("sha256:");
    for &byte in digest.as_slice() {
        out.push(HEX_CHARS[(byte >> 4) as usize] as char);
        out.push(HEX_CHARS[(byte & 0x0f) as usize] as char);
    }
    out
}

/// SHA-256 of a file's contents, streamed so large artifacts stay cheap.
pub fn sha256_file(path: impl AsRef<Path>) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    let digest = hasher.finalize();
    Ok(encode_hex(&digest))
}

/// Strip an optional `sha256:` prefix and validate the 64-char hex body.
pub fn parse_handle(handle: &str) -> Option<&str> {
    let hex = handle.strip_prefix("sha256:").unwrap_or(handle);
    if hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some(hex)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sha256_vectors() {
        assert_eq!(
            sha256_hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            sha256_handle(b"abc"),
            "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn handles_parse_only_valid_hashes() {
        assert_eq!(
            parse_handle(&sha256_handle(b"x")),
            Some(sha256_hex(b"x").as_str())
        );
        assert!(parse_handle("sha256:not-hex").is_none());
        assert!(parse_handle("deadbeef").is_none());
    }

    #[test]
    fn file_hash_matches_bytes_hash() {
        let dir = crate::test_support::temp_dir("hash-file");
        let path = dir.join("artifact.bin");
        std::fs::write(&path, b"artifact contents").unwrap();
        assert_eq!(
            sha256_file(&path).unwrap(),
            sha256_hex(b"artifact contents")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
