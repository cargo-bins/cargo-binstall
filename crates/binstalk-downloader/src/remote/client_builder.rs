use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    sync::Arc,
    time::Duration,
};

use binstalk_types::errors::{Result, ResultExt};
use hyper_util::client::proxy::matcher::Matcher;

use super::{
    Certificate, Client, DEFAULT_MIN_TLS, DelayRequest, DnsResolver, Inner, Mirror, TLSVersion,
    UnpackLimit, dns_resolver, proxy::libcurl_proxy_url,
};

/// Makes a [`Client`].
///
/// It has secure defaults: only TLS v1.2 and above, and no plaintext HTTP.
///
/// reqwest's own settings take the builder by value, so use
/// [`ClientBuilder::map`] for those.
#[derive(Debug)]
pub struct ClientBuilder {
    inner: reqwest::ClientBuilder,
    min_tls: TLSVersion,
    dns: DnsResolver,
    certificates: Vec<Certificate>,
    per_millis: NonZeroU16,
    num_request: NonZeroU64,
    mirrors: Vec<Mirror>,
    unpack_limit: UnpackLimit,
    /// Including the first one, which is not a retry.
    max_attempts: NonZeroU32,
}

impl ClientBuilder {
    pub fn new(user_agent: &str) -> Self {
        let inner = reqwest::ClientBuilder::new()
            .user_agent(user_agent)
            .https_only(true)
            .tcp_nodelay(false);

        #[cfg(all(reqwest_unstable, feature = "http3"))]
        let inner = inner.http3_congestion_bbr().tls_early_data(true);

        Self {
            inner,
            min_tls: DEFAULT_MIN_TLS,
            dns: DnsResolver::default(),
            certificates: Vec::new(),
            per_millis: NonZeroU16::new(10).unwrap(),
            num_request: NonZeroU64::MIN,
            mirrors: Vec::new(),
            unpack_limit: UnpackLimit::DEFAULT,
            max_attempts: NonZeroU32::new(3).unwrap(),
        }
    }

    /// Permit plaintext HTTP requests, which is useful for talking to a registry
    /// served over HTTP (e.g. in tests).
    pub fn allow_insecure_http(self, allow: bool) -> Self {
        self.map(|builder| builder.https_only(!allow))
    }

    /// The minimum TLS version, [`TLSVersion::TLS_1_2`] unless set.
    pub fn min_tls_version(mut self, min_tls: TLSVersion) -> Self {
        self.min_tls = min_tls;
        self
    }

    /// The resolver used to look up hostnames, see [`DnsResolver`].
    pub fn dns(mut self, dns: DnsResolver) -> Self {
        self.dns = dns;
        self
    }

    /// Trust `certificates` in addition to the default ones.
    pub fn root_certificates(
        mut self,
        certificates: impl IntoIterator<Item = Certificate>,
    ) -> Self {
        self.certificates.extend(certificates);
        self
    }

    /// Send at most `num_request` requests to each host per `per_millis`
    /// milliseconds, one per 10 ms unless set. Lower it if rate-limit errors
    /// happen.
    ///
    /// The rate limit is kept per host, so a host that rate-limits us only
    /// slows down requests to itself.
    pub fn rate_limit(mut self, per_millis: NonZeroU16, num_request: NonZeroU64) -> Self {
        self.per_millis = per_millis;
        self.num_request = num_request;
        self
    }

    /// Apply `f` to the [`reqwest::ClientBuilder`], which is from the crate
    /// `gix-reqwest`.
    ///
    /// [`ClientBuilder::build`] sets the minimum TLS version and the DNS resolver
    /// afterwards, so set those with [`ClientBuilder::min_tls_version`] and
    /// [`ClientBuilder::dns`] instead.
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
    pub fn cargo_http_proxy(self, proxy: &str) -> Result<Self> {
        if proxy.is_empty() {
            return Ok(self);
        }

        // Not in the message: the proxy may have a password in it.
        let proxy = libcurl_proxy_url(proxy).or_raise_simple_msg("invalid proxy URL")?;
        // gix-reqwest 0.1.0 ignores a proxy it doesn't support, and connects
        // directly, where reqwest 0.13.6 fails. Drop this and `hyper-util` once
        // the fork has seanmonstar/reqwest#3173.
        Matcher::builder()
            .all(proxy.as_str())
            .build_strict()
            .or_raise_simple_msg("invalid proxy URL")?;
        let proxy = reqwest::Proxy::all(proxy)?.no_proxy(reqwest::NoProxy::from_env());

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
    /// used. The url asked for stays the url of the response.
    pub fn mirrors(mut self, mirrors: impl IntoIterator<Item = Mirror>) -> Self {
        self.mirrors.extend(mirrors);
        self
    }

    /// Cap how much extracting what the client downloads may write to disk,
    /// [`UnpackLimit::DEFAULT`] unless set, for the
    /// [`ExtractDir`](crate::download::ExtractDir)s made with
    /// [`Client::unpack_limit`].
    ///
    /// Extraction fails with
    /// [`UnpackLimitExceeded`](crate::download::UnpackLimitExceeded)
    /// once a download goes over it.
    pub fn unpack_limit(mut self, unpack_limit: UnpackLimit) -> Self {
        self.unpack_limit = unpack_limit;
        self
    }

    /// How often a request is sent again after a timeout, a failure to connect
    /// or a transient error status, 2 times unless set.
    ///
    /// Continuing a download that broke partway is not counted.
    pub fn max_retries(mut self, max_retries: u32) -> Self {
        self.max_attempts = NonZeroU32::MIN.saturating_add(max_retries);
        self
    }

    pub fn build(self) -> Result<Client> {
        let mut builder = self.inner;

        if let Some(resolver) = dns_resolver(self.dns, self.min_tls, &self.certificates) {
            builder = builder.dns_resolver(resolver);
        }

        #[cfg(feature = "__tls")]
        {
            builder = builder
                .min_tls_version(self.min_tls.into())
                .tls_certs_merge(self.certificates.into_iter().map(|cert| cert.reqwest));
        }

        let client = builder.build()?;

        Ok(Client(Arc::new(Inner {
            client: client.clone(),
            service: DelayRequest::new(
                self.num_request,
                Duration::from_millis(self.per_millis.get().into()),
                client,
            ),
            mirrors: self.mirrors.into(),
            unpack_limit: self.unpack_limit,
            max_attempts: self.max_attempts,
        })))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cargo_http_proxy_accepts_libcurl_formats() {
        for proxy in [
            "",
            "proxy.example",
            "user:pass@proxy.example:3128",
            "https://proxy.example",
            "socks5://proxy.example:1080",
        ] {
            ClientBuilder::new("binstall-test")
                .cargo_http_proxy(proxy)
                .unwrap()
                .build()
                .unwrap();
        }
    }

    #[test]
    fn cargo_http_proxy_rejects_invalid_proxy() {
        for proxy in [
            "http://[::1",
            // libcurl's other name of `socks4://`.
            "socks://proxy.example:1080",
            "htp://proxy.example",
        ] {
            assert!(
                ClientBuilder::new("binstall-test")
                    .cargo_http_proxy(proxy)
                    .and_then(ClientBuilder::build)
                    .is_err(),
                "{proxy}"
            );
        }
    }
}
