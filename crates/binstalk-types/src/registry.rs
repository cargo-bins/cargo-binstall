//! The interface to find crates in a registry.

use std::{fmt, time::Duration};

use futures_core::future::BoxFuture;
use semver::{Version, VersionReq};

use crate::{cargo_toml_binstall::PkgMeta, crate_info::CrateSource, errors::Result};

/// A registry, shared by all crates resolved together.
pub trait Registry: fmt::Debug + Send + Sync {
    /// Find the latest version of the crate `name` matching `version_req`,
    /// without downloading the crate.
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
    ) -> BoxFuture<'a, Result<Box<dyn FoundCrate>>>;

    /// The source to record for the crates installed from it.
    fn crate_source(&self) -> CrateSource;

    /// Versions published less than this ago are skipped, also to be passed on
    /// to `cargo install`.
    fn min_publish_age(&self) -> Option<Duration>;
}

/// A crate version [`Registry::find_crate`] found.
///
/// Its manifest is only downloaded by [`FoundCrate::fetch_manifest`], so the
/// version can be checked first, e.g. to skip a crate that is already
/// installed without downloading it.
pub trait FoundCrate: fmt::Debug + Send + Sync {
    /// The version, as written in the registry.
    fn version(&self) -> &str;

    /// When it was published (RFC 3339), if the registry records it.
    fn pubtime(&self) -> Option<&str>;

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
    pub bins: Vec<Bin>,
}

/// A bin a crate declares, or that cargo infers from its files.
#[derive(Debug)]
pub struct Bin {
    pub name: String,
    pub required_features: Vec<String>,
}
