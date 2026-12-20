//! What extraction does to the file system, behind [`ExtractFs`], so that what
//! an archive may write is decided in one place and each extractor only says
//! what the archive holds.

use std::{
    fs,
    future::Future,
    io,
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use binstalk_types::errors::IntoIo;
use normalize_path::NormalizePath;
use tokio::io::{AsyncRead, AsyncReadExt};
use tracing::warn;

use super::{
    UnpackBudget, UnpackLimit,
    arena::BufArena,
    extracted_files::{ExtractedFiles, ExtractedFilesEntry, StoredFile},
};

/// The file system [`Download::and_extract`](super::Download::and_extract)
/// extracts to, such as [`ExtractDir`].
///
/// Entries, and what symlinks lead to, are named by an [`EntryName`], which
/// is always inside the extraction root.
///
/// The methods are called from async code, so only
/// [`write_file`](Self::write_file) and [`finish`](Self::finish) may wait,
/// and the others should only keep the tree in memory. An error made with
/// [`into_io`](binstalk_types::errors::into_io) is returned as the error it
/// wraps, e.g. [`UnpackLimitExceeded`](super::UnpackLimitExceeded).
pub trait ExtractFs: Send {
    /// Create the directory `name`, with its parents.
    fn create_dir(&mut self, name: &EntryName) -> io::Result<()>;

    /// Create the file `name`, with its parents, replacing a file or symlink
    /// already there, and fill it with `content`, read to its end (zip
    /// extraction fails otherwise).
    fn write_file(
        &mut self,
        name: &EntryName,
        content: &mut (dyn AsyncRead + Unpin + Send),
    ) -> impl Future<Output = io::Result<()>> + Send;

    /// Create `name` as a symlink to `target`, as [`EntryName::resolve`]
    /// gives it (so `..` in it is resolved by name, not through symlinks),
    /// replacing a file or symlink already there.
    fn symlink(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()>;

    /// Create `name` as another name of the file or symlink `target` itself
    /// (not what a symlink leads to), which is extracted already, replacing
    /// a file or symlink already there, as a tar hard link does.
    fn hard_link(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()>;

    /// Called once the archive is extracted, to write what is left and wait
    /// for it.
    fn finish(&mut self) -> impl Future<Output = io::Result<()>> + Send {
        async { Ok(()) }
    }
}

/// [`ExtractFs`] for a directory on disk.
///
/// The files are written one after another to a single temporary file in
/// it, through a buffer in memory, and kept as where they are in it, so
/// nothing in the archive decides where on disk anything goes. The tree the
/// archive describes, with its dirs and symlinks, is kept in
/// [`ExtractedFiles`] instead. What it writes, and keeps of that tree, is
/// capped by an [`UnpackLimit`], and at most [`ExtractDir::MAX_FILES`] files
/// are written, or extraction fails with [`TooManyFiles`](super::TooManyFiles).
#[derive(Debug)]
pub struct ExtractDir {
    root: PathBuf,
    keep: bool,
    files_written: u32,
    pub(super) max_files: NonZeroU32,
    budget: UnpackBudget,
    extracted_files: ExtractedFiles,
    /// Made when the first file is written.
    arena: Option<BufArena>,
}

impl ExtractDir {
    /// How many files are written at most, far more than packages have.
    ///
    /// The tree's memory is charged to the unpack limit, but that is sized
    /// for disk, so this keeps an archive of many empty files to a few MB.
    /// The zip reader caps the entries it holds by it too.
    pub const MAX_FILES: NonZeroU32 = NonZeroU32::new(10_000).unwrap();

    /// Extract to `root`, which is created when the first file is written,
    /// up to `limit`, such as the [`Client::unpack_limit`](crate::remote::Client::unpack_limit)
    /// of the client downloading.
    pub fn new(root: &Path, limit: UnpackLimit) -> Self {
        Self {
            root: root.to_owned(),
            keep: false,
            files_written: 0,
            max_files: Self::MAX_FILES,
            budget: UnpackBudget::new(limit),
            extracted_files: ExtractedFiles::new(),
            arena: None,
        }
    }

    /// Keep the file the files are written to, such as for `--no-cleanup`.
    pub fn keep(mut self, keep: bool) -> Self {
        self.keep = keep;
        self
    }

    /// The tree of what was extracted, once [`ExtractFs::finish`] was
    /// called.
    pub fn into_extracted_files(self) -> ExtractedFiles {
        self.extracted_files
    }

    /// Add `entry` as `name`, taking what that keeps in memory from the
    /// budget too, as nothing on disk limits it any more.
    fn add(&mut self, name: &EntryName, entry: ExtractedFilesEntry) -> io::Result<()> {
        let added = self.extracted_files.add(name, entry)?;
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
        if name.is_none() && !is_root(path) {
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

/// Whether `path` is the extraction root, such as `.` or tar's `./`.
pub(super) fn is_root(path: &Path) -> bool {
    path.try_normalize()
        .is_some_and(|path| path == Path::new("."))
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

    async fn write_file(
        &mut self,
        name: &EntryName,
        content: &mut (dyn AsyncRead + Unpin + Send),
    ) -> io::Result<()> {
        if self.files_written == self.max_files.get() {
            return Err(super::TooManyFiles {
                limit: self.max_files.get(),
            }
            .into_io());
        }
        self.files_written += 1;

        if self.arena.is_none() {
            let file = tokio::task::block_in_place(|| {
                fs::create_dir_all(&self.root)?;
                tempfile::Builder::new()
                    .prefix(".extracted")
                    .disable_cleanup(self.keep)
                    .tempfile_in(&self.root)
            })?;
            self.arena = Some(BufArena::new(Arc::new(file)));
        }
        let Self { arena, budget, .. } = self;
        let arena = arena.as_mut().expect("made above");

        let offset = arena.pos();
        loop {
            // Straight into the buffer the file is written from, a bit at a
            // time, as decompressors may take time in proportion to the
            // whole buffer for each chunk of input (64 MiB at once from a
            // zip entry took 37 s).
            let spare = arena.spare()?;
            let len = spare.len().min(1 << 16);
            let n = content.read(&mut spare[..len]).await?;
            if n == 0 {
                break;
            }
            budget.take(n as u64)?;
            arena.advance(n);
        }
        let file = StoredFile {
            arena: arena.file().clone(),
            offset,
            len: arena.pos() - offset,
        };

        self.add(name, ExtractedFilesEntry::File(Arc::new(file)))
    }

    fn symlink(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
        self.add(name, ExtractedFilesEntry::Symlink(target.as_path().into()))
    }

    fn hard_link(&mut self, name: &EntryName, target: &EntryName) -> io::Result<()> {
        // `target` itself, as `link(2)` does on Linux, without following
        // symlinks, which would make each hard link cost a lookup the archive
        // can make slow.
        let entry = match self.extracted_files.entry(target.as_path()) {
            Some(ExtractedFilesEntry::File(file) | ExtractedFilesEntry::HardLink(file)) => {
                ExtractedFilesEntry::HardLink(file.clone())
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

    async fn finish(&mut self) -> io::Result<()> {
        match &mut self.arena {
            Some(arena) => arena.finish(),
            None => Ok(()),
        }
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

        async fn write_file(
            &mut self,
            name: &EntryName,
            content: &mut (dyn AsyncRead + Unpin + Send),
        ) -> io::Result<()> {
            let mut data = Vec::new();
            content.read_to_end(&mut data).await?;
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
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use binstalk_types::{
        LinkKind, TempDir,
        errors::{FrameExt, IntoExn},
    };

    use super::*;

    use crate::download::UnpackLimit;

    fn name(path: &str) -> EntryName {
        EntryName::new(Path::new(path)).unwrap()
    }

    fn extract_dir(root: &Path) -> ExtractDir {
        ExtractDir::new(root, UnpackLimit::DEFAULT)
    }

    async fn write(dir: &mut ExtractDir, path: &str, data: &[u8]) -> io::Result<()> {
        dir.write_file(&name(path), &mut &*data).await
    }

    /// The tree, once what is written is.
    async fn finish(mut dir: ExtractDir) -> ExtractedFiles {
        dir.finish().await.unwrap();
        dir.into_extracted_files()
    }

    fn read(files: &ExtractedFiles, path: &str) -> Vec<u8> {
        let mut data = Vec::new();
        let file = files.stored_file(Path::new(path)).unwrap();
        file.reader().unwrap().read_to_end(&mut data).unwrap();
        data
    }

    fn count(dir: &Path) -> usize {
        fs::read_dir(dir).unwrap().count()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn root_is_created_on_first_write() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");

        let mut dir = extract_dir(&root);
        dir.create_dir(&name("d")).unwrap();
        assert!(!root.exists());

        write(&mut dir, "d/f", b"x").await.unwrap();
        assert_eq!(read(&finish(dir).await, "d/f"), b"x");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn one_file_is_written_inside_the_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("out");

        let mut dir = extract_dir(&root);
        write(&mut dir, "a/./../b", b"x").await.unwrap();
        write(&mut dir, "c", b"yz").await.unwrap();
        dir.create_dir(&name("d")).unwrap();
        dir.symlink(&name("l"), &name("b")).unwrap();

        let files = finish(dir).await;
        assert_eq!(read(&files, "b"), b"x");
        assert_eq!(read(&files, "c"), b"yz");
        assert!(Arc::ptr_eq(
            files.stored_file(Path::new("l")).unwrap(),
            files.stored_file(Path::new("b")).unwrap()
        ));
        assert!(files.get_dir(Path::new("d")).is_some());

        assert_eq!(count(tmp.path()), 1);
        assert_eq!(count(&root), 1);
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

    #[tokio::test(flavor = "multi_thread")]
    async fn later_files_replace_earlier_ones() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        write(&mut dir, "f", b"1").await.unwrap();
        write(&mut dir, "f", b"2").await.unwrap();
        dir.symlink(&name("f"), &name("g")).unwrap();
        write(&mut dir, "g", b"3").await.unwrap();

        assert_eq!(read(&finish(dir).await, "f"), b"3");
    }

    /// Files are written through a buffer, so one larger than it, and the
    /// files after it, land where they should.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_across_the_buffer_are_whole() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        let big: Vec<u8> = (0..(3 << 20) + 5).map(|n: u32| n as u8).collect();
        write(&mut dir, "a", b"before").await.unwrap();
        write(&mut dir, "big", &big).await.unwrap();
        write(&mut dir, "b", b"after").await.unwrap();

        let files = finish(dir).await;
        assert_eq!(read(&files, "a"), b"before");
        assert!(read(&files, "big") == big);
        assert_eq!(read(&files, "b"), b"after");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn too_many_files_is_a_bomb() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir {
            max_files: NonZeroU32::new(3).unwrap(),
            ..extract_dir(tmp.path())
        };
        for n in 0..3 {
            write(&mut dir, &n.to_string(), b"").await.unwrap();
        }
        let err = write(&mut dir, "3", b"").await.unwrap_err();
        assert!(matches!(
            err.into_exn().find::<crate::download::TooManyFiles>(),
            Some(crate::download::TooManyFiles { limit: 3 })
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_file_is_removed_when_dropped_unless_kept() {
        for keep in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut dir = extract_dir(tmp.path()).keep(keep);
            write(&mut dir, "f", b"1").await.unwrap();
            write(&mut dir, "f", b"2").await.unwrap();
            drop(finish(dir).await);
            assert_eq!(count(tmp.path()), usize::from(keep), "{keep}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn the_file_is_removed_after_an_error() {
        let tmp = TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::new(1 << 20));
        write(&mut dir, "a", &[1; 3 << 19]).await.unwrap_err();
        dir.finish().await.unwrap();
        drop(dir);
        assert_eq!(count(tmp.path()), 0);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hard_links_are_links_to_the_same_file() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        write(&mut dir, "f", b"1").await.unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("g")).unwrap();

        let files = finish(dir).await;
        let (f, kind) = files.package_file(Path::new("f")).unwrap();
        assert_eq!(kind, None);
        for path in ["g", "h"] {
            let (link, kind) = files.package_file(Path::new(path)).unwrap();
            assert_eq!(kind, Some(LinkKind::HardLink), "{path}");
            assert!(Arc::ptr_eq(link, f), "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hard_links_keep_their_file_when_a_name_is_replaced() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        write(&mut dir, "f", b"1").await.unwrap();
        dir.symlink(&name("l"), &name("f")).unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("l")).unwrap();
        // Not a file extracted before.
        dir.hard_link(&name("x"), &name("missing")).unwrap();
        dir.hard_link(&name("g"), &name("g")).unwrap();

        write(&mut dir, "f", b"2").await.unwrap();
        write(&mut dir, "g", b"3").await.unwrap();

        let files = finish(dir).await;
        // `h` is a symlink to `f` too.
        assert_eq!(read(&files, "h"), b"2");
        assert_eq!(read(&files, "g"), b"3");
        assert!(!files.has_file(Path::new("x")));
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
    #[tokio::test(flavor = "multi_thread")]
    async fn long_and_deep_names() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        let deep = "a/".repeat(2047) + "f";
        write(&mut dir, &deep, b"x").await.unwrap();

        let files = finish(dir).await;
        assert!(files.has_file(Path::new(&deep)));
    }
}
