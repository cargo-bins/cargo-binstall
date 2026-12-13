use std::time::SystemTime;

use binstalk_downloader::download::DataVerifier;
use binstalk_git_repo_api::gh_api_client::{GhApiClient, GhReleaseArtifact};
use binstalk_types::cargo_toml_binstall::{PkgSigning, SigningAlgorithm};
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::trace;

use crate::FetchError;

#[cfg(feature = "github-attestations")]
mod github_attestations;
#[cfg(feature = "sigstore-signing")]
mod sigstore;
#[cfg(feature = "sigstore-signing")]
mod sigstore_common;

#[cfg(feature = "github-attestations")]
use github_attestations::GithubAttestationsDataVerifier;
#[cfg(feature = "github-attestations")]
pub use github_attestations::GithubAttestationsVerifier;
#[cfg(feature = "sigstore-signing")]
use sigstore::SigstoreDataVerifier;
#[cfg(feature = "sigstore-signing")]
pub use sigstore::SigstoreVerifier;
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
    pub fn new(config: &PkgSigning, signature: &[u8]) -> Result<Self, FetchError> {
        match config.algorithm {
            SigningAlgorithm::Minisign => MinisignVerifier::new(config, signature)
                .map(Box::new)
                .map(Self::Minisign),
            #[cfg(feature = "openpgp-signing")]
            SigningAlgorithm::OpenPgp => OpenPgpVerifier::new(&config.pubkey, signature)
                .map(Box::new)
                .map(Self::OpenPgp),
            #[cfg(not(feature = "openpgp-signing"))]
            SigningAlgorithm::OpenPgp => {
                tracing::error!("Built without the `openpgp-signing` feature");
                Err(FetchError::UnsupportedSigningAlgorithm(config.algorithm))
            }
            #[cfg(feature = "ssh-signing")]
            SigningAlgorithm::Ssh => SshVerifier::new(&config.pubkey, signature)
                .map(Box::new)
                .map(Self::Ssh),
            #[cfg(not(feature = "ssh-signing"))]
            SigningAlgorithm::Ssh => {
                tracing::error!("Built without the `ssh-signing` feature");
                Err(FetchError::UnsupportedSigningAlgorithm(config.algorithm))
            }
            SigningAlgorithm::Unknown => Err(FetchError::UnknownSigningAlgorithm),
            algorithm => Err(FetchError::UnsupportedSigningAlgorithm(algorithm)),
        }
    }

    /// A verifier of the GitHub attestations of the package at `url`, if it
    /// is a GitHub release asset of a repository private or not, which looks
    /// them up with `gh_api_client`. Unless `required`, they are only checked
    /// if it has any.
    #[cfg(feature = "github-attestations")]
    pub fn github_attestations(
        url: &url::Url,
        is_repo_private: bool,
        gh_api_client: &GhApiClient,
        required: bool,
    ) -> Option<Self> {
        let artifact = GhReleaseArtifact::try_extract_from_url(url)?;
        Some(Self::GithubAttestations(Box::new(
            GithubAttestationsVerifier::new(
                artifact.release,
                is_repo_private,
                gh_api_client,
                required,
            ),
        )))
    }

    /// GitHub attestations cannot be verified without the
    /// `github-attestations` feature.
    #[cfg(not(feature = "github-attestations"))]
    pub fn github_attestations(
        _url: &url::Url,
        _is_repo_private: bool,
        _gh_api_client: &GhApiClient,
        _required: bool,
    ) -> Option<Self> {
        None
    }

    /// A verifier of the Sigstore `bundle` of a package, made by `identity`
    /// as issued by `issuer`, fetching its trusted root through `client`.
    #[cfg(feature = "sigstore-signing")]
    pub async fn sigstore(
        bundle: &[u8],
        identity: String,
        issuer: String,
        client: &binstalk_downloader::remote::Client,
    ) -> Result<Self, FetchError> {
        SigstoreVerifier::new(bundle, identity, issuer, client)
            .await
            .map(Box::new)
            .map(Self::Sigstore)
    }

    /// A verifier that requires both `self` and `other` to verify.
    pub fn and(self, other: Self) -> Self {
        Self::And(Box::new([self, other]))
    }

    /// Whether [`SignatureVerifier::github_attestations`] has a verifier for
    /// the package at `url`.
    pub fn has_github_attestations(url: &url::Url) -> bool {
        cfg!(feature = "github-attestations")
            && GhReleaseArtifact::try_extract_from_url(url).is_some()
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

    /// The signature's trusted comment. It is only authenticated once the
    /// data verifier has validated the data.
    #[cfg(feature = "quickinstall")]
    pub fn trusted_comment(&self) -> Option<&str> {
        match self {
            Self::Noop => None,
            Self::Minisign(v) => Some(v.signature.trusted_comment()),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(_) => None,
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(_) => None,
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(_) => None,
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(_) => None,
            Self::And(v) => v.iter().find_map(Self::trusted_comment),
        }
    }
}

pub struct MinisignVerifier {
    pubkey: PublicKey,
    signature: Signature,
}

impl MinisignVerifier {
    pub fn new(config: &PkgSigning, signature: &[u8]) -> Result<Self, FetchError> {
        trace!(key=?config.pubkey, "parsing public key");
        let pubkey = PublicKey::from_base64(&config.pubkey).map_err(|err| {
            FetchError::invalid_signature(format_args!("Package public key is invalid: {err}"))
        })?;

        trace!(?signature, "parsing signature");
        let signature = Signature::decode(std::str::from_utf8(signature).map_err(|err| {
            FetchError::invalid_signature(format_args!("Signature file is not UTF-8! {err}"))
        })?)
        .map_err(|err| {
            FetchError::invalid_signature(format_args!("Signature file is invalid: {err}"))
        })?;

        // Refuse a signature by another key, or one that can't be streamed,
        // before the package is downloaded.
        pubkey.verify_stream(&signature).map_err(|err| {
            FetchError::invalid_signature(format_args!(
                "Signature does not match the package's public key: {err}"
            ))
        })?;

        Ok(Self { pubkey, signature })
    }

    fn data_verifier(&self) -> MinisignDataVerifier<'_> {
        MinisignDataVerifier {
            stream: self
                .pubkey
                .verify_stream(&self.signature)
                .expect("checked in new()"),
            trusted_comment: self.signature.trusted_comment(),
        }
    }
}

pub struct MinisignDataVerifier<'a> {
    stream: StreamVerifier<'a>,
    trusted_comment: &'a str,
}

impl DataVerifier for MinisignDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        self.stream.update(data);
    }
}

impl MinisignDataVerifier<'_> {
    fn finish(mut self) -> Result<Verified, FetchError> {
        self.stream.finalize().map_err(|err| {
            FetchError::invalid_signature(format_args!(
                "Minisign signature does not match the package: {err}"
            ))
        })?;
        Ok(Verified {
            info: self.trusted_comment.into(),
            // Minisign offers no stronger classical key than Ed25519.
            weak_key: None,
        })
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
    pub async fn finish(self) -> Result<Option<Verified>, FetchError> {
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
}
