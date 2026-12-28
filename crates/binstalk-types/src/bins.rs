//! The bins found in the packages of a crate.

use std::{
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
};

use compact_str::CompactString;

use crate::{
    errors::Result,
    fs::{Fs, WriteDir},
};

/// The bins found in the packages of a crate, which are installed together. There
/// is at least one.
pub trait Bins: Send + Sync {
    /// The file names that are installed: of the bins, with `.exe` for Windows,
    /// and of their aliases. Each is unique.
    fn names(&self) -> Vec<CompactString>;

    /// The files on disk that the bins are installed from, once each, with the
    /// name of a bin it is for.
    fn sources(&self) -> Box<dyn Iterator<Item = (&str, &Path)> + Send + '_>;

    /// Write what is shown to the user of where the bins are installed, each on a
    /// new line, to be put after a heading.
    fn fmt_bins(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// The same for the symlinks to bins that are named with the version.
    fn fmt_links(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result;

    /// The [`names`](Self::names) for which running them from `path`, the
    /// value of `PATH`, runs another file than the one installed, and that file.
    ///
    /// `pathext` is the value of `PATHEXT`, only used on Windows, where it has a
    /// default.
    fn shadowed(
        &self,
        fs: &dyn Fs,
        path: &OsStr,
        pathext: Option<&str>,
    ) -> Vec<(CompactString, PathBuf)>;

    /// Install the bins, with their links and aliases. It fails if any of
    /// these exists, unless `overwrite`, and leaves what it installed until
    /// then.
    ///
    /// The sources are kept, as other crates may be in the same package.
    fn install(&self, dir: &dyn WriteDir, overwrite: bool) -> Result<()>;
}

impl dyn Bins {
    /// Displays [`Bins::fmt_bins`].
    pub fn preview_bins(&self) -> impl fmt::Display {
        fmt::from_fn(|f| self.fmt_bins(f))
    }

    /// Displays [`Bins::fmt_links`].
    pub fn preview_links(&self) -> impl fmt::Display {
        fmt::from_fn(|f| self.fmt_links(f))
    }
}
