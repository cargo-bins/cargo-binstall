//! The files of an extracted package, as its bins are looked up in it.

use std::{ffi::OsStr, fmt, path::Path, sync::Arc};

use crate::fs::NamedTempFile;

/// How a file in a package is a link to another.
///
/// Ordered by how much it is a file of its own, as `binstalk_bins::link_bins`
/// picks by it which bin of one file the others are linked to, so keep the
/// variants in that order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum LinkKind {
    HardLink,
    Symlink,
}

/// A file in a package.
#[derive(Clone, Debug)]
pub struct PackageFile {
    /// The file on disk, following symlinks. Names of the same file share
    /// it.
    pub source: Arc<NamedTempFile>,
    /// How it is a link in the package, if it is one.
    pub link_kind: Option<LinkKind>,
}

/// The files of an extracted package, by their paths in it.
pub trait PackageFiles: fmt::Debug + Send + Sync {
    /// The names in the dir `path`, following symlinks, or `None` if it is not one.
    fn dir_names(&self, path: &Path) -> Option<Vec<&OsStr>>;

    /// Whether `path` is a dir, following symlinks.
    fn has_dir(&self, path: &Path) -> bool;

    /// The file `path`, or `None` if it is not one. Its
    /// [`PackageFile::source`] is what `path` leads to, following symlinks,
    /// and its [`PackageFile::link_kind`] is what `path` itself is.
    fn package_file(&self, path: &Path) -> Option<PackageFile>;
}
