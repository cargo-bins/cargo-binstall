//! The interface to find crates in a registry.

use std::{fmt, path::PathBuf};

use futures_core::future::BoxFuture;
use semver::{Version, VersionReq};

use crate::{
    cargo_toml_binstall::PkgMeta,
    crate_info::{CrateSource, SourceType},
    errors::Result,
    fetcher::BinInfo,
};

/// A registry, shared by all crates resolved together.
pub trait Registry: fmt::Debug + Send + Sync {
    /// Find the latest version of the crate `name` matching `version_req`,
    /// without downloading the crate.
    ///
    /// A workspace, a local one or from git, has one version, so it ignores
    /// `version_req`, and [`FoundCrate::fetch_manifest`] checks the `name`.
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
    ) -> BoxFuture<'a, Result<Box<dyn FoundCrate>>>;

    /// What kind of [`FoundCrate::source`] its crates have.
    fn source_type(&self) -> SourceType;
}

/// A crate version [`Registry::find_crate`] found.
///
/// Its manifest is only downloaded by [`FoundCrate::fetch_manifest`], so the
/// version can be checked first, e.g. to skip a crate that is already
/// installed without downloading it.
pub trait FoundCrate: fmt::Debug + Send + Sync {
    /// The version, as written in the registry, if known without the manifest.
    fn version(&self) -> Option<&str>;

    /// When it was published (RFC 3339), if the registry records it.
    fn pubtime(&self) -> Option<&str>;

    /// The source to record for it.
    fn source(&self) -> CrateSource;

    /// Download the crate and read its manifest, inferring all its bins.
    fn fetch_manifest(self: Box<Self>) -> BoxFuture<'static, Result<CrateManifest>>;
}

/// What is used of the `Cargo.toml` of a crate.
#[derive(Debug)]
pub struct CrateManifest {
    pub version: Version,
    pub repository: Option<String>,
    /// `package.metadata.binstall`
    pub meta: PkgMeta,
    /// The bins it declares, or that cargo infers from its files.
    pub bins: Vec<BinInfo>,
    /// The directory of the crate, if cargo can build it from there.
    pub dir: Option<PathBuf>,
}
