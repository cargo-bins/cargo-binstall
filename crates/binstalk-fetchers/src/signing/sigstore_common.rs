//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::{
    env,
    error::Error,
    fs, io,
    iter::successors,
    path::{Path, PathBuf},
    time::Duration,
};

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
/// 2. else from the cache of cosign or `gh attestation`, if theirs hasn't
///    expired, also without any request, then kept in Binstall's cache;
/// 3. else updated from the instance's TUF repository, through `client`;
/// 4. else the one embedded in Binstall, which goes stale.
///
/// Every cache is verified against the TUF root embedded in Binstall each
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
            for cache in sigstore_go_caches(instance) {
                if let Some(root) = import(&tuf, &cache, &dir).await {
                    return Ok(root);
                }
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

/// The metadata files of a TUF cache, besides its roots: sigstore-go, which
/// cosign and `gh` use, names them as sigstore-tuf does.
const METADATA: [&str; 4] = [
    "timestamp.json",
    "snapshot.json",
    "targets.json",
    "targets/trusted_root.json",
];

/// The TUF caches of the instance that cosign and `gh attestation` keep,
/// with sigstore-go: cosign only uses the public-good instance.
fn sigstore_go_caches(instance: SigstoreInstance) -> Vec<PathBuf> {
    let mirror = match instance {
        SigstoreInstance::GitHub => "tuf-repo.github.com",
        SigstoreInstance::PublicGood => "tuf-repo-cdn.sigstore.dev",
        _ => return Vec::new(),
    };
    let var = |name| env::var_os(name).filter(|value| !value.is_empty());
    let home = env::home_dir();
    // go-gh's `config.CacheDir()`.
    let gh = var("XDG_CACHE_HOME")
        .map(|dir| PathBuf::from(dir).join("gh"))
        .or_else(|| {
            var("LOCALAPPDATA")
                .filter(|_| cfg!(windows))
                .map(|dir| PathBuf::from(dir).join("GitHub CLI"))
        })
        .or_else(|| Some(home.as_ref()?.join(".cache").join("gh")))
        .map(|dir| dir.join(".sigstore").join("root"));
    let cosign = matches!(instance, SigstoreInstance::PublicGood)
        .then(|| {
            var("TUF_ROOT")
                .map(PathBuf::from)
                .or_else(|| Some(home?.join(".sigstore").join("root")))
        })
        .flatten();

    [gh, cosign]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(mirror))
        .filter(|dir| dir.join(METADATA[0]).is_file())
        .collect()
}

/// The trusted root in `from`, a sigstore-go TUF cache, if it verifies and
/// hasn't expired, after which it's also kept in `to`, Binstall's cache.
///
/// It's verified in a copy, as verifying writes to the cache: theirs stays
/// as it is. The copy starts with Binstall's roots, plus theirs, which
/// verifies only if it's signed by the newest of those (sigstore-go keeps no
/// older roots).
async fn import(tuf: &TufConfig, from: &Path, to: &Path) -> Option<TrustedRoot> {
    let copy = async || -> io::Result<_> {
        let tmp = tempfile::Builder::new()
            .prefix(".import")
            .tempdir_in(to.parent().unwrap_or(to))?;
        copy_files(to, tmp.path(), roots(to)?)?;
        if let Some(name) = root_name(&from.join("root.json")) {
            fs::create_dir_all(tmp.path().join("root_history"))?;
            fs::copy(from.join("root.json"), tmp.path().join(name))?;
        }
        copy_files(from, tmp.path(), METADATA.map(Into::into))?;
        Ok(tmp)
    };
    let tmp = copy()
        .await
        .inspect_err(|err| debug!("Cannot copy the TUF cache in {}: {err}", from.display()))
        .ok()?;
    let root = TrustedRoot::from_tuf(tuf.clone().with_cache_dir(tmp.path().into()).offline())
        .await
        .inspect_err(|err| {
            debug!(
                "No up-to-date trusted root in the TUF cache in {}: {}",
                from.display(),
                error_chain(err)
            )
        })
        .ok()?;
    debug!("Using the trusted root in the TUF cache in {}", from.display());

    let mut names = roots(tmp.path()).unwrap_or_default();
    names.push("root.json".into());
    names.extend(METADATA.map(Into::into));
    if let Err(err) = copy_files(tmp.path(), to, names) {
        debug!("Cannot keep the trusted root in {}: {err}", to.display());
    }
    Some(root)
}

/// The versioned roots in the TUF cache `dir`.
fn roots(dir: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(dir.join("root_history")) {
        Ok(entries) => entries
            .map(|entry| Ok(Path::new("root_history").join(entry?.file_name())))
            .collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

/// Where sigstore-tuf keeps the TUF root `path` among its versioned roots.
fn root_name(path: &Path) -> Option<String> {
    let root: serde_json::Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    let version = root["signed"]["version"].as_u64()?;
    Some(format!("root_history/{version}.root.json"))
}

/// Copies the files `names` from `from` to `to`.
fn copy_files(
    from: &Path,
    to: &Path,
    names: impl IntoIterator<Item = PathBuf>,
) -> io::Result<()> {
    for name in names {
        let dst = to.join(&name);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(from.join(&name), dst)?;
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("root.json");
        fs::write(&path, r#"{"signed": {"version": 16}}"#).unwrap();
        assert_eq!(root_name(&path).unwrap(), "root_history/16.root.json");
        fs::write(&path, "{}").unwrap();
        assert_eq!(root_name(&path), None);
    }

    /// A cache that doesn't verify is neither used nor kept, and the cache of
    /// the other tool is left as it is.
    #[tokio::test]
    async fn unverified_cache() {
        let home = tempfile::tempdir().unwrap();
        let from = home.path().join("theirs");
        let to = home.path().join("cache").join("public-good");
        fs::create_dir_all(from.join("targets")).unwrap();
        fs::create_dir_all(&to).unwrap();
        fs::write(from.join("root.json"), r#"{"signed": {"version": 17}}"#).unwrap();
        for name in METADATA {
            fs::write(from.join(name), r#"{"signed": {}, "signatures": []}"#).unwrap();
        }
        let before = files(&from);

        let tuf = TufConfig::for_instance(SigstoreInstance::PublicGood);
        assert!(import(&tuf, &from, &to).await.is_none());
        assert_eq!(files(&from), before);
        assert!(files(&to).is_empty());
        // No copy left behind.
        assert_eq!(fs::read_dir(to.parent().unwrap()).unwrap().count(), 1);
    }

    /// The files under `dir`, with their content.
    fn files(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files.extend(self::files(&path));
            } else {
                files.push((path.clone(), fs::read(&path).unwrap()));
            }
        }
        files.sort();
        files
    }
}
