//! Verify a finished download against a checksum published by its source.
//!
//! The algorithm follows from the digest's length (MD5, SHA-1, SHA-256 or
//! SHA-512), so users can paste whatever the download page shows.

use crate::DlmanError;
use serde::Serialize;
use sha2::Digest;
use std::io::Read;
use std::path::Path;

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ChecksumResult {
    pub algorithm: &'static str,
    pub actual: String,
    pub matches: bool,
}

/// Normalise pasted text: surrounding space, an `algo:` prefix, and the file
/// name that `sha256sum`-style lines carry after the digest are ignored.
fn normalise(expected: &str) -> Option<String> {
    let text = expected.trim();
    let text = text.split_once(':').map_or(text, |(prefix, rest)| {
        if prefix.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') { rest } else { text }
    });
    let digest = text.split_whitespace().next()?.to_ascii_lowercase();
    digest.bytes().all(|b| b.is_ascii_hexdigit()).then_some(digest)
}

fn digest<D: Digest>(mut input: impl Read) -> std::io::Result<String> {
    let mut hasher = D::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            return Ok(hasher.finalize().iter().map(|byte| format!("{byte:02x}")).collect());
        }
        hasher.update(&buffer[..n]);
    }
}

/// Hash `path` with the algorithm matching `expected` and compare.
pub fn verify_file(path: &Path, expected: &str) -> Result<ChecksumResult, DlmanError> {
    let expected = normalise(expected)
        .ok_or_else(|| DlmanError::InvalidOperation("Paste a hexadecimal checksum.".into()))?;
    let info = std::fs::metadata(path)?;
    if !info.is_file() {
        return Err(DlmanError::InvalidOperation("The downloaded file is missing.".into()));
    }
    let file = std::fs::File::open(path)?;
    let (algorithm, actual) = match expected.len() {
        32 => ("MD5", digest::<md5::Md5>(file)?),
        40 => ("SHA-1", digest::<sha1::Sha1>(file)?),
        64 => ("SHA-256", digest::<sha2::Sha256>(file)?),
        128 => ("SHA-512", digest::<sha2::Sha512>(file)?),
        _ => {
            return Err(DlmanError::InvalidOperation(
                "Unrecognised checksum length: use MD5, SHA-1, SHA-256 or SHA-512.".into(),
            ))
        }
    };
    let matches = actual == expected;
    Ok(ChecksumResult { algorithm, actual, matches })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_algorithm_is_recognised_by_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.txt");
        std::fs::write(&path, b"abc").unwrap();
        let cases = [
            ("MD5", "900150983cd24fb0d6963f7d28e17f72"),
            ("SHA-1", "a9993e364706816aba3e25717850c26c9cd0d89d"),
            ("SHA-256", "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"),
            ("SHA-512", "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"),
        ];
        for (algorithm, digest) in cases {
            let result = verify_file(&path, digest).unwrap();
            assert_eq!((result.algorithm, result.matches), (algorithm, true));
        }
    }

    #[test]
    fn pasted_lines_are_normalised_and_mismatches_reported() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("abc.txt");
        std::fs::write(&path, b"abc").unwrap();
        let line = "  SHA256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD  abc.txt\n";
        assert!(verify_file(&path, line).unwrap().matches);
        let wrong = verify_file(&path, &"0".repeat(64)).unwrap();
        assert!(!wrong.matches);
        assert_eq!(wrong.actual, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(verify_file(&path, "not hex").is_err());
        assert!(verify_file(&path, "abcd").is_err());
    }
}
