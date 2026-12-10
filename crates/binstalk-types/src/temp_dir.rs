//! A temporary directory that is safe to drop in async code.

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::runtime::Handle;

/// A temporary directory, removed when dropped.
///
/// Dropped on a tokio runtime, it is removed on the runtime's blocking pool:
/// removing a tree of files is blocking I/O, and can take a while for a
/// large one. The runtime waits for its blocking tasks when it shuts down,
/// so it is still removed before the process exits.
///
/// One created inside another one is removed before it: the outer one is
/// only removed once every one inside it is. Removing both at once would
/// race, which on Windows leaves the outer one behind. The outer one is
/// found by its `path()`, so only paths built from that are linked.
#[derive(Debug)]
pub struct TempDir(Option<Arc<Inner>>);

#[derive(Debug)]
struct Inner {
    dir: Option<tempfile::TempDir>,
    keep: AtomicBool,
    /// The one it is in, kept until it is removed.
    _outer: Option<Arc<Inner>>,
}

impl Inner {
    fn path(&self) -> &Path {
        // Only taken by `TempDir::close` and drop.
        self.dir.as_ref().unwrap().path()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(dir) = self.dir.take()
            && *self.keep.get_mut()
        {
            let _ = dir.keep();
        }
        // Otherwise `dir` was removed above, before `_outer` is released.
    }
}

/// The temporary directories that are not removed yet, to find the one a
/// new one is in.
static LIVE: Mutex<Vec<(PathBuf, Weak<Inner>)>> = Mutex::new(Vec::new());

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
        let path = dir.path().to_owned();
        let mut live = LIVE.lock().unwrap();
        live.retain(|(_, inner)| inner.strong_count() > 0);
        // The innermost live one it is in. It keeps the others upgraded here
        // alive through `_outer`, so dropping them under the lock removes nothing.
        let outer = live
            .iter()
            .filter(|(outer, _)| path.starts_with(outer))
            .filter_map(|(outer, inner)| Some((outer, inner.upgrade()?)))
            .max_by_key(|(outer, _)| outer.components().count())
            .map(|(_, inner)| inner);
        let inner = Arc::new(Inner {
            dir: Some(dir),
            keep: AtomicBool::new(false),
            _outer: outer,
        });
        live.push((path, Arc::downgrade(&inner)));
        Self(Some(inner))
    }

    pub fn path(&self) -> &Path {
        // Only taken by methods that consume `self`, and by drop.
        self.0.as_ref().unwrap().path()
    }

    /// Keep the directory, returning its path.
    ///
    /// Ones inside it are still removed when dropped, and it is still removed
    /// with the one it is in.
    pub fn keep(self) -> PathBuf {
        let inner = self.0.as_ref().unwrap();
        inner.keep.store(true, Ordering::Relaxed);
        inner.path().to_owned()
    }

    /// Remove the directory now, unlike on drop returning any error.
    ///
    /// If ones inside it are not removed yet, it is removed once they are,
    /// as on drop.
    ///
    /// WARNING: This is a blocking operation.
    pub fn close(mut self) -> io::Result<()> {
        match Arc::try_unwrap(self.0.take().unwrap()) {
            Ok(mut inner) => inner.dir.take().unwrap().close(),
            Err(inner) => {
                drop(inner);
                Ok(())
            }
        }
    }
}

impl AsRef<Path> for TempDir {
    fn as_ref(&self) -> &Path {
        self.path()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Some(inner) = self.0.take() {
            match Handle::try_current() {
                Ok(handle) => drop(handle.spawn_blocking(move || drop(inner))),
                Err(_) => drop(inner),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outer_is_removed_after_inner() {
        let outer = TempDir::new().unwrap();
        let outer_path = outer.path().to_owned();
        let inner = TempDir::new_in(outer.path()).unwrap();

        outer.close().unwrap();
        assert!(inner.path().exists());

        drop(inner);
        assert!(!outer_path.exists());
    }
}
