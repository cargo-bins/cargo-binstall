use std::{error::Error as StdError, fmt, sync::Arc, time::Duration};

use binstalk_downloader::remote::{header::HeaderValue, sensitive_header_value};
use binstalk_types::{
    SecretString,
    errors::{Result, ResultExt, bail},
};
use compact_str::CompactString;
use tokio::{sync::OnceCell, task::spawn_blocking};
use tracing::warn;
use url::Url;

use crate::{Registry, auth_required};

/// Error returned by a [`CredentialProvider`].
pub type CredentialProviderError = Box<dyn StdError + Send + Sync + 'static>;

/// Gets a token for a registry the first time the registry asks for one.
///
/// It runs on a blocking thread, so it may spawn processes or prompt the
/// user.
pub trait CredentialProvider: Send + Sync + 'static {
    /// * `headers` - headers of the `401 Unauthorized` response that made the
    ///   registry ask for a token, formatted as `name: value`. It is empty if
    ///   the registry asked for a token through `auth-required` in its
    ///   `config.json`.
    ///
    /// Return `Ok(None)` if no token is found for this registry.
    fn get_token(
        &self,
        headers: &[String],
    ) -> Result<Option<SecretString>, CredentialProviderError>;
}

/// What the provider gave, kept for the rest of the session.
enum Token {
    /// The token as the `Authorization` header, built once: each request
    /// shares it rather than copying the token.
    Found(HeaderValue),
    NotFound,
    Failed(Arc<dyn StdError + Send + Sync + 'static>),
}

/// A provider's error, shared by every request that needs the token.
#[derive(Debug)]
struct ProviderFailed(Arc<dyn StdError + Send + Sync + 'static>);

impl fmt::Display for ProviderFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl StdError for ProviderFailed {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        self.0.source()
    }
}

/// `None` if `token` is empty, or can't be sent as a header.
fn header_value(registry_name: Option<&str>, token: SecretString) -> Option<HeaderValue> {
    if token.is_empty() {
        return None;
    }
    sensitive_header_value(token)
        .inspect_err(|_| {
            // Without the token, which is a secret.
            warn!(
                registry = registry_name,
                "Not using the token of the registry: it isn't a valid header value"
            )
        })
        .ok()
}

#[derive(Clone)]
pub struct RegistryAuth {
    registry_name: Option<CompactString>,
    token: Arc<OnceCell<Token>>,
    provider: Option<Arc<dyn CredentialProvider>>,
}

impl RegistryAuth {
    /// `None` if `token` is empty, or can't be sent as a header.
    pub fn new(registry_name: Option<CompactString>, token: SecretString) -> Option<Self> {
        let header = header_value(registry_name.as_deref(), token)?;
        Some(Self {
            registry_name,
            token: Arc::new(OnceCell::new_with(Some(Token::Found(header)))),
            provider: None,
        })
    }

    /// Get the token from `provider` once the registry asks for it.
    ///
    /// The provider runs at most once, and what it gives (a token, none or
    /// an error) is kept for the rest of the session.
    pub fn with_provider(
        registry_name: Option<CompactString>,
        provider: Arc<dyn CredentialProvider>,
    ) -> Self {
        Self {
            registry_name,
            token: Arc::new(OnceCell::new()),
            provider: Some(provider),
        }
    }

    /// The token as the `Authorization` header, which is
    /// [sensitive](HeaderValue::is_sensitive), getting it from the provider
    /// on first use.
    ///
    /// * `url` - the url that needs the token, for errors.
    /// * `headers` - see [`CredentialProvider::get_token`].
    pub(crate) async fn header(&self, url: &Url, headers: Vec<String>) -> Result<&HeaderValue> {
        let token = self
            .token
            .get_or_init(|| async {
                let Some(provider) = self.provider.clone() else {
                    return Token::NotFound;
                };
                let registry_name = self.registry_name.clone();

                spawn_blocking(move || match provider.get_token(&headers) {
                    Ok(Some(token)) => header_value(registry_name.as_deref(), token)
                        .map_or(Token::NotFound, Token::Found),
                    Ok(None) => Token::NotFound,
                    Err(err) => Token::Failed(err.into()),
                })
                .await
                .unwrap_or_else(|err| Token::Failed(Arc::new(err)))
            })
            .await;

        match token {
            Token::Found(header) => Ok(header),
            Token::NotFound => bail!(auth_required(url)),
            Token::Failed(err) => Err(ProviderFailed(err.clone())).or_raise_msg(format_args!(
                "Failed to get a token for registry {}",
                self.registry_name.as_deref().map_or_else(
                    || binstalk_types::redact_url(url.as_str()).to_string(),
                    Into::into
                )
            )),
        }
    }

    pub fn registry_name(&self) -> Option<&str> {
        self.registry_name.as_deref()
    }
}

impl fmt::Debug for RegistryAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistryAuth")
            .field("registry_name", &self.registry_name)
            .field("token_resolved", &self.token.initialized())
            .field("has_provider", &self.provider.is_some())
            .finish()
    }
}

#[derive(Clone)]
pub struct ResolvedRegistry {
    registry: Registry,
    auth: Option<RegistryAuth>,
    min_publish_age: Option<Duration>,
}

impl ResolvedRegistry {
    pub fn new(registry: Registry, auth: Option<RegistryAuth>) -> Self {
        Self {
            registry,
            auth,
            min_publish_age: None,
        }
    }

    /// Skip versions published less than `min_publish_age` ago, like Cargo's
    /// `min-publish-age`. [`Duration::ZERO`] disables it.
    ///
    /// Versions without a publish time in the registry index are not affected.
    pub fn with_min_publish_age(self, min_publish_age: Duration) -> Self {
        Self {
            min_publish_age: Some(min_publish_age),
            ..self
        }
    }

    pub fn fetch_crate_matched(
        &self,
        client: binstalk_downloader::remote::Client,
        crate_name: &str,
        version_req: &semver::VersionReq,
    ) -> impl Future<
        Output = binstalk_types::errors::Result<(
            cargo_toml_workspace::cargo_toml::Manifest<binstalk_types::cargo_toml_binstall::Meta>,
            Option<CompactString>,
        )>,
    > {
        self.registry.fetch_crate_matched_with_auth(
            client,
            self.auth.as_ref(),
            crate_name,
            version_req,
            self.min_publish_age,
        )
    }

    /// Find the latest version of `crate_name` matching `version_req`,
    /// without downloading the crate.
    pub fn find_crate_matched(
        &self,
        client: binstalk_downloader::remote::Client,
        crate_name: &str,
        version_req: &semver::VersionReq,
    ) -> impl Future<Output = binstalk_types::errors::Result<crate::MatchedCrate>> {
        self.registry.find_crate_matched_with_auth(
            client,
            self.auth.as_ref(),
            crate_name,
            version_req,
            self.min_publish_age,
        )
    }

    /// Return the min-publish-age set by [`ResolvedRegistry::with_min_publish_age`].
    pub fn min_publish_age(&self) -> Option<Duration> {
        self.min_publish_age
    }

    pub fn crate_source(&self) -> Result<binstalk_types::crate_info::CrateSource, url::ParseError> {
        self.registry.crate_source()
    }

    pub fn cargo_install_index_arg(&self) -> String {
        self.registry.cargo_install_index_arg()
    }
}

impl fmt::Debug for ResolvedRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedRegistry")
            .field("registry", &self.registry)
            .field("auth", &self.auth)
            .field("min_publish_age", &self.min_publish_age)
            .finish()
    }
}

impl Default for ResolvedRegistry {
    fn default() -> Self {
        Self::new(Registry::default(), None)
    }
}

impl fmt::Display for ResolvedRegistry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.registry, f)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use binstalk_types::errors::FrameExt;

    use super::*;

    type GetToken = fn() -> Result<Option<SecretString>, CredentialProviderError>;

    struct CountingProvider {
        calls: AtomicUsize,
        result: GetToken,
    }

    impl CredentialProvider for CountingProvider {
        fn get_token(
            &self,
            headers: &[String],
        ) -> Result<Option<SecretString>, CredentialProviderError> {
            assert_eq!(headers, ["www-authenticate: Cargo"]);
            self.calls.fetch_add(1, Ordering::Relaxed);
            (self.result)()
        }
    }

    fn auth(result: GetToken) -> (RegistryAuth, Arc<CountingProvider>) {
        let provider = Arc::new(CountingProvider {
            calls: AtomicUsize::new(0),
            result,
        });
        let auth = RegistryAuth::with_provider(Some("private".into()), provider.clone());
        (auth, provider)
    }

    fn url() -> Url {
        Url::parse("https://registry.example.com/index/config.json").unwrap()
    }

    fn headers() -> Vec<String> {
        vec!["www-authenticate: Cargo".into()]
    }

    #[tokio::test]
    async fn provider_runs_once_on_first_use() {
        let (auth, provider) = auth(|| Ok(Some(SecretString::from_string("token".into()))));
        assert_eq!(provider.calls.load(Ordering::Relaxed), 0);

        assert_eq!(auth.header(&url(), headers()).await.unwrap(), "token");
        assert_eq!(
            auth.clone().header(&url(), headers()).await.unwrap(),
            "token"
        );
        assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn provider_without_token_is_authentication_required() {
        for result in [
            (|| Ok(None)) as GetToken,
            || Ok(Some(SecretString::default())),
            || Ok(Some(SecretString::from_string("a\nb".into()))),
        ] {
            let (auth, provider) = auth(result);
            for _ in 0..2 {
                let err = auth.header(&url(), headers()).await.unwrap_err();
                assert!(
                    err.to_string()
                        .starts_with("registry requires authentication"),
                    "{err}"
                );
            }
            assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
        }
    }

    #[tokio::test]
    async fn provider_error_is_kept() {
        let (auth, provider) = auth(|| Err("vault is locked".into()));

        for _ in 0..2 {
            let err = auth.header(&url(), headers()).await.unwrap_err();
            let chain = err.display_chain().to_string();
            assert!(
                chain.contains("Failed to get a token for registry private"),
                "{chain}"
            );
            assert!(chain.contains("vault is locked"), "{chain}");
        }
        assert_eq!(provider.calls.load(Ordering::Relaxed), 1);
    }
}
