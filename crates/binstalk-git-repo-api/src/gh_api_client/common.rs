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
            Some(ErrorKind::RateLimit { retry_after }) => {
                Exn::from(GhApiError::RateLimit { retry_after })
            }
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
    let make_request = || {
        let graphql_query = to_json_string(&GraphQLQuery { query })?;
        let graphql_endpoint = get_graphql_endpoint();

        debug!("Sending graphql query to {graphql_endpoint}: '{graphql_query}'");

        Ok(Request::post(graphql_endpoint, graphql_query)
            .header("accept", GITHUB_JSON)
            .auth(Some(token_auth(auth_token))))
    };
    let request: Result<_> = make_request();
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
