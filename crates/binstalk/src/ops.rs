//! Concrete Binstall operations.

use std::{ffi::OsString, path::PathBuf, sync::Arc, time::Duration};

use binstalk_types::{
    cargo_toml_binstall::PkgOverride,
    downloader::Remote,
    fetcher::{Fetcher, FindBins},
    fs::{Fs, WriteDir},
    registry::Registry,
};
use compact_str::CompactString;
use semver::Version;

use crate::{DesiredTargets, helpers::jobserver_client::LazyJobserverClient};

pub mod resolve;

#[cfg(feature = "git")]
pub use binstalk_types::downloader::GitReference;

#[derive(Debug)]
#[non_exhaustive]
pub enum CargoTomlFetchOverride {
    /// Clone the repository at the url and check out the reference.
    #[cfg(feature = "git")]
    Git(url::Url, GitReference),
    Path(PathBuf),
}

/// How to run `cargo install`, for crates without a package.
#[derive(Debug)]
pub struct CargoInstall {
    /// The cargo to run, looked up in the `PATH` of the process if it is only a name.
    /// Detecting the targets runs `$CARGO` instead.
    pub cargo: OsString,
    pub jobserver_client: LazyJobserverClient,

    pub root: PathBuf,
    /// `cargo install` can only install to `root`, so it fails if this is set.
    pub has_overriden_install_path: bool,
    pub registry: Option<CompactString>,
    /// Only used without a `registry`.
    pub index: Option<CompactString>,
    /// Cargo's `min-publish-age`.
    pub min_publish_age: Option<Duration>,

    pub quiet: bool,
    pub locked: bool,
    pub features: Option<Vec<CompactString>>,
    pub no_default_features: bool,
    pub all_features: bool,
}

#[derive(Debug)]
pub struct Options {
    /// The file system.
    pub fs: Arc<dyn Fs>,

    pub dry_run: bool,
    pub force: bool,
    pub no_track: bool,

    pub cargo_toml_fetch_override: Option<CargoTomlFetchOverride>,
    pub cli_overrides: PkgOverride,
    /// Version of cargo-binstall, for overrides using
    /// `cfg(binstall_version_at_least = "MAJOR.MINOR")`.
    pub binstall_version: Version,

    pub desired_targets: DesiredTargets,
    /// Tried in order, each for all targets.
    pub fetchers: Vec<Arc<dyn Fetcher>>,
    /// Finds the bins in what they fetched.
    pub find_bins: Arc<dyn FindBins>,
    /// `None` to not install from source.
    pub cargo_install: Option<CargoInstall>,

    pub bins: Option<Vec<CompactString>>,

    /// `PATH`, searched for other executables with the name of an installed
    /// one.
    pub path_env: Option<OsString>,
    /// `PATHEXT`, only used on Windows, where it has a default.
    pub pathext_env: Option<String>,

    pub client: Arc<dyn Remote>,
    pub registry: Arc<dyn Registry>,

    pub maximum_resolution_timeout: Duration,
}

/// The right to install crates, which
/// [`ResolutionFetch::install`](resolve::ResolutionFetch::install) takes.
///
/// Make it once it is decided to install: nothing before that installs
/// anything. The dir they are installed to must exist.
#[derive(Clone, Copy, Debug)]
pub struct InstallRoot<'a> {
    pub(crate) opts: &'a Options,
    pub(crate) install_dir: &'a dyn WriteDir,
}

impl<'a> InstallRoot<'a> {
    /// `install_dir` writes to the dir that [`Options::find_bins`] finds the bins for.
    /// `None` for a dry run.
    pub fn new(opts: &'a Options, install_dir: &'a dyn WriteDir) -> Option<Self> {
        (!opts.dry_run).then_some(Self { opts, install_dir })
    }
}
