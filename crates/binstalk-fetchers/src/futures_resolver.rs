use std::{future::Future, pin::Pin};

use binstalk_types::errors::{Exn, FrameExt, Result};
use tokio::sync::mpsc;
use tracing::{debug, warn};

/// Given multiple futures with output = `Result<Option<T>>`,
/// returns the first `Ok(Some(_))`, or the first `Err(_)` that
/// [`FuturesResolver::resolve`] is told is fatal, warning about the first of
/// the other errors if there is neither.
pub struct FuturesResolver<T> {
    rx: mpsc::Receiver<Result<T>>,
    tx: mpsc::Sender<Result<T>>,
}

impl<T> Default for FuturesResolver<T> {
    fn default() -> Self {
        // We only need the first one, so the channel is of size 1.
        let (tx, rx) = mpsc::channel(1);
        Self { tx, rx }
    }
}

impl<T: Send + 'static> FuturesResolver<T> {
    /// Insert new future into this resolver, they will start running
    /// right away.
    pub fn push<Fut>(&self, fut: Fut)
    where
        Fut: Future<Output = Result<Option<T>>> + Send + 'static,
    {
        // Boxed, so that the task is the same for every `Fut`, and `fut` is
        // not moved again to be pinned, which would keep room for it twice.
        tokio::spawn(Self::spawn_inner(Box::pin(fut), self.tx.clone()));
    }

    async fn spawn_inner(
        fut: Pin<Box<dyn Future<Output = Result<Option<T>>> + Send>>,
        tx: mpsc::Sender<Result<T>>,
    ) {
        let res = tokio::select! {
            biased;

            _ = tx.closed() => return,
            res = fut => res,
        };

        if let Some(res) = res.transpose() {
            // Wait for the slot: an error queued first must not displace a
            // success. Sending fails only once the receiver is dropped,
            // i.e. after resolution or cancellation.
            tx.send(res).await.ok();
        }
    }

    /// Insert multiple futures into this resolver, they will start running
    /// right away.
    pub fn extend<Fut, Iter>(&self, iter: Iter)
    where
        Fut: Future<Output = Result<Option<T>>> + Send + 'static,
        Iter: IntoIterator<Item = Fut>,
    {
        iter.into_iter().for_each(|fut| self.push(fut));
    }

    /// Return the resolution, or the first error that `is_fatal`, which
    /// stops the futures still running.
    pub fn resolve(
        self,
        is_fatal: impl Fn(&Exn) -> bool,
    ) -> impl Future<Output = Result<Option<T>>> {
        let mut rx = self.rx;
        drop(self.tx);

        async move {
            let mut first_err = None;
            loop {
                match rx.recv().await {
                    Some(Ok(ret)) => return Ok(Some(ret)),
                    Some(Err(err)) if is_fatal(&err) => return Err(err),
                    Some(Err(err)) => {
                        debug!("Failed to check for a package: {}", err.display_chain());
                        first_err.get_or_insert(err);
                    }
                    None => {
                        // Normally all fail for the same reason.
                        if let Some(err) = first_err {
                            warn!("Failed to check for a package: {}", err.display_chain());
                        }
                        return Ok(None);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod test {
    use binstalk_types::message;

    use super::*;

    fn err(msg: &'static str) -> Exn {
        Exn::from(message!("{msg}"))
    }

    /// A failed candidate's error holding the channel's only slot must not
    /// make a later success get dropped.
    #[tokio::test]
    async fn success_after_queued_error() {
        let resolver = FuturesResolver::<u8>::default();
        resolver.tx.send(Err(err("failed"))).await.unwrap();

        let success = Box::pin(async { Ok(Some(42)) });
        let send = FuturesResolver::spawn_inner(success, resolver.tx.clone());
        // Poll the success before resolve frees the slot.
        let ((), resolved) = tokio::join!(biased; send, resolver.resolve(|_| false));
        assert_eq!(resolved.unwrap(), Some(42));
    }

    /// A fatal error is returned, and stops the futures still running.
    #[tokio::test]
    async fn fatal_error_stops_the_others() {
        let resolver = FuturesResolver::<u8>::default();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel::<()>();
        resolver.push(async move {
            // Sent once this future is dropped, never finished.
            let _dropped = dropped_tx;
            started_tx.send(()).unwrap();
            std::future::pending::<()>().await;
            Ok(Some(1))
        });
        started_rx.await.unwrap();
        resolver.push(async { Err(err("ignored")) });
        resolver.push(async { Err(err("fatal")) });

        let resolved = resolver.resolve(|err| err.to_string() == "fatal").await;
        assert_eq!(resolved.unwrap_err().to_string(), "fatal");
        // The pending one was dropped.
        assert!(dropped_rx.await.is_err());
    }
}
