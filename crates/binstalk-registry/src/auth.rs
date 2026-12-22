use std::{fmt, time::Duration};

use binstalk_downloader::remote::{header::HeaderValue, sensitive_header_value};
use binstalk_types::{SecretString, crate_info::CrateSource};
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
    crate_source_override: Option<CrateSource>,
}

impl ResolvedRegistry {
    pub fn new(registry: Registry, auth: Option<RegistryAuth>) -> Self {
        Self {
            registry,
            auth,
            min_publish_age: None,
            crate_source_override: None,
        }
    }

    /// Override the [`CrateSource`] recorded for crates installed from this
    /// registry.
    ///
    /// Used for Cargo `[source]` replacement so manifests record the logical
    /// (replaced) source rather than the replacement mirror.
    #[inline]
    pub fn with_crate_source(self, crate_source: CrateSource) -> Self {
        Self {
            crate_source_override: Some(crate_source),
            ..self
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

    pub fn crate_source(&self) -> Result<CrateSource, url::ParseError> {
        match &self.crate_source_override {
            Some(source) => Ok(source.clone()),
            None => self.registry.crate_source(),
        }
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
            .field("crate_source_override", &self.crate_source_override)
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
    use binstalk_types::crate_info::SourceType;

    use super::*;

    #[test]
    fn crate_source_delegates_to_registry_without_override() {
        let registry: Registry = "sparse+https://registry.example.com/index/"
            .parse()
            .unwrap();
        let expected = registry.crate_source().unwrap();
        let resolved = ResolvedRegistry::new(registry, None);

        let actual = resolved.crate_source().unwrap();

        assert!(
            matches!(actual.source_type, SourceType::Sparse),
            "{actual:?}"
        );
        assert_eq!(actual.url, expected.url);
    }

    #[test]
    fn crate_source_override_preserves_custom_install_index() {
        let index_url = "https://registry.example.com/index";
        let registry: Registry = format!("sparse+{index_url}").parse().unwrap();
        let resolved = ResolvedRegistry::new(registry, None)
            .with_crate_source(CrateSource::cratesio_registry());

        let source = resolved.crate_source().unwrap();

        assert!(
            matches!(source.source_type, SourceType::Registry),
            "{source:?}"
        );
        assert_eq!(
            source.url.as_str(),
            CrateSource::cratesio_registry().url.as_str()
        );
        assert_eq!(
            resolved.cargo_install_index_arg(),
            format!("sparse+{index_url}")
        );
    }
}
