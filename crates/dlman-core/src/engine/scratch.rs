//! Where a transfer keeps its partial bytes while it runs.
//!
//! Two layouts exist:
//!
//! - [`Layout::Parts`]: one file per range (`{id}_segment_{n}.part`). Ranges are
//!   concatenated into the final file on completion. Legacy jobs and
//!   single-stream transfers use it; a single part is published by hard link.
//! - [`Layout::InPlace`]: one file (`{id}.part`) created at the final length.
//!   Every range writes at its own offset, so a finished transfer is published
//!   without reading or writing its bytes a second time.
//!
//! The in-place file is only used where creating it costs no data writes:
//! sparse files on Windows, `fallocate` on Linux and APFS on macOS. Elsewhere,
//! for example FAT/exFAT drives, writing a far offset would first fill the gap
//! with zeros, so those transfers keep using parts.

use dlman_types::Segment;
use std::io;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Layout {
    Parts,
    InPlace,
}

pub(crate) fn part_path(dir: &Path, id: Uuid, index: u32) -> PathBuf {
    dir.join(format!("{id}_segment_{index}.part"))
}

pub(crate) fn in_place_path(dir: &Path, id: Uuid) -> PathBuf {
    dir.join(format!("{id}.part"))
}

async fn exists(path: &Path) -> io::Result<bool> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The layout recorded by files already on disk, if any.
pub(crate) async fn existing_layout(
    dir: &Path,
    id: Uuid,
    segments: &[Segment],
) -> io::Result<Option<Layout>> {
    if exists(&in_place_path(dir, id)).await? {
        return Ok(Some(Layout::InPlace));
    }
    for segment in segments {
        if exists(&part_path(dir, id, segment.index)).await? {
            return Ok(Some(Layout::Parts));
        }
    }
    Ok(None)
}

/// Every scratch file a job may own in `dir`, in either layout.
pub(crate) fn scratch_files(dir: &Path, id: Uuid, segments: &[Segment]) -> Vec<PathBuf> {
    let mut files = vec![in_place_path(dir, id)];
    files.extend(segments.iter().map(|s| part_path(dir, id, s.index)));
    files
}

/// Create the in-place file at `size` bytes without writing data.
///
/// Returns `Ok(false)`, leaving nothing behind, when this filesystem cannot
/// provide such a file. Running out of space is reported as an error.
pub(crate) async fn create_in_place(path: PathBuf, size: u64) -> io::Result<bool> {
    tokio::task::spawn_blocking(move || {
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&path)?;
        let result = (|| {
            if !reserve(&file, size)? {
                return Ok(false);
            }
            file.sync_all()?;
            Ok(true)
        })();
        if !matches!(result, Ok(true)) {
            drop(file);
            let _ = std::fs::remove_file(&path);
        }
        result
    })
    .await
    .map_err(io::Error::other)?
}

#[cfg(windows)]
fn reserve(file: &std::fs::File, size: u64) -> io::Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::Ioctl::FSCTL_SET_SPARSE;
    use windows_sys::Win32::System::IO::DeviceIoControl;
    let mut returned = 0u32;
    // SAFETY: the handle is owned by `file` for the whole call, and
    // FSCTL_SET_SPARSE takes no input or output buffers.
    let sparse = unsafe {
        DeviceIoControl(
            file.as_raw_handle() as _,
            FSCTL_SET_SPARSE,
            std::ptr::null(),
            0,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    } != 0;
    if !sparse {
        return Ok(false);
    }
    file.set_len(size)?;
    Ok(true)
}

#[cfg(target_os = "linux")]
fn reserve(file: &std::fs::File, size: u64) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    let Ok(length) = libc::off_t::try_from(size) else {
        return Ok(false);
    };
    if length == 0 {
        return Ok(false);
    }
    // SAFETY: the descriptor is owned by `file` for the whole call.
    if unsafe { libc::fallocate(file.as_raw_fd(), 0, 0, length) } == 0 {
        return Ok(true);
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENOSPC) | Some(libc::EFBIG) => Err(error),
        _ => Ok(false),
    }
}

#[cfg(target_os = "macos")]
fn reserve(file: &std::fs::File, size: u64) -> io::Result<bool> {
    use std::os::unix::io::AsRawFd;
    // SAFETY: statfs is plain data; the descriptor is owned by `file`.
    let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatfs(file.as_raw_fd(), &mut stat) } != 0 {
        return Ok(false);
    }
    // SAFETY: the kernel NUL-terminates f_fstypename.
    let name = unsafe { std::ffi::CStr::from_ptr(stat.f_fstypename.as_ptr()) };
    if name.to_bytes() != b"apfs" {
        return Ok(false);
    }
    file.set_len(size)?;
    Ok(true)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn reserve(_file: &std::fs::File, _size: u64) -> io::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn in_place_file_has_final_length_or_leaves_nothing() {
        let root = tempfile::tempdir().unwrap();
        let path = in_place_path(root.path(), Uuid::nil());
        let size = 64 * 1024 * 1024;
        if create_in_place(path.clone(), size).await.unwrap() {
            assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
        } else {
            assert!(!path.exists());
        }
    }

    #[tokio::test]
    async fn layout_follows_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let segments = vec![Segment::new(0, 0, 9), Segment::new(3, 10, 19)];
        assert_eq!(existing_layout(root.path(), id, &segments).await.unwrap(), None);
        std::fs::write(part_path(root.path(), id, 3), b"x").unwrap();
        assert_eq!(existing_layout(root.path(), id, &segments).await.unwrap(), Some(Layout::Parts));
        std::fs::write(in_place_path(root.path(), id), b"x").unwrap();
        assert_eq!(existing_layout(root.path(), id, &segments).await.unwrap(), Some(Layout::InPlace));
    }
}
