//! The file system, implemented by `binstalk::fs`.

use std::{
    error, fmt,
    fs::{File, Metadata, ReadDir},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

pub use fs_lock::FileLock;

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

    /// Open the file to read and write it. It is created if it doesn't exist.
    fn open_or_create(&self, path: &Path) -> io::Result<File>;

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

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;

    /// Create a directory to clone a git repository to. Where is up to the file system.
    fn create_temp_git_dir(&self) -> io::Result<Arc<dyn TempDir>>;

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

    /// [`Self::open_or_create`], with the path in the error.
    #[cfg(feature = "exn")]
    fn create_if_not_exist(&self, path: &Path) -> Result<File> {
        opened(path, self.open_or_create(path))
    }

    /// The file to read it, or `None` if there is none.
    #[cfg(feature = "exn")]
    fn open_if_exists(&self, path: &Path) -> Result<Option<File>> {
        opened(path, if_exists(self.open(path)))
    }

    /// The file locked for reading, or `None` if there is none.
    #[cfg(feature = "exn")]
    fn lock_if_exists(&self, path: &Path) -> Result<Option<FileLock>> {
        opened(path, if_exists(self.lock(path, Lock::Shared)))
    }
}

#[cfg(feature = "exn")]
fn opened<T>(path: &Path, res: io::Result<T>) -> Result<T> {
    res.or_raise_msg(format_args!("Failed to open {}", path.display()))
}

#[cfg(feature = "exn")]
fn if_exists<T>(res: io::Result<T>) -> io::Result<Option<T>> {
    match res {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// What can write to one directory. Its path has to be the start of each path written to,
/// as it is, and no `..` may follow: anything else is an error. Symlinks in the directory
/// are followed, so what is written to may still be elsewhere, and on Windows a running
/// program that is replaced is moved to the temporary directory.
pub trait WriteDir: fmt::Debug + Send + Sync {
    /// The directory. It may not exist yet.
    fn path(&self) -> &Path;

    /// Also creates the parents of the directory itself.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Like [`Fs::lock`] with [`Lock::Exclusive`].
    fn lock(&self, path: &Path) -> io::Result<FileLock>;

    /// Create a file right in the directory, which only the user can read and write. It
    /// can only be persisted in the directory too.
    fn create_temp_file(&self) -> io::Result<NamedTempFile>;

    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Install the file `from`, which can be anywhere, as `to`, both the same file if
    /// possible, or else a copy. It fails if `to` exists, unless `overwrite`.
    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()>;

    /// Install `link` as a symlink to `target`, or like [`Self::install_file`] if no
    /// symlink can be made.
    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()>;

    /// See [`Fs::uncancellable`].
    fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>>;

    /// The file locked for reading and writing, created if there is none.
    #[cfg(feature = "exn")]
    fn lock_if_not_exist(&self, path: &Path) -> Result<FileLock> {
        opened(path, self.lock(path))
    }
}

/// A temporary directory, which can only create what is in it, such as what is extracted
/// of a package.
///
/// It is removed once it and everything created by it is dropped, unless the
/// implementation keeps it. It can be dropped in async code, although removing it blocks.
pub trait TempDir: fmt::Debug + Send + Sync {
    fn path(&self) -> &Path;

    /// Create a directory in it whose name starts with `prefix`, which is an error of the
    /// kind [`io::ErrorKind::InvalidInput`] if it is no file name.
    fn create_temp_dir(&self, prefix: &str) -> io::Result<Arc<dyn TempDir>>;

    /// Create a file in it, as [`WriteDir::create_temp_file`] does.
    fn create_temp_file(&self) -> io::Result<NamedTempFile>;
}

/// A file made by [`WriteDir::create_temp_file`] or [`TempDir`], removed when dropped.
pub struct NamedTempFile {
    // Dropped first: Windows can't remove an open file.
    pub file: File,
    pub path: Box<dyn TempPath>,
}

/// Only the path: packages are logged with all of their files.
impl fmt::Debug for NamedTempFile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("NamedTempFile").field(&self.path()).finish()
    }
}

impl NamedTempFile {
    pub fn path(&self) -> &Path {
        self.path.path()
    }

    /// Open it again, only to read it.
    ///
    /// A program can't be run while it is open for writing (`ETXTBSY`), also under the
    /// name of another hard link.
    pub fn reopen_to_read(self) -> io::Result<Self> {
        let Self { file, path } = self;
        drop(file);
        let file = path.open()?;
        Ok(Self { file, path })
    }
}

/// The path of a [`NamedTempFile`], which is removed when this is dropped.
pub trait TempPath: fmt::Debug + Send + Sync {
    fn path(&self) -> &Path;

    /// Open the file again, only to read it.
    fn open(&self) -> io::Result<File>;

    /// Leave the file there when dropped.
    fn keep(&mut self);

    /// Move the file to `to`, replacing that if it exists.
    fn persist(self: Box<Self>, to: &Path) -> io::Result<()>;

    /// Like [`Self::persist`], but fails if `to` exists.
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
