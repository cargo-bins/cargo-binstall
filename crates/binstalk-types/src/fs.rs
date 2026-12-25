//! The file system, implemented by `binstalk::fs`.

use std::{
    error,
    ffi::OsStr,
    fmt,
    fs::{File, Metadata, ReadDir},
    io,
    path::{Path, PathBuf},
};

pub use fs_lock::FileLock;

use crate::TempDir;
#[cfg(feature = "exn")]
use crate::errors::{Result, ResultExt};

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
///
/// Files are read and written through the [`File`] it opens, which is not checked.
pub trait Fs: fmt::Debug + Send + Sync {
    /// Open the file to read it.
    fn open(&self, path: &Path) -> io::Result<File>;

    /// Open and lock the file, waiting for other processes that hold the lock.
    fn lock(&self, path: &Path, lock: Lock) -> io::Result<FileLock>;

    /// The content of the file, in a buffer of its size, so that no copy of a secret in
    /// it is left. Only best effort: one of unknown size, such as a pipe, makes it grow.
    fn read(&self, path: &Path) -> io::Result<Vec<u8>>;

    fn read_dir(&self, path: &Path) -> io::Result<ReadDir>;

    /// Follows symlinks.
    fn metadata(&self, path: &Path) -> io::Result<Metadata>;

    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata>;

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf>;

    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;

    fn remove_file(&self, path: &Path) -> io::Result<()>;

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Create a directory in `dir` whose name starts with `prefix`.
    fn create_temp_dir(&self, prefix: &OsStr, dir: &Path) -> io::Result<TempDir>;

    /// Create a file in `dir`, which only the user can read and write.
    fn create_temp_file(&self, dir: &Path) -> io::Result<NamedTempFile>;

    /// Install the file `from` as `to`, both the same file if possible, or else a copy.
    /// It fails if `to` exists, unless `overwrite`.
    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()>;

    /// Like [`Self::install_file`] with `overwrite`, but `from` is gone if it could be
    /// moved.
    fn move_file(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Install `link` as a symlink to `target`, or like [`Self::install_file`] if no
    /// symlink can be made.
    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()>;

    /// The same file system, but not cancelled with this one, for operations that are
    /// only right together. It fails if this one is cancelled already, so one to clean up
    /// with is made before what it cleans up.
    fn uncancellable(&self) -> io::Result<Box<dyn Fs>>;

    /// `false` also if it fails, such as once cancelled.
    fn exists(&self, path: &Path) -> bool {
        self.metadata(path).is_ok()
    }

    /// `false` also if it fails, such as once cancelled.
    fn is_file(&self, path: &Path) -> bool {
        self.metadata(path).is_ok_and(|metadata| metadata.is_file())
    }

    /// The file locked for reading and writing, created if there is none.
    #[cfg(feature = "exn")]
    fn create_if_not_exist(&self, path: &Path) -> Result<FileLock> {
        self.lock(path, Lock::Exclusive)
            .or_raise_msg(format_args!("Failed to open {}", path.display()))
    }

    /// The file locked for reading, or `None` if there is none.
    #[cfg(feature = "exn")]
    fn open_if_exists(&self, path: &Path) -> Result<Option<FileLock>> {
        match self.lock(path, Lock::Shared) {
            Ok(file) => Ok(Some(file)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
        .or_raise_msg(format_args!("Failed to open {}", path.display()))
    }
}

/// A file made by [`Fs::create_temp_file`], removed when dropped.
#[derive(Debug)]
pub struct NamedTempFile {
    // Dropped first: Windows can't remove an open file.
    pub file: File,
    pub path: Box<dyn TempPath>,
}

impl NamedTempFile {
    pub fn path(&self) -> &Path {
        self.path.path()
    }
}

/// The path of a [`NamedTempFile`], which is removed when this is dropped.
pub trait TempPath: fmt::Debug + Send + Sync {
    fn path(&self) -> &Path;

    /// Leave the file there when dropped.
    fn keep(&mut self);

    /// Move the file to `to`, failing if that exists.
    fn persist_noclobber(self: Box<Self>, to: &Path) -> io::Result<()>;
}

/// In the [`io::Error`] of an operation of a [`Fs`] that is cancelled, see
/// `errors::is_cancelled`.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Cancelled")
    }
}

impl error::Error for Cancelled {}
