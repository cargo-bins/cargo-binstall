//! The implementation of [`Fs`].
#![expect(clippy::disallowed_methods, reason = "implements `Fs`")]

use std::{
    env,
    ffi::OsStr,
    fs::{self, File, Metadata, ReadDir},
    io,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
};

use atomic_file_install::{
    atomic_hard_link_file, atomic_hard_link_file_noclobber, atomic_install, atomic_symlink_file,
    atomic_symlink_file_noclobber,
};
use binstalk_types::{
    TempDir,
    fs::{FileLock, Fs, Lock, NamedTempFile, TempPath},
};
use futures_executor::block_on;
use tokio::sync::oneshot;
use tokio_util::sync::{CancellationToken, DropGuard};
use tracing::info;

/// The file system of the OS, until it is [cancelled](Self::cancel_on_drop).
#[derive(Clone, Debug, Default)]
pub struct NativeFs {
    cancelled: CancellationToken,
    /// Where [`Fs::create_temp_bin`] creates files, or in that of the system if `None`.
    ///
    /// Each of the files holds on to it, so it is removed after them: Windows can't remove
    /// a directory with open files in it.
    temp_bins: Option<Arc<TempBins>>,
}

#[derive(Debug)]
struct TempBins {
    dir: TempDir,
    keep: bool,
}

impl NativeFs {
    /// Create the files of [`Fs::create_temp_bin`] in `dir`. All are left there if `keep`.
    pub fn with_temp_bins_in(mut self, mut dir: TempDir, keep: bool) -> Self {
        if keep {
            dir.keep();
        }
        self.temp_bins = Some(Arc::new(TempBins { dir, keep }));
        self
    }

    /// Once the guard is dropped, every operation of this and its clones fails, also
    /// one that is waiting for another process.
    #[must_use = "it is cancelled at once if the guard is dropped"]
    pub fn cancel_on_drop(&self) -> DropGuard {
        self.cancelled.clone().drop_guard()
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
        // Without `temp_bins`, which this thread would keep from being removed on exit.
        let fs = Self {
            cancelled: self.cancelled.clone(),
            temp_bins: None,
        };
        thread::Builder::new().spawn(move || {
            let _ = sender.send(fs.run(op));
        })?;
        match block_on(self.cancelled.run_until_cancelled(done)) {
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

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.run(|| fs::remove_file(path))
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.run(|| fs::rename(from, to))
    }

    fn create_temp_dir(&self, prefix: &OsStr, dir: &Path) -> io::Result<TempDir> {
        self.run(|| TempDir::with_prefix_in(prefix, dir))
    }

    fn create_temp_file(&self, dir: &Path) -> io::Result<NamedTempFile> {
        // `tempfile` would mark it temporary on Windows, which an installed bin that is
        // a hard link to it would be too.
        let mut options = File::options();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);

        let (file, path) = self
            .run(|| tempfile::Builder::new().make_in(dir, |path| options.open(path)))?
            .into_parts();
        Ok(NamedTempFile {
            file,
            path: Box::new(NativeTempPath {
                path,
                fs: self.clone(),
            }),
        })
    }

    fn create_temp_bin(&self) -> io::Result<NamedTempFile> {
        let Some(TempBins { dir, keep }) = self.temp_bins.as_deref() else {
            return self.create_temp_file(&env::temp_dir());
        };
        let mut file = self.create_temp_file(dir.path())?;
        if *keep {
            file.path.keep();
        }
        Ok(file)
    }

    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        let install = if overwrite {
            atomic_hard_link_file
        } else {
            atomic_hard_link_file_noclobber
        };
        self.run(|| install(from, to))
    }

    fn move_file(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.run(|| atomic_install(from, to))
    }

    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
        let install = if overwrite {
            atomic_symlink_file
        } else {
            atomic_symlink_file_noclobber
        };
        self.run(|| install(target, link))
    }

    fn uncancellable(&self) -> io::Result<Box<dyn Fs>> {
        self.run(|| {
            Ok(Box::new(Self {
                cancelled: CancellationToken::new(),
                temp_bins: self.temp_bins.clone(),
            }) as _)
        })
    }
}

/// Removed when dropped also if `fs` is cancelled.
#[derive(Debug)]
struct NativeTempPath {
    // Dropped first: `fs` may hold the directory it is in.
    path: tempfile::TempPath,
    fs: NativeFs,
}

impl TempPath for NativeTempPath {
    fn path(&self) -> &Path {
        &self.path
    }

    fn keep(&mut self) {
        self.path.disable_cleanup(true);
    }

    fn persist(mut self: Box<Self>, to: &Path) -> io::Result<()> {
        // Not `tempfile`'s, which can't replace an open or read-only file on Windows.
        self.fs.rename(&self.path, to)?;
        self.keep();
        Ok(())
    }

    fn persist_noclobber(self: Box<Self>, to: &Path) -> io::Result<()> {
        let Self { fs, path } = *self;
        let mut path = Some(path);
        fs.run(|| {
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
        fs.cancelled.cancel();
        let res = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert_eq!(res.unwrap().unwrap_err().to_string(), "Cancelled");
    }

    #[test]
    fn cancels_what_starts_later() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new");
        let fs = NativeFs::default();
        fs.cancelled.cancel();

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
                fs.cancelled.cancel();
                interrupted()
            })
            .unwrap_err();
        assert_eq!((count, &*err.to_string()), (1, "Cancelled"));
    }

    #[test]
    fn temp_file_is_removed_unless_kept_or_persisted() {
        let dir = TempDir::new().unwrap();
        let fs = NativeFs::default();
        let [removed, mut kept, persisted, failed, mut replacing] =
            [(); 5].map(|()| fs.create_temp_file(dir.path()).unwrap());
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
        fs.lock_if_not_exist(&path).unwrap();
        assert_eq!(fs.read(&path).unwrap(), b"content");

        let _locked = fs.lock_if_exists(&path).unwrap().unwrap();
        fs.open_if_exists(&path).unwrap().unwrap();
    }

    #[test]
    fn temp_bins_are_removed_before_their_dir_unless_kept() {
        for keep in [false, true] {
            let dir = TempDir::new().unwrap();
            let path = dir.path().to_owned();
            let fs = NativeFs::default().with_temp_bins_in(dir, keep);
            let bins = [(); 2].map(|()| fs.create_temp_bin().unwrap());
            for bin in &bins {
                assert_eq!(bin.path().parent(), Some(&*path));
            }

            drop(fs);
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
    fn uncancellable_is_not_cancelled_later() {
        let dir = TempDir::new().unwrap();
        let fs = NativeFs::default();

        let uncancellable = fs.uncancellable().unwrap();
        drop(fs.cancel_on_drop());

        uncancellable.metadata(dir.path()).unwrap();
        fs.metadata(dir.path()).unwrap_err();
        fs.uncancellable().unwrap_err();
    }
}
