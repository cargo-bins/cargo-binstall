//! The bins found in the packages of a crate.

use std::{ffi::OsStr, path::Path};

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

    /// Log where the bins are installed, and a warning for each of the
    /// [`names`](Self::names) that runs another file than the one installed when
    /// it is looked up in `path`, the value of `PATH`.
    ///
    /// `pathext` is the value of `PATHEXT`, only used on Windows, where it has a
    /// default.
    fn log_preview(&self, fs: &dyn Fs, path: Option<&OsStr>, pathext: Option<&str>);

    /// Install the bins, with their links and aliases. It fails if any of
    /// these exists, unless `overwrite`.
    ///
    /// If one can't be installed, the new files are removed, as no record would
    /// have them. One that replaced a file is kept: that is likely of an older
    /// version, whose record has it.
    ///
    /// The sources are kept, as other crates may be in the same package.
    fn install(&self, fs: &dyn Fs, dir: &dyn WriteDir, overwrite: bool) -> Result<()>;
}
