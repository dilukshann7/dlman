//! Standalone verification: no downloads, database, or background tasks.

use crate::OutputFormat;
use anyhow::{ensure, Context, Result};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, BufReader, Write},
    path::Path,
};

pub(super) fn run(path: &Path, expected: Option<&str>, format: OutputFormat) -> Result<()> {
    if let Some(expected) = expected {
        ensure!(
            expected.len() == 64 && expected.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "--sha256 requires 64 hexadecimal digits"
        );
    }

    // Reject special files (e.g. a FIFO) before an open that could block.
    let regular =
        fs::metadata(path).with_context(|| format!("cannot inspect {}", path.display()))?;
    ensure!(regular.is_file(), "not a regular file: {}", path.display());
    let file = File::open(path).with_context(|| format!("cannot open {}", path.display()))?;
    ensure!(
        file.metadata()?.is_file(),
        "not a regular file: {}",
        path.display()
    );

    let mut hasher = Sha256::new();
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    io::copy(&mut reader, &mut hasher)
        .with_context(|| format!("cannot read {}", path.display()))?;
    let digest = format!("{:x}", hasher.finalize());
    if let Some(expected) = expected {
        ensure!(
            expected.eq_ignore_ascii_case(&digest),
            "SHA-256 mismatch for {}: expected {expected}, got {digest}",
            path.display()
        );
    }
    let mut out = io::stdout().lock();
    match format {
        OutputFormat::Json => writeln!(out, "{}", serde_json::json!({ "sha256": digest }))?,
        OutputFormat::Human | OutputFormat::Table => writeln!(out, "{digest}")?,
    }
    Ok(())
}
