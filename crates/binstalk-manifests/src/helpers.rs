use std::{fs, io, path::Path};

use binstalk_types::errors::{Result, ResultExt};
use fs_lock::FileLock;
use tracing::info;

/// Return exclusively locked file that is readable and writable.
///
/// Blocks until the lock is available, see [`lock`].
pub(crate) fn create_if_not_exist(path: &Path) -> Result<FileLock> {
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .and_then(|file| {
            lock(
                FileLock::new_try_exclusive(file),
                FileLock::new_exclusive,
                path,
            )
        })
        .or_raise_msg(format_args!("Failed to open {}", path.display()))
}

/// Return the file locked for reading, or `None` if there is none.
///
/// Blocks until the lock is available, see [`lock`].
pub(crate) fn open_if_exists(path: &Path) -> Result<Option<FileLock>> {
    match fs::File::open(path) {
        Ok(file) => lock(FileLock::new_try_shared(file), FileLock::new_shared, path).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
    .or_raise_msg(format_args!("Failed to open {}", path.display()))
}

/// Wait with `wait` if `try_lock`, the result of trying to, says that another
/// process holds the lock, logging it so that a waiting run does not look
/// stuck.
fn lock(
    try_lock: std::result::Result<FileLock, (fs::File, Option<io::Error>)>,
    wait: fn(fs::File) -> io::Result<FileLock>,
    path: &Path,
) -> io::Result<FileLock> {
    let file_lock = match try_lock {
        Ok(file_lock) => file_lock,
        Err((_, Some(err))) => return Err(err),
        Err((file, None)) => {
            info!("Blocking waiting for file lock on {}", path.display());
            wait(file)?
        }
    };

    Ok(file_lock.set_file_path(path))
}
