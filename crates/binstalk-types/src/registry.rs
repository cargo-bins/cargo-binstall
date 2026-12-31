//! The interface to find crates in a registry.

use std::{fmt, path::PathBuf};

use compact_str::CompactString;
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
    /// `version_req`, and [`FoundCrate::manifest`] checks the `name`.
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
    ) -> BoxFuture<'a, Result<FoundCrate>>;

    /// What kind of [`FoundCrate::source`] its crates have.
    fn source_type(&self) -> SourceType;
}

/// A crate version [`Registry::find_crate`] found.
pub struct FoundCrate {
    /// As written in the registry, if known without the manifest.
    pub version: Option<CompactString>,
    /// When it was published (RFC 3339), if the registry records it.
    pub pubtime: Option<CompactString>,
    /// The source to record for it.
    pub source: CrateSource,
    /// Downloads the crate and reads its manifest, inferring all its bins.
    ///
    /// It does nothing until awaited, so the version can be checked first, e.g.
    /// to skip a crate that is already installed without downloading it.
    pub manifest: BoxFuture<'static, Result<CrateManifest>>,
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
