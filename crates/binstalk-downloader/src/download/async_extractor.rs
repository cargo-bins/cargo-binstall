use std::{
    future::Future,
    io::{self, Read},
    pin::Pin,
};

use async_compression::tokio::bufread;
use bytes::Bytes;
use futures_util::{Stream, TryStreamExt};
use tokio::io::{AsyncRead, AsyncWriteExt};
use tracing::{debug, warn};

use binstalk_types::errors::{IntoExn, IntoIo, Result};

use super::{
    CompressionFmt, TarBasedFmt,
    extract_fs::{EntryName, ExtractFs},
    extractor::create_tar_decoder,
};
use crate::{
    download::zip_extraction::do_extract_zip,
    utils::{StreamReadable, extract_with_blocking_task, stream_reader},
};

/// Write the download as the single file `name` in `fs`.
pub async fn extract_bin<S, F>(stream: S, fs: &mut F, name: &EntryName) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Send + Unpin,
    F: ExtractFs,
{
    debug!("Writing to `{}`", name.as_path().display());

    fs.write_file(name, &mut stream_reader(stream))
        .await
        .into_exn()
}

/// Decompress a single binary that was compressed without an archive around
/// it, and write it as [`extract_bin`] does.
pub async fn extract_compressed_bin<S, F>(
    stream: S,
    fs: &mut F,
    name: &EntryName,
    fmt: CompressionFmt,
) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Send + Unpin,
    F: ExtractFs,
{
    debug!("Decompressing {fmt} stream");

    let reader = stream_reader(stream);

    // A file made by concatenating compressed streams, which `cat a.gz b.gz`
    // gives and parallel compressors such as pigz and pbzip2 write, is still
    // one valid file, so read past the end of the first stream.
    macro_rules! decoder {
        ($decoder:ident) => {{
            let mut decoder = bufread::$decoder::new(reader);
            decoder.multiple_members(true);
            Box::pin(decoder) as Pin<Box<dyn AsyncRead + Send + '_>>
        }};
    }

    let mut decoder = match fmt {
        CompressionFmt::Gz => decoder!(GzipDecoder),
        CompressionFmt::Bz2 => decoder!(BzDecoder),
        CompressionFmt::Xz => decoder!(XzDecoder),
        CompressionFmt::Zst => decoder!(ZstdDecoder),
    };

    fs.write_file(name, &mut decoder).await.into_exn()
}

/// Extract a zip archive as it is downloaded.
pub async fn extract_zip<S, F>(stream: S, fs: &mut F) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Unpin + Send,
    F: ExtractFs,
{
    debug!("Extracting from zip archive");

    // Boxed, as the type of `into_io` in the future trips up the check that
    // it is `Send` in generic code.
    let reader: Box<dyn futures_util::io::AsyncBufRead + Unpin + Send + '_> =
        Box::new(stream.map_err(IntoIo::into_io).into_async_read());
    do_extract_zip(reader, fs).await
}

/// Finish `fs` after `res`, the result of extracting to it, and give it
/// back if both are `Ok`.
///
/// Also after an error, so that the write in flight is done before `fs` is
/// dropped. If this future is dropped instead, that write holds its own
/// handle to the file, which is removed after it.
pub async fn finish<F: ExtractFs>(mut fs: F, res: Result<()>) -> Result<F> {
    let finished = fs.finish().await;
    res.and(finished.into_exn()).map(|()| fs)
}

/// Extract the regular files, directories, symlinks and hard links of a tar
/// archive, on a blocking thread, then [`finish`] `fs` and give it back.
pub fn extract_tar_based_stream<S, F>(
    stream: S,
    fs: F,
    fmt: TarBasedFmt,
) -> impl Future<Output = Result<F>>
where
    S: Stream<Item = Result<Bytes>> + Send + Unpin,
    F: ExtractFs + 'static,
{
    debug!("Extracting from {fmt} archive");

    extract_with_blocking_fs(stream, fs, move |content, fs| {
        let mut tar = create_tar_decoder(content, fmt)?;
        let mut buf = vec![0; 1 << 16];

        for entry in tar.entries()? {
            let mut entry = entry?;

            let Some(name) = EntryName::new(&entry.path()?) else {
                continue;
            };

            match entry.header().entry_type() {
                tar::EntryType::Regular => write_file_blocking(fs, &name, &mut entry, &mut buf)?,
                tar::EntryType::Directory => fs.create_dir(&name)?,
                tar::EntryType::Symlink => {
                    let target = entry.link_name()?;
                    if let Some(target) = target.and_then(|target| name.resolve(&target)) {
                        fs.symlink(&name, &target)?;
                    }
                }
                // Its target, unlike a symlink's, is relative to the root.
                tar::EntryType::Link => {
                    let target = entry.link_name()?.unwrap_or_default();
                    match EntryName::normalize(&target) {
                        Some(target) => fs.hard_link(&name, &target)?,
                        None => warn!(
                            "Skip archive hard link {} to {target:?}, which is empty, too long, absolute or points outside, report to packager please",
                            name.as_path().display(),
                        ),
                    }
                }
                _ => (),
            }
        }

        Ok(())
    })
}

/// Run `f` on a blocking thread, with the download as a reader and `fs` to
/// write to, then [`finish`] `fs` and give it back.
fn extract_with_blocking_fs<S, F>(
    stream: S,
    mut fs: F,
    f: impl FnOnce(StreamReadable, &mut F) -> io::Result<()> + Send + 'static,
) -> impl Future<Output = Result<F>>
where
    S: Stream<Item = Result<Bytes>> + Send + Unpin,
    F: ExtractFs + 'static,
{
    extract_with_blocking_task(stream, move |rx| {
        let res = f(StreamReadable::new(rx), &mut fs);
        // Also after an error, as `finish` documents.
        let finished = futures_executor::block_on(fs.finish());
        res.and(finished).map(|()| fs)
    })
}

/// [`ExtractFs::write_file`] of `content`, read on this blocking thread,
/// with `buf` to read it into.
///
/// A tar entry can't be sent to another thread, as the reader must be, so
/// it is copied to the reader through a pipe. Both run here, outside of the
/// runtime, as `content` blocks to wait for the download.
fn write_file_blocking<F: ExtractFs>(
    fs: &mut F,
    name: &EntryName,
    content: &mut dyn Read,
    buf: &mut [u8],
) -> io::Result<()> {
    let (mut reader, mut writer) = tokio::io::duplex(1 << 16);
    // Owns `reader`, so that it is dropped once `write_file` returns, and a
    // copy that is not read to its end fails instead of waiting forever.
    let write = async move { fs.write_file(name, &mut reader).await };
    let copy = async move {
        loop {
            let n = content.read(buf)?;
            if n == 0 {
                return writer.shutdown().await;
            }
            writer.write_all(&buf[..n]).await?;
        }
    };
    // The first error stops both, so the copy doesn't wait on a pipe that
    // is no longer read.
    futures_executor::block_on(futures_util::future::try_join(write, copy)).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::{
        TooManyFiles, UnpackLimit, UnpackLimitExceeded,
        extract_fs::{
            ExtractDir,
            mem::{MemFs, Node},
        },
    };

    use std::{fs, io, io::Write, path::Path};

    use binstalk_types::errors::{Exn, FrameExt};
    use futures_util::stream;

    async fn compressed_bin<F: ExtractFs>(
        stream: impl Stream<Item = Result<Bytes>> + Send + Unpin,
        mut fs: F,
        name: EntryName,
        fmt: CompressionFmt,
    ) -> Result<F> {
        let res = extract_compressed_bin(stream, &mut fs, &name, fmt).await;
        finish(fs, res).await
    }

    async fn bin_file<F: ExtractFs>(
        stream: impl Stream<Item = Result<Bytes>> + Send + Unpin,
        mut fs: F,
        name: EntryName,
    ) -> Result<F> {
        let res = extract_bin(stream, &mut fs, &name).await;
        finish(fs, res).await
    }

    fn compress(fmt: CompressionFmt, data: &[u8]) -> Vec<u8> {
        match fmt {
            CompressionFmt::Gz => {
                let mut e =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            CompressionFmt::Bz2 => {
                let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            CompressionFmt::Xz => {
                let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
                e.write_all(data).unwrap();
                e.finish().unwrap()
            }
            CompressionFmt::Zst => zstd::stream::encode_all(data, 0).unwrap(),
        }
    }

    /// Feed `data` to the extractor a few bytes at a time, so that the
    /// decoders see stream boundaries in the middle of their headers.
    fn chunked(data: Vec<u8>) -> impl Stream<Item = Result<Bytes>> + Unpin {
        let chunks: Vec<_> = data
            .chunks(7)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        stream::iter(chunks)
    }

    const FMTS: [CompressionFmt; 4] = [
        CompressionFmt::Gz,
        CompressionFmt::Bz2,
        CompressionFmt::Xz,
        CompressionFmt::Zst,
    ];

    fn bin() -> EntryName {
        EntryName::new(Path::new("bin")).unwrap()
    }

    #[tokio::test]
    async fn compressed_bin_is_decompressed_to_path() {
        let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();

        for fmt in FMTS {
            let mem = compressed_bin(
                chunked(compress(fmt, &content)),
                MemFs::default(),
                EntryName::new(Path::new("bin-mycrate")).unwrap(),
                fmt,
            )
            .await
            .unwrap();

            assert_eq!(
                mem.0[Path::new("bin-mycrate")],
                Node::File(content.clone()),
                "{fmt}"
            );
        }
    }

    #[tokio::test]
    async fn concatenated_streams_are_one_file() {
        for fmt in FMTS {
            let mut data = compress(fmt, b"hello, ");
            data.extend(compress(fmt, b"world"));

            let mem = compressed_bin(chunked(data), MemFs::default(), bin(), fmt)
                .await
                .unwrap();

            assert_eq!(
                mem.0[Path::new("bin")],
                Node::File(b"hello, world".to_vec()),
                "{fmt}"
            );
        }
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error() {
        for fmt in FMTS {
            let mut data = compress(fmt, &[0x42; 4096]);
            data.truncate(data.len() / 2);

            compressed_bin(chunked(data), MemFs::default(), bin(), fmt)
                .await
                .unwrap_err();
        }
    }

    #[tokio::test]
    async fn uncompressed_data_is_an_error() {
        for fmt in FMTS {
            compressed_bin(
                chunked(b"\x7fELF not compressed".to_vec()),
                MemFs::default(),
                bin(),
                fmt,
            )
            .await
            .unwrap_err();
        }
    }

    /// Room in the budget for the tree of what is extracted.
    const NAMES: u64 = 1024;

    /// An [`ExtractFs`] that reads only the first 4 KiB of a file.
    struct Prefix;

    impl ExtractFs for Prefix {
        fn create_dir(&mut self, _: &EntryName) -> io::Result<()> {
            Ok(())
        }

        async fn write_file(
            &mut self,
            _: &EntryName,
            content: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
        ) -> io::Result<()> {
            let mut head = [0; 4096];
            tokio::io::AsyncReadExt::read_exact(content, &mut head).await?;
            Ok(())
        }

        fn symlink(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            Ok(())
        }

        fn hard_link(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            Ok(())
        }
    }

    /// A tar file not read to its end is an error, not a copy that waits
    /// forever for it to be read.
    #[test]
    fn tar_file_not_read_to_its_end_fails() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(512 << 10);
        builder
            .append_data(&mut header, "big", &[1; 512 << 10][..])
            .unwrap();
        let tar = builder.into_inner().unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let res = rt.block_on(async {
            let extract = extract_tar_based_stream(chunked(tar), Prefix, TarBasedFmt::Tar);
            tokio::time::timeout(std::time::Duration::from_secs(10), extract).await
        });
        // Not waiting for a copy that hangs, so that the test fails.
        rt.shutdown_background();
        let err = res.expect("the copy stops").err().expect("an error");
        assert!(format!("{err:?}").contains("broken pipe"), "{err:?}");
    }

    #[tokio::test]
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
        let tgz = compress(CompressionFmt::Gz, &builder.into_inner().unwrap());

        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join("out");

        let dir = ExtractDir::new(&path, UnpackLimit::new((1 << 20) + (1 << 19))).keep(true);
        let err = extract_tar_based_stream(chunked(tgz.clone()), dir, TarBasedFmt::Tgz)
            .await
            .unwrap_err();
        assert!(err.contains::<UnpackLimitExceeded>(), "{err:?}");
        // `a` whole, and no more of `b` than is left.
        let written = stored(&path);
        assert!(written <= (1 << 20) + (1 << 19), "{written}");

        fs::remove_dir_all(&path).unwrap();
        let dir = ExtractDir::new(&path, UnpackLimit::new((2 << 20) + NAMES));
        let extracted = extract_tar_based_stream(chunked(tgz), dir, TarBasedFmt::Tgz)
            .await
            .unwrap()
            .into_extracted_files();
        assert!(extracted.has_file(Path::new("b")));
    }

    /// The bytes of the files in `dir`, which kept them.
    fn stored(dir: &Path) -> u64 {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().metadata().unwrap().len())
            .sum()
    }

    #[tokio::test]
    async fn too_many_files_in_a_tar_is_a_bomb() {
        let mut builder = tar::Builder::new(Vec::new());
        for name in ["a", "b", "c"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, name, &[][..]).unwrap();
        }
        let tgz = compress(CompressionFmt::Gz, &builder.into_inner().unwrap());

        let tmp = binstalk_types::TempDir::new().unwrap();
        let mut dir = ExtractDir::new(tmp.path(), UnpackLimit::DEFAULT);
        dir.max_files = std::num::NonZeroU32::new(2).unwrap();
        let err = extract_tar_based_stream(chunked(tgz), dir, TarBasedFmt::Tgz)
            .await
            .unwrap_err();
        assert!(
            matches!(err.find::<TooManyFiles>(), Some(TooManyFiles { limit: 2 })),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn compressed_bin_bomb_is_stopped() {
        let zeros = vec![0; 4 << 20];

        for fmt in FMTS {
            let data = compress(fmt, &zeros);
            let tmp = binstalk_types::TempDir::new().unwrap();
            let (failed, ok) = (tmp.path().join("failed"), tmp.path().join("ok"));

            let dir = ExtractDir::new(&failed, UnpackLimit::new(1 << 20)).keep(true);
            let err = compressed_bin(chunked(data.clone()), dir, bin(), fmt)
                .await
                .unwrap_err();
            assert!(
                matches!(err.find::<UnpackLimitExceeded>(), Some(UnpackLimitExceeded { limit }) if *limit == 1 << 20),
                "{fmt}: {err:?}"
            );
            let written = stored(&failed);
            assert!(written <= 1 << 20, "{fmt}: {written}");

            let dir = ExtractDir::new(&ok, UnpackLimit::new((4 << 20) + NAMES));
            let files = compressed_bin(chunked(data), dir, bin(), fmt)
                .await
                .unwrap()
                .into_extracted_files();
            let bin = files.stored_file(Path::new("bin")).unwrap();
            assert_eq!(bin.len, 4 << 20, "{fmt}");
        }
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

        let mem = extract_tar_based_stream(chunked(tar), MemFs::default(), TarBasedFmt::Tar)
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

        let mem = extract_tar_based_stream(chunked(tar), MemFs::default(), TarBasedFmt::Tar)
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

        let mem = extract_tar_based_stream(chunked(tar), MemFs::default(), TarBasedFmt::Tar)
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

    #[tokio::test]
    async fn stream_error_waits_for_the_writer() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let chunks = stream::iter([
            Ok(Bytes::from(vec![1; 1 << 20])),
            Ok(Bytes::from(vec![2; 1 << 20])),
            Err(Exn::from(io::Error::other("connection reset"))),
        ]);

        let out = ExtractDir::new(dir.path(), UnpackLimit::DEFAULT);
        bin_file(chunks, out, bin()).await.unwrap_err();

        // Nothing writes to `bin` any more, so it was dropped, and removed.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
