use std::{
    error::Error as StdError,
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    ops::ControlFlow,
    sync::Arc,
    time::{Duration, SystemTime},
};

use binstalk_types::{
    errors::{Exn, FrameExt, Result, ResultExt},
    message, redact_url,
};
use bytes::Bytes;
use futures_util::{FutureExt, Stream, TryFutureExt};
use httpdate::parse_http_date;
use reqwest::{
    Request,
    header::{HeaderMap, HeaderValue, RETRY_AFTER},
};
use thiserror::Error as ThisError;
use tokio::time::sleep;
use tracing::{debug, info, instrument};

pub use reqwest::{Error as ReqwestError, Method, StatusCode, header};
pub use url::Url;

pub use crate::download::UnpackLimit;

mod delay_request;
use delay_request::DelayRequest;

mod certificate;
pub use certificate::Certificate;

mod dns_resolver;
pub use dns_resolver::{DnsResolver, HickoryDnsError, is_hickory_dns_error};

mod client_builder;
pub use client_builder::ClientBuilder;

#[cfg(feature = "git")]
mod git;
#[cfg(feature = "git")]
pub use git::{GitReference, GitRepository};
#[cfg(feature = "git")]
pub use simple_git::GitCancellationToken;

mod mirror;
use mirror::Mirrors;
pub use mirror::{Mirror, MirrorError};

mod proxy;

mod request_builder;
pub use request_builder::{Body, GetResponse, RequestBuilder, Response, sensitive_header_value};

mod tls_version;
pub use tls_version::TLSVersion;

#[cfg(feature = "hickory-dns")]
mod resolver;
#[cfg(feature = "hickory-dns")]
use resolver::TrustDnsResolver;

#[cfg(windows)]
mod windows_resolver;
#[cfg(windows)]
use windows_resolver::WindowsResolver;

#[cfg(feature = "json")]
pub use request_builder::JsonError;

/// Longest rate limit [`Client`] waits for before it retries a request. The
/// response to a longer one is returned right away.
pub const MAX_RETRY_DURATION: Duration = Duration::from_secs(120);
const DEFAULT_RETRY_DURATION_FOR_RATE_LIMIT: Duration = Duration::from_millis(200);
const RETRY_DURATION_FOR_TIMEOUT: Duration = Duration::from_millis(200);
/// How long a request waits before its third and further retries. Not longer:
/// binstall gives up on a package after 15s by default, retries included.
const BACKOFF: Duration = Duration::from_secs(1);
#[allow(dead_code)]
const DEFAULT_MIN_TLS: TLSVersion = TLSVersion::TLS_1_2;

/// Parse `url`, with `url` in the error message on failure, without any
/// credentials, query or fragment, see [`redact_url`].
#[track_caller]
pub fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).or_raise_msg(format_args!("Failed to parse url `{}`", redact_url(url)))
}

/// Inspect the [`HttpError`] in an error tree.
pub trait HttpErrorExt: FrameExt {
    /// The status the server answered with, if the tree has an [`HttpError`]
    /// from a status, see [`HttpError::status`].
    fn http_status(&self) -> Option<StatusCode> {
        self.find::<HttpError>().and_then(HttpError::status)
    }
}

impl<T: FrameExt + ?Sized> HttpErrorExt for T {}

/// Raise a [`ReqwestError`] as a child of an [`HttpError`].
pub(crate) trait ReqwestErrorExt {
    /// `url` is the one asked for, not [`ReqwestError::url`]: that is the
    /// mirrored url when a mirror is used, and `None` for an error reading
    /// the body.
    fn raise_http(self, method: &Method, url: &Url) -> Exn;
}

impl ReqwestErrorExt for ReqwestError {
    #[track_caller]
    fn raise_http(mut self, method: &Method, url: &Url) -> Exn {
        // Kept for the host of a mirror, but a redirect, which the server
        // chooses, can have secrets in its url.
        if let Some(url) = self.url_mut() {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            url.set_query(None);
            url.set_fragment(None);
        }
        let status = self.status();
        // The source of a refused redirect to plain http has the url again,
        // which can't be changed there, so only its cause is kept.
        let refused = self
            .source()
            .and_then(|source| source.downcast_ref::<Self>())
            .filter(|source| source.url().is_some())
            .and_then(StdError::source);
        let err: Exn = match refused {
            Some(cause) => Exn::new(message!("{self}: {cause}")).into(),
            None => Exn::new(self).into(),
        };
        err.raise(HttpError {
            method: method.clone(),
            url: url.clone(),
            status,
        })
        .into()
    }
}

/// A failed HTTP request, the [`ReqwestError`] or the status is attached as
/// its child frame.
///
/// Find it in an error tree with [`FrameExt::find`] to inspect the status
/// code.
#[derive(Debug, ThisError)]
#[error("could not {method} {}", redact_url(url.as_str()))]
pub struct HttpError {
    method: reqwest::Method,
    url: url::Url,
    status: Option<StatusCode>,
}

impl HttpError {
    /// Returns true if the error is from [`Response::error_for_status`].
    pub fn is_status(&self) -> bool {
        self.status.is_some()
    }

    /// The status the server answered with, if the error is from
    /// [`Response::error_for_status`].
    pub fn status(&self) -> Option<StatusCode> {
        self.status
    }

    /// `Err` unless `response` is a success.
    ///
    /// Unlike [`reqwest::Response::error_for_status`], a status that is
    /// neither 4xx nor 5xx is an error too, e.g. the 618 GitHub sometimes
    /// answers with.
    #[track_caller]
    pub(crate) fn check_status(
        method: &Method,
        url: &Url,
        response: &reqwest::Response,
    ) -> Result<()> {
        if let Err(err) = response.error_for_status_ref() {
            return Err(err.raise_http(method, url));
        }
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(Exn::new(message!("HTTP status error ({status})"))
                .raise(HttpError {
                    method: method.clone(),
                    url: url.clone(),
                    status: Some(status),
                })
                .into())
        }
    }
}

/// A [`Mirror`] answered 401 Unauthorized.
#[derive(Debug, ThisError)]
#[error(
    "the mirror answered 401 Unauthorized for {}: {}",
    redact_url(url.as_str()),
    if *.sent_credentials { "it rejected the credentials sent to it" } else { "it needs credentials" }
)]
pub struct MirrorUnauthorized {
    /// Where the request was sent, without credentials.
    pub url: Box<url::Url>,
    /// Whether credentials were sent to the mirror.
    pub sent_credentials: bool,
}

#[derive(Debug)]
struct Inner {
    client: reqwest::Client,
    service: DelayRequest,
    mirrors: Mirrors,
    unpack_limit: UnpackLimit,
    max_attempts: NonZeroU32,
}

#[derive(Clone, Debug)]
pub struct Client(Arc<Inner>);

/// Returns the resolver to install on the [`reqwest::ClientBuilder`] for `dns`,
/// or `None` to keep reqwest's default resolver (`getaddrinfo` on a blocking thread).
/// hickory's DoT uses the same minimum TLS version and root certificates as reqwest.
#[cfg_attr(not(feature = "hickory-dns"), allow(unused_variables))]
fn dns_resolver(
    dns: DnsResolver,
    min_tls: TLSVersion,
    certificates: &[Certificate],
) -> Option<Arc<dyn reqwest::dns::Resolve>> {
    match dns {
        #[cfg(windows)]
        DnsResolver::System => Some(Arc::new(WindowsResolver)),
        #[cfg(not(windows))]
        DnsResolver::System => None,
        #[cfg(feature = "hickory-dns")]
        DnsResolver::Hickory => Some(Arc::new(TrustDnsResolver::new(
            min_tls,
            certificates
                .iter()
                .flat_map(|cert| cert.der.iter().cloned())
                .collect(),
        ))),
    }
}

#[cfg_attr(not(feature = "__tls"), allow(unused_variables, unused_mut))]
impl Client {
    /// Construct a new downloader client
    ///
    /// * `per_millis` - The duration (in millisecond) for which at most
    ///   `num_request` can be sent to each host. Increase it if rate-limit
    ///   errors happen.
    /// * `num_request` - maximum number of requests to be processed for
    ///   each `per_millis` duration, for each host.
    ///
    /// The rate limit is kept per host, so a host that rate-limits us only
    /// slows down requests to itself.
    ///
    /// The [`reqwest::Client`] constructed has secure defaults, such as allowing
    /// only TLS v1.2 and above, and disallowing plaintext HTTP altogether. Set
    /// `allow_insecure_http` to `true` to permit plaintext HTTP requests, which
    /// is useful for talking to a registry served over HTTP (e.g. in tests).
    /// `dns` selects the resolver used to look up hostnames, see [`DnsResolver`].
    /// If you need more control, use the `from_builder` variant.
    pub fn new(
        user_agent: impl AsRef<str>,
        min_tls: Option<TLSVersion>,
        allow_insecure_http: bool,
        dns: DnsResolver,
        per_millis: NonZeroU16,
        num_request: NonZeroU64,
        certificates: impl IntoIterator<Item = Certificate>,
    ) -> Result<Self> {
        Self::from_builder(
            Self::default_builder(
                user_agent.as_ref(),
                min_tls,
                allow_insecure_http,
                dns,
                &mut certificates.into_iter(),
            ),
            per_millis,
            num_request,
        )
    }

    /// Constructs a default [`ClientBuilder`].
    ///
    /// This may be used alongside [`Client::from_builder`] to start from reasonable
    /// defaults, but still be able to customise the reqwest instance. Arguments are
    /// as [`Client::new`], but without generic parameters.
    pub fn default_builder(
        user_agent: &str,
        min_tls: Option<TLSVersion>,
        allow_insecure_http: bool,
        dns: DnsResolver,
        certificates: &mut dyn Iterator<Item = Certificate>,
    ) -> ClientBuilder {
        let mut builder = reqwest::ClientBuilder::new()
            .user_agent(user_agent)
            .https_only(!allow_insecure_http)
            .tcp_nodelay(false);

        let min_tls = min_tls
            .map(|tls| tls.max(DEFAULT_MIN_TLS))
            .unwrap_or(DEFAULT_MIN_TLS);
        let certificates: Vec<_> = certificates.collect();

        if let Some(resolver) = dns_resolver(dns, min_tls, &certificates) {
            builder = builder.dns_resolver(resolver);
        }

        #[cfg(feature = "__tls")]
        {
            builder = builder
                .min_tls_version(min_tls.into())
                .tls_certs_merge(certificates.into_iter().map(|cert| cert.reqwest));
        }

        #[cfg(all(reqwest_unstable, feature = "http3"))]
        {
            builder = builder.http3_congestion_bbr().tls_early_data(true);
        }

        builder.into()
    }

    /// Construct a custom client from a [`ClientBuilder`], or a
    /// [`reqwest::ClientBuilder`].
    ///
    /// You may want to also use [`Client::default_builder`].
    pub fn from_builder(
        builder: impl Into<ClientBuilder>,
        per_millis: NonZeroU16,
        num_request: NonZeroU64,
    ) -> Result<Self> {
        Self::from_client_builder(builder.into(), per_millis, num_request)
    }

    fn from_client_builder(
        ClientBuilder {
            inner,
            mirrors,
            unpack_limit,
            max_attempts,
        }: ClientBuilder,
        per_millis: NonZeroU16,
        num_request: NonZeroU64,
    ) -> Result<Self> {
        let client = inner.build()?;

        Ok(Client(Arc::new(Inner {
            client: client.clone(),
            service: DelayRequest::new(
                num_request,
                Duration::from_millis(per_millis.get() as u64),
                client,
            ),
            mirrors: mirrors.into(),
            unpack_limit,
            max_attempts,
        })))
    }

    /// The limit set by [`ClientBuilder::unpack_limit`].
    pub fn unpack_limit(&self) -> UnpackLimit {
        self.0.unpack_limit
    }

    /// Whether requests for `url` are sent to a [`Mirror`].
    ///
    /// What a mirror answers for a host's own pages and APIs can't be
    /// relied on, e.g. a 404 may only mean that it doesn't proxy them.
    pub fn is_mirrored(&self, url: &Url) -> bool {
        self.0.mirrors.is_mirrored(url)
    }
}

impl Inner {
    /// Return `Err(_)` for fatal error that cannot be retried.
    ///
    /// Return `Ok(ControlFlow::Continue(res))` for retryable error, `res`
    /// will contain the previous `Result<Response, ReqwestError>`.
    /// A retryable error could be a `ReqwestError` or `Response` with
    /// unsuccessful status code.
    ///
    /// Return `Ok(ControlFlow::Break(response))` when succeeds and no need
    /// to retry.
    ///
    /// * `request` - `Request::try_clone` must always return `Some`.
    // `request` is not recorded: its `Debug` output holds every header that
    // is not marked as sensitive.
    #[instrument(
        skip_all,
        fields(
            method = format_args!("{}", request.method()),
            url = format_args!("{}", redact_url(request.url().as_str())),
        ),
    )]
    async fn do_send_request(
        &self,
        request: &Request,
    ) -> Result<ControlFlow<reqwest::Response, Result<reqwest::Response, ReqwestError>>, ReqwestError>
    {
        let url = request.url();
        let response = match self.service.call(request).await {
            Err(err) if err.is_timeout() || err.is_connect() => {
                let duration = RETRY_DURATION_FOR_TIMEOUT;

                let what = if err.is_connect() {
                    "Failed to connect"
                } else {
                    "Timed out"
                };
                info!("{what}, delaying further requests to this host by {duration:#?}");

                self.service.add_urls_to_delay(&[url], duration);

                return Ok(ControlFlow::Continue(Err(err)));
            }
            res => res?,
        };

        let status = response.status();

        let add_delay_and_continue = |response: reqwest::Response, duration| {
            info!("Received status code {status}, will wait for {duration:#?} and retry");

            self.service
                .add_urls_to_delay(&[url, response.url()], duration);

            Ok(ControlFlow::Continue(Ok(response)))
        };

        // Some server (looking at you, github GraphQL API) may returns a rate limit
        // even when OK is returned or on other status code (e.g. 453 forbidden).
        if let Some(duration) = rate_limit_retry_after(response.headers()) {
            if duration > MAX_RETRY_DURATION {
                // The limit won't be lifted within our retries (e.g. GitHub's
                // hourly API rate limit), so waiting would only stall the
                // caller: hand the response back and let it decide.
                info!(
                    "Received status code {status}, rate-limited for {duration:#?}, will not retry"
                );
                Ok(ControlFlow::Break(response))
            } else if status.is_success() {
                // E.g. the last request GitHub allows before the reset: the
                // response is fine, only further requests have to wait.
                self.service
                    .add_urls_to_delay(&[url, response.url()], duration);
                Ok(ControlFlow::Break(response))
            } else {
                add_delay_and_continue(response, duration)
            }
        } else {
            match status {
                // Delay further request on rate limit
                StatusCode::SERVICE_UNAVAILABLE | StatusCode::TOO_MANY_REQUESTS => {
                    add_delay_and_continue(response, DEFAULT_RETRY_DURATION_FOR_RATE_LIMIT)
                }

                // Delay further request on timeout
                StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT => {
                    add_delay_and_continue(response, RETRY_DURATION_FOR_TIMEOUT)
                }

                // Transient server errors, e.g. a CDN in front of GitHub
                // releases answering 502 now and then; retried like a timeout,
                // still bounded by `max_attempts`.
                StatusCode::INTERNAL_SERVER_ERROR | StatusCode::BAD_GATEWAY => {
                    add_delay_and_continue(response, RETRY_DURATION_FOR_TIMEOUT)
                }

                _ => Ok(ControlFlow::Break(response)),
            }
        }
    }

    /// * `request` - `Request::try_clone` must always return `Some`.
    async fn send_request_inner(
        &self,
        request: mirror::ToSend<'_>,
    ) -> Result<reqwest::Response, ReqwestError> {
        let mut count = 0;

        // Since max_attempts is non-zero, there is at least one iteration.
        loop {
            // Increment the counter before checking for terminal condition.
            count += 1;

            match self.do_send_request(&request).await? {
                ControlFlow::Break(response) => break Ok(response),
                ControlFlow::Continue(res) if count >= self.max_attempts.get() => {
                    break res;
                }
                _ => (),
            }

            // The delay of the host is enough for the first two retries, the
            // default. When asked for more, back off: the server needs longer
            // to recover. Only this request does, since others to the host
            // may well succeed.
            if count > 2 {
                info!("Failed {count} times, will wait for {BACKOFF:#?} and retry");
                sleep(BACKOFF).await;
            }
        }
    }

    /// * `request` - `Request::try_clone` must always return `Some`.
    /// * `use_mirrors` - `false` for what a [`Mirror`] can't be expected to answer.
    fn send_request<'a>(
        &'a self,
        request: &'a Request,
        use_mirrors: bool,
        error_for_status: bool,
    ) -> impl Future<Output = Result<Response>> + 'a {
        debug!("Downloading from: '{}'", redact_url(request.url().as_str()));

        self.mirrors
            .send(request, use_mirrors, |to_send| {
                self.send_request_inner(to_send)
                    .map_err(|err| err.raise_http(request.method(), request.url()))
            })
            .map(move |response| {
                let response = response?;
                if error_for_status {
                    response.error_for_status()
                } else {
                    Ok(response)
                }
            })
    }
}

impl Client {
    /// * `get_after_404` - Whether a 404 to the `HEAD` is asked again with
    ///   `GET`: some servers answer `HEAD` with 404 for a page `GET` finds.
    async fn head_or_fallback_to_get(
        &self,
        url: Url,
        error_for_status: bool,
        get_after_404: bool,
    ) -> Result<Response> {
        // Built as `get` builds its requests, which takes the credentials
        // out of the url and sends them as basic auth.
        let mut request = match self.0.client.head(url).build() {
            Ok(request) => request,
            Err(err) => return Err(Exn::from(err.without_url())),
        };
        let res = self.0.send_request(&request, true, error_for_status).await;

        let is_retryable = |status| match status {
            StatusCode::NOT_FOUND => get_after_404,
            StatusCode::BAD_REQUEST              // 400
            | StatusCode::UNAUTHORIZED           // 401
            | StatusCode::FORBIDDEN              // 403
            | StatusCode::METHOD_NOT_ALLOWED     // 405
            | StatusCode::GONE => true,          // 410
            _ => false,
        };

        let retry_with_get = match &res {
            Err(err) => err.http_status().is_some_and(is_retryable),
            Ok(response) => is_retryable(response.status()),
        };
        if !retry_with_get {
            return res;
        }

        info!(
            "HEAD on {} is not allowed, fallback to GET",
            redact_url(request.url().as_str())
        );
        *request.method_mut() = Method::GET;
        self.0.send_request(&request, true, error_for_status).await
    }

    /// Check if remote exists using `Method::GET`.
    pub fn remote_gettable(&self, url: Url) -> impl Future<Output = Result<bool>> {
        self.get_if_exists(url)
            .map_ok(|response| response.is_some())
    }

    /// `GET` `url`, returning the response if it is a success, `None` if
    /// the server answered with any other status.
    ///
    /// Its body is left unread: convert it into a
    /// [`Download`](crate::download::Download) to download it without asking
    /// again, or drop it if only whether `url` exists matters.
    pub fn get_if_exists(&self, url: Url) -> impl Future<Output = Result<Option<GetResponse>>> {
        self.get(url.clone()).send(false).map_ok(|response| {
            response.status().is_success().then(|| GetResponse {
                client: self.clone(),
                url,
                response,
            })
        })
    }

    /// Like [`Client::get_if_exists`], but an unsuccessful status is an error,
    /// see [`HttpErrorExt::http_status`].
    pub fn get_response(&self, url: Url) -> impl Future<Output = Result<GetResponse>> {
        self.get(url.clone())
            .send(true)
            .map_ok(|response| GetResponse {
                client: self.clone(),
                url,
                response,
            })
    }

    /// Attempt to get final redirected url using `Method::HEAD` or fallback
    /// to `Method::GET`.
    ///
    /// * `get_after_404` - Whether a 404 to the `HEAD` is asked again with
    ///   `GET`. Pass `false` for servers known to answer `HEAD` like `GET`,
    ///   such as github.com. Other failing statuses always fall back to
    ///   `GET`, since a proxy in between may be the one rejecting `HEAD`.
    pub fn get_redirected_final_url(
        &self,
        url: Url,
        get_after_404: bool,
    ) -> impl Future<Output = Result<Url>> {
        self.head_or_fallback_to_get(url, true, get_after_404)
            .map_ok(|response| response.url().clone())
    }

    /// Create `GET` request to `url` and return a stream of the response data.
    /// On status code other than 200, it will return an error.
    pub fn get_stream(
        &self,
        url: Url,
    ) -> impl Future<Output = Result<impl Stream<Item = Result<Bytes>> + use<>>> {
        self.get(url).send(true).map_ok(Response::bytes_stream)
    }

    /// Create a new request.
    pub fn request(&self, method: Method, url: Url) -> RequestBuilder {
        RequestBuilder {
            client: self.clone(),
            inner: self.0.client.request(method, url),
        }
    }

    /// Create a new GET request.
    pub fn get(&self, url: Url) -> RequestBuilder {
        self.request(Method::GET, url)
    }

    /// Create a new POST request.
    pub fn post(&self, url: Url, body: impl Into<Body>) -> RequestBuilder {
        self.request(Method::POST, url).body(body.into())
    }
}

/// How long `headers` asks to wait before the next request, if they signal a
/// rate limit: a `Retry-After`, or `x-ratelimit-remaining: 0` with the
/// `x-ratelimit-reset` time.
pub fn rate_limit_retry_after(headers: &HeaderMap) -> Option<Duration> {
    static HEADER_VALUE_0: HeaderValue = HeaderValue::from_static("0");

    if let Some(duration) = parse_header_retry_after(headers) {
        Some(duration)
    } else if headers.get("x-ratelimit-remaining") == Some(&HEADER_VALUE_0) {
        Some(
            headers
                .get("x-ratelimit-reset")
                .and_then(parse_header_ratelimit_reset)
                .unwrap_or(DEFAULT_RETRY_DURATION_FOR_RATE_LIMIT),
        )
    } else {
        None
    }
}

fn parse_header_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let header = headers
        .get_all(RETRY_AFTER)
        .into_iter()
        .next_back()?
        .to_str()
        .ok()?;

    match header.parse::<u64>() {
        Ok(dur) => Some(Duration::from_secs(dur)),
        Err(_) => {
            let system_time = parse_http_date(header).ok()?;

            let retry_after_unix_timestamp =
                system_time.duration_since(SystemTime::UNIX_EPOCH).ok()?;

            let curr_time_unix_timestamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .expect("SystemTime before UNIX EPOCH!");

            // retry_after_unix_timestamp - curr_time_unix_timestamp
            // If underflows, returns Duration::ZERO.
            Some(retry_after_unix_timestamp.saturating_sub(curr_time_unix_timestamp))
        }
    }
}

/// Parse an `x-ratelimit-reset` header value into a wait [`Duration`].
///
/// Handles three formats:
/// - **Delta-seconds**: e.g. `6` (IETF)
/// - **Unix epoch timestamp**: e.g. `1771237802` (GitHub)
/// - **HTTP-date**: e.g. `Fri, 01 Jan 2038 00:00:00 GMT` (RFC 7231)
///
/// See <https://docs.github.com/en/rest/using-the-rest-api/rate-limits-for-the-rest-api>.
fn parse_header_ratelimit_reset(value: &HeaderValue) -> Option<Duration> {
    parse_header_ratelimit_reset_with_current_time(
        value,
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("SystemTime before UNIX EPOCH!"),
    )
}

fn parse_header_ratelimit_reset_with_current_time(
    value: &HeaderValue,
    curr_time_unix_timestamp: Duration,
) -> Option<Duration> {
    /// Values at or above this are Unix epoch timestamps; below are delta-seconds.
    const EPOCH_THRESHOLD: u64 = 1_000_000_000; // 2001-09-09T01:46:40Z

    let header = value.to_str().ok()?;

    let reset_unix_timestamp = match header.parse::<u64>() {
        // Delta-seconds: use directly.
        Ok(secs) if secs < EPOCH_THRESHOLD => return Some(Duration::from_secs(secs)),
        // Epoch timestamp (e.g. GitHub x-ratelimit-reset).
        Ok(epoch) => Duration::from_secs(epoch),
        // HTTP-date (RFC 7231 IMF-fixdate).
        Err(_) => parse_http_date(header)
            .ok()?
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?,
    };

    Some(reset_unix_timestamp.saturating_sub(curr_time_unix_timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Instant;

    use binstalk_types::SecretString;

    use crate::test_server::{TestServer, empty_response};

    fn epoch(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    /// A client allowing plaintext HTTP, with `mirrors`.
    fn test_client_with_mirrors(mirrors: impl IntoIterator<Item = Mirror>) -> Client {
        let builder = Client::default_builder(
            "cargo-binstall-test",
            None,
            true,
            DnsResolver::default(),
            &mut std::iter::empty(),
        )
        .mirrors(mirrors);
        Client::from_builder(
            builder,
            NonZeroU16::new(10).unwrap(),
            NonZeroU64::new(1).unwrap(),
        )
        .unwrap()
    }

    fn test_client(allow_insecure_http: bool) -> Client {
        Client::new(
            "cargo-binstall-test",
            None,
            allow_insecure_http,
            DnsResolver::default(),
            NonZeroU16::new(10).unwrap(),
            NonZeroU64::new(1).unwrap(),
            [],
        )
        .unwrap()
    }

    /// Every log line of a request shows what `Debug` prints for it.
    #[test]
    fn sensitive_header_is_not_in_debug_output() {
        let url = Url::parse("https://example.com").unwrap();
        let request = test_client(false)
            .get(url)
            .header("Accept", "text/plain")
            .sensitive_header("Authorization", HeaderValue::from_static("secret-token"));

        let debug = format!("{request:?}");
        assert!(debug.contains("text/plain"), "{debug}");
        assert!(!debug.contains("secret-token"), "{debug}");

        let request = request.inner.build().unwrap();
        assert_eq!(request.headers()["Authorization"], "secret-token");
        assert!(!format!("{request:?}").contains("secret-token"));

        let token = SecretString::from_string("secret-token".into());
        let ptr = token.as_ptr();
        let value = sensitive_header_value(token).unwrap();
        assert!(value.is_sensitive());
        // Moved, not copied.
        assert_eq!(value.as_bytes().as_ptr(), ptr);
    }

    /// Credentials in a url, such as a registry's
    /// `sparse+https://user:<token>@host/index/`, are left out of every log
    /// line and every error, whatever the request comes to.
    #[tokio::test]
    async fn no_credentials_in_logs_or_errors() {
        use std::sync::{Arc, Mutex};

        const SECRETS: [&str; 3] = ["CANARY-USER", "CANARY-PASSWORD", "CANARY-QUERY"];

        #[derive(Clone, Default)]
        struct Logs(Arc<Mutex<Vec<u8>>>);

        impl std::io::Write for Logs {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let logs = Logs::default();
        let _guard = tracing::subscriber::set_default(
            tracing_subscriber::fmt()
                .with_max_level(tracing::Level::TRACE)
                .with_writer({
                    let logs = logs.clone();
                    move || logs.clone()
                })
                .finish(),
        );

        let ok = "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";
        let not_allowed = empty_response("405 Method Not Allowed");
        let not_found = empty_response("404 Not Found");
        let error = empty_response("500 Internal Server Error");
        // Cut short, then continued, or not.
        let cut_short = "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nok";
        let the_rest = "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes 2-3/4\r\n\
            Content-Length: 2\r\nConnection: close\r\n\r\nok";

        let client = test_client(true);
        let server = TestServer::bind().await;
        let addr = server.addr();
        let served = server.serve(
            [
                ok.as_bytes().to_vec(),
                not_allowed,
                ok.as_bytes().to_vec(),
                not_found,
            ]
            .into_iter()
            .chain(std::iter::repeat_n(
                error,
                client.0.max_attempts.get() as usize,
            ))
            .chain([cut_short, the_rest, cut_short, ok, cut_short].map(|r| r.as_bytes().to_vec())),
        );
        let url = |addr| {
            Url::parse(&format!(
                "http://CANARY-USER:CANARY-PASSWORD@{addr}/index/config.json?CANARY-QUERY"
            ))
            .unwrap()
        };

        let mut errors = Vec::new();

        client.get(url(addr)).send(true).await.unwrap();
        client
            .get_redirected_final_url(url(addr), true)
            .await
            .unwrap();
        errors.push(client.get(url(addr)).send(true).await.unwrap_err());
        errors.push(client.get(url(addr)).send(true).await.unwrap_err());
        let download = || crate::download::Download::new(client.clone(), url(addr)).into_bytes();
        assert_eq!(&download().await.unwrap()[..], b"okok");
        errors.push(download().await.unwrap_err());
        // Continued once the server is gone.
        errors.push(download().await.unwrap_err());
        // Each sent its credentials as basic auth, the `HEAD` too.
        for request in served.requests().await {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("\r\nauthorization: basic "),
                "{request}"
            );
        }

        // A mirror is sent the rest of the url, query included.
        let mirror = TestServer::bind().await;
        let mirror_url = mirror.url("/m/");
        let served = mirror.serve([empty_response("401 Unauthorized")]);
        let mirrored = test_client_with_mirrors([Mirror::new(
            Url::parse(&format!("http://{addr}/")).unwrap(),
            mirror_url,
        )
        .unwrap()]);
        let err = mirrored.get(url(addr)).send(true).await.unwrap_err();
        assert!(err.find::<MirrorUnauthorized>().is_some(), "{err:?}");
        errors.push(err);
        served.requests().await;

        // Nothing listens there any more.
        errors.push(client.get(url(addr)).send(true).await.unwrap_err());

        // Git sends its requests with this client too. Here it is redirected to
        // a url with a query, which then fails. (The url asked for has no query
        // yet: simple-git logs it with its query.)
        #[cfg(feature = "git")]
        {
            let server = TestServer::bind().await;
            let git_addr = server.addr();
            let moved = "HTTP/1.1 302 Found\r\nLocation: /moved/info/refs?CANARY-QUERY\r\n\
                Content-Length: 0\r\nConnection: close\r\n\r\n";
            let served = server.serve([moved.as_bytes().to_vec(), empty_response("404 Not Found")]);
            // gix sends no credentials over plain http.
            let git_url = Url::parse(&format!("http://{git_addr}/repo")).unwrap();
            let client = client.clone();
            // The logs of this thread are recorded too.
            let dispatch = tracing::dispatcher::get_default(Clone::clone);
            let err = tokio::task::spawn_blocking(move || {
                let _guard = tracing::dispatcher::set_default(&dispatch);
                let dir = tempfile::tempdir().unwrap();
                client
                    .git_fetch_head(&git_url, dir.path(), true, Default::default())
                    .map(|_| ())
                    .unwrap_err()
            })
            .await
            .unwrap();
            errors.push(err);
            served.requests().await;
        }

        let logs = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(logs.contains(&addr.to_string()), "{logs}");
        for err in errors {
            for shown in [
                err.to_string(),
                format!("{err:?}"),
                err.display_chain().to_string(),
            ] {
                for secret in SECRETS {
                    assert!(!shown.contains(secret), "{shown}");
                }
            }
        }
        for secret in SECRETS {
            assert!(!logs.contains(secret), "{logs}");
        }
    }

    #[cfg(feature = "hickory-dns")]
    #[test]
    fn dns_resolver_defaults_to_hickory() {
        assert_eq!(DnsResolver::default(), DnsResolver::Hickory);
    }

    #[cfg(not(feature = "hickory-dns"))]
    #[test]
    fn dns_resolver_defaults_to_system_without_hickory() {
        assert_eq!(DnsResolver::default(), DnsResolver::System);
    }

    #[cfg(not(windows))]
    #[test]
    fn system_dns_keeps_reqwest_default_resolver() {
        assert!(dns_resolver(DnsResolver::System, DEFAULT_MIN_TLS, &[]).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn system_dns_uses_getaddrinfoexw_on_windows() {
        assert!(dns_resolver(DnsResolver::System, DEFAULT_MIN_TLS, &[]).is_some());
    }

    #[cfg(feature = "hickory-dns")]
    #[test]
    fn hickory_dns_installs_custom_resolver() {
        assert!(dns_resolver(DnsResolver::Hickory, DEFAULT_MIN_TLS, &[]).is_some());
    }

    #[test]
    fn client_builds_with_either_dns_resolver() {
        #[cfg(feature = "hickory-dns")]
        let resolvers = [DnsResolver::System, DnsResolver::Hickory];
        #[cfg(not(feature = "hickory-dns"))]
        let resolvers = [DnsResolver::System];

        for dns in resolvers {
            Client::new(
                "cargo-binstall-test",
                None,
                false,
                dns,
                NonZeroU16::new(10).unwrap(),
                NonZeroU64::new(1).unwrap(),
                [],
            )
            .unwrap();
        }
    }

    #[test]
    fn delta_seconds() {
        let dur = parse_header_ratelimit_reset(&HeaderValue::from_static("6")).unwrap();
        assert_eq!(dur, Duration::from_secs(6));
    }

    #[test]
    fn epoch_timestamp() {
        let now = epoch(1700000000);

        let hv: HeaderValue = format!("{}", 1700000000 + 123).parse().unwrap();
        let dur = parse_header_ratelimit_reset_with_current_time(&hv, now).unwrap();
        assert_eq!(dur, Duration::from_secs(123));
    }

    #[test]
    fn epoch_in_the_past() {
        let dur = parse_header_ratelimit_reset_with_current_time(
            &HeaderValue::from_static("1700000000"),
            epoch(1700000000 + 30),
        )
        .unwrap();
        assert_eq!(dur, Duration::ZERO);
    }

    #[test]
    fn http_date() {
        // Fri, 01 Jan 2038 00:00:00 GMT = epoch 2145916800
        let hv = HeaderValue::from_static("Fri, 01 Jan 2038 00:00:00 GMT");
        let dur =
            parse_header_ratelimit_reset_with_current_time(&hv, epoch(2145916800 - 600)).unwrap();
        assert_eq!(dur, Duration::from_secs(600));
    }

    #[tokio::test]
    async fn allow_insecure_http_permits_plaintext_http() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([OK]);

        let body = test_client(true)
            .get(url)
            .send(true)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&body[..], b"ok");

        assert_eq!(server.requests().await.len(), 1);
    }

    /// A 200 with `ok` in it.
    const OK: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

    #[tokio::test]
    async fn sends_requests_to_mirror() {
        let server = TestServer::bind().await;
        let addr = server.addr();
        // Like a mirror passing on a redirect of a renamed GitHub repo.
        let server = server.serve([
            &b"HTTP/1.1 301 Moved Permanently\r\nLocation: /m/New/Repo\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
            OK,
        ]);

        let client =
            test_client_with_mirrors([format!("https://github.com/=http://user:pass@{addr}/m/")
                .parse()
                .unwrap()]);
        assert!(client.is_mirrored(&Url::parse("https://github.com/o/r").unwrap()));
        assert!(!client.is_mirrored(&Url::parse("https://gitlab.com/o/r").unwrap()));
        let response = client
            .get(Url::parse("https://github.com/old/repo?x=1").unwrap())
            .bearer_auth(&"gh-token")
            .send(true)
            .await
            .unwrap();
        // The url asked for, not where the mirror redirected to.
        assert_eq!(response.url().as_str(), "https://github.com/old/repo?x=1");
        assert_eq!(&response.bytes().await.unwrap()[..], b"ok");

        let heads = server
            .requests()
            .await
            .into_iter()
            .map(|head| head.to_lowercase())
            .collect::<Vec<_>>();
        assert!(
            heads[0].starts_with("get /m/old/repo?x=1 http/1.1"),
            "{}",
            heads[0]
        );
        assert!(
            heads[1].starts_with("get /m/new/repo http/1.1"),
            "{}",
            heads[1]
        );
        // The mirror gets its own credentials, never the GitHub token.
        assert!(
            heads[0].contains("authorization: basic dxnlcjpwyxnz"),
            "{}",
            heads[0]
        );
        assert!(!heads.iter().any(|head| head.contains("gh-token")));
    }

    /// A 401 from a mirror is an error, not a missing file, and isn't asked
    /// again with `GET` after a `HEAD`.
    #[tokio::test]
    async fn mirror_401_is_an_error() {
        for (to, sent_credentials) in [("", false), ("user:pass@", true)] {
            let server = TestServer::bind().await;
            let addr = server.addr();
            let server = server.serve(vec![empty_response("401 Unauthorized"); 2]);

            let client =
                test_client_with_mirrors([format!("https://github.com/=http://{to}{addr}/m/")
                    .parse()
                    .unwrap()]);
            let url = Url::parse("https://github.com/o/r/releases/download/v1/a.tgz").unwrap();
            let err = client.get_if_exists(url.clone()).await.unwrap_err();
            assert!(
                matches!(
                    err.find::<MirrorUnauthorized>(),
                    Some(MirrorUnauthorized { url, sent_credentials: sent })
                        if url.as_str() == format!("http://{addr}/m/o/r/releases/download/v1/a.tgz")
                            && *sent == sent_credentials
                ),
                "{err:?}"
            );
            let chain = err.display_chain().to_string();
            assert!(!chain.contains("pass"), "{chain}");
            let err = client
                .get_redirected_final_url(url, true)
                .await
                .unwrap_err();
            assert!(err.contains::<MirrorUnauthorized>(), "{err:?}");

            assert_eq!(server.requests().await.len(), 2);
        }
    }

    /// A 401 after a redirect on the mirror's own host is the mirror's, with
    /// the url the request was sent to, not the one that answered.
    #[tokio::test]
    async fn mirror_redirect_to_its_own_401() {
        let server = TestServer::bind().await;
        let addr = server.addr();
        let server = server.serve([
            b"HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            empty_response("401 Unauthorized"),
        ]);

        let client = test_client_with_mirrors([format!("https://github.com/=http://{addr}/m/")
            .parse()
            .unwrap()]);
        let url = Url::parse("https://github.com/o/r/releases/download/v1/a.tgz").unwrap();
        let err = client.get_if_exists(url).await.unwrap_err();
        assert!(
            matches!(
                err.find::<MirrorUnauthorized>(),
                Some(MirrorUnauthorized { url, .. })
                    if url.as_str() == format!("http://{addr}/m/o/r/releases/download/v1/a.tgz")
            ),
            "{err:?}"
        );
        assert_eq!(server.requests().await.len(), 2);
    }

    /// A 401 from where the mirror redirected to is not the mirror's.
    #[tokio::test]
    async fn mirror_redirect_to_401_is_not_the_mirrors() {
        let elsewhere = TestServer::bind().await;
        let elsewhere_url = elsewhere.url("/a.tgz");
        let elsewhere = elsewhere.serve([empty_response("401 Unauthorized")]);
        let server = TestServer::bind().await;
        let addr = server.addr();
        let server = server.serve([format!(
            "HTTP/1.1 302 Found\r\nLocation: {elsewhere_url}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )]);

        let client = test_client_with_mirrors([format!("https://github.com/=http://{addr}/m/")
            .parse()
            .unwrap()]);
        let url = Url::parse("https://github.com/o/r/releases/download/v1/a.tgz").unwrap();
        assert!(client.get_if_exists(url).await.unwrap().is_none());

        assert_eq!(server.requests().await.len(), 1);
        assert_eq!(elsewhere.requests().await.len(), 1);
    }

    /// A request for the mirror's own url is not mirrored, so its response
    /// keeps its url.
    #[tokio::test]
    async fn requests_to_the_mirror_itself_are_not_mapped_back() {
        let server = TestServer::bind().await;
        let addr = server.addr();
        let url = server.url("/m/o/r");
        let server = server.serve([empty_response("200 OK")]);

        let client = test_client_with_mirrors([format!("https://github.com/=http://{addr}/m/")
            .parse()
            .unwrap()]);
        let response = client.get(url.clone()).send(true).await.unwrap();
        assert_eq!(response.url(), &url);

        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn retries_transient_server_errors() {
        for status in ["500 Internal Server Error", "502 Bad Gateway"] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            let server = server.serve([empty_response(status), OK.to_vec()]);

            let body = test_client(true)
                .get(url)
                .send(true)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            assert_eq!(&body[..], b"ok", "after a {status}");
            assert_eq!(server.requests().await.len(), 2, "after a {status}");
        }
    }

    #[tokio::test]
    async fn max_retries_bounds_the_requests() {
        for max_retries in [0, 1, 4] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            let requests = max_retries as usize + 1;
            let server = server.serve(vec![empty_response("502 Bad Gateway"); requests]);

            let builder = Client::default_builder(
                "cargo-binstall-test",
                None,
                true,
                DnsResolver::default(),
                &mut std::iter::empty(),
            )
            .max_retries(max_retries);
            let client = Client::from_builder(
                builder,
                NonZeroU16::new(10).unwrap(),
                NonZeroU64::new(1).unwrap(),
            )
            .unwrap();

            let start = Instant::now();
            let err = client.get(url).send(true).await.unwrap_err();
            assert_eq!(err.http_status(), Some(StatusCode::BAD_GATEWAY));
            assert!(start.elapsed() >= BACKOFF * max_retries.saturating_sub(2));
            assert_eq!(server.requests().await.len(), requests);
        }
    }

    #[tokio::test]
    async fn errors_after_a_redirect_do_not_show_its_secrets() {
        let not_found = empty_response("404 Not Found");
        let cut_short =
            b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nok".to_vec();

        // `None` is redirected again until the client gives up.
        for (answer, whole) in [
            (Some(not_found), true),
            (Some(cut_short.clone()), true),
            (Some(cut_short), false),
            (None, true),
        ] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            let target = format!("{}/to", server.addr());
            let redirect = format!(
                "HTTP/1.1 302 Found\r\n\
                Location: http://SECRET-USER:SECRET-PASSWORD@{target}?SECRET-QUERY\r\n\
                Content-Length: 0\r\nConnection: close\r\n\r\n"
            )
            .into_bytes();
            let redirects = if answer.is_some() { 1 } else { 11 };
            let mut responses = vec![redirect; redirects];
            responses.extend(answer);
            let server = server.serve(responses);

            let err = async {
                let mut response = test_client(true).get(url).send(true).await?;
                if whole {
                    response.bytes().await?;
                } else {
                    while response.chunk().await?.is_some() {}
                }
                Ok::<_, Exn>(())
            }
            .await
            .unwrap_err();
            server.requests().await;

            for shown in [err.display_chain().to_string(), format!("{err:?}")] {
                assert!(shown.contains(&target), "{shown}");
                assert!(!shown.contains("SECRET"), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn rejects_unknown_non_success_status() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([empty_response("618 Unknown")]);

        let err = test_client(true).get(url).send(true).await.unwrap_err();
        let Some(err) = err.find::<HttpError>() else {
            panic!("expected an http error, got {err:?}")
        };
        assert_eq!(err.status(), Some(StatusCode::from_u16(618).unwrap()));
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn https_only_rejects_plaintext_http_by_default() {
        // No server is needed here: with `https_only` the request is rejected
        // before any connection is attempted.
        let url = Url::parse("http://127.0.0.1:1/").unwrap();
        let res = test_client(false).get(url).send(true).await;
        assert!(
            res.is_err(),
            "plaintext http should be rejected unless allow_insecure_http is set"
        );
    }

    #[tokio::test]
    async fn does_not_retry_long_rate_limits() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        // Like GitHub's REST API once the hourly limit is used up.
        let server = server.serve([
            b"HTTP/1.1 403 Forbidden\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 3600\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        ]);

        let start = std::time::Instant::now();
        let response = test_client(true).get(url).send(false).await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            rate_limit_retry_after(response.headers()),
            Some(Duration::from_secs(3600))
        );
        assert!(start.elapsed() < Duration::from_secs(10));
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn keeps_successful_response_with_rate_limit_headers() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        // The last request allowed before the limit resets.
        let server = server.serve([
            b"HTTP/1.1 200 OK\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 1\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
        ]);

        let body = test_client(true)
            .get(url)
            .send(true)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&body[..], b"ok");
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn get_redirected_final_url_asks_again_with_get_after_head_404() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        // A 404 for the `HEAD`, then a 200 for a `GET` asking again.
        let server = server.serve([empty_response("404 Not Found"), empty_response("200 OK")]);

        test_client(true)
            .get_redirected_final_url(url, true)
            .await
            .unwrap();
        assert_eq!(server.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn get_redirected_final_url_without_get_after_404_does_not_ask_again() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        // Only the 404: a GET asking again finds nobody listening.
        let server = server.serve([empty_response("404 Not Found")]);

        let err = test_client(true)
            .get_redirected_final_url(url, false)
            .await
            .unwrap_err();
        let Some(err) = err.find::<HttpError>() else {
            panic!("expected an http error, got {err:?}")
        };
        assert_eq!(err.method, Method::HEAD);
        assert_eq!(err.status(), Some(StatusCode::NOT_FOUND));
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn get_redirected_final_url_without_get_after_404_still_gets_after_405() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        // Like a proxy that rejects HEAD.
        let server = server.serve([
            empty_response("405 Method Not Allowed"),
            empty_response("200 OK"),
        ]);

        test_client(true)
            .get_redirected_final_url(url, false)
            .await
            .unwrap();
        assert_eq!(server.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn get_redirected_final_url_without_get_after_404_follows_redirects() {
        let server = TestServer::bind().await;
        let url = server.url("/old");
        let redirect = format!(
            "HTTP/1.1 301 Moved Permanently\r\nLocation: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            server.url("/new"),
        );
        let server = server.serve([redirect.into_bytes(), empty_response("200 OK")]);

        let final_url = test_client(true)
            .get_redirected_final_url(url, false)
            .await
            .unwrap();
        assert_eq!(final_url.path(), "/new");
        assert_eq!(server.requests().await.len(), 2);
    }

    #[tokio::test]
    async fn retries_short_rate_limits() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([
            &b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"[..],
            OK,
        ]);

        let body = test_client(true)
            .get(url)
            .send(true)
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert_eq!(&body[..], b"ok");
        assert_eq!(server.requests().await.len(), 2);
    }
}
