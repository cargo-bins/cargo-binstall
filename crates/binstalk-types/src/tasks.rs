use std::{
    future::Future,
    ops::{Deref, DerefMut},
    pin::Pin,
    task::{Context, Poll},
    thread,
};

use tokio::{
    sync::oneshot,
    task::{JoinError, JoinHandle},
};

/// A [`JoinHandle`] that aborts its task when dropped.
#[derive(Debug)]
pub struct AutoAbortJoinHandle<T>(JoinHandle<T>);

impl<T> AutoAbortJoinHandle<T> {
    pub fn new(handle: JoinHandle<T>) -> Self {
        Self(handle)
    }
}

impl<T> AutoAbortJoinHandle<T>
where
    T: Send + 'static,
{
    pub fn spawn<F>(future: F) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        Self(tokio::spawn(future))
    }
}

impl<T> Drop for AutoAbortJoinHandle<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl<T> Deref for AutoAbortJoinHandle<T> {
    type Target = JoinHandle<T>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for AutoAbortJoinHandle<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> Future for AutoAbortJoinHandle<T> {
    type Output = Result<T, JoinError>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut Pin::into_inner(self).0).poll(cx)
    }
}

/// Run `f`, which waits for another process, e.g. for a file lock, on a thread
/// of its own.
///
/// Tokio waits for its blocking tasks on exit, so Ctrl-C would do nothing until
/// the other process is done. It doesn't wait for this thread, so `f` can be
/// killed at any point and must not do anything that has to be finished.
///
/// If this future is dropped, `f` goes on and its result is dropped.
pub async fn wait_on_thread<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    let (sender, receiver) = oneshot::channel();
    thread::spawn(move || {
        let _ = sender.send(f());
    });
    receiver.await.expect("only dropped if `f` panics")
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, time::Duration};

    use tokio::{runtime::Runtime, time::timeout};

    use super::*;

    #[test]
    fn exit_does_not_wait_for_the_thread() {
        let (release, released) = mpsc::channel::<()>();
        let (done, is_done) = mpsc::channel();

        thread::spawn(move || {
            let runtime = Runtime::new().unwrap();
            runtime
                .block_on(async {
                    timeout(
                        Duration::from_millis(10),
                        wait_on_thread(move || released.recv()),
                    )
                    .await
                })
                .unwrap_err();
            drop(runtime);
            done.send(()).unwrap();
        });

        let res = is_done.recv_timeout(Duration::from_secs(10));
        drop(release);
        res.expect("the runtime waits for the thread");
    }
}
