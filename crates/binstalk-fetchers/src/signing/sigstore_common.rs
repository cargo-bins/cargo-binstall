//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::{
    env,
    error::Error,
    fs,
    io::Read,
    iter::successors,
    path::{Path, PathBuf},
    time::Duration,
};

use aws_lc_rs::digest;
use binstalk_downloader::remote;
use directories::ProjectDirs;
use sigstore_tuf::{FileStore, Repository, Updater, transport::FetchFuture};
use sigstore_verify::{
    VerificationPolicy, VerificationResult,
    trust_root::{SigstoreInstance, TRUSTED_ROOT_TARGET, TrustedRoot, TufConfig},
    types::{Bundle, Sha256Hash},
};
use tokio::{sync::OnceCell, task::spawn_blocking, time::timeout};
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
                match import(instance, &cache, &dir).await {
                    Ok(root) => {
                        debug!(
                            "Using the trusted root in the TUF cache in {}",
                            cache.display()
                        );
                        return Ok(root);
                    }
                    Err(err) => debug!(
                        "No up-to-date trusted root in the TUF cache in {}: {err}",
                        cache.display()
                    ),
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
        .filter(|dir| dir.join("timestamp.json").is_file())
        .collect()
}

/// The trusted root in `from`, a sigstore-go TUF cache, if it's up to date.
///
/// `from` is read as the TUF repository it was updated from, with `to`,
/// Binstall's cache, as the store: it's verified, and only then kept, as
/// an update from the network would be, and can't roll `to` back.
async fn import(instance: SigstoreInstance, from: &Path, to: &Path) -> Result<TrustedRoot, String> {
    let now = jiff::Timestamp::now();
    let mut updater = Updater::new(SigstoreGoCache(from.into()), instance.tuf_root())
        .map_err(|err| error_chain(&err))?
        .with_store(FileStore::new(to));
    updater
        .refresh(now)
        .await
        .map_err(|err| error_chain(&err))?;
    let json = updater
        .get_target(TRUSTED_ROOT_TARGET, now)
        .await
        .map_err(|err| error_chain(&err))?;
    let json = String::from_utf8(json).map_err(|err| err.to_string())?;
    TrustedRoot::from_json(&json).map_err(|err| error_chain(&err))
}

/// A TUF cache of sigstore-go, read as the TUF repository it was updated
/// from. It keeps only the newest version of each file, without the
/// version or hash prefixes of consistent snapshots.
///
/// Delegated roles and target paths with a `/` aren't found, as sigstore-go
/// escapes them: only `trusted_root.json` is needed here.
struct SigstoreGoCache(PathBuf);

/// The file `name` in `dir`, unless `name` would leave `dir`.
fn path(dir: &Path, name: &str) -> Option<PathBuf> {
    (!name.contains(['/', '\\']) && !name.starts_with('.')).then(|| dir.join(name))
}

/// The file at `path`, if it's a regular file of at most `max_length` bytes
/// and, with `root_version`, a TUF root of that version. It's read on the
/// blocking thread pool, after checking that it's a regular file: opening a
/// FIFO would block.
async fn read(
    path: Option<PathBuf>,
    max_length: u64,
    root_version: Option<u64>,
) -> sigstore_tuf::Result<Option<Vec<u8>>> {
    let Some(path) = path else {
        return Ok(None);
    };
    let read = move || {
        if !fs::metadata(&path).ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        fs::File::open(&path)
            .ok()?
            .take(max_length + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 <= max_length
            && root_version.is_none_or(|v| self::root_version(&bytes) == Some(v)))
        .then_some(bytes)
    };
    Ok(spawn_blocking(read).await.ok().flatten())
}

impl Repository for SigstoreGoCache {
    fn fetch_metadata<'a>(&'a self, name: &'a str, max_length: u64) -> FetchFuture<'a> {
        let (name, root_version) = match name.split_once('.') {
            // Only the newest root is kept.
            Some((version, "root.json")) => match version.parse() {
                Ok(version) => ("root.json", Some(version)),
                Err(_) => return Box::pin(read(None, max_length, None)),
            },
            Some((version, role)) if version.parse::<u64>().is_ok() => (role, None),
            _ => (name, None),
        };
        Box::pin(read(path(&self.0, name), max_length, root_version))
    }

    fn fetch_target<'a>(&'a self, path: &'a str, max_length: u64) -> FetchFuture<'a> {
        // `{hash}.{name}` with consistent snapshots, kept as `targets/{name}`.
        let name = path
            .split_once('.')
            .filter(|(hash, _)| hash.len() >= 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .map_or(path, |(_, name)| name);
        Box::pin(read(
            self::path(&self.0.join("targets"), name),
            max_length,
            None,
        ))
    }
}

/// The version of the TUF root `root`.
fn root_version(root: &[u8]) -> Option<u64> {
    serde_json::from_slice::<serde_json::Value>(root).ok()?["signed"]["version"].as_u64()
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

    fn cache(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    async fn fetch(cache: &SigstoreGoCache, name: &str) -> Option<Vec<u8>> {
        cache.fetch_metadata(name, 1024).await.unwrap()
    }

    /// sigstore-tuf asks for the names in a TUF repository, which a
    /// sigstore-go cache keeps without their prefixes.
    #[tokio::test]
    async fn sigstore_go_names() {
        let root = br#"{"signed": {"version": 17}}"#;
        let dir = cache(&[
            ("root.json", root),
            ("timestamp.json", b"t"),
            ("snapshot.json", b"s"),
            ("targets/trusted_root.json", b"r"),
        ]);
        let cache = SigstoreGoCache(dir.path().into());

        assert_eq!(fetch(&cache, "17.root.json").await.unwrap(), root);
        assert_eq!(fetch(&cache, "16.root.json").await, None);
        assert_eq!(fetch(&cache, "18.root.json").await, None);
        assert_eq!(fetch(&cache, "timestamp.json").await.unwrap(), b"t");
        assert_eq!(fetch(&cache, "860.snapshot.json").await.unwrap(), b"s");
        assert_eq!(fetch(&cache, "../timestamp.json").await, None);
        let hash = "a".repeat(64);
        for path in [
            format!("{hash}.trusted_root.json"),
            "trusted_root.json".into(),
        ] {
            let target = cache.fetch_target(&path, 1024).await.unwrap();
            assert_eq!(target.unwrap(), b"r");
        }
        // Too long.
        assert_eq!(
            cache.fetch_metadata("timestamp.json", 0).await.unwrap(),
            None
        );
    }

    /// Only regular files are read: opening a FIFO would block.
    #[cfg(unix)]
    #[tokio::test]
    async fn not_a_file() {
        let dir = cache(&[]);
        let status = std::process::Command::new("mkfifo")
            .arg(dir.path().join("snapshot.json"))
            .status()
            .unwrap();
        assert!(status.success());
        fs::create_dir(dir.path().join("targets.json")).unwrap();
        for name in ["snapshot.json", "targets.json"] {
            let path = path(dir.path(), name);
            assert_eq!(read(path, 1024, None).await.unwrap(), None);
        }
    }

    /// A cache that doesn't verify is not used, nothing of it is kept, and
    /// the cache of the other tool is left as it is.
    #[tokio::test]
    async fn unverified_cache() {
        let unsigned = br#"{"signed": {}, "signatures": []}"#;
        let from = cache(&[
            ("root.json", br#"{"signed": {"version": 17}}"#),
            ("timestamp.json", unsigned),
            ("snapshot.json", unsigned),
            ("targets.json", unsigned),
            ("targets/trusted_root.json", b"{}"),
        ]);
        let to = tempfile::tempdir().unwrap();
        let before = files(from.path());

        let instance = SigstoreInstance::PublicGood;
        assert!(import(instance, from.path(), to.path()).await.is_err());
        assert_eq!(files(from.path()), before);
        for name in ["timestamp.json", "snapshot.json", "targets.json", "targets"] {
            assert!(!to.path().join(name).exists());
        }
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
