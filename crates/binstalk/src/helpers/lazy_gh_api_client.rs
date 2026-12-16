use std::{future::Future, sync::Arc};

use binstalk_git_repo_api::gh_api_client::GhApiClient;
use futures_util::{
    FutureExt,
    future::{Map, Shared},
};
use tokio::{sync::OnceCell, task::JoinError};
use zeroize::Zeroizing;

use crate::{
    errors::{Exit, Result, ResultExt},
    helpers::{remote, tasks::AutoAbortJoinHandle},
};

pub type GitHubToken = Option<Zeroizing<Box<str>>>;

/// The task getting the token, shared by every [`LazyGhApiClient::get`]
/// until one of them creates the client.
type TokenTask = Shared<
    Map<
        AutoAbortJoinHandle<GitHubToken>,
        fn(Result<GitHubToken, JoinError>) -> Result<GitHubToken, Arc<JoinError>>,
    >,
>;

#[derive(Debug)]
pub struct LazyGhApiClient {
    client: remote::Client,
    inner: OnceCell<GhApiClient>,
    token_task: Option<TokenTask>,
}

impl LazyGhApiClient {
    pub fn new(client: remote::Client, auth_token: GitHubToken) -> Self {
        Self {
            inner: OnceCell::new_with(Some(GhApiClient::new(client.clone(), auth_token))),
            client,
            token_task: None,
        }
    }

    pub fn with_get_gh_token_future<Fut>(client: remote::Client, get_auth_token_future: Fut) -> Self
    where
        Fut: Future<Output = GitHubToken> + Send + Sync + 'static,
    {
        let map_err: fn(_) -> _ = |res: Result<_, _>| res.map_err(Arc::new);
        Self {
            inner: OnceCell::new(),
            token_task: Some(
                AutoAbortJoinHandle::spawn(get_auth_token_future)
                    .map(map_err)
                    .shared(),
            ),
            client,
        }
    }

    pub fn get(&self) -> impl Future<Output = Result<&GhApiClient>> {
        self.inner.get_or_try_init(|| async {
            let token = match &self.token_task {
                Some(task) => task.clone().await.or_raise_err(Exit::TaskJoin)?,
                None => None,
            };
            Ok(GhApiClient::new(self.client.clone(), token))
        })
    }
}
