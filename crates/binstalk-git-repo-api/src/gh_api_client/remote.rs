use std::{
    future::ready,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use base64::prelude::{BASE64_STANDARD, Engine as _};
use binstalk_types::{
    Redacted,
    downloader::{BoxFuture, Bytes, Download, ErrorKind, Git, Headers, Remote, Url},
    errors::{Error, OptionExt, Result, bail},
    message, redact_url,
};
use tracing::warn;
use zeroize::Zeroizing;

use super::GhApiError;

/// default retry duration if x-ratelimit-reset is not found in response header
const DEFAULT_RETRY_DURATION: Duration = Duration::from_secs(10 * 60);

/// A [`Remote`] that is only GitHub, and has the token with the rules to use it:
///
/// - Requests to anything but github.com and its API fail, without being sent.
/// - The token is sent with every request, until GitHub rejects it.
/// - It remembers until when the API limits the rate, see [`GhRemote::check_rate_limit`].
#[derive(Debug)]
pub(super) struct GhRemote {
    client: Arc<dyn Remote>,

    token: Option<Redacted<Zeroizing<Box<str>>>>,
    is_token_valid: AtomicBool,

    limited_until: Mutex<Option<Instant>>,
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
fn git_auth(token: &str) -> Zeroizing<String> {
    let credentials = Zeroizing::new(["x-access-token:", token].concat());
    let encoded = Zeroizing::new(BASE64_STANDARD.encode(&*credentials));
    Zeroizing::new(["Basic ", &encoded].concat())
}

impl GhRemote {
    pub(super) fn new(client: Arc<dyn Remote>, token: Option<Zeroizing<Box<str>>>) -> Self {
        Self {
            client,
            token: token.and_then(sanitize_token).map(Redacted::new),
            is_token_valid: AtomicBool::new(true),
            limited_until: Default::default(),
        }
    }

    /// The one it sends with, without the token and for any url.
    pub(super) fn client(&self) -> &Arc<dyn Remote> {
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

    /// Fails with [`GhApiError::RateLimit`] while the API limits the rate.
    ///
    /// Requests are sent anyway, as the client waits for a short limit itself: check it
    /// first if there is something better to do than to wait.
    pub(super) fn check_rate_limit(&self) -> Result<()> {
        let mut guard = self.limited_until.lock().unwrap();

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

    /// * `retry_after` - How long the limit lasts, if GitHub says.
    pub(super) fn note_rate_limit(&self, retry_after: Option<Duration>) {
        *self.limited_until.lock().unwrap() =
            Some(Instant::now() + retry_after.unwrap_or(DEFAULT_RETRY_DURATION));
    }

    /// `send` a request to `url` with `headers` and the token.
    fn send<'a>(
        &'a self,
        url: Url,
        headers: Headers<'_>,
        send: impl FnOnce(Url, Headers<'_>) -> BoxFuture<'a, Result<Box<dyn Download>>>,
    ) -> BoxFuture<'a, Result<Box<dyn Download>>> {
        let is_api = match check_host(&url) {
            Ok(is_api) => is_api,
            Err(err) => return Box::pin(ready(Err(err))),
        };
        let is_git = !is_api && url.path().ends_with("/git-upload-pack");

        let authorization = self
            .token()
            .map(if is_git { git_auth } else { bearer_auth });
        let mut headers = headers.to_vec();
        if let Some(authorization) = &authorization {
            headers.push(("authorization", authorization));
        }
        let has_token = authorization.is_some();
        let answer = send(url, &headers);

        Box::pin(async move {
            let res = answer.await;
            match res.as_ref().err().and_then(|err| self.error_kind(err)) {
                // The API may still take a token that the git server rejects.
                Some(ErrorKind::Unauthorized) if has_token && !is_git => {
                    self.is_token_valid.store(false, Relaxed);
                }
                Some(ErrorKind::RateLimit {
                    retry_after: retry_after @ Some(_),
                }) if is_api => self.note_rate_limit(retry_after),
                _ => (),
            }
            res
        })
    }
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
        self.send(url, headers, |url, headers| self.client.get(url, headers))
    }

    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn Download>>> {
        self.send(url, headers, |url, headers| {
            self.client.post(url, headers, body)
        })
    }

    fn error_kind(&self, err: &Error) -> Option<ErrorKind> {
        self.client.error_kind(err)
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

#[cfg(test)]
mod test {
    use binstalk_types::errors::Exn;

    use super::*;

    const TOKEN: &str = "ghp_abc123";

    /// Fails every request with one [`ErrorKind`], and keeps the `authorization` of each.
    #[derive(Debug)]
    struct Failing {
        kind: ErrorKind,
        authorizations: Mutex<Vec<Option<String>>>,
    }

    impl Failing {
        fn fail<T: Send + 'static>(&self, headers: Headers<'_>) -> BoxFuture<'_, Result<T>> {
            let authorization = headers.iter().find(|(name, _)| *name == "authorization");
            self.authorizations
                .lock()
                .unwrap()
                .push(authorization.map(|(_, value)| value.to_string()));
            Box::pin(ready(Err(Exn::from(message!("failed")))))
        }
    }

    impl Remote for Failing {
        fn get(&self, _: Url, headers: Headers<'_>) -> BoxFuture<'_, Result<Box<dyn Download>>> {
            self.fail(headers)
        }

        fn post(
            &self,
            _: Url,
            headers: Headers<'_>,
            _: Bytes,
        ) -> BoxFuture<'_, Result<Box<dyn Download>>> {
            self.fail(headers)
        }

        fn error_kind(&self, _: &Error) -> Option<ErrorKind> {
            Some(self.kind)
        }

        fn is_mirrored(&self, _: &Url) -> bool {
            false
        }

        fn get_redirected_final_url(&self, _: Url, _: bool) -> BoxFuture<'_, Result<Url>> {
            self.fail(&[])
        }

        fn git(&self) -> Option<Arc<dyn Git>> {
            None
        }
    }

    fn failing(kind: ErrorKind) -> (Arc<Failing>, GhRemote) {
        let client = Arc::new(Failing {
            kind,
            authorizations: Default::default(),
        });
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
            *client.authorizations.lock().unwrap(),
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
        assert!(client.authorizations.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_rejected_token_is_not_sent_again() {
        let (client, remote) = failing(ErrorKind::Unauthorized);

        // The API may still take it.
        remote.post(url(GIT), &[], Bytes::new()).await.unwrap_err();
        assert!(remote.has_token());

        remote.get(url(API), &[]).await.unwrap_err();
        assert!(!remote.has_token());
        remote.require_token().unwrap_err();

        remote.get(url(API), &[]).await.unwrap_err();
        assert_eq!(
            *client.authorizations.lock().unwrap(),
            [Some(BASIC.to_owned()), Some(BEARER.to_owned()), None]
        );
    }

    #[tokio::test]
    async fn rate_limit_of_the_api_is_remembered() {
        const HOUR: Option<Duration> = Some(Duration::from_secs(3600));
        for (page, retry_after, is_limited) in
            [(API, HOUR, true), (API, None, false), (PAGE, HOUR, false)]
        {
            let (_, remote) = failing(ErrorKind::RateLimit { retry_after });
            remote.check_rate_limit().unwrap();
            remote.get(url(page), &[]).await.unwrap_err();
            assert_eq!(remote.check_rate_limit().is_err(), is_limited, "{page}");
        }
    }
}
