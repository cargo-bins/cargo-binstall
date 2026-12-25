//! The implementation of [`Fs`].

use std::{
    fs::{self, File},
    io,
    path::Path,
    thread,
};

use binstalk_types::fs::{Cancelled, FileLock, Fs, Lock};
use futures_executor::block_on;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;
use tracing::info;

/// The file system of the OS, until it is [cancelled](Self::cancel).
#[derive(Clone, Debug, Default)]
pub struct NativeFs(CancellationToken);

impl NativeFs {
    /// Every operation of this and its clones fails from now on, also one that is
    /// waiting for another process.
    pub fn cancel(&self) {
        self.0.cancel();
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

    /// Run `wait` on a thread of its own: a blocked thread can't be cancelled, and
    /// tokio waits for its blocking tasks on exit, but not for this one.
    fn wait<T: Send + 'static>(
        &self,
        wait: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let (sender, done) = oneshot::channel();
        thread::Builder::new().spawn(move || {
            let _ = sender.send(wait());
        })?;
        match block_on(self.0.run_until_cancelled(done)) {
            Some(res) => res.expect("only dropped by a panic"),
            None => Err(cancelled()),
        }
    }
}

/// Not of the kind [`io::ErrorKind::Interrupted`], for which the std tries again.
fn cancelled() -> io::Error {
    io::Error::other(Cancelled)
}

impl Fs for NativeFs {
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
                let (fs, path) = (self.clone(), path.to_owned());
                self.wait(move || fs.run(|| wait(options.open(&path)?)))?
            }
        };
        Ok(file.set_file_path(path))
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.run(|| fs::create_dir_all(path))
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use binstalk_types::{TempDir, errors::is_cancelled};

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
        fs.cancel();
        let res = receiver.recv_timeout(Duration::from_secs(10));
        drop(held);
        assert!(is_cancelled(&res.unwrap().unwrap_err().into()));
    }

    #[test]
    fn cancels_what_starts_later() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("new");
        let fs = NativeFs::default();
        fs.cancel();

        for res in [
            fs.create_dir_all(&path),
            fs.lock(&path, Lock::Exclusive).map(drop),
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
                fs.cancel();
                interrupted()
            })
            .unwrap_err();
        assert_eq!((count, is_cancelled(&err.into())), (1, true));
    }
}
