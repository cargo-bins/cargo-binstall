use std::sync::Arc;

use binstalk_downloader::download::ExtractedFiles;
use binstalk_types::cargo_toml_binstall::PkgMeta;
use compact_str::CompactString;

/// A package that a [`Found`](crate::Found) fetched.
#[derive(Debug)]
pub struct Fetched {
    /// The binary it is the package of, when each binary is in its own
    /// package because `pkg-url` contains `{ bin }`. `None` if it provides
    /// all of them.
    ///
    /// Optional binaries whose package was not found have none, see
    /// [`Data::with_bins`](crate::Data::with_bins).
    pub bin: Option<CompactString>,
    /// The metadata to find the binaries in it with, see
    /// [`Found::target_meta`](crate::Found::target_meta).
    pub meta: PkgMeta,
    /// Shared with other crates in the same package.
    pub files: Arc<ExtractedFiles>,
}
