//! The interface to find and fetch the packages of crates.

use std::{fmt, path::Path, sync::Arc};

use compact_str::CompactString;
use futures_core::future::BoxFuture;

use crate::{
    bins::Bins,
    cargo_toml_binstall::{PkgMeta, Strategy, TargetTriple},
    crate_info::PkgUrlHint,
    errors::Result,
};

/// Finds the packages of crates in one way, its [`Strategy`]. One is shared by
/// all crates resolved together.
pub trait Fetcher: fmt::Debug + Send + Sync {
    /// Find the package of the crate `data` for the target `target_data`, if
    /// it is available for download.
    ///
    /// This may look for multiple remote targets, and returns the best one,
    /// which [`Found::fetch_bins`] downloads without additional work.
    ///
    /// Must return `None` if no package is available, and reserve errors to
    /// fatal conditions only.
    fn find(
        self: Arc<Self>,
        data: Arc<Data>,
        target_data: Arc<TargetData>,
    ) -> BoxFuture<'static, Result<Option<Box<dyn Found>>>>;

    /// A short human-readable name, must contains only characters
    /// and numbers and it also must be unique.
    fn fetcher_name(&self) -> &'static str;

    /// The strategy used by this fetcher
    fn strategy(&self) -> Strategy;
}

/// A package [`Fetcher::find`] found.
pub trait Found: Send + Sync {
    /// Fetch the package and find the binaries [`Data::bins`] in it, to be
    /// installed to `install_path`. A missing one is an error, unless it is
    /// optional.
    ///
    /// The package is extracted once for all crates in it. When `pkg-url`
    /// contains `{ bin }`, there is one package per binary.
    ///
    /// The bins of the same file in the package, such as a multicall binary
    /// under several names, are installed as links to one of them.
    ///
    /// It is an error too if all of them are optional and none is in the
    /// package.
    fn fetch_bins<'a>(
        &'a mut self,
        install_path: &'a Path,
        no_symlinks: bool,
    ) -> BoxFuture<'a, Result<Box<dyn Bins>>>;

    /// A short human-readable name or descriptor for the package source
    fn source_name(&self) -> CompactString;

    /// Should return true if the remote is from a third-party source
    fn is_third_party(&self) -> bool;

    /// How [`Fetcher::find`] found the package, worth trying first next time,
    /// see [`Data::pkg_url_hint`].
    fn pkg_url_hint(&self) -> Option<PkgUrlHint> {
        None
    }
}

/// The crate to find a package of.
#[derive(Debug)]
pub struct Data {
    pub name: CompactString,
    pub version: CompactString,
    pub repo: Option<String>,
    /// The binaries to install.
    ///
    /// Fetchers that find one package per binary, as with `{ bin }` in
    /// `pkg-url`, need them to know which packages to look for, and find
    /// nothing without them. A package may also be named after the only one.
    pub bins: Vec<BinInfo>,
    /// When the crate version was published, as `pubtime` in the registry
    /// index (RFC 3339). OpenPGP checks the expiry of signatures and keys
    /// then when the package's server doesn't say when it was uploaded.
    pub pubtime: Option<CompactString>,
    /// How a previous version was found, and the target it was found for,
    /// which fetchers try first for that target, before probing everything
    /// else.
    ///
    /// Only candidates rendered with the hint's name match it.
    pub pkg_url_hint: Option<(CompactString, PkgUrlHint)>,
}

impl Data {
    /// Without anything that is optional.
    pub fn new(name: CompactString, version: CompactString, repo: Option<String>) -> Self {
        Self {
            name,
            version,
            repo,
            bins: Vec::new(),
            pubtime: None,
            pkg_url_hint: None,
        }
    }
}

/// A binary to install, see [`Data::bins`].
#[derive(Clone, Debug)]
pub struct BinInfo {
    pub name: CompactString,
    /// The binary's `required-features`: if any, it may be missing.
    pub required_features: Vec<CompactString>,
}

impl BinInfo {
    /// Whether the binary may be missing, as it has `required-features`.
    pub fn optional(&self) -> bool {
        !self.required_features.is_empty()
    }
}

/// The target to find a package for.
#[derive(Clone, Debug)]
pub struct TargetData {
    pub target: String,
    /// `target`, parsed.
    pub triple: TargetTriple,
    /// The crate's metadata for this target.
    pub meta: PkgMeta,
}
