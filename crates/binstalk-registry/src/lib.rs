#![cfg_attr(test, allow(clippy::disallowed_methods))]
#![cfg_attr(docsrs, feature(doc_cfg))]

use std::{fmt, str::FromStr, sync::Arc, time::Duration};

use binstalk_types::{
    crate_info::{CrateSource, SourceType},
    downloader::Remote,
    errors::{Message, Result},
    fs::{Fs, WriteDir},
    message, redact_url,
    registry::{CredentialProvider, Registry},
};
use compact_str::CompactString;
use thiserror::Error as ThisError;
use url::{ParseError as UrlParseError, Url};

mod vfs;

mod visitor;

mod common;
use common::*;

mod publish_age;
pub use publish_age::{InvalidMinPublishAge, parse_min_publish_age};

#[cfg(feature = "git")]
mod git_registry;
#[cfg(feature = "git")]
use git_registry::GitRegistry;

mod workspace;
pub use workspace::{GitWorkspaceRegistry, WorkspaceRegistry};

mod sparse_registry;
use sparse_registry::SparseRegistry;

fn not_found(crate_name: &str) -> Message {
    // The url has its own line, or miette would wrap the line inside the url.
    message!("{crate_name} is not found").with_help(format!(
        "Check that the crate name you provided is correct.
You can also search for a matching crate at:
https://lib.rs/search?q={crate_name}"
    ))
}

/// Without the credentials `url` may have.
fn auth_required(url: &Url) -> Message {
    message!(
        "registry requires authentication: {}",
        redact_url(url.as_str())
    )
    .with_help(
        "Configure Cargo credentials for this registry, for example with `cargo login` or `CARGO_REGISTRIES_<NAME>_TOKEN` when `cargo:token` is active.",
    )
}

fn cargo_manifest_error() -> Message {
    message!("Failed to parse cargo manifest")
        .with_help("If you used --manifest-path, check the Cargo.toml syntax.")
}

/// Makes a [`Registry`], parsed from the url of its index: a sparse one if it
/// starts with `sparse+`, otherwise a git one.
#[derive(Clone, Debug)]
pub struct RegistryBuilder {
    /// Of http(s) if it is `sparse`.
    url: Url,
    sparse: bool,
    #[cfg_attr(not(feature = "git"), expect(dead_code))]
    cargo_home: Option<Arc<dyn WriteDir>>,
    credential_provider: Option<Arc<dyn CredentialProvider>>,
    min_publish_age: Option<Duration>,
}

/// The sparse registry of crates.io.
impl Default for RegistryBuilder {
    fn default() -> Self {
        Self::new(Url::parse("https://index.crates.io/").unwrap(), true)
    }
}

#[derive(Debug, ThisError)]
#[error("Invalid registry `{}`, {inner}", redact_url(src))]
pub struct InvalidRegistryError {
    src: CompactString,
    #[source]
    inner: InvalidRegistryErrorInner,
}

#[derive(Debug, ThisError)]
enum InvalidRegistryErrorInner {
    #[error("failed to parse registry url: {0}")]
    UrlParseErr(#[from] UrlParseError),

    #[error("expected protocol http(s), actual url `{}`", redact_url(.0.as_str()))]
    InvalidScheme(Box<Url>),

    #[cfg(not(feature = "git"))]
    #[error("git registry not supported")]
    GitRegistryNotSupported,
}

impl RegistryBuilder {
    fn new(url: Url, sparse: bool) -> Self {
        Self {
            url,
            sparse,
            cargo_home: None,
            credential_provider: None,
            min_publish_age: None,
        }
    }

    /// Share cargo's clone of a git index in `cargo_home`
    /// (`$CARGO_HOME/registry/index/`), only fetching what changed upstream,
    /// and leave a shallow clone there for later runs if cargo has none.
    /// Without it, the index is cloned to a temporary directory on first use.
    ///
    /// Takes cargo's package cache lock while updating or reading the clone,
    /// so it waits for, and blocks, cargo resolving or downloading meanwhile.
    /// It stops waiting once `cargo_home` is cancelled.
    ///
    /// Does nothing for a sparse registry, or a `file://` index that can be read
    /// in place.
    pub fn with_cargo_home(self, cargo_home: Arc<dyn WriteDir>) -> Self {
        Self {
            cargo_home: Some(cargo_home),
            ..self
        }
    }

    /// Only asked for a token if the registry needs one.
    pub fn with_credential_provider(self, provider: Arc<dyn CredentialProvider>) -> Self {
        Self {
            credential_provider: Some(provider),
            ..self
        }
    }

    /// Skip versions published less than `min_publish_age` ago, like Cargo's
    /// `min-publish-age`. `None` or [`Duration::ZERO`] disables it.
    ///
    /// Versions without a publish time in the registry index are not affected.
    pub fn with_min_publish_age(self, min_publish_age: Option<Duration>) -> Self {
        Self {
            min_publish_age,
            ..self
        }
    }

    fn parse(s: &str) -> Result<Self, InvalidRegistryErrorInner> {
        if let Some(s) = s.strip_prefix("sparse+") {
            let url = Url::parse(s.trim_end_matches('/'))?;

            let scheme = url.scheme();
            if scheme != "http" && scheme != "https" {
                Err(InvalidRegistryErrorInner::InvalidScheme(Box::new(url)))
            } else {
                Ok(Self::new(url, true))
            }
        } else {
            #[cfg(not(feature = "git"))]
            {
                Err(InvalidRegistryErrorInner::GitRegistryNotSupported)
            }
            #[cfg(feature = "git")]
            {
                Ok(Self::new(Url::parse(s)?, false))
            }
        }
    }

    fn source_type(&self) -> SourceType {
        if self.sparse {
            SourceType::Sparse
        } else {
            // A git index is a registry, recorded by cargo as `registry+<url>`.
            // `SourceType::Git` is for crates installed with `--git`.
            SourceType::Registry
        }
    }

    /// The source to record for crates from it.
    fn crate_source(&self) -> CrateSource {
        let source_type = self.source_type();

        match (self.url.as_str(), source_type) {
            ("https://index.crates.io/", SourceType::Sparse)
            | ("https://github.com/rust-lang/crates.io-index", SourceType::Registry) => {
                CrateSource::cratesio_registry()
            }
            _ => CrateSource::new(source_type, self.url.clone()),
        }
    }

    pub fn cargo_install_index_arg(&self) -> String {
        if self.sparse {
            // Cargo requires that it ends with `/`, and passes it so to
            // credential providers.
            let url = self.url.as_str();
            let slash = if url.ends_with('/') { "" } else { "/" };
            format!("sparse+{url}{slash}")
        } else {
            self.url.to_string()
        }
    }

    /// Make the registry. `fs` is only used for a git index.
    #[cfg_attr(not(feature = "git"), expect(unused_variables))]
    pub fn build(self, fs: Arc<dyn Fs>, client: Arc<dyn Remote>) -> Arc<dyn Registry> {
        #[cfg(feature = "git")]
        if !self.sparse {
            return Arc::new(GitRegistry::new(self, fs, client));
        }
        Arc::new(SparseRegistry::new(self, client))
    }
}

impl fmt::Display for RegistryBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&redact_url(&self.url), f)
    }
}

impl FromStr for RegistryBuilder {
    type Err = InvalidRegistryError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s).map_err(|inner| InvalidRegistryError {
            src: s.into(),
            inner,
        })
    }
}

#[cfg(test)]
mod test {
    use binstalk::fs::NativeFs;
    use binstalk_downloader::remote::ClientBuilder;
    use semver::VersionReq;

    use super::*;

    #[test]
    fn authentication_required_hides_credentials() {
        let url = Url::parse("https://user:fake-secret@example.com/index/config.json").unwrap();
        let err = auth_required(&url);
        assert_eq!(
            err.to_string(),
            "registry requires authentication: https://<redacted>@example.com/index/config.json"
        );
    }

    #[test]
    fn registry_and_its_error_hide_credentials() {
        let url = "sparse+https://user:fake-secret@example.com/index/";
        let registry: RegistryBuilder = url.parse().unwrap();
        assert_eq!(registry.to_string(), "https://<redacted>@example.com/index");

        let err = "sparse+ftp://user:fake-secret@example.com/"
            .parse::<RegistryBuilder>()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("sparse+ftp://<redacted>@example.com/"),
            "{err}"
        );
        assert!(!err.contains("fake-secret"), "{err}");
    }

    fn create_client() -> Arc<dyn Remote> {
        let client = ClientBuilder::new(concat!(
            env!("CARGO_PKG_NAME"),
            "/",
            env!("CARGO_PKG_VERSION")
        ))
        .build();
        Arc::new(client.unwrap())
    }

    #[tokio::test]
    async fn test_crates_io_sparse_registry() {
        let builder = RegistryBuilder::default();
        assert!(builder.sparse, "{builder:?}");

        let registry = builder.build(Arc::new(NativeFs::default()), create_client());
        let matched = registry
            .find_crate(
                "cargo-binstall",
                &VersionReq::parse("=1.0.0").unwrap(),
                None,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.pubtime.as_deref(), Some("2023-06-27T04:27:43Z"));
        let manifest = matched.manifest;

        assert_eq!(manifest.version.to_string(), "1.0.0");
        assert_eq!(manifest.bins[0].name, "cargo-binstall");
    }

    /// Make a git index of the crate `demo` 1.2.3, downloaded from `dl`, with
    /// the checksum of `krate`.
    #[cfg(feature = "git")]
    fn create_local_git_index(dl: &Url, krate: &[u8]) -> tempfile::TempDir {
        use std::{fs, process::Command};

        use sha2::{Digest, Sha256};

        let dir = tempfile::TempDir::new().unwrap();
        let path = dir.path();

        fs::write(path.join("config.json"), format!(r#"{{"dl":"{dl}"}}"#)).unwrap();
        fs::create_dir_all(path.join("de/mo")).unwrap();
        let checksum = base16::encode_lower(&Sha256::digest(krate));
        fs::write(
            path.join("de/mo/demo"),
            format!(
                r#"{{"name":"demo","vers":"1.2.3","cksum":"{checksum}","yanked":false,"pubtime":"2023-06-27T04:27:43Z"}}"#
            ),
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
        use binstalk_downloader::test_server::{TestServer, client_with_mirror};
        use flate2::{Compression, write::GzEncoder};

        let mut krate = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
        for (path, content) in [
            (
                "demo-1.2.3/Cargo.toml",
                r#"
                [package]
                name = "demo"
                version = "1.2.3"
                repository = "https://example.com/demo"
                [package.metadata.binstall]
                pkg-url = "https://example.com/demo.tgz"
                [features]
                extra = []
                [[bin]]
                name = "extra"
                path = "src/extra.rs"
                required-features = ["extra"]
                "#,
            ),
            ("demo-1.2.3/src/main.rs", "fn main() {}\n"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(content.len() as u64);
            krate
                .append_data(&mut header, path, content.as_bytes())
                .unwrap();
        }
        let krate = krate.into_inner().unwrap().finish().unwrap();

        let server = TestServer::bind().await;
        let client = client_with_mirror(server.addr(), &[]);
        let index = create_local_git_index(&server.url("/crates"), &krate);
        let mut response = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            krate.len()
        )
        .into_bytes();
        response.extend(krate);
        let served = server.serve([response]);

        let index_url = Url::from_directory_path(index.path()).unwrap();
        let builder: RegistryBuilder = index_url.as_str().parse().unwrap();
        assert!(!builder.sparse, "{builder:?}");

        let registry = builder.build(Arc::new(NativeFs::default()), client);
        let version_req = VersionReq::parse("=1.2.3").unwrap();
        // Already installed.
        let installed = semver::Version::new(1, 2, 3);
        let found = registry
            .find_crate("demo", &version_req, Some(&installed))
            .await
            .unwrap();
        assert!(found.is_none(), "{found:?}");

        let matched = registry
            .find_crate("demo", &version_req, None)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(matched.pubtime.as_deref(), Some("2023-06-27T04:27:43Z"));
        let manifest = matched.manifest;
        assert_eq!(manifest.version.to_string(), "1.2.3");
        assert_eq!(
            manifest.repository.as_deref(),
            Some("https://example.com/demo")
        );
        assert_eq!(
            manifest.meta.pkg_url.as_deref(),
            Some("https://example.com/demo.tgz")
        );
        let bins: Vec<_> = manifest
            .bins
            .iter()
            .map(|bin| (&*bin.name, &*bin.required_features))
            .collect();
        // `demo` is inferred from the files of the crate.
        assert_eq!(bins, [("demo", &[][..]), ("extra", &["extra".into()])]);

        let requests = served.requests().await;
        assert!(
            requests[0].starts_with("GET /crates/demo/1.2.3/download "),
            "{requests:?}"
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
            let registry: RegistryBuilder = index.parse().unwrap();
            assert_eq!(registry.cargo_install_index_arg(), index);
            assert_eq!(registry.to_string(), redact_url(index).to_string());
        }
    }

    #[cfg(feature = "git")]
    #[test]
    fn test_git_registry_crate_source() {
        let registry: RegistryBuilder = "file:///tmp/index".parse().unwrap();
        let source = registry.crate_source();
        assert!(
            matches!(source.source_type, SourceType::Registry),
            "{source:?}"
        );
        assert_eq!(source.url.as_str(), "file:///tmp/index");

        let registry: RegistryBuilder = "https://github.com/rust-lang/crates.io-index"
            .parse()
            .unwrap();
        let source = registry.crate_source();
        assert!(
            matches!(source.source_type, SourceType::Registry),
            "{source:?}"
        );
        assert_eq!(
            source.url.as_str(),
            CrateSource::cratesio_registry().url.as_str()
        );

        let registry: RegistryBuilder = "https://ghp_token:secret@example.com/index.git"
            .parse()
            .unwrap();
        let source = registry.crate_source();
        assert_eq!(source.url.as_str(), "https://example.com/index.git");
    }

    #[test]
    fn test_sparse_registry_crate_source_has_no_credentials() {
        let registry: RegistryBuilder = "sparse+https://user:secret@example.com/index/"
            .parse()
            .unwrap();
        let source = registry.crate_source();
        assert!(
            matches!(source.source_type, SourceType::Sparse),
            "{source:?}"
        );
        assert_eq!(source.url.as_str(), "https://example.com/index");
    }
}
