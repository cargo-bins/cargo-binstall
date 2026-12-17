use std::{
    future::Future,
    ops::{Deref, DerefMut},
    pin::Pin,
    task::{Context, Poll},
};

use futures_util::FutureExt;
use tokio::task::JoinHandle;

use crate::errors::{Exit, Exn, Result, ResultExt};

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
    type Output = Result<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut Pin::into_inner(self).0)
            .poll(cx)
            .map(|res| res.or_raise_err(Exit::TaskJoin))
    }
}

impl<T> AutoAbortJoinHandle<Result<T, Exn>> {
    pub fn flattened_join(self) -> impl Future<Output = Result<T>> {
        self.map(Result::flatten)
    }
}

/// [`tokio::task::spawn_blocking`] for an `f` that may fail. A join error is
/// tagged with [`Exit::TaskJoin`].
pub fn spawn_blocking<T, F>(f: F) -> impl Future<Output = Result<T>>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).map(|res| res.or_raise_err(Exit::TaskJoin).flatten())
}
