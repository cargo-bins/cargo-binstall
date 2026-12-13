use binstalk_downloader::download::DataVerifier;
use binstalk_git_repo_api::gh_api_client::GhApiClient;
use binstalk_types::cargo_toml_binstall::{PkgSigning, SigningAlgorithm};
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::{error, trace};

use crate::FetchError;

#[cfg(feature = "github-attestations")]
mod github_attestations;
#[cfg(feature = "sigstore-signing")]
mod sigstore;
#[cfg(any(feature = "github-attestations", feature = "sigstore-signing"))]
mod sigstore_common;

#[cfg(feature = "github-attestations")]
pub use github_attestations::GithubAttestationsVerifier;
#[cfg(feature = "sigstore-signing")]
pub use sigstore::SigstoreVerifier;
#[cfg(feature = "ssh-signing")]
mod ssh;
#[cfg(feature = "ssh-signing")]
use ssh::SshVerifier;
#[cfg(feature = "openpgp-signing")]
mod openpgp;
#[cfg(feature = "openpgp-signing")]
use openpgp::OpenPgpVerifier;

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
                error!("Built without the `openpgp-signing` feature");
                Err(FetchError::UnsupportedSigningAlgorithm(config.algorithm))
            }
            #[cfg(feature = "ssh-signing")]
            SigningAlgorithm::Ssh => SshVerifier::new(&config.pubkey, signature)
                .map(Box::new)
                .map(Self::Ssh),
            #[cfg(not(feature = "ssh-signing"))]
            SigningAlgorithm::Ssh => {
                error!("Built without the `ssh-signing` feature");
                Err(FetchError::UnsupportedSigningAlgorithm(config.algorithm))
            }
            SigningAlgorithm::Unknown => Err(FetchError::UnknownSigningAlgorithm),
            algorithm => Err(FetchError::UnsupportedSigningAlgorithm(algorithm)),
        }
    }

    /// A verifier of the GitHub attestations of the package at `url`, if it
    /// is a GitHub release asset of a repository private or not.
    #[cfg(feature = "github-attestations")]
    pub fn github_attestations(url: &url::Url, is_repo_private: bool) -> Option<Self> {
        use binstalk_git_repo_api::gh_api_client::GhReleaseArtifact;

        let artifact = GhReleaseArtifact::try_extract_from_url(url)?;
        Some(Self::GithubAttestations(Box::new(
            GithubAttestationsVerifier::new(artifact.release, is_repo_private),
        )))
    }

    /// GitHub attestations cannot be verified without the
    /// `github-attestations` feature.
    #[cfg(not(feature = "github-attestations"))]
    pub fn github_attestations(_url: &url::Url, _is_repo_private: bool) -> Option<Self> {
        None
    }

    /// A verifier of the Sigstore `bundle` of a package, made by `identity`
    /// as issued by `issuer`.
    #[cfg(feature = "sigstore-signing")]
    pub fn sigstore(bundle: &[u8], identity: String, issuer: String) -> Result<Self, FetchError> {
        SigstoreVerifier::new(bundle, identity, issuer)
            .map(Box::new)
            .map(Self::Sigstore)
    }

    /// Whether [`SignatureVerifier::github_attestations`] has a verifier for
    /// the package at `url`.
    pub fn has_github_attestations(url: &url::Url) -> bool {
        Self::github_attestations(url, false).is_some()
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

    pub fn data_verifier(&self) -> Result<Box<dyn DataVerifier + '_>, FetchError> {
        match self {
            Self::Noop => Ok(Box::new(())),
            Self::Minisign(v) => v.data_verifier(),
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => Ok(v.data_verifier()),
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => Ok(v.data_verifier()),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => Ok(v.data_verifier()),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => Ok(v.data_verifier()),
        }
    }

    pub fn info(&self) -> Option<String> {
        match self {
            Self::Noop => None,
            Self::Minisign(v) => Some(v.signature.trusted_comment().into()),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => Some(v.info()),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => Some(v.info()),
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(_) => None,
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(v) => Some(v.info()),
        }
    }

    /// Finish verifying the data once its data verifier has validated it,
    /// returning what to report about the signature.
    #[cfg_attr(
        not(feature = "github-attestations"),
        expect(unused_variables, reason = "only attestations are looked up")
    )]
    pub async fn verify(&self, gh_api_client: &GhApiClient) -> Result<Option<String>, FetchError> {
        match self {
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => v.verify(gh_api_client).await.map(Some),
            verifier => Ok(verifier.info()),
        }
    }

    /// What is weak about the key that made the signature, if anything, and
    /// what to use instead: such keys are accepted with a warning. Only known
    /// once the data verifier has validated the data.
    pub fn weak_key(&self) -> Option<String> {
        match self {
            // Minisign offers no stronger classical key than Ed25519.
            Self::Noop | Self::Minisign(_) => None,
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => v.weak_key(),
            #[cfg(feature = "ssh-signing")]
            Self::Ssh(v) => v.weak_key(),
            // Keyless: the signer picks no key to warn about.
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(_) => None,
            #[cfg(feature = "sigstore-signing")]
            Self::Sigstore(_) => None,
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
            error!("Package public key is invalid: {err}");
            FetchError::InvalidSignature
        })?;

        trace!(?signature, "parsing signature");
        let signature = Signature::decode(std::str::from_utf8(signature).map_err(|err| {
            error!(?signature, "Signature file is not UTF-8! {err}");
            FetchError::InvalidSignature
        })?)
        .map_err(|err| {
            error!("Signature file is invalid: {err}");
            FetchError::InvalidSignature
        })?;

        Ok(Self { pubkey, signature })
    }

    pub fn data_verifier(&self) -> Result<Box<dyn DataVerifier + '_>, FetchError> {
        self.pubkey
            .verify_stream(&self.signature)
            .map(|vs| Box::new(MinisignDataVerifier(vs)) as _)
            .map_err(|err| {
                error!("Failed to setup stream verifier: {err}");
                FetchError::InvalidSignature
            })
    }
}

pub struct MinisignDataVerifier<'a>(StreamVerifier<'a>);

impl DataVerifier for MinisignDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        self.0.update(data);
    }

    fn validate(&mut self) -> bool {
        if let Err(err) = self.0.finalize() {
            error!("Failed to finalize signature verify: {err}");
            false
        } else {
            true
        }
    }
}
