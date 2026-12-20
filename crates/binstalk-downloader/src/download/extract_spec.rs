//! What a tar is extracted to, checked against a model of it simple enough
//! to be plainly right, on random archives.
//!
//! The model ([`Spec`]) keeps every entry by its name as a list of
//! components and looks names up one component at a time, as the kernel
//! does. Each archive is extracted by the real tar extractor to an
//! [`ExtractDir`], and every lookup [`ExtractedFiles`] offers must give what
//! the model gives. What is on disk must be only plain files, one for each
//! file the model has, inside the root, and nothing once dropped.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
};

use binstalk_types::{LinkKind, PackageFiles, TempDir};
use bytes::Bytes;
use futures_util::stream;

use super::{
    ExtractDir, ExtractedFiles, TarBasedFmt, UnpackLimit, async_extractor::extract_tar_based_stream,
};

/// An entry name, as its components, empty for the root.
type Name = Vec<String>;

#[derive(Clone, Debug, PartialEq)]
enum Node {
    Dir,
    /// The file written by the `id`th entry, under its first name or
    /// another one given by a hard link.
    File {
        id: usize,
        hard_link: bool,
    },
    /// A symlink to this entry, from the root.
    Symlink(Name),
}

/// An archive entry, with its name and target as the archive gives them.
#[derive(Debug)]
enum Entry {
    Dir(String),
    File(String),
    Symlink(String, String),
    HardLink(String, String),
}

/// Symlinks followed in one lookup at most, as Linux does.
///
/// Names here are too few to reach it, or the longest name looked up, other
/// than by a symlink loop, so the unit tests check those limits.
const MAX_SYMLINKS: usize = 40;

#[derive(Debug, Default)]
struct Spec(BTreeMap<Name, Node>);

/// `raw` from `base`, with `.` and `..` resolved by name, or `None` if it is
/// absolute or leads outside of the root.
fn resolve(mut base: Name, raw: &str) -> Option<Name> {
    if raw.starts_with('/') {
        return None;
    }
    for component in raw.split('/') {
        match component {
            "" | "." => (),
            ".." => {
                base.pop()?;
            }
            component => base.push(component.into()),
        }
    }
    Some(base)
}

/// The name of an entry the archive names `raw`, or `None` if it is skipped.
fn entry_name(raw: &str) -> Option<Name> {
    resolve(Name::new(), raw).filter(|name| !name.is_empty())
}

impl Spec {
    /// Extract `entries` in order, or `Err` at the first one that conflicts
    /// with what is there.
    fn extract(entries: &[Entry]) -> Result<Self, ()> {
        let mut spec = Self::default();
        for (id, entry) in entries.iter().enumerate() {
            let (name, node) = match entry {
                Entry::Dir(name) => (name, Some(Node::Dir)),
                Entry::File(name) => (
                    name,
                    Some(Node::File {
                        id,
                        hard_link: false,
                    }),
                ),
                Entry::Symlink(name, target) => (
                    name,
                    // Relative to the dir it is in.
                    entry_name(name)
                        .filter(|_| !target.is_empty())
                        .and_then(|name| resolve(name[..name.len() - 1].to_vec(), target))
                        .filter(|target| !target.is_empty())
                        .map(Node::Symlink),
                ),
                // The entry `target` itself, from the root.
                Entry::HardLink(name, target) => (
                    name,
                    entry_name(target).and_then(|target| match spec.0.get(&target)? {
                        Node::File { id, .. } => Some(Node::File {
                            id: *id,
                            hard_link: true,
                        }),
                        Node::Symlink(to) => Some(Node::Symlink(to.clone())),
                        Node::Dir => None,
                    }),
                ),
            };
            if let (Some(name), Some(node)) = (entry_name(name), node) {
                spec.add(name, node)?;
            }
        }
        Ok(spec)
    }

    /// Put `node` at `name`, with the dirs it is in. A dir may be added
    /// again and a file or symlink replaces a file or symlink; anything else
    /// conflicts.
    fn add(&mut self, name: Name, node: Node) -> Result<(), ()> {
        for i in 1..name.len() {
            if !matches!(self.0.get(&name[..i]), None | Some(Node::Dir)) {
                return Err(());
            }
        }
        match (self.0.get(&name), &node) {
            (Some(Node::Dir), Node::Dir) => return Ok(()),
            (Some(Node::Dir), _) | (Some(_), Node::Dir) => return Err(()),
            _ => (),
        }
        for i in 1..name.len() {
            self.0.entry(name[..i].to_vec()).or_insert(Node::Dir);
        }
        self.0.insert(name, node);
        Ok(())
    }

    /// What `name` leads to, walking it one component at a time and
    /// following symlinks on the way, and the one at its end if `follow`.
    fn lookup(&self, mut name: Name, follow: bool) -> Option<(Name, &Node)> {
        let mut followed = 0;
        'walk: loop {
            for i in 1..=name.len() {
                let last = i == name.len();
                match self.0.get(&name[..i])? {
                    Node::Dir if !last => (),
                    Node::Symlink(target) if follow || !last => {
                        followed += 1;
                        if followed > MAX_SYMLINKS {
                            return None;
                        }
                        name = target.iter().cloned().chain(name.drain(i..)).collect();
                        continue 'walk;
                    }
                    node if last => return Some((name, node)),
                    // Through a file.
                    _ => return None,
                }
            }
            return Some((name, &Node::Dir));
        }
    }

    /// The id of the file `name` leads to.
    fn file(&self, name: Name) -> Option<usize> {
        match self.lookup(name, true)?.1 {
            Node::File { id, .. } => Some(*id),
            _ => None,
        }
    }

    /// `ExtractedFiles::package_file`: the link kind and the id of the file
    /// `name` is, or leads to if it is a symlink.
    fn package_file(&self, name: Name) -> Option<(Option<LinkKind>, usize)> {
        match self.lookup(name, false)?.1 {
            Node::Dir => None,
            Node::File { id, hard_link } => Some((hard_link.then_some(LinkKind::HardLink), *id)),
            Node::Symlink(target) => Some((Some(LinkKind::Symlink), self.file(target.clone())?)),
        }
    }

    /// The names in the dir `name` leads to.
    fn dir(&self, name: Name) -> Option<Vec<String>> {
        let (dir, Node::Dir) = self.lookup(name, true)? else {
            return None;
        };
        Some(
            self.0
                .keys()
                .filter(|name| name.len() == dir.len() + 1 && name.starts_with(&dir))
                .map(|name| name[dir.len()].clone())
                .collect(),
        )
    }
}

/// `entries` as a tar, each file holding its index.
fn tar(entries: &[Entry]) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    for (id, entry) in entries.iter().enumerate() {
        let (entry_type, name, target) = match entry {
            Entry::Dir(name) => (tar::EntryType::Directory, name, ""),
            Entry::File(name) => (tar::EntryType::Regular, name, ""),
            Entry::Symlink(name, target) => (tar::EntryType::Symlink, name, &**target),
            Entry::HardLink(name, target) => (tar::EntryType::Link, name, &**target),
        };
        let data = match entry {
            Entry::File(_) => id.to_string(),
            _ => String::new(),
        };
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_size(data.len() as u64);
        // Set by hand, as the builder refuses some of these.
        header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
        header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
        header.set_cksum();
        builder.append(&header, data.as_bytes()).unwrap();
    }
    builder.into_inner().unwrap()
}

/// A xorshift generator, so that a run is the same on every platform.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }

    /// A name of up to 3 components from a few names, so that they often
    /// lead to the same entries, sometimes with `.`, `..`, or absolute.
    fn name(&mut self) -> String {
        let mut name = String::from(self.pick(&["", "", "", "", "", "./", "/"]));
        let components = self.below(3) + 1;
        for i in 1..=components {
            name.push_str(if i < components {
                self.pick(&["a", "a", "b", "b", "..", "."])
            } else {
                // Mostly other names last, or few files would not be
                // where some dir has to be.
                self.pick(&["a", "b", "f", "f", "g", "g", "..", "."])
            });
            if i < components {
                name.push('/');
            }
        }
        name
    }

    /// A random entry, a link mostly to an entry named before.
    fn entry(&mut self, before: &[Entry]) -> Entry {
        let target = |rng: &mut Self| match before.get(rng.below(before.len() * 2 + 1)) {
            Some(
                Entry::Dir(name)
                | Entry::File(name)
                | Entry::Symlink(name, _)
                | Entry::HardLink(name, _),
            ) => name.clone(),
            None => rng.name(),
        };
        match self.below(20) {
            0..3 => Entry::Dir(self.name()),
            3..9 => Entry::File(self.name()),
            9..14 => Entry::Symlink(self.name(), target(self)),
            _ => Entry::HardLink(self.name(), target(self)),
        }
    }
}

/// The names looked up: every name of up to 3 components from those names,
/// the root, and some that are not entry names.
fn queries() -> Vec<String> {
    let mut queries = vec![String::new(), ".".into(), "/a".into(), "..".into()];
    let mut last = vec![String::new()];
    for _ in 0..3 {
        last = last
            .iter()
            .flat_map(|prefix| {
                ["a", "b", "f", "g", ".."].map(|c| {
                    if prefix.is_empty() {
                        c.to_string()
                    } else {
                        format!("{prefix}/{c}")
                    }
                })
            })
            .collect();
        queries.extend(last.iter().cloned());
    }
    queries
}

/// Every lookup of `files` gives what `spec` does.
fn check_lookups(spec: &Spec, files: &ExtractedFiles, queries: &[String]) {
    // Files read once, by where they are stored.
    let mut ids = HashMap::<PathBuf, usize>::new();
    let mut id = |path: &Path| {
        *ids.entry(path.into()).or_insert_with(|| {
            fs::read_to_string(path)
                .unwrap()
                .parse()
                .expect("a file holds its id")
        })
    };

    for query in queries {
        // As the lookups normalize it, except that only `""` is not a name.
        let name = Some(query)
            .filter(|query| !query.is_empty())
            .and_then(|query| resolve(Name::new(), query));
        let path = Path::new(query);

        let dir = name.clone().and_then(|name| spec.dir(name));
        assert_eq!(files.has_dir(path), dir.is_some(), "has_dir {query:?}");

        let mut got = files.get_dir(path).map(|names| {
            names
                .map(|n| n.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        });
        if let Some(got) = &mut got {
            got.sort();
        }
        assert_eq!(got, dir, "get_dir {query:?}");

        assert_eq!(
            files.stored_file(path).map(|file| id(file.path())),
            name.clone().and_then(|name| spec.file(name)),
            "stored_file {query:?}"
        );

        assert_eq!(
            files
                .package_file(path)
                .map(|file| (file.link_kind, id(file.source.path()))),
            name.and_then(|name| spec.package_file(name)),
            "package_file {query:?}"
        );
    }
}

/// The ids of the files `spec` keeps, each stored once however many names it
/// has.
fn stored_ids(spec: &Spec) -> Vec<usize> {
    let mut ids: Vec<_> = spec
        .0
        .values()
        .filter_map(|node| match node {
            Node::File { id, .. } => Some(*id),
            _ => None,
        })
        .collect();
    ids.sort();
    ids.dedup();
    ids
}

/// What is in `dir` on disk, each a plain file.
fn plain_files_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| {
            let entry = entry.unwrap();
            let file_type = entry.file_type().unwrap();
            assert!(file_type.is_file(), "{:?} is a {file_type:?}", entry.path());
            entry.path()
        })
        .collect()
}

async fn check(entries: &[Entry], queries: &[String]) {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("root");
    let chunks = stream::iter([Ok(Bytes::from(tar(entries)))]);
    let extracted = extract_tar_based_stream(
        chunks,
        ExtractDir::new(&root, UnpackLimit::DEFAULT),
        TarBasedFmt::Tar,
    )
    .await;

    // Nothing is written next to the root.
    for entry in fs::read_dir(tmp.path()).unwrap() {
        assert_eq!(entry.unwrap().path(), root);
    }

    match (Spec::extract(entries), extracted) {
        (Ok(spec), Ok(dir)) => {
            let files = dir.into_extracted_files();
            check_lookups(&spec, &files, queries);
            assert_eq!(plain_files_in(&root).len(), stored_ids(&spec).len());
            drop(files);
        }
        (Err(()), Err(_)) => (),
        (spec, extracted) => panic!(
            "spec {:?}, extraction {:?}",
            spec.map(|_| ()),
            extracted.map(|_| ())
        ),
    }

    // Nothing is left behind.
    assert_eq!(plain_files_in(&root), Vec::<PathBuf>::new());
}

#[tokio::test]
async fn extraction_refines_the_spec() {
    let queries = queries();
    for seed in 1..=2000u64 {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
        let len = rng.below(16) + 1;
        let mut entries = Vec::new();
        for _ in 0..len {
            entries.push(rng.entry(&entries));
        }

        let shown = format!("{entries:#?}");
        let run = tokio::spawn({
            let queries = queries.clone();
            async move { check(&entries, &queries).await }
        });
        if let Err(err) = run.await {
            panic!("seed {seed}: {err}, entries: {shown}");
        }
    }
}
