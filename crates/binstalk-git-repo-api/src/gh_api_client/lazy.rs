use std::{future::Future, sync::Arc};

use binstalk_types::{AutoAbortJoinHandle, downloader::PostRemote, errors::Result};
use futures_util::{
    FutureExt, TryFutureExt,
    future::{MapErr, Shared},
};
use tokio::{sync::OnceCell, task::JoinError};
use zeroize::Zeroizing;

use super::GhApiClient;

pub type GitHubToken = Option<Zeroizing<Box<str>>>;

/// The task getting the token, shared by every [`LazyGhApiClient::get`]
/// until one of them creates the client.
type TokenTask = Shared<MapErr<AutoAbortJoinHandle<GitHubToken>, fn(JoinError) -> Arc<JoinError>>>;

/// Makes a [`GhApiClient`] once it is needed, with a token that a task gets.
#[derive(Debug)]
pub struct LazyGhApiClient {
    client: Arc<dyn PostRemote>,
    inner: OnceCell<GhApiClient>,
    token_task: Option<TokenTask>,
}

impl LazyGhApiClient {
    pub fn new(client: Arc<dyn PostRemote>, auth_token: GitHubToken) -> Self {
        Self {
            inner: OnceCell::new_with(Some(GhApiClient::new(client.clone(), auth_token))),
            client,
            token_task: None,
        }
    }

    pub fn with_get_gh_token_future<Fut>(
        client: Arc<dyn PostRemote>,
        get_auth_token_future: Fut,
    ) -> Self
    where
        Fut: Future<Output = GitHubToken> + Send + Sync + 'static,
    {
        Self {
            inner: OnceCell::new(),
            token_task: Some(
                AutoAbortJoinHandle::spawn(get_auth_token_future)
                    .map_err(Arc::new as _)
                    .shared(),
            ),
            client,
        }
    }

    /// The client the requests are sent with.
    pub fn remote_client(&self) -> &Arc<dyn PostRemote> {
        &self.client
    }

    pub fn get(&self) -> impl Future<Output = Result<&GhApiClient>> {
        self.inner.get_or_try_init(|| async {
            let token = match &self.token_task {
                Some(task) => task.clone().await?,
                None => None,
            };
            Ok(GhApiClient::new(self.client.clone(), token))
        })
    }
}
