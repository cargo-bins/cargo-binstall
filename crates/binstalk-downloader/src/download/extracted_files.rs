use std::{
    collections::{HashMap, hash_map::Entry as HashMapEntry},
    ffi::OsStr,
    fs::File,
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_types::LinkKind;
use tempfile::NamedTempFile;

use super::{EntryName, extract_fs::is_root};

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

/// Symlinks followed in one lookup at most, as Linux does.
const MAX_SYMLINKS: usize = 40;

#[derive(Debug)]
pub(super) enum ExtractedFilesEntry {
    /// A dir, named in the archive or with something in it.
    Dir,
    /// A file, stored on disk in the file all files are written to.
    File(Arc<StoredFile>),
    /// Another name of a file, made by a hard link to it.
    HardLink(Arc<StoredFile>),
    /// A symlink to the entry at this path.
    Symlink(Box<Path>),
}

/// The tree of an extracted package.
///
/// Only the content of files is on disk, one after another in a single
/// temporary file in the dir extracted to, so dirs and symlinks are only
/// here, and the lookups follow symlinks in it.
///
/// Paths looked up are relative to the root of the package, which is ".".
#[derive(Debug)]
pub struct ExtractedFiles {
    /// Every entry by its normalized path, with the dirs it is in.
    ///
    /// Keyed by the bytes of the path, which are quicker to hash and compare
    /// than its components, and are the same for the same normalized path.
    entries: HashMap<Box<OsStr>, ExtractedFilesEntry>,
}

impl ExtractedFiles {
    pub(super) fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    /// Put `entry` at `name`, along with the dirs it is in.
    ///
    /// A dir may be added again, and a file or symlink replaces an earlier
    /// file or symlink, as with a tar appended to. Anything else, such as a
    /// file in what is a file already, is an error.
    ///
    /// Returns about how many bytes of memory that takes up. On an error,
    /// some of the dirs may have been added already, so extraction stops
    /// there.
    pub(super) fn add(&mut self, name: &EntryName, entry: ExtractedFilesEntry) -> io::Result<u64> {
        let path = name.as_path();
        let target_len = match &entry {
            ExtractedFilesEntry::Symlink(target) => target.as_os_str().len() as u64,
            // A file's place on disk is in the size of the entry, and a
            // hard link shares it with another entry.
            ExtractedFilesEntry::File(_)
            | ExtractedFilesEntry::HardLink(_)
            | ExtractedFilesEntry::Dir => 0,
        };

        // What is already there has its dirs added already.
        if let Some(old) = self.entries.get_mut(path.as_os_str()) {
            return match (old, entry) {
                (ExtractedFilesEntry::Dir, ExtractedFilesEntry::Dir) => Ok(0),
                (ExtractedFilesEntry::Dir, _) | (_, ExtractedFilesEntry::Dir) => {
                    Err(conflict(path, "listed as a dir and as a file or symlink"))
                }
                (old, entry) => {
                    *old = entry;
                    Ok(target_len)
                }
            };
        }

        let mut added = entry_size(path) + target_len;
        // Its dirs, skipping `path` itself, which `ancestors` starts with, up
        // to the root, an empty path, or the first dir that is there, which
        // has its own dirs already.
        let dirs = path.ancestors().skip(1);
        for dir in dirs.take_while(|dir| !dir.as_os_str().is_empty()) {
            match self.entries.entry(dir.as_os_str().into()) {
                HashMapEntry::Vacant(vacant) => {
                    added += entry_size(dir);
                    vacant.insert(ExtractedFilesEntry::Dir);
                }
                HashMapEntry::Occupied(old) if matches!(old.get(), ExtractedFilesEntry::Dir) => {
                    break;
                }
                HashMapEntry::Occupied(_) => {
                    return Err(conflict(dir, "not a dir but has entries in it"));
                }
            }
        }
        self.entries.insert(path.as_os_str().into(), entry);
        Ok(added)
    }

    /// Where `path` leads, following symlinks in the dirs it is in, and what
    /// is there, or `None` if nothing is, it leads outside of the root, goes
    /// through something other than a dir, or there are too many symlinks.
    ///
    /// A symlink at `path` itself is followed if `follow`, as `stat(2)` does,
    /// or else returned, as `lstat(2)` does.
    ///
    /// `..` is resolved by name, before any symlink is followed.
    fn get_entry(&self, path: &Path, follow: bool) -> Option<(PathBuf, &ExtractedFilesEntry)> {
        let mut path = normalize(path)?;
        for _ in 0..=MAX_SYMLINKS {
            // Keep to `PATH_MAX`, as `EntryName` does, or a symlink leading
            // into itself makes each hop longer, and `ancestors` quadratic.
            if path.as_os_str().len() > 4096 {
                return None;
            }
            if path.as_os_str().is_empty() {
                return Some((path, &ExtractedFilesEntry::Dir));
            }
            // The deepest entry on the way, `path` itself if it is there.
            // Every entry is in dirs, so only a symlink can be on the way.
            let (found, entry) = path
                .ancestors()
                .find_map(|found| Some((found, self.entries.get(found.as_os_str())?)))?;
            match entry {
                // Its target is from the root already.
                ExtractedFilesEntry::Symlink(target) if follow || found != path => {
                    let rest = path.strip_prefix(found).ok()?;
                    path = if rest.as_os_str().is_empty() {
                        target.to_path_buf()
                    } else {
                        target.join(rest)
                    };
                }
                entry if found == path => return Some((path, entry)),
                _ => return None,
            }
        }
        None
    }

    /// The names in the dir `path`, following symlinks.
    pub fn get_dir(&self, path: &Path) -> Option<impl Iterator<Item = &OsStr> + use<'_>> {
        let (dir, entry) = self.get_entry(path, true)?;
        matches!(entry, ExtractedFilesEntry::Dir).then(move || {
            self.entries
                .keys()
                .map(Path::new)
                .filter(move |path| path.parent() == Some(&*dir))
                .filter_map(Path::file_name)
        })
    }

    /// The entry `name` itself, without following symlinks.
    pub(super) fn entry(&self, name: &Path) -> Option<&ExtractedFilesEntry> {
        self.entries.get(name.as_os_str())
    }

    /// The file `path` leads to, as stored on disk, following symlinks.
    pub(super) fn stored_file(&self, path: &Path) -> Option<&Arc<StoredFile>> {
        match self.get_entry(path, true)?.1 {
            ExtractedFilesEntry::File(file) | ExtractedFilesEntry::HardLink(file) => Some(file),
            _ => None,
        }
    }

    #[cfg(test)]
    pub(super) fn has_file(&self, path: &Path) -> bool {
        self.stored_file(path).is_some()
    }
}

impl ExtractedFiles {
    /// Whether `path` is a dir, following symlinks.
    pub fn has_dir(&self, path: &Path) -> bool {
        matches!(
            self.get_entry(path, true),
            Some((_, ExtractedFilesEntry::Dir))
        )
    }

    /// The file `path`, or `None` if it is not one: the content it leads
    /// to, following symlinks, which names of the same file share, and how
    /// `path` itself is a link, if it is one.
    ///
    /// As `lstat(2)` finds it: following symlinks only in the dirs it is in.
    pub fn package_file(&self, path: &Path) -> Option<(&Arc<StoredFile>, Option<LinkKind>)> {
        match self.get_entry(path, false)?.1 {
            ExtractedFilesEntry::Dir => None,
            ExtractedFilesEntry::File(file) => Some((file, None)),
            ExtractedFilesEntry::HardLink(file) => Some((file, Some(LinkKind::HardLink))),
            // Its target is from the root already.
            ExtractedFilesEntry::Symlink(target) => {
                Some((self.stored_file(target)?, Some(LinkKind::Symlink)))
            }
        }
    }
}

/// About how many bytes of memory the entry `path` takes up.
fn entry_size(path: &Path) -> u64 {
    256 + path.as_os_str().len() as u64
}

fn conflict(path: &Path, what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("archive entry {} is {what}", path.display()),
    )
}

/// `path` normalized, empty for the root, or `None` if it is empty or not
/// inside the root.
fn normalize(path: &Path) -> Option<PathBuf> {
    EntryName::normalize(path)
        .map(|name| name.as_path().into())
        .or_else(|| (!path.as_os_str().is_empty() && is_root(path)).then(PathBuf::new))
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    /// A file holding `n`, which `stored_file` reads back.
    fn file(n: usize) -> ExtractedFilesEntry {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        write!(file, "{n}").unwrap();
        let len = file.as_file().metadata().unwrap().len();
        ExtractedFilesEntry::File(Arc::new(StoredFile {
            arena: Arc::new(file),
            offset: 0,
            len,
        }))
    }

    /// Files hold their place in the list. Symlinks whose
    /// target `EntryName::resolve` refuses are skipped, as extractors do.
    fn files(entries: &[(&str, Option<&str>)]) -> ExtractedFiles {
        let mut files = ExtractedFiles::new();
        for (n, (path, target)) in (0..).zip(entries) {
            let entry = match target {
                Some(target) => {
                    let name = EntryName::new(Path::new(path)).unwrap();
                    let Some(target) = name.resolve(Path::new(target)) else {
                        continue;
                    };
                    ExtractedFilesEntry::Symlink(target.as_path().into())
                }
                None => file(n),
            };
            add(&mut files, path, entry).unwrap();
        }
        files
    }

    /// Add `entry` at `path`, made an `EntryName`, which uses the separator
    /// of the platform.
    fn add(files: &mut ExtractedFiles, path: &str, entry: ExtractedFilesEntry) -> io::Result<u64> {
        files.add(&EntryName::new(Path::new(path)).unwrap(), entry)
    }

    fn read(file: &StoredFile) -> String {
        let mut n = String::new();
        file.reader().unwrap().read_to_string(&mut n).unwrap();
        n
    }

    fn stored_file(files: &ExtractedFiles, path: &str) -> Option<String> {
        files.stored_file(Path::new(path)).map(|file| read(file))
    }

    #[test]
    fn symlinks_are_followed() {
        let files = files(&[
            ("pkg-1.0/bin/foo", None),
            ("pkg", Some("pkg-1.0")),
            ("pkg-1.0/bin/bar", Some("foo")),
            ("up", Some("pkg/bin/..")),
        ]);

        assert_eq!(stored_file(&files, "pkg/bin/foo").as_deref(), Some("0"));
        assert_eq!(stored_file(&files, "pkg/bin/bar").as_deref(), Some("0"));
        assert_eq!(stored_file(&files, "up/bin/bar").as_deref(), Some("0"));
        assert!(files.get_dir(Path::new("pkg/bin")).is_some());
        assert!(files.get_dir(Path::new("up")).is_some());
        assert!(!files.has_dir(Path::new("pkg/bin/foo")));
        assert!(files.has_dir(Path::new("pkg")));
    }

    /// The link kind and the stored file of `path`, as `package_file` gives
    /// them.
    fn package_file(files: &ExtractedFiles, path: &str) -> Option<(Option<LinkKind>, String)> {
        let (source, link_kind) = files.package_file(Path::new(path))?;
        Some((link_kind, read(source)))
    }

    #[test]
    fn package_file_follows_symlinks_only_in_dirs() {
        let files = files(&[
            ("pkg-1.0/bin/foo", None),
            ("pkg", Some("pkg-1.0")),
            ("pkg-1.0/bin/bar", Some("foo")),
            ("dir", Some("pkg-1.0/bin")),
        ]);

        assert_eq!(
            package_file(&files, "pkg/bin/foo"),
            Some((None, "0".into()))
        );
        for path in ["pkg/bin/bar", "./pkg-1.0/bin/bar"] {
            assert_eq!(
                package_file(&files, path),
                Some((Some(LinkKind::Symlink), "0".into())),
                "{path}"
            );
        }
        for path in [
            "pkg",
            "dir",
            "pkg/bin",
            "pkg/bin/missing",
            "missing/bar",
            "",
            ".",
        ] {
            assert_eq!(package_file(&files, path), None, "{path}");
        }
    }

    #[test]
    fn hard_links_keep_their_file() {
        let mut files = files(&[("f", None)]);
        let link =
            ExtractedFilesEntry::HardLink(files.stored_file(Path::new("f")).unwrap().clone());
        add(&mut files, "h", link).unwrap();
        // `f` is another file now, but `h` is still the one it was.
        add(&mut files, "f", file(1)).unwrap();

        assert_eq!(
            package_file(&files, "h"),
            Some((Some(LinkKind::HardLink), "0".into()))
        );
        assert_eq!(package_file(&files, "f"), Some((None, "1".into())));
    }

    #[test]
    fn nothing_is_found_outside_of_the_root() {
        let files = files(&[
            ("f", None),
            ("a/up", Some("../..")),
            ("abs", Some("/f")),
            ("empty", Some("")),
        ]);

        assert!(files.has_file(Path::new("f")));
        assert!(files.has_file(Path::new("./f")));
        for path in ["../f", "/f", "a/up/f", "abs", "empty/f", ""] {
            assert!(!files.has_file(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn only_dirs_are_gone_through() {
        let files = files(&[("f", None), ("l", Some("f"))]);

        for path in ["f/x", "l/x"] {
            assert!(!files.has_file(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn dotdot_is_resolved_by_name_first() {
        let files = files(&[("f", None), ("d/x/f", None), ("l", Some("d/x"))]);

        assert_eq!(stored_file(&files, "l/../f").as_deref(), Some("0"));
        assert_eq!(stored_file(&files, "l/f").as_deref(), Some("1"));
    }

    #[test]
    fn symlinks_into_themselves_stop_quickly() {
        let target = vec!["b"; 2047].join("/");
        let files = files(&[("b", Some(&target))]);

        let start = std::time::Instant::now();
        assert!(files.get_dir(Path::new("b/x")).is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn symlinks_to_the_root_are_skipped() {
        let files = files(&[("f", None), ("d/up", Some(".."))]);
        assert!(!files.has_file(Path::new("d/up/f")));
    }

    #[test]
    fn symlink_loops_are_not_followed_forever() {
        let files = files(&[("a", Some("b")), ("b", Some("a")), ("c", Some("c/x"))]);

        assert!(!files.has_file(Path::new("a")));
        assert!(!files.has_file(Path::new("c")));
    }

    #[test]
    fn later_file_or_symlink_replaces_earlier_one() {
        let files = files(&[("x", None), ("x", Some("y")), ("y", None)]);
        assert_eq!(stored_file(&files, "x").as_deref(), Some("2"));
    }

    #[test]
    fn dirs_may_be_added_again() {
        let mut files = files(&[("d/f", None)]);
        add(&mut files, "d", ExtractedFilesEntry::Dir).unwrap();
        assert!(files.has_file(Path::new("d/f")));
        assert_eq!(files.get_dir(Path::new(".")).unwrap().count(), 1);
    }

    #[test]
    fn dirs_and_what_is_not_a_dir_conflict() {
        let mut files = files(&[("f", None), ("l", Some("d")), ("d/x", None)]);

        for (path, entry) in [
            ("f/x", file(3)),
            ("l/x", ExtractedFilesEntry::Dir),
            ("f", ExtractedFilesEntry::Dir),
            ("d", file(3)),
            ("d", ExtractedFilesEntry::Symlink(Path::new("f").into())),
        ] {
            add(&mut files, path, entry).unwrap_err();
        }
        assert!(files.has_file(Path::new("l/x")));
    }
}
