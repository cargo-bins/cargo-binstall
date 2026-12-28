//! The bins found in the packages of a crate.

use std::{fmt::Display, path::Path};

use crate::{errors::Result, fs::WriteDir};

/// The bins found in the packages of a crate, which are installed together. There
/// is at least one.
pub trait Bins: Send + Sync {
    /// The file names that are installed: of the bins, with `.exe` for Windows,
    /// and of their aliases. Each is unique.
    fn names(&self) -> Box<dyn Iterator<Item = &str> + '_>;

    /// The files on disk that the bins are installed from, once each, with the
    /// name of a bin it is for.
    fn sources(&self) -> Box<dyn Iterator<Item = (&str, &Path)> + Send + '_>;

    /// What is shown to the user of where the bins are installed, each on a new
    /// line, to be put after a heading.
    fn preview_bins(&self) -> Box<dyn Display + '_>;

    /// The same for the symlinks to bins that are named with the version.
    fn preview_links(&self) -> Box<dyn Display + '_>;

    /// Install the bins, with their links and aliases. It fails if any of
    /// these exists, unless `overwrite`, and leaves what it installed until
    /// then.
    ///
    /// The sources are kept, as other crates may be in the same package.
    fn install(&self, dir: &dyn WriteDir, overwrite: bool) -> Result<()>;
}
