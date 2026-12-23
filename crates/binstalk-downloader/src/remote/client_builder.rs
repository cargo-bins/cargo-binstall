use std::{fmt, time::Duration};

use binstalk_types::errors::{Result, ResultExt};

use super::{Certificate, Mirror, TLSVersion, UnpackLimit, proxy::libcurl_proxy_url};

/// A [`reqwest::ClientBuilder`], and what [`Client`](super::Client) adds to
/// it, see [`Client::default_builder`](super::Client::default_builder).
///
/// reqwest's own settings take the builder by value, so use
/// [`ClientBuilder::map`] for those.
#[derive(Debug)]
pub struct ClientBuilder {
    pub(super) inner: reqwest::ClientBuilder,
    pub(super) mirrors: Vec<Mirror>,
    pub(super) unpack_limit: UnpackLimit,
    pub(super) max_retries: u32,
    pub(super) connection: ConnectionSettings,
}

impl ClientBuilder {
    /// Apply `f` to the [`reqwest::ClientBuilder`].
    pub fn map(mut self, f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> Self {
        self.inner = f(self.inner);
        self
    }

    /// Sends every request through `proxy`, a proxy in the format of Cargo's
    /// `http.proxy` setting, which is libcurl's:
    /// `[scheme://][user:password@]host[:port]`.
    ///
    /// As with Cargo, `proxy` takes precedence over the proxy reqwest takes
    /// from the `HTTPS_PROXY`, `HTTP_PROXY` and `ALL_PROXY` environment
    /// variables and the system settings, while hosts in `NO_PROXY` are still
    /// reached directly. An empty `proxy` leaves the builder unchanged, so
    /// reqwest's default proxies still apply.
    pub fn cargo_http_proxy(mut self, proxy: &str) -> Result<Self> {
        if proxy.is_empty() {
            return Ok(self);
        }

        // Not in the message: the proxy may have a password in it.
        let proxy = libcurl_proxy_url(proxy).or_raise_simple_msg("invalid proxy URL")?;
        let proxy = reqwest::Proxy::all(proxy)?.no_proxy(reqwest::NoProxy::from_env());

        self.connection.proxy = Some(proxy.clone());

        // `ClientBuilder::proxy` also turns off reqwest's default proxies,
        // which reqwest has no public API to add back. They would never be
        // reached anyway: they are only tried for a request no added proxy
        // takes, and this one takes every request except to hosts in
        // `NO_PROXY`, which reqwest's defaults leave out too.
        Ok(self.map(|builder| builder.proxy(proxy)))
    }

    /// Send the requests for urls under a [`Mirror`]'s prefix to the mirror
    /// instead, see [`Mirror`].
    ///
    /// When several mirrors match a url, the one with the longest prefix is
    /// used. The responses of the mirror keep the urls asked for, see
    /// [`Response::url`](super::Response::url).
    pub fn mirrors(mut self, mirrors: impl IntoIterator<Item = Mirror>) -> Self {
        self.mirrors.extend(mirrors);
        self
    }

    /// Cap how much extracting what the client downloads may write to disk,
    /// [`UnpackLimit::DEFAULT`] unless set, for the
    /// [`ExtractDir`](crate::download::ExtractDir)s made with
    /// [`Client::unpack_limit`](super::Client::unpack_limit).
    ///
    /// Extraction fails with
    /// [`UnpackLimitExceeded`](crate::download::UnpackLimitExceeded)
    /// once a download goes over it.
    pub fn unpack_limit(mut self, unpack_limit: UnpackLimit) -> Self {
        self.unpack_limit = unpack_limit;
        self
    }

    /// Give up on connecting, or on waiting for more of a response, after
    /// `timeout`. There is no timeout if it is zero or never set.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.connection.timeout = Some(timeout);
        if timeout.is_zero() {
            return self;
        }
        self.map(|builder| builder.connect_timeout(timeout).read_timeout(timeout))
    }

    /// How often a request is sent again after a timeout, a failure to connect
    /// or a transient error status, 2 times unless set.
    ///
    /// Continuing a download that broke partway is not counted.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }
}

impl From<reqwest::ClientBuilder> for ClientBuilder {
    fn from(inner: reqwest::ClientBuilder) -> Self {
        Self {
            inner,
            mirrors: Vec::new(),
            unpack_limit: UnpackLimit::DEFAULT,
            max_retries: 2,
            connection: ConnectionSettings::default(),
        }
    }
}

/// What [`Client::configure_blocking`](super::Client::configure_blocking)
/// sets, as a [`reqwest::ClientBuilder`] can't be read back.
#[cfg_attr(not(feature = "blocking"), allow(dead_code))]
#[derive(Default)]
pub(super) struct ConnectionSettings {
    pub(super) proxy: Option<reqwest::Proxy>,
    pub(super) timeout: Option<Duration>,
    pub(super) min_tls: Option<TLSVersion>,
    pub(super) certificates: Vec<Certificate>,
}

// Unlike reqwest's client, `reqwest::Proxy` prints the password of the proxy.
impl fmt::Debug for ConnectionSettings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionSettings").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU16, NonZeroU64};

    use super::{super::Client, *};

    #[test]
    fn cargo_http_proxy_accepts_libcurl_formats() {
        for proxy in [
            "",
            "proxy.example",
            "user:pass@proxy.example:3128",
            "https://proxy.example",
            "socks5://proxy.example:1080",
        ] {
            ClientBuilder::from(reqwest::ClientBuilder::new())
                .cargo_http_proxy(proxy)
                .unwrap()
                .inner
                .build()
                .unwrap();
        }
    }

    #[test]
    fn debug_hides_the_proxy_credentials() {
        let builder = ClientBuilder::from(reqwest::ClientBuilder::new())
            .cargo_http_proxy("user:hunter2@proxy.example")
            .unwrap();
        assert!(!format!("{builder:?}").contains("hunter2"));

        let client = Client::from_builder(builder, NonZeroU16::MIN, NonZeroU64::MIN).unwrap();
        assert!(!format!("{client:?}").contains("hunter2"));
    }

    #[test]
    fn cargo_http_proxy_rejects_invalid_proxy() {
        assert!(
            ClientBuilder::from(reqwest::ClientBuilder::new())
                .cargo_http_proxy("http://[::1")
                .is_err()
        );
    }
}
