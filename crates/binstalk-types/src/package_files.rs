//! The files of an extracted package, as its bins are looked up in it.

use std::{
    fs::File,
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::Path,
    sync::Arc,
};

use tempfile::NamedTempFile;

/// The content of a file of an extracted package: `len` bytes at `offset`
/// of the file the whole package was extracted to.
#[derive(Debug)]
pub struct StoredFile {
    /// The file every file of the package was written to, one after
    /// another.
    pub arena: Arc<NamedTempFile>,
    pub offset: u64,
    pub len: u64,
}

impl StoredFile {
    /// A reader of the content, with a cursor of its own.
    pub fn reader(&self) -> io::Result<io::Take<File>> {
        let mut file = self.arena.reopen()?;
        file.seek(SeekFrom::Start(self.offset))?;
        Ok(file.take(self.len))
    }

    /// Write the content to `to`, which `io::copy` does in the kernel where
    /// it can, e.g. with `copy_file_range` on Linux, which also shares the
    /// blocks on btrfs and XFS where they line up.
    pub fn copy_to(&self, to: &mut File) -> io::Result<()> {
        // Where `io::copy` can't copy in the kernel, it copies 8 KiB at a
        // time, or into the buffer of a `BufWriter`. Through one, it still
        // copies in the kernel where it can.
        let mut to = BufWriter::with_capacity(1 << 20, to);
        let copied = io::copy(&mut self.reader()?, &mut to)?;
        to.flush()?;
        if copied != self.len {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        Ok(())
    }
}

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
    /// The content of the file, following symlinks. Names of the same file
    /// share it.
    pub source: Arc<StoredFile>,
    /// How it is a link in the package, if it is one.
    pub link_kind: Option<LinkKind>,
}

/// The files of an extracted package, by their paths in it.
pub trait PackageFiles {
    /// Whether `path` is a dir, following symlinks.
    fn has_dir(&self, path: &Path) -> bool;

    /// The file `path`, or `None` if it is not one. Its
    /// [`PackageFile::source`] is what `path` leads to, following symlinks,
    /// and its [`PackageFile::link_kind`] is what `path` itself is.
    fn package_file(&self, path: &Path) -> Option<PackageFile>;
}
