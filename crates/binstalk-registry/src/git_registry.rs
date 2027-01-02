use std::{
    hash::{Hash, Hasher},
    io,
    path::Path,
    process::Command,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
};

use binstalk_types::{
    downloader::{self, BoxFuture, FETCHED_HEAD, Git, GitRepository},
    errors::{Exn, FrameExt, OptionExt, Result, ResultExt, is_cancelled},
    fs::{FileLock, Fs, TempDir, WriteDir},
    redact_url,
    registry::{FoundCrate, Registry},
};
use compact_str::CompactString;
use once_cell::sync::OnceCell;
use rustc_stable_hash::StableSipHasher128;
use semver::{Version, VersionReq};
use serde_json::from_slice as json_from_slice;
use tokio::task::spawn_blocking;
use tracing::{debug, instrument, warn};
use url::Url;

use crate::{RegistryBuilder, RegistryConfig, index_path, not_found};

/// Where the index is read from.
#[derive(Debug)]
enum IndexDir {
    /// The index's own repository on this machine (a `file://` index), read
    /// in place at its `HEAD`, the commit cargo would fetch from it.
    Local,
    /// A fresh clone in a temporary directory, removed on drop, which can
    /// happen in async code.
    Temp(#[allow(dead_code)] Arc<dyn TempDir>),
    /// A clone in cargo's `$CARGO_HOME/registry/index/`, shared with cargo.
    /// It must only be used while holding [`lock_package_cache`].
    Cargo { cargo_home: Arc<dyn WriteDir> },
}

#[derive(Debug)]
struct GitIndex {
    dir: IndexDir,
    repo: Box<dyn GitRepository>,
    config: RegistryConfig,
}

/// Where a git index is fetched from, and how.
struct Remote {
    url: Url,
    git: Arc<dyn Git>,
    fs: Arc<dyn Fs>,
}

impl Remote {
    /// See [`Git::fetch_head`].
    ///
    /// WARNING: This is a blocking operation.
    fn fetch_head(&self, path: &Path, init: bool) -> Result<(Box<dyn GitRepository>, bool)> {
        self.git
            .fetch_head(&self.url, path, init)
            .or_raise_simple_msg("Failed to fetch git repository")
    }
}

impl GitIndex {
    /// Read a `file://` index in place, and clone any other one.
    ///
    /// WARNING: This is a blocking operation.
    fn new(remote: &Remote, cargo_home: Option<&Arc<dyn WriteDir>>) -> Result<Self> {
        if let Some(repo) = open_local(remote) {
            return Self::with_repo(remote, IndexDir::Local, repo);
        }

        Self::cloned(remote, cargo_home)
    }

    /// WARNING: This is a blocking operation.
    fn cloned(remote: &Remote, cargo_home: Option<&Arc<dyn WriteDir>>) -> Result<Self> {
        if let Some(cargo_home) = cargo_home {
            match open_cargo_clone(remote, &**cargo_home) {
                Ok(Some(repo)) => {
                    let dir = IndexDir::Cargo {
                        cargo_home: cargo_home.clone(),
                    };
                    return Self::with_repo(remote, dir, repo);
                }
                Ok(None) => (),
                Err(err) if is_cancelled(&err) => return Err(err),
                Err(err) => warn!(
                    "Failed to use cargo's clone of git index {} in {}: {}, cloning to a temporary directory instead",
                    redact_url(&remote.url),
                    cargo_home.path().display(),
                    err.display_chain()
                ),
            }
        }

        let (dir, repo) = clone_to_tempdir(remote)?;
        Self::with_repo(remote, dir, repo)
    }

    /// WARNING: This is a blocking operation.
    fn with_repo(remote: &Remote, dir: IndexDir, repo: Box<dyn GitRepository>) -> Result<Self> {
        let config: RegistryConfig = {
            let _lock = dir.lock()?;
            let config = repo
                .read(dir.reference(), Path::new("config.json"))
                .or_raise_simple_msg("Failed to read git index")?
                .ok_or_raise_msg(format_args!(
                    "config.json not found in repository `{}`",
                    redact_url(&remote.url)
                ))?;

            json_from_slice(&config)?
        };

        Ok(Self { dir, repo, config })
    }
}

impl IndexDir {
    /// Lock what needs locking before reading the clone.
    ///
    /// WARNING: This is a blocking operation.
    fn lock(&self) -> io::Result<Option<PackageCacheLock>> {
        match self {
            Self::Local | Self::Temp(_) => Ok(None),
            Self::Cargo { cargo_home } => lock_package_cache(&**cargo_home).map(Some),
        }
    }

    /// The reference to read the index at.
    fn reference(&self) -> &'static str {
        match self {
            Self::Local => "HEAD",
            Self::Temp(_) | Self::Cargo { .. } => FETCHED_HEAD,
        }
    }
}

/// Open the repository of a `file://` index, which is already on this
/// machine, so there is nothing to clone or cache.
///
/// WARNING: This is a blocking operation.
fn open_local(remote: &Remote) -> Option<Box<dyn GitRepository>> {
    let url = &remote.url;
    if url.scheme() != "file" {
        return None;
    }
    let path = url.to_file_path().ok()?;

    remote
        .git
        .open(&path)
        .inspect_err(|err| {
            debug!(
                "Cannot read git index {url} in place from {}: {}, cloning it instead",
                path.display(),
                err.display_chain()
            )
        })
        .ok()
}

/// WARNING: This is a blocking operation.
fn clone_to_tempdir(remote: &Remote) -> Result<(IndexDir, Box<dyn GitRepository>)> {
    let tempdir = remote.fs.create_temp_git_dir()?;
    let (repo, _) = remote.fetch_head(tempdir.path(), true)?;

    Ok((IndexDir::Temp(tempdir), repo))
}

/// Open and update cargo's clone of the index `url`, the same one
/// `cargo install`/`cargo build` use, cloning it if cargo has none yet.
///
/// Like cargo, this uses `$CARGO_HOME/registry/index/{host}-{hash}` if it
/// exists, which is a full clone unless `-Zgit=shallow-index` was used to
/// create it, and otherwise the shallow clone in `{host}-{hash}-shallow`,
/// which is what cargo uses with `-Zgit=shallow-index`. A new clone is always
/// a shallow one, because a full clone can be orders of magnitude larger.
///
/// Returns `Ok(None)` if `url` cannot be mapped to cargo's directory name.
///
/// WARNING: This is a blocking operation.
fn open_cargo_clone(
    remote: &Remote,
    cargo_home: &dyn WriteDir,
) -> Result<Option<Box<dyn GitRepository>>> {
    let url = redact_url(&remote.url);
    let Some(name) = cargo_index_dir_name(remote.url.clone()) else {
        debug!("Cannot share cargo's clone of git index {url}: not a URL cargo accepts");
        return Ok(None);
    };
    let fs = &*remote.fs;
    let index_root = cargo_home.path().join("registry").join("index");

    let _lock = lock_package_cache(cargo_home)?;

    let full = index_root.join(&*name);
    if fs.exists(&full) {
        match fetch_existing(remote, &full) {
            Ok(repo) => return Ok(Some(repo)),
            // It is cargo's to repair, a full clone is too expensive for us.
            Err(err) => warn!(
                "Failed to update cargo's clone of git index {url} in {}: {}",
                full.display(),
                err.display_chain()
            ),
        }
    }

    let shallow = index_root.join(format!("{name}-shallow"));
    if fs.exists(&shallow) {
        if has_too_much_garbage(fs, &shallow) {
            debug!(
                "Shallow clone {} holds too many outdated objects, cloning it again",
                shallow.display()
            );
        } else {
            match fetch_existing(remote, &shallow) {
                Ok(repo) => return Ok(Some(repo)),
                Err(err) => warn!(
                    "Failed to update shallow clone of git index {url} in {}: {}, cloning it again",
                    shallow.display(),
                    err.display_chain()
                ),
            }
        }
    }

    // Clone next to the old one, so that it is kept if this fails too, e.g.
    // the server can't be reached or the user pressed Ctrl-C.
    cargo_home.create_dir_all(&index_root)?;
    let new = index_root.join(format!("{name}-shallow.new"));
    // Left by a process that was killed: the lock is held, so nobody uses it.
    remove_dir_if_exists(cargo_home, &new)?;
    // This closes the repository, Windows can't rename a directory with open
    // files.
    let cloned = remote.fetch_head(&new, true).map(drop);
    // Not cancelled halfway through removing the new one, or replacing the old one. If
    // cancelled already, the new one is left for the next clone to remove.
    let cargo_home = &*cargo_home.uncancellable()?;
    if let Err(err) = cloned {
        let _ = cargo_home.remove_dir_all(&new);
        return Err(err);
    }

    remove_dir_if_exists(cargo_home, &shallow)?;
    cargo_home.rename(&new, &shallow)?;

    remote.git.open(&shallow).map(Some)
}

fn remove_dir_if_exists(dir: &dyn WriteDir, path: &Path) -> io::Result<()> {
    match dir.remove_dir_all(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        res => res,
    }
}

/// Fetch into an existing clone, keeping it shallow or full like cargo does.
///
/// WARNING: This is a blocking operation.
fn fetch_existing(remote: &Remote, path: &Path) -> Result<Box<dyn GitRepository>> {
    let (repo, fetched) = remote.fetch_head(path, false)?;
    if fetched {
        maybe_gc(&*repo);
    }

    Ok(repo)
}

/// Run `git gc --auto` after a fetch, as cargo does, so that packs do not
/// pile up. If git is not installed this does nothing, and
/// [`has_too_much_garbage`] bounds the size of shallow clones instead.
fn maybe_gc(repo: &dyn GitRepository) {
    let git_dir = repo.git_dir();
    match Command::new("git")
        .args(["gc", "--auto", "--quiet"])
        // Like cargo, so `safe.bareRepository=explicit` doesn't reject it.
        .env("GIT_DIR", git_dir)
        .current_dir(git_dir)
        .output()
    {
        Ok(output) if output.status.success() => (),
        Ok(output) => debug!(
            "git gc --auto failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ),
        Err(err) => debug!("Failed to run git gc --auto: {err}"),
    }
}

/// A fetch only adds objects, it never removes the outdated ones, so once
/// the packs added by fetches outgrow the largest one, i.e. the one from the
/// initial clone, clone again.
///
/// That bounds a shallow clone to about twice the size of a fresh one when
/// `git gc` is not available.
fn has_too_much_garbage(fs: &dyn Fs, path: &Path) -> bool {
    let pack_dir = path.join(".git").join("objects").join("pack");
    let Ok(entries) = fs.read_dir(&pack_dir) else {
        return false;
    };

    let mut largest = 0;
    let mut total = 0;
    for entry in entries.flatten() {
        if entry.path().extension().is_some_and(|ext| ext == "pack") {
            let size = entry.metadata().map(|metadata| metadata.len()).unwrap_or(0);
            largest = largest.max(size);
            total += size;
        }
    }

    total - largest > largest
}

/// Cargo's directory name in `$CARGO_HOME/registry/index/` for the git
/// index `url`: `{host}-{hash}`, where `hash` is cargo's `short_hash` of the
/// registry's `SourceId`.
///
/// Cargo promises to keep this stable, see `short_name` in cargo's
/// `sources/registry/mod.rs` and its `test_stable_hash` test, whose values
/// the tests here check against.
fn cargo_index_dir_name(url: Url) -> Option<CompactString> {
    let url = canonicalize_url(url)?;

    // `SourceId`'s `Hash`: its `SourceKind` (a fieldless variant hashes just
    // its discriminant, `Registry` is the third one), then its canonical URL.
    let mut hasher = StableSipHasher128::new();
    2isize.hash(&mut hasher);
    url.as_str().hash(&mut hasher);
    let hash = Hasher::finish(&hasher).to_le_bytes();

    Some(
        format!(
            "{}-{}",
            url.host_str().unwrap_or(""),
            base16::encode_lower(&hash)
        )
        .into(),
    )
}

/// cargo's `CanonicalUrl::new`.
fn canonicalize_url(mut url: Url) -> Option<Url> {
    if url.cannot_be_a_base() {
        return None;
    }

    if url.path().ends_with('/') {
        url.path_segments_mut().ok()?.pop_if_empty();
    }

    if !url.scheme().contains('+') {
        if url.host_str() == Some("github.com") {
            url = format!("https{}", &url[url::Position::AfterScheme..])
                .parse()
                .ok()?;
            let path = url.path().to_lowercase();
            url.set_path(&path);
        }

        if let Some(last) = url
            .path_segments()
            .and_then(|mut segments| segments.next_back())
            .and_then(|last| last.strip_suffix(".git"))
        {
            let last = last.to_owned();
            url.path_segments_mut().ok()?.pop().push(&last);
        }
    }

    Some(url)
}

/// Cargo's package cache lock, see [`lock_package_cache`].
struct PackageCacheLock {
    _file: FileLock,
    _guard: MutexGuard<'static, ()>,
}

/// Take cargo's package cache lock (`CacheLockMode::DownloadExclusive`),
/// which cargo holds while resolving and downloading, including when
/// updating and reading its registry index clones.
///
/// It also keeps cargo's cache garbage collection away, which takes this
/// lock as well before deleting anything.
///
/// WARNING: This is a blocking operation.
fn lock_package_cache(cargo_home: &dyn WriteDir) -> io::Result<PackageCacheLock> {
    // The file lock is per open file, so serialise this process's users
    // first: they would block each other on it anyway, and the message of
    // `WriteDir::lock` is only meant for waiting on other processes.
    static IN_PROCESS: Mutex<()> = Mutex::new(());
    let guard = IN_PROCESS.lock().unwrap_or_else(PoisonError::into_inner);

    let path = cargo_home.path();
    cargo_home.create_dir_all(path)?;
    let file = cargo_home.lock(&path.join(".package-cache"))?;

    Ok(PackageCacheLock {
        _file: file,
        _guard: guard,
    })
}

#[derive(Debug)]
pub struct GitRegistry {
    builder: RegistryBuilder,
    fs: Arc<dyn Fs>,
    client: Arc<dyn downloader::Remote>,
    git_index: Arc<OnceCell<GitIndex>>,
}

impl GitRegistry {
    pub fn new(
        builder: RegistryBuilder,
        fs: Arc<dyn Fs>,
        client: Arc<dyn downloader::Remote>,
    ) -> Self {
        Self {
            builder,
            fs,
            client,
            git_index: Default::default(),
        }
    }

    #[instrument(
        level = "debug",
        skip(self, version_req, installed),
        fields(
            version_req = format_args!("{version_req}"),
        ),
    )]
    async fn find_crate_matched(
        &self,
        name: &str,
        version_req: &VersionReq,
        installed: Option<&Version>,
    ) -> Result<Option<FoundCrate>> {
        let path = index_path(name)?;
        let cargo_home = self.builder.cargo_home.clone();
        let git_index = self.git_index.clone();

        let git = self
            .client
            .git()
            .ok_or_raise_simple_msg("Built without support for git registries")?;
        // Cancel git operation if the future is cancelled (dropped).
        let _cancel = git.clone().cancel_on_drop();
        let remote = Remote {
            url: self.builder.url.clone(),
            git,
            fs: self.fs.clone(),
        };

        let (config, index_file) = spawn_blocking(move || {
            let GitIndex { dir, repo, config } =
                git_index.get_or_try_init(|| GitIndex::new(&remote, cargo_home.as_ref()))?;
            let _lock = dir.lock()?;

            let index_file = repo
                .read(dir.reference(), Path::new(&path))
                .or_raise_simple_msg("Failed to read git index")?;

            Ok::<_, Exn>((config.clone(), index_file))
        })
        .await??;
        let index_file = index_file.ok_or_raise_else(|| not_found(name))?;

        self.builder
            .find_version(
                &*self.client,
                &config,
                name,
                version_req,
                installed,
                index_file.into(),
            )
            .await
    }
}

impl Registry for GitRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>> {
        Box::pin(self.find_crate_matched(name, version_req, installed))
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        pin::pin,
        sync::atomic::{AtomicBool, Ordering},
        task::{Context, Waker},
    };

    use binstalk_downloader::{
        remote::{Client, ClientBuilder, HttpErrorExt, StatusCode},
        test_server::{TestServer, empty_response},
    };
    use binstalk_types::{
        downloader::{BoxFuture, Download, ErrorKind, GitReference, Headers, Remote as _},
        errors::{Error, bail},
        message,
    };
    use tempfile::TempDir;
    use tokio::sync::Notify;

    use binstalk::fs::NativeFs;

    use super::*;

    fn write_dir(dir: &Path) -> Arc<dyn WriteDir> {
        Arc::new(NativeFs::default().write_dir(dir))
    }

    fn local_remote(url: Url) -> Remote {
        Remote {
            url,
            git: client(|builder| builder).git().unwrap(),
            fs: Arc::new(NativeFs::default()),
        }
    }

    fn client(configure: impl FnOnce(ClientBuilder) -> ClientBuilder) -> Client {
        let builder = ClientBuilder::new("cargo-binstall-test").allow_insecure_http(true);
        configure(builder).build().unwrap()
    }

    /// Look a crate up in the index at `url`, which answers with a 404, with the
    /// client `configure` makes.
    async fn fail_to_fetch(url: &str, configure: impl FnOnce(ClientBuilder) -> ClientBuilder) {
        let fs = Arc::new(NativeFs::default());
        let err = GitRegistry::new(url.parse().unwrap(), fs, Arc::new(client(configure)))
            .find_crate_matched("foo", &VersionReq::STAR, None)
            .await
            .err()
            .unwrap();
        // The error of the client comes back through gix as it was.
        assert_eq!(err.http_status(), Some(StatusCode::NOT_FOUND), "{err:?}");
    }

    /// Its fetch goes on for as long as `running` is locked.
    #[derive(Clone, Debug, Default)]
    struct SlowRemote {
        started: Arc<Notify>,
        running: Arc<tokio::sync::Mutex<()>>,
        cancelled: Arc<AtomicBool>,
    }

    impl downloader::Remote for SlowRemote {
        fn get(&self, _: Url, _: Headers<'_>) -> BoxFuture<'_, Result<Box<dyn Download>>> {
            unimplemented!()
        }

        fn error_kind(&self, _: &Error) -> Option<ErrorKind> {
            unimplemented!()
        }

        fn is_mirrored(&self, _: &Url) -> bool {
            unimplemented!()
        }

        fn get_redirected_final_url(&self, _: Url, _: bool) -> BoxFuture<'_, Result<Url>> {
            unimplemented!()
        }

        fn git(&self) -> Option<Arc<dyn Git>> {
            Some(Arc::new(self.clone()))
        }
    }

    impl Git for SlowRemote {
        fn shallow_clone(&self, _: &Url, _: &GitReference, _: &Path) -> Result<CompactString> {
            unimplemented!()
        }

        fn fetch_head(&self, _: &Url, _: &Path, _: bool) -> Result<(Box<dyn GitRepository>, bool)> {
            self.started.notify_one();
            drop(self.running.blocking_lock());
            bail!(message!("Fetched nothing"))
        }

        fn open(&self, _: &Path) -> Result<Box<dyn GitRepository>> {
            unimplemented!()
        }

        fn cancel(&self) {
            self.cancelled.store(true, Ordering::Relaxed);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dropping_the_future_cancels_the_fetch() {
        let remote = SlowRemote::default();
        let _running = remote.running.lock().await;
        let registry = GitRegistry::new(
            "https://index.invalid/git".parse().unwrap(),
            Arc::new(NativeFs::default()),
            Arc::new(remote.clone()),
        );

        let version_req = VersionReq::STAR;
        let find = registry.find_crate_matched("foo", &version_req, None);

        tokio::select! {
            res = find => panic!("{:?}", res.err()),
            () = async {
                remote.started.notified().await;
                assert!(!remote.cancelled.load(Ordering::Relaxed));
            } => (),
        }

        assert!(remote.cancelled.load(Ordering::Relaxed));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn fetches_through_the_proxy_of_the_client() {
        let server = TestServer::bind().await;
        let addr = server.addr().to_string();
        let proxy = server.serve([empty_response("404 Not Found")]);

        fail_to_fetch("http://index.invalid/git", |builder| {
            builder.cargo_http_proxy(&addr).unwrap()
        })
        .await;

        let requests = proxy.requests().await;
        assert!(
            requests[0].starts_with("GET http://index.invalid/git/info/refs?"),
            "{requests:?}"
        );
    }

    /// A mirror may not speak the protocol of git.
    #[tokio::test(flavor = "multi_thread")]
    async fn ignores_the_mirrors_of_the_client() {
        let server = TestServer::bind().await;
        let url = server.url("/git");
        let requests = server.serve([empty_response("404 Not Found")]);

        fail_to_fetch(url.as_str(), |builder| {
            builder.mirrors([format!("{url}=http://mirror.invalid/").parse().unwrap()])
        })
        .await;

        let requests = requests.requests().await;
        assert!(
            requests[0].starts_with("GET /git/info/refs?"),
            "{requests:?}"
        );
    }

    fn git(dir: &Path, args: &[&str]) {
        let status = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed: {status}");
    }

    fn commit(dir: &Path, crate_entry: Option<&str>) {
        fs::write(dir.join("config.json"), r#"{"dl": "https://example.com"}"#).unwrap();
        fs::create_dir_all(dir.join("fo/o")).unwrap();
        match crate_entry {
            Some(entry) => fs::write(dir.join("fo/o/foo"), entry).unwrap(),
            None => fs::remove_file(dir.join("fo/o/foo")).unwrap(),
        }
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "update"]);
    }

    /// Counts how often it is asked.
    #[derive(Debug, Default)]
    struct NoToken(std::sync::atomic::AtomicUsize);

    impl binstalk_types::registry::CredentialProvider for NoToken {
        fn get_token<'a>(
            &'a self,
            _: Option<&'a Error>,
        ) -> BoxFuture<'a, Result<Option<binstalk_types::SecretString>>> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Box::pin(std::future::ready(Ok(None)))
        }
    }

    /// Only a version that is found needs the token, to download it.
    #[tokio::test(flavor = "multi_thread")]
    async fn asks_for_the_token_once_the_version_is_found() {
        let upstream = upstream();
        let dir = upstream.dir.path();
        fs::write(
            dir.join("config.json"),
            r#"{"dl": "https://example.com", "auth-required": true}"#,
        )
        .unwrap();
        fs::create_dir_all(dir.join("3/f")).unwrap();
        fs::write(
            dir.join("3/f/foo"),
            r#"{"name":"foo","vers":"1.0.0","cksum":"00","yanked":false}"#,
        )
        .unwrap();
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-qm", "update"]);

        let provider = Arc::new(NoToken::default());
        let builder: RegistryBuilder = upstream.url.as_str().parse().unwrap();
        let registry = GitRegistry::new(
            builder.with_credential_provider(provider.clone()),
            Arc::new(NativeFs::default()),
            Arc::new(client(|builder| builder)),
        );

        let installed = Version::new(1, 0, 0);
        let found = registry
            .find_crate_matched("foo", &VersionReq::STAR, Some(&installed))
            .await
            .unwrap();
        assert!(found.is_none());
        assert_eq!(provider.0.load(Ordering::Relaxed), 0);

        for (version_req, expected, asked) in [
            ("2", "no version matching requirement '^2'", 0),
            ("1", "registry requires authentication", 1),
        ] {
            let err = registry
                .find_crate_matched("foo", &version_req.parse().unwrap(), None)
                .await
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains(expected), "{err}");
            assert_eq!(provider.0.load(Ordering::Relaxed), asked);
        }
    }

    struct Upstream {
        dir: TempDir,
        url: Url,
    }

    fn upstream() -> Upstream {
        let dir = TempDir::new().unwrap();
        git(dir.path(), &["init", "-q"]);
        commit(dir.path(), Some("v1"));
        let url = Url::from_directory_path(dir.path()).unwrap();
        Upstream { dir, url }
    }

    /// Open the index in `cargo_home` like a new process would, cloning it as
    /// for a remote index although `upstream` is a local one.
    async fn read_foo(upstream: &Upstream, cargo_home: &Path) -> Option<Vec<u8>> {
        let remote = local_remote(upstream.url.clone());
        let cargo_home = write_dir(cargo_home);
        spawn_blocking(move || {
            let index = GitIndex::cloned(&remote, Some(&cargo_home)).unwrap();
            assert!(matches!(index.dir, IndexDir::Cargo { .. }));
            assert_eq!(index.config.dl, "https://example.com");
            let _lock = index.dir.lock().unwrap();
            index
                .repo
                .read(FETCHED_HEAD, Path::new("fo/o/foo"))
                .unwrap()
        })
        .await
        .unwrap()
    }

    fn index_entries(cargo_home: &Path) -> Vec<String> {
        let mut entries: Vec<_> = fs::read_dir(cargo_home.join("registry").join("index"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        entries.sort();
        entries
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn new_shallow_clone_is_updated() {
        let upstream = upstream();
        let cargo_home = TempDir::new().unwrap();
        let cargo_home = cargo_home.path();
        let name = cargo_index_dir_name(upstream.url.clone()).unwrap();
        // A `file://` URL has no host.
        assert!(name.starts_with('-'), "{name}");
        let shallow_name = format!("{name}-shallow");

        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v1");
        assert_eq!(index_entries(cargo_home), [&*shallow_name]);
        assert!(cargo_home.join(".package-cache").exists());
        let shallow = cargo_home.join("registry/index").join(&shallow_name);
        assert!(shallow.join(".git/shallow").exists());

        // A later run sees upstream changes, including removals.
        commit(upstream.dir.path(), Some("v2"));
        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v2");
        commit(upstream.dir.path(), None);
        assert_eq!(read_foo(&upstream, cargo_home).await, None);
        commit(upstream.dir.path(), Some("v3"));
        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v3");

        // A broken clone is replaced with a fresh one.
        fs::remove_file(shallow.join(".git").join("HEAD")).unwrap();
        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v3");
        assert_eq!(index_entries(cargo_home), [&*shallow_name]);
    }

    /// A clone that opens can still fail to update forever, e.g. after a crash.
    #[tokio::test(flavor = "multi_thread")]
    async fn shallow_clone_is_only_replaced_by_a_working_one() {
        let upstream = upstream();
        let cargo_home = TempDir::new().unwrap();
        let cargo_home = cargo_home.path();
        read_foo(&upstream, cargo_home).await.unwrap();
        let [name] = &*index_entries(cargo_home) else {
            panic!("expected one clone");
        };
        let shallow = cargo_home.join("registry/index").join(name);
        let lock = shallow.join(".git").join("shallow.lock");
        fs::write(&lock, "").unwrap();
        commit(upstream.dir.path(), Some("v2"));

        let git_dir = upstream.dir.path().join(".git");
        let hidden = upstream.dir.path().join("hidden");
        fs::rename(&git_dir, &hidden).unwrap();
        let remote = local_remote(upstream.url.clone());
        let home = write_dir(cargo_home);
        spawn_blocking(move || GitIndex::cloned(&remote, Some(&home)).unwrap_err())
            .await
            .unwrap();
        assert!(lock.exists());
        assert_eq!(index_entries(cargo_home), [&**name]);

        fs::rename(&hidden, &git_dir).unwrap();
        // Left by a process that was killed while cloning.
        let killed = cargo_home.join(format!("registry/index/{name}.new"));
        fs::create_dir_all(killed.join(".git")).unwrap();
        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v2");
        assert!(!lock.exists());
        assert_eq!(index_entries(cargo_home), [&**name]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_clones_elsewhere_if_not_cancelled() {
        let upstream = upstream();
        // Not a directory, so it can't be shared.
        let dir = TempDir::new().unwrap();
        let home = dir.path().join("file");
        fs::write(&home, "").unwrap();
        let native = NativeFs::default();
        let clone = || {
            let remote = Remote {
                fs: Arc::new(native.clone()),
                ..local_remote(upstream.url.clone())
            };
            let home: Arc<dyn WriteDir> = Arc::new(native.write_dir(&*home));
            spawn_blocking(move || GitIndex::cloned(&remote, Some(&home)))
        };

        let index = clone().await.unwrap().unwrap();
        assert!(matches!(index.dir, IndexDir::Temp(_)));

        drop(native.cancel_on_drop());
        let err = clone().await.unwrap().unwrap_err();
        assert!(is_cancelled(&err), "{err:?}");
    }

    /// Ctrl-C while a new clone is made: exiting doesn't wait for the server, and what is
    /// left of the clone is removed by the next one.
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelled_clone_is_not_waited_for() {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url: Url = format!("http://{}/git", server.local_addr().unwrap())
            .parse()
            .unwrap();
        let native = NativeFs::default();
        let cancel = native.cancel_on_drop();
        let dir = TempDir::new().unwrap();
        let home: Arc<dyn WriteDir> = Arc::new(native.write_dir(dir.path()));
        let index = dir.path().join("registry/index");
        let new = format!("{}-shallow.new", cargo_index_dir_name(url.clone()).unwrap());
        let answer = std::thread::spawn({
            let new = index.join(&new);
            let native = native.clone();
            move || {
                let (mut stream, _) = server.accept().unwrap();
                assert!(new.exists());
                drop(cancel);
                let mut context = Context::from_waker(Waker::noop());
                assert!(
                    pin!(native.wait_for_uncancellable())
                        .poll(&mut context)
                        .is_ready()
                );
                let _ = io::Read::read(&mut stream, &mut [0; 4096]);
                io::Write::write_all(&mut stream, &empty_response("404 Not Found")).unwrap();
            }
        });
        let remote = Remote {
            fs: Arc::new(native),
            ..local_remote(url)
        };
        let err = spawn_blocking(move || GitIndex::cloned(&remote, Some(&home)).unwrap_err())
            .await
            .unwrap();
        answer.join().unwrap();
        assert!(is_cancelled(&err), "{err:?}");
        assert_eq!(index_entries(dir.path()), [new]);
    }

    /// A full clone made the way cargo makes one is used, and kept full.
    #[tokio::test(flavor = "multi_thread")]
    async fn cargo_full_clone_is_reused() {
        let upstream = upstream();
        let cargo_home = TempDir::new().unwrap();
        let cargo_home = cargo_home.path();
        let name = cargo_index_dir_name(upstream.url.clone()).unwrap();

        let full = cargo_home.join("registry/index").join(&*name);
        fs::create_dir_all(&full).unwrap();
        git(&full, &["init", "-q"]);
        git(
            &full,
            &[
                "fetch",
                "-q",
                upstream.url.as_str(),
                "+HEAD:refs/remotes/origin/HEAD",
            ],
        );

        commit(upstream.dir.path(), Some("v2"));
        assert_eq!(read_foo(&upstream, cargo_home).await.unwrap(), b"v2");
        assert_eq!(index_entries(cargo_home), [&*name]);
        assert!(!full.join(".git/shallow").exists());
    }

    /// A `file://` index is read in place, so cargo's directory is untouched
    /// and new commits are seen without fetching.
    #[tokio::test(flavor = "multi_thread")]
    async fn local_index_is_read_in_place() {
        let upstream = upstream();
        let cargo_home = TempDir::new().unwrap();
        let read_foo = || {
            let remote = local_remote(upstream.url.clone());
            let cargo_home = write_dir(cargo_home.path());
            spawn_blocking(move || {
                let index = GitIndex::new(&remote, Some(&cargo_home)).unwrap();
                assert!(matches!(index.dir, IndexDir::Local));
                assert_eq!(index.config.dl, "https://example.com");
                index
                    .repo
                    .read(index.dir.reference(), Path::new("fo/o/foo"))
                    .unwrap()
            })
        };

        assert_eq!(read_foo().await.unwrap().unwrap(), b"v1");
        commit(upstream.dir.path(), Some("v2"));
        assert_eq!(read_foo().await.unwrap().unwrap(), b"v2");
        assert!(!cargo_home.path().join("registry").exists());
        assert!(!cargo_home.path().join(".package-cache").exists());
    }

    #[test]
    fn garbage_is_bounded_by_the_clone_size() {
        let dir = TempDir::new().unwrap();
        let pack_dir = dir.path().join(".git").join("objects").join("pack");
        fs::create_dir_all(&pack_dir).unwrap();

        let add_pack = |name: &str, size: usize| {
            fs::write(pack_dir.join(format!("pack-{name}.pack")), vec![0; size]).unwrap();
            fs::write(pack_dir.join(format!("pack-{name}.idx")), vec![0; 1000]).unwrap();
        };

        add_pack("clone", 100);
        assert!(!has_too_much_garbage(&NativeFs::default(), dir.path()));
        add_pack("fetch1", 60);
        assert!(!has_too_much_garbage(&NativeFs::default(), dir.path()));
        add_pack("fetch2", 41);
        assert!(has_too_much_garbage(&NativeFs::default(), dir.path()));
    }

    /// The values from cargo's `test_stable_hash` (`SourceId::for_registry`
    /// and `for_alt_registry` hash the same way), and the crates.io git
    /// index's well known `github.com-25cdd57fae9f0462`.
    #[test]
    fn cargo_index_dir_names() {
        let name = |url: &str| cargo_index_dir_name(Url::parse(url).unwrap());

        let crates_io = "github.com-25cdd57fae9f0462";
        assert_eq!(
            name("https://github.com/rust-lang/crates.io-index").unwrap(),
            crates_io
        );
        assert_eq!(
            name("https://github.com/Rust-Lang/crates.io-index.git/").unwrap(),
            crates_io
        );
        assert_eq!(
            name("https://my-crates.io").unwrap(),
            "my-crates.io-b2d65deb64f05373"
        );
        assert_eq!(
            name("https://your-crates.io").unwrap(),
            "your-crates.io-755952de063f5dc4"
        );
        // scp-like, not a URL cargo accepts.
        assert!(Url::parse("git@github.com:rust-lang/crates.io-index").is_err());
    }
}
