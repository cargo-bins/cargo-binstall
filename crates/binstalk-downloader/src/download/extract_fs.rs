//! What extraction does to the file system, behind [`ExtractFs`], so that what
//! an archive may write is decided in one place and each extractor only says
//! what the archive holds.

use std::{
    collections::HashMap,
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
/// Entries, and what symlinks lead to, are named by an [`EntryName`], which
/// is always inside the extraction root.
///
/// The methods are called on a blocking thread. An error made with
/// `io::Error::other(DownloadError::UnpackLimitExceeded { .. })` is returned
/// as that [`DownloadError`](super::DownloadError).
pub trait ExtractFs {
    /// Create the directory `name`, with its parents.
    fn create_dir(&mut self, name: &EntryName) -> io::Result<()>;

    /// Create the file `name`, with its parents, replacing a file or symlink
    /// already there, and fill it with `content`.
    fn write_file(&mut self, name: &EntryName, content: &mut dyn Read) -> io::Result<()>;

    /// Create `name` as a symlink to `target`, as [`EntryName::resolve`]
    /// gives it (so `..` in it is resolved by name, not through symlinks),
    /// replacing a file or symlink already there.
    fn symlink(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()>;

    /// Create `name` as another name of the file or symlink `target` itself
    /// (not what a symlink leads to), which is extracted already, replacing
    /// a file or symlink already there, as a tar hard link does.
    fn hard_link(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()>;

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
    /// How many names the files with more than one, through hard links,
    /// have.
    names: HashMap<u32, u32>,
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
            names: HashMap::new(),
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
    fn add(&mut self, name: &EntryName, entry: ExtractedFilesEntry) -> io::Result<()> {
        let (added, replaced) = self.extracted_files.add(name, entry)?;
        if let Some(n) = replaced {
            // So that the same name over and over leaves one file, as when
            // written in place, once the file has no other name.
            match self.names.get_mut(&n) {
                Some(names) if *names > 1 => *names -= 1,
                _ => {
                    self.names.remove(&n);
                    fs::remove_file(self.extracted_files.stored_at(n))?;
                }
            }
        }
        self.budget.take(added)
    }
}

/// The name of an archive entry, relative to the extraction root: normalized,
/// so without `.` or `..`, not the root itself, and at most 4096 bytes long.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct EntryName(PathBuf);

impl EntryName {
    /// `path`, as an archive names it, normalized, or `None`, with a
    /// warning, if it is absolute, points outside of the extraction root,
    /// or is too long. Also `None` for the root itself, such as tar's `./`,
    /// which needs nothing done.
    pub fn new(path: &Path) -> Option<Self> {
        let name = Self::normalize(path);
        if name.is_none() && path.try_normalize().is_none_or(|p| p != Path::new(".")) {
            warn!(
                "Skip archive entry {} that is too long, absolute or points outside, report to packager please",
                path.display()
            );
        }
        name
    }

    /// `path` normalized, or `None` if it is not an entry name.
    pub(super) fn normalize(path: &Path) -> Option<Self> {
        // Nothing on disk limits names any more, so keep to Linux's
        // `PATH_MAX`, which also keeps the dirs `ExtractedFiles` adds for one
        // in check.
        if path.as_os_str().len() > 4096 {
            return None;
        }

        // On Windows, a name in the middle such as `C:y` is a drive once
        // pushed, which replaces the whole path, so check what comes out too.
        let name = path.try_normalize().filter(|name| {
            name.components()
                .all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
        })?;
        (name != Path::new(".")).then_some(Self(name))
    }

    /// The entry a symlink named `self` leads to, with `target` relative to
    /// the dir it is in, or `None`, with a warning, if `target` is empty,
    /// too long, or leads to the root or outside of it.
    ///
    /// `..` in `target` is resolved by name, so `s/../f` is `f` even if `s`
    /// is a symlink.
    pub fn resolve(&self, target: &Path) -> Option<Self> {
        // An entry is never the root, so it always has a parent.
        let resolved = self
            .0
            .parent()
            .filter(|_| !target.as_os_str().is_empty())
            .and_then(|dir| Self::normalize(&dir.join(target)));
        if resolved.is_none() {
            warn!(
                "Skip archive symlink {} to {} that is empty, too long, or leads to the root or outside, report to packager please",
                self.0.display(),
                target.display()
            );
        }
        resolved
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for EntryName {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl ExtractFs for ExtractDir {
    fn create_dir(&mut self, name: &EntryName) -> io::Result<()> {
        self.add(name, ExtractedFilesEntry::Dir)
    }

    fn write_file(&mut self, name: &EntryName, content: &mut dyn Read) -> io::Result<()> {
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

        self.add(name, ExtractedFilesEntry::File(n))
    }

    fn symlink(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
        self.add(name, ExtractedFilesEntry::Symlink(target.as_path().into()))
    }

    fn hard_link(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
        // `target` itself, as `link(2)` does on Linux, without following
        // symlinks, which would make each hard link cost a lookup the archive
        // can make slow.
        let entry = match self.extracted_files.entry(target.as_path()) {
            Some(entry @ (ExtractedFilesEntry::File(_) | ExtractedFilesEntry::HardLink { .. })) => {
                let n = entry.stored().unwrap();
                // A link to a link links to the same name, so that each
                // links to the first name of the file.
                let to = match entry {
                    ExtractedFilesEntry::HardLink { to, .. } => to.clone(),
                    _ => target.as_path().into(),
                };
                // Counted before `add`, which may replace the same file at `name`.
                *self.names.entry(n).or_insert(1) += 1;
                ExtractedFilesEntry::HardLink { n, to }
            }
            Some(ExtractedFilesEntry::Symlink(to)) => ExtractedFilesEntry::Symlink(to.clone()),
            _ => {
                warn!(
                    "Skip archive hard link {} to {}, which is not a file or symlink extracted before, report to packager please",
                    name.as_path().display(),
                    target.as_path().display()
                );
                return Ok(());
            }
        };
        self.add(name, entry)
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
        HardLink(PathBuf),
    }

    #[derive(Debug, Default)]
    pub(crate) struct MemFs(pub(crate) BTreeMap<PathBuf, Node>);

    impl ExtractFs for MemFs {
        fn create_dir(&mut self, name: &EntryName) -> io::Result<()> {
            self.0.insert(name.as_path().into(), Node::Dir);
            Ok(())
        }

        fn write_file(&mut self, name: &EntryName, content: &mut dyn Read) -> io::Result<()> {
            let mut data = Vec::new();
            content.read_to_end(&mut data)?;
            self.0.insert(name.as_path().into(), Node::File(data));
            Ok(())
        }

        fn symlink(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
            self.0.insert(
                name.as_path().into(),
                Node::Symlink(target.as_path().into()),
            );
            Ok(())
        }

        fn hard_link(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
            self.0.insert(
                name.as_path().into(),
                Node::HardLink(target.as_path().into()),
            );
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
    use crate::download::{ExtractedFile, UnpackLimit};

    fn name(path: &str) -> EntryName {
        EntryName::new(Path::new(path)).unwrap()
    }

    fn extract_dir(root: &Path) -> ExtractDir {
        ExtractDir::new(root, UnpackLimit::DEFAULT)
    }

    fn read(files: &ExtractedFiles, path: &str) -> Vec<u8> {
        fs::read(files.stored_file(Path::new(path)).unwrap()).unwrap()
    }

    #[test]
    fn root_is_created_on_first_write() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");

        let mut dir = extract_dir(&root);
        dir.create_dir(&name("d")).unwrap();
        assert!(!root.exists());

        dir.write_file(&name("d/f"), &mut &b"x"[..]).unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "d/f"), b"x");
    }

    #[test]
    fn only_plain_files_are_written_inside_the_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("out");

        let mut dir = extract_dir(&root);
        dir.write_file(&name("a/./../b"), &mut &b"x"[..]).unwrap();
        dir.create_dir(&name("d")).unwrap();
        dir.symlink(&name("l"), &name("b")).unwrap();

        let files = dir.into_extracted_files();
        assert_eq!(read(&files, "b"), b"x");
        assert_eq!(
            files.stored_file(Path::new("l")),
            files.stored_file(Path::new("b"))
        );
        assert!(files.get_dir(Path::new("d")).is_some());

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        for entry in fs::read_dir(&root).unwrap() {
            assert!(entry.unwrap().file_type().unwrap().is_file());
        }
    }

    #[test]
    fn entry_names_stay_inside_the_root() {
        for path in ["../x", "a/../../x", "/abs/f", ".", "", "./"] {
            assert_eq!(EntryName::new(Path::new(path)), None, "{path}");
        }
        assert_eq!(name("./a/./../b/").as_path(), Path::new("b"));

        // Nothing on disk limits how long a name is any more.
        let too_long = "a/".repeat(2048) + "f";
        assert_eq!(EntryName::new(Path::new(&too_long)), None);
        assert!(EntryName::new(Path::new(&too_long[2..])).is_some());
    }

    #[cfg(windows)]
    #[test]
    fn drives_in_the_middle_of_a_name_are_refused() {
        for path in ["x/C:y", "x/C:/y", r"x\C:y"] {
            assert_eq!(EntryName::new(Path::new(path)), None, "{path}");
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
            .write_file(&name("f"), &mut &b"x"[..])
            .unwrap_err();

        assert_eq!(fs::read(&outside).unwrap(), b"original");
    }

    #[test]
    fn replaced_files_are_removed() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        dir.write_file(&name("f"), &mut &b"1"[..]).unwrap();
        dir.write_file(&name("f"), &mut &b"2"[..]).unwrap();

        dir.symlink(&name("f"), &name("g")).unwrap();

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        dir.write_file(&name("g"), &mut &b"3"[..]).unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "f"), b"3");
    }

    #[test]
    fn hard_links_lead_to_the_first_name_of_the_file() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        dir.write_file(&name("f"), &mut &b"1"[..]).unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("g")).unwrap();

        let files = dir.into_extracted_files();
        assert!(matches!(
            files.get_file(Path::new("f")),
            Some(ExtractedFile::RegularFile(_))
        ));
        for path in ["g", "h"] {
            assert_eq!(
                files.get_file(Path::new(path)),
                Some(ExtractedFile::HardLink(Path::new("f"))),
                "{path}"
            );
        }
    }

    #[test]
    fn hard_links_share_a_file_until_it_has_no_name() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        let stored = || fs::read_dir(tmp.path()).unwrap().count();

        dir.write_file(&name("f"), &mut &b"1"[..]).unwrap();
        dir.symlink(&name("l"), &name("f")).unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("l")).unwrap();
        // Not a file extracted before.
        dir.hard_link(&name("x"), &name("missing")).unwrap();
        dir.hard_link(&name("g"), &name("g")).unwrap();
        assert_eq!(stored(), 1);

        // Its other name keeps it, and `h` is a symlink to `f` too.
        dir.write_file(&name("f"), &mut &b"2"[..]).unwrap();
        assert_eq!(stored(), 2);
        // Its last name does not.
        dir.write_file(&name("g"), &mut &b"3"[..]).unwrap();
        assert_eq!(stored(), 2);

        let files = dir.into_extracted_files();
        assert_eq!(read(&files, "h"), b"2");
        assert_eq!(read(&files, "g"), b"3");
        assert!(!files.has_file(Path::new("x")));
    }

    #[test]
    fn files_and_spool_share_the_budget() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::new(10));

        dir.spool(&mut &[0; 6][..]).unwrap();
        dir.write_file(&name("f"), &mut &[0; 5][..]).unwrap_err();
    }

    #[test]
    fn the_tree_draws_from_the_budget() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::new(600));

        // About 256 bytes for each entry, plus its name and symlink target.
        dir.create_dir(&name("dddd")).unwrap();
        dir.create_dir(&name("dddd")).unwrap();
        dir.symlink(&name("l"), &name("tttt")).unwrap();
        dir.symlink(&name("m"), &name(&"t".repeat(100)))
            .unwrap_err();
    }

    /// A name as deep as can be is quick to add and look up.
    #[test]
    fn long_and_deep_names() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        let deep = "a/".repeat(2047) + "f";
        dir.write_file(&name(&deep), &mut &b"x"[..]).unwrap();

        let files = dir.into_extracted_files();
        assert!(files.has_file(Path::new(&deep)));
    }
}
