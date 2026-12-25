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

/// How many running jobs keep files in each scratch directory.
static USERS: std::sync::Mutex<std::collections::BTreeMap<PathBuf, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// A job's claim on a scratch directory it shares with other jobs. Directories
/// are created and removed under one lock, so a job that finishes cannot remove
/// the directory under one that is about to write to it.
pub(crate) struct ScratchDir(PathBuf);

impl ScratchDir {
    pub async fn open(path: PathBuf) -> io::Result<Self> {
        tokio::task::spawn_blocking(move || {
            let mut users = USERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            std::fs::create_dir_all(&path)?;
            *users.entry(path.clone()).or_default() += 1;
            Ok(Self(path))
        })
        .await
        .map_err(io::Error::other)?
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let mut users = USERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(count) = users.get_mut(&self.0) {
            *count -= 1;
            if *count == 0 {
                users.remove(&self.0);
                remove_hidden_dir(&self.0);
            }
        }
    }
}

/// Remove an empty `.dlman-cache` that no running job uses.
pub(crate) fn remove_if_unused(path: &Path) {
    let users = USERS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if !users.contains_key(path) {
        remove_hidden_dir(path);
    }
}

/// Only the folder DLMan adds to a destination is removed, never the shared
/// application folder or one the user picked. Fails if it is not empty.
fn remove_hidden_dir(path: &Path) {
    if path.file_name().is_some_and(|name| name == HIDDEN_DIR) {
        let _ = std::fs::remove_dir(path);
    }
}

pub(crate) const HIDDEN_DIR: &str = ".dlman-cache";

/// `path` in a form that every Windows function accepts. The standard library
/// lifts the limit of 260 characters by itself; other callers need this.
pub(crate) fn any_length(path: PathBuf) -> PathBuf {
    if !cfg!(windows) || path.as_os_str().len() < 248 {
        return path;
    }
    match (path.parent().map(std::fs::canonicalize), path.file_name()) {
        (Some(Ok(folder)), Some(name)) => folder.join(name),
        _ => path,
    }
}

/// Whether `destination` is on another volume than `system`, on a local drive
/// without seek times. Such a drive is as good a place for partial data as the
/// system disk, and keeping it there saves copying the finished file across.
/// Anything that cannot be determined counts as no.
pub(crate) fn on_separate_fast_drive(destination: &Path, system: &Path) -> bool {
    volume::on_separate_fast_drive(destination, system).unwrap_or(false)
}

#[cfg(windows)]
mod volume {
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use std::path::Path;
    use windows_sys::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
    };
    use windows_sys::Win32::System::Ioctl::{
        PropertyStandardQuery, StorageDeviceSeekPenaltyProperty, DEVICE_SEEK_PENALTY_DESCRIPTOR,
        IOCTL_STORAGE_QUERY_PROPERTY, STORAGE_PROPERTY_QUERY,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;

    const DRIVE_FIXED: u32 = 3;

    pub fn on_separate_fast_drive(destination: &Path, system: &Path) -> Option<bool> {
        let (destination, system) = (mount_point(destination)?, mount_point(system)?);
        // SAFETY: both strings are NUL-terminated.
        let fixed = unsafe { GetDriveTypeW(destination.as_ptr()) } == DRIVE_FIXED;
        let (destination, system) = (volume_name(&destination)?, volume_name(&system)?);
        Some(fixed && destination != system && !seeks(&destination)?)
    }

    fn mount_point(path: &Path) -> Option<Vec<u16>> {
        let path: Vec<u16> = std::path::absolute(path).ok()?.as_os_str().encode_wide().chain([0]).collect();
        let mut root = vec![0u16; path.len().max(261)];
        // SAFETY: the input is NUL-terminated and the output length is its own.
        (unsafe { GetVolumePathNameW(path.as_ptr(), root.as_mut_ptr(), root.len() as u32) } != 0)
            .then_some(root)
    }

    /// `\\?\Volume{GUID}\`, the same for every path mounted from one volume.
    fn volume_name(mount_point: &[u16]) -> Option<String> {
        let mut name = [0u16; 64];
        // SAFETY: as above; 50 characters are enough for a volume name.
        let found = unsafe {
            GetVolumeNameForVolumeMountPointW(mount_point.as_ptr(), name.as_mut_ptr(), name.len() as u32)
        };
        let length = name.iter().position(|unit| *unit == 0)?;
        (found != 0).then(|| String::from_utf16_lossy(&name[..length]))
    }

    fn seeks(volume: &str) -> Option<bool> {
        // Querying properties needs no access rights to the device's data.
        let device = std::fs::OpenOptions::new()
            .access_mode(0)
            .open(volume.trim_end_matches('\\'))
            .ok()?;
        let query = STORAGE_PROPERTY_QUERY {
            PropertyId: StorageDeviceSeekPenaltyProperty,
            QueryType: PropertyStandardQuery,
            AdditionalParameters: [0],
        };
        let mut answer = DEVICE_SEEK_PENALTY_DESCRIPTOR { Version: 0, Size: 0, IncursSeekPenalty: 1 };
        let mut returned = 0u32;
        // SAFETY: the buffers are live for the call and their sizes are exact.
        let answered = unsafe {
            DeviceIoControl(
                device.as_raw_handle() as _,
                IOCTL_STORAGE_QUERY_PROPERTY,
                (&query as *const STORAGE_PROPERTY_QUERY).cast(),
                std::mem::size_of::<STORAGE_PROPERTY_QUERY>() as u32,
                (&mut answer as *mut DEVICE_SEEK_PENALTY_DESCRIPTOR).cast(),
                std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>() as u32,
                &mut returned,
                std::ptr::null_mut(),
            )
        } != 0;
        (answered && returned as usize >= std::mem::size_of::<DEVICE_SEEK_PENALTY_DESCRIPTOR>())
            .then_some(answer.IncursSeekPenalty != 0)
    }
}

#[cfg(target_os = "linux")]
mod volume {
    use std::os::unix::fs::MetadataExt;
    use std::path::Path;

    pub fn on_separate_fast_drive(destination: &Path, system: &Path) -> Option<bool> {
        let device = device(destination)?;
        if device == self::device(system)? {
            return Some(false);
        }
        // Network and virtual filesystems have no block device here.
        let block = format!("/sys/dev/block/{}:{}", libc::major(device), libc::minor(device));
        // A partition's queue is described by its parent device.
        let rotational = ["queue/rotational", "../queue/rotational"].iter()
            .find_map(|entry| std::fs::read_to_string(Path::new(&block).join(entry)).ok())?;
        Some(rotational.trim() == "0")
    }

    /// The device of the closest existing folder; the destination may be new.
    fn device(path: &Path) -> Option<u64> {
        path.ancestors().find_map(|path| std::fs::metadata(path).ok()).map(|meta| meta.dev())
    }
}

#[cfg(not(any(windows, target_os = "linux")))]
mod volume {
    pub fn on_separate_fast_drive(_: &std::path::Path, _: &std::path::Path) -> Option<bool> {
        None
    }
}

/// Lets the ranges writing to one file share its syncs: a sync makes every
/// earlier write to the file durable, whichever range wrote it.
#[derive(Default)]
pub(crate) struct SyncGroup {
    requested: std::sync::atomic::AtomicU64,
    synced: tokio::sync::Mutex<u64>,
}

impl SyncGroup {
    /// Return once everything already written to `file` is durable.
    pub async fn sync(&self, file: &tokio::fs::File) -> io::Result<()> {
        use std::sync::atomic::Ordering;
        let request = self.requested.fetch_add(1, Ordering::AcqRel) + 1;
        let mut synced = self.synced.lock().await;
        if *synced < request {
            // Requests made up to now finished their writes before this sync.
            let covered = self.requested.load(Ordering::Acquire);
            file.sync_all().await?;
            *synced = covered;
        }
        Ok(())
    }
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
    async fn a_shared_directory_outlives_its_first_user() {
        let root = tempfile::tempdir().unwrap();
        let hidden = root.path().join(HIDDEN_DIR);
        let first = ScratchDir::open(hidden.clone()).await.unwrap();
        let second = ScratchDir::open(hidden.clone()).await.unwrap();
        drop(first);
        remove_if_unused(&hidden);
        assert!(hidden.exists(), "still in use");
        std::fs::write(hidden.join("other"), b"x").unwrap();
        drop(second);
        assert!(hidden.exists(), "not empty");
        std::fs::remove_file(hidden.join("other")).unwrap();
        remove_if_unused(&hidden);
        assert!(!hidden.exists());

        // A folder with another name belongs to the user or the application.
        let own = root.path().join("temp");
        drop(ScratchDir::open(own.clone()).await.unwrap());
        remove_if_unused(&own);
        assert!(own.exists());
    }

    #[test]
    fn one_volume_is_never_a_separate_drive() {
        let root = tempfile::tempdir().unwrap();
        assert!(!on_separate_fast_drive(&root.path().join("new/folder"), root.path()));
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
