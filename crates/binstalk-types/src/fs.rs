//! The file system, implemented by `binstalk::fs`.

use std::{fmt, io, path::Path};

pub use fs_lock::FileLock;

/// How to lock a file, see [`Fs::lock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    /// To read it.
    Shared,
    /// To read and write it. It is created if it doesn't exist.
    Exclusive,
}

/// The file system. All of its operations block, and fail once it is cancelled.
pub trait Fs: fmt::Debug + Send + Sync {
    /// Open and lock the file, waiting for other processes that hold the lock.
    fn lock(&self, path: &Path, lock: Lock) -> io::Result<FileLock>;

    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
}
