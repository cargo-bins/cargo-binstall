use std::{
    collections::{HashMap, HashSet, hash_map::Entry as HashMapEntry},
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

/// Symlinks followed in one lookup at most, as Linux does.
const MAX_SYMLINKS: usize = 40;

#[derive(Debug)]
#[cfg_attr(test, derive(Eq, PartialEq))]
pub(super) enum ExtractedFilesEntry {
    Dir(HashSet<Box<OsStr>>),
    /// A file, stored on disk at this path.
    File(Box<Path>),
    /// A symlink to this target, relative to the dir it is in.
    Symlink(Box<Path>),
}

impl ExtractedFilesEntry {
    fn new_dir(file_name: Option<&OsStr>) -> Self {
        ExtractedFilesEntry::Dir(
            file_name
                .map(|file_name| HashSet::from([file_name.into()]))
                .unwrap_or_default(),
        )
    }
}

/// The tree of an extracted package.
///
/// Only files are on disk, each under a name of its own, so dirs and
/// symlinks are only here, and the lookups follow symlinks in it.
///
/// Paths looked up are relative to the root of the package, which is ".".
#[derive(Debug)]
pub struct ExtractedFiles(pub(super) HashMap<Box<Path>, ExtractedFilesEntry>);

impl ExtractedFiles {
    pub(super) fn new() -> Self {
        Self(Default::default())
    }

    /// * `path` - must be normalized and must not be empty
    ///
    /// Whatever is at `path` already is replaced.
    pub(super) fn add_file(&mut self, path: &Path, stored_at: Box<Path>) {
        self.0
            .insert(path.into(), ExtractedFilesEntry::File(stored_at));
        self.add_dir_if_has_parent(path);
    }

    /// * `path` - must be normalized and must not be empty
    ///
    /// Whatever is at `path` already is replaced.
    pub(super) fn add_symlink(&mut self, path: &Path, target: &Path) {
        self.0
            .insert(path.into(), ExtractedFilesEntry::Symlink(target.into()));
        self.add_dir_if_has_parent(path);
    }

    fn add_dir_if_has_parent(&mut self, path: &Path) {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                self.add_dir_inner(parent, path.file_name());
                self.add_dir_if_has_parent(parent);
            } else {
                self.add_dir_inner(Path::new("."), path.file_name())
            }
        }
    }

    /// * `path` - must be normalized and must not be empty
    ///
    /// NOTE that if the entry for the `path` is previously set to a dir,
    /// it would be replaced with an empty Dir entry.
    pub(super) fn add_dir(&mut self, path: &Path) {
        self.add_dir_inner(path, None);
        self.add_dir_if_has_parent(path);
    }

    /// * `path` - must be normalized and must not be empty
    ///
    /// NOTE that if the entry for the `path` is previously set to a dir,
    /// it would be replaced with a Dir entry containing `file_name` if it
    /// is `Some(..)`, or an empty Dir entry.
    fn add_dir_inner(&mut self, path: &Path, file_name: Option<&OsStr>) {
        match self.0.entry(path.into()) {
            HashMapEntry::Vacant(entry) => {
                entry.insert(ExtractedFilesEntry::new_dir(file_name));
            }
            HashMapEntry::Occupied(entry) => match entry.into_mut() {
                ExtractedFilesEntry::Dir(hash_set) => {
                    if let Some(file_name) = file_name {
                        hash_set.insert(file_name.into());
                    }
                }
                entry => *entry = ExtractedFilesEntry::new_dir(file_name),
            },
        }
    }

    /// What `path` leads to, following symlinks, or `None` if nothing is
    /// there, it leads outside of the root, or there are too many symlinks.
    fn get_entry(&self, path: &Path) -> Option<&ExtractedFilesEntry> {
        // Names left to look up, the next one last.
        let mut names = Vec::new();
        push_names(&mut names, path)?;

        let mut resolved = PathBuf::new();
        let mut symlinks = 0;
        while let Some(name) = names.pop() {
            if name == ".." {
                if !resolved.pop() {
                    return None;
                }
                continue;
            }

            resolved.push(name);
            if let Some(ExtractedFilesEntry::Symlink(target)) = self.0.get(&*resolved) {
                symlinks += 1;
                if symlinks > MAX_SYMLINKS {
                    return None;
                }
                resolved.pop();
                push_names(&mut names, target)?;
            }
        }

        if resolved.as_os_str().is_empty() {
            resolved.push(".");
        }
        self.0.get(&*resolved)
    }

    /// The names in the dir `path`, following symlinks.
    pub fn get_dir(&self, path: &Path) -> Option<&HashSet<Box<OsStr>>> {
        match self.get_entry(path)? {
            ExtractedFilesEntry::Dir(file_names) => Some(file_names),
            _ => None,
        }
    }

    /// Where the file `path` is stored on disk, following symlinks.
    pub fn get_file(&self, path: &Path) -> Option<&Path> {
        match self.get_entry(path)? {
            ExtractedFilesEntry::File(stored_at) => Some(stored_at),
            _ => None,
        }
    }

    /// Whether `path` is a file, following symlinks.
    pub fn has_file(&self, path: &Path) -> bool {
        self.get_file(path).is_some()
    }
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

    fn files(entries: &[(&str, Option<&str>)]) -> ExtractedFiles {
        let mut files = ExtractedFiles::new();
        for (path, target) in entries {
            match target {
                Some(target) => files.add_symlink(Path::new(path), Path::new(target)),
                None => files.add_file(Path::new(path), Path::new(path).into()),
            }
        }
        files
    }

    fn get_file<'a>(files: &'a ExtractedFiles, path: &str) -> Option<&'a str> {
        files.get_file(Path::new(path)).map(|p| p.to_str().unwrap())
    }

    #[test]
    fn symlinks_are_followed() {
        let files = files(&[
            ("pkg-1.0/bin/foo", None),
            ("pkg", Some("pkg-1.0")),
            ("pkg-1.0/bin/bar", Some("foo")),
            ("up", Some("pkg/bin/../..")),
        ]);

        assert_eq!(get_file(&files, "pkg/bin/foo"), Some("pkg-1.0/bin/foo"));
        assert_eq!(get_file(&files, "pkg/bin/bar"), Some("pkg-1.0/bin/foo"));
        assert_eq!(get_file(&files, "up/pkg/bin/bar"), Some("pkg-1.0/bin/foo"));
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

        assert_eq!(get_file(&files, "f"), Some("f"));
        assert_eq!(get_file(&files, "../f"), None);
        assert_eq!(get_file(&files, "/f"), None);
        assert_eq!(get_file(&files, "a/up/f"), None);
        assert_eq!(get_file(&files, "abs"), None);
        assert_eq!(get_file(&files, "empty/f"), None);
    }

    #[test]
    fn symlink_loops_are_not_followed_forever() {
        let files = files(&[("a", Some("b")), ("b", Some("a")), ("c", Some("c/x"))]);

        assert_eq!(get_file(&files, "a"), None);
        assert_eq!(get_file(&files, "c"), None);
    }

    #[test]
    fn later_entry_replaces_earlier_one() {
        let mut files = files(&[("x", None), ("x", Some("y")), ("y", None)]);
        assert_eq!(get_file(&files, "x"), Some("y"));

        files.add_file(Path::new("x/z"), Path::new("z").into());
        assert!(files.get_dir(Path::new("x")).is_some());
    }
}
