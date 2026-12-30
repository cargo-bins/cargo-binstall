use std::time::SystemTime;

use binstalk_git_repo_api::gh_api_client::GhApiClient;
#[cfg(feature = "github-attestations")]
use binstalk_git_repo_api::gh_api_client::GhReleaseArtifact;
use binstalk_types::{
    cargo_toml_binstall::{PkgSigning, SigningAlgorithm},
    downloader::DataVerifier,
    errors::Result,
};
use bytes::Bytes;
#[cfg(feature = "sigstore-signing")]
use futures_util::TryFutureExt;
use percent_encoding::percent_decode_str;
use url::Url;

#[cfg(feature = "github-attestations")]
mod github_attestations;
mod minisign;
#[cfg(feature = "sigstore-signing")]
mod sigstore;
#[cfg(feature = "sigstore-signing")]
mod sigstore_common;

#[cfg(feature = "github-attestations")]
use github_attestations::GithubAttestationsDataVerifier;
#[cfg(feature = "github-attestations")]
pub use github_attestations::GithubAttestationsVerifier;
pub use minisign::{MinisignDataVerifier, MinisignVerifier};
#[cfg(feature = "sigstore-signing")]
use sigstore::SigstoreDataVerifier;
#[cfg(feature = "sigstore-signing")]
pub use sigstore::SigstoreVerifier;
#[cfg(feature = "sigstore-signing")]
pub(crate) use sigstore_common::TrustedRoots;
#[cfg(feature = "ssh-signing")]
mod ssh;
#[cfg(feature = "ssh-signing")]
use ssh::{SshDataVerifier, SshVerifier};
#[cfg(feature = "openpgp-signing")]
mod openpgp;
#[cfg(feature = "openpgp-signing")]
use openpgp::{OpenPgpDataVerifier, OpenPgpVerifier};
#[cfg(any(feature = "sigstore-signing", feature = "ssh-signing"))]
mod hashing;
#[cfg(any(feature = "ssh-signing", feature = "openpgp-signing"))]
mod weak_key;

use crate::FetchContext;

/// Whether `name`, a file's in a signature, is that of the package at `url`.
///
/// A signature only covers the contents, so one of another crate, version or
/// target by the same signer would verify too.
fn is_name_of(name: &str, url: &Url) -> bool {
    let name = name.rsplit('/').next().unwrap_or(name);
    // Not always the last one, e.g. `.../package.tgz/download`.
    url.path_segments()
        .into_iter()
        .flatten()
        .any(|segment| percent_decode_str(segment).eq(name.bytes()))
}

pub enum SignatureVerifier {
    Noop,
    Minisign(Box<MinisignVerifier>),
    #[cfg(feature = "github-attestations")]
    GithubAttestations(Box<GithubAttestationsVerifier>),
    #[cfg(feature = "sigstore-signing")]
    Sigstore(Box<SigstoreVerifier>),
    #[cfg(feature = "ssh-signing")]
    Ssh(Box<SshVerifier>),
    #[cfg(feature = "openpgp-signing")]
    OpenPgp(Box<OpenPgpVerifier>),
    /// Both must verify, e.g. a signature and the GitHub attestations of the
    /// package.
    And(Box<[Self; 2]>),
}

impl SignatureVerifier {
    /// A verifier of the `signature` of the package at `url`.
    pub fn new(config: &PkgSigning, signature: &[u8], url: &Url) -> Result<Self> {
        match config.algorithm {
            SigningAlgorithm::Minisign => MinisignVerifier::new(config, signature, url)
                .map(Box::new)
                .map(Self::Minisign),
            #[cfg(feature = "openpgp-signing")]
            SigningAlgorithm::OpenPgp => OpenPgpVerifier::new(&config.pubkey, signature)
                .map(Box::new)
                .map(Self::OpenPgp),
            #[cfg(not(feature = "openpgp-signing"))]
            SigningAlgorithm::OpenPgp => {
                tracing::error!("Built without the `openpgp-signing` feature");
                Err(crate::unsupported_signing_algorithm(config.algorithm))
            }
            #[cfg(feature = "ssh-signing")]
            SigningAlgorithm::Ssh => SshVerifier::new(&config.pubkey, signature)
                .map(Box::new)
                .map(Self::Ssh),
            #[cfg(not(feature = "ssh-signing"))]
            SigningAlgorithm::Ssh => {
                tracing::error!("Built without the `ssh-signing` feature");
                Err(crate::unsupported_signing_algorithm(config.algorithm))
            }
            #[cfg(not(feature = "sigstore-signing"))]
            SigningAlgorithm::Sigstore => {
                tracing::error!("Built without the `sigstore-signing` feature");
                Err(crate::unsupported_signing_algorithm(config.algorithm))
            }
            SigningAlgorithm::Unknown => Err(crate::unknown_signing_algorithm()),
            // GitHub attestations and Sigstore have constructors of their own.
            algorithm => Err(crate::unsupported_signing_algorithm(algorithm)),
        }
    }

    /// A verifier of the GitHub attestations of the package at `url`, a
    /// GitHub release asset of a repository private or not, which looks them
    /// up with `gh_api_client`, or why they can't be checked. Unless
    /// `required`, they are only checked if it has any.
    #[cfg(feature = "github-attestations")]
    pub fn github_attestations(
        url: &Url,
        is_repo_private: bool,
        gh_api_client: &GhApiClient,
        context: &FetchContext,
        required: bool,
    ) -> Result<Self, &'static str> {
        let artifact = GhReleaseArtifact::try_extract_from_url(url)
            .ok_or("only GitHub release assets can have GitHub attestations")?;
        Ok(Self::GithubAttestations(Box::new(
            GithubAttestationsVerifier::new(
                artifact.release,
                url.clone(),
                is_repo_private,
                gh_api_client,
                context.trusted_roots().clone(),
                required,
            ),
        )))
    }

    /// GitHub attestations cannot be verified without the
    /// `github-attestations` feature.
    #[cfg(not(feature = "github-attestations"))]
    pub fn github_attestations(
        _url: &Url,
        _is_repo_private: bool,
        _gh_api_client: &GhApiClient,
        _context: &FetchContext,
        _required: bool,
    ) -> Result<Self, &'static str> {
        Err("built without the `github-attestations` feature")
    }

    /// A verifier of the Sigstore `bundle` of the package at `url`, made by
    /// `identity` as issued by `issuer`, updating its trusted root through
    /// `client`.
    #[cfg(feature = "sigstore-signing")]
    pub fn sigstore(
        bundle: &[u8],
        url: Url,
        identity: String,
        issuer: String,
        client: std::sync::Arc<dyn binstalk_types::downloader::Remote>,
        context: &FetchContext,
    ) -> impl Future<Output = Result<Self>> {
        SigstoreVerifier::new(
            bundle,
            url,
            identity,
            issuer,
            client,
            context.trusted_roots(),
        )
        .map_ok(|verifier| Self::Sigstore(Box::new(verifier)))
    }

    /// A verifier that requires both `self` and `other` to verify.
    pub fn and(self, other: Self) -> Self {
        Self::And(Box::new([self, other]))
    }

    /// When the crate version was published, `pubtime` in the registry
    /// index: OpenPGP checks expiry then when the package's server doesn't
    /// say when it was uploaded.
    pub fn with_pubtime(self, pubtime: Option<&str>) -> Self {
        match (self, pubtime) {
            #[cfg(feature = "openpgp-signing")]
            (Self::OpenPgp(mut verifier), Some(pubtime)) => {
                verifier.set_pubtime(pubtime);
                Self::OpenPgp(verifier)
            }
            (verifier, _) => verifier,
        }
    }

    /// Hashes the package as it downloads, to check it against the
    /// signature with [`SignatureDataVerifier::finish`] once it is done.
    pub fn data_verifier(&self) -> SignatureDataVerifier<'_> {
        match self {
            Self::Noop => SignatureDataVerifier::Noop,
            Self::Minisign(v) => SignatureDataVerifier::Minisign(Box::new(v.data_verifier())),
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => {
                SignatureDataVerifier::GithubAttestations(v.data_verifier())
            }
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => SignatureDataVerifier::Sigstore(v.data_verifier()),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => SignatureDataVerifier::Ssh(v.data_verifier()),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => SignatureDataVerifier::OpenPgp(v.data_verifier()),
            Self::And(v) => {
                SignatureDataVerifier::And(Box::new(v.each_ref().map(Self::data_verifier)))
            }
        }
    }

    /// The file the signature names, if any. It is only authenticated once the
    /// data verifier has validated the data.
    #[cfg(feature = "quickinstall")]
    pub fn signed_file_name(&self) -> Option<&str> {
        match self {
            Self::Noop => None,
            Self::Minisign(v) => v.signed_file_name(),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(_) => None,
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(_) => None,
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(_) => None,
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(_) => None,
            Self::And(v) => v.iter().find_map(Self::signed_file_name),
        }
    }
}

/// What verified a package.
#[derive(Debug)]
pub struct Verified {
    /// What signed it, to report.
    pub info: String,
    /// What is weak about the key that signed it, if anything, and what to
    /// use instead: such keys are accepted with a warning.
    pub weak_key: Option<String>,
}

/// Hashes a package as it downloads, as the signature of
/// [`SignatureVerifier::data_verifier`] needs.
pub enum SignatureDataVerifier<'a> {
    Noop,
    /// Boxed as its hasher's state is the largest by far.
    Minisign(Box<MinisignDataVerifier<'a>>),
    #[cfg(feature = "github-attestations")]
    GithubAttestations(GithubAttestationsDataVerifier<'a>),
    #[cfg(feature = "sigstore-signing")]
    Sigstore(SigstoreDataVerifier<'a>),
    #[cfg(feature = "ssh-signing")]
    Ssh(SshDataVerifier<'a>),
    #[cfg(feature = "openpgp-signing")]
    OpenPgp(OpenPgpDataVerifier<'a>),
    And(Box<[Self; 2]>),
}

impl SignatureDataVerifier<'_> {
    /// Check the downloaded package against the signature, returning what
    /// verified it, if anything, or why it doesn't verify.
    pub async fn finish(self) -> Result<Option<Verified>> {
        match self {
            Self::Noop => Ok(None),
            Self::Minisign(v) => v.finish().map(Some),
            #[cfg(feature = "github-attestations")]
            // Boxed as its future is large, and few packages need it.
            Self::GithubAttestations(v) => Box::pin(v.finish()).await,
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => v.finish().map(Some),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => v.finish().map(Some),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => v.finish().map(Some),
            Self::And(v) => {
                let [a, b] = *v;
                let a = Box::pin(a.finish()).await?;
                let b = Box::pin(b.finish()).await?;
                Ok(both(a, b))
            }
        }
    }
}

/// What to report about a package that both `a` and `b` verified.
fn both(a: Option<Verified>, b: Option<Verified>) -> Option<Verified> {
    match (a, b) {
        (Some(a), Some(b)) => Some(Verified {
            info: format!("{}, {}", a.info, b.info),
            weak_key: a.weak_key.or(b.weak_key),
        }),
        (a, b) => a.or(b),
    }
}

impl DataVerifier for SignatureDataVerifier<'_> {
    #[cfg_attr(
        not(feature = "openpgp-signing"),
        expect(
            clippy::only_used_in_recursion,
            reason = "only OpenPGP checks the upload time"
        )
    )]
    fn last_modified(&mut self, time: SystemTime) {
        match self {
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => v.last_modified(time),
            Self::And(v) => v.iter_mut().for_each(|v| v.last_modified(time)),
            _ => {}
        }
    }

    fn update(&mut self, data: &Bytes) {
        match self {
            Self::Noop => {}
            Self::Minisign(v) => v.update(data),
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => v.update(data),
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => v.update(data),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => v.update(data),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => v.update(data),
            Self::And(v) => v.iter_mut().for_each(|v| v.update(data)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verified(info: &str, weak_key: Option<&str>) -> Option<Verified> {
        Some(Verified {
            info: info.into(),
            weak_key: weak_key.map(Into::into),
        })
    }

    #[test]
    fn both_reports_each() {
        let v = both(verified("a", None), verified("b", Some("weak"))).unwrap();
        assert_eq!(v.info, "a, b");
        assert_eq!(v.weak_key.as_deref(), Some("weak"));

        assert_eq!(both(None, verified("b", None)).unwrap().info, "b");
        assert_eq!(both(verified("a", None), None).unwrap().info, "a");
        assert!(both(None, None).is_none());
    }

    #[test]
    fn name_of_url() {
        for (name, url, is_name) in [
            ("a+1.tgz", "https://example.com/v1/a+1.tgz", true),
            ("a+1.tgz", "https://example.com/v1/a%2B1.tgz?raw=true", true),
            ("dist/a.tgz", "https://example.com/v1/a.tgz", true),
            ("a.tgz", "https://example.com/v1/a.tgz/download", true),
            ("b.tgz", "https://example.com/v1/a.tgz", false),
            ("a.tgz", "https://example.com/v1/aa.tgz", false),
        ] {
            let url = Url::parse(url).unwrap();
            assert_eq!(is_name_of(name, &url), is_name, "{name} {url}");
        }
    }
}
