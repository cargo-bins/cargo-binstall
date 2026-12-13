//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use aws_lc_rs::digest;
use sigstore_verify::{
    VerificationPolicy, VerificationResult,
    trust_root::{SigstoreInstance, TrustedRoot},
    types::{Bundle, Sha256Hash},
};

/// The only in-toto predicate accepted, as `gh attestation verify` does by
/// default: an SBOM, say, is about a file but doesn't vouch for it.
pub(super) const SLSA_PROVENANCE: &str = "https://slsa.dev/provenance/v1";

/// Verify `bundle` over `digest` with `policy`, returning the Sigstore
/// instance it was made with.
pub(super) fn verify_bundle(
    bundle: &Bundle,
    digest: &Sha256Hash,
    policy: VerificationPolicy,
) -> Result<(SigstoreInstance, VerificationResult), String> {
    // Bundles of Sigstore's public-good instance always carry transparency
    // log entries, GitHub's never do: its instance has neither a transparency
    // log nor certificate transparency, and its bundles carry RFC 3161
    // timestamps instead, which are still verified, as
    // `gh attestation verify` does. Both roots are trusted either way.
    let (instance, policy) = if bundle.verification_material.tlog_entries.is_empty() {
        let policy = policy.skip_tlog_unsafe().skip_sct();
        (SigstoreInstance::GitHub, policy)
    } else {
        (SigstoreInstance::PublicGood, policy)
    };
    TrustedRoot::from_embedded(instance)
        .map_err(|err| err.to_string())
        .and_then(|root| {
            sigstore_verify::verify(digest, bundle, &policy, &root).map_err(|err| err.to_string())
        })
        .map(|result| (instance, result))
        .map_err(|err| format!("{instance:?} instance: {err}"))
}

pub(super) fn sha256(context: digest::Context) -> Sha256Hash {
    let digest = context.finish();
    Sha256Hash::new(
        digest
            .as_ref()
            .try_into()
            .expect("SHA-256 digests are 32 bytes"),
    )
}
