//! The bins found in the packages of a crate.

use std::path::Path;

use crate::{errors::Result, fs::WriteDir};

/// The bins found in the packages of a crate, which are installed together.
pub trait Bins: Send + Sync {
    /// The file names of the bins, with `.exe` for Windows, without their
    /// aliases.
    fn names(&self) -> Box<dyn Iterator<Item = &str> + '_>;

    /// The file names of the aliases, which are more links to the bins. Each
    /// is unique, and not the name of a bin.
    fn aliases(&self) -> Box<dyn Iterator<Item = &str> + '_>;

    /// The files on disk that the bins are installed from, once each, with the
    /// name of a bin it is for.
    fn sources(&self) -> Box<dyn Iterator<Item = (&str, &Path)> + Send + '_>;

    /// For each bin, what is shown to the user of where it is installed.
    fn preview_bins(&self) -> Box<dyn Iterator<Item = String> + '_>;

    /// The same for the symlinks to bins that are named with the version.
    fn preview_links(&self) -> Box<dyn Iterator<Item = String> + '_>;

    /// Install the bins, with their links and aliases. It fails if any of
    /// these exists, unless `overwrite`, and leaves what it installed until
    /// then.
    ///
    /// The sources are kept, as other crates may be in the same package.
    fn install(&self, dir: &dyn WriteDir, overwrite: bool) -> Result<()>;
}
