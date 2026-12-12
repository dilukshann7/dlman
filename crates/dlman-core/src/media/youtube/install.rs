//! Download the pinned media tools (yt-dlp, FFmpeg, Deno) on first use, so
//! the installer does not carry several hundred megabytes of executables.
//!
//! Each archive must match its pinned size and SHA-256 before anything is
//! extracted. Extraction writes only the named executables into a staging
//! directory, which is renamed into place once every tool is ready. Tools from
//! an earlier install whose archives are still pinned are reused, so an update
//! that bumps only yt-dlp downloads only yt-dlp.

use super::media_error;
use crate::DlmanError;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

/// No extracted executable may be larger than this.
const MAX_FILE: u64 = 600 * 1024 * 1024;
pub(super) const RECEIPT: &str = "receipt.json";

/// This target's pinned tools, baked in by the build script.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Catalog {
    pub platform: String,
    pub lock_sha256: String,
    pub tools: Vec<Entry>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Entry {
    pub name: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    pub archive: String,
    /// Archive member name → installed file name.
    pub outputs: BTreeMap<String, String>,
}

/// What an install produced: per-file digests and which archive supplied them.
#[derive(Debug, Default, Serialize, Deserialize)]
pub(super) struct Receipt {
    pub lock_sha256: String,
    pub files: BTreeMap<String, String>,
    /// Archive digest → installed file names.
    pub archives: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Serialize)]
pub struct InstallProgress {
    pub tool: String,
    /// "download", "extract" or "done".
    pub phase: &'static str,
    pub downloaded: u64,
    pub total: u64,
}

pub(crate) fn catalog() -> Option<Catalog> {
    serde_json::from_str(include_str!(concat!(env!("OUT_DIR"), "/media-catalog.json"))).ok()
}

impl Catalog {
    pub fn download_size(&self) -> u64 {
        self.tools.iter().map(|entry| entry.size).sum()
    }

    /// Installs are keyed by the lock, so pins from different releases never mix.
    pub fn install_dir(&self, base: &Path) -> PathBuf {
        base.join(&self.lock_sha256[..16.min(self.lock_sha256.len())])
    }
}

pub(super) fn read_receipt(dir: &Path) -> Option<Receipt> {
    serde_json::from_slice(&std::fs::read(dir.join(RECEIPT)).ok()?).ok()
}

fn failure(message: &str) -> DlmanError {
    media_error(&format!("Media tool download failed: {message}"))
}

/// Download, verify and install every tool, returning the install directory.
pub(super) async fn install(
    catalog: &Catalog,
    client: &reqwest::Client,
    base: &Path,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<PathBuf, DlmanError> {
    tokio::fs::create_dir_all(base).await?;
    let staging = base.join(format!(".staging-{}", uuid::Uuid::new_v4()));
    let result = stage(catalog, client, base, &staging, progress, cancel).await;
    let installed = match result {
        Ok(()) => publish(catalog, base, &staging).await,
        Err(error) => Err(error),
    };
    let _ = tokio::fs::remove_dir_all(&staging).await;
    let dir = installed?;
    progress(InstallProgress { tool: String::new(), phase: "done", downloaded: catalog.download_size(), total: catalog.download_size() });
    Ok(dir)
}

async fn stage(
    catalog: &Catalog,
    client: &reqwest::Client,
    base: &Path,
    staging: &Path,
    progress: &(dyn Fn(InstallProgress) + Send + Sync),
    cancel: &CancellationToken,
) -> Result<(), DlmanError> {
    let tools = staging.join("tools");
    tokio::fs::create_dir_all(&tools).await?;
    let previous = previous_installs(base);
    let total = catalog.download_size();
    let mut done = 0u64;
    let mut receipt = Receipt { lock_sha256: catalog.lock_sha256.clone(), ..Receipt::default() };
    for entry in &catalog.tools {
        let files = match reuse(entry, &previous, &tools) {
            Some(files) => files,
            None => {
                let archive = staging.join(format!("{}.download", entry.name));
                download(client, entry, &archive, cancel, &|received| {
                    progress(InstallProgress { tool: entry.name.clone(), phase: "download", downloaded: done + received, total });
                })
                .await?;
                progress(InstallProgress { tool: entry.name.clone(), phase: "extract", downloaded: done + entry.size, total });
                let (job, out, path) = (entry.clone(), tools.clone(), archive.clone());
                let files = tokio::task::spawn_blocking(move || extract(&job, &path, &out))
                    .await
                    .map_err(std::io::Error::other)??;
                tokio::fs::remove_file(&archive).await?;
                files
            }
        };
        done += entry.size;
        receipt.archives.insert(entry.sha256.clone(), files.keys().cloned().collect());
        receipt.files.extend(files);
    }
    let bytes = serde_json::to_vec_pretty(&receipt).map_err(std::io::Error::other)?;
    tokio::fs::write(tools.join(RECEIPT), bytes).await?;
    Ok(())
}

/// Move the staged tools into place and remove installs for older pins.
async fn publish(catalog: &Catalog, base: &Path, staging: &Path) -> Result<PathBuf, DlmanError> {
    let target = catalog.install_dir(base);
    if tokio::fs::try_exists(&target).await? {
        tokio::fs::remove_dir_all(&target).await?;
    }
    tokio::fs::rename(staging.join("tools"), &target).await?;
    let mut entries = tokio::fs::read_dir(base).await?;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path != target && path != staging && entry.file_type().await?.is_dir() {
            // An old install still used by a running process is removed next time.
            let _ = tokio::fs::remove_dir_all(&path).await;
        }
    }
    Ok(target)
}

/// Earlier installs in `base` with their receipts (staging leftovers excluded).
fn previous_installs(base: &Path) -> Vec<(PathBuf, Receipt)> {
    let Ok(entries) = std::fs::read_dir(base) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| !path.file_name().is_some_and(|name| name.to_string_lossy().starts_with('.')))
        .filter_map(|path| read_receipt(&path).map(|receipt| (path, receipt)))
        .collect()
}

/// Copy an earlier install's files for this archive, if they still verify.
fn reuse(entry: &Entry, previous: &[(PathBuf, Receipt)], out: &Path) -> Option<BTreeMap<String, String>> {
    for (dir, receipt) in previous {
        let Some(names) = receipt.archives.get(&entry.sha256) else { continue };
        let mut files = BTreeMap::new();
        let copied = names.iter().all(|name| {
            let expected = receipt.files.get(name);
            let digest = std::fs::copy(dir.join(name), out.join(name)).ok().and_then(|_| hash(&out.join(name)).ok());
            match (expected, digest) {
                (Some(expected), Some(digest)) if *expected == digest => {
                    files.insert(name.clone(), digest);
                    true
                }
                _ => false,
            }
        });
        if copied && names.len() == entry.outputs.len() {
            return Some(files);
        }
        // A partial copy must not block the fresh download that follows.
        for name in names {
            let _ = std::fs::remove_file(out.join(name));
        }
    }
    None
}

async fn download(
    client: &reqwest::Client,
    entry: &Entry,
    path: &Path,
    cancel: &CancellationToken,
    report: &(dyn Fn(u64) + Send + Sync),
) -> Result<(), DlmanError> {
    let mut response = tokio::select! {
        _ = cancel.cancelled() => return Err(DlmanError::Cancelled),
        response = client.get(&entry.url).send() => response?,
    };
    if !response.status().is_success() {
        return Err(failure(&format!("{} answered {}", entry.name, response.status())));
    }
    if response.content_length().is_some_and(|length| length != entry.size) {
        return Err(failure(&format!("{} has an unexpected size", entry.name)));
    }
    let mut file = tokio::io::BufWriter::with_capacity(1 << 20, tokio::fs::File::create(path).await?);
    let mut digest = Sha256::new();
    let mut received = 0u64;
    loop {
        let chunk = tokio::select! {
            _ = cancel.cancelled() => return Err(DlmanError::Cancelled),
            chunk = response.chunk() => chunk?,
        };
        let Some(chunk) = chunk else { break };
        received += chunk.len() as u64;
        if received > entry.size {
            return Err(failure(&format!("{} is larger than pinned", entry.name)));
        }
        digest.update(&chunk);
        file.write_all(&chunk).await?;
        report(received);
    }
    file.flush().await?;
    if received != entry.size || format!("{:x}", digest.finalize()) != entry.sha256 {
        return Err(failure(&format!("{} failed checksum verification", entry.name)));
    }
    Ok(())
}

/// Extract the entry's outputs; returns installed name → SHA-256.
fn extract(entry: &Entry, archive: &Path, out: &Path) -> Result<BTreeMap<String, String>, DlmanError> {
    let mut files = BTreeMap::new();
    match entry.archive.as_str() {
        "raw" => {
            let name = entry.outputs.values().next().ok_or_else(|| failure("empty pin"))?;
            files.insert(name.clone(), write(&mut std::fs::File::open(archive)?, &out.join(name))?);
        }
        "zip" => {
            let mut zip = zip::ZipArchive::new(std::fs::File::open(archive)?).map_err(|_| failure("unreadable archive"))?;
            for (member, name) in &entry.outputs {
                let matches: Vec<usize> = (0..zip.len())
                    .filter(|&index| {
                        zip.by_index_raw(index).is_ok_and(|file| {
                            file.is_file() && Path::new(file.name()).file_name().is_some_and(|base| base == member.as_str())
                        })
                    })
                    .collect();
                let [index] = matches[..] else { return Err(failure(&format!("{member} is missing or ambiguous"))) };
                let mut file = zip.by_index(index).map_err(|_| failure("unreadable archive"))?;
                files.insert(name.clone(), write(&mut file, &out.join(name))?);
            }
        }
        #[cfg(target_os = "linux")]
        "tar.xz" => {
            let mut tar = tar::Archive::new(xz2::read::XzDecoder::new(std::fs::File::open(archive)?));
            for member in tar.entries()? {
                let mut member = member?;
                let path = member.path()?.into_owned();
                let Some(base) = path.file_name().and_then(|name| name.to_str()) else { continue };
                if let Some(name) = entry.outputs.get(base).filter(|_| member.header().entry_type().is_file()) {
                    if files.contains_key(name) {
                        return Err(failure(&format!("{base} is ambiguous")));
                    }
                    files.insert(name.clone(), write(&mut member, &out.join(name))?);
                }
            }
            if files.len() != entry.outputs.len() {
                return Err(failure("archive lacks a pinned tool"));
            }
        }
        other => return Err(failure(&format!("unsupported archive type {other}"))),
    }
    Ok(files)
}

/// Write at most `MAX_FILE` bytes to a new executable file, returning its digest.
fn write(reader: &mut dyn Read, path: &Path) -> Result<String, DlmanError> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o755);
    let mut output = std::io::BufWriter::with_capacity(1 << 20, options.open(path)?);
    let mut digest = Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut written = 0u64;
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        written += n as u64;
        if written > MAX_FILE {
            return Err(failure("an extracted tool exceeds the size limit"));
        }
        digest.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    output.into_inner().map_err(|error| error.into_error())?.sync_all()?;
    Ok(format!("{:x}", digest.finalize()))
}

pub(super) fn hash(path: &Path) -> std::io::Result<String> {
    let mut input = std::fs::File::open(path)?;
    let mut digest = Sha256::new();
    std::io::copy(&mut input, &mut digest)?;
    Ok(format!("{:x}", digest.finalize()))
}

#[cfg(test)]
#[path = "install_tests.rs"]
mod tests;
