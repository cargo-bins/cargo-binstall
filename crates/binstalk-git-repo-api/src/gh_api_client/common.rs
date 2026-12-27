use std::{
    fmt::Debug,
    future::Future,
    sync::{Arc, OnceLock},
};

use binstalk_types::{
    downloader::{ErrorKind, PostRemote, Remote, Url},
    errors::{Exn, OptionExt, Result, ResultExt},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::to_string as to_json_string;
use tracing::debug;

use super::{GhApiError, GhApiErrorExt, GhGraphQLErrors, remote::GhRemote};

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

fn from_json<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).or_raise_simple_msg("Failed to parse http response body as Json")
}

const GITHUB_JSON: &str = "application/vnd.github+json";

fn get_api_endpoint() -> &'static Url {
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
        let download = client
            .get(url, &headers)
            .await
            .map_err(|err| classify(&*client, err))?;
        from_json(&download.bytes(None).await?)
    }
}

#[derive(Debug, Deserialize)]
struct GraphQLResponse<T> {
    /// Missing if the rate limit is exceeded.
    data: Option<T>,
    errors: Option<GhGraphQLErrors>,
}

#[derive(Serialize)]
struct GraphQLQuery {
    query: String,
}

fn get_graphql_endpoint() -> Url {
    let mut graphql_endpoint = get_api_endpoint().clone();

    graphql_endpoint
        .path_segments_mut()
        .expect("get_api_endpoint() should return a https url")
        .push("graphql");

    graphql_endpoint
}

pub(super) fn issue_graphql_query<T>(
    client: &Arc<GhRemote>,
    query: String,
) -> impl Future<Output = Result<T>> + Send + 'static + use<T>
where
    T: DeserializeOwned + Debug,
{
    let query = to_json_string(&GraphQLQuery { query });
    let client = client.clone();

    async move {
        let query = query?;
        let url = get_graphql_endpoint();

        debug!("Sending graphql query to {url}: '{query}'");

        // GraphQL needs a token, which may have been rejected since the caller checked.
        client.require_token()?;
        let headers = [("Accept", GITHUB_JSON)];
        let download = client
            .post(url, &headers, query.into())
            .await
            .map_err(|err| classify(&*client, err))?;
        let retry_after = download.retry_after();

        let mut response: GraphQLResponse<T> = from_json(&download.bytes(None).await?)?;

        debug!("response = {response:?}");

        if let Some(error) = response.errors.take() {
            // GraphQL reports an exceeded rate limit in the body, keep the
            // reset time from the headers.
            let err = error.classify(retry_after);
            if let Some(retry_after) = err.rate_limit() {
                client.graphql_rate_limit.note(retry_after);
            }
            Err(err)
        } else {
            response
                .data
                .ok_or_raise_simple_msg("the GraphQL answer has no data")
        }
    }
}

#[cfg(test)]
mod test {
    use std::time::Duration;

    use binstalk_downloader::test_server::{TestServer, client_with_mirror, empty_response};
    use zeroize::Zeroizing;

    use super::*;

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

    /// GitHub answers an exceeded GraphQL rate limit with a success.
    #[tokio::test]
    async fn graphql_rate_limit_has_the_reset_time_of_the_headers() {
        let body = r#"{"errors":[{"type":"RATE_LIMIT","code":"graphql_rate_limit","message":"API rate limit already exceeded for user ID 1."}]}"#;
        let server = TestServer::bind().await;
        let client = client_with_mirror(server.addr(), &["https://api.github.com/"]);
        server.serve([format!(
            "HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 3600\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )]);

        let client = Arc::new(GhRemote::new(client, Some(Zeroizing::new("token".into()))));
        let err = issue_graphql_query::<()>(&client, String::new())
            .await
            .unwrap_err();
        assert_eq!(err.rate_limit(), Some(Some(Duration::from_secs(3600))));
        assert!(client.graphql_rate_limit.check().is_err());
        // The REST API has a limit of its own.
        client.rate_limit.check().unwrap();
    }
}
