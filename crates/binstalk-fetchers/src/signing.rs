use std::time::SystemTime;

use binstalk_downloader::download::{DataVerifier, Download, ExtractDir, ExtractedFiles};
use binstalk_git_repo_api::gh_api_client::{GhApiClient, GhReleaseArtifact};
use binstalk_types::cargo_toml_binstall::{PkgFmt, PkgSigning, SigningAlgorithm};
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::trace;

use crate::FetchError;

#[cfg(feature = "github-attestations")]
mod github_attestations;
#[cfg(any(feature = "sigstore-signing", feature = "ssh-signing"))]
mod hashing;
#[cfg(feature = "openpgp-signing")]
mod openpgp;
#[cfg(feature = "sigstore-signing")]
mod sigstore;
#[cfg(feature = "sigstore-signing")]
mod sigstore_common;
#[cfg(feature = "ssh-signing")]
mod ssh;
#[cfg(any(feature = "ssh-signing", feature = "openpgp-signing"))]
mod weak_key;

#[cfg(feature = "github-attestations")]
pub use github_attestations::GithubAttestationsVerifier;
#[cfg(any(feature = "sigstore-signing", feature = "ssh-signing"))]
use hashing::Hashing;
#[cfg(feature = "openpgp-signing")]
use openpgp::{OpenPgpDataVerifier, OpenPgpVerifier};
#[cfg(feature = "sigstore-signing")]
pub use sigstore::SigstoreVerifier;
#[cfg(feature = "sigstore-signing")]
use sigstore_common::sha256;
#[cfg(feature = "ssh-signing")]
use ssh::SshVerifier;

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
    /// them up with `gh_api_client`.
    #[cfg(feature = "github-attestations")]
    pub fn github_attestations(
        url: &url::Url,
        is_repo_private: bool,
        gh_api_client: &GhApiClient,
    ) -> Option<Self> {
        let artifact = GhReleaseArtifact::try_extract_from_url(url)?;
        Some(Self::GithubAttestations(Box::new(
            GithubAttestationsVerifier::new(artifact.release, is_repo_private, gh_api_client),
        )))
    }

    /// GitHub attestations cannot be verified without the
    /// `github-attestations` feature.
    #[cfg(not(feature = "github-attestations"))]
    pub fn github_attestations(
        _url: &url::Url,
        _is_repo_private: bool,
        _gh_api_client: &GhApiClient,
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

    /// Download the package and extract it to `dir`, checking it against
    /// the signature as it arrives. Returns what verified it, unless it is
    /// [`SignatureVerifier::Noop`]. The files are only trusted on `Ok`: on
    /// `Err`, a kept `dir` may still hold the rejected package.
    pub async fn extract_verified(
        &self,
        download: Download<'_>,
        fmt: PkgFmt,
        dir: ExtractDir,
    ) -> Result<(ExtractedFiles, Option<Verified>), FetchError> {
        let mut data_verifier = self.data_verifier();
        let files = download
            .with_data_verifier(&mut data_verifier)
            .and_extract(fmt, dir)
            .await?
            .into_extracted_files();
        trace!("validating signature (if any)");
        let verified = data_verifier.finish().await?;
        Ok((files, verified))
    }

    /// Hashes the package as it downloads, to check it against the
    /// signature with [`SignatureDataVerifier::finish`] once it is done.
    fn data_verifier(&self) -> SignatureDataVerifier<'_> {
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
        }
    }

    /// The signature's trusted comment. It is only authenticated once
    /// [`SignatureVerifier::extract_verified`] has verified the package.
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
enum SignatureDataVerifier<'a> {
    Noop,
    /// Boxed as its hasher's state is the largest by far.
    Minisign(Box<MinisignDataVerifier<'a>>),
    #[cfg(feature = "github-attestations")]
    GithubAttestations(Hashing<'a, GithubAttestationsVerifier>),
    #[cfg(feature = "sigstore-signing")]
    Sigstore(Hashing<'a, SigstoreVerifier>),
    #[cfg(feature = "ssh-signing")]
    Ssh(Hashing<'a, SshVerifier>),
    #[cfg(feature = "openpgp-signing")]
    OpenPgp(OpenPgpDataVerifier<'a>),
}

impl SignatureDataVerifier<'_> {
    /// Check the downloaded package against the signature, returning what
    /// verified it, if anything, or why it doesn't verify.
    async fn finish(self) -> Result<Option<Verified>, FetchError> {
        match self {
            Self::Noop => Ok(None),
            Self::Minisign(v) => v.finish().map(Some),
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => {
                let (verifier, digest) = v.finish();
                verifier.verify(&sha256(digest)).await.map(Some)
            }
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => {
                let (verifier, digest) = v.finish();
                verifier.verify(&sha256(digest)).map(Some)
            }
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => {
                let (verifier, digest) = v.finish();
                verifier.verify(digest.as_ref()).map(Some)
            }
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => v.finish().map(Some),
        }
    }
}

impl DataVerifier for SignatureDataVerifier<'_> {
    #[cfg_attr(
        not(feature = "openpgp-signing"),
        expect(unused_variables, reason = "only OpenPGP checks the upload time")
    )]
    fn last_modified(&mut self, time: SystemTime) {
        #[cfg(feature = "openpgp-signing")]
        if let Self::OpenPgp(v) = self {
            v.last_modified(time);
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
        }
    }
}
