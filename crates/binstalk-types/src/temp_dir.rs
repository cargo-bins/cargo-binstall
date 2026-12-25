//! A temporary directory that is safe to drop in async code.
#![expect(clippy::disallowed_methods, reason = "used by `Fs`")]

use std::{
    ffi::OsStr,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Weak,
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
/// One made with [`TempDir::with_prefix_in_temp_dir`] holds on to the one it
/// is in, so that one is only removed after it.
#[derive(Debug)]
pub struct TempDir(Option<Arc<Inner>>);

/// A [`TempDir`] that does not keep it from being removed, see
/// [`TempDir::downgrade`].
#[derive(Clone, Debug)]
pub struct WeakTempDir(Weak<Inner>);

impl WeakTempDir {
    /// The [`TempDir`], unless it is removed or kept already.
    pub fn upgrade(&self) -> Option<TempDir> {
        self.0.upgrade().map(|inner| TempDir(Some(inner)))
    }
}

#[derive(Debug)]
struct Inner {
    dir: Option<tempfile::TempDir>,
    keep: AtomicBool,
    /// The one it is in, kept until it is removed.
    _outer: Option<TempDir>,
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

    /// Create a directory in `dir` whose name starts with `prefix`, removed
    /// before `dir` is: `dir` is only removed once every one made in it this
    /// way is. Removing both at once would race, which on Windows leaves
    /// `dir` behind.
    ///
    /// WARNING: This is a blocking operation.
    pub fn with_prefix_in_temp_dir(prefix: impl AsRef<OsStr>, dir: &TempDir) -> io::Result<Self> {
        let inner = tempfile::TempDir::with_prefix_in(prefix, dir.path())?;
        Ok(Self::with_outer(inner, Some(TempDir(dir.0.clone()))))
    }

    fn from_inner(dir: tempfile::TempDir) -> Self {
        Self::with_outer(dir, None)
    }

    fn with_outer(dir: tempfile::TempDir, outer: Option<TempDir>) -> Self {
        Self(Some(Arc::new(Inner {
            dir: Some(dir),
            keep: AtomicBool::new(false),
            _outer: outer,
        })))
    }

    pub fn path(&self) -> &Path {
        // Only taken by methods that consume `self`, and by drop.
        self.0.as_ref().unwrap().path()
    }

    /// A handle to it that does not keep it from being removed.
    pub fn downgrade(&self) -> WeakTempDir {
        WeakTempDir(Arc::downgrade(self.0.as_ref().unwrap()))
    }

    /// Keep the directory, returning its path.
    ///
    /// Ones made in it are still removed when dropped, and it is still
    /// removed with the one it is in.
    pub fn keep(self) -> PathBuf {
        let inner = self.0.as_ref().unwrap();
        inner.keep.store(true, Ordering::Relaxed);
        inner.path().to_owned()
    }

    /// Remove the directory now, unlike on drop returning any error.
    ///
    /// If ones made in it, or upgraded [`WeakTempDir`]s, are not dropped yet,
    /// it is removed once they are, as on drop.
    ///
    /// WARNING: This is a blocking operation.
    pub fn close(mut self) -> io::Result<()> {
        match Arc::into_inner(self.0.take().unwrap()) {
            Some(mut inner) => inner.dir.take().unwrap().close(),
            None => Ok(()),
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
        // Only the last one removes it.
        if let Some(inner) = self.0.take().and_then(Arc::into_inner) {
            // A kept one has nothing to remove: drop the one it is in now.
            if inner.keep.load(Ordering::Relaxed) {
                return drop(inner);
            }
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
        let inner = TempDir::with_prefix_in_temp_dir("inner", &outer).unwrap();

        outer.close().unwrap();
        assert!(inner.path().exists());

        drop(inner);
        assert!(!outer_path.exists());
    }

    #[test]
    fn weak_does_not_keep_it() {
        let dir = TempDir::new().unwrap();
        let weak = dir.downgrade();
        let path = dir.path().to_owned();

        dir.close().unwrap();
        assert!(!path.exists());
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn dropped_handles_do_not_defer_close() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        // Drops would go to the blocking pool, which is what used to defer close.
        let _guard = rt.enter();
        let outer = TempDir::new().unwrap();
        let path = outer.path().to_owned();
        drop(outer.downgrade().upgrade());
        TempDir::with_prefix_in_temp_dir("inner", &outer)
            .unwrap()
            .keep();

        outer.close().unwrap();
        assert!(!path.exists());
    }
}
