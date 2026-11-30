use super::{Error, Mirror, proxy};

/// A [`reqwest::ClientBuilder`], and what [`Client`](super::Client) adds to
/// it, see [`Client::default_builder`](super::Client::default_builder).
///
/// reqwest's own settings take the builder by value, so use
/// [`ClientBuilder::map`] for those.
#[derive(Debug)]
pub struct ClientBuilder {
    pub(super) inner: reqwest::ClientBuilder,
    pub(super) mirrors: Vec<Mirror>,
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
    pub fn cargo_http_proxy(mut self, proxy: &str) -> Result<Self, Error> {
        self.inner = proxy::cargo_http_proxy(self.inner, proxy)?;
        Ok(self)
    }

    /// Send the requests for urls under a [`Mirror`]'s prefix to the mirror
    /// instead, see [`Mirror`].
    ///
    /// When several mirrors match a url, the one with the longest prefix is
    /// used. Response urls under a mirror are mapped back, so callers see the
    /// urls they asked for.
    pub fn mirrors(mut self, mirrors: impl IntoIterator<Item = Mirror>) -> Self {
        self.mirrors.extend(mirrors);
        self
    }
}

impl From<reqwest::ClientBuilder> for ClientBuilder {
    fn from(inner: reqwest::ClientBuilder) -> Self {
        Self {
            inner,
            mirrors: Vec::new(),
        }
    }
}
