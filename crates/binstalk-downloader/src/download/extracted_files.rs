use std::{
    collections::{HashMap, hash_map::Entry as HashMapEntry},
    ffi::OsStr,
    fmt, mem,
    path::{Component, Path, PathBuf},
};

/// Symlinks followed in one lookup at most, as Linux does.
const MAX_SYMLINKS: usize = 40;

#[derive(Debug)]
pub(super) enum ExtractedFilesEntry {
    // Boxed so that every entry, most of them files, stays small.
    #[allow(clippy::box_collection)]
    Dir(Box<HashMap<Box<OsStr>, ExtractedFilesEntry>>),
    /// A file, stored on disk as the `n`th file written.
    File(u32),
    /// A symlink to this target, relative to the dir it is in.
    Symlink(Box<Path>),
}

/// The tree of an extracted package.
///
/// Only files are on disk, each as a plain file of its own in the dir
/// extracted to, so dirs and symlinks are only here, and the lookups follow
/// symlinks in it.
///
/// Paths looked up are relative to the root of the package, which is ".".
pub struct ExtractedFiles {
    /// Where the files are stored.
    dir: Box<Path>,
    root: ExtractedFilesEntry,
}

impl ExtractedFiles {
    pub(super) fn new(dir: &Path) -> Self {
        Self {
            dir: dir.into(),
            root: ExtractedFilesEntry::Dir(Default::default()),
        }
    }

    /// Where the `n`th file written is stored.
    pub(super) fn stored_at(&self, n: u32) -> PathBuf {
        self.dir.join(n.to_string())
    }

    /// Put `entry` at `path`, which must be normalized and must not be
    /// empty, replacing whatever is there, and whatever on the way that is
    /// not a dir, such as a symlink, with an empty dir.
    ///
    /// Returns about how many bytes of memory that takes up.
    pub(super) fn add(&mut self, path: &Path, entry: ExtractedFilesEntry) -> u64 {
        let mut names = path.iter();
        let last = names.next_back().expect("path is not empty");
        let mut added = match &entry {
            ExtractedFilesEntry::Symlink(target) => target.as_os_str().len() as u64,
            _ => 0,
        };

        let mut dir = &mut self.root;
        for name in names {
            let ExtractedFilesEntry::Dir(entries) = dir else {
                unreachable!("only dirs are gone through")
            };
            dir = match entries.entry(name.into()) {
                HashMapEntry::Occupied(entry) => {
                    let entry = entry.into_mut();
                    if !matches!(entry, ExtractedFilesEntry::Dir(_)) {
                        *entry = ExtractedFilesEntry::Dir(Default::default());
                    }
                    entry
                }
                HashMapEntry::Vacant(entry) => {
                    added += entry_size(name);
                    entry.insert(ExtractedFilesEntry::Dir(Default::default()))
                }
            };
        }

        let ExtractedFilesEntry::Dir(entries) = dir else {
            unreachable!("only dirs are gone through")
        };
        match (entries.entry(last.into()), entry) {
            // An existing dir is kept, with what is in it.
            (HashMapEntry::Occupied(old), ExtractedFilesEntry::Dir(_))
                if matches!(old.get(), ExtractedFilesEntry::Dir(_)) => {}
            (HashMapEntry::Occupied(mut old), entry) => {
                old.insert(entry);
            }
            (HashMapEntry::Vacant(vacant), entry) => {
                added += entry_size(last);
                vacant.insert(entry);
            }
        }

        added
    }

    /// What `path` leads to, following symlinks, or `None` if nothing is
    /// there, it leads outside of the root, goes through something other
    /// than a dir, or there are too many symlinks.
    fn get_entry(&self, path: &Path) -> Option<&ExtractedFilesEntry> {
        // Names left to look up, the next one last.
        let mut names = Vec::new();
        push_names(&mut names, path)?;

        // What is looked up so far, from the root.
        let mut walked = vec![&self.root];
        let mut symlinks = 0;
        while let Some(name) = names.pop() {
            let ExtractedFilesEntry::Dir(entries) = walked.last()? else {
                return None;
            };
            if name == ".." {
                walked.pop();
                if walked.is_empty() {
                    return None;
                }
                continue;
            }

            match entries.get(name)? {
                ExtractedFilesEntry::Symlink(target) => {
                    symlinks += 1;
                    if symlinks > MAX_SYMLINKS {
                        return None;
                    }
                    push_names(&mut names, target)?;
                }
                entry => walked.push(entry),
            }
        }

        walked.pop()
    }

    /// The names in the dir `path`, following symlinks.
    pub fn get_dir(&self, path: &Path) -> Option<impl Iterator<Item = &OsStr> + use<'_>> {
        match self.get_entry(path)? {
            ExtractedFilesEntry::Dir(entries) => Some(entries.keys().map(|name| &**name)),
            _ => None,
        }
    }

    /// Where the file `path` is stored on disk, following symlinks.
    pub fn get_file(&self, path: &Path) -> Option<PathBuf> {
        match self.get_entry(path)? {
            ExtractedFilesEntry::File(n) => Some(self.stored_at(*n)),
            _ => None,
        }
    }

    /// Whether `path` is a file, following symlinks.
    pub fn has_file(&self, path: &Path) -> bool {
        matches!(self.get_entry(path), Some(ExtractedFilesEntry::File(_)))
    }
}

impl fmt::Debug for ExtractedFiles {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Not the tree, which may be as deep as a name is long.
        f.debug_struct("ExtractedFiles")
            .field("dir", &self.dir)
            .finish_non_exhaustive()
    }
}

impl Drop for ExtractedFiles {
    fn drop(&mut self) {
        // One dir at a time, as dropping the tree as is would take as many
        // nested calls as it is deep.
        let mut entries = vec![mem::replace(&mut self.root, ExtractedFilesEntry::File(0))];
        while let Some(entry) = entries.pop() {
            if let ExtractedFilesEntry::Dir(dir) = entry {
                entries.extend(dir.into_values());
            }
        }
    }
}

/// About how many bytes of memory an entry named `name` takes up: its name
/// and what goes with it in the dir it is in, or the dir it is.
fn entry_size(name: &OsStr) -> u64 {
    256 + name.len() as u64
}

/// Push the names in `path` to `names`, the first one last, or return `None`
/// if it is empty or absolute.
fn push_names<'a>(names: &mut Vec<&'a OsStr>, path: &'a Path) -> Option<()> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let start = names.len();
    for component in path.components() {
        match component {
            Component::Normal(name) => names.push(name),
            Component::ParentDir => names.push(OsStr::new("..")),
            Component::CurDir => (),
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    names[start..].reverse();
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Files are numbered in the order they are listed.
    fn files(entries: &[(&str, Option<&str>)]) -> ExtractedFiles {
        let mut files = ExtractedFiles::new(Path::new(""));
        for (n, (path, target)) in (0..).zip(entries) {
            let entry = match target {
                Some(target) => ExtractedFilesEntry::Symlink(Path::new(target).into()),
                None => ExtractedFilesEntry::File(n),
            };
            files.add(Path::new(path), entry);
        }
        files
    }

    fn get_file(files: &ExtractedFiles, path: &str) -> Option<String> {
        files
            .get_file(Path::new(path))
            .map(|p| p.into_os_string().into_string().unwrap())
    }

    #[test]
    fn symlinks_are_followed() {
        let files = files(&[
            ("pkg-1.0/bin/foo", None),
            ("pkg", Some("pkg-1.0")),
            ("pkg-1.0/bin/bar", Some("foo")),
            ("up", Some("pkg/bin/../..")),
        ]);

        assert_eq!(get_file(&files, "pkg/bin/foo").as_deref(), Some("0"));
        assert_eq!(get_file(&files, "pkg/bin/bar").as_deref(), Some("0"));
        assert_eq!(get_file(&files, "up/pkg/bin/bar").as_deref(), Some("0"));
        assert!(files.get_dir(Path::new("pkg/bin")).is_some());
        assert!(files.get_dir(Path::new("up")).is_some());
        assert!(!files.has_file(Path::new("pkg")));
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
        let mut files = files(&[("x/y", None), ("f", None), ("g", None)]);
        files.add(Path::new("x"), ExtractedFilesEntry::File(3));

        for path in ["x/y", "f/../g", "missing/../g"] {
            assert!(!files.has_file(Path::new(path)), "{path}");
        }
        assert!(files.has_file(Path::new("x")));
    }

    #[test]
    fn symlink_loops_are_not_followed_forever() {
        let files = files(&[("a", Some("b")), ("b", Some("a")), ("c", Some("c/x"))]);

        assert!(!files.has_file(Path::new("a")));
        assert!(!files.has_file(Path::new("c")));
    }

    #[test]
    fn later_entry_replaces_earlier_one() {
        let mut files = files(&[("x", None), ("x", Some("y")), ("y", None)]);
        assert_eq!(get_file(&files, "x").as_deref(), Some("2"));

        files.add(Path::new("x/z"), ExtractedFilesEntry::File(3));
        assert!(files.get_dir(Path::new("x")).is_some());

        files.add(Path::new("x"), ExtractedFilesEntry::Dir(Default::default()));
        assert!(files.has_file(Path::new("x/z")));
    }
}
