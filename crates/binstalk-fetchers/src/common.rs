#![allow(unused)]

use std::{fmt, future::Future, sync::Once};

pub(super) use binstalk_downloader::{
    download::{Download, ExtractDir, ExtractedFiles},
    remote::{Client, GetResponse, Url, parse_url},
};
pub(super) use binstalk_git_repo_api::gh_api_client::GhApiClient;
use binstalk_git_repo_api::gh_api_client::{
    GhApiError, GhApiErrorExt, GhRelease, ReleaseArtifacts,
};
pub(super) use binstalk_types::{
    AutoAbortJoinHandle,
    cargo_toml_binstall::{PkgFmt, PkgMeta},
    errors::{Exn, FrameExt, OptionExt, Result, ResultExt, bail},
    message, redact_url,
};
pub(super) use compact_str::CompactString;
use tokio::time::sleep;
pub(super) use tracing::{debug, instrument, warn};

use crate::gh_api_rate_limit_wait;

static WARN_RATE_LIMIT_ONCE: Once = Once::new();
static WARN_UNAUTHORIZED_ONCE: Once = Once::new();

/// Warn with `msg`, which may span multiple lines, the first time `once` is
/// called.
fn warn_once(once: &Once, msg: fmt::Arguments<'_>) {
    once.call_once(|| warn!("{msg}"));
}

/// What the API says about the assets of a GitHub release.
pub(super) enum GhReleaseAssets {
    /// There is no such release.
    NotFound,
    Found(ReleaseArtifacts),
    /// The API could not tell, so it isn't asked again.
    Unknown,
}

/// Get the assets of `release` with the API, warning if it can't be used.
///
/// * `is_private` - Only the API knows the assets of a private repository, so
///   a short rate limit is waited for.
pub(super) async fn get_gh_release_assets(
    gh_api_client: &GhApiClient,
    release: &GhRelease,
    is_private: bool,
) -> GhReleaseAssets {
    loop {
        debug!("Using GitHub API to get the assets of {release:?}");

        let err = match gh_api_client.get_release_artifacts(release).await {
            Ok(Some(artifacts)) => return GhReleaseAssets::Found(artifacts),
            Ok(None) => return GhReleaseAssets::NotFound,
            Err(err) => err,
        };

        match err.gh_api_error() {
            Some(rate_limit @ GhApiError::RateLimit { .. }) if !is_private => warn_once(
                &WARN_RATE_LIMIT_ONCE,
                format_args!("{rate_limit}. Release assets are checked without the API instead."),
            ),
            Some(GhApiError::Unauthorized) if !is_private => warn_once(
                &WARN_UNAUTHORIZED_ONCE,
                format_args!(
                    "GitHub API somehow requires a token for the API access, so we will fallback to HEAD/GET on the url.
Please consider supplying a token to cargo-binstall to speedup resolution."
                ),
            ),
            _ => warn!(
                "Failed to get the assets of {}/{} {}: {}",
                release.repo.owner,
                release.repo.repo,
                release.tag,
                err.display_chain()
            ),
        }

        match err
            .rate_limit()
            .filter(|_| is_private)
            .and_then(gh_api_rate_limit_wait)
        {
            Some(wait) => sleep(wait).await,
            None => return GhReleaseAssets::Unknown,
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
/// The returned future is a single [`Box`], so it is pointer-sized.
pub(super) fn get_if_exists<'a>(
    client: &'a Client,
    url: &Url,
) -> impl Future<Output = Result<Option<GetResponse>>> + use<'a> {
    Box::pin(client.get_if_exists(url.clone()))
}
