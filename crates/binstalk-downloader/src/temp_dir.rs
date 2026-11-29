//! A temporary directory that is safe to drop in async code.

use std::{
    io,
    path::{Path, PathBuf},
};

use tokio::runtime::Handle;

/// A [`tempfile::TempDir`] that, dropped on a tokio runtime, is removed on its
/// blocking pool: removing a tree of files is blocking I/O, and can take a
/// while for a large one.
///
/// The runtime waits for its blocking tasks when it shuts down, so it is
/// still removed before the process exits.
#[derive(Debug)]
pub struct TempDir(Option<tempfile::TempDir>);

impl TempDir {
    /// Create a directory in `dir` whose name starts with `prefix`.
    ///
    /// WARNING: This is a blocking operation.
    pub fn with_prefix_in(prefix: &str, dir: &Path) -> io::Result<Self> {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir_in(dir)
            .map(Self::from)
    }

    pub fn path(&self) -> &Path {
        self.inner().path()
    }

    /// Keep the directory, returning its path.
    pub fn keep(mut self) -> PathBuf {
        self.0.take().unwrap().keep()
    }

    /// Remove the directory now, unlike on drop returning any error.
    ///
    /// WARNING: This is a blocking operation.
    pub fn close(mut self) -> io::Result<()> {
        self.0.take().unwrap().close()
    }

    fn inner(&self) -> &tempfile::TempDir {
        // Only taken by methods that consume `self`.
        self.0.as_ref().unwrap()
    }
}

impl From<tempfile::TempDir> for TempDir {
    fn from(dir: tempfile::TempDir) -> Self {
        Self(Some(dir))
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            match Handle::try_current() {
                Ok(handle) => drop(handle.spawn_blocking(move || drop(dir))),
                Err(_) => drop(dir),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removed_on_drop_without_a_runtime() {
        let dir = TempDir::from(tempfile::tempdir().unwrap());
        let path = dir.path().to_owned();
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn removed_on_drop_in_async_code() {
        let rt = tokio::runtime::Builder::new_multi_thread().build().unwrap();
        let path = rt.block_on(async {
            let dir = TempDir::from(tempfile::tempdir().unwrap());
            std::fs::write(dir.path().join("file"), b"x").unwrap();
            dir.path().to_owned()
        });
        // Waits for the blocking pool.
        drop(rt);
        assert!(!path.exists());
    }
}
