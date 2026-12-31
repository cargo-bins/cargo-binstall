use std::{
    num::{NonZeroI32, NonZeroUsize},
    thread::available_parallelism,
};

use jobslot::{Acquired, AsyncAcquireClient, Client};
use once_cell::sync::OnceCell;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::errors::{IoResultExt, Result};

/// The jobserver shared by all `cargo install` that binstall runs: the one
/// inherited, e.g. from `make`, or one of our own.
#[derive(Debug)]
pub struct LazyJobserverClient {
    /// Goes into `client` on first use: that needs the tokio runtime, which
    /// isn't there yet in `new`.
    inherited: Option<Client>,
    client: OnceCell<AsyncAcquireClient>,
    /// The job that binstall may run without acquiring a token, if the
    /// jobserver is inherited, given to one of its children.
    implicit_token: Semaphore,
    jobs: Option<NonZeroI32>,
}

/// The right to run one child, given back on drop.
#[derive(Debug)]
#[expect(dead_code, reason = "only kept to be dropped")]
pub(crate) enum JobToken<'a> {
    Implicit(SemaphorePermit<'a>),
    Acquired(Acquired),
}

impl LazyJobserverClient {
    /// This must be called at the start of the program since
    /// `Client::from_env` requires that.
    #[allow(clippy::new_without_default)]
    pub fn new() -> Self {
        // Safety:
        //
        // Client::from_env is unsafe because from_raw_fd is unsafe.
        // It doesn't do anything that is actually unsafe, like
        // dereferencing pointer.
        Self::with_inherited(unsafe { Client::from_env() })
    }

    fn with_inherited(inherited: Option<Client>) -> Self {
        Self {
            implicit_token: Semaphore::new(inherited.is_some().into()),
            inherited,
            client: OnceCell::new(),
            jobs: None,
        }
    }

    /// The limit of our own jobserver, as in Cargo's `build.jobs`: a negative
    /// one is added to the number of CPUs, which is also the default.
    ///
    /// As in Cargo, an inherited jobserver keeps its own limit.
    pub fn with_jobs(self, jobs: Option<NonZeroI32>) -> Self {
        Self { jobs, ..self }
    }

    /// Creating the client only makes a fifo (a semaphore on Windows), so it
    /// doesn't block.
    fn get(&self) -> Result<&AsyncAcquireClient> {
        self.client.get_or_try_init(|| {
            let client = match &self.inherited {
                Some(client) => client.clone(),
                None => Client::new(limit(self.jobs)).or_raise_io()?,
            };

            AsyncAcquireClient::new(client).or_raise_io()
        })
    }

    /// Wait until one more child may run.
    ///
    /// The child must be given the client and the token kept until it exits:
    /// it runs one job without acquiring a token for it.
    ///
    /// # Panics
    ///
    /// On unix, if the tokio runtime doesn't have io enabled.
    pub(crate) async fn acquire(&self) -> Result<(&Client, JobToken<'_>)> {
        let client = self.get()?;

        let token = tokio::select! {
            // Never leave the implicit token idle if both are free.
            biased;

            permit = self.implicit_token.acquire() => {
                JobToken::Implicit(permit.expect("the semaphore is never closed"))
            }
            token = client.acquire() => JobToken::Acquired(token.or_raise_io()?),
        };
        Ok((client, token))
    }
}

fn limit(jobs: Option<NonZeroI32>) -> usize {
    let cpus = available_parallelism().map_or(1, NonZeroUsize::get);

    match jobs.map(NonZeroI32::get) {
        None => cpus,
        Some(jobs @ 1..) => jobs as usize,
        // E.g. `-1` leaves one CPU free.
        Some(jobs) => cpus.saturating_sub(jobs.unsigned_abs() as usize).max(1),
    }
}

#[cfg(test)]
mod tests {
    use std::{future::Future, pin::pin, thread, time::Duration};

    use tokio::{runtime, time::timeout};

    use super::*;

    fn jobserver(inherited: Option<Client>, jobs: i32) -> LazyJobserverClient {
        LazyJobserverClient::with_inherited(inherited).with_jobs(NonZeroI32::new(jobs))
    }

    fn block_on<T>(fut: impl Future<Output = T>) -> T {
        runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(fut)
    }

    /// `n` children can run at once, and one more as soon as any of them exits.
    async fn check_limit(jobserver: LazyJobserverClient, n: usize) {
        for exits in 0..n {
            let mut tokens = Vec::new();
            for _ in 0..n {
                let token = timeout(Duration::from_secs(5), jobserver.acquire());
                tokens.push(token.await.expect("the limit is too low").unwrap());
            }

            let mut next = pin!(jobserver.acquire());
            timeout(Duration::from_millis(50), &mut next)
                .await
                .unwrap_err();

            tokens.remove(exits);
            next.await.unwrap();
        }
    }

    #[test]
    fn own_jobserver_has_the_jobs_asked_for() {
        block_on(check_limit(jobserver(None, 1), 1));
        block_on(check_limit(jobserver(None, 3), 3));
    }

    #[test]
    fn own_jobserver_is_relative_to_the_cpus() {
        let cpus = available_parallelism().unwrap().get();
        block_on(check_limit(jobserver(None, 0), cpus));
        block_on(check_limit(jobserver(None, -1), (cpus - 1).max(1)));
        block_on(check_limit(jobserver(None, i32::MIN), 1));
    }

    #[test]
    fn inherited_jobserver_is_used_as_is() {
        block_on(check_limit(jobserver(Some(Client::new(2).unwrap()), 1), 3));
    }

    /// The tokens of children that exited are for the ones still running.
    #[test]
    fn exited_children_leave_their_tokens_to_the_others() {
        let jobserver = jobserver(None, 2);
        block_on(async {
            let (client, first) = jobserver.acquire().await.unwrap();
            let (_, second) = jobserver.acquire().await.unwrap();
            assert_eq!(client.available().unwrap(), 0);

            drop(first);
            assert_eq!(client.available().unwrap(), 1);
            drop(second);
            assert_eq!(client.available().unwrap(), 2);
        });
    }

    #[test]
    fn abandoned_wait_gives_the_token_back() {
        let jobserver = jobserver(Some(Client::new(1).unwrap()), 0);
        block_on(async {
            let tokens = (jobserver.acquire().await, jobserver.acquire().await);
            timeout(Duration::from_millis(50), jobserver.acquire())
                .await
                .unwrap_err();
            drop(tokens);
            check_limit(jobserver, 2).await;
        });
    }

    /// Not an acquired token instead, or the implicit one would be left idle.
    #[test]
    fn free_implicit_token_is_preferred() {
        for _ in 0..20 {
            let client = Client::new(1).unwrap();
            let jobserver = jobserver(Some(client.clone()), 0);
            block_on(async {
                let first = jobserver.acquire().await.unwrap();
                assert_eq!(client.available().unwrap(), 1);
                let used_by_first = client.acquire().unwrap();
                let mut next = pin!(jobserver.acquire());
                timeout(Duration::from_millis(5), &mut next)
                    .await
                    .unwrap_err();

                // Both tokens are free before `next` is polled again.
                drop(used_by_first);
                thread::sleep(Duration::from_millis(5));
                drop(first);

                let (_, token) = next.await.unwrap();
                assert!(matches!(token, JobToken::Implicit(_)));
            });
        }
    }
}
