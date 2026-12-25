//! A temporary directory that is safe to drop in async code.
#![expect(clippy::disallowed_methods, reason = "used by `Fs`")]

use std::{ffi::OsStr, io, path::Path};

use tokio::runtime::Handle;

/// A temporary directory, removed when dropped.
///
/// Dropped on a tokio runtime, it is removed on the runtime's blocking pool:
/// removing a tree of files is blocking I/O, and can take a while for a
/// large one. The runtime waits for its blocking tasks when it shuts down,
/// so it is still removed before the process exits.
#[derive(Debug)]
pub struct TempDir(Option<tempfile::TempDir>);

impl TempDir {
    /// Create a directory in the system's temporary directory.
    ///
    /// WARNING: This is a blocking operation.
    pub fn new() -> io::Result<Self> {
        tempfile::TempDir::new().map(Self::from_inner)
    }

    /// Create a directory in `dir`.
    ///
    /// WARNING: This is a blocking operation.
    pub fn new_in(dir: impl AsRef<Path>) -> io::Result<Self> {
        tempfile::TempDir::new_in(dir).map(Self::from_inner)
    }

    /// Create a directory in `dir` whose name starts with `prefix`.
    ///
    /// WARNING: This is a blocking operation.
    pub fn with_prefix_in(prefix: impl AsRef<OsStr>, dir: impl AsRef<Path>) -> io::Result<Self> {
        tempfile::TempDir::with_prefix_in(prefix, dir).map(Self::from_inner)
    }

    fn from_inner(dir: tempfile::TempDir) -> Self {
        Self(Some(dir))
    }

    pub fn path(&self) -> &Path {
        // Only taken by drop.
        self.0.as_ref().unwrap().path()
    }

    /// Leave the directory there when dropped.
    pub fn keep(&mut self) {
        // Only taken by drop.
        self.0.as_mut().unwrap().disable_cleanup(true);
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let dir = self.0.take();
        if let Ok(handle) = Handle::try_current() {
            drop(handle.spawn_blocking(move || drop(dir)));
        }
    }
}
