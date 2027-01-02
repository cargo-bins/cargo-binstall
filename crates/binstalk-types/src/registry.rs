//! The interface to find crates in a registry.

use std::{fmt, path::PathBuf};

use compact_str::CompactString;
use futures_core::future::BoxFuture;
use semver::{Version, VersionReq};

use crate::{
    SecretString,
    cargo_toml_binstall::PkgMeta,
    crate_info::CrateSource,
    errors::{Error, Result},
    fetcher::BinInfo,
};

/// A registry, shared by all crates resolved together.
pub trait Registry: fmt::Debug + Send + Sync {
    /// Find the latest version of the crate `name` matching `version_req` and
    /// read its manifest.
    ///
    /// Returns `None` if that version is `installed`, and logs that, without
    /// downloading the crate if the registry has an index.
    ///
    /// A workspace, a local one or from git, has one version, so it ignores
    /// `version_req`.
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>>;
}

/// A crate version [`Registry::find_crate`] found.
#[derive(Debug)]
pub struct FoundCrate {
    /// When it was published (RFC 3339), if the registry records it.
    pub pubtime: Option<CompactString>,
    /// The source to record for it.
    pub source: CrateSource,
    pub manifest: CrateManifest,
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

/// Gets the token of a registry, once the registry asks for one.
pub trait CredentialProvider: fmt::Debug + Send + Sync {
    /// The whole `Authorization` header, or `None` if there is none for the
    /// registry.
    ///
    /// Called before every request that needs it, for all crates, so keep what it
    /// gave while it is valid, also a failure.
    ///
    /// * `unauthorized` - The error of the request the registry refused, `None`
    ///   if it asked for a token in its config.
    fn get_token<'a>(
        &'a self,
        unauthorized: Option<&'a Error>,
    ) -> BoxFuture<'a, Result<Option<SecretString>>>;
}
