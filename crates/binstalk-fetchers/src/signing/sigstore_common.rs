//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::{error::Error, iter::successors, path::PathBuf, time::Duration};

use aws_lc_rs::digest;
use binstalk_downloader::remote;
use directories::ProjectDirs;
use sigstore_verify::{
    VerificationPolicy, VerificationResult,
    trust_root::{SigstoreInstance, TrustedRoot, TufConfig},
    types::{Bundle, Sha256Hash},
};
use tokio::{sync::OnceCell, time::timeout};
use tracing::{debug, warn};

/// The only in-toto predicate accepted, as `gh attestation verify` does by
/// default: an SBOM, say, is about a file but doesn't vouch for it.
pub(super) const SLSA_PROVENANCE: &str = "https://slsa.dev/provenance/v1";

/// How long updating a trusted root may take: the client has no overall
/// timeout, and a slow mirror must not hang the install.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(10);

/// The trusted root `bundle` is verified against, loaded once per process
/// with the client of its first caller.
pub(super) async fn trusted_root(
    bundle: &Bundle,
    client: &remote::Client,
) -> Result<&'static TrustedRoot, String> {
    static PUBLIC_GOOD: OnceCell<TrustedRoot> = OnceCell::const_new();
    static GITHUB: OnceCell<TrustedRoot> = OnceCell::const_new();

    let instance = instance(bundle);
    let cell = match instance {
        SigstoreInstance::GitHub => &GITHUB,
        _ => &PUBLIC_GOOD,
    };
    cell.get_or_try_init(|| load(instance, client))
        .await
        .map_err(|err| format!("{instance:?} instance: {err}"))
}

/// The instance's trusted root, kept up to date with [TUF] in the cache
/// directory of Binstall:
///
/// 1. from the cache, if its metadata hasn't expired, without any request;
/// 2. else updated from the instance's TUF repository, through `client`;
/// 3. else the one embedded in Binstall, which goes stale.
///
/// The cache is verified against the TUF root embedded in Binstall each
/// time, so whoever can write it can't make Binstall trust anything else.
///
/// [TUF]: https://theupdateframework.io/
async fn load(
    instance: SigstoreInstance,
    client: &remote::Client,
) -> Result<TrustedRoot, sigstore_verify::trust_root::Error> {
    let tuf = TufConfig::for_instance(instance);
    let tuf = match cache_dir(instance) {
        Some(dir) => {
            match TrustedRoot::from_tuf(tuf.clone().with_cache_dir(dir.clone()).offline()).await {
                Ok(root) => return Ok(root),
                Err(err) => debug!(
                    "No up-to-date cached {instance:?} trusted root: {}",
                    error_chain(&err)
                ),
            }
            tuf.with_cache_dir(dir)
        }
        None => tuf.without_cache(),
    };
    let update = TrustedRoot::from_tuf(tuf.with_http_client(client.get_inner().clone()));
    let err = match timeout(UPDATE_TIMEOUT, update).await {
        Ok(Ok(root)) => return Ok(root),
        Ok(Err(err)) => error_chain(&err),
        Err(_) => format!("timed out after {} s", UPDATE_TIMEOUT.as_secs()),
    };
    warn!(
        "Failed to update the {instance:?} Sigstore trusted root, using the one built into Binstall: {err}"
    );
    TrustedRoot::from_embedded(instance)
}

/// The cache of the instance's TUF metadata, if it can be created: without
/// one, the trusted root is updated on every run.
fn cache_dir(instance: SigstoreInstance) -> Option<PathBuf> {
    let name = match instance {
        SigstoreInstance::GitHub => "github",
        _ => "public-good",
    };
    let dir = ProjectDirs::from("", "", "cargo-binstall")?
        .cache_dir()
        .join("sigstore-tuf")
        .join(name);
    std::fs::create_dir_all(&dir)
        .inspect_err(|err| debug!("Cannot create {}: {err}", dir.display()))
        .ok()?;
    Some(dir)
}

/// `err` and its sources, which have the URL and status of a failed request.
fn error_chain(err: &(dyn Error + 'static)) -> String {
    successors(Some(err), |&err| err.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// The instance `bundle` was made with. Bundles of Sigstore's public-good
/// instance always carry transparency log entries, GitHub's never do.
pub(super) fn instance(bundle: &Bundle) -> SigstoreInstance {
    if bundle.verification_material.tlog_entries.is_empty() {
        SigstoreInstance::GitHub
    } else {
        SigstoreInstance::PublicGood
    }
}

/// Verify `bundle` over `digest` with `policy` against `root`, from
/// [`trusted_root`], returning the Sigstore instance it was made with.
pub(super) fn verify_bundle(
    bundle: &Bundle,
    digest: &Sha256Hash,
    policy: VerificationPolicy,
    root: &TrustedRoot,
) -> Result<(SigstoreInstance, VerificationResult), String> {
    // GitHub's instance has neither a transparency log nor certificate
    // transparency: its bundles carry RFC 3161 timestamps instead, which are
    // still verified, as `gh attestation verify` does. Both roots are
    // trusted either way.
    let instance = instance(bundle);
    let policy = match instance {
        SigstoreInstance::GitHub => policy.skip_tlog_unsafe().skip_sct(),
        _ => policy,
    };
    sigstore_verify::verify(digest, bundle, &policy, root)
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
