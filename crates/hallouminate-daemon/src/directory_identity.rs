//! Tells a directory from another one that later takes the same path.

use std::path::Path;

/// Volume and file number of a directory. The migration proof stores this
/// type, so its fields are a persisted format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DirectoryIdentity {
    dev: u64,
    ino: u64,
}

/// Reads the metadata and identity of `path` without following a symlink.
#[cfg(unix)]
pub(crate) fn directory_metadata(
    path: &Path,
) -> std::io::Result<(std::fs::Metadata, DirectoryIdentity)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::symlink_metadata(path)?;
    let identity = DirectoryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    };
    Ok((metadata, identity))
}

/// Reads the metadata and identity of `path` without following a symlink.
#[cfg(windows)]
pub(crate) fn directory_metadata(
    path: &Path,
) -> std::io::Result<(std::fs::Metadata, DirectoryIdentity)> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    let information = winapi_util::file::information(&file)?;
    let identity = DirectoryIdentity {
        dev: information.volume_serial_number(),
        ino: information.file_index(),
    };
    Ok((file.metadata()?, identity))
}
