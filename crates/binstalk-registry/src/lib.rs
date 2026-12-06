#![cfg_attr(docsrs, feature(doc_cfg))]

use std::{fmt, io, str::FromStr, sync::Arc, time::Duration};

use base16::DecodeError as Base16DecodeError;
use binstalk_downloader::{
    download::DownloadError,
    remote::{Client, Error as RemoteError},
};
use binstalk_types::{
    cargo_toml_binstall::Meta,
    crate_info::{CrateSource, SourceType},
    maybe_owned::MaybeOwned,
    redact_url_userinfo,
};
use cargo_toml_workspace::cargo_toml::{Error as CargoTomlError, Manifest};
use compact_str::CompactString;
use leon::{ParseError, RenderError};
use miette::Diagnostic;
use semver::VersionReq;
use serde_json::Error as JsonError;
use thiserror::Error as ThisError;
use tokio::task;
use url::{ParseError as UrlParseError, Url};

mod auth;
pub use auth::{RegistryAuth, ResolvedRegistry};

#[cfg(feature = "git")]
pub use simple_git::{GitError, GitUrl, GitUrlParseError};

mod vfs;

mod visitor;

mod common;
pub use common::MatchedCrate;
use common::*;

mod publish_age;
pub use publish_age::{InvalidMinPublishAge, parse_min_publish_age};

#[cfg(feature = "git")]
mod git_registry;
#[cfg(feature = "git")]
pub use git_registry::GitRegistry;

#[cfg(any(feature = "crates_io_api", test))]
mod crates_io_registry;
#[cfg(any(feature = "crates_io_api", test))]
pub use crates_io_registry::fetch_crate_cratesio_api;

mod sparse_registry;
pub use sparse_registry::SparseRegistry;

#[derive(Debug, ThisError, Diagnostic)]
#[diagnostic(severity(error), code(binstall::cargo_registry))]
#[non_exhaustive]
pub enum RegistryError {
    #[error(transparent)]
    Remote(#[from] RemoteError),

    #[error("{0} is not found")]
    #[diagnostic(help(
        "Check that the crate name you provided is correct.\nYou can also search for a matching crate at: https://lib.rs/search?q={0}"
    ))]
    NotFound(CompactString),

    #[error(transparent)]
    Json(#[from] JsonError),

    #[error("Failed to parse dl config: {0}")]
    ParseDlConfig(#[from] ParseError),

    #[error("Failed to render dl config: {0}")]
    RenderDlConfig(#[from] RenderError),

    #[error("Failed to parse checksum encoded in hex: {0}")]
    InvalidHex(#[from] Base16DecodeError),

    #[error("Expected checksum `{expected}`, actual checksum `{actual}`")]
    UnmatchedChecksum {
        expected: Box<str>,
        actual: Box<str>,
    },

    #[error("no version matching requirement '{req}'")]
    VersionMismatch { req: semver::VersionReq },

    #[error(
        "every version matching requirement '{req}' is newer than min-publish-age, the latest one {version} was published at {pubtime}"
    )]
    #[diagnostic(help("Wait until the version is old enough, or lower the min-publish-age."))]
    TooNew {
        req: semver::VersionReq,
        version: CompactString,
        pubtime: CompactString,
    },

    #[error("Failed to parse cargo manifest: {0}")]
    #[diagnostic(help("If you used --manifest-path, check the Cargo.toml syntax."))]
    CargoManifest(#[from] Box<CargoTomlError>),

    #[error("Failed to parse url: {0}")]
    UrlParse(#[from] UrlParseError),

    #[error(transparent)]
    Download(#[from] DownloadError),

    #[error("I/O Error: {0}")]
    Io(#[from] io::Error),

    #[error(transparent)]
    TaskJoinError(#[from] task::JoinError),

    #[cfg(feature = "git")]
    #[error("Failed to shallow clone git repository: {0}")]
    GitError(#[from] GitError),

    #[error(
        "registry requires authentication: {}",
        redact_url_userinfo(.0.as_str())
    )]
    #[diagnostic(help(
        "Configure Cargo credentials for this registry, for example with `cargo login` or `CARGO_REGISTRIES_<NAME>_TOKEN` when `cargo:token` is active."
    ))]
    AuthenticationRequired(Box<Url>),
}

impl From<CargoTomlError> for RegistryError {
    fn from(e: CargoTomlError) -> Self {
        Self::from(Box::new(e))
    }
}

#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum Registry {
    Sparse(Arc<SparseRegistry>),

    #[cfg(feature = "git")]
    Git(GitRegistry),
}

impl Default for Registry {
    fn default() -> Self {
        Self::crates_io_sparse_registry()
    }
}

#[derive(Debug, ThisError)]
#[error("Invalid registry `{src}`, {inner}")]
pub struct InvalidRegistryError {
    src: CompactString,
    #[source]
    inner: InvalidRegistryErrorInner,
}

#[derive(Debug, ThisError)]
enum InvalidRegistryErrorInner {
    #[cfg(feature = "git")]
    #[error("failed to parse git url {0}")]
    GitUrlParseErr(#[from] Box<GitUrlParseError>),

    #[error("failed to parse sparse registry url: {0}")]
    UrlParseErr(#[from] UrlParseError),

    #[error("expected protocol http(s), actual url `{0}`")]
    InvalidScheme(Box<Url>),

    #[cfg(not(feature = "git"))]
    #[error("git registry not supported")]
    GitRegistryNotSupported,
}

impl Registry {
    /// Return a crates.io sparse registry
    pub fn crates_io_sparse_registry() -> Self {
        Self::Sparse(Arc::new(SparseRegistry::new(
            Url::parse("https://index.crates.io/").unwrap(),
        )))
    }

    /// Share cargo's clones of git indexes in `cargo_home` instead of
    /// cloning the index again on every run, see
    /// [`GitRegistry::with_cargo_home`].
    ///
    /// Does nothing for a sparse registry.
    #[cfg_attr(not(feature = "git"), allow(unused_variables))]
    pub fn with_cargo_home(self, cargo_home: impl Into<std::path::PathBuf>) -> Self {
        match self {
            #[cfg(feature = "git")]
            Self::Git(registry) => Self::Git(registry.with_cargo_home(cargo_home)),
            registry => registry,
        }
    }

    fn from_str_inner(s: &str) -> Result<Self, InvalidRegistryErrorInner> {
        if let Some(s) = s.strip_prefix("sparse+") {
            let url = Url::parse(s.trim_end_matches('/'))?;

            let scheme = url.scheme();
            if scheme != "http" && scheme != "https" {
                Err(InvalidRegistryErrorInner::InvalidScheme(Box::new(url)))
            } else {
                Ok(Self::Sparse(Arc::new(SparseRegistry::new(url))))
            }
        } else {
            #[cfg(not(feature = "git"))]
            {
                Err(InvalidRegistryErrorInner::GitRegistryNotSupported)
            }
            #[cfg(feature = "git")]
            {
                let url = GitUrl::from_str(s).map_err(Box::new)?;
                Ok(Self::Git(GitRegistry::from_index_str(url, s)))
            }
        }
    }

    /// Fetch the latest crate with `crate_name` and with version matching
    /// `version_req`.
    ///
    /// Returns the manifest along with the publish time (RFC 3339) of the
    /// matched version, if the registry index records it.
    pub async fn fetch_crate_matched(
        &self,
        client: Client,
        crate_name: &str,
        version_req: &VersionReq,
    ) -> Result<(Manifest<Meta>, Option<CompactString>), RegistryError> {
        self.fetch_crate_matched_with_auth(client, None, crate_name, version_req, None)
            .await
    }

    pub(crate) async fn fetch_crate_matched_with_auth(
        &self,
        client: Client,
        auth: Option<&RegistryAuth>,
        crate_name: &str,
        version_req: &VersionReq,
        min_publish_age: Option<Duration>,
    ) -> Result<(Manifest<Meta>, Option<CompactString>), RegistryError> {
        let matched = self
            .find_crate_matched_with_auth(client, auth, crate_name, version_req, min_publish_age)
            .await?;
        let pubtime = matched.pubtime().map(CompactString::from);

        Ok((matched.fetch_manifest().await?, pubtime))
    }

    /// Find the latest version of `crate_name` matching `version_req`,
    /// without downloading the crate.
    pub fn find_crate_matched(
        &self,
        client: Client,
        crate_name: &str,
        version_req: &VersionReq,
    ) -> impl Future<Output = Result<MatchedCrate, RegistryError>> {
        self.find_crate_matched_with_auth(client, None, crate_name, version_req, None)
    }

    pub(crate) async fn find_crate_matched_with_auth(
        &self,
        client: Client,
        auth: Option<&RegistryAuth>,
        crate_name: &str,
        version_req: &VersionReq,
        min_publish_age: Option<Duration>,
    ) -> Result<MatchedCrate, RegistryError> {
        match self {
            Self::Sparse(sparse_registry) => {
                sparse_registry
                    .find_crate_matched(client, auth, crate_name, version_req, min_publish_age)
                    .await
            }
            #[cfg(feature = "git")]
            Self::Git(git_registry) => {
                git_registry
                    .find_crate_matched(client, auth, crate_name, version_req, min_publish_age)
                    .await
            }
        }
    }

    /// Get url of the registry
    pub fn url(&self) -> Result<MaybeOwned<'_, Url>, UrlParseError> {
        match self {
            #[cfg(feature = "git")]
            Registry::Git(registry) => {
                Url::parse(&registry.url().unredacted().to_string()).map(MaybeOwned::Owned)
            }
            Registry::Sparse(registry) => Ok(MaybeOwned::Borrowed(registry.url())),
        }
    }

    /// Get crate source of this registry
    pub fn crate_source(&self) -> Result<CrateSource, UrlParseError> {
        let registry = self.url()?;
        let source_type = match self {
            #[cfg(feature = "git")]
            // A git index is a registry, recorded by cargo as `registry+<url>`.
            // `SourceType::Git` is for crates installed with `--git`.
            Registry::Git(_) => SourceType::Registry,
            Registry::Sparse(_) => SourceType::Sparse,
        };

        Ok(match (registry.as_str(), source_type) {
            ("https://index.crates.io/", SourceType::Sparse)
            | ("https://github.com/rust-lang/crates.io-index", SourceType::Registry) => {
                CrateSource::cratesio_registry()
            }
            _ => CrateSource::new(source_type, registry.into_owned()),
        })
    }

    pub fn cargo_install_index_arg(&self) -> String {
        match self {
            #[cfg(feature = "git")]
            Registry::Git(registry) => registry.url().unredacted().to_string(),
            Registry::Sparse(registry) => format!("sparse+{}", registry.url()),
        }
    }
}

impl fmt::Display for Registry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            #[cfg(feature = "git")]
            Registry::Git(registry) => fmt::Display::fmt(&registry.url(), f),
            Registry::Sparse(registry) => fmt::Display::fmt(&registry.url(), f),
        }
    }
}

impl FromStr for Registry {
    type Err = InvalidRegistryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_str_inner(s).map_err(|inner| InvalidRegistryError {
            src: s.into(),
            inner,
        })
    }
}

#[cfg(test)]
mod test {
    use std::num::NonZeroU16;

    use toml_edit::ser::to_string;

    use binstalk_types::SecretString;

    use super::*;

    /// The token must not show up in the `Debug` of the request, which is
    /// what logs print.
    #[test]
    fn apply_auth_hides_token() {
        let auth =
            RegistryAuth::new(None, SecretString::from_string("fake-secret".into())).unwrap();
        let request = apply_auth(
            create_client().get(Url::parse("https://example.com/").unwrap()),
            Some(&auth),
        );
        assert!(!format!("{request:?}").contains("fake-secret"));
    }

    #[test]
    fn registry_auth_needs_a_valid_header() {
        let auth = |token: &str| RegistryAuth::new(None, SecretString::from_string(token.into()));
        assert_eq!(auth("Bearer t").unwrap().header(), "Bearer t");
        assert!(auth("").is_none());
        assert!(auth("a\nb").is_none());
    }

    #[test]
    fn authentication_required_hides_credentials() {
        let url = Url::parse("https://user:fake-secret@example.com/index/config.json").unwrap();
        let err = RegistryError::AuthenticationRequired(Box::new(url));
        assert_eq!(
            err.to_string(),
            "registry requires authentication: https://<redacted>@example.com/index/config.json"
        );
    }

    fn create_client() -> Client {
        Client::new(
            concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            None,
            false,
            Default::default(),
            NonZeroU16::new(10).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_crates_io_sparse_registry() {
        let client = create_client();

        let crate_name = "cargo-binstall";
        let version_req = &VersionReq::parse("=1.0.0").unwrap();

        let serialized_manifest_from_sparse_task = tokio::spawn({
            let client = client.clone();
            let version_req = version_req.clone();

            async move {
                let sparse_registry: Registry = Registry::crates_io_sparse_registry();
                assert!(
                    matches!(sparse_registry, Registry::Sparse(_)),
                    "{:?}",
                    sparse_registry
                );

                let (manifest_from_sparse, pubtime) = sparse_registry
                    .fetch_crate_matched(client, crate_name, &version_req)
                    .await
                    .unwrap();
                assert_eq!(pubtime.as_deref(), Some("2023-06-27T04:27:43Z"));

                to_string(&manifest_from_sparse).unwrap()
            }
        });

        let (manifest_from_cratesio_api, pubtime) =
            fetch_crate_cratesio_api(client, crate_name, version_req, None)
                .await
                .unwrap();
        assert_eq!(pubtime.as_deref(), Some("2023-06-27T04:27:43Z"));

        let serialized_manifest_from_cratesio_api = to_string(&manifest_from_cratesio_api).unwrap();

        assert_eq!(
            serialized_manifest_from_sparse_task.await.unwrap(),
            serialized_manifest_from_cratesio_api
        );
    }

    /// Make a git index holding just the crates.io entry for
    /// cargo-binstall 1.0.0, with `dl` pointing to crates.io.
    ///
    /// Cloning the real github.com/rust-lang/crates.io-index took about 50s
    /// in CI, nearly all of the unit tests' time, and is a network flake
    /// risk; the git registry code path is the same for a local index.
    #[cfg(feature = "git")]
    fn create_local_git_index() -> tempfile::TempDir {
        use std::{fs, process::Command};

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path();

        fs::write(
            path.join("config.json"),
            r#"{"dl": "https://static.crates.io/crates"}"#,
        )
        .unwrap();
        fs::create_dir_all(path.join("ca/rg")).unwrap();
        fs::write(
            path.join("ca/rg/cargo-binstall"),
            include_str!("../tests/fixtures/cargo-binstall-1.0.0.json"),
        )
        .unwrap();

        let git = |args: &[&str]| {
            let status = Command::new("git")
                .args(args)
                .current_dir(path)
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed: {status}");
        };
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "-q",
            "-m",
            "Add index",
        ]);

        dir
    }

    #[cfg(feature = "git")]
    #[tokio::test]
    async fn test_git_registry() {
        let client = create_client();

        let crate_name = "cargo-binstall";
        let version_req = &VersionReq::parse("=1.0.0").unwrap();

        let index = create_local_git_index();
        let index_url = Url::from_directory_path(index.path()).unwrap();

        let serialized_manifest_from_git_task = tokio::spawn({
            let version_req = version_req.clone();
            let client = client.clone();

            async move {
                let git_registry: Registry = index_url.as_str().parse().unwrap();
                assert!(
                    matches!(git_registry, Registry::Git(_)),
                    "{:?}",
                    git_registry
                );

                let (manifest_from_git, pubtime) = git_registry
                    .fetch_crate_matched(client, crate_name, &version_req)
                    .await
                    .unwrap();
                assert_eq!(pubtime.as_deref(), Some("2023-06-27T04:27:43Z"));
                to_string(&manifest_from_git).unwrap()
            }
        });

        let (manifest_from_cratesio_api, _) = Registry::default()
            .fetch_crate_matched(client, crate_name, version_req)
            .await
            .unwrap();

        let serialized_manifest_from_cratesio_api = to_string(&manifest_from_cratesio_api).unwrap();

        assert_eq!(
            serialized_manifest_from_git_task.await.unwrap(),
            serialized_manifest_from_cratesio_api
        );
    }

    #[cfg(feature = "git")]
    #[test]
    fn test_git_registry_cargo_install_index_arg_keeps_password() {
        for index in [
            "https://user:secret@example.com/index.git",
            "https://token@example.com/index.git",
            "https://github.com/rust-lang/crates.io-index",
        ] {
            let registry: Registry = index.parse().unwrap();
            assert_eq!(registry.cargo_install_index_arg(), index);
        }
    }

    #[cfg(feature = "git")]
    #[test]
    fn test_git_registry_crate_source() {
        let registry: Registry = "file:///tmp/index".parse().unwrap();
        let source = registry.crate_source().unwrap();
        assert!(
            matches!(source.source_type, SourceType::Registry),
            "{source:?}"
        );
        assert_eq!(source.url.as_str(), "file:///tmp/index");

        let registry: Registry = "https://github.com/rust-lang/crates.io-index"
            .parse()
            .unwrap();
        let source = registry.crate_source().unwrap();
        assert!(
            matches!(source.source_type, SourceType::Registry),
            "{source:?}"
        );
        assert_eq!(
            source.url.as_str(),
            CrateSource::cratesio_registry().url.as_str()
        );

        let registry: Registry = "https://ghp_token:secret@example.com/index.git"
            .parse()
            .unwrap();
        let source = registry.crate_source().unwrap();
        assert_eq!(source.url.as_str(), "https://example.com/index.git");
    }

    #[test]
    fn test_sparse_registry_crate_source_has_no_credentials() {
        let registry: Registry = "sparse+https://user:secret@example.com/index/"
            .parse()
            .unwrap();
        let source = registry.crate_source().unwrap();
        assert!(
            matches!(source.source_type, SourceType::Sparse),
            "{source:?}"
        );
        assert_eq!(source.url.as_str(), "https://example.com/index");
    }
}
