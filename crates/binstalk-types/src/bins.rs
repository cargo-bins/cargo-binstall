//! The bins found in the packages of a crate.

use std::path::{Path, PathBuf};

use crate::{errors::Result, fs::WriteDir};

/// A bin of [`Bins`], and where it is installed.
#[derive(Clone, Copy, Debug)]
pub struct Bin<'a> {
    /// The file name to run it by, with `.exe` for Windows.
    pub name: &'a str,
    /// The file on disk that it is installed from.
    pub source: &'a Path,
    pub dest: &'a Path,
    /// The symlink to `dest`, if `dest` is named with the version.
    pub link: Option<&'a Path>,
    /// More symlinks to `dest`. Each has a file name, which no other bin or
    /// alias of the [`Bins`] has.
    pub aliases: &'a [PathBuf],
    /// What `link` and `aliases` are made to point at: `dest`, or a relative
    /// path to it.
    pub link_target: &'a Path,
}

/// The bins found in the packages of a crate, which are installed together.
pub trait Bins: Send + Sync {
    /// All of them. The ones of the same file are next to each other, with
    /// the same [`Bin::source`].
    fn list(&self) -> Vec<Bin<'_>>;

    /// Install them, with their links and aliases. It fails if any of these
    /// exists, unless `overwrite`, and leaves what it installed until then.
    ///
    /// The sources are kept, as other crates may be in the same package.
    fn install(&self, dir: &dyn WriteDir, overwrite: bool) -> Result<()>;
}
