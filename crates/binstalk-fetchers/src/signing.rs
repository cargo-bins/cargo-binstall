use binstalk_downloader::download::DataVerifier;
use binstalk_types::cargo_toml_binstall::{PkgSigning, SigningAlgorithm};
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::{error, trace};

use crate::FetchError;

#[cfg(feature = "openpgp-signing")]
mod openpgp;
#[cfg(feature = "openpgp-signing")]
use openpgp::OpenPgpVerifier;

pub enum SignatureVerifier {
    Noop,
    Minisign(Box<MinisignVerifier>),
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
            algorithm => Err(FetchError::UnsupportedSigningAlgorithm(algorithm)),
        }
    }

    pub fn data_verifier(&self) -> Result<Box<dyn DataVerifier + '_>, FetchError> {
        match self {
            Self::Noop => Ok(Box::new(())),
            Self::Minisign(v) => v.data_verifier(),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => Ok(v.data_verifier()),
        }
    }

    pub fn info(&self) -> Option<String> {
        match self {
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(v) => Some(v.info()),
            _ => self.trusted_comment().map(Into::into),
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
        }
    }

    /// The signature's trusted comment. It is only authenticated once the
    /// data verifier has validated the data.
    pub fn trusted_comment(&self) -> Option<&str> {
        match self {
            Self::Noop => None,
            Self::Minisign(v) => Some(v.signature.trusted_comment()),
            #[cfg(feature = "openpgp-signing")]
            Self::OpenPgp(_) => None,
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
