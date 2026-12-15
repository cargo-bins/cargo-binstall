#![allow(unused)]

use std::{
    fmt,
    future::Future,
    pin::Pin,
    sync::Once,
    task::{Context, Poll},
};

use futures_util::FutureExt;

pub(super) use binstalk_downloader::{
    download::{Download, ExtractDir, ExtractedFiles},
    remote::{Client, GetResponse, Url, parse_url},
};
pub(super) use binstalk_git_repo_api::gh_api_client::GhApiClient;
use binstalk_git_repo_api::gh_api_client::{GhApiErrorExt, GhRelease, ReleaseArtifacts};
pub(super) use binstalk_types::{
    cargo_toml_binstall::{PkgFmt, PkgMeta},
    errors::{Exn, FrameExt, OptionExt, Result, ResultExt, bail},
    message,
};
pub(super) use compact_str::CompactString;
pub(super) use tokio::task::JoinHandle;
pub(super) use tracing::{debug, instrument, warn};

static WARN_RATE_LIMIT_ONCE: Once = Once::new();
static WARN_UNAUTHORIZED_ONCE: Once = Once::new();

/// Warn with `msg`, which may span multiple lines, the first time `once` is
/// called.
fn warn_once(once: &Once, msg: fmt::Arguments<'_>) {
    once.call_once(|| warn!("{msg}"));
}

/// Get the assets of `release` with the API, `Ok(None)` if there is no such
/// release. Warns once when the API can't be used.
pub(super) async fn get_gh_release_artifacts(
    gh_api_client: &GhApiClient,
    release: &GhRelease,
) -> Result<Option<ReleaseArtifacts>> {
    debug!("Using GitHub API to get the assets of {release:?}");

    match gh_api_client.get_release_artifacts(release).await {
        Ok(ret) => Ok(ret),
        Err(err) if err.is_not_found() => Ok(None),

        Err(err) => {
            if let Some(retry_after) = err.rate_limit() {
                warn_once(
                    &WARN_RATE_LIMIT_ONCE,
                    format_args!(
                        "Your GitHub API token (if any) has reached its rate limit and cannot be used again until {retry_after:?}, so we will fallback to HEAD/GET on the url.
If you did not supply a github token, consider doing so: GitHub limits unauthorized users to 60 requests per hour per origin IP address."
                    ),
                );
            } else if err.is_unauthorized() {
                warn_once(
                    &WARN_UNAUTHORIZED_ONCE,
                    format_args!(
                        "GitHub API somehow requires a token for the API access, so we will fallback to HEAD/GET on the url.
Please consider supplying a token to cargo-binstall to speedup resolution."
                    ),
                );
            }

            Err(err)
        }
    }
}

/// Check if the URL exists, with a GET: HEAD gives false negatives on some
/// hosts, e.g. GitHub's release asset storage answers it with 401.
///
/// It costs no API quota, unlike asking the GitHub API.
///
/// The response is returned with its body unread, to be converted into a
/// [`Download`] instead of asking again.
///
/// This function returns a future where its size should be at most size of
/// 2-4 pointers.
pub(super) fn get_if_exists<'a>(
    client: &'a Client,
    url: &Url,
) -> impl Future<Output = Result<Option<GetResponse>>> + 'a {
    Box::pin(client.get_if_exists(url.clone()))
}

#[derive(Debug)]
pub(super) struct AutoAbortJoinHandle<T>(JoinHandle<T>);

impl<T> AutoAbortJoinHandle<T>
where
    T: Send + 'static,
{
    pub(super) fn spawn<F>(future: F) -> Self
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

impl<T> Future for AutoAbortJoinHandle<T> {
    type Output = Result<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut Pin::into_inner(self).0)
            .poll(cx)
            .map(|res| res.map_err(Exn::from))
    }
}

impl<T> AutoAbortJoinHandle<Result<T>> {
    pub(super) fn flattened_join(self) -> impl Future<Output = Result<T>> {
        self.map(|res| res.and_then(|res| res))
    }
}
