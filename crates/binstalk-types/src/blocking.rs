use std::{
    error, fmt,
    future::Future,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use tokio::task::{JoinError, spawn_blocking};

/// Passed to a function that blocks, to tell it when to stop.
///
/// Async code gets one from [`Blocking::run`]. [`Blocking::default`] is for
/// code that isn't async, and is never cancelled.
///
/// Tokio can't stop a blocking task, and waits for it before the program
/// exits. So what can take long has to stop by itself: wait with
/// [`sleep`](Self::sleep), and [`check`](Self::check) between steps, where
/// stopping leaves nothing half done.
#[derive(Debug, Default)]
pub struct Blocking(Arc<AtomicBool>);

impl Blocking {
    /// Run `f` on a thread that may block, cancelling it when the future is
    /// dropped.
    pub fn run<T: Send + 'static>(
        f: impl FnOnce(&Self) -> T + Send + 'static,
    ) -> impl Future<Output = Result<T, JoinError>> {
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel_on_drop = CancelOnDrop(cancelled.clone());
        let task = spawn_blocking(move || f(&Self(cancelled)));
        async move {
            let _cancel_on_drop = cancel_on_drop;
            task.await
        }
    }

    pub fn check(&self) -> Result<(), Cancelled> {
        if self.0.load(Ordering::Relaxed) {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }

    /// Sleep for `duration`, failing if it is cancelled, which is only checked
    /// before and after: keep it short.
    pub fn sleep(&self, duration: Duration) -> Result<(), Cancelled> {
        self.check()?;
        thread::sleep(duration);
        self.check()
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// [`Blocking`] was cancelled. Nobody waits for the result any more.
#[derive(Debug)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("cancelled")
    }
}

impl error::Error for Cancelled {}

impl From<Cancelled> for io::Error {
    fn from(err: Cancelled) -> Self {
        Self::other(err)
    }
}
