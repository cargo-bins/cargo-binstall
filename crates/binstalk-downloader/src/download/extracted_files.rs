use std::{
    collections::{HashMap, hash_map::Entry as HashMapEntry},
    ffi::OsStr,
    io, mem,
    path::{Component, Path, PathBuf},
};

use normalize_path::NormalizePath;

use super::EntryName;

#[derive(Debug)]
pub(super) enum ExtractedFilesEntry {
    /// A dir, named in the archive or with something in it.
    Dir,
    /// A file, stored on disk as the `n`th file written.
    File(u32),
    /// Another name of the `n`th file written, made by a hard link to the
    /// entry `to`, the name it had before if that was a hard link too.
    HardLink { n: u32, to: Box<Path> },
    /// A symlink to the entry at this path.
    Symlink(Box<Path>),
}

impl ExtractedFilesEntry {
    /// The file stored for it, if it is one.
    pub(super) fn stored(&self) -> Option<u32> {
        match self {
            Self::File(n) | Self::HardLink { n, .. } => Some(*n),
            _ => None,
        }
    }
}

/// An entry of [`ExtractedFiles`] that is a file, or a link to one, as
/// [`ExtractedFiles::get_file`] finds it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ExtractedFile<'a> {
    /// A file of its own, stored on disk here.
    RegularFile(PathBuf),
    /// A symlink to this path in the package, which may lead anywhere.
    Symlink(&'a Path),
    /// Another name of the regular file at this path in the package, made
    /// by a hard link to it, or to another name of it.
    ///
    /// Only while that first name of the file is still there: names linked
    /// to it after it was replaced, as in a tar appended to, are each a
    /// [`ExtractedFile::RegularFile`] instead.
    HardLink(&'a Path),
}

/// The tree of an extracted package.
///
/// Only files are on disk, each as a plain file of its own in the dir
/// extracted to, so dirs and symlinks are only here, and the lookups follow
/// symlinks in it.
///
/// Paths looked up are relative to the root of the package, which is ".".
#[derive(Debug)]
pub struct ExtractedFiles {
    /// Where the files are stored.
    dir: Box<Path>,
    /// Every entry by its normalized path, with the dirs it is in.
    ///
    /// Keyed by the bytes of the path, which are quicker to hash and compare
    /// than its components, and are the same for the same normalized path.
    entries: HashMap<Box<OsStr>, ExtractedFilesEntry>,
}

impl ExtractedFiles {
    /// Symlinks followed in one lookup at most, as Linux does.
    pub const MAX_SYMLINKS: usize = 40;

    pub(super) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            entries: HashMap::new(),
        }
    }

    /// Where the `n`th file written is stored.
    pub(super) fn stored_at(&self, n: u32) -> PathBuf {
        self.dir.join(n.to_string())
    }

    /// Put `entry` at `name`, along with the dirs it is in.
    ///
    /// A dir may be added again, and a file or symlink replaces an earlier
    /// file or symlink, as with a tar appended to. Anything else, such as a
    /// file in what is a file already, is an error.
    ///
    /// Returns about how many bytes of memory that takes up, and the file
    /// it replaced, if any, which is no longer needed. On an error, some of
    /// the dirs may have been added already, so extraction stops there.
    pub(super) fn add(
        &mut self,
        name: &EntryName,
        entry: ExtractedFilesEntry,
    ) -> io::Result<(u64, Option<u32>)> {
        let path = name.as_path();
        let target_len = match &entry {
            ExtractedFilesEntry::Symlink(target)
            | ExtractedFilesEntry::HardLink { to: target, .. } => target.as_os_str().len() as u64,
            _ => 0,
        };

        // What is already there has its dirs added already.
        if let Some(old) = self.entries.get_mut(path.as_os_str()) {
            return match (old, entry) {
                (ExtractedFilesEntry::Dir, ExtractedFilesEntry::Dir) => Ok((0, None)),
                (ExtractedFilesEntry::Dir, _) | (_, ExtractedFilesEntry::Dir) => {
                    Err(conflict(path, "listed as a dir and as a file or symlink"))
                }
                (old, entry) => Ok((target_len, mem::replace(old, entry).stored())),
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
        Ok((added, None))
    }

    /// Where `path` leads, following symlinks, and what is there, or `None`
    /// if nothing is, it leads outside of the root, goes through something
    /// other than a dir, or there are too many symlinks.
    ///
    /// `..` is resolved by name, before any symlink is followed.
    fn get_entry(&self, path: &Path) -> Option<(PathBuf, &ExtractedFilesEntry)> {
        let mut path = normalize(path)?;
        for _ in 0..=Self::MAX_SYMLINKS {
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
                ExtractedFilesEntry::Symlink(target) => {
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
        let (dir, entry) = self.get_entry(path)?;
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

    /// The file `path`, or the link it is, following symlinks only in the
    /// dirs it is in, as `lstat(2)` does, or `None` if it is none of these.
    pub fn get_file(&self, path: &Path) -> Option<ExtractedFile<'_>> {
        let path = self.entry_path(path)?;
        Some(match self.entries.get(path.as_os_str())? {
            ExtractedFilesEntry::Dir => return None,
            ExtractedFilesEntry::File(n) => ExtractedFile::RegularFile(self.stored_at(*n)),
            // Unless that name has been replaced since, so that it can't lead
            // back here.
            ExtractedFilesEntry::HardLink { n, to } => match self.entries.get(to.as_os_str()) {
                Some(ExtractedFilesEntry::File(m)) if m == n => ExtractedFile::HardLink(to),
                _ => ExtractedFile::RegularFile(self.stored_at(*n)),
            },
            ExtractedFilesEntry::Symlink(to) => ExtractedFile::Symlink(to),
        })
    }

    /// `path` with the symlinks in the dirs it is in followed, but not
    /// itself, as [`ExtractedFiles::get_file`] looks it up, and as the paths
    /// in an [`ExtractedFile`] are, or `None` if a dir it is in isn't there.
    pub fn entry_path(&self, path: &Path) -> Option<PathBuf> {
        let path = normalize(path)?;
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return None;
        };
        // The root has no entry to look up.
        if parent.as_os_str().is_empty() {
            return Some(path);
        }
        match self.get_entry(parent)? {
            (parent, ExtractedFilesEntry::Dir) => Some(parent.join(name)),
            _ => None,
        }
    }

    /// Where the file `path` leads to is stored on disk, following symlinks.
    pub fn stored_file(&self, path: &Path) -> Option<PathBuf> {
        self.get_entry(path)?.1.stored().map(|n| self.stored_at(n))
    }

    /// Whether `path` is a file, following symlinks.
    pub fn has_file(&self, path: &Path) -> bool {
        self.get_entry(path)
            .is_some_and(|(_, entry)| entry.stored().is_some())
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

/// `path` normalized, empty for the root, or `None` if it is empty, absolute
/// or leads outside of the root.
fn normalize(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let path = path.try_normalize()?;
    if path == Path::new(".") {
        return Some(PathBuf::new());
    }
    // As in `EntryName::new`, for a name in the middle such as `C:y`.
    path.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files are numbered in the order they are listed. Symlinks whose
    /// target `EntryName::resolve` refuses are skipped, as extractors do.
    fn files(entries: &[(&str, Option<&str>)]) -> ExtractedFiles {
        let mut files = ExtractedFiles::new(Path::new(""));
        for (n, (path, target)) in (0..).zip(entries) {
            let entry = match target {
                Some(target) => {
                    let name = EntryName::new(Path::new(path)).unwrap();
                    let Some(target) = name.resolve(Path::new(target)) else {
                        continue;
                    };
                    ExtractedFilesEntry::Symlink(target.as_path().into())
                }
                None => ExtractedFilesEntry::File(n),
            };
            add(&mut files, path, entry).unwrap();
        }
        files
    }

    /// Add `entry` at `path`, made an `EntryName`, which uses the separator
    /// of the platform.
    fn add(
        files: &mut ExtractedFiles,
        path: &str,
        entry: ExtractedFilesEntry,
    ) -> io::Result<(u64, Option<u32>)> {
        files.add(&EntryName::new(Path::new(path)).unwrap(), entry)
    }

    fn stored_file(files: &ExtractedFiles, path: &str) -> Option<String> {
        files
            .stored_file(Path::new(path))
            .map(|p| p.into_os_string().into_string().unwrap())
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
        assert!(!files.has_file(Path::new("pkg")));
    }

    #[test]
    fn get_file_follows_symlinks_only_in_dirs() {
        let files = files(&[
            ("pkg-1.0/bin/foo", None),
            ("pkg", Some("pkg-1.0")),
            ("pkg-1.0/bin/bar", Some("foo")),
        ]);
        let foo = Path::new("pkg-1.0").join("bin").join("foo");

        assert_eq!(
            files.get_file(Path::new("pkg/bin/foo")),
            Some(ExtractedFile::RegularFile(PathBuf::from("0")))
        );
        assert_eq!(
            files.get_file(Path::new("pkg")),
            Some(ExtractedFile::Symlink(Path::new("pkg-1.0")))
        );
        for path in ["pkg/bin/bar", "./pkg-1.0/bin/bar"] {
            assert_eq!(
                files.get_file(Path::new(path)),
                Some(ExtractedFile::Symlink(&foo)),
                "{path}"
            );
        }
        for path in ["pkg/bin", "pkg/bin/missing", "missing/bar", "", "."] {
            assert_eq!(files.get_file(Path::new(path)), None, "{path}");
        }
        assert_eq!(
            files.entry_path(Path::new("pkg/bin/bar")),
            Some(foo.with_file_name("bar"))
        );
        assert_eq!(
            files.entry_path(Path::new("pkg")),
            Some(PathBuf::from("pkg"))
        );
        assert_eq!(files.entry_path(Path::new("missing/bar")), None);
    }

    #[test]
    fn hard_links_are_found_while_the_name_they_link_to_is_there() {
        let mut files = files(&[("f", None), ("g", None)]);
        let link = |to: &str| ExtractedFilesEntry::HardLink {
            n: 0,
            to: Path::new(to).into(),
        };
        add(&mut files, "h", link("f")).unwrap();
        add(&mut files, "i", link("f")).unwrap();

        for path in ["h", "i"] {
            assert_eq!(
                files.get_file(Path::new(path)),
                Some(ExtractedFile::HardLink(Path::new("f"))),
                "{path}"
            );
            assert_eq!(stored_file(&files, path).as_deref(), Some("0"), "{path}");
        }

        // `f` is another file now, so `h` is a file of its own.
        add(&mut files, "f", ExtractedFilesEntry::File(1)).unwrap();
        assert_eq!(
            files.get_file(Path::new("h")),
            Some(ExtractedFile::RegularFile(PathBuf::from("0")))
        );
        // Nor does a link to itself lead anywhere else.
        add(&mut files, "g", link("g")).unwrap();
        assert_eq!(
            files.get_file(Path::new("g")),
            Some(ExtractedFile::RegularFile(PathBuf::from("0")))
        );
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
            ("f/x", ExtractedFilesEntry::File(3)),
            ("l/x", ExtractedFilesEntry::Dir),
            ("f", ExtractedFilesEntry::Dir),
            ("d", ExtractedFilesEntry::File(3)),
            ("d", ExtractedFilesEntry::Symlink(Path::new("f").into())),
        ] {
            add(&mut files, path, entry).unwrap_err();
        }
        assert!(files.has_file(Path::new("l/x")));
    }
}
