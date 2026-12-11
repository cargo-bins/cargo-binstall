//! What extraction does to the file system, behind [`ExtractFs`], so that what
//! an archive may write is decided in one place and each extractor only says
//! what the archive holds.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
};

use normalize_path::NormalizePath;
use tracing::warn;

use super::{
    UnpackBudget, UnpackLimit,
    extracted_files::{ExtractedFiles, ExtractedFilesEntry},
};

/// The file system [`Download::and_extract`](super::Download::and_extract)
/// extracts to, such as [`ExtractDir`].
///
/// Paths and symlink targets are the ones the archive names, relative to the
/// extraction root, and are NOT checked: they may contain `..`, be absolute,
/// or be very long (zip entries with `..` are dropped before they get here,
/// tar ones are not). The implementation decides whether and where each one
/// lands, and skips what it refuses, so an extractor doesn't check them
/// itself.
///
/// The methods are called on a blocking thread. An error made with
/// `io::Error::other(DownloadError::UnpackLimitExceeded { .. })` is returned
/// as that [`DownloadError`](super::DownloadError).
pub trait ExtractFs {
    /// Create the directory `path`, with its parents.
    fn create_dir(&mut self, path: &Path) -> io::Result<()>;

    /// Create the file `path`, with its parents, replacing whatever is already
    /// there, and fill it with `content`.
    fn write_file(&mut self, path: &Path, content: &mut dyn Read) -> io::Result<()>;

    /// Create `path` as a symlink to `target`, which is relative to the
    /// directory `path` is in, replacing whatever is already there.
    fn symlink(&mut self, path: &Path, target: &Path) -> io::Result<()>;

    /// Copy `content` to an unnamed temporary file outside the extracted tree,
    /// for an archive that has to be read out of order.
    fn spool(&mut self, content: &mut dyn Read) -> io::Result<File>;
}

/// [`ExtractFs`] for a directory on disk.
///
/// Only files are written to it, each as a plain file of its own, named in
/// the order they come in, so nothing in the archive decides where on disk
/// anything goes. The tree the archive describes, with its dirs and symlinks,
/// is kept in [`ExtractedFiles`] instead. What it writes, and keeps of that
/// tree, is capped by an [`UnpackLimit`].
#[derive(Debug)]
pub struct ExtractDir {
    root: PathBuf,
    files_written: u32,
    budget: UnpackBudget,
    extracted_files: ExtractedFiles,
}

impl ExtractDir {
    /// Extract to `root`, which is created when the first file is written,
    /// up to `limit`, such as the [`Client::unpack_limit`](crate::remote::Client::unpack_limit)
    /// of the client downloading.
    pub fn new(root: &Path, limit: UnpackLimit) -> Self {
        Self {
            root: root.to_owned(),
            files_written: 0,
            budget: UnpackBudget::new(limit),
            extracted_files: ExtractedFiles::new(root),
        }
    }

    /// The tree of what was extracted.
    pub fn into_extracted_files(self) -> ExtractedFiles {
        self.extracted_files
    }

    /// Add `entry` as `name`, taking what that keeps in memory from the
    /// budget too, as nothing on disk limits it any more.
    fn add(&mut self, name: &Path, entry: ExtractedFilesEntry) -> io::Result<()> {
        let added = self.extracted_files.add(name, entry);
        io::copy(
            &mut io::repeat(0).take(added),
            &mut self.budget.writer(io::sink()),
        )?;
        Ok(())
    }
}

/// `path` relative to the extraction root, or `None` if it points outside
/// or at the root itself.
fn entry_name(path: &Path) -> Option<PathBuf> {
    // Nothing on disk limits names any more, so keep to Linux's `PATH_MAX`,
    // which also keeps the tree of `ExtractedFiles` from getting too deep.
    if path.as_os_str().len() > 4096 {
        warn!("Skip archive entry with a name longer than 4096 bytes");
        return None;
    }

    // Like tar does, take a rooted path as relative to the extraction root.
    let path: PathBuf = path
        .components()
        .filter(|c| !matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();

    let Some(name) = path.try_normalize() else {
        warn!(
            "Skip archive entry {} pointing outside, report to packager please",
            path.display()
        );
        return None;
    };
    // Such as tar's `./`, which needs nothing done.
    (name != Path::new(".")).then_some(name)
}

impl ExtractFs for ExtractDir {
    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        match entry_name(path) {
            Some(name) => self.add(&name, ExtractedFilesEntry::Dir(Default::default())),
            None => Ok(()),
        }
    }

    fn write_file(&mut self, path: &Path, content: &mut dyn Read) -> io::Result<()> {
        let Some(name) = entry_name(path) else {
            return Ok(());
        };

        if self.files_written == 0 {
            fs::create_dir_all(&self.root)?;
        }
        let n = self.files_written;
        self.files_written = n
            .checked_add(1)
            .ok_or_else(|| io::Error::other("too many files in the archive"))?;

        let file = File::create_new(self.extracted_files.stored_at(n))?;
        let mut file = io::BufWriter::with_capacity(64 << 10, self.budget.writer(file));
        io::copy(content, &mut file)?;
        file.flush()?;
        drop(file);

        self.add(&name, ExtractedFilesEntry::File(n))
    }

    fn symlink(&mut self, path: &Path, target: &Path) -> io::Result<()> {
        match entry_name(path) {
            Some(name) => self.add(&name, ExtractedFilesEntry::Symlink(target.into())),
            None => Ok(()),
        }
    }

    fn spool(&mut self, content: &mut dyn Read) -> io::Result<File> {
        // The spool is written to disk too, and reqwest has already undone any
        // `Content-Encoding`, so it is counted like the files extracted from it.
        let mut spool =
            io::BufWriter::with_capacity(64 << 10, self.budget.writer(tempfile::tempfile()?));
        io::copy(content, &mut spool)?;
        Ok(spool
            .into_inner()
            .map_err(io::IntoInnerError::into_error)?
            .into_inner())
    }
}

/// An [`ExtractFs`] that keeps what is written in memory, as named by the
/// archive, for testing extractors without a policy in the way.
#[cfg(test)]
pub(super) mod mem {
    use std::collections::BTreeMap;

    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum Node {
        Dir,
        File(Vec<u8>),
        Symlink(PathBuf),
    }

    #[derive(Debug, Default)]
    pub(crate) struct MemFs(pub(crate) BTreeMap<PathBuf, Node>);

    impl ExtractFs for MemFs {
        fn create_dir(&mut self, path: &Path) -> io::Result<()> {
            self.0.insert(path.into(), Node::Dir);
            Ok(())
        }

        fn write_file(&mut self, path: &Path, content: &mut dyn Read) -> io::Result<()> {
            let mut data = Vec::new();
            content.read_to_end(&mut data)?;
            self.0.insert(path.into(), Node::File(data));
            Ok(())
        }

        fn symlink(&mut self, path: &Path, target: &Path) -> io::Result<()> {
            self.0.insert(path.into(), Node::Symlink(target.into()));
            Ok(())
        }

        fn spool(&mut self, content: &mut dyn Read) -> io::Result<File> {
            let mut spool = tempfile::tempfile()?;
            io::copy(content, &mut spool)?;
            Ok(spool)
        }
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::TempDir;

    use super::*;
    use crate::download::UnpackLimit;

    fn extract_dir(root: &Path) -> ExtractDir {
        ExtractDir::new(root, UnpackLimit::DEFAULT)
    }

    fn read(files: &ExtractedFiles, path: &str) -> Vec<u8> {
        fs::read(files.get_file(Path::new(path)).unwrap()).unwrap()
    }

    #[test]
    fn root_is_created_on_first_write() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");

        let mut dir = extract_dir(&root);
        dir.create_dir(Path::new("d")).unwrap();
        assert!(!root.exists());

        dir.write_file(Path::new("d/f"), &mut &b"x"[..]).unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "d/f"), b"x");
    }

    #[test]
    fn only_plain_files_are_written_inside_the_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("out");

        let mut dir = extract_dir(&root);
        for path in ["../x", "a/../../x", "/abs/f", "a/./../b", ".", ""] {
            dir.write_file(Path::new(path), &mut &b"x"[..]).unwrap();
        }
        dir.create_dir(Path::new("d")).unwrap();
        dir.symlink(Path::new("l"), Path::new("b")).unwrap();

        let files = dir.into_extracted_files();
        assert_eq!(read(&files, "abs/f"), b"x");
        assert_eq!(read(&files, "b"), b"x");
        assert_eq!(
            files.get_file(Path::new("l")),
            files.get_file(Path::new("b"))
        );
        assert!(files.get_dir(Path::new("d")).is_some());

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        for entry in fs::read_dir(&root).unwrap() {
            assert!(entry.unwrap().file_type().unwrap().is_file());
        }
    }

    /// Should the root have something in it already, such as a symlink
    /// leading out, nothing is written through it.
    #[cfg(unix)]
    #[test]
    fn nothing_is_written_through_what_is_in_the_root() {
        let tmp = TempDir::new().unwrap();
        let (root, outside) = (tmp.path().join("out"), tmp.path().join("outside"));
        fs::create_dir_all(&root).unwrap();
        fs::write(&outside, b"original").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("0")).unwrap();

        extract_dir(&root)
            .write_file(Path::new("f"), &mut &b"x"[..])
            .unwrap_err();

        assert_eq!(fs::read(&outside).unwrap(), b"original");
    }

    #[test]
    fn later_file_replaces_earlier_one() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        dir.write_file(Path::new("f"), &mut &b"1"[..]).unwrap();
        dir.write_file(Path::new("f"), &mut &b"2"[..]).unwrap();

        assert_eq!(read(&dir.into_extracted_files(), "f"), b"2");
    }

    #[test]
    fn files_and_spool_share_the_budget() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::new(10));

        dir.spool(&mut &[0; 6][..]).unwrap();
        dir.write_file(Path::new("f"), &mut &[0; 5][..])
            .unwrap_err();
    }

    #[test]
    fn the_tree_draws_from_the_budget() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::new(600));

        // About 256 bytes for each entry, plus its name and symlink target.
        dir.create_dir(Path::new("dddd")).unwrap();
        dir.create_dir(Path::new("dddd")).unwrap();
        dir.symlink(Path::new("l"), Path::new("tttt")).unwrap();
        dir.symlink(Path::new("m"), Path::new(&"t".repeat(100)))
            .unwrap_err();
    }

    /// Nothing on disk limits how long and deep a name is, so one that is
    /// too long is skipped, and one as deep as can be is quick to add, look
    /// up and drop, even on a thread with a small stack.
    #[test]
    fn long_and_deep_names() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        let too_long = "a/".repeat(2048) + "f";
        dir.write_file(Path::new(&too_long), &mut &b"x"[..])
            .unwrap();
        let deep = "a/".repeat(2047) + "f";
        dir.write_file(Path::new(&deep), &mut &b"x"[..]).unwrap();

        let files = dir.into_extracted_files();
        assert!(!files.has_file(Path::new(&too_long)));
        assert!(files.has_file(Path::new(&deep)));

        std::thread::Builder::new()
            .stack_size(256 << 10)
            .spawn(move || drop(files))
            .unwrap()
            .join()
            .unwrap();
    }
}
