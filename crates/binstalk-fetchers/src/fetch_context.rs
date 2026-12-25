//! What the fetchers learn about repositories, shared by all crates
//! resolved in one run (see [`FetchContext`]): by all targets of a crate,
//! which are tried one after another, by their overrides, by the package
//! named after the crate's binary rather than the crate, and by other
//! crates in the same repository, such as a workspace's crates released
//! together.
//!
//! [`binstalk_git_repo_api`] caches nothing, so nothing outlives the
//! [`FetchContext`].

use std::{
    borrow::Borrow,
    collections::{HashMap, HashSet},
    fmt,
    hash::Hash,
    sync::{Arc, RwLock},
};

use binstalk_git_repo_api::{
    gh_api_client::{GhRelease, ReleaseAssetsPage},
    git_refs::RepoTags,
    release_assets::{AssetList, AssetListing},
};
use compact_str::CompactString;
use tokio::sync::{Mutex, OnceCell};
use url::Url;

use binstalk_types::{
    TempDir, WeakTempDir,
    cargo_toml_binstall::{GithubAttestations, PkgFmt, SigningAlgorithm},
    fs::Fs,
};

use crate::{Extracted, RepoInfo, common::GhReleaseAssets};
#[cfg(test)]
use binstalk_types::errors::FrameExt;

/// Shared by the fetchers of all crates resolved together, through
/// [`Data::new`](crate::Data::new), so that what one crate's fetchers asked
/// about a repository isn't asked again for another crate.
pub struct FetchContext {
    /// The file system packages are extracted to.
    pub(crate) fs: Arc<dyn Fs>,
    /// By the `repository` of the crates' manifests.
    repo_infos: Cells<String, OnceCell<Option<RepoInfo>>>,
    /// By [`RepoInfo::repo`], so that crates whose `repository` points at
    /// a subdirectory of the same repository share them.
    ///
    /// Locked while the git server is asked, so a tag is asked once.
    repo_tags: Cells<Url, Mutex<Tags>>,
    release_assets_pages: Cells<GhRelease, OnceCell<ReleaseAssetsPage>>,
    release_artifacts: Cells<GhRelease, OnceCell<GhReleaseAssets>>,
    /// The release asset lists of git hosting websites other than GitHub.
    asset_lists: Cells<AssetListing, OnceCell<AssetList>>,
    /// Packages extracted so far, so that crates in the same package
    /// download and extract it once.
    packages: Cells<PackageId, OnceCell<Arc<Extracted>>>,
    /// Keep failed extractions rather than removing them, for `--no-cleanup`.
    pub(crate) keep_extracted: bool,
    /// The install's temp dir, which packages are extracted in.
    pub(crate) temp_dir: Option<WeakTempDir>,
}

#[cfg(test)]
impl Default for FetchContext {
    fn default() -> Self {
        Self::new(Arc::new(binstalk::fs::NativeFs::default()))
    }
}

impl fmt::Debug for FetchContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchContext").finish_non_exhaustive()
    }
}

impl FetchContext {
    pub fn new(fs: Arc<dyn Fs>) -> Self {
        Self {
            fs,
            repo_infos: Default::default(),
            repo_tags: Default::default(),
            release_assets_pages: Default::default(),
            release_artifacts: Default::default(),
            asset_lists: Default::default(),
            packages: Default::default(),
            keep_extracted: false,
            temp_dir: None,
        }
    }

    /// Keep failed extractions rather than removing them, for `--no-cleanup`.
    pub fn keep_extracted(mut self, keep: bool) -> Self {
        self.keep_extracted = keep;
        self
    }

    /// The install's temp dir, which packages are extracted in: each is
    /// removed before it, see [`TempDir::removed_before`]. It is not
    /// kept from being removed by this.
    pub fn temp_dir(mut self, temp_dir: &TempDir) -> Self {
        self.temp_dir = Some(temp_dir.downgrade());
        self
    }

    /// Where what is known about the repository `repo` is kept, `None` if
    /// it is no repository the fetchers can use.
    pub(crate) fn repo_info(&self, repo: &str) -> Arc<OnceCell<Option<RepoInfo>>> {
        self.repo_infos.get(repo)
    }

    /// Which release tags exist in `repo`, see [`RepoInfo::repo`].
    pub(crate) fn repo_tags(&self, repo: &Url) -> Arc<Mutex<Tags>> {
        self.repo_tags.get(repo)
    }

    /// Where github.com's asset list of `release` is kept.
    pub(crate) fn release_assets_page(
        &self,
        release: &GhRelease,
    ) -> Arc<OnceCell<ReleaseAssetsPage>> {
        self.release_assets_pages.get(release)
    }

    /// Where the API's answer about the assets of `release` is kept.
    pub(crate) fn release_artifacts(&self, release: &GhRelease) -> Arc<OnceCell<GhReleaseAssets>> {
        self.release_artifacts.get(release)
    }

    /// Where the assets listed at `listing`, on a git hosting website other
    /// than GitHub, are kept.
    pub(crate) fn asset_list(&self, listing: &AssetListing) -> Arc<OnceCell<AssetList>> {
        self.asset_lists.get(listing)
    }

    /// Where the package `id` is kept once extracted, so that it is
    /// extracted once for every crate in it: the first to get here extracts
    /// it, see [`Extracted::extract_to`], and the others wait for that one.
    /// If extracting it for one crate fails, the next tries again.
    pub(crate) fn package(&self, id: &PackageId) -> Arc<OnceCell<Arc<Extracted>>> {
        self.packages.get(id)
    }

    #[cfg(test)]
    /// How many of github.com's asset lists were fetched.
    pub(crate) fn release_assets_pages_len(&self) -> usize {
        self.release_assets_pages
            .0
            .read()
            .unwrap()
            .values()
            .filter(|cell| cell.initialized())
            .count()
    }

    #[cfg(test)]
    pub(crate) fn repo_infos_len(&self) -> usize {
        self.repo_infos.len()
    }

    #[cfg(test)]
    pub(crate) fn release_artifacts_len(&self) -> usize {
        self.release_artifacts.len()
    }
}

/// What [`FetchContext::package`] keeps packages by: two packages with the same id
/// extract to the same files, and only after the same verification, so a
/// package checked against a signing key isn't given to a crate that would
/// check it against another key or not at all.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PackageId {
    pub(crate) url: Url,
    pub(crate) pkg_fmt: PkgFmt,
    /// The algorithm and public key its signature is checked with, if it is.
    /// For Sigstore, the rendered identity and the issuer, on two lines.
    pub(crate) signing: Option<(SigningAlgorithm, Box<str>)>,
    /// Whether its GitHub attestations are checked too.
    pub(crate) github_attestations: GithubAttestations,
}

/// Which release tags exist, from the repository's git server.
#[derive(Debug, Default)]
pub(crate) struct Tags {
    /// Every tag asked about so far.
    known: Option<RepoTags>,
    /// The git server could not tell, so it isn't asked again.
    failed: bool,
}

impl Tags {
    /// The ones of `tags` the git server wasn't asked about yet, none if it
    /// can't tell.
    pub(crate) fn unasked<'a>(
        &self,
        tags: impl IntoIterator<Item = &'a str>,
    ) -> HashSet<CompactString> {
        if self.failed {
            return HashSet::new();
        }
        tags.into_iter()
            .filter(|tag| self.exists(tag).is_none())
            .map(CompactString::from)
            .collect()
    }

    /// Keep what the git server answered, `None` if it couldn't tell.
    pub(crate) fn add(&mut self, tags: Option<RepoTags>) {
        match (tags, &mut self.known) {
            (None, _) => self.failed = true,
            (Some(tags), Some(known)) => known.merge(tags),
            (Some(tags), known @ None) => *known = Some(tags),
        }
    }

    /// Whether `tag` exists, `None` if the git server wasn't asked about it.
    pub(crate) fn exists(&self, tag: &str) -> Option<bool> {
        self.known.as_ref()?.exists(tag)
    }
}

/// A `V` per key, created on first use and shared by everyone who looks it
/// up, so that what it holds is fetched once however many look it up at
/// once.
struct Cells<K, V>(RwLock<HashMap<K, Arc<V>>>);

impl<K, V> Default for Cells<K, V> {
    fn default() -> Self {
        Self(RwLock::default())
    }
}

impl<K: Eq + Hash, V: Default> Cells<K, V> {
    fn get<Q>(&self, key: &Q) -> Arc<V>
    where
        K: Borrow<Q>,
        Q: Eq + Hash + ToOwned<Owned = K> + ?Sized,
    {
        if let Some(cell) = self.0.read().unwrap().get(key) {
            return Arc::clone(cell);
        }
        Arc::clone(self.0.write().unwrap().entry(key.to_owned()).or_default())
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.0.read().unwrap().len()
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use std::path::{Path, PathBuf};

    use binstalk_downloader::download::ExtractedFiles;
    use binstalk_types::errors::Result;
    use futures_util::TryFutureExt;

    async fn extract_once<F: Future<Output = Result<ExtractedFiles>>>(
        context: &FetchContext,
        id: PackageId,
        dst: &Path,
        extract: impl FnOnce(PathBuf) -> F,
    ) -> Result<Arc<Extracted>> {
        context
            .package(&id)
            .get_or_try_init(|| Extracted::extract_to(context, dst, extract).map_ok(Arc::new))
            .await
            .cloned()
    }

    #[test]
    fn test_tags_failed() {
        let mut tags = Tags::default();
        assert_eq!(tags.unasked(["v1.0.0"]).len(), 1);
        assert_eq!(tags.exists("v1.0.0"), None);

        // The git server couldn't tell: it isn't asked again.
        tags.add(None);
        assert!(tags.unasked(["v1.0.0", "v2.0.0"]).is_empty());
        assert_eq!(tags.exists("v1.0.0"), None);
    }

    #[test]
    fn failed_extraction_is_removed_and_retried() {
        let root = TempDir::new().unwrap();
        // Without `temp_dir`: extracted next to `dst`.
        let context = FetchContext::default();
        let id = PackageId {
            url: Url::parse("https://example.com/pkg.tgz").unwrap(),
            pkg_fmt: PkgFmt::Tgz,
            signing: None,
            github_attestations: GithubAttestations::No,
        };
        let dst = root.path().join("a");

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let err = extract_once(&context, id.clone(), &dst, async |dir| {
                std::fs::create_dir(&dir).unwrap();
                std::fs::write(dir.join("partial"), b"x").unwrap();
                Err(crate::missing_signature())
            })
            .await
            .unwrap_err();
            assert_eq!(err.to_string(), "No signature present", "{err:?}");

            // Not cached: the next crate tries again.
            let err = extract_once(&context, id, &dst, async |_| {
                Err(crate::invalid_signature(&"test"))
            })
            .await
            .unwrap_err();
            assert!(err.contains::<crate::InvalidSignature>(), "{err:?}");
        });
        // Waits for the removals on the blocking pool.
        drop(rt);
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }

    #[test]
    fn cancelled_extraction_is_removed() {
        let root = TempDir::new().unwrap();
        let context = Arc::new(FetchContext::default().temp_dir(&root));
        let dst = root.path().join("a");

        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        rt.block_on(async {
            let (tx, rx) = tokio::sync::oneshot::channel();
            let task = tokio::spawn(async move {
                let id = PackageId {
                    url: Url::parse("https://example.com/pkg.tgz").unwrap(),
                    pkg_fmt: PkgFmt::Tgz,
                    signing: None,
                    github_attestations: GithubAttestations::No,
                };
                extract_once(&context, id, &dst, async |dir| {
                    std::fs::create_dir(&dir).unwrap();
                    tx.send(()).unwrap();
                    std::future::pending().await
                })
                .await
            });
            rx.await.unwrap();
            task.abort();
            assert!(task.await.unwrap_err().is_cancelled());
        });
        // Waits for the removal on the blocking pool.
        drop(rt);
        assert!(std::fs::read_dir(root.path()).unwrap().next().is_none());
    }
}
