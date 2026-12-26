use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use binstalk_types::fs::{FileLock, Fs, NamedTempFile, WriteDir};
use tracing::{debug, warn};

/// A [`WriteDir`] that removes the new files installed with it when dropped, unless
/// [`Self::keep`] is called. A file that replaced another is kept, with what it links to.
#[derive(Debug)]
pub(crate) struct RollbackDir<'a> {
    fs: &'a dyn Fs,
    dir: &'a dyn WriteDir,
    /// Each new file, with its target if it is a symlink.
    new_files: Mutex<BTreeMap<PathBuf, Option<PathBuf>>>,
}

impl<'a> RollbackDir<'a> {
    pub(crate) fn new(fs: &'a dyn Fs, dir: &'a dyn WriteDir) -> Self {
        Self {
            fs,
            dir,
            new_files: Mutex::default(),
        }
    }

    pub(crate) fn keep(self) {
        self.new_files.lock().unwrap().clear();
    }

    /// Only recorded once installed: what makes it fail may be that another process
    /// has installed it.
    fn install(
        &self,
        path: &Path,
        mut target: Option<PathBuf>,
        install: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let is_new = self
            .fs
            .symlink_metadata(path)
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        install()?;
        let mut new_files = self.new_files.lock().unwrap();
        if is_new {
            new_files.insert(path.to_owned(), target);
        } else {
            // The target can be a symlink too.
            while let Some(path) = target {
                target = new_files.remove(&path).flatten();
            }
        }
        Ok(())
    }
}

impl Drop for RollbackDir<'_> {
    fn drop(&mut self) {
        for path in self.new_files.get_mut().unwrap().keys() {
            match self.dir.remove_file(path) {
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
        self.install(to, None, || self.dir.install_file(from, to, overwrite))
    }

    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
        let path = link.parent().map(|dir| dir.join(target));
        self.install(link, path, || {
            self.dir.install_symlink(target, link, overwrite)
        })
    }

    fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>> {
        self.dir.uncancellable()
    }
}
