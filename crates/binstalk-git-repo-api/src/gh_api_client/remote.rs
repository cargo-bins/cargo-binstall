use std::{
    fmt::Debug,
    future::{Future, ready},
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use base64::{encoded_len, prelude::BASE64_STANDARD, write::EncoderStringWriter};
use binstalk_types::{
    Redacted,
    downloader::{BoxFuture, Bytes, Download, ErrorKind, Git, Headers, PostRemote, Remote, Url},
    errors::{Error, OptionExt, Result, bail},
    message, redact_url,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::to_string as to_json_string;
use tracing::{debug, warn};
use zeroize::Zeroizing;

use super::{
    GhApiError, GhApiErrorExt, GhGraphQLErrors,
    common::{GITHUB_JSON, classify, from_json, get_api_endpoint},
};

/// default retry duration if x-ratelimit-reset is not found in response header
const DEFAULT_RETRY_DURATION: Duration = Duration::from_secs(10 * 60);

/// A [`Remote`] that is only GitHub, and has the token with the rules to use it:
///
/// - Requests to anything but github.com and its API fail, without being sent.
/// - The token is sent with every request, until GitHub rejects it. A `GET` is then sent
///   again without it, as what is public can be had without.
/// - What GitHub is known to fail with is a [`GhApiError`].
/// - It remembers until when the API limits the rate, see [`RateLimit`].
#[derive(Debug)]
pub(super) struct GhRemote {
    client: Arc<dyn PostRemote>,

    token: Option<Redacted<Zeroizing<Box<str>>>>,
    is_token_valid: AtomicBool,

    pub(super) rate_limit: RateLimit,
    /// The limit of the GraphQL API alone: the REST API can still be asked after it.
    pub(super) graphql_rate_limit: RateLimit,
}

/// Until when the API limits the rate, if it does.
///
/// Requests are sent anyway, as the client waits for a short limit itself: check it first
/// if there is something better to do than to wait.
#[derive(Debug, Default)]
pub(super) struct RateLimit(Mutex<Option<Instant>>);

impl RateLimit {
    /// Fails with [`GhApiError::RateLimit`] until it is over.
    pub(super) fn check(&self) -> Result<()> {
        let mut guard = self.0.lock().unwrap();

        if let Some(limited_until) = *guard {
            let now = Instant::now();
            if now < limited_until {
                bail!(GhApiError::RateLimit {
                    retry_after: Some(limited_until - now),
                });
            }
            *guard = None;
        }

        Ok(())
    }

    /// * `retry_after` - How long it lasts, if GitHub says.
    pub(super) fn note(&self, retry_after: Option<Duration>) {
        *self.0.lock().unwrap() =
            Some(Instant::now() + retry_after.unwrap_or(DEFAULT_RETRY_DURATION));
    }
}

/// Trim surrounding whitespace (e.g. a trailing `\n` from a CI secret), and drop
/// a token that still can't be sent in an HTTP header: it would make every
/// request fail to build, instead of falling back to unauthenticated requests.
fn sanitize_token(token: Zeroizing<Box<str>>) -> Option<Zeroizing<Box<str>>> {
    let trimmed = token.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        warn!("Ignoring the GitHub token: it is empty or contains invalid characters");
        return None;
    }
    Some(Zeroizing::new(trimmed.into()))
}

/// The value of the `authorization` header that GitHub's API takes `token` in.
fn bearer_auth(token: &str) -> Zeroizing<String> {
    Zeroizing::new(["Bearer ", token].concat())
}

/// The value of the `authorization` header that GitHub's git server takes `token` in: as
/// the password of HTTP Basic authentication.
fn basic_auth(token: &str) -> Zeroizing<String> {
    const BASIC: &str = "Basic ";
    const USER: &str = "x-access-token:";
    let len = encoded_len(USER.len() + token.len(), true).expect("not too long");
    // Large enough not to grow, which would leave a copy on the heap.
    let mut header = Zeroizing::new(String::with_capacity(BASIC.len() + len));
    header.push_str(BASIC);
    let mut encoder = EncoderStringWriter::from_consumer(&mut *header, &BASE64_STANDARD);
    write!(encoder, "{USER}{token}").expect("a String takes any text");
    encoder.into_inner();
    header
}

impl GhRemote {
    pub(super) fn new(client: Arc<dyn PostRemote>, token: Option<Zeroizing<Box<str>>>) -> Self {
        Self {
            client,
            token: token.and_then(sanitize_token).map(Redacted::new),
            is_token_valid: AtomicBool::new(true),
            rate_limit: Default::default(),
            graphql_rate_limit: Default::default(),
        }
    }

    /// The one it sends with, without the token and for any url.
    pub(super) fn inner(&self) -> &Arc<dyn PostRemote> {
        &self.client
    }

    fn token(&self) -> Option<&str> {
        let token = self.token.as_ref()?;
        self.is_token_valid.load(Relaxed).then_some(token)
    }

    pub(super) fn has_token(&self) -> bool {
        self.token().is_some()
    }

    /// Fails with [`GhApiError::Unauthorized`] without a token.
    #[track_caller]
    pub(super) fn require_token(&self) -> Result<()> {
        self.has_token()
            .then_some(())
            .ok_or_raise_else(|| GhApiError::Unauthorized)
    }

    /// `send` a request to `url` with `headers` and `token`.
    fn send<'a>(
        &'a self,
        url: Url,
        headers: Headers<'_>,
        token: Option<&str>,
        send: impl FnOnce(Url, Headers<'_>) -> BoxFuture<'a, Result<Box<dyn Download>>>,
    ) -> BoxFuture<'a, Result<Box<dyn Download>>> {
        let is_api = match check_host(&url) {
            Ok(is_api) => is_api,
            Err(err) => return Box::pin(ready(Err(err))),
        };
        let is_git = !is_api && url.path().ends_with("/git-upload-pack");

        let authorization = token.map(if is_git { basic_auth } else { bearer_auth });
        let mut headers = headers.to_vec();
        if let Some(authorization) = &authorization {
            headers.push(("Authorization", authorization));
        }
        let has_token = token.is_some();
        let answer = send(url, &headers);

        Box::pin(async move {
            let res = answer.await.map_err(|err| classify(&*self.client, err));
            match res.as_ref().err().and_then(|err| err.gh_api_error()) {
                // The API may still take a token that the git server rejects.
                Some(GhApiError::Unauthorized) if has_token && !is_git => {
                    if self.is_token_valid.swap(false, Relaxed) {
                        warn!("Ignoring the GitHub token: GitHub rejected it");
                    }
                }
                Some(GhApiError::RateLimit { retry_after }) if is_api => {
                    self.rate_limit.note(*retry_after);
                }
                _ => (),
            }
            res
        })
    }

    /// Ask the GraphQL API, which needs a token.
    pub(super) fn graphql<T>(
        self: &Arc<Self>,
        query: String,
    ) -> impl Future<Output = Result<T>> + Send + 'static + use<T>
    where
        T: DeserializeOwned + Debug,
    {
        let query = to_json_string(&GraphQLQuery { query });
        let client = self.clone();

        async move {
            let query = query?;
            let url = get_graphql_endpoint();

            debug!("Sending graphql query to {url}: '{query}'");

            // The token may have been rejected since the caller checked.
            client.require_token()?;
            let headers = [("Accept", GITHUB_JSON)];
            let download = client.post(url, &headers, query.into()).await?;
            let retry_after = download.retry_after();

            let response: GraphQLResponse<T> = from_json(&download.bytes(None).await?)?;

            debug!("response = {response:?}");

            let Some(error) = response.errors else {
                return response
                    .data
                    .ok_or_raise_simple_msg("the GraphQL answer has no data");
            };
            // GraphQL reports an exceeded rate limit in the body, keep the
            // reset time from the headers.
            let err = error.classify(retry_after);
            if let Some(retry_after) = err.rate_limit() {
                client.graphql_rate_limit.note(retry_after);
            }
            Err(err)
        }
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

/// Whether `url` is of GitHub's API rather than of github.com. Any other url is an error.
#[track_caller]
fn check_host(url: &Url) -> Result<bool> {
    match &*url.origin().ascii_serialization() {
        "https://api.github.com" => Ok(true),
        "https://github.com" => Ok(false),
        _ => bail!(message!(
            "not a url of GitHub: {}",
            redact_url(url.as_str())
        )),
    }
}

impl Remote for GhRemote {
    fn get(&self, url: Url, headers: Headers<'_>) -> BoxFuture<'_, Result<Box<dyn Download>>> {
        let get = |url, token| {
            self.send(url, headers, token, |url, headers| {
                self.client.get(url, headers)
            })
        };
        let Some(token) = self.token() else {
            return get(url, None);
        };
        let answer = get(url.clone(), Some(token));
        // Made now as `headers` are only borrowed for this call, but not sent until awaited.
        let answer_without_token = get(url, None);
        Box::pin(async move {
            match answer.await {
                Err(err) if err.is_unauthorized() => answer_without_token.await,
                res => res,
            }
        })
    }

    fn error_kind(&self, err: &Error) -> Option<ErrorKind> {
        match err.gh_api_error() {
            Some(GhApiError::NotFound) => Some(ErrorKind::NotFound),
            Some(GhApiError::Unauthorized) => Some(ErrorKind::Unauthorized),
            Some(&GhApiError::RateLimit { retry_after }) => {
                Some(ErrorKind::RateLimit { retry_after })
            }
            None => self.client.error_kind(err),
        }
    }

    fn is_mirrored(&self, url: &Url) -> bool {
        self.client.is_mirrored(url)
    }

    /// Sent without the token.
    fn get_redirected_final_url(
        &self,
        url: Url,
        get_after_not_found: bool,
    ) -> BoxFuture<'_, Result<Url>> {
        match check_host(&url) {
            Ok(_) => self
                .client
                .get_redirected_final_url(url, get_after_not_found),
            Err(err) => Box::pin(ready(Err(err))),
        }
    }

    /// There is none, as git could clone from anywhere.
    fn git(&self) -> Option<Arc<dyn Git>> {
        None
    }
}

impl PostRemote for GhRemote {
    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn Download>>> {
        self.send(url, headers, self.token(), |url, headers| {
            self.client.post(url, headers, body)
        })
    }
}

#[cfg(test)]
mod test {
    use binstalk_downloader::test_server::{TestServer, client_with_mirror};

    use super::*;
    use crate::gh_api_client::test::Failing;

    const TOKEN: &str = "ghp_abc123";

    fn failing(kind: ErrorKind) -> (Arc<Failing>, GhRemote) {
        let client = Failing::new(kind);
        let remote = GhRemote::new(client.clone(), Some(Zeroizing::new(TOKEN.into())));
        (client, remote)
    }

    fn url(url: &str) -> Url {
        Url::parse(url).unwrap()
    }

    const API: &str = "https://api.github.com/repos/o/r";
    const GIT: &str = "https://github.com/o/r.git/git-upload-pack";
    const PAGE: &str = "https://github.com/o/r/releases/download/v1/a.tgz";

    const BEARER: &str = "Bearer ghp_abc123";
    // base64("x-access-token:ghp_abc123")
    const BASIC: &str = "Basic eC1hY2Nlc3MtdG9rZW46Z2hwX2FiYzEyMw==";

    #[test]
    fn test_sanitize_token() {
        let sanitize = |s: &str| sanitize_token(Zeroizing::new(s.into())).map(|t| t.to_string());
        assert_eq!(sanitize("ghp_abc123\n").as_deref(), Some("ghp_abc123"));
        assert_eq!(sanitize(" ghp_abc123\r\n").as_deref(), Some("ghp_abc123"));
        assert_eq!(sanitize("ghp_abc 123"), None);
        assert_eq!(sanitize("\n"), None);
    }

    #[test]
    fn debug_has_no_token() {
        let (_, remote) = failing(ErrorKind::NotFound);
        assert!(!format!("{remote:?}").contains(TOKEN));
    }

    #[tokio::test]
    async fn token_is_sent_as_each_server_takes_it() {
        let (client, remote) = failing(ErrorKind::NotFound);
        remote.get(url(API), &[]).await.unwrap_err();
        remote.get(url(PAGE), &[]).await.unwrap_err();
        remote.post(url(GIT), &[], Bytes::new()).await.unwrap_err();
        assert_eq!(
            client.authorizations(),
            [BEARER, BEARER, BASIC].map(|value| Some(value.to_owned()))
        );
    }

    #[tokio::test]
    async fn only_github_is_asked() {
        let (client, remote) = failing(ErrorKind::NotFound);
        for other in [
            "https://example.com/a",
            "http://api.github.com/a",
            "https://api.github.com:8443/a",
            "https://api.github.com.example.com/a",
            "https://api.github.com@example.com/a",
            "https://uploads.github.com/a",
        ] {
            let results = [
                remote.get(url(other), &[]).await.map(drop),
                remote.post(url(other), &[], Bytes::new()).await.map(drop),
                remote
                    .get_redirected_final_url(url(other), false)
                    .await
                    .map(drop),
            ];
            for res in results {
                let err = res.unwrap_err().to_string();
                assert!(err.starts_with("not a url of GitHub: "), "{err}");
            }
        }
        assert!(client.authorizations().is_empty());
    }

    #[tokio::test]
    async fn a_rejected_token_is_not_sent_again() {
        let (client, remote) = failing(ErrorKind::Unauthorized);

        // The API may still take it.
        let err = remote.post(url(GIT), &[], Bytes::new()).await.unwrap_err();
        assert_eq!(remote.error_kind(&err), Some(ErrorKind::Unauthorized));
        assert!(remote.has_token());

        // Asked again without it, and only without it from then on.
        let err = remote.get(url(API), &[]).await.unwrap_err();
        assert_eq!(remote.error_kind(&err), Some(ErrorKind::NotFound));
        assert!(!remote.has_token());
        remote.require_token().unwrap_err();

        remote.get(url(API), &[]).await.unwrap_err();
        assert_eq!(
            client.authorizations(),
            [Some(BASIC.to_owned()), Some(BEARER.to_owned()), None, None]
        );
    }

    #[tokio::test]
    async fn rate_limit_of_the_api_is_remembered() {
        const HOUR: Option<Duration> = Some(Duration::from_secs(3600));
        for (page, retry_after, is_limited) in
            [(API, HOUR, true), (API, None, false), (PAGE, HOUR, false)]
        {
            let kind = ErrorKind::RateLimit { retry_after };
            let (_, remote) = failing(kind);
            remote.rate_limit.check().unwrap();
            let err = remote.get(url(page), &[]).await.unwrap_err();
            assert_eq!(remote.error_kind(&err), Some(kind));
            assert_eq!(remote.rate_limit.check().is_err(), is_limited, "{page}");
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
        let err = client.graphql::<()>(String::new()).await.unwrap_err();
        assert_eq!(err.rate_limit(), Some(Some(Duration::from_secs(3600))));
        assert!(client.graphql_rate_limit.check().is_err());
        // The REST API has a limit of its own.
        client.rate_limit.check().unwrap();
    }
}
