//! The implementation of [`Fs`].
#![expect(clippy::disallowed_methods, reason = "implements `Fs`")]

use std::{
    env,
    fs::{self, File, Metadata, ReadDir},
    io, mem,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use atomic_file_install::{
    atomic_hard_link_file, atomic_hard_link_file_noclobber, atomic_install, atomic_symlink_file,
    atomic_symlink_file_noclobber,
};
use binstalk_types::fs::{Cancelled, FileLock, Fs, NamedTempFile, TempDir, TempPath, WriteDir};
use futures_executor::block_on;
use normalize_path::NormalizePath;
use tokio::{
    runtime::Handle,
    sync::{OwnedRwLockReadGuard, RwLock, oneshot},
};
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::info;

mod rollback;
pub(crate) use rollback::RollbackDir;

/// The file system of the OS, until it is [cancelled](Self::cancel_on_drop).
#[derive(Clone, Debug, Default)]
pub struct NativeFs {
    cancelled: CancellationToken,
    /// Locked to read by all that is uncancellable, and to write once cancelled.
    unfinished: Arc<RwLock<()>>,
    /// Of `unfinished`, if this is uncancellable.
    guard: Option<Arc<OwnedRwLockReadGuard<()>>>,
}

impl NativeFs {
    /// Once the guard is dropped, every operation of this and its clones fails, also
    /// one that is waiting for another process.
    #[must_use = "it is cancelled at once if the guard is dropped"]
    pub fn cancel_on_drop(&self) -> DropGuard {
        self.cancelled.clone().drop_guard()
    }

    /// Cancel this and its clones, and wait for what is [uncancellable](Fs::uncancellable).
    /// After that, all threads that still use this can be abandoned.
    pub async fn cancel_and_wait(&self) {
        self.cancelled.cancel();
        // Never unlocked, so nothing uncancellable starts later.
        mem::forget(self.unfinished.clone().write_owned().await);
    }

    /// What can write to `dir`, until this is cancelled.
    pub fn write_dir(&self, dir: impl Into<PathBuf>) -> NativeWriteDir {
        NativeWriteDir {
            fs: self.clone(),
            dir: dir.into(),
        }
    }

    fn to_uncancellable(&self) -> io::Result<Self> {
        if self.guard.is_some() {
            return Ok(self.clone());
        }
        self.run(|| {
            let guard = self.unfinished.clone().try_read_owned();
            Ok(Self {
                cancelled: CancellationToken::new(),
                unfinished: self.unfinished.clone(),
                guard: Some(Arc::new(guard.map_err(|_| cancelled())?)),
            })
        })
    }

    /// Every operation is done by this: it is not started once cancelled, and one
    /// that a signal interrupts is only done again if that didn't cancel it.
    fn run<T>(&self, mut op: impl FnMut() -> io::Result<T>) -> io::Result<T> {
        while !self.cancelled.is_cancelled() {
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
        match block_on(self.cancelled.run_until_cancelled(done)) {
            Some(res) => res.expect("only dropped by a panic"),
            None => Err(cancelled()),
        }
    }

    /// To read the file, or if `exclusive` to write it too, which creates it.
    fn lock(&self, path: &Path, exclusive: bool) -> io::Result<FileLock> {
        let mut options = File::options();
        options.read(true);
        let (try_lock, wait): (fn(_) -> _, fn(_) -> _) = if exclusive {
            options.write(true).create(true).truncate(false);
            (FileLock::new_try_exclusive, FileLock::new_exclusive)
        } else {
            (FileLock::new_try_shared, FileLock::new_shared)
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

    /// Create a directory in `dir` whose name starts with `prefix`. It, and all created
    /// in it, is left there when dropped if `keep`.
    pub fn create_temp_dir(
        &self,
        prefix: &str,
        dir: &Path,
        keep: bool,
    ) -> io::Result<NativeTempDir> {
        self.create_temp_dir_in(prefix, dir, keep, None)
    }

    /// `parent` is `dir`, if that is one too.
    fn create_temp_dir_in(
        &self,
        prefix: &str,
        dir: &Path,
        keep: bool,
        parent: Option<NativeTempDir>,
    ) -> io::Result<NativeTempDir> {
        let mut builder = tempfile::Builder::new();
        builder.prefix(prefix).disable_cleanup(keep);
        let temp_dir = self.run(|| builder.tempdir_in(dir))?;
        Ok(NativeTempDir(Arc::new(TempDirInner {
            dir: self.write_dir(temp_dir.path()),
            temp_dir: Some(temp_dir),
            keep,
            parent,
        })))
    }
}

/// Not of the kind [`io::ErrorKind::Interrupted`], for which the std tries again.
fn cancelled() -> io::Error {
    io::Error::other(Cancelled)
}

impl Fs for NativeFs {
    fn open(&self, path: &Path) -> io::Result<File> {
        self.run(|| File::open(path))
    }

    fn lock_shared(&self, path: &Path) -> io::Result<FileLock> {
        self.lock(path, false)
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

    fn create_temp_git_dir(&self) -> io::Result<Arc<dyn TempDir>> {
        self.create_temp_dir("cargo-binstall-git", &env::temp_dir(), false)
            .map(|dir| Arc::new(dir) as _)
    }

    fn uncancellable(&self) -> io::Result<Box<dyn Fs>> {
        self.to_uncancellable().map(|fs| Box::new(fs) as _)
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
        // Also only what is normalized already, as `a/..` is elsewhere if `a` is a symlink.
        // That refuses the directory itself too: the empty rest is normalized to `.`.
        let in_dir = path
            .strip_prefix(&self.dir)
            .is_ok_and(|path| path.try_normalize().is_some_and(|normal| normal == path));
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
    fn create_temp_file_with(&self, temp_dir: Option<NativeTempDir>) -> io::Result<NamedTempFile> {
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
        self.fs.lock(path, true)
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        self.create_temp_file_with(None)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.run(path, || fs::remove_file(path))
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.run(path, || fs::remove_dir_all(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.check(from)?;
        self.run(to, || fs::rename(from, to))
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
        let fs = self.fs.to_uncancellable()?;
        Ok(Box::new(fs.write_dir(&self.dir)))
    }
}

/// See [`NativeFs::create_temp_dir`].
#[derive(Clone, Debug)]
pub struct NativeTempDir(Arc<TempDirInner>);

#[derive(Debug)]
struct TempDirInner {
    dir: NativeWriteDir,
    /// Removes `dir`.
    temp_dir: Option<tempfile::TempDir>,
    keep: bool,
    /// The one it is in, only removed after it.
    parent: Option<NativeTempDir>,
}

impl TempDir for NativeTempDir {
    fn path(&self) -> &Path {
        &self.0.dir.dir
    }

    fn create_temp_dir(&self, prefix: &str) -> io::Result<Arc<dyn TempDir>> {
        // It could lead out of here otherwise.
        if Path::new(prefix).file_name() != Some(prefix.as_ref()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{prefix:?} is no file name"),
            ));
        }
        let TempDirInner { dir, keep, .. } = &*self.0;
        dir.fs
            .create_temp_dir_in(prefix, &dir.dir, *keep, Some(self.clone()))
            .map(|dir| Arc::new(dir) as _)
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        let mut file = self.0.dir.create_temp_file_with(Some(self.clone()))?;
        if self.0.keep {
            file.path.keep();
        }
        Ok(file)
    }
}

impl Drop for TempDirInner {
    fn drop(&mut self) {
        // Dropped in this order.
        let dirs = (self.temp_dir.take(), self.parent.take());
        // Not removed on a thread for async code. The runtime waits for its blocking
        // tasks when it shuts down, so that is done before the process exits.
        if let Ok(handle) = Handle::try_current() {
            drop(handle.spawn_blocking(move || drop(dirs)));
        }
    }
}

/// Removed when dropped also once cancelled.
#[derive(Debug)]
struct NativeTempPath {
    // Dropped before `_temp_dir`, which it is in.
    path: tempfile::TempPath,
    _temp_dir: Option<NativeTempDir>,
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
    use std::{io::Write, pin::pin, sync::mpsc, time::Duration};

    use binstalk_types::errors::is_cancelled;
    use tokio::{runtime::Runtime, time::timeout};

    use super::*;

    #[test]
    fn cancels_waiting_for_a_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let held = NativeFs::default().lock(&path, true).unwrap();

        let fs = NativeFs::default();
        let (sender, receiver) = mpsc::channel();
        thread::spawn({
            let (fs, path) = (fs.clone(), path.clone());
            move || sender.send(fs.lock_shared(&path))
        });
        receiver
            .recv_timeout(Duration::from_millis(100))
            .unwrap_err();
        fs.cancelled.cancel();
        let res = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert!(is_cancelled(&res.unwrap().unwrap_err().into()));
    }

    #[test]
    fn cancels_what_starts_later() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new");
        let fs = NativeFs::default();
        let write_dir = fs.write_dir(dir.path());
        fs.cancelled.cancel();

        for res in [
            write_dir.create_dir_all(&path),
            write_dir.lock(&path).map(drop),
        ] {
            assert!(is_cancelled(&res.unwrap_err().into()));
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
                fs.cancelled.cancel();
                interrupted()
            })
            .unwrap_err();
        assert_eq!((count, is_cancelled(&err.into())), (1, true));
    }

    #[test]
    fn temp_file_is_removed_unless_kept_or_persisted() {
        let dir = tempfile::tempdir().unwrap();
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
        fs.cancelled.cancel();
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
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file");
        let fs = NativeFs::default();

        assert!(fs.open_if_exists(&path).unwrap().is_none());
        assert!(fs.lock_if_exists(&path).unwrap().is_none());
        let write_dir = fs.write_dir(dir.path());
        write_dir
            .lock_if_not_exist(&path)
            .unwrap()
            .write_all(b"content")
            .unwrap();
        // This doesn't empty it.
        write_dir.lock_if_not_exist(&path).unwrap();
        assert_eq!(fs.read(&path).unwrap(), b"content");

        let _locked = fs.lock_if_exists(&path).unwrap().unwrap();
        fs.open_if_exists(&path).unwrap().unwrap();
    }

    #[test]
    fn temp_dir_is_removed_after_what_is_in_it_unless_kept() {
        // On a runtime it is removed by its blocking tasks, which it waits for.
        for (keep, runtime) in [(false, false), (false, true), (true, false), (true, true)] {
            let root = tempfile::tempdir().unwrap();
            let runtime = runtime.then(|| Runtime::new().unwrap());
            let guard = runtime.as_ref().map(|runtime| runtime.enter());

            let outer = NativeFs::default()
                .create_temp_dir("outer", root.path(), keep)
                .unwrap();
            let outer_path = outer.path().to_owned();
            let inner = outer.create_temp_dir("inner").unwrap();
            let inner_path = inner.path().to_owned();
            let files = [(); 2].map(|()| inner.create_temp_file().unwrap());
            assert_eq!(inner_path.parent(), Some(&*outer_path));

            drop((outer, inner));
            for file in &files {
                assert_eq!(file.path().parent(), Some(&*inner_path));
                assert!(file.path().exists());
            }
            drop(files);
            drop(guard);
            drop(runtime);

            assert_eq!(outer_path.exists(), keep);
            if keep {
                assert_eq!(fs::read_dir(&inner_path).unwrap().count(), 2);
            }
        }
    }

    #[test]
    fn only_writes_in_the_dir() {
        let root = tempfile::tempdir().unwrap();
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
            path.join("a/../to"),
            PathBuf::from("from"),
        ] {
            for res in [
                (dir.create_temp_file().unwrap().path).persist(&outside),
                (dir.create_temp_file().unwrap().path).persist_noclobber(&outside),
                dir.create_dir_all(&outside),
                dir.lock(&outside).map(drop),
                dir.remove_file(&outside),
                dir.remove_dir_all(&outside),
                dir.rename(&outside, &path.join("to")),
                dir.rename(&path.join("to"), &outside),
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
                dir.remove_dir_all(&itself),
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
    fn temp_dir_is_only_created_in_its_parent() {
        let root = tempfile::tempdir().unwrap();
        let outer = NativeFs::default()
            .create_temp_dir("outer", root.path(), false)
            .unwrap();

        for prefix in ["../inner", "/inner", "inner/", ".."] {
            let err = outer.create_temp_dir(prefix).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{prefix}");
        }
    }

    #[tokio::test]
    async fn cancel_waits_for_what_is_uncancellable() {
        let fs = NativeFs::default();
        let first = fs.uncancellable().unwrap();
        let second = first.uncancellable().unwrap();

        let mut cancel = pin!(fs.cancel_and_wait());
        for uncancellable in [first, second] {
            timeout(Duration::from_millis(50), &mut cancel)
                .await
                .unwrap_err();
            // Also while it is waited for.
            uncancellable.uncancellable().unwrap();
        }
        timeout(Duration::from_secs(10), cancel).await.unwrap();

        let err = fs.uncancellable().unwrap_err();
        assert!(is_cancelled(&err.into()));
    }

    #[test]
    fn uncancellable_is_not_cancelled_later() {
        let dir = tempfile::tempdir().unwrap();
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
