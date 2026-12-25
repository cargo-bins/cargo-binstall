//! Concrete Binstall operations.

use std::{ffi::OsString, path::PathBuf, sync::Arc, time::Duration};

use binstalk_types::fs::Fs;
use compact_str::CompactString;
use semver::Version;

use crate::{
    DesiredTargets,
    fetchers::{Data, FetchContext, Fetcher, SignaturePolicy, TargetDataErased},
    helpers::{
        gh_api_client::GhApiClient, jobserver_client::LazyJobserverClient,
        lazy_gh_api_client::LazyGhApiClient, remote::Client,
    },
    manifests::cargo_toml_binstall::PkgOverride,
    registry::ResolvedRegistry,
};

pub mod resolve;

/// Which commit `--git` checks out: the owned version of
/// [`simple_git::GitReference`], so it can be kept in [`Options`].
#[cfg(feature = "git")]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum GitReference {
    /// The commit the remote `HEAD` points to.
    #[default]
    DefaultBranch,
    /// `--branch`
    Branch(CompactString),
    /// `--tag`
    Tag(CompactString),
    /// `--rev`
    Rev(CompactString),
}

#[cfg(feature = "git")]
impl GitReference {
    pub(crate) fn as_borrowed(&self) -> crate::helpers::git::GitReference<'_> {
        use crate::helpers::git::GitReference as Borrowed;

        match self {
            Self::DefaultBranch => Borrowed::DefaultBranch,
            Self::Branch(branch) => Borrowed::Branch(branch),
            Self::Tag(tag) => Borrowed::Tag(tag),
            Self::Rev(rev) => Borrowed::Rev(rev),
        }
    }
}

/// [`Fetcher::new`]
pub type Resolver = fn(
    Client,
    GhApiClient,
    Arc<Data>,
    Arc<TargetDataErased>,
    SignaturePolicy,
    bool,
) -> Arc<dyn Fetcher>;

#[derive(Debug)]
#[non_exhaustive]
pub enum CargoTomlFetchOverride {
    /// Clone the repository at the url and check out the reference.
    #[cfg(feature = "git")]
    Git(crate::helpers::git::GitUrl, GitReference),
    Path(PathBuf),
}

#[derive(Debug)]
pub struct Options {
    /// The file system.
    pub fs: Arc<dyn Fs>,

    pub no_symlinks: bool,
    pub dry_run: bool,
    pub force: bool,
    pub quiet: bool,
    pub locked: bool,
    pub no_track: bool,

    pub cargo_toml_fetch_override: Option<CargoTomlFetchOverride>,
    pub cli_overrides: PkgOverride,
    /// Version of cargo-binstall, for overrides using
    /// `cfg(binstall_version_at_least = "MAJOR.MINOR")`.
    pub binstall_version: Version,

    pub desired_targets: DesiredTargets,
    pub resolvers: Vec<Resolver>,
    pub cargo_install_fallback: bool,

    /// If provided, the names are sorted.
    pub bins: Option<Vec<CompactString>>,

    /// Features to pass to `cargo install` when falling back to installing from source.
    pub features: Option<Vec<CompactString>>,
    /// Pass `--no-default-features` to `cargo install` when falling back to
    /// installing from source.
    pub no_default_features: bool,
    /// Pass `--all-features` to `cargo install` when falling back to
    /// installing from source.
    pub all_features: bool,

    pub temp_dir: PathBuf,
    pub install_path: PathBuf,
    pub has_overriden_install_path: bool,
    pub cargo_root: Option<PathBuf>,
    pub cargo_install_registry: Option<CompactString>,
    pub cargo_install_index: Option<CompactString>,

    /// The cargo to run when falling back to installing from source, looked
    /// up in the `PATH` of the process if it is only a name. Detecting the
    /// targets runs `$CARGO` instead.
    pub cargo: OsString,
    /// `PATH`, searched for other executables with the name of an installed
    /// one.
    pub path_env: Option<OsString>,
    /// `PATHEXT`, only used on Windows, where it has a default.
    pub pathext_env: Option<String>,

    pub client: Client,
    pub gh_api_client: LazyGhApiClient,
    pub jobserver_client: LazyJobserverClient,
    pub registry: ResolvedRegistry,

    pub signature_policy: SignaturePolicy,
    pub disable_telemetry: bool,

    pub maximum_resolution_timeout: Duration,

    /// Shared by the fetchers of all crates, so that crates in the same
    /// repository look it up once.
    pub fetch_context: Arc<FetchContext>,
}

/// The right to install crates to [`Options::install_path`], which
/// [`ResolutionFetch::install`](resolve::ResolutionFetch::install) takes.
///
/// Make it once it is decided to install: nothing before that installs
/// anything. The install path must exist.
#[derive(Clone, Copy, Debug)]
pub struct InstallRoot<'a>(pub(crate) &'a Options);

impl<'a> InstallRoot<'a> {
    /// `None` for a dry run.
    pub fn new(opts: &'a Options) -> Option<Self> {
        (!opts.dry_run).then_some(Self(opts))
    }
}
