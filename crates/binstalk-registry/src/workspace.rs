use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_types::{
    crate_info::{CrateSource, SourceType},
    downloader::{BoxFuture, GitReference, Remote, Url},
    errors::{Exn, OptionExt, Result},
    fs::{Fs, TempDir},
    registry::{CrateManifest, FoundCrate, Registry},
};
use cargo_toml_workspace::find_manifest_in_workspace;
use compact_str::CompactString;
use normalize_path::NormalizePath;
use semver::{Version, VersionReq};
use tokio::task::{JoinHandle, spawn_blocking};

use crate::common::{is_installed, to_crate_manifest};

/// A crate, or a workspace with crates, on this machine.
#[derive(Debug)]
pub struct WorkspaceRegistry {
    path: PathBuf,
    fs: Arc<dyn Fs>,
}

impl WorkspaceRegistry {
    /// * `path` - of the `Cargo.toml` or its directory.
    pub fn new(path: PathBuf, fs: Arc<dyn Fs>) -> Self {
        Self { path, fs }
    }
}

impl Registry for WorkspaceRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        _version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>> {
        Box::pin(async move {
            let source =
                CrateSource::new(SourceType::Path, path_source_url(&*self.fs, &self.path)?);
            let manifest = load_manifest(name.into(), self.path.clone(), None).await??;

            Ok(found_crate(name, source, manifest, installed))
        })
    }

    fn source_type(&self) -> SourceType {
        SourceType::Path
    }
}

/// A git repository with a crate or a workspace, cloned for each crate.
#[derive(Debug)]
pub struct GitWorkspaceRegistry {
    url: Url,
    reference: GitReference,
    fs: Arc<dyn Fs>,
    client: Arc<dyn Remote>,
}

impl GitWorkspaceRegistry {
    pub fn new(
        url: Url,
        reference: GitReference,
        fs: Arc<dyn Fs>,
        client: Arc<dyn Remote>,
    ) -> Self {
        Self {
            url,
            reference,
            fs,
            client,
        }
    }
}

impl Registry for GitWorkspaceRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        _version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>> {
        Box::pin(async move {
            let git = self
                .client
                .git()
                .ok_or_raise_simple_msg("Built without support for git")?;
            // Cancel git operation if the future is cancelled (dropped).
            let _cancel = git.clone().cancel_on_drop();

            let url = self.url.clone();
            let reference = self.reference.clone();
            let fs = self.fs.clone();
            let (dir, source) = spawn_blocking(move || {
                let dir = fs.create_temp_git_dir()?;
                let commit_hash = git.shallow_clone(&url, &reference, dir.path())?;
                let url = git_source_url(url, &reference, &commit_hash);
                Ok::<_, Exn>((dir, CrateSource::new(SourceType::Git, url)))
            })
            .await??;

            let manifest = load_manifest(name.into(), dir.path().into(), Some(dir)).await??;

            Ok(found_crate(name, source, manifest, installed))
        })
    }

    fn source_type(&self) -> SourceType {
        SourceType::Git
    }
}

/// * `clone` - `path`, if it is a clone, which is removed once this is dropped.
fn load_manifest(
    name: CompactString,
    path: PathBuf,
    clone: Option<Arc<dyn TempDir>>,
) -> JoinHandle<Result<CrateManifest>> {
    spawn_blocking(move || {
        // Checks the file system for the bins, too.
        let (manifest, mut path) = find_manifest_in_workspace(&path, &name)?;
        let mut manifest = to_crate_manifest(manifest)?;
        // Cargo only accepts this name. Compared in any case, as some file
        // systems ignore it; on others cargo gives a clear error.
        let is_cargo_toml = path
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("Cargo.toml"));
        path.pop();
        // A clone is removed before cargo would build it.
        manifest.dir = (clone.is_none() && is_cargo_toml).then_some(path);
        Ok(manifest)
    })
}

/// `None` if that version is `installed`.
fn found_crate(
    name: &str,
    source: CrateSource,
    manifest: CrateManifest,
    installed: Option<&Version>,
) -> Option<FoundCrate> {
    (!is_installed(name, &manifest.version, installed)).then_some(FoundCrate {
        pubtime: None,
        source,
        manifest,
    })
}

/// The source url of a crate installed with `--manifest-path`, like the one
/// cargo writes to `.crates.toml` for `cargo install --path`: the absolute
/// path of the directory.
fn path_source_url(fs: &dyn Fs, manifest_path: &Path) -> Result<Url> {
    // Like cargo, without resolving symlinks.
    let mut path = std::path::absolute(manifest_path)?.normalize();
    if fs.is_file(&path) {
        path.pop();
    }

    Url::from_file_path(&path)
        .ok()
        .ok_or_raise_msg(format_args!(
            "{} cannot be written as a file url",
            path.display()
        ))
}

/// The source url of a crate installed from git, in the format cargo writes
/// to `.crates.toml`: `{url}?branch={branch}#{commit}` (or `tag=`/`rev=`,
/// nothing for the default branch).
fn git_source_url(mut url: Url, reference: &GitReference, commit_hash: &str) -> Url {
    let query = match reference {
        GitReference::DefaultBranch => None,
        GitReference::Branch(branch) => Some(("branch", branch)),
        GitReference::Tag(tag) => Some(("tag", tag)),
        GitReference::Rev(rev) => Some(("rev", rev)),
    };
    if let Some((key, value)) = query {
        url.query_pairs_mut().append_pair(key, value);
    }
    url.set_fragment(Some(commit_hash));
    url
}

#[cfg(test)]
mod tests {
    use binstalk::fs::NativeFs;

    use super::*;

    #[test]
    fn path_source_url_is_the_absolute_dir() {
        let dir = tempfile::TempDir::new().unwrap();
        let manifest = dir.path().join("foo-Cargo.toml");
        std::fs::write(&manifest, "").unwrap();
        let expected = Url::from_file_path(dir.path()).unwrap();

        assert_eq!(
            path_source_url(&NativeFs::default(), dir.path()).unwrap(),
            expected
        );
        assert_eq!(
            path_source_url(&NativeFs::default(), &manifest).unwrap(),
            expected
        );
        assert_eq!(
            path_source_url(
                &NativeFs::default(),
                &dir.path().join("sub/../foo-Cargo.toml")
            )
            .unwrap(),
            expected
        );

        // Tests run in the dir of the crate.
        assert_eq!(
            path_source_url(&NativeFs::default(), Path::new("Cargo.toml")).unwrap(),
            Url::from_file_path(std::env::current_dir().unwrap()).unwrap()
        );
    }

    #[test]
    fn git_source_url_matches_cargo() {
        let url: Url = "https://github.com/cargo-bins/cargo-binstall"
            .parse()
            .unwrap();
        let commit = "0123456789abcdef0123456789abcdef01234567";

        for (reference, expected) in [
            (GitReference::DefaultBranch, ""),
            (GitReference::Branch("main".into()), "?branch=main"),
            (GitReference::Tag("v1.0.0".into()), "?tag=v1.0.0"),
            (GitReference::Rev("abc123".into()), "?rev=abc123"),
            (
                GitReference::Branch("a b/c&d".into()),
                "?branch=a+b%2Fc%26d",
            ),
        ] {
            assert_eq!(
                git_source_url(url.clone(), &reference, commit).as_str(),
                format!("https://github.com/cargo-bins/cargo-binstall{expected}#{commit}"),
                "{reference:?}"
            );
        }
    }
}
