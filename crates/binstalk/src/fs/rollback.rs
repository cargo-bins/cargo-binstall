use std::{
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use binstalk_types::fs::{FileLock, Fs, NamedTempFile, WriteDir};
use tracing::{debug, warn};

/// A [`WriteDir`] that removes all that was installed with it when dropped, unless
/// [`Self::keep`] is called or it replaced something: an older version may be a link to
/// what was installed.
#[derive(Debug)]
pub(crate) struct RollbackDir<'a> {
    fs: &'a dyn Fs,
    dir: &'a dyn WriteDir,
    /// `None` if all is kept.
    installed: Mutex<Option<Vec<PathBuf>>>,
}

impl<'a> RollbackDir<'a> {
    pub(crate) fn new(fs: &'a dyn Fs, dir: &'a dyn WriteDir) -> Self {
        Self {
            fs,
            dir,
            installed: Mutex::new(Some(Vec::new())),
        }
    }

    pub(crate) fn keep(&self) {
        *self.installed.lock().unwrap() = None;
    }

    /// Only recorded once installed: what makes it fail may be that another process
    /// has installed it.
    fn install(
        &self,
        path: &Path,
        overwrite: bool,
        install: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        // Without `overwrite` nothing is replaced.
        let is_new = !overwrite
            || self
                .fs
                .symlink_metadata(path)
                .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        install()?;
        if !is_new {
            self.keep();
        } else if let Some(installed) = &mut *self.installed.lock().unwrap() {
            installed.push(path.to_owned());
        }
        Ok(())
    }
}

impl Drop for RollbackDir<'_> {
    fn drop(&mut self) {
        for path in self.installed.get_mut().unwrap().take().unwrap_or_default() {
            match self.dir.remove_file(&path) {
                Ok(()) => debug!("Removed '{}'", path.display()),
                Err(err) => warn!("Failed to remove '{}': {err}", path.display()),
            }
        }
    }
}

impl WriteDir for RollbackDir<'_> {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.dir.create_dir_all(path)
    }

    fn lock(&self, path: &Path) -> io::Result<FileLock> {
        self.dir.lock(path)
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        self.dir.create_temp_file()
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.dir.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.dir.remove_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.dir.rename(from, to)
    }

    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        self.install(to, overwrite, || self.dir.install_file(from, to, overwrite))
    }

    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
        self.install(link, overwrite, || {
            self.dir.install_symlink(target, link, overwrite)
        })
    }

    fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>> {
        self.dir.uncancellable()
    }
}
