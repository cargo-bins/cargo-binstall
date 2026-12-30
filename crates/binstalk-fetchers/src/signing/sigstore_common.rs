//! What verifying [Sigstore] bundles of keyless signatures and of GitHub
//! artifact attestations have in common.
//!
//! [Sigstore]: https://www.sigstore.dev/

use std::{
    env,
    error::Error,
    io::{self, Read, Write},
    iter::successors,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use aws_lc_rs::digest;
use binstalk_types::{
    downloader::{ErrorKind, Remote, Url},
    errors::{FrameExt, Result, ResultExt},
    fs::{Fs, WriteDir},
};
use futures_util::TryFutureExt;
use sigstore_tuf::{MetadataStore, Repository, StoreRepository, Updater, transport::FetchFuture};
use sigstore_verify::{
    VerificationPolicy, VerificationResult,
    trust_root::{SigstoreInstance, TRUSTED_ROOT_TARGET, TrustedRoot},
    types::{Bundle, Sha256Hash, Statement},
};
use tokio::{sync::OnceCell, task::spawn_blocking, time::timeout};
use tracing::{debug, warn};

use super::is_name_of;

/// The only in-toto predicate accepted, as `gh attestation verify` does by
/// default: an SBOM, say, is about a file but doesn't vouch for it.
pub(super) const SLSA_PROVENANCE: &str = "https://slsa.dev/provenance/v1";

/// How long updating a trusted root may take, retries included: the client has
/// no overall timeout, and a slow mirror must not hang the install.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(10);

/// The trusted roots of Sigstore, each loaded once, with the client of its first caller.
#[derive(Default)]
pub(crate) struct TrustedRoots {
    /// Without one, they are updated on every run.
    cache: Option<TufCache>,
    public_good: OnceCell<Arc<TrustedRoot>>,
    github: OnceCell<Arc<TrustedRoot>>,
}

impl TrustedRoots {
    /// Kept up to date in `dir`.
    pub(crate) fn cached_in(fs: Arc<dyn Fs>, dir: Arc<dyn WriteDir>) -> Self {
        Self {
            cache: Some(TufCache {
                path: dir.path().to_owned(),
                fs,
                dir,
            }),
            ..Self::default()
        }
    }

    /// The one `bundle` is verified against.
    pub(super) async fn get(
        &self,
        bundle: &Bundle,
        client: Arc<dyn Remote>,
    ) -> Result<Arc<TrustedRoot>, String> {
        let instance = instance(bundle);
        let cell = match instance {
            SigstoreInstance::GitHub => &self.github,
            _ => &self.public_good,
        };
        cell.get_or_try_init(|| load(instance, client, self.cache.as_ref()).map_ok(Arc::new))
            .await
            .cloned()
            .map_err(|err| format!("{instance:?} instance: {err}"))
    }
}

/// A cache of TUF metadata, Binstall's, by the names it has in a TUF repository.
#[derive(Clone)]
struct TufCache {
    fs: Arc<dyn Fs>,
    dir: Arc<dyn WriteDir>,
    /// In `dir`, or itself.
    path: PathBuf,
}

impl TufCache {
    /// The one of the instance, if it can be created.
    fn of_instance(&self, instance: SigstoreInstance) -> Option<Self> {
        let path = self.path.join(match instance {
            SigstoreInstance::GitHub => "github",
            _ => "public-good",
        });
        self.dir
            .create_dir_all(&path)
            .inspect_err(|err| debug!("Cannot create {}: {err}", path.display()))
            .ok()?;
        Some(Self {
            path,
            ..self.clone()
        })
    }
}

impl MetadataStore for TufCache {
    fn load(&self, name: &str) -> sigstore_tuf::Result<Option<Vec<u8>>> {
        let path = self.path.join(name);
        match self.fs.read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(sigstore_tuf::Error::io(
                format!("reading {}", path.display()),
                err,
            )),
        }
    }

    /// Other processes only ever see the whole file.
    fn store(&self, name: &str, bytes: &[u8]) -> sigstore_tuf::Result<()> {
        let path = self.path.join(name);
        // The root is stored on every run, though it rarely changes.
        if self.fs.read(&path).is_ok_and(|stored| stored == bytes) {
            return Ok(());
        }
        let store = || {
            // `name` can have a directory too.
            self.dir.create_dir_all(path.parent().unwrap_or(&path))?;
            let mut file = self.dir.create_temp_file()?;
            file.file.write_all(bytes)?;
            self.dir.rename(file.path(), &path)
        };
        store().map_err(|err| sigstore_tuf::Error::io(format!("writing {}", path.display()), err))
    }
}

/// The instance's trusted root, kept up to date with [TUF] in `cache`:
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
    client: Arc<dyn Remote>,
    cache: Option<&TufCache>,
) -> Result<TrustedRoot, sigstore_verify::trust_root::Error> {
    let cache = cache.and_then(|cache| cache.of_instance(instance));
    if let Some(cache) = &cache {
        let cached = Box::new(StoreRepository::new(cache.clone()));
        match update(instance, cached, Some(cache)).await {
            Ok(root) => return Ok(root),
            Err(err) => debug!("No up-to-date cached {instance:?} trusted root: {err}"),
        }
        for dir in sigstore_go_caches(&*cache.fs, instance) {
            let repository = Box::new(SigstoreGoCache {
                fs: cache.fs.clone(),
                dir: dir.clone(),
            });
            match update(instance, repository, Some(cache)).await {
                Ok(root) => {
                    debug!(
                        "Using the trusted root in the TUF cache in {}",
                        dir.display()
                    );
                    return Ok(root);
                }
                Err(err) => debug!(
                    "No up-to-date trusted root in the TUF cache in {}: {err}",
                    dir.display()
                ),
            }
        }
    }
    let repository = Box::new(HttpRepository {
        client,
        url: Url::parse(instance.tuf_url()).expect("a valid url"),
    });
    let update = update(instance, repository, cache.as_ref());
    let err = match timeout(UPDATE_TIMEOUT, update).await {
        Ok(Ok(root)) => return Ok(root),
        Ok(Err(err)) => err,
        Err(_) => format!("timed out after {} s", UPDATE_TIMEOUT.as_secs()),
    };
    warn!(
        "Failed to update the {instance:?} Sigstore trusted root, using the one built into Binstall: {err}"
    );
    TrustedRoot::from_embedded(instance)
}

/// The TUF caches of the instance that cosign and `gh attestation` keep,
/// with sigstore-go: cosign only uses the public-good instance.
fn sigstore_go_caches(fs: &dyn Fs, instance: SigstoreInstance) -> Vec<PathBuf> {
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
        .filter(|dir| fs.is_file(&dir.join("timestamp.json")))
        .collect()
}

/// The trusted root in the TUF repository `from`, if it's up to date.
///
/// It's verified, and only then kept in `cache`, Binstall's, which it can't
/// roll back.
async fn update(
    instance: SigstoreInstance,
    from: Box<dyn Repository>,
    cache: Option<&TufCache>,
) -> Result<TrustedRoot, String> {
    let now = jiff::Timestamp::now();
    let mut updater = Updater::new(from, instance.tuf_root()).map_err(|err| error_chain(&err))?;
    if let Some(cache) = cache {
        updater = updater.with_store(cache.clone());
    }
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

/// The TUF repository at `url`, asked through `client`, so with its mirrors,
/// rate limit and retries.
struct HttpRepository {
    client: Arc<dyn Remote>,
    url: Url,
}

impl HttpRepository {
    /// The file at `path`, if there is one, of at most `max_length` bytes.
    async fn get(&self, path: &str, max_length: u64) -> Result<Option<Vec<u8>>> {
        let url = self.url.join(path)?;
        match self.client.get(url, &[]).await {
            Ok(download) => {
                let bytes = download.bytes(Some(max_length)).await;
                let bytes = bytes.or_raise_msg(format_args!("Failed to read {path}"))?;
                Ok(Some(bytes.into()))
            }
            Err(err) => match self.client.error_kind(&err) {
                // Object stores, which Sigstore repositories are commonly
                // hosted on, answer 403 for a missing file.
                Some(ErrorKind::NotFound | ErrorKind::Forbidden) => Ok(None),
                _ => Err(err),
            },
        }
    }

    fn fetch<'a>(&'a self, path: String, max_length: u64) -> FetchFuture<'a> {
        Box::pin(async move {
            self.get(&path, max_length)
                .await
                .map_err(|err| sigstore_tuf::Error::transport(err.display_chain().to_string()))
        })
    }
}

impl Repository for HttpRepository {
    fn fetch_metadata<'a>(&'a self, name: &'a str, max_length: u64) -> FetchFuture<'a> {
        self.fetch(name.into(), max_length)
    }

    fn fetch_target<'a>(&'a self, path: &'a str, max_length: u64) -> FetchFuture<'a> {
        self.fetch(format!("targets/{path}"), max_length)
    }
}

/// A TUF cache of sigstore-go, read as the TUF repository it was updated
/// from. It keeps only the newest version of each file, without the
/// version or hash prefixes of consistent snapshots.
///
/// Delegated roles and target paths with a `/` aren't found, as sigstore-go
/// escapes them: only `trusted_root.json` is needed here.
struct SigstoreGoCache {
    fs: Arc<dyn Fs>,
    dir: PathBuf,
}

/// The file `name` in `dir`, if it's a regular file of at most `max_length`
/// bytes and, with `root_version`, a TUF root of that version. It's checked
/// and read on the blocking thread pool: opening a FIFO would block.
async fn read(
    fs: Arc<dyn Fs>,
    dir: &Path,
    name: &str,
    max_length: u64,
    root_version: Option<u64>,
) -> sigstore_tuf::Result<Option<Vec<u8>>> {
    if name.contains(['/', '\\']) || name.starts_with('.') {
        return Ok(None);
    }
    let path = dir.join(name);
    let bytes = spawn_blocking(move || {
        if !fs.is_file(&path) {
            return None;
        }
        let mut bytes = Vec::new();
        fs.open(&path)
            .ok()?
            .take(max_length + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        (bytes.len() as u64 <= max_length
            && root_version.is_none_or(|version| self::root_version(&bytes) == Some(version)))
        .then_some(bytes)
    });
    Ok(bytes.await.ok().flatten())
}

impl Repository for SigstoreGoCache {
    fn fetch_metadata<'a>(&'a self, name: &'a str, max_length: u64) -> FetchFuture<'a> {
        let (name, root_version) = match name.split_once('.') {
            // Only the newest root is kept.
            Some((version, "root.json")) => match version.parse() {
                Ok(version) => ("root.json", Some(version)),
                Err(_) => (name, None),
            },
            Some((version, role)) if version.parse::<u64>().is_ok() => (role, None),
            _ => (name, None),
        };
        Box::pin(read(
            self.fs.clone(),
            &self.dir,
            name,
            max_length,
            root_version,
        ))
    }

    fn fetch_target<'a>(&'a self, path: &'a str, max_length: u64) -> FetchFuture<'a> {
        // `{hash}.{name}` with consistent snapshots, kept as `targets/{name}`.
        let name = path
            .split_once('.')
            .filter(|(hash, _)| hash.len() >= 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .map_or(path, |(_, name)| name);
        let dir = self.dir.join("targets");
        Box::pin(async move { read(self.fs.clone(), &dir, name, max_length, None).await })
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
/// [`TrustedRoots`], returning the Sigstore instance it was made with.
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

/// Checks that the verified `statement`, which is about the package at `url`
/// with this `digest`, gives it that name, or none: unset or `_`, says the in-toto spec.
pub(super) fn check_subject(
    statement: &Statement,
    digest: &Sha256Hash,
    url: &Url,
) -> Result<(), String> {
    let names: Vec<_> = statement
        .subject
        .iter()
        .filter(|file| file.digest.sha256 == Some(*digest))
        .map(|file| file.name.as_str())
        .collect();
    if names
        .iter()
        .any(|name| matches!(*name, "" | "_") || is_name_of(name, url))
    {
        Ok(())
    } else {
        Err(format!("it is for a different file: {}", names.join(", ")))
    }
}

pub(super) fn sha256(digest: digest::Digest) -> Sha256Hash {
    Sha256Hash::new(
        digest
            .as_ref()
            .try_into()
            .expect("SHA-256 digests are 32 bytes"),
    )
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::{NonZeroU16, NonZeroU64},
    };

    use binstalk::fs::NativeFs;
    use binstalk_downloader::test_server::{TestServer, empty_response};

    use super::*;

    #[test]
    fn subject_names() {
        let digest = Sha256Hash::new([0; 32]);
        let url = Url::parse("https://example.com/a.tgz").unwrap();
        for (name, is_ok) in [("a.tgz", true), ("", true), ("_", true), ("b.tgz", false)] {
            let statement: Statement = serde_json::from_value(serde_json::json!({
                "_type": "https://in-toto.io/Statement/v1",
                "subject": [{"name": name, "digest": {"sha256": digest.to_hex()}}],
                "predicateType": SLSA_PROVENANCE,
            }))
            .unwrap();
            let res = check_subject(&statement, &digest, &url);
            assert_eq!(res.is_ok(), is_ok, "{name:?}");
        }
    }

    fn cache(files: &[(&str, &[u8])]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in files {
            let path = dir.path().join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, content).unwrap();
        }
        dir
    }

    fn go_cache(dir: &Path) -> SigstoreGoCache {
        SigstoreGoCache {
            fs: Arc::new(NativeFs::default()),
            dir: dir.into(),
        }
    }

    fn tuf_cache(dir: &Path) -> TufCache {
        let fs = NativeFs::default();
        TufCache {
            dir: Arc::new(fs.write_dir(dir)),
            fs: Arc::new(fs),
            path: dir.into(),
        }
    }

    async fn fetch(cache: &SigstoreGoCache, name: &str) -> Option<Vec<u8>> {
        cache.fetch_metadata(name, 1024).await.unwrap()
    }

    /// Only a missing file, for which object stores answer 403, is `None`.
    #[tokio::test]
    async fn http_repository() {
        let server = TestServer::bind().await;
        let repository = HttpRepository {
            client: binstalk_downloader::remote::Client::new(
                "test",
                None,
                true,
                Default::default(),
                NonZeroU16::MIN,
                NonZeroU64::MAX,
                [],
            )
            .map(Arc::new)
            .unwrap(),
            url: server.url("/"),
        };
        let found = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}".to_vec();
        let served = server.serve([
            found.clone(),
            found.clone(),
            found,
            empty_response("404 Not Found"),
            empty_response("403 Forbidden"),
            empty_response("400 Bad Request"),
        ]);

        let metadata = |max_length| repository.fetch_metadata("2.root.json", max_length);
        assert_eq!(metadata(2).await.unwrap().unwrap(), b"{}");
        assert!(metadata(1).await.is_err());
        let target = repository.fetch_target("trusted_root.json", 2).await;
        assert_eq!(target.unwrap().unwrap(), b"{}");
        assert_eq!(metadata(2).await.unwrap(), None);
        assert_eq!(metadata(2).await.unwrap(), None);
        assert!(metadata(2).await.is_err());

        let requests = served.requests().await;
        assert!(requests[0].starts_with("GET /2.root.json "));
        assert!(requests[2].starts_with("GET /targets/trusted_root.json "));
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
        let cache = go_cache(dir.path());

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
            let read = read(Arc::new(NativeFs::default()), dir.path(), name, 1024, None);
            assert_eq!(read.await.unwrap(), None);
        }
    }

    /// Files are replaced, no others are left, and none outside of the cache is written.
    #[test]
    fn store_and_load() {
        let dir = tempfile::tempdir().unwrap();
        let cache = tuf_cache(&dir.path().join("cache"));
        let github = cache.of_instance(SigstoreInstance::GitHub).unwrap();
        assert_eq!(github.load("timestamp.json").unwrap(), None);
        for content in [b"1", b"2"] {
            for name in ["timestamp.json", "root_history/1.root.json"] {
                github.store(name, content).unwrap();
                assert_eq!(github.load(name).unwrap().unwrap(), content);
            }
        }
        github.store("../../outside.json", b"").unwrap_err();
        let names = files(dir.path()).into_iter().map(|(path, _)| path);
        let expected = ["root_history/1.root.json", "timestamp.json"]
            .map(|name| dir.path().join("cache/github").join(name));
        assert!(names.eq(expected));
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
        let from_cache = Box::new(go_cache(from.path()));
        assert!(
            update(instance, from_cache, Some(&tuf_cache(to.path())))
                .await
                .is_err()
        );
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
