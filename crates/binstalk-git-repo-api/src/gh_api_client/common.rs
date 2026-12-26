use std::{
    fmt::Debug,
    future::Future,
    sync::{Arc, OnceLock},
};

use binstalk_types::{
    SecretString,
    downloader::{Auth, ErrorKind, Remote, Request, Response, Url},
    errors::{Exn, Result},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::to_string as to_json_string;
use tracing::debug;

use super::{GhApiError, GhGraphQLErrors};

/// Send `request`, with the failures GitHub is known for as a [`GhApiError`].
pub(crate) async fn send(client: &dyn Remote, request: Request) -> Result<Response> {
    client
        .send(request)
        .await
        .map_err(|err| match client.error_kind(&err) {
            Some(ErrorKind::Unauthorized) => Exn::from(GhApiError::Unauthorized),
            Some(ErrorKind::NotFound) => Exn::from(GhApiError::NotFound),
            // GitHub says how long to wait: a 429 that doesn't isn't its rate
            // limit, and would be waited for again and again.
            Some(ErrorKind::RateLimit {
                retry_after: retry_after @ Some(_),
            }) => Exn::from(GhApiError::RateLimit { retry_after }),
            _ => err,
        })
}

const GITHUB_JSON: &str = "application/vnd.github+json";

/// The `Authorization` header for a GitHub token.
pub(super) fn token_auth(auth_token: &str) -> Auth {
    Auth::Bearer(SecretString::from_string(auth_token.into()))
}

fn get_api_endpoint() -> &'static Url {
    static API_ENDPOINT: OnceLock<Url> = OnceLock::new();

    API_ENDPOINT.get_or_init(|| {
        Url::parse("https://api.github.com/").expect("Literal provided must be a valid url")
    })
}

pub(super) fn issue_restful_api<T>(
    client: &Arc<dyn Remote>,
    path: &[&str],
    auth_token: Option<&str>,
) -> impl Future<Output = Result<T>> + Send + 'static + use<T>
where
    T: DeserializeOwned,
{
    let mut url = get_api_endpoint().clone();

    url.path_segments_mut()
        .expect("get_api_endpoint() should return a https url")
        .extend(path);

    debug!("Getting restful API: {url}");

    let request = Request::get(url)
        .header("accept", GITHUB_JSON)
        .header("x-github-api-version", "2022-11-28")
        .auth(auth_token.map(token_auth));
    let client = client.clone();

    // The request is sent from inside of the future: a future made here
    // would be kept twice, once captured and once being awaited.
    async move { send(&*client, request).await?.json().await }
}

#[derive(Debug, Deserialize)]
struct GraphQLResponse<T> {
    data: T,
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
    client: &Arc<dyn Remote>,
    query: String,
    auth_token: &str,
) -> impl Future<Output = Result<T>> + Send + 'static + use<T>
where
    T: DeserializeOwned + Debug,
{
    let request = to_json_string(&GraphQLQuery { query }).map(|graphql_query| {
        let graphql_endpoint = get_graphql_endpoint();

        debug!("Sending graphql query to {graphql_endpoint}: '{graphql_query}'");

        Request::post(graphql_endpoint, graphql_query)
            .header("accept", GITHUB_JSON)
            .auth(Some(token_auth(auth_token)))
    });
    let client = client.clone();

    // The request is sent from inside of the future: a future made here
    // would be kept twice, once captured and once being awaited.
    async move {
        let response = send(&*client, request?).await?;
        let retry_after = response.retry_after;

        let mut response: GraphQLResponse<T> = response.json().await?;

        debug!("response = {response:?}");

        if let Some(error) = response.errors.take() {
            // GraphQL reports an exceeded rate limit in the body, keep the
            // reset time from the headers.
            Err(error.classify(retry_after))
        } else {
            Ok(response.data)
        }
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
            let err = send(&*client, Request::get(url)).await.unwrap_err();
            assert_eq!(err.rate_limit().is_some(), is_rate_limit, "{err:?}");
        }
    }
}
