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
    gh_api_client::{GhRelease, LazyGhApiClient},
    git_refs::RepoTags,
    release_assets::{AssetList, AssetListing},
};
use compact_str::CompactString;
use tokio::{
    sync::{Mutex, OnceCell},
    task::{block_in_place, yield_now},
};
use tracing::{info, trace, warn};
use url::Url;

#[cfg(feature = "sigstore-signing")]
use binstalk_types::fs::{Fs, WriteDir};
use binstalk_types::{
    PackageFiles,
    cargo_toml_binstall::{GithubAttestations, PkgFmt, PkgSigning},
    downloader::{Download, PostRemote},
    errors::Result,
    fs::TempDir,
};

#[cfg(feature = "sigstore-signing")]
use crate::signing::TrustedRoots;
use crate::{RepoInfo, SignaturePolicy, SignatureVerifier, Verified, common::GhReleaseAssets};

/// What the fetchers have in common, and all crates resolved together share, so
/// that what was asked about a repository for one crate isn't asked again for
/// another.
pub struct FetchContext {
    /// The one of `gh_api_client`.
    pub(crate) client: Arc<dyn PostRemote>,
    pub(crate) gh_api_client: LazyGhApiClient,
    pub(crate) signature_policy: SignaturePolicy,
    /// What packages are extracted to, each in a directory of its own.
    temp_dir: Arc<dyn TempDir>,
    /// By the `repository` of the crates' manifests.
    repo_infos: Cells<String, OnceCell<Option<RepoInfo>>>,
    /// By [`RepoInfo::repo`], so that crates whose `repository` points at
    /// a subdirectory of the same repository share them.
    ///
    /// Locked while the git server is asked, so a tag is asked once.
    repo_tags: Cells<Url, Mutex<Tags>>,
    release_artifacts: Cells<GhRelease, OnceCell<GhReleaseAssets>>,
    /// The release asset lists of the git hosting websites.
    asset_lists: Cells<AssetListing, OnceCell<AssetList>>,
    /// Packages extracted so far, so that crates in the same package
    /// download and extract it once.
    packages: Cells<PackageId, OnceCell<Arc<dyn PackageFiles>>>,
    #[cfg(feature = "sigstore-signing")]
    trusted_roots: Arc<TrustedRoots>,
}

#[cfg(test)]
pub(crate) fn temp_dir() -> Arc<dyn TempDir> {
    let dir = std::env::temp_dir();
    Arc::new(
        binstalk::fs::NativeFs::default()
            .create_temp_dir("test", &dir, false)
            .unwrap(),
    )
}

#[cfg(test)]
impl Default for FetchContext {
    fn default() -> Self {
        Self::with_client(Arc::<binstalk_downloader::fake_remote::FakeRemote>::default())
    }
}

impl fmt::Debug for FetchContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchContext").finish_non_exhaustive()
    }
}

impl FetchContext {
    /// Packages are extracted to `temp_dir`, each in a directory of its own.
    pub fn new(
        gh_api_client: LazyGhApiClient,
        signature_policy: SignaturePolicy,
        temp_dir: Arc<dyn TempDir>,
    ) -> Self {
        Self {
            client: gh_api_client.remote_client().clone(),
            gh_api_client,
            signature_policy,
            temp_dir,
            repo_infos: Default::default(),
            repo_tags: Default::default(),
            release_artifacts: Default::default(),
            asset_lists: Default::default(),
            packages: Default::default(),
            #[cfg(feature = "sigstore-signing")]
            trusted_roots: Default::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_client(client: Arc<dyn PostRemote>) -> Self {
        Self::new(
            LazyGhApiClient::new(client, None),
            SignaturePolicy::IfPresent,
            temp_dir(),
        )
    }

    /// Keep the trusted roots of Sigstore, also those of GitHub attestations, in `dir`
    /// between runs. They are updated by each run otherwise.
    #[cfg(feature = "sigstore-signing")]
    pub fn with_sigstore_cache(mut self, fs: Arc<dyn Fs>, dir: Arc<dyn WriteDir>) -> Self {
        self.trusted_roots = Arc::new(TrustedRoots::cached_in(fs, dir));
        self
    }

    #[cfg(feature = "sigstore-signing")]
    pub(crate) fn trusted_roots(&self) -> &Arc<TrustedRoots> {
        &self.trusted_roots
    }

    /// Extract `download` and check it with `verifier`.
    ///
    /// * `dir_prefix` - of the directory it is extracted to, tells which package it is of,
    ///   for `--no-cleanup`. A package of several crates is extracted once, for the first of
    ///   them.
    /// * `package` - how the log calls it, with quotes: `'ripgrep'` or
    ///   `of 'ripgrep' bin 'rg'`.
    pub(crate) async fn extract(
        &self,
        download: Box<dyn Download>,
        pkg_fmt: PkgFmt,
        verifier: &SignatureVerifier,
        dir_prefix: &str,
        package: &str,
    ) -> Result<Arc<dyn PackageFiles>> {
        let dir = block_in_place(|| self.temp_dir.create_temp_dir(dir_prefix));
        // Ends the task if it was cancelled in the meantime.
        yield_now().await;

        let mut data_verifier = verifier.data_verifier();
        let files = download
            .extract(pkg_fmt, dir?, Some(&mut data_verifier))
            .await?;
        trace!("validating signature (if any)");
        if let Some(Verified { info, weak_key }) = data_verifier.finish().await? {
            info!("Verified signature for package {package}: {info}");
            if let Some(weak) = weak_key {
                warn!("Package {package} is signed with {weak}");
            }
        }
        Ok(files)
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

    /// Where the API's answer about the assets of `release` is kept.
    pub(crate) fn release_artifacts(&self, release: &GhRelease) -> Arc<OnceCell<GhReleaseAssets>> {
        self.release_artifacts.get(release)
    }

    /// Where the assets listed at `listing` are kept.
    pub(crate) fn asset_list(&self, listing: &AssetListing) -> Arc<OnceCell<AssetList>> {
        self.asset_lists.get(listing)
    }

    /// Where the package `id` is kept once extracted, so that it is
    /// extracted once for every crate in it: the first to get here extracts
    /// it, and the others wait for that one.
    /// If extracting it for one crate fails, the next tries again.
    pub(crate) fn package(&self, id: &PackageId) -> Arc<OnceCell<Arc<dyn PackageFiles>>> {
        self.packages.get(id)
    }

    /// Remove the packages extracted so far, except the ones still to be
    /// installed, for once no more crates are resolved.
    pub fn clear_packages(&self) {
        self.packages.0.write().unwrap().clear();
    }

    #[cfg(test)]
    /// How many release asset lists were fetched.
    pub(crate) fn asset_lists_len(&self) -> usize {
        self.asset_lists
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
    /// What its signature is checked with, if it is, with `identity`
    /// rendered.
    pub(crate) signing: Option<PkgSigning>,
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
}
