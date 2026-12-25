//! The one API tar and zip archives are both read through: an
//! [`ArchiveVisitor`] is handed each [`ArchiveEntry`].

use std::{path::Path, pin::Pin};

use binstalk_types::errors::{IntoExn, IntoIo, Result};
use futures_util::TryStreamExt;
use tokio::io::AsyncRead;
use tracing::{debug, warn};

use super::{
    DynStream, PkgFmt, PkgFmtDecomposed,
    extract_fs::{EntryName, ExtractFs},
    tar_reader::read_tar,
    zip_reader::read_zip,
};

/// What an [`ArchiveEntry`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum EntryKind<'a> {
    Regular,
    Directory,
    /// A symlink to its target.
    Symlink(&'a Path),
    /// A hard link to its target, which is relative to the root of the
    /// archive. Only tar archives have them.
    HardLink(&'a Path),
    /// A device or a FIFO, which has no content.
    Other,
}

/// One entry of an archive.
pub struct ArchiveEntry<'a> {
    /// Its path in the archive, as the archive has it: it may be absolute or
    /// lead outside, see [`EntryName`].
    pub path: &'a Path,
    pub kind: EntryKind<'a>,
    /// Its content. What the visitor leaves unread is skipped.
    pub content: &'a mut (dyn AsyncRead + Unpin + Send),
}

/// What to do with each entry of an archive, whatever its format: tar and
/// zip archives are both read as `&mut dyn ArchiveVisitor`.
///
/// Implement it with `#[async_trait::async_trait]` too. Every [`ExtractFs`]
/// already is one, so a type implements only one of the two.
#[async_trait::async_trait]
pub trait ArchiveVisitor: Send {
    /// Called once per entry, not always in the archive's order. The content
    /// it leaves unread is skipped.
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()>;
}

/// An [`ExtractFs`] visits an archive by writing its regular files,
/// directories, symlinks and hard links.
#[async_trait::async_trait]
impl<F: ExtractFs> ArchiveVisitor for F {
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
        let Some(name) = EntryName::new(entry.path) else {
            return Ok(());
        };

        match entry.kind {
            EntryKind::Regular => self.write_file(&name, entry.content).await,
            EntryKind::Directory => self.create_dir(&name),
            EntryKind::Symlink(target) => match name.resolve(target) {
                Some(target) => self.symlink(&name, &target),
                None => Ok(()),
            },
            // Its target, unlike a symlink's, is relative to the root.
            EntryKind::HardLink(target) => match EntryName::normalize(target) {
                Some(target) => self.hard_link(&name, &target),
                None => {
                    warn!(
                        "Skip archive hard link {} to {:?}, which is empty, too long, absolute or points outside, report to packager please",
                        name.as_path().display(),
                        target,
                    );
                    Ok(())
                }
            },
            EntryKind::Other => Ok(()),
        }
        .into_exn()
    }
}

/// Hand each entry of the `fmt` archive `stream` holds to `visitor`.
pub(super) fn visit<'a>(
    stream: &'a mut DynStream<'_>,
    fmt: PkgFmt,
    visitor: &'a mut dyn ArchiveVisitor,
) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>> {
    debug!("Reading {fmt} archive");

    match fmt.decompose() {
        PkgFmtDecomposed::Tar(fmt) => Box::pin(read_tar(stream, fmt, visitor)),
        PkgFmtDecomposed::Zip => {
            let reader = stream.map_err(IntoIo::into_io).into_async_read();
            Box::pin(read_zip(reader, visitor))
        }
        PkgFmtDecomposed::Bin | PkgFmtDecomposed::CompressedBin(_) => {
            unreachable!("single files are refused by the callers")
        }
    }
}

#[cfg(unix)]
pub(super) fn path_from_bytes(bytes: &[u8]) -> Option<&Path> {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    Some(Path::new(OsStr::from_bytes(bytes)))
}

#[cfg(not(unix))]
pub(super) fn path_from_bytes(bytes: &[u8]) -> Option<&Path> {
    std::str::from_utf8(bytes).ok().map(Path::new)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::download::{
        TooManyFiles, UnpackLimit, UnpackLimitExceeded,
        extract_fs::{
            ExtractDir,
            mem::{MemFs, Node},
        },
        test_utils::{NAMES, chunked, compress, extract, stored},
    };
    use binstalk::fs::NativeFs;

    use std::{fs, io};

    use binstalk_types::errors::FrameExt;
    use tokio::io::AsyncRead;

    #[tokio::test(flavor = "multi_thread")]
    async fn tar_bomb_is_stopped() {
        // Two files of 1 MiB of zeros, so the cap covers the archive as a
        // whole and not each file.
        let mut builder = tar::Builder::new(Vec::new());
        for name in ["a", "b"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1 << 20);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, name, &[0; 1 << 20][..])
                .unwrap();
        }
        let tgz = compress(PkgFmt::Tgz, &builder.into_inner().unwrap());

        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join("out");

        let dir = ExtractDir::new(
            Arc::new(NativeFs::default()),
            &path,
            UnpackLimit::new((1 << 20) + (1 << 19)),
        )
        .keep(true);
        let err = extract(chunked(tgz.clone()), dir, PkgFmt::Tgz)
            .await
            .unwrap_err();
        assert!(err.contains::<UnpackLimitExceeded>(), "{err:?}");
        // `a` whole, and no more of `b` than is left.
        let written = stored(&path);
        assert!(written <= (1 << 20) + (1 << 19), "{written}");

        fs::remove_dir_all(&path).unwrap();
        let dir = ExtractDir::new(
            Arc::new(NativeFs::default()),
            &path,
            UnpackLimit::new((2 << 20) + NAMES),
        );
        let extracted = extract(chunked(tgz), dir, PkgFmt::Tgz)
            .await
            .unwrap()
            .into_extracted_files();
        assert!(extracted.has_file(Path::new("b")));
    }

    /// Records the first 3 bytes of each file.
    #[derive(Default)]
    struct Heads(Vec<(EntryName, [u8; 3])>);

    impl ExtractFs for Heads {
        fn create_dir(&mut self, _: &EntryName) -> io::Result<()> {
            Ok(())
        }

        async fn write_file(
            &mut self,
            name: &EntryName,
            content: &mut (dyn AsyncRead + Unpin + Send),
        ) -> io::Result<()> {
            let mut head = [0; 3];
            tokio::io::AsyncReadExt::read_exact(content, &mut head).await?;
            self.0.push((name.clone(), head));
            Ok(())
        }

        fn symlink(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            Ok(())
        }

        fn hard_link(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            Ok(())
        }
    }

    /// What `write_file` leaves of a tar file is skipped.
    #[tokio::test]
    async fn tar_file_read_partly_is_skipped() {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, byte) in [("a", 1), ("b", 2), ("c", 3)] {
            let mut header = tar::Header::new_gnu();
            header.set_size(512 << 10);
            builder
                .append_data(&mut header, name, &[byte; 512 << 10][..])
                .unwrap();
        }
        let tar = builder.into_inner().unwrap();

        let heads = extract(chunked(tar), Heads::default(), PkgFmt::Tar)
            .await
            .unwrap();
        let name = |name| EntryName::new(Path::new(name)).unwrap();
        assert_eq!(
            heads.0,
            [
                (name("a"), [1; 3]),
                (name("b"), [2; 3]),
                (name("c"), [3; 3])
            ]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn too_many_files_in_a_tar_is_a_bomb() {
        let mut builder = tar::Builder::new(Vec::new());
        for name in ["a", "b", "c"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, &[][..]).unwrap();
        }
        let tgz = compress(PkgFmt::Tgz, &builder.into_inner().unwrap());

        let tmp = binstalk_types::TempDir::new().unwrap();
        let mut dir = ExtractDir::new(
            Arc::new(NativeFs::default()),
            tmp.path(),
            UnpackLimit::DEFAULT,
        );
        dir.max_files = std::num::NonZeroU32::new(2).unwrap();
        let err = extract(chunked(tgz), dir, PkgFmt::Tgz).await.unwrap_err();
        assert!(
            matches!(err.find::<TooManyFiles>(), Some(TooManyFiles { limit: 2 })),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn tar_symlinks_are_passed_on_resolved() {
        let mut builder = tar::Builder::new(Vec::new());
        for (name, target) in [("d/l", "../f"), ("up", ".."), ("abs", "/f"), ("e", "")] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            // Set by hand, as the builder refuses some of these.
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
            header.set_cksum();
            builder.append(&header, &b""[..]).unwrap();
        }
        let tar = builder.into_inner().unwrap();

        let mem = extract(chunked(tar), MemFs::default(), PkgFmt::Tar)
            .await
            .unwrap();

        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [("d/l".into(), Node::Symlink("f".into()))]
        );
    }

    #[tokio::test]
    async fn tar_hard_links_are_passed_on_from_the_root() {
        let mut builder = tar::Builder::new(Vec::new());
        for (entry_type, name, target) in [
            (tar::EntryType::Regular, "d/bin", ""),
            (tar::EntryType::Link, "d/link", "d/bin"),
            (tar::EntryType::Link, "out", "../x"),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(entry_type);
            header.set_size(0);
            // Set by hand, as the builder refuses some of these.
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.as_old_mut().linkname[..target.len()].copy_from_slice(target.as_bytes());
            header.set_cksum();
            builder.append(&header, &b""[..]).unwrap();
        }
        let tar = builder.into_inner().unwrap();

        let mem = extract(chunked(tar), MemFs::default(), PkgFmt::Tar)
            .await
            .unwrap();

        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [
                ("d/bin".into(), Node::File(Vec::new())),
                ("d/link".into(), Node::HardLink("d/bin".into())),
            ]
        );
    }

    #[tokio::test]
    async fn tar_files_and_dirs_are_passed_on_normalized() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut add = |entry_type, name: &str, data: &[u8]| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(entry_type);
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            // Set by hand, as the builder refuses names with `..`.
            header.as_old_mut().name[..name.len()].copy_from_slice(name.as_bytes());
            header.set_cksum();
            builder.append(&header, data).unwrap();
        };
        add(tar::EntryType::Directory, "d/", b"");
        add(tar::EntryType::Regular, "d/bin", b"elf");
        add(tar::EntryType::Regular, "./a/../x", b"x");
        add(tar::EntryType::Regular, "../escape", b"x");
        add(tar::EntryType::Fifo, "fifo", b"");
        let tar = builder.into_inner().unwrap();

        let mem = extract(chunked(tar), MemFs::default(), PkgFmt::Tar)
            .await
            .unwrap();

        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [
                ("d".into(), Node::Dir),
                ("d/bin".into(), Node::File(b"elf".to_vec())),
                ("x".into(), Node::File(b"x".to_vec())),
            ]
        );
    }
}
