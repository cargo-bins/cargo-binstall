//! [GitHub artifact attestations] of release assets.
//!
//! Two kinds are accepted, both of which must name the repository hosting
//! the release:
//!
//! - the release attestation GitHub makes for every asset of an
//!   [immutable release], which also names the release tag;
//! - provenance made by a GitHub Actions workflow of the repository, e.g.
//!   with [`actions/attest`].
//!
//! Bundles are verified against the trusted roots embedded in
//! `sigstore-trust-root`, so no request is made besides the one to list the
//! attestations.
//!
//! [GitHub artifact attestations]: https://docs.github.com/en/actions/concepts/security/artifact-attestations
//! [immutable release]: https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases
//! [`actions/attest`]: https://github.com/actions/attest

use std::sync::OnceLock;

use aws_lc_rs::digest;
use binstalk_downloader::download::DataVerifier;
use binstalk_git_repo_api::gh_api_client::{GhApiClient, GhApiError, GhRelease};
use bytes::Bytes;
use serde_json::Value;
use sigstore_verify::{
    SubjectAltName, VerificationPolicy, VerificationResult,
    trust_root::{SigstoreInstance, TrustedRoot},
    types::{Bundle, Sha256Hash, SignatureContent, Statement},
};
use tokio::time::sleep;
use tracing::{debug, error};

use crate::{FetchError, gh_api_rate_limit_wait};

/// OIDC issuer of the certificates GitHub Actions workflows sign with.
const ACTIONS_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Identity of the certificates GitHub signs release attestations with.
const RELEASES_IDENTITY: &str = "https://dotcom.releases.github.com";

const RELEASE_PREDICATE_PREFIX: &str = "https://in-toto.io/attestation/release/";

/// The only predicate accepted from GitHub Actions workflows, as
/// `gh attestation verify` does by default: not an SBOM, say.
const SLSA_PROVENANCE: &str = "https://slsa.dev/provenance/v1";

pub struct GithubAttestationsVerifier {
    release: GhRelease,
    digest: OnceLock<Sha256Hash>,
}

impl GithubAttestationsVerifier {
    pub fn new(release: GhRelease) -> Self {
        Self {
            release,
            digest: OnceLock::new(),
        }
    }

    pub fn data_verifier(&self) -> Box<dyn DataVerifier + '_> {
        Box::new(DigestRecorder {
            digest: &self.digest,
            context: Some(digest::Context::new(&digest::SHA256)),
        })
    }

    /// Verify the attestations of the downloaded data, returning what
    /// attested it.
    pub async fn verify(&self, gh_api_client: &GhApiClient) -> Result<String, FetchError> {
        let digest = self
            .digest
            .get()
            .expect("the data verifier must be validated before verify()");
        let repo = &self.release.repo;

        let bundles: Vec<Value> = loop {
            match gh_api_client.get_attestations(repo, &digest.to_hex()).await {
                Err(GhApiError::RateLimit { retry_after }) => {
                    match gh_api_rate_limit_wait(retry_after) {
                        Some(wait) => sleep(wait).await,
                        None => return Err(GhApiError::RateLimit { retry_after }.into()),
                    }
                }
                res => break res?,
            }
        };
        if bundles.is_empty() {
            error!(
                "{}/{} has no GitHub attestation for this package{}",
                repo.owner,
                repo.repo,
                if gh_api_client.has_gh_token() {
                    ""
                } else {
                    " (or is private: that needs a GitHub token)"
                }
            );
            return Err(FetchError::MissingSignature);
        }

        // Only reported if no bundle is accepted: a repository can have other
        // attestations of the package, an SBOM say, next to its provenance.
        let mut reasons = Vec::new();
        for bundle in bundles {
            match self.attested_by(bundle, digest) {
                Ok(attested_by) => return Ok(attested_by),
                Err(reason) => {
                    debug!("Rejected a GitHub attestation of the package: {reason}");
                    reasons.push(reason);
                }
            }
        }

        error!(
            "None of the {} GitHub attestations of the package is valid and made by {}/{}: {}",
            reasons.len(),
            repo.owner,
            repo.repo,
            reasons.join("; ")
        );
        Err(FetchError::InvalidSignature)
    }

    /// Verify `bundle` and check that it was made for this release.
    fn attested_by(&self, bundle: Value, digest: &Sha256Hash) -> Result<String, String> {
        let bundle: Bundle =
            serde_json::from_value(bundle).map_err(|err| format!("malformed bundle: {err}"))?;
        let (instance, result) = verify_bundle(&bundle, digest)?;
        // Both kinds are in-toto statements, which sigstore-verify checked
        // name the digest.
        let SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
            return Err("attestation has no in-toto statement".into());
        };
        let statement: Statement = serde_json::from_slice(envelope.payload.as_bytes())
            .map_err(|err| format!("malformed in-toto statement: {err}"))?;
        self.attester(
            instance,
            result.identity().map(SubjectAltName::as_str),
            result.issuer(),
            result
                .certificate()
                .and_then(|cert| cert.ci_claims.source_repository_uri.as_deref()),
            &statement,
        )
    }

    /// Who made the verified `statement`, if they may attest this release:
    /// GitHub itself for a release attestation, or a GitHub Actions workflow
    /// of the repository for SLSA provenance.
    fn attester(
        &self,
        instance: SigstoreInstance,
        identity: Option<&str>,
        issuer: Option<&str>,
        source_repository: Option<&str>,
        statement: &Statement,
    ) -> Result<String, String> {
        let GhRelease { repo, tag } = &self.release;
        let full_name = format!("{}/{}", repo.owner, repo.repo);
        let predicate_type = &statement.predicate_type;

        if instance == SigstoreInstance::GitHub && identity == Some(RELEASES_IDENTITY) {
            if !predicate_type.starts_with(RELEASE_PREDICATE_PREFIX) {
                return Err(format!(
                    "release attestation has unexpected predicate type {predicate_type:?}"
                ));
            }
            let attested_repo = statement.predicate["repository"]
                .as_str()
                .unwrap_or_default();
            let attested_tag = statement.predicate["tag"].as_str().unwrap_or_default();
            // Owner and repository names are case-insensitive on GitHub.
            if !attested_repo.eq_ignore_ascii_case(&full_name) || attested_tag != tag {
                return Err(format!(
                    "release attestation is for {attested_repo}@{attested_tag}, not {full_name}@{tag}"
                ));
            }
            return Ok(format!("GitHub release attestation of {full_name}@{tag}"));
        }

        if issuer == Some(ACTIONS_ISSUER) {
            let expected = format!("https://github.com/{full_name}");
            let source = source_repository.unwrap_or_default();
            if !source.eq_ignore_ascii_case(&expected) {
                return Err(format!(
                    "attestation was made for {source:?}, not {expected}"
                ));
            }
            if predicate_type != SLSA_PROVENANCE {
                return Err(format!(
                    "attestation by {expected} is a {predicate_type:?}, not SLSA provenance"
                ));
            }
            // The signing workflow, e.g. `https://github.com/o/r/.github/workflows/release.yml@refs/tags/v1`.
            let workflow = identity.unwrap_or(&expected);
            return Ok(format!("GitHub attestation by {workflow}"));
        }

        Err(format!(
            "attestation was signed by {}, issued by {}, neither GitHub releases nor GitHub Actions",
            identity.unwrap_or("an unknown identity"),
            issuer.unwrap_or("an unknown issuer"),
        ))
    }
}

/// Verify `bundle` over `digest`, returning the Sigstore instance it was
/// made with. Who signed it is left for the caller to check.
fn verify_bundle(
    bundle: &Bundle,
    digest: &Sha256Hash,
) -> Result<(SigstoreInstance, VerificationResult), String> {
    // Bundles of Sigstore's public-good instance always carry transparency
    // log entries, GitHub's never do: its instance has neither a transparency
    // log nor certificate transparency, and its bundles carry RFC 3161
    // timestamps instead, which are still verified, as
    // `gh attestation verify` does. Both roots are trusted either way.
    let (instance, policy) = if bundle.verification_material.tlog_entries.is_empty() {
        let policy = VerificationPolicy::any_identity()
            .skip_tlog_unsafe()
            .skip_sct();
        (SigstoreInstance::GitHub, policy)
    } else {
        (
            SigstoreInstance::PublicGood,
            VerificationPolicy::any_identity(),
        )
    };
    TrustedRoot::from_embedded(instance)
        .map_err(|err| err.to_string())
        .and_then(|root| {
            sigstore_verify::verify(digest, bundle, &policy, &root).map_err(|err| err.to_string())
        })
        .map(|result| (instance, result))
        .map_err(|err| format!("{instance:?} instance: {err}"))
}

struct DigestRecorder<'a> {
    digest: &'a OnceLock<Sha256Hash>,
    context: Option<digest::Context>,
}

impl DataVerifier for DigestRecorder<'_> {
    fn update(&mut self, data: &Bytes) {
        if let Some(context) = &mut self.context {
            context.update(data);
        }
    }

    /// The digest is checked by [`GithubAttestationsVerifier::verify`].
    fn validate(&mut self) -> bool {
        if let Some(context) = self.context.take() {
            let digest = context.finish().as_ref().try_into();
            let _ = self.digest.set(Sha256Hash::new(
                digest.expect("SHA-256 digests are 32 bytes"),
            ));
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use binstalk_git_repo_api::gh_api_client::GhRepo;

    use super::*;

    /// `GET /repos/cargo-bins/cargo-binstall/attestations/sha256:<digest>`
    /// of `cargo-binstall-x86_64-unknown-linux-musl.tgz` of v1.28.0: its
    /// immutable release attestation and its `actions/attest` provenance.
    const ATTESTATIONS: &str = include_str!("../../tests/github-attestations/v1.28.0.json");
    const DIGEST: &str = "dad3d904258f50b0cc5ac34e6a6e8cefbada8bf65ab3da063faa1d6b534ad28a";

    fn bundles() -> Vec<Value> {
        let response: Value = serde_json::from_str(ATTESTATIONS).unwrap();
        response["attestations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|attestation| attestation["bundle"].clone())
            .collect()
    }

    fn verifier(owner: &str, repo: &str, tag: &str) -> GithubAttestationsVerifier {
        GithubAttestationsVerifier::new(GhRelease {
            repo: GhRepo {
                owner: owner.into(),
                repo: repo.into(),
            },
            tag: tag.into(),
        })
    }

    fn digest() -> Sha256Hash {
        Sha256Hash::from_hex(DIGEST).unwrap()
    }

    #[test]
    fn release_attestation() {
        let [release, _] = bundles().try_into().unwrap();
        assert_eq!(
            verifier("cargo-bins", "Cargo-Binstall", "v1.28.0")
                .attested_by(release, &digest())
                .unwrap(),
            "GitHub release attestation of cargo-bins/Cargo-Binstall@v1.28.0"
        );
    }

    #[test]
    fn provenance() {
        let [_, provenance] = bundles().try_into().unwrap();
        assert_eq!(
            verifier("cargo-bins", "cargo-binstall", "v1.28.0")
                .attested_by(provenance, &digest())
                .unwrap(),
            "GitHub attestation by https://github.com/cargo-bins/cargo-binstall/.github/workflows/release-cli.yml@refs/heads/main"
        );
    }

    #[test]
    fn other_repo() {
        for bundle in bundles() {
            verifier("cargo-bins", "cargo-quickinstall", "v1.28.0")
                .attested_by(bundle, &digest())
                .unwrap_err();
        }
    }

    #[test]
    fn other_tag() {
        let [release, _] = bundles().try_into().unwrap();
        verifier("cargo-bins", "cargo-binstall", "v1.27.0")
            .attested_by(release, &digest())
            .unwrap_err();
    }

    /// Only SLSA provenance is accepted from a workflow of the repository.
    #[test]
    fn provenance_predicate_type() {
        let statement = |predicate_type: &str| -> Statement {
            serde_json::from_value(serde_json::json!({
                "_type": "https://in-toto.io/Statement/v1",
                "subject": [{"name": "x", "digest": {"sha256": DIGEST}}],
                "predicateType": predicate_type,
            }))
            .unwrap()
        };
        let attester = |predicate_type| {
            verifier("cargo-bins", "cargo-binstall", "v1.28.0").attester(
                SigstoreInstance::PublicGood,
                Some("https://github.com/cargo-bins/cargo-binstall/.github/workflows/release-cli.yml@refs/heads/main"),
                Some(ACTIONS_ISSUER),
                Some("https://github.com/cargo-bins/cargo-binstall"),
                &statement(predicate_type),
            )
        };
        attester(SLSA_PROVENANCE).unwrap();
        attester("https://spdx.dev/Document/v2.3").unwrap_err();
        attester("https://in-toto.io/attestation/release/v0.2").unwrap_err();
    }

    /// A bundle can't pick the weaker policy of the other instance: the
    /// embedded roots share no CA or timestamp authority.
    #[test]
    fn instance_swap() {
        let [mut release, mut provenance] = bundles().try_into().unwrap();
        let tlog = std::mem::replace(
            &mut provenance["verificationMaterial"]["tlogEntries"],
            serde_json::json!([]),
        );
        release["verificationMaterial"]["tlogEntries"] = tlog;
        for (bundle, instance) in [(release, "PublicGood"), (provenance, "GitHub")] {
            let err = verifier("cargo-bins", "cargo-binstall", "v1.28.0")
                .attested_by(bundle, &digest())
                .unwrap_err();
            assert!(err.starts_with(&format!("{instance} instance: ")), "{err}");
        }
    }

    #[test]
    fn other_digest() {
        let digest = Sha256Hash::new([0; 32]);
        for bundle in bundles() {
            verifier("cargo-bins", "cargo-binstall", "v1.28.0")
                .attested_by(bundle, &digest)
                .unwrap_err();
        }
    }
}
