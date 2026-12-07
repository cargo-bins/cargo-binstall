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

use super::{ExtractedFiles, UnpackBudget};

/// The file system an extractor writes to.
///
/// Paths are the ones the archive names, relative to the extraction root. The
/// implementation decides whether and where each one lands, and skips what it
/// refuses, so an extractor doesn't check them itself.
pub(super) trait ExtractFs {
    /// Create the directory `path`, with its parents.
    fn create_dir(&mut self, path: &Path) -> io::Result<()>;

    /// Create the file `path`, with its parents, replacing whatever file or
    /// symlink is already there, and fill it with `content`.
    fn write_file(&mut self, path: &Path, content: &mut dyn Read) -> io::Result<()>;

    /// Create `path` as a symlink to `target`, which is relative to the
    /// directory `path` is in, replacing whatever file or symlink is already
    /// there.
    #[cfg(any(unix, target_os = "wasi"))]
    fn symlink(&mut self, path: &Path, target: &Path) -> io::Result<()>;

    /// Copy `content` to an unnamed temporary file outside the extracted tree,
    /// for an archive that has to be read out of order.
    fn spool(&mut self, content: &mut dyn Read) -> io::Result<File>;
}

/// [`ExtractFs`] for a directory on disk.
///
/// It keeps every path inside the directory, takes what it writes from the
/// download's [`UnpackBudget`] and records what it creates in
/// [`ExtractedFiles`].
#[derive(Debug)]
pub(super) struct ExtractDir {
    root: PathBuf,
    root_created: bool,
    budget: UnpackBudget,
    extracted_files: ExtractedFiles,
}

impl ExtractDir {
    /// Extract to `root`, which is created when the first entry is written.
    pub(super) fn new(root: &Path, budget: UnpackBudget) -> Self {
        Self {
            root: root.to_owned(),
            root_created: false,
            budget,
            extracted_files: ExtractedFiles::new(),
        }
    }

    pub(super) fn into_extracted_files(self) -> ExtractedFiles {
        self.extracted_files
    }

    /// Where `name` goes on disk, creating the root first if needed.
    fn path_of(&mut self, name: &Path) -> io::Result<PathBuf> {
        if !self.root_created {
            fs::create_dir_all(&self.root)?;
            // On Windows this adds the `\\?\` prefix, which lifts the
            // 260-character limit on the paths extracted under it.
            if let Ok(root) = self.root.canonicalize() {
                self.root = root;
            }
            self.root_created = true;
        }

        Ok(self.root.join(name))
    }
}

/// `path` relative to the extraction root, or `None` if it points outside
/// or at the root itself.
fn entry_name(path: &Path) -> Option<PathBuf> {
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

/// Run `create` on `path`, first removing a file or symlink already there.
fn create_replacing<T>(path: &Path, create: impl Fn(&Path) -> io::Result<T>) -> io::Result<T> {
    create(path).or_else(|err| {
        if err.kind() != io::ErrorKind::AlreadyExists {
            return Err(err);
        }
        fs::remove_file(path)?;
        create(path)
    })
}

fn create_parent_dir(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => fs::create_dir_all(parent),
        None => Ok(()),
    }
}

impl ExtractFs for ExtractDir {
    fn create_dir(&mut self, path: &Path) -> io::Result<()> {
        let Some(name) = entry_name(path) else {
            return Ok(());
        };

        fs::create_dir_all(self.path_of(&name)?)?;
        self.extracted_files.add_dir(&name);

        Ok(())
    }

    fn write_file(&mut self, path: &Path, content: &mut dyn Read) -> io::Result<()> {
        let Some(name) = entry_name(path) else {
            return Ok(());
        };
        let path = self.path_of(&name)?;
        create_parent_dir(&path)?;

        // A later entry replaces an earlier one, as with tar, and a symlink
        // is replaced rather than written through.
        let file = create_replacing(&path, |path| File::create_new(path))?;
        let mut file = io::BufWriter::with_capacity(64 << 10, self.budget.writer(file));
        io::copy(content, &mut file)?;
        file.flush()?;

        self.extracted_files.add_file(&name);

        Ok(())
    }

    #[cfg(any(unix, target_os = "wasi"))]
    fn symlink(&mut self, path: &Path, target: &Path) -> io::Result<()> {
        #[cfg(unix)]
        use std::os::unix::fs::symlink;

        #[cfg(target_os = "wasi")]
        use std::os::wasi::fs::symlink_path as symlink;

        let Some(name) = entry_name(path) else {
            return Ok(());
        };

        let target_bytes = target.as_os_str().as_encoded_bytes();
        if target_bytes.is_empty() || target_bytes.contains(&0) {
            warn!("Skip symlink {} with invalid target", name.display());
            return Ok(());
        }

        let Some(target) = target.try_normalize() else {
            warn!(
                "Skip symlink {} => {} with target pointing outside, beware of possible malware",
                name.display(),
                target.display(),
            );
            return Ok(());
        };

        if name.parent().unwrap_or(Path::new("")).join(&target) == name {
            warn!("Skip symlink loop {}", name.display());
            return Ok(());
        }

        let path = self.path_of(&name)?;
        create_parent_dir(&path)?;
        create_replacing(&path, |path| symlink(&target, path))?;

        self.extracted_files.add_file(&name);

        Ok(())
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

        #[cfg(any(unix, target_os = "wasi"))]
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
        ExtractDir::new(root, UnpackBudget::new(UnpackLimit::DEFAULT))
    }

    #[test]
    fn root_is_created_on_first_write() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");

        let mut dir = extract_dir(&root);
        assert!(!root.exists());

        dir.write_file(Path::new("f"), &mut &b"x"[..]).unwrap();
        assert_eq!(fs::read(root.join("f")).unwrap(), b"x");
    }

    #[test]
    fn paths_are_kept_inside_the_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("out");

        let mut dir = extract_dir(&root);
        for path in ["../x", "a/../../x", "/abs/f", "a/./../b", ".", ""] {
            dir.write_file(Path::new(path), &mut &b"x"[..]).unwrap();
        }

        let files = dir.into_extracted_files();
        assert!(files.has_file(Path::new("abs/f")));
        assert!(files.has_file(Path::new("b")));
        assert!(root.join("abs/f").is_file());
        assert!(root.join("b").is_file());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn later_file_replaces_earlier_one() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        dir.write_file(Path::new("f"), &mut &b"1"[..]).unwrap();
        dir.write_file(Path::new("f"), &mut &b"2"[..]).unwrap();

        assert_eq!(fs::read(tmp.path().join("f")).unwrap(), b"2");
    }

    #[test]
    fn files_and_spool_share_the_budget() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackBudget::new(UnpackLimit::new(10)));

        dir.spool(&mut &[0; 6][..]).unwrap();
        dir.write_file(Path::new("f"), &mut &[0; 5][..])
            .unwrap_err();
    }
}
