//! [Sigstore] bundles of keyless signatures, as made by
//! `cosign sign-blob --new-bundle-format --bundle`, or of SLSA provenance, as
//! made by `actions/attest-build-provenance`.
//!
//! The signing certificate must be issued to the `identity` and by the OIDC
//! `issuer` of the crate's signing section. Bundles are verified against the
//! [`TrustedRoots`].
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::sync::Arc;

use aws_lc_rs::digest;
use binstalk_types::downloader::{Remote, Url};
use sigstore_verify::{
    VerificationPolicy,
    trust_root::TrustedRoot,
    types::{Bundle, Sha256Hash, SignatureContent, Statement},
};

use super::{
    Verified,
    hashing::Hashing,
    sigstore_common::{SLSA_PROVENANCE, TrustedRoots, check_subject, sha256, verify_bundle},
};
use binstalk_types::errors::Result;

pub struct SigstoreVerifier {
    bundle: Bundle,
    /// The provenance in `bundle`, if it has one instead of a signature.
    statement: Option<Statement>,
    url: Url,
    identity: String,
    issuer: String,
    root: Arc<TrustedRoot>,
}

impl SigstoreVerifier {
    /// A verifier of the `bundle` of the package at `url`, with its trusted
    /// root of `roots`, updated through `client`.
    pub async fn new(
        bundle: &[u8],
        url: Url,
        identity: String,
        issuer: String,
        client: Arc<dyn Remote>,
        roots: &TrustedRoots,
    ) -> Result<Self> {
        let (bundle, statement) = Self::parse(bundle)?;
        let root = roots.get(&bundle, client).await.map_err(|err| {
            crate::invalid_signature(&format_args!(
                "No trusted root for the Sigstore bundle: {err}"
            ))
        })?;
        Ok(Self {
            bundle,
            statement,
            url,
            identity,
            issuer,
            root,
        })
    }

    fn parse(bundle: &[u8]) -> Result<(Bundle, Option<Statement>)> {
        let bundle: Bundle = serde_json::from_slice(bundle).map_err(|err| {
            crate::invalid_signature(&format_args!(
                "Signature file is not a valid Sigstore bundle: {err}"
            ))
        })?;
        let statement = if let SignatureContent::DsseEnvelope(envelope) = &bundle.content {
            let statement: Statement = serde_json::from_slice(envelope.payload.as_bytes())
                .map_err(|err| {
                    crate::invalid_signature(&format_args!(
                        "Sigstore bundle has a malformed in-toto statement: {err}"
                    ))
                })?;
            let predicate_type = &statement.predicate_type;
            if predicate_type != SLSA_PROVENANCE {
                return Err(crate::invalid_signature(&format_args!(
                    "Sigstore bundle is an attestation of {predicate_type:?}, not SLSA provenance ({SLSA_PROVENANCE})"
                )));
            }
            Some(statement)
        } else {
            None
        };
        Ok((bundle, statement))
    }

    pub fn data_verifier(&self) -> SigstoreDataVerifier<'_> {
        Hashing::new(self, &digest::SHA256)
    }

    pub fn info(&self) -> String {
        format!("Sigstore signature by {} ({})", self.identity, self.issuer)
    }

    fn verify(&self, digest: &Sha256Hash) -> Result<()> {
        let policy = VerificationPolicy::new(&self.identity, &self.issuer);
        verify_bundle(&self.bundle, digest, policy, &self.root)
            .and_then(|_| match &self.statement {
                Some(statement) => check_subject(statement, digest, &self.url),
                None => Ok(()),
            })
            .map_err(|err| {
                crate::invalid_signature(&format_args!("Sigstore bundle does not verify: {err}"))
            })
    }
}

pub type SigstoreDataVerifier<'a> = Hashing<'a, SigstoreVerifier>;

impl SigstoreDataVerifier<'_> {
    pub fn finish(self) -> Result<Verified> {
        let (verifier, digest) = self.into_parts();
        verifier.verify(&sha256(digest))?;
        Ok(Verified {
            info: verifier.info(),
            // Keyless: the signer picks no key to warn about.
            weak_key: None,
        })
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::downloader::DataVerifier;
    use bytes::Bytes;

    use super::{super::sigstore_common::instance, *};

    /// `cosign sign-blob --bundle` of `cosign-v3-blob.txt`, from
    /// sigstore-rust's test data.
    const BUNDLE: &[u8] = include_bytes!("../../tests/sigstore/cosign-v3-blob.sigstore.json");
    const BLOB: &[u8] = include_bytes!("../../tests/sigstore/cosign-v3-blob.txt");
    const IDENTITY: &str = "w.vollprecht@gmail.com";
    const ISSUER: &str = "https://github.com/login/oauth";

    /// Attestation `i` of cargo-binstall v1.28.0's
    /// `x86_64-unknown-linux-musl.tgz`: 0 is its immutable release
    /// attestation, 1 its `actions/attest` provenance, as
    /// `cosign attest-blob` would make.
    fn attestation(i: usize) -> Vec<u8> {
        let response: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/github-attestations/v1.28.0.json"))
                .unwrap();
        serde_json::to_vec(&response["attestations"][i]["bundle"]).unwrap()
    }

    /// A verifier with the trusted root embedded in Binstall.
    fn verifier(bundle: &[u8], identity: &str, issuer: &str) -> Result<SigstoreVerifier> {
        let (bundle, statement) = SigstoreVerifier::parse(bundle)?;
        let root = TrustedRoot::from_embedded(instance(&bundle)).unwrap();
        Ok(SigstoreVerifier {
            bundle,
            statement,
            url: Url::parse(
                "https://example.com/v1.28.0/cargo-binstall-x86_64-unknown-linux-musl.tgz",
            )
            .unwrap(),
            identity: identity.into(),
            issuer: issuer.into(),
            root: Arc::new(root),
        })
    }

    fn verify(bundle: &[u8], identity: &str, issuer: &str, data: &[u8]) -> bool {
        let verifier = verifier(bundle, identity, issuer).unwrap();
        let mut data_verifier = verifier.data_verifier();
        let (a, b) = data.split_at(data.len() / 2);
        data_verifier.update(&Bytes::copy_from_slice(a));
        data_verifier.update(&Bytes::copy_from_slice(b));
        data_verifier.finish().is_ok()
    }

    #[test]
    fn message_signature() {
        assert!(verify(BUNDLE, IDENTITY, ISSUER, BLOB));
        assert!(!verify(BUNDLE, IDENTITY, ISSUER, b"tampered"));
        assert!(!verify(BUNDLE, "someone@example.com", ISSUER, BLOB));
        assert!(!verify(
            BUNDLE,
            IDENTITY,
            "https://accounts.google.com",
            BLOB
        ));
    }

    #[test]
    fn dsse() {
        let identity = "https://github.com/cargo-bins/cargo-binstall/.github/workflows/release-cli.yml@refs/heads/main";
        let issuer = "https://token.actions.githubusercontent.com";
        let bundle = attestation(1);
        // The digest is all that's checked, not the bytes behind it.
        let mut verifier = verifier(&bundle, identity, issuer).unwrap();
        let digest = Sha256Hash::from_hex(
            "dad3d904258f50b0cc5ac34e6a6e8cefbada8bf65ab3da063faa1d6b534ad28a",
        )
        .unwrap();
        assert!(verifier.verify(&digest).is_ok());
        assert!(verifier.verify(&Sha256Hash::new([0; 32])).is_err());
        assert!(!verify(&bundle, identity, issuer, b"tampered"));

        // Attested by another name.
        verifier
            .url
            .set_path("/cargo-binstall-aarch64-unknown-linux-musl.tgz");
        assert!(verifier.verify(&digest).is_err());
    }

    /// Only SLSA provenance is accepted from DSSE bundles.
    #[test]
    fn other_predicate() {
        assert!(verifier(&attestation(0), IDENTITY, ISSUER).is_err());
    }

    #[test]
    fn malformed() {
        assert!(verifier(b"{}", IDENTITY, ISSUER).is_err());
        assert!(verifier(b"", IDENTITY, ISSUER).is_err());
    }
}
