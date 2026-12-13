//! [Minisign](https://jedisct1.github.io/minisign/) signatures, made with
//! `minisign` or `rsign2`.

use binstalk_downloader::download::DataVerifier;
use binstalk_types::cargo_toml_binstall::PkgSigning;
use bytes::Bytes;
use minisign_verify::{PublicKey, Signature, StreamVerifier};
use tracing::trace;

use super::Verified;
use crate::FetchError;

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

    /// The signature's trusted comment, see
    /// [`SignatureVerifier::trusted_comment`](super::SignatureVerifier::trusted_comment).
    #[cfg(feature = "quickinstall")]
    pub(super) fn trusted_comment(&self) -> &str {
        self.signature.trusted_comment()
    }

    pub(super) fn data_verifier(&self) -> MinisignDataVerifier<'_> {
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
    pub(super) fn finish(mut self) -> Result<Verified, FetchError> {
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
