use std::{
    future::pending,
    num::{NonZeroI32, NonZeroUsize},
    sync::Mutex,
    thread::available_parallelism,
};

use jobslot::{Acquired, AsyncAcquireClient, Client};
use once_cell::sync::OnceCell;
use tokio::sync::Semaphore;

use crate::errors::{IoResultExt, Result};

/// The jobserver shared by all `cargo install` that binstall runs: the one
/// inherited, e.g. from `make`, or one of our own.
#[derive(Debug)]
pub struct LazyJobserverClient {
    inherited: Option<Client>,
    client: OnceCell<(Client, Option<AsyncAcquireClient>)>,
    /// The token every process of a jobserver has without acquiring it, here
    /// binstall itself, which gives it to one of its children.
    implicit_token: Semaphore,
    /// The tokens of the other children.
    acquired_tokens: Mutex<Vec<Acquired>>,
    jobs: Option<NonZeroI32>,
}

/// The right to run one child, given back on drop.
#[derive(Debug)]
pub struct JobToken<'a>(&'a LazyJobserverClient);

impl Drop for JobToken<'_> {
    fn drop(&mut self) {
        // The implicit token goes last, whichever child exits: only binstall
        // can use it, the others are also for the children still running.
        let acquired = self.0.acquired_tokens.lock().unwrap().pop();
        if acquired.is_none() {
            self.0.implicit_token.add_permits(1);
        }
    }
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
            inherited,
            client: OnceCell::new(),
            implicit_token: Semaphore::const_new(1),
            acquired_tokens: Mutex::default(),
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

    /// Creating the client only makes a pipe (a semaphore on Windows), so it
    /// doesn't block.
    fn get(&self) -> Result<&(Client, Option<AsyncAcquireClient>)> {
        self.client.get_or_try_init(|| {
            let client = match &self.inherited {
                Some(client) => client.clone(),
                // Without the implicit token.
                None => Client::new(limit(self.jobs) - 1).or_raise_io()?,
            };

            // Refused for a pipe on other unixes than Linux, as it would break
            // `make`: there only the implicit token is used, so the children
            // run one by one.
            let async_client = client
                .clone()
                .into_try_acquire_client()
                .ok()
                .map(AsyncAcquireClient::new)
                .transpose()
                .or_raise_io()?;

            Ok((client, async_client))
        })
    }

    /// Wait until one more child may run.
    ///
    /// The child must be given the client and the token kept until it exits:
    /// it runs one job without acquiring a token for it.
    pub async fn acquire(&self) -> Result<(&Client, JobToken<'_>)> {
        let (client, async_client) = self.get()?;

        tokio::select! {
            // Never leave the implicit token idle if both are free.
            biased;

            permit = self.implicit_token.acquire() => {
                permit.expect("the semaphore is never closed").forget();
            }
            token = async {
                match async_client {
                    Some(client) => client.acquire().await,
                    None => pending().await,
                }
            } => {
                let token = token.or_raise_io()?;
                self.acquired_tokens.lock().unwrap().push(token);
            }
        }
        Ok((client, JobToken(self)))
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

// Elsewhere only the implicit token is used.
#[cfg(all(test, any(target_os = "linux", windows)))]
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
                tokens.push(jobserver.acquire().await.unwrap());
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

    #[test]
    fn only_the_implicit_token_without_async_client() {
        let mut jobserver = jobserver(None, 3);
        jobserver.client = OnceCell::with_value((Client::new(2).unwrap(), None));
        block_on(check_limit(jobserver, 1));
    }

    /// The tokens of children that exited are for the ones still running.
    #[test]
    fn exited_children_leave_their_tokens_to_the_others() {
        let client = Client::new(2).unwrap();
        let jobserver = jobserver(Some(client.clone()), 0);
        block_on(async {
            let first = jobserver.acquire().await.unwrap();
            let second = jobserver.acquire().await.unwrap();
            let third = jobserver.acquire().await.unwrap();

            drop(first);
            assert_eq!(client.available().unwrap(), 1);
            let from_first = client.acquire().unwrap();
            drop(second);
            assert_eq!(client.available().unwrap(), 1);
            let from_second = client.acquire().unwrap();

            // Only the implicit token is left.
            drop(third);
            check_limit(jobserver, 1).await;
            drop((from_first, from_second));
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

                let _next = next.await.unwrap();
                assert!(jobserver.acquired_tokens.lock().unwrap().is_empty());
            });
        }
    }
}
