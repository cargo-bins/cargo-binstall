//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::sync::LazyLock;

use aws_lc_rs::digest;
use sigstore_verify::{
    VerificationPolicy, VerificationResult, Verifier,
    trust_root::{SigstoreInstance, TrustedRoot},
    types::{Bundle, Sha256Hash},
};
use tracing::debug;

/// Verify `bundle` over `digest` with the trusted roots of Sigstore's
/// public-good instance and of GitHub's, returning the instance it verifies
/// with. Who signed it is left for the caller to check.
pub(super) fn verify_bundle(
    bundle: &Bundle,
    digest: &Sha256Hash,
) -> Result<(SigstoreInstance, VerificationResult), String> {
    let mut errors = Vec::new();
    for instance in [SigstoreInstance::PublicGood, SigstoreInstance::GitHub] {
        let (verifier, policy) = verifier(instance)?;
        match verifier.verify(digest, bundle, policy) {
            Ok(result) => return Ok((instance, result)),
            Err(err) => {
                debug!(?instance, "bundle does not verify: {err}");
                errors.push(format!("{instance:?} instance: {err}"));
            }
        }
    }
    Err(errors.join("; "))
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

/// The verifier and policy for bundles of `instance`, built once.
fn verifier(instance: SigstoreInstance) -> Result<&'static (Verifier, VerificationPolicy), String> {
    static PUBLIC_GOOD: LazyLock<Result<(Verifier, VerificationPolicy), String>> =
        LazyLock::new(|| {
            // Who signed is checked by the callers.
            build(
                SigstoreInstance::PublicGood,
                VerificationPolicy::any_identity(),
            )
        });
    static GITHUB: LazyLock<Result<(Verifier, VerificationPolicy), String>> = LazyLock::new(|| {
        // GitHub's instance has neither a transparency log nor certificate
        // transparency: its bundles carry RFC 3161 timestamps instead, which
        // are still verified, as `gh attestation verify` does.
        build(
            SigstoreInstance::GitHub,
            VerificationPolicy::any_identity()
                .skip_tlog_unsafe()
                .skip_sct(),
        )
    });

    fn build(
        instance: SigstoreInstance,
        policy: VerificationPolicy,
    ) -> Result<(Verifier, VerificationPolicy), String> {
        TrustedRoot::from_embedded(instance)
            .map_err(|err| err.to_string())
            .and_then(|root| Verifier::new(&root).map_err(|err| err.to_string()))
            .map(|verifier| (verifier, policy))
            .map_err(|err| format!("failed to load the {instance:?} trusted root: {err}"))
    }

    match instance {
        SigstoreInstance::GitHub => &*GITHUB,
        _ => &*PUBLIC_GOOD,
    }
    .as_ref()
    .map_err(Clone::clone)
}
