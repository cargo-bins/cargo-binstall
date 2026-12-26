use std::{fmt, sync::Arc, time::Duration};

use binstalk_downloader::remote::{header::HeaderValue, sensitive_header_value};
use binstalk_types::{SecretString, fs::Fs};
use compact_str::CompactString;
use tracing::warn;

use crate::Registry;

#[derive(Clone, Debug)]
pub struct RegistryAuth {
    registry_name: Option<CompactString>,
    /// The token as the `Authorization` header, built once: each request
    /// shares it rather than copying the token.
    header: HeaderValue,
}

impl RegistryAuth {
    /// `None` if `token` is empty, or can't be sent as a header.
    pub fn new(registry_name: Option<CompactString>, token: SecretString) -> Option<Self> {
        if token.is_empty() {
            return None;
        }
        match sensitive_header_value(token) {
            Ok(header) => Some(Self {
                registry_name,
                header,
            }),
            Err(_) => {
                // Without the token, which is a secret.
                warn!(
                    registry = registry_name.as_deref(),
                    "Not using the token of the registry: it isn't a valid header value"
                );
                None
            }
        }
    }

    /// The token as the `Authorization` header, which is
    /// [sensitive](HeaderValue::is_sensitive).
    pub fn header(&self) -> &HeaderValue {
        &self.header
    }

    /// [`RegistryAuth::header`], without cloning it.
    pub fn into_header(self) -> HeaderValue {
        self.header
    }

    pub fn registry_name(&self) -> Option<&str> {
        self.registry_name.as_deref()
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
        fs: Arc<dyn Fs>,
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
            fs,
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
        fs: Arc<dyn Fs>,
        client: binstalk_downloader::remote::Client,
        crate_name: &str,
        version_req: &semver::VersionReq,
    ) -> impl Future<Output = binstalk_types::errors::Result<crate::MatchedCrate>> {
        self.registry.find_crate_matched_with_auth(
            fs,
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

    pub fn crate_source(&self) -> binstalk_types::crate_info::CrateSource {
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
