//! The bins found in the packages of a crate.

use std::{
    ffi::OsStr,
    path::{Component, Path},
};

use compact_str::CompactString;

use crate::{
    errors::Result,
    fs::{Fs, WriteDir},
};

/// Return true if `name` is safe to use as a file name inside the install dir.
///
/// Bin names come from the crate's `Cargo.toml`, which is controlled by the
/// crate publisher, so they must not contain anything that lets
/// `install_path.join(name)` escape `install_path`: path separators of any
/// platform, `.`/`..`, drive prefixes (`C:`) or NUL.
///
/// The check is the same on every platform so that a name rejected on
/// Windows is also rejected on unix and vice versa.
pub fn is_valid_bin_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
}

/// The bins found in the packages of a crate, which are installed together. There
/// is at least one.
pub trait Bins: Send + Sync {
    /// The names of all files that are installed, with `.exe` for Windows: of the bins,
    /// their aliases and links. Each is unique.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_bin_names() {
        for name in [
            "foo",
            "foo-bar",
            "foo_bar",
            "foo.bar",
            "cargo-binstall",
            "..foo",
            "foo..",
        ] {
            assert!(is_valid_bin_name(name), "{name:?} should be valid");
        }
    }

    #[test]
    fn invalid_bin_names() {
        for name in [
            "",
            ".",
            "..",
            "../foo",
            "../../.bashrc",
            "foo/bar",
            "foo/",
            "/etc/passwd",
            "..\\foo",
            "foo\\bar",
            "C:foo",
            "C:\\Windows\\foo",
            "\\\\server\\share\\foo",
            "foo\0",
        ] {
            assert!(!is_valid_bin_name(name), "{name:?} should be invalid");
        }
    }
}
