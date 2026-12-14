//! Checksums: SHA-256 hashing and verification.

use anyhow::{bail, Context, Result};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::Path;

// ---- checksums -------------------------------------------------------------

pub(crate) fn sha256_bytes(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    hex::encode(digest)
}

pub(crate) fn sha256_of_file(path: &Path) -> Result<String> {
    let mut f = std::fs::File::open(path)
        .with_context(|| format!("cannot open {} for hashing", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex::encode(hasher.finalize()))
}

pub(crate) fn verify_sha256(path: &Path, expected: &str) -> Result<()> {
    if expected.trim().is_empty() {
        bail!(
            "missing sha256 for {} — refusing to build unverified source",
            path.display()
        );
    }
    let got = sha256_of_file(path)?;
    if got != expected.trim().to_lowercase() {
        bail!(
            "sha256 mismatch for {}:\n  expected: {}\n  got:      {}",
            path.display(),
            expected,
            got
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_sha256_vectors() {
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn verify_accepts_case_and_whitespace_rejects_empty_and_mismatch() {
        let base = crate::testutil::tmpdir("checksum-verify");
        let f = base.join("src.tar.gz");
        std::fs::write(&f, b"abc").unwrap();
        let digest = sha256_bytes(b"abc");
        verify_sha256(&f, &digest).unwrap();
        verify_sha256(&f, &format!("  {}  ", digest.to_uppercase())).unwrap();
        // a missing digest must never silently pass
        assert!(verify_sha256(&f, "").is_err());
        assert!(verify_sha256(&f, "   ").is_err());
        assert!(verify_sha256(&f, &sha256_bytes(b"abd")).is_err());
        assert!(verify_sha256(&base.join("missing"), &digest).is_err());
        assert!(sha256_of_file(&base.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn large_file_hashing_matches_in_memory() {
        // larger than the 64 KiB read buffer, so several chunks are hashed
        let base = crate::testutil::tmpdir("checksum-large");
        let body: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let f = base.join("big.bin");
        std::fs::write(&f, &body).unwrap();
        assert_eq!(sha256_of_file(&f).unwrap(), sha256_bytes(&body));
        let _ = std::fs::remove_dir_all(&base);
    }
}
