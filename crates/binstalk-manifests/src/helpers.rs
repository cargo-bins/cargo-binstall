use std::{io, path::Path};

use binstalk_types::{
    errors::{Result, ResultExt},
    fs::{FileLock, Fs, Lock},
};

/// Return exclusively locked file that is readable and writable.
///
/// Blocks until the lock is available, see [`Fs::lock`].
pub(crate) fn create_if_not_exist(fs: &dyn Fs, path: &Path) -> Result<FileLock> {
    fs.lock(path, Lock::Exclusive)
        .or_raise_msg(format_args!("Failed to open {}", path.display()))
}

/// Return the file locked for reading, or `None` if there is none.
///
/// Blocks until the lock is available, see [`Fs::lock`].
pub(crate) fn open_if_exists(fs: &dyn Fs, path: &Path) -> Result<Option<FileLock>> {
    match fs.lock(path, Lock::Shared) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
    .or_raise_msg(format_args!("Failed to open {}", path.display()))
}
