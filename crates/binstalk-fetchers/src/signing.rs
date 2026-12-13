use binstalk_downloader::{download::DataVerifier, remote};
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
#[cfg(feature = "sigstore-signing")]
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
    /// Both must verify, e.g. a signature and the GitHub attestations of the
    /// package.
    And(Box<[Self; 2]>),
}

impl SignatureVerifier {
    /// [`Self::new`], but OpenPGP keys are also looked up where their owners
    /// publish them, and the revocations found there apply.
    #[cfg_attr(not(feature = "openpgp-signing"), expect(unused_variables))]
    pub async fn with_published_revocations(
        config: &PkgSigning,
        signature: &[u8],
        client: &binstalk_downloader::remote::Client,
    ) -> Result<Self, FetchError> {
        match config.algorithm {
            #[cfg(feature = "openpgp-signing")]
            SigningAlgorithm::OpenPgp => {
                OpenPgpVerifier::with_published_revocations(client, &config.pubkey, signature)
                    .await
                    .map(Box::new)
                    .map(Self::OpenPgp)
            }
            _ => Self::new(config, signature),
        }
    }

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
    /// is a GitHub release asset of a repository private or not. Unless
    /// `required`, they are only checked if it has any.
    #[cfg(feature = "github-attestations")]
    pub fn github_attestations(
        url: &url::Url,
        is_repo_private: bool,
        required: bool,
    ) -> Option<Self> {
        use binstalk_git_repo_api::gh_api_client::GhReleaseArtifact;

        let artifact = GhReleaseArtifact::try_extract_from_url(url)?;
        Some(Self::GithubAttestations(Box::new(
            GithubAttestationsVerifier::new(artifact.release, is_repo_private, required),
        )))
    }

    /// GitHub attestations cannot be verified without the
    /// `github-attestations` feature.
    #[cfg(not(feature = "github-attestations"))]
    pub fn github_attestations(
        _url: &url::Url,
        _is_repo_private: bool,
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
        client: &remote::Client,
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
            && binstalk_git_repo_api::gh_api_client::GhReleaseArtifact::try_extract_from_url(url)
                .is_some()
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
            Self::And(v) => Ok(Box::new(AndDataVerifier(
                v[0].data_verifier()?,
                v[1].data_verifier()?,
            ))),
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
            Self::And(v) => join(v.iter().filter_map(Self::info).collect()),
        }
    }

    /// Finish verifying the data once its data verifier has validated it,
    /// returning what to report about the signature.
    pub async fn verify(
        &self,
        gh_api_client: &GhApiClient,
        client: &remote::Client,
    ) -> Result<Option<String>, FetchError> {
        match self {
            #[cfg(feature = "github-attestations")]
            Self::GithubAttestations(v) => v.verify(gh_api_client, client).await,
            Self::And(v) => {
                let mut infos = Vec::new();
                for verifier in v.iter() {
                    infos.extend(Box::pin(verifier.verify(gh_api_client, client)).await?);
                }
                Ok(join(infos))
            }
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
            Self::And(v) => v.iter().find_map(Self::weak_key),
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

/// What to report about several verifiers, if anything.
fn join(infos: Vec<String>) -> Option<String> {
    (!infos.is_empty()).then(|| infos.join(", "))
}

/// Feeds the data to both data verifiers, which must both validate it.
struct AndDataVerifier<'a>(Box<dyn DataVerifier + 'a>, Box<dyn DataVerifier + 'a>);

impl DataVerifier for AndDataVerifier<'_> {
    fn update(&mut self, data: &Bytes) {
        self.0.update(data);
        self.1.update(data);
    }

    fn validate(&mut self) -> bool {
        self.0.validate() && self.1.validate()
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Valid(bool);

    impl DataVerifier for Valid {
        fn update(&mut self, _: &Bytes) {}
        fn validate(&mut self) -> bool {
            self.0
        }
    }

    #[test]
    fn and_needs_both() {
        for (a, b) in [(true, true), (true, false), (false, true), (false, false)] {
            let mut verifier = AndDataVerifier(Box::new(Valid(a)), Box::new(Valid(b)));
            verifier.update(&Bytes::new());
            assert_eq!(verifier.validate(), a && b);
        }
    }
}
