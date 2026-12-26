//! What extraction does to the file system, behind [`ExtractFs`], so that what
//! an archive may write is decided in one place and each extractor only says
//! what the archive holds.
#![expect(clippy::disallowed_methods, reason = "not moved to `Fs` yet")]

use std::{
    fs::{self, File},
    future::Future,
    io::{self, Write},
    num::NonZeroU32,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use binstalk_types::errors::IntoIo;
use bytes::BufMut;
use normalize_path::NormalizePath;
use tempfile::NamedTempFile;
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    task::{block_in_place, yield_now},
};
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
/// The methods are called from async code, so the ones other than
/// [`write_file`](Self::write_file) must not block, e.g. by keeping what they
/// create in memory as [`ExtractDir`] does. An error made with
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
}

/// [`ExtractFs`] for a directory on disk.
///
/// Only files are written to it, each as a temporary file of its own with a
/// random name, held open and removed once it has no name in the archive
/// left, so nothing in the archive decides where on disk anything goes. The
/// tree the archive describes, with its dirs and symlinks, is kept in
/// [`ExtractedFiles`] instead. What it writes, and keeps of that tree, is
/// capped by an [`UnpackLimit`].
///
/// Files are created and written in [`block_in_place`], which panics when
/// called from async code on a current-thread tokio runtime.
///
/// Each file takes a file descriptor until [`ExtractedFiles`] is dropped, so
/// at most [`ExtractDir::MAX_FILES`] are written, and an archive of more fails
/// to extract with [`TooManyFiles`](super::TooManyFiles).
/// That is more than the default soft limit on open files (1024 on Linux, 256
/// on macOS), which a caller should raise, as cargo-binstall does with
/// `RLIMIT_NOFILE`, or it may fail with "Too many open files" first.
#[derive(Debug)]
pub struct ExtractDir {
    root: PathBuf,
    keep: bool,
    files_written: u32,
    pub(super) max_files: NonZeroU32,
    budget: UnpackBudget,
    extracted_files: ExtractedFiles,
    /// What a file is read into before it is written, allocated by the
    /// first [`ExtractFs::write_file`]. Its length is how much of it earlier
    /// reads filled, kept across files, which later reads go into without
    /// zeroing it.
    buf: Vec<u8>,
}

impl ExtractDir {
    /// How many files are written at most, far more than packages have.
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
            buf: Vec::new(),
        }
    }

    /// Keep the files written when they are dropped or replaced, such as for
    /// `--no-cleanup`.
    pub fn keep(mut self, keep: bool) -> Self {
        self.keep = keep;
        self
    }

    /// The tree of what was extracted.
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
        let Self {
            root,
            keep,
            files_written,
            budget,
            buf,
            ..
        } = self;
        const BUF_LEN: usize = 1 << 20;
        buf.reserve_exact(BUF_LEN - buf.len());
        let (mut file, mut filled) = (None, 0);
        // The file is created with the first full buffer, or at the end, so
        // that a small file takes one `block_in_place`.
        let file = loop {
            // A bit at a time, as decompressors may take time in proportion
            // to the whole buffer for each chunk of input (64 MiB at once
            // from a zip entry took 37 s).
            let end = BUF_LEN.min(filled + (1 << 16));
            let init = buf.len();
            let n = if filled < init {
                content.read(&mut buf[filled..end.min(init)]).await?
            } else {
                // Past what earlier reads filled, into its spare capacity,
                // which readers that need it initialised, such as the zip
                // entry's `Compat`, zero on each read: a cost accepted for the
                // first zip file, until the buffer is filled once.
                content.read_buf(&mut (&mut *buf).limit(end - init)).await?
            };
            filled += n;
            if filled < BUF_LEN && n > 0 {
                continue;
            }
            let done = block_in_place(|| {
                if file.is_none() {
                    file = Some(create_file(root, *keep, *files_written == 0)?);
                    *files_written += 1;
                }
                let written = file.as_ref().expect("made above");
                budget.writer(written.as_file()).write_all(&buf[..filled])?;
                if n > 0 {
                    return Ok(None);
                }
                // Held open only for reading, or a bin installed as a hard
                // link to it can't be run while it is (ETXTBSY).
                let (file, path) = file.take().expect("made above").into_parts();
                drop(file);
                io::Result::Ok(Some(NamedTempFile::from_parts(File::open(&path)?, path)))
            });
            // If the runtime was shut down in the meantime, the timeouts of the
            // download would panic when polled. This ends the task before that,
            // also if writing failed: the rest of the download may still be read.
            yield_now().await;
            filled = 0;
            if let Some(file) = done? {
                break file;
            }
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
}

/// A new file in `root`, created with it if `first`, kept if `keep`.
fn create_file(root: &Path, keep: bool, first: bool) -> io::Result<NamedTempFile> {
    if first {
        fs::create_dir_all(root)?;
    }
    // A plain file, which `tempfile` would mark temporary on Windows, for
    // the bin installed as a hard link to it.
    tempfile::Builder::new()
        .disable_cleanup(keep)
        .make_in(root, |path| File::create_new(path))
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
    use std::{
        pin::{Pin, pin},
        task::{Context, Poll},
        thread,
        time::Duration,
    };

    use binstalk_types::{
        LinkKind, PackageFiles, TempDir,
        errors::{FrameExt, IntoExn},
    };
    use futures_util::FutureExt;
    use tokio::{io::ReadBuf, runtime::Runtime, time::sleep};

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

    fn read(files: &ExtractedFiles, path: &str) -> Vec<u8> {
        fs::read(files.stored_file(Path::new(path)).unwrap().path()).unwrap()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn root_is_created_on_first_write() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");

        let mut dir = extract_dir(&root);
        dir.create_dir(&name("d")).unwrap();
        assert!(!root.exists());

        write(&mut dir, "d/f", b"x").await.unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "d/f"), b"x");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_plain_files_are_written_inside_the_root() {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("out");

        let mut dir = extract_dir(&root);
        write(&mut dir, "a/./../b", b"x").await.unwrap();
        dir.create_dir(&name("d")).unwrap();
        dir.symlink(&name("l"), &name("b")).unwrap();

        let files = dir.into_extracted_files();
        assert_eq!(read(&files, "b"), b"x");
        assert_eq!(
            files.stored_file(Path::new("l")).map(|file| file.path()),
            files.stored_file(Path::new("b")).map(|file| file.path())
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

    #[tokio::test(flavor = "multi_thread")]
    async fn replaced_files_are_removed() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        write(&mut dir, "f", b"1").await.unwrap();
        write(&mut dir, "f", b"2").await.unwrap();

        dir.symlink(&name("f"), &name("g")).unwrap();

        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        write(&mut dir, "g", b"3").await.unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "f"), b"3");
    }

    /// A file larger than the buffer it is written through is whole.
    #[tokio::test(flavor = "multi_thread")]
    async fn files_larger_than_the_buffer_are_whole() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());

        let big: Vec<u8> = (0..(3 << 20) + 5).map(|n: u32| n as u8).collect();
        write(&mut dir, "big", &big).await.unwrap();
        write(&mut dir, "small", b"x").await.unwrap();

        let files = dir.into_extracted_files();
        assert!(read(&files, "big") == big);
        assert_eq!(read(&files, "small"), b"x");
    }

    /// What earlier reads filled of the buffer is kept for the next file,
    /// which reads into it without zeroing it, even with a reader that zeroes
    /// what is not initialised, as the zip entry's `Compat` does.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_buffer_stays_filled_across_files() {
        /// Reads as much of `data` as fits, after it zeroes what is not
        /// initialised of the buffer, which it counts.
        struct Zeroing<'a> {
            data: &'a [u8],
            zeroed: usize,
        }

        impl AsyncRead for Zeroing<'_> {
            fn poll_read(
                mut self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                self.zeroed += buf.capacity() - buf.initialized().len();
                buf.initialize_unfilled();
                let (read, rest) = self.data.split_at(buf.remaining().min(self.data.len()));
                buf.put_slice(read);
                self.data = rest;
                std::task::Poll::Ready(Ok(()))
            }
        }

        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        let data: Vec<u8> = (0..200_000).map(|n: u32| n as u8).collect();
        let mut zeroed = Vec::new();
        for name in ["a", "b"] {
            let mut reader = Zeroing {
                data: &data,
                zeroed: 0,
            };
            dir.write_file(&self::name(name), &mut reader)
                .await
                .unwrap();
            zeroed.push(reader.zeroed);
        }
        // Four 64 KiB reads and the one that finds the end of `a`, then only
        // that last one for `b`.
        assert_eq!(zeroed, [5 << 16, 1 << 16]);

        let files = dir.into_extracted_files();
        assert!(read(&files, "a") == data);
        assert!(read(&files, "b") == data);
    }

    /// A read that fails before any file is created is not counted, so the
    /// next write still creates the root and fits under `max_files`.
    #[tokio::test(flavor = "multi_thread")]
    async fn failed_read_before_creating_is_not_counted() {
        struct FailingRead;

        impl AsyncRead for FailingRead {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _: &mut std::task::Context<'_>,
                _: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<io::Result<()>> {
                std::task::Poll::Ready(Err(io::Error::other("boom")))
            }
        }

        let tmp = TempDir::new().unwrap();
        let root = tmp.path().join("a/b");
        let mut dir = ExtractDir {
            max_files: NonZeroU32::new(1).unwrap(),
            ..extract_dir(&root)
        };

        dir.write_file(&name("x"), &mut FailingRead)
            .await
            .unwrap_err();
        assert!(!root.exists());

        write(&mut dir, "f", b"ok").await.unwrap();
        assert_eq!(read(&dir.into_extracted_files(), "f"), b"ok");
    }

    /// A download with a timeout, whose timer panics when polled after the shutdown.
    #[test]
    fn runtime_shut_down_while_writing_ends_the_task() {
        struct TimedRead;

        impl AsyncRead for TimedRead {
            fn poll_read(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                assert!(pin!(sleep(Duration::from_secs(60))).poll(cx).is_pending());
                buf.put_slice(&[0; 1 << 10]);
                Poll::Ready(Ok(()))
            }
        }

        for _ in 0..10 {
            let tmp = TempDir::new().unwrap();
            let mut dir = extract_dir(tmp.path());
            let runtime = Runtime::new().unwrap();
            let task = runtime.spawn(async move {
                dir.write_file(&name("f"), &mut TimedRead).await.unwrap();
            });
            while fs::read_dir(tmp.path()).unwrap().next().is_none() {
                thread::sleep(Duration::from_millis(1));
            }
            drop(runtime);
            assert!(task.now_or_never().unwrap().unwrap_err().is_cancelled());
        }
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
    async fn files_are_removed_when_dropped_unless_kept() {
        for keep in [false, true] {
            let tmp = TempDir::new().unwrap();
            let mut dir = extract_dir(tmp.path()).keep(keep);
            write(&mut dir, "f", b"1").await.unwrap();
            write(&mut dir, "f", b"2").await.unwrap();
            drop(dir.into_extracted_files());
            let left = fs::read_dir(tmp.path()).unwrap().count();
            assert_eq!(left, if keep { 2 } else { 0 }, "{keep}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hard_links_are_links_to_the_same_file() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        write(&mut dir, "f", b"1").await.unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("g")).unwrap();

        let files = dir.into_extracted_files();
        let f = files.package_file(Path::new("f")).unwrap();
        assert_eq!(f.link_kind, None);
        for path in ["g", "h"] {
            let link = files.package_file(Path::new(path)).unwrap();
            assert_eq!(link.link_kind, Some(LinkKind::HardLink), "{path}");
            assert!(Arc::ptr_eq(&link.source, &f.source), "{path}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn hard_links_share_a_file_until_it_has_no_name() {
        let tmp = TempDir::new().unwrap();
        let mut dir = extract_dir(tmp.path());
        let stored = || fs::read_dir(tmp.path()).unwrap().count();

        write(&mut dir, "f", b"1").await.unwrap();
        dir.symlink(&name("l"), &name("f")).unwrap();
        dir.hard_link(&name("g"), &name("f")).unwrap();
        dir.hard_link(&name("h"), &name("l")).unwrap();
        // Not a file extracted before.
        dir.hard_link(&name("x"), &name("missing")).unwrap();
        dir.hard_link(&name("g"), &name("g")).unwrap();
        assert_eq!(stored(), 1);

        // Its other name keeps it, and `h` is a symlink to `f` too.
        write(&mut dir, "f", b"2").await.unwrap();
        assert_eq!(stored(), 2);
        // Its last name does not.
        write(&mut dir, "g", b"3").await.unwrap();
        assert_eq!(stored(), 2);

        let files = dir.into_extracted_files();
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

        let files = dir.into_extracted_files();
        assert!(files.has_file(Path::new(&deep)));
    }
}
