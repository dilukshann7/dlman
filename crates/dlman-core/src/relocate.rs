//! Moves the file of a completed download to another folder.
//!
//! The move never replaces an existing file, and the original is only removed
//! once a complete copy is in place. Copying to another drive can take minutes,
//! so other downloads are not held up meanwhile.

use crate::engine::scratch::any_length;
use crate::error::DlmanError;
use crate::DlmanCore;
use dlman_types::{CoreEvent, Download, DownloadStatus};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use uuid::Uuid;

/// The downloads whose files are being moved or deleted.
#[derive(Clone, Default)]
pub(crate) struct Relocating(Arc<Mutex<HashSet<Uuid>>>);

impl Relocating {
    /// Claim a download's file until the returned value is dropped.
    pub fn claim(&self, id: Uuid) -> Result<Claim, DlmanError> {
        if !self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).insert(id) {
            return Err(DlmanError::InvalidOperation(
                "The file of this download is being moved or deleted. Try again when that is done.".into(),
            ));
        }
        Ok(Claim { all: self.clone(), id })
    }
}

pub(crate) struct Claim {
    all: Relocating,
    id: Uuid,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.all.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).remove(&self.id);
    }
}

impl DlmanCore {
    /// Move the file of a completed download into `folder`. If another file has
    /// its name there, it gets a free one; see the returned download.
    pub async fn move_completed_file(&self, id: Uuid, folder: PathBuf) -> Result<Download, DlmanError> {
        let claim = self.relocating.claim(id)?;
        let download = {
            let _operation = self.download_manager.edit_guard(id).await?;
            self.get_download(id).await?
        };
        if download.status != DownloadStatus::Completed {
            return Err(DlmanError::InvalidOperation("Only completed downloads can move their output file.".into()));
        }

        // Finish the move and its record even if the caller goes away.
        let core = self.clone();
        tokio::spawn(async move {
            let _claim = claim;
            let source = download.destination.join(&download.filename);
            let name = download.filename.clone();
            let target = folder.clone();
            let moved = tokio::task::spawn_blocking(move || move_without_replacing(&source, &target, &name))
                .await
                .map_err(std::io::Error::other)??;

            let _operation = core.download_manager.edit_guard(id).await?;
            let db = core.download_manager.db();
            // The category may have been changed while the file was copied.
            let category = core.get_download(id).await?.category_id;
            db.update_download_location_and_category(id, &folder, category).await?;
            if moved != download.filename {
                db.update_download_filename(id, &moved).await?;
            }
            let download = core.get_download(id).await?;
            core.emit(CoreEvent::DownloadUpdated { download: download.clone() });
            Ok(download)
        })
        .await
        .map_err(std::io::Error::other)?
    }
}

/// Move `source` into `folder` as `name`, or a numbered variant of it when that
/// is taken. Returns the name used.
fn move_without_replacing(source: &Path, folder: &Path, name: &str) -> std::io::Result<String> {
    let original = std::fs::metadata(source).map_err(|error| {
        std::io::Error::new(error.kind(), format!("Source file not found: {}", source.display()))
    })?;
    std::fs::create_dir_all(folder)?;
    // The same folder can be written in several ways. Its file is no conflict.
    let current = source.parent().and_then(|parent| parent.canonicalize().ok());
    if current.is_some() && current == folder.canonicalize().ok() {
        return Ok(name.to_string());
    }

    // A rename within one drive needs no copy. Whatever happens to the rename,
    // the original must not be cleaned up like a temporary file.
    let mut staged = tempfile::TempPath::from_path(any_length(source.to_path_buf()));
    staged.disable_cleanup(true);
    let mut copied = false;
    for number in 0..10_000u32 {
        let candidate = numbered(name, number);
        let target = any_length(folder.join(&candidate));
        // Includes folders and links to files that are gone.
        if target.symlink_metadata().is_ok() {
            continue;
        }
        loop {
            match staged.persist_noclobber(&target) {
                Ok(()) => {
                    if copied {
                        #[cfg(unix)]
                        std::fs::File::open(folder)?.sync_all()?;
                        if let Err(error) = std::fs::remove_file(source) {
                            // Rather no move than two files.
                            let _ = std::fs::remove_file(&target);
                            return Err(error);
                        }
                    }
                    return Ok(candidate);
                }
                Err(failed) if failed.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    staged = failed.path;
                    break;
                }
                Err(failed) => {
                    let in_use = failed.error.kind() == std::io::ErrorKind::PermissionDenied
                        || (cfg!(windows) && failed.error.raw_os_error() == Some(32));
                    if copied {
                        return Err(failed.error);
                    }
                    let _ = failed.path.keep();
                    if in_use {
                        return Err(failed.error);
                    }
                    // Usually another drive. Copy the file next to its new place.
                    staged = copy_into(source, folder, original.len())?;
                    copied = true;
                }
            }
        }
    }
    Err(std::io::Error::other("Could not find a free file name in the new folder."))
}

/// A complete, synced copy of `source` under a temporary name in `folder`.
fn copy_into(source: &Path, folder: &Path, size: u64) -> std::io::Result<tempfile::TempPath> {
    // The name is added to the folder later, so the folder has to be safe itself.
    let folder = if folder.as_os_str().len() < 200 { folder.to_path_buf() } else { folder.canonicalize()? };
    let copy = tempfile::Builder::new().prefix(".dlman-move-").tempfile_in(folder)?.into_temp_path();
    let copied = std::fs::copy(source, &copy)?;
    if copied != size {
        return Err(std::io::Error::other("The file changed while it was being copied."));
    }
    #[cfg(windows)]
    {
        let mut permissions = std::fs::metadata(&copy)?.permissions();
        if permissions.readonly() {
            permissions.set_readonly(false);
            std::fs::set_permissions(&copy, permissions)?;
        }
    }
    std::fs::OpenOptions::new().write(true).open(&copy)?.sync_all()?;
    Ok(copy)
}

/// `name`, or `name (number).ext` from one on.
fn numbered(name: &str, number: u32) -> String {
    if number == 0 {
        return name.to_string();
    }
    match crate::filename::split_stem_ext(name) {
        (stem, Some(extension)) => format!("{stem} ({number}).{extension}"),
        (stem, None) => format!("{stem} ({number})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn completed(core: &DlmanCore, folder: &Path) -> Uuid {
        std::fs::create_dir_all(folder).unwrap();
        std::fs::write(folder.join("setup.exe"), b"downloaded").unwrap();
        let mut download = Download::new("https://example.com/setup.exe".into(), folder.into(), Uuid::nil());
        download.filename = "setup.exe".into();
        download.status = DownloadStatus::Completed;
        core.download_manager.db().upsert_download(&download).await.unwrap();
        download.id
    }

    #[tokio::test]
    async fn moving_a_file_keeps_an_existing_one_and_saves_the_new_name() {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        let (from, to) = (root.path().join("from"), root.path().join("to"));
        let id = completed(&core, &from).await;
        std::fs::create_dir_all(&to).unwrap();
        std::fs::write(to.join("setup.exe"), b"someone else's").unwrap();

        let moved = core.move_completed_file(id, to.clone()).await.unwrap();
        assert_eq!((moved.filename.as_str(), &moved.destination), ("setup (1).exe", &to));
        assert_eq!(std::fs::read(to.join("setup.exe")).unwrap(), b"someone else's");
        assert_eq!(std::fs::read(to.join("setup (1).exe")).unwrap(), b"downloaded");
        assert!(!from.join("setup.exe").exists());
        let saved = core.get_download(id).await.unwrap();
        assert_eq!((saved.filename, saved.destination), (moved.filename, to.clone()));

        // The same folder, written differently, is not a conflict.
        let again = core.move_completed_file(id, to.join("..").join("to")).await.unwrap();
        assert_eq!(again.filename, "setup (1).exe");
        assert!(to.join("setup (1).exe").exists());
    }

    /// Windows limits plain paths to 260 characters.
    #[tokio::test]
    async fn files_move_to_and_from_long_paths() {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        let (from, near) = (root.path().join("from"), root.path().join("near"));
        let far = ["a", "b", "c"].iter().fold(root.path().join("to"), |path, letter| path.join(letter.repeat(100)));
        let id = completed(&core, &from).await;
        for folder in [&far, &near] {
            core.move_completed_file(id, folder.clone()).await.unwrap();
            assert_eq!(std::fs::read(folder.join("setup.exe")).unwrap(), b"downloaded");
        }
        assert!(!far.join("setup.exe").exists());

        // As it is copied when the folder is on another drive.
        let copy = copy_into(&near.join("setup.exe"), &far, 10).unwrap();
        copy.persist_noclobber(any_length(far.join("copy.exe"))).unwrap();
        assert_eq!(std::fs::read(far.join("copy.exe")).unwrap(), b"downloaded");
    }

    #[tokio::test]
    async fn a_file_being_moved_cannot_be_deleted_and_holds_nothing_else_up() {
        let root = tempfile::tempdir().unwrap();
        let core = DlmanCore::new(root.path().join("data")).await.unwrap();
        let id = completed(&core, &root.path().join("one")).await;
        let claim = core.relocating.claim(id).unwrap();
        assert!(core.delete_download(id, true).await.is_err());
        assert!(core.move_completed_file(id, root.path().join("two")).await.is_err());
        // Other downloads use this lock to start, stop and change.
        drop(core.download_manager.edit_guard(Uuid::new_v4()).await.unwrap());
        drop(claim);
        core.delete_download(id, true).await.unwrap();
        assert!(!root.path().join("one").join("setup.exe").exists());
    }

    #[test]
    fn a_copy_to_another_drive_is_complete_and_leaves_no_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("a.bin");
        std::fs::write(&source, vec![7; 100_000]).unwrap();
        let folder = root.path().join("folder");
        std::fs::create_dir(&folder).unwrap();
        let copy = copy_into(&source, &folder, 100_000).unwrap();
        assert_eq!(std::fs::read(&copy).unwrap(), std::fs::read(&source).unwrap());
        drop(copy);
        assert!(copy_into(&source, &folder, 99_999).is_err(), "a file that changed is not moved");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
        assert!(source.exists());
    }
}
