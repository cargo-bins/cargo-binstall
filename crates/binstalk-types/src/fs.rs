//! The file system, implemented by `binstalk::fs`.

use std::{error, fmt, io, path::Path, sync::Arc};

pub use fs_lock::FileLock;

use crate::errors::{Error, FrameExt};

/// How to lock a file, see [`Fs::lock`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lock {
    /// To read it.
    Shared,
    /// To read and write it. It is created if it doesn't exist.
    Exclusive,
}

/// The file system. All of its operations block, and fail with [`Cancelled`] once it
/// is cancelled.
pub trait Fs: fmt::Debug + Send + Sync {
    /// Open and lock the file, waiting for other processes that hold the lock.
    fn lock(&self, path: &Path, lock: Lock) -> io::Result<FileLock>;

    fn create_dir_all(&self, path: &Path) -> io::Result<()>;
}

/// In the [`io::Error`] of an operation of a [`Fs`] that is cancelled, see
/// [`is_cancelled`].
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cancelled")
    }
}

impl error::Error for Cancelled {}

/// Whether it failed as the [`Fs`] is cancelled, so nothing else should be tried.
pub fn is_cancelled(err: &Error) -> bool {
    let is_cancelled = |err: &io::Error| err.get_ref().is_some_and(|err| err.is::<Cancelled>());

    err.any(is_cancelled)
        // From `errors::from_io`.
        || err.any(|err: &Arc<io::Error>| is_cancelled(err))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::errors::{ResultExt, from_io};

    #[test]
    fn finds_cancelled_in_any_io_error() {
        for from in [Error::from, from_io] {
            let failed =
                |err| is_cancelled(&Err::<(), _>(from(err)).or_raise_simple_msg("").unwrap_err());

            assert!(failed(io::Error::other(Cancelled)));
            assert!(!failed(io::Error::other("other")));
            assert!(!failed(io::ErrorKind::NotFound.into()));
        }
    }
}
