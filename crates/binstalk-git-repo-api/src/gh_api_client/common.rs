use std::{
    future::Future,
    sync::{Arc, OnceLock},
};

use binstalk_types::{
    downloader::{ErrorKind, Remote, Url},
    errors::{Exn, Result, ResultExt},
};
use serde::de::DeserializeOwned;
use tracing::debug;

use super::{GhApiError, remote::GhRemote};

/// `err` of a request sent by `client`, as a [`GhApiError`] if it is a failure GitHub is known
/// for.
pub(crate) fn classify(client: &dyn Remote, err: Exn) -> Exn {
    match client.error_kind(&err) {
        Some(ErrorKind::Unauthorized) => Exn::from(GhApiError::Unauthorized),
        Some(ErrorKind::NotFound) => Exn::from(GhApiError::NotFound),
        // GitHub says how long to wait: a 429 that doesn't isn't its rate
        // limit, and would be waited for again and again.
        Some(ErrorKind::RateLimit {
            retry_after: retry_after @ Some(_),
        }) => Exn::from(GhApiError::RateLimit { retry_after }),
        _ => err,
    }
}

pub(super) fn from_json<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).or_raise_simple_msg("Failed to parse http response body as Json")
}

pub(super) const GITHUB_JSON: &str = "application/vnd.github+json";

pub(super) fn get_api_endpoint() -> &'static Url {
    static API_ENDPOINT: OnceLock<Url> = OnceLock::new();

    API_ENDPOINT.get_or_init(|| {
        Url::parse("https://api.github.com/").expect("Literal provided must be a valid url")
    })
}

pub(super) fn issue_restful_api<T>(
    client: &Arc<GhRemote>,
    path: &[&str],
) -> impl Future<Output = Result<T>> + Send + 'static + use<T>
where
    T: DeserializeOwned,
{
    let mut url = get_api_endpoint().clone();

    url.path_segments_mut()
        .expect("get_api_endpoint() should return a https url")
        .extend(path);

    debug!("Getting restful API: {url}");

    let client = client.clone();

    async move {
        let headers = [
            ("Accept", GITHUB_JSON),
            ("X-GitHub-Api-Version", "2022-11-28"),
        ];
        let download = client.get(url, &headers).await?;
        from_json(&download.bytes(None).await?)
    }
}

#[cfg(test)]
mod test {
    use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};

    use super::*;
    use crate::gh_api_client::GhApiErrorExt;

    #[tokio::test]
    async fn only_a_429_with_a_wait_is_a_rate_limit() {
        for (headers, is_rate_limit) in [("", false), ("\r\nretry-after: 3600", true)] {
            let server = TestServer::bind().await;
            let client = client_with_mirror(server.addr(), &["https://api.github.com/"]);
            server.serve_forever(empty_response(&format!("429 Too Many Requests{headers}")));

            let url = Url::parse("https://api.github.com/repos/o/r").unwrap();
            let err = Remote::get(&*client, url, &[]).await.unwrap_err();
            let err = classify(&*client, err);
            assert_eq!(err.rate_limit().is_some(), is_rate_limit, "{err:?}");
        }
    }
}
