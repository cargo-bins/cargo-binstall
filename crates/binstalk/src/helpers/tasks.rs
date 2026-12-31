pub use binstalk_types::tasks::AutoAbortJoinHandle;

use futures_util::FutureExt;

use crate::errors::{JoinResultExt, Result};

/// [`tokio::task::spawn_blocking`] for an `f` that may fail. A join error is
/// tagged with [`Exit::TaskJoin`](crate::errors::Exit::TaskJoin).
pub(crate) fn spawn_blocking<T, F>(f: F) -> impl Future<Output = Result<T>>
where
    F: FnOnce() -> Result<T> + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f).map(|res| res.or_raise_join().flatten())
}
