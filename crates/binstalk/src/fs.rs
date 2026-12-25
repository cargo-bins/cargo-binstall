//! The implementation of [`Fs`].
#![expect(clippy::disallowed_methods, reason = "implements `Fs`")]

use std::{
    ffi::OsStr,
    fs::{self, File, Metadata, ReadDir},
    io,
    path::{Component, Path, PathBuf},
    sync::Arc,
    thread,
};

use atomic_file_install::{
    atomic_hard_link_file, atomic_hard_link_file_noclobber, atomic_install, atomic_symlink_file,
    atomic_symlink_file_noclobber,
};
use binstalk_types::{
    TempDir,
    fs::{FileLock, Fs, Lock, NamedTempFile, TempBins, TempPath, WriteDir},
};
use futures_executor::block_on;
use tokio::sync::oneshot;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::info;

/// The file system of the OS, until it is [cancelled](Self::cancel_on_drop).
#[derive(Clone, Debug, Default)]
pub struct NativeFs(CancellationToken);

impl NativeFs {
    /// Once the guard is dropped, every operation of this and its clones fails, also
    /// one that is waiting for another process.
    #[must_use = "it is cancelled at once if the guard is dropped"]
    pub fn cancel_on_drop(&self) -> DropGuard {
        self.0.clone().drop_guard()
    }

    /// What can write to `dir`, until this is cancelled.
    pub fn write_dir(&self, dir: impl Into<PathBuf>) -> NativeWriteDir {
        NativeWriteDir {
            fs: self.clone(),
            dir: dir.into(),
        }
    }

    /// Every operation is done by this: it is not started once cancelled, and one
    /// that a signal interrupts is only done again if that didn't cancel it.
    fn run<T>(&self, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        while !self.0.is_cancelled() {
            match op() {
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                res => return res,
            }
        }
        Err(cancelled())
    }

    /// [`Self::run`] an `op` that waits for another process, on a thread of its own: a
    /// blocked thread can't be cancelled, and tokio waits for its blocking tasks on
    /// exit, but not for this one.
    fn run_and_wait<T: Send + 'static>(
        &self,
        op: impl FnMut() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let (sender, done) = oneshot::channel();
        let fs = self.clone();
        thread::Builder::new().spawn(move || {
            let _ = sender.send(fs.run(op));
        })?;
        match block_on(self.0.run_until_cancelled(done)) {
            Some(res) => res.expect("only dropped by a panic"),
            None => Err(cancelled()),
        }
    }
}

/// Not of the kind [`io::ErrorKind::Interrupted`], for which the std tries again.
fn cancelled() -> io::Error {
    io::Error::other("Cancelled")
}

impl Fs for NativeFs {
    fn open(&self, path: &Path) -> io::Result<File> {
        self.run(|| File::open(path))
    }

    fn open_or_create(&self, path: &Path) -> io::Result<File> {
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        self.run(|| options.open(path))
    }

    fn lock(&self, path: &Path, lock: Lock) -> io::Result<FileLock> {
        let mut options = File::options();
        options.read(true);
        let (try_lock, wait): (fn(_) -> _, fn(_) -> _) = match lock {
            Lock::Shared => (FileLock::new_try_shared, FileLock::new_shared),
            Lock::Exclusive => {
                options.write(true).create(true).truncate(false);
                (FileLock::new_try_exclusive, FileLock::new_exclusive)
            }
        };
        let locked = self.run(|| match try_lock(options.open(path)?) {
            Ok(file) => Ok(Some(file)),
            Err((_, None)) => Ok(None),
            Err((_, Some(err))) => Err(err),
        })?;
        let file = match locked {
            Some(file) => file,
            None => {
                info!("Blocking waiting for file lock on {}", path.display());
                let path = path.to_owned();
                self.run_and_wait(move || wait(options.open(&path)?))?
            }
        };
        Ok(file.set_file_path(path))
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        self.run(|| fs::read(path))
    }

    fn read_dir(&self, path: &Path) -> io::Result<ReadDir> {
        self.run(|| fs::read_dir(path))
    }

    fn metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.run(|| fs::metadata(path))
    }

    fn symlink_metadata(&self, path: &Path) -> io::Result<Metadata> {
        self.run(|| fs::symlink_metadata(path))
    }

    fn canonicalize(&self, path: &Path) -> io::Result<PathBuf> {
        self.run(|| fs::canonicalize(path))
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.run(|| fs::create_dir_all(path))
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.run(|| fs::remove_dir_all(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.run(|| fs::rename(from, to))
    }

    fn create_temp_dir(&self, prefix: &OsStr, dir: &Path) -> io::Result<TempDir> {
        self.run(|| TempDir::with_prefix_in(prefix, dir))
    }

    fn uncancellable(&self) -> io::Result<Box<dyn Fs>> {
        self.run(|| Ok(Box::new(Self::default()) as _))
    }
}

/// See [`NativeFs::write_dir`].
#[derive(Clone, Debug)]
pub struct NativeWriteDir {
    fs: NativeFs,
    dir: PathBuf,
}

impl NativeWriteDir {
    /// Fails unless `path` is in the directory, which it isn't itself.
    fn check(&self, path: &Path) -> io::Result<()> {
        let in_dir = path != self.dir
            && path.strip_prefix(&self.dir).is_ok_and(|path| {
                (path.components()).all(|component| matches!(component, Component::Normal(_)))
            });
        if in_dir {
            Ok(())
        } else {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("{} is not in {}", path.display(), self.dir.display()),
            ))
        }
    }

    /// [`NativeFs::run`] an `op` that writes to `path`.
    fn run<T>(&self, path: &Path, op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        self.check(path)?;
        self.fs.run(op)
    }

    /// Like [`WriteDir::install_file`] with `overwrite`, but `from` is gone if it could be
    /// moved. Not in the trait: `from` can be anywhere, so this can remove any file.
    pub fn move_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.run(to, || atomic_install(from, to))
    }

    /// `temp_dir`, if this is one, is only removed after the file.
    fn create_temp_file_with(&self, temp_dir: Option<Arc<TempDir>>) -> io::Result<NamedTempFile> {
        // `tempfile` would mark it temporary on Windows, which an installed bin that is
        // a hard link to it would be too.
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

        let (file, path) = self
            .fs
            .run(|| tempfile::Builder::new().make_in(&self.dir, |path| options.open(path)))?
            .into_parts();
        Ok(NamedTempFile {
            file,
            path: Box::new(NativeTempPath {
                path,
                _temp_dir: temp_dir,
                dir: self.clone(),
            }),
        })
    }
}

impl WriteDir for NativeWriteDir {
    fn path(&self) -> &Path {
        &self.dir
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        if path != self.dir {
            self.check(path)?;
        }
        self.fs.run(|| fs::create_dir_all(path))
    }

    fn lock(&self, path: &Path) -> io::Result<FileLock> {
        self.check(path)?;
        self.fs.lock(path, Lock::Exclusive)
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        self.create_temp_file_with(None)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.run(path, || fs::remove_file(path))
    }

    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        let install = if overwrite {
            atomic_hard_link_file
        } else {
            atomic_hard_link_file_noclobber
        };
        self.run(to, || install(from, to))
    }

    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
        let install = if overwrite {
            atomic_symlink_file
        } else {
            atomic_symlink_file_noclobber
        };
        self.run(link, || install(target, link))
    }

    fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>> {
        self.fs
            .run(|| Ok(Box::new(NativeFs::default().write_dir(&self.dir)) as _))
    }
}

/// Creates files in a directory which is removed once this and all of them are dropped,
/// or left there with all files that were in it.
#[derive(Debug)]
pub struct NativeTempBins {
    dir: NativeWriteDir,
    temp_dir: Arc<TempDir>,
    keep: bool,
}

impl NativeTempBins {
    /// Create the files in `dir`, and leave everything there if `keep`.
    pub fn new(fs: NativeFs, mut dir: TempDir, keep: bool) -> Self {
        if keep {
            dir.keep();
        }
        Self {
            dir: fs.write_dir(dir.path()),
            temp_dir: Arc::new(dir),
            keep,
        }
    }
}

impl TempBins for NativeTempBins {
    fn create_temp_bin(&self) -> io::Result<NamedTempFile> {
        let mut file = self
            .dir
            .create_temp_file_with(Some(self.temp_dir.clone()))?;
        if self.keep {
            file.path.keep();
        }
        Ok(file)
    }
}

/// Removed when dropped also once cancelled.
#[derive(Debug)]
struct NativeTempPath {
    // Dropped before `_temp_dir`, which it is in.
    path: tempfile::TempPath,
    _temp_dir: Option<Arc<TempDir>>,
    /// What it can be persisted in.
    dir: NativeWriteDir,
}

impl TempPath for NativeTempPath {
    fn path(&self) -> &Path {
        &self.path
    }

    fn open(&self) -> io::Result<File> {
        self.dir.fs.open(&self.path)
    }

    fn keep(&mut self) {
        self.path.disable_cleanup(true);
    }

    fn persist(mut self: Box<Self>, to: &Path) -> io::Result<()> {
        // Not `tempfile`'s, which can't replace an open or read-only file on Windows.
        self.dir.run(to, || fs::rename(&self.path, to))?;
        self.keep();
        Ok(())
    }

    fn persist_noclobber(self: Box<Self>, to: &Path) -> io::Result<()> {
        let Self {
            path,
            _temp_dir,
            dir,
        } = *self;
        let mut path = Some(path);
        dir.run(to, || {
            let to_persist = path.take().expect("put back if it fails");
            to_persist.persist_noclobber(to).map_err(|err| {
                path = Some(err.path);
                err.error
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{io::Write, sync::mpsc, time::Duration};

    use super::*;

    #[test]
    fn cancels_waiting_for_a_lock() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        let held = NativeFs::default().lock(&path, Lock::Exclusive).unwrap();

        let fs = NativeFs::default();
        let (sender, receiver) = mpsc::channel();
        thread::spawn({
            let (fs, path) = (fs.clone(), path.clone());
            move || sender.send(fs.lock(&path, Lock::Shared))
        });
        receiver
            .recv_timeout(Duration::from_millis(100))
            .unwrap_err();
        fs.0.cancel();
        let res = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert_eq!(res.unwrap().unwrap_err().to_string(), "Cancelled");
    }

    #[test]
    fn cancels_what_starts_later() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new");
        let fs = NativeFs::default();
        fs.0.cancel();

        for res in [
            fs.create_dir_all(&path),
            fs.lock(&path, Lock::Exclusive).map(drop),
        ] {
            assert_eq!(res.unwrap_err().to_string(), "Cancelled");
        }
        assert!(!path.exists());
    }

    #[test]
    fn interrupted_is_done_again_unless_cancelled() {
        let interrupted = || Err::<(), _>(io::ErrorKind::Interrupted.into());
        let fs = NativeFs::default();

        let mut results = [interrupted(), Ok(())].into_iter();
        fs.run(|| results.next().unwrap()).unwrap();

        let mut count = 0;
        let err = fs
            .run(|| {
                count += 1;
                fs.0.cancel();
                interrupted()
            })
            .unwrap_err();
        assert_eq!((count, &*err.to_string()), (1, "Cancelled"));
    }

    #[test]
    fn temp_file_is_removed_unless_kept_or_persisted() {
        let dir = TempDir::new().unwrap();
        let fs = NativeFs::default();
        let write_dir = fs.write_dir(dir.path());
        let [removed, mut kept, persisted, failed, mut replacing] =
            [(); 5].map(|()| write_dir.create_temp_file().unwrap());
        let kept_path = kept.path().to_owned();
        #[cfg(unix)]
        assert_eq!(
            std::os::unix::fs::PermissionsExt::mode(&kept.file.metadata().unwrap().permissions())
                & 0o777,
            0o600
        );
        let to = dir.path().join("persisted");

        kept.path.keep();
        drop(kept);
        persisted.path.persist_noclobber(&to).unwrap();
        failed.path.persist_noclobber(&to).unwrap_err();
        replacing.file.write_all(b"new").unwrap();
        replacing.path.persist(&to).unwrap();
        assert_eq!(fs.read(&to).unwrap(), b"new");
        fs.0.cancel();
        drop(removed);

        let mut left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        left.sort();
        let mut expected = [kept_path, to];
        expected.sort();
        assert_eq!(left, expected);
    }

    #[test]
    fn opens_only_if_exists_or_creates() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("file");
        let fs = NativeFs::default();

        assert!(fs.open_if_exists(&path).unwrap().is_none());
        assert!(fs.lock_if_exists(&path).unwrap().is_none());
        fs.create_if_not_exist(&path)
            .unwrap()
            .write_all(b"content")
            .unwrap();
        // Neither empties it.
        fs.create_if_not_exist(&path).unwrap();
        fs.write_dir(dir.path()).lock_if_not_exist(&path).unwrap();
        assert_eq!(fs.read(&path).unwrap(), b"content");

        let _locked = fs.lock_if_exists(&path).unwrap().unwrap();
        fs.open_if_exists(&path).unwrap().unwrap();
    }

    #[test]
    fn temp_bins_are_removed_before_their_dir_unless_kept() {
        for keep in [false, true] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().to_owned();
            let temp_bins = NativeTempBins::new(NativeFs::default(), dir, keep);
            let bins = [(); 2].map(|()| temp_bins.create_temp_bin().unwrap());
            for bin in &bins {
                assert_eq!(bin.path().parent(), Some(&*path));
            }

            drop(temp_bins);
            for bin in &bins {
                assert!(bin.path().exists());
            }
            drop(bins);
            assert_eq!(path.exists(), keep);
            if keep {
                assert_eq!(fs::read_dir(&path).unwrap().count(), 2);
                fs::remove_dir_all(&path).unwrap();
            }
        }
    }

    #[test]
    fn only_writes_in_the_dir() {
        let root = TempDir::new().unwrap();
        let from = root.path().join("from");
        fs::write(&from, "new").unwrap();
        let path = root.path().join("dir");
        let dir = NativeFs::default().write_dir(&path);
        dir.create_dir_all(dir.path()).unwrap();

        for outside in [
            from.clone(),
            root.path().join("dir2"),
            path.join("../from"),
            path.join("a/../../from"),
            PathBuf::from("from"),
        ] {
            for res in [
                (dir.create_temp_file().unwrap().path).persist(&outside),
                (dir.create_temp_file().unwrap().path).persist_noclobber(&outside),
                dir.create_dir_all(&outside),
                dir.lock(&outside).map(drop),
                dir.remove_file(&outside),
                dir.install_file(&from, &outside, true),
                dir.move_file(&from, &outside),
                dir.install_symlink(&from, &outside, true),
            ] {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{outside:?}");
            }
        }
        for itself in [path.clone(), path.join(""), path.join(".")] {
            for res in [
                dir.remove_file(&itself),
                dir.install_file(&from, &itself, true),
                dir.install_symlink(&from, &itself, true),
            ] {
                let err = res.unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{itself:?}");
            }
        }
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);

        let to = path.join("to");
        dir.install_file(&from, &to, false).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        dir.install_file(&from, &to, false).unwrap_err();
        dir.remove_file(&to).unwrap();
        dir.move_file(&from, &to).unwrap();
        assert!(!from.exists());
    }

    #[test]
    fn uncancellable_is_not_cancelled_later() {
        let dir = TempDir::new().unwrap();
        let fs = NativeFs::default();

        let write_dir = fs.write_dir(dir.path());
        let path = dir.path().join("file");
        fs::write(&path, "").unwrap();

        let uncancellable = fs.uncancellable().unwrap();
        let uncancellable_dir = write_dir.uncancellable().unwrap();
        drop(fs.cancel_on_drop());

        uncancellable.metadata(dir.path()).unwrap();
        fs.metadata(dir.path()).unwrap_err();
        fs.uncancellable().unwrap_err();
        write_dir.remove_file(&path).unwrap_err();
        write_dir.uncancellable().unwrap_err();
        uncancellable_dir.remove_file(&path).unwrap();
    }
}
