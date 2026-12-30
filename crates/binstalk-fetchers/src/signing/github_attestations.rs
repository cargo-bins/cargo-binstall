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
//! Bundles are verified against the [`TrustedRoots`].
//!
//! [GitHub artifact attestations]: https://docs.github.com/en/actions/concepts/security/artifact-attestations
//! [immutable release]: https://docs.github.com/en/code-security/supply-chain-security/understanding-your-software-supply-chain/immutable-releases
//! [`actions/attest`]: https://github.com/actions/attest

use std::{sync::Arc, time::Duration};

use aws_lc_rs::digest;
use binstalk_git_repo_api::gh_api_client::{Attestation, GhApiClient, GhRelease};
use serde_json::value::RawValue;
use sigstore_verify::{
    SubjectAltName, VerificationPolicy,
    trust_root::{SigstoreInstance, TrustedRoot},
    types::{Bundle, Sha256Hash, SignatureContent, Statement},
};
use tokio::time::{Instant, error::Elapsed, timeout_at};
use tracing::{debug, error, info, warn};

use super::{
    Verified,
    hashing::Hashing,
    sigstore_common::{SLSA_PROVENANCE, TrustedRoots, sha256, verify_bundle},
};
use binstalk_types::errors::{FrameExt, Result};

/// OIDC issuer of the certificates GitHub Actions workflows sign with.
const ACTIONS_ISSUER: &str = "https://token.actions.githubusercontent.com";

/// Identity of the certificates GitHub signs release attestations with.
const RELEASES_IDENTITY: &str = "https://dotcom.releases.github.com";

const RELEASE_PREDICATE_PREFIX: &str = "https://in-toto.io/attestation/release/";

/// How long looking up a package's attestations may take if they aren't
/// required, retries and waiting out rate limits included.
const OPTIONAL_LOOKUP_TIMEOUT: Duration = Duration::from_secs(10);

pub struct GithubAttestationsVerifier {
    release: GhRelease,
    is_repo_private: bool,
    gh_api_client: GhApiClient,
    roots: Arc<TrustedRoots>,
    /// Whether the package must have an attestation. If not, it is only
    /// checked if it has any.
    required: bool,
    /// The file the attestation must name, if any.
    file_name: Option<String>,
}

/// Parse `bundle` from bytes, as `sigstore` does: one copy of the parser.
fn parse_bundle(bundle: &RawValue) -> Result<Bundle, String> {
    serde_json::from_slice(bundle.get().as_bytes())
        .map_err(|err| format!("malformed bundle: {err}"))
}

/// What `lookup` returns, or an error if that takes until after `deadline`.
async fn before<T>(
    deadline: Option<Instant>,
    lookup: impl Future<Output = Result<T>>,
) -> Result<T> {
    match deadline {
        Some(deadline) => timeout_at(deadline, lookup).await?,
        None => lookup.await,
    }
}

impl GithubAttestationsVerifier {
    pub fn new(
        release: GhRelease,
        is_repo_private: bool,
        gh_api_client: &GhApiClient,
        roots: Arc<TrustedRoots>,
        required: bool,
        file_name: Option<String>,
    ) -> Self {
        Self {
            release,
            is_repo_private,
            gh_api_client: gh_api_client.clone(),
            roots,
            required,
            file_name,
        }
    }

    pub fn data_verifier(&self) -> GithubAttestationsDataVerifier<'_> {
        Hashing::new(self, &digest::SHA256)
    }

    /// Verify the attestations of the data with `digest`, returning what
    /// attested it, or `None` if none is required and it has none.
    async fn verify(&self, digest: &Sha256Hash) -> Result<Option<String>> {
        let gh_api_client = &self.gh_api_client;
        // The fetcher's own client: GhApiClient is built from it.
        let client = gh_api_client.remote_client();
        let repo = &self.release.repo;

        let deadline = (!self.required).then(|| Instant::now() + OPTIONAL_LOOKUP_TIMEOUT);

        let attestations = before(
            deadline,
            gh_api_client.get_attestations::<Box<RawValue>>(
                repo,
                &digest.to_hex(),
                self.is_repo_private,
            ),
        )
        .await;
        let mut attestations = match attestations {
            Ok(attestations) => attestations,
            Err(err) if !self.required => {
                info!(
                    "Failed to look up the GitHub attestations of the package, so only its signature is checked: {}",
                    err.display_chain()
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        };
        if attestations.is_empty() {
            if !self.required {
                debug!(
                    "{}/{} has no GitHub attestation for this package",
                    repo.owner, repo.repo
                );
                return Ok(None);
            }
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
            return Err(crate::missing_signature());
        }

        // Only reported if no bundle is accepted: a repository can have other
        // attestations of the package, an SBOM say, next to its provenance.
        let mut reasons = Vec::new();
        let mut is_any_unavailable = false;
        // The ones that take another request last, as they may not be needed.
        attestations.sort_by_key(|attestation| attestation.bundle.is_none());
        for Attestation { bundle, bundle_url } in attestations {
            let attested_by = async {
                let bundle = match bundle {
                    Some(bundle) => bundle,
                    None => before(
                        deadline,
                        gh_api_client.get_attestation_bundle(&bundle_url.unwrap_or_default()),
                    )
                    .await
                    .map_err(|err| {
                        // Not if it was got but is malformed, or broke off partway.
                        is_any_unavailable |=
                            client.error_kind(&err).is_some() || err.contains::<Elapsed>();
                        err.display_chain().to_string()
                    })?,
                };
                let bundle = parse_bundle(&bundle)?;
                let root = self.roots.get(&bundle, client.clone()).await?;
                self.attested_by(&bundle, digest, &root)
            };
            match attested_by.await {
                Ok(attested_by) => return Ok(Some(attested_by)),
                Err(reason) => {
                    debug!("Rejected a GitHub attestation of the package: {reason}");
                    reasons.push(reason);
                }
            }
        }
        let count = reasons.len();
        let reasons = reasons.join("; ");

        if is_any_unavailable && !self.required {
            warn!(
                "None of the {count} GitHub attestations of the package verifies, but some couldn't be downloaded, so only its signature is checked: {reasons}"
            );
            return Ok(None);
        }

        Err(crate::invalid_signature(&format_args!(
            "None of the {count} GitHub attestations of the package is valid and made by {}/{}: {reasons}",
            repo.owner, repo.repo,
        )))
    }

    /// Verify `bundle` against `root` and check that it was made for this
    /// release.
    fn attested_by(
        &self,
        bundle: &Bundle,
        digest: &Sha256Hash,
        root: &TrustedRoot,
    ) -> Result<String, String> {
        // Who signed it is checked by `attester`.
        let (instance, result) =
            verify_bundle(bundle, digest, VerificationPolicy::any_identity(), root)?;
        // Both kinds are in-toto statements, which sigstore-verify checked
        // name the digest.
        let SignatureContent::DsseEnvelope(envelope) = &bundle.content else {
            return Err("attestation has no in-toto statement".into());
        };
        let statement: Statement = serde_json::from_slice(envelope.payload.as_bytes())
            .map_err(|err| format!("malformed in-toto statement: {err}"))?;
        self.check_file_name(digest, &statement)?;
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

    fn check_file_name(&self, digest: &Sha256Hash, statement: &Statement) -> Result<(), String> {
        let Some(file_name) = &self.file_name else {
            return Ok(());
        };
        statement
            .subject
            .iter()
            .any(|file| file.name == *file_name && file.digest.sha256 == Some(*digest))
            .then_some(())
            .ok_or_else(|| format!("attestation is for a different file than {file_name}"))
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

pub type GithubAttestationsDataVerifier<'a> = Hashing<'a, GithubAttestationsVerifier>;

impl GithubAttestationsDataVerifier<'_> {
    /// Look up the attestations of the data and verify them.
    /// `None` if none is required and the package has none.
    pub async fn finish(self) -> Result<Option<Verified>> {
        let (verifier, digest) = self.into_parts();
        let attested_by = verifier.verify(&sha256(digest)).await?;
        Ok(attested_by.map(|info| Verified {
            info,
            // Keyless: the signer picks no key to warn about.
            weak_key: None,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        num::{NonZeroU16, NonZeroU64},
    };

    use binstalk_downloader::{fake_remote::FakeRemote, remote::Client};
    use binstalk_git_repo_api::gh_api_client::GhRepo;

    use serde_json::Value;

    use super::{super::sigstore_common::instance, *};

    /// `GET /repos/cargo-bins/cargo-binstall/attestations/sha256:<digest>`
    /// of `cargo-binstall-x86_64-unknown-linux-musl.tgz` of v1.28.0: its
    /// immutable release attestation and its `actions/attest` provenance.
    const ATTESTATIONS: &str = include_str!("../../tests/github-attestations/v1.28.0.json");
    const DIGEST: &str = "dad3d904258f50b0cc5ac34e6a6e8cefbada8bf65ab3da063faa1d6b534ad28a";

    /// The bundles of [`ATTESTATIONS`], raw as `get_attestations` returns
    /// them.
    fn bundles() -> Vec<Box<RawValue>> {
        type Object = HashMap<String, Box<RawValue>>;
        let mut response: Object = serde_json::from_str(ATTESTATIONS).unwrap();
        let attestations: Vec<Object> =
            serde_json::from_str(response.remove("attestations").unwrap().get()).unwrap();
        attestations
            .into_iter()
            .map(|mut attestation| attestation.remove("bundle").unwrap())
            .collect()
    }

    fn verifier(owner: &str, repo: &str, tag: &str) -> GithubAttestationsVerifier {
        // Never used: the tests check bundles without looking them up.
        let client = Client::new(
            "binstall-test",
            None,
            false,
            Default::default(),
            NonZeroU16::new(1).unwrap(),
            NonZeroU64::new(1).unwrap(),
            [],
        )
        .unwrap();
        GithubAttestationsVerifier::new(
            GhRelease {
                repo: GhRepo {
                    owner: owner.into(),
                    repo: repo.into(),
                },
                tag: tag.into(),
            },
            false,
            &GhApiClient::new(Arc::new(client), None),
            Default::default(),
            true,
            None,
        )
    }

    fn digest() -> Sha256Hash {
        Sha256Hash::from_hex(DIGEST).unwrap()
    }

    /// [`GithubAttestationsVerifier::attested_by`], with the trusted root
    /// embedded in Binstall.
    fn attested_by(
        verifier: GithubAttestationsVerifier,
        bundle: Box<RawValue>,
    ) -> Result<String, String> {
        let bundle = parse_bundle(&bundle).unwrap();
        let root = TrustedRoot::from_embedded(instance(&bundle)).unwrap();
        verifier.attested_by(&bundle, &digest(), &root)
    }

    /// A bundle that is only at its url is got from there if no other one is
    /// accepted.
    #[tokio::test]
    async fn linked_bundles() {
        const URL: &str = "https://example.com/bundle.json.sn";
        let [release, provenance] = bundles().try_into().unwrap();
        let inline = |bundle: &RawValue| format!(r#"{{"bundle":{bundle}}}"#);
        let linked = format!(r#"{{"bundle":null,"bundle_url":"{URL}"}}"#);
        let sbom = inline(&RawValue::from_string("{}".into()).unwrap());
        let provenance = snap::raw::Encoder::new()
            .compress_vec(provenance.get().as_bytes())
            .unwrap();

        let malformed = b"{}".to_vec();

        let release = inline(&release);
        // Whether it is accepted, or `None` if it isn't checked, then whether `URL` is asked.
        for (attestations, at_url, required, expected, is_asked) in [
            ([&linked, &release], None, true, Some(true), false),
            ([&linked, &sbom], Some(&provenance), true, Some(true), true),
            ([&linked, &sbom], None, true, Some(false), true),
            ([&linked, &sbom], None, false, None, true),
            ([&linked, &sbom], Some(&malformed), false, Some(false), true),
            ([&sbom, &sbom], None, false, Some(false), false),
        ] {
            let mut remote = FakeRemote::default().content(
                format!("https://api.github.com/repos/cargo-bins/cargo-binstall/attestations/sha256:{DIGEST}"),
                format!(r#"{{"attestations":[{},{}]}}"#, attestations[0], attestations[1]),
            );
            if let Some(content) = at_url {
                remote = remote.content(URL, content.clone());
            }
            let remote = Arc::new(remote);
            let verifier = GithubAttestationsVerifier {
                gh_api_client: GhApiClient::new(remote.clone(), None),
                required,
                ..verifier("cargo-bins", "cargo-binstall", "v1.28.0")
            };

            let accepted = match verifier.verify(&digest()).await {
                Ok(attested_by) => attested_by.map(|_| true),
                Err(_) => Some(false),
            };
            assert_eq!(accepted, expected);
            assert_eq!(remote.requests().iter().any(|url| url == URL), is_asked);
        }
    }

    #[test]
    fn file_name() {
        let statement: Statement = serde_json::from_value(serde_json::json!({
            "_type": "https://in-toto.io/Statement/v1",
            "subject": [
                {"name": "x.tgz", "digest": {"sha256": DIGEST}},
                {"name": "y.tgz", "digest": {"sha256": "00".repeat(32)}},
            ],
            "predicateType": SLSA_PROVENANCE,
        }))
        .unwrap();
        for (file_name, is_accepted) in [
            (None, true),
            (Some("x.tgz"), true),
            (Some("y.tgz"), false),
            (Some("z.tgz"), false),
        ] {
            let verifier = GithubAttestationsVerifier {
                file_name: file_name.map(Into::into),
                ..verifier("cargo-bins", "cargo-quickinstall", "x")
            };
            let res = verifier.check_file_name(&digest(), &statement);
            assert_eq!(res.is_ok(), is_accepted, "{file_name:?}");
        }
    }

    /// The name is checked with everything else.
    #[test]
    fn other_file_name() {
        for bundle in bundles() {
            let verifier = GithubAttestationsVerifier {
                file_name: Some("x.tgz".into()),
                ..verifier("cargo-bins", "cargo-binstall", "v1.28.0")
            };
            let err = attested_by(verifier, bundle).unwrap_err();
            assert!(err.contains("different file"), "{err}");
        }
    }

    #[test]
    fn release_attestation() {
        let [release, _] = bundles().try_into().unwrap();
        assert_eq!(
            attested_by(verifier("cargo-bins", "Cargo-Binstall", "v1.28.0"), release).unwrap(),
            "GitHub release attestation of cargo-bins/Cargo-Binstall@v1.28.0"
        );
    }

    #[test]
    fn provenance() {
        let [_, provenance] = bundles().try_into().unwrap();
        assert_eq!(
            attested_by(
                verifier("cargo-bins", "cargo-binstall", "v1.28.0"),
                provenance
            )
            .unwrap(),
            "GitHub attestation by https://github.com/cargo-bins/cargo-binstall/.github/workflows/release-cli.yml@refs/heads/main"
        );
    }

    #[test]
    fn other_repo() {
        for bundle in bundles() {
            attested_by(
                verifier("cargo-bins", "cargo-quickinstall", "v1.28.0"),
                bundle,
            )
            .unwrap_err();
        }
    }

    #[test]
    fn other_tag() {
        let [release, _] = bundles().try_into().unwrap();
        attested_by(verifier("cargo-bins", "cargo-binstall", "v1.27.0"), release).unwrap_err();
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
        let [mut release, mut provenance] = bundles()
            .iter()
            .map(|bundle| serde_json::from_str::<Value>(bundle.get()).unwrap())
            .collect::<Vec<_>>()
            .try_into()
            .unwrap();
        let tlog = std::mem::replace(
            &mut provenance["verificationMaterial"]["tlogEntries"],
            serde_json::json!([]),
        );
        release["verificationMaterial"]["tlogEntries"] = tlog;
        for (bundle, instance) in [(release, "PublicGood"), (provenance, "GitHub")] {
            let bundle = RawValue::from_string(bundle.to_string()).unwrap();
            let err = attested_by(verifier("cargo-bins", "cargo-binstall", "v1.28.0"), bundle)
                .unwrap_err();
            assert!(err.starts_with(&format!("{instance} instance: ")), "{err}");
        }
    }

    #[test]
    fn other_digest() {
        let digest = Sha256Hash::new([0; 32]);
        for bundle in bundles() {
            let bundle = parse_bundle(&bundle).unwrap();
            let root = TrustedRoot::from_embedded(instance(&bundle)).unwrap();
            verifier("cargo-bins", "cargo-binstall", "v1.28.0")
                .attested_by(&bundle, &digest, &root)
                .unwrap_err();
        }
    }
}
