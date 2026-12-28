//! Concrete Binstall operations.

use std::{ffi::OsString, path::PathBuf, sync::Arc, time::Duration};

use binstalk_types::{
    downloader::Remote,
    fetcher::{Fetcher, FindBins},
    fs::{Fs, WriteDir},
};
use compact_str::CompactString;
use semver::Version;

use crate::{
    DesiredTargets, helpers::jobserver_client::LazyJobserverClient,
    manifests::cargo_toml_binstall::PkgOverride, registry::ResolvedRegistry,
};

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

#[derive(Debug)]
pub struct Options {
    /// The file system.
    pub fs: Arc<dyn Fs>,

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
    /// Tried in order, each for all targets.
    pub fetchers: Vec<Arc<dyn Fetcher>>,
    /// Finds the bins in what they fetched.
    pub find_bins: Arc<dyn FindBins>,
    pub cargo_install_fallback: bool,

    pub bins: Option<Vec<CompactString>>,

    /// Features to pass to `cargo install` when falling back to installing from source.
    pub features: Option<Vec<CompactString>>,
    /// Pass `--no-default-features` to `cargo install` when falling back to
    /// installing from source.
    pub no_default_features: bool,
    /// Pass `--all-features` to `cargo install` when falling back to
    /// installing from source.
    pub all_features: bool,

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

    pub client: Arc<dyn Remote>,
    pub jobserver_client: LazyJobserverClient,
    pub registry: ResolvedRegistry,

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
