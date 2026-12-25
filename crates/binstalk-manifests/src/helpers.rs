use std::{fs, io, path::Path, time::Duration};

use binstalk_types::{
    Blocking,
    errors::{Result, ResultExt},
};
use fs_lock::FileLock;
use tracing::info;

/// Return exclusively locked file that is readable and writable.
///
/// Blocks until the lock is available, see [`lock`].
pub(crate) fn create_if_not_exist(blocking: &Blocking, path: &Path) -> Result<FileLock> {
    fs::File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .and_then(|file| lock(blocking, file, FileLock::new_try_exclusive, path))
        .or_raise_msg(format_args!("Failed to open {}", path.display()))
}

/// Return the file locked for reading, or `None` if there is none.
///
/// Blocks until the lock is available, see [`lock`].
pub(crate) fn open_if_exists(blocking: &Blocking, path: &Path) -> Result<Option<FileLock>> {
    match fs::File::open(path) {
        Ok(file) => lock(blocking, file, FileLock::new_try_shared, path).map(Some),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
    .or_raise_msg(format_args!("Failed to open {}", path.display()))
}

/// Gives the file back if another process holds the lock.
type TryLock = fn(fs::File) -> std::result::Result<FileLock, (fs::File, Option<io::Error>)>;

/// Lock `file` with `try_lock`, waiting if another process holds the lock.
/// That is logged, so that a waiting run does not look stuck.
fn lock(
    blocking: &Blocking,
    mut file: fs::File,
    try_lock: TryLock,
    path: &Path,
) -> io::Result<FileLock> {
    let mut waiting = false;
    loop {
        file = match try_lock(file) {
            Ok(file_lock) => return Ok(file_lock.set_file_path(path)),
            Err((_, Some(err))) => return Err(err),
            Err((file, None)) => file,
        };
        if !waiting {
            info!("Blocking waiting for file lock on {}", path.display());
            waiting = true;
        }
        blocking.sleep(Duration::from_millis(100))?;
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::TempDir;
    use tokio::time::timeout;

    use super::*;

    #[tokio::test]
    async fn waiting_for_a_lock_can_be_cancelled() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("f");
        let _held = create_if_not_exist(&Blocking::default(), &path).unwrap();

        let (sender, ended) = tokio::sync::oneshot::channel();
        let waiting = Blocking::run(move |blocking| {
            let _ = sender.send(create_if_not_exist(blocking, &path).map(drop));
        });
        assert!(timeout(Duration::from_millis(300), waiting).await.is_err());
        // Dropped by `timeout`, which cancelled it. Without that it would wait
        // forever, so fail instead.
        let ended = timeout(Duration::from_secs(5), ended).await;
        assert!(ended.unwrap().unwrap().is_err());
    }
}
