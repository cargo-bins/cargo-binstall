use std::{
    borrow::Cow,
    fs,
    future::Future,
    io::{self, Write},
    path::{Component, Path, PathBuf},
    pin::Pin,
};

use async_compression::tokio::bufread;
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tempfile::tempfile as create_tmpfile;
use tokio::{io::AsyncRead, sync::mpsc};
use tokio_util::io::{ReaderStream, StreamReader};
use tracing::debug;

use super::{
    CompressionFmt, DownloadError, ExtractedFiles, TarBasedFmt, UnpackBudget, extractor::*,
};
use crate::{
    download::zip_extraction::do_extract_zip,
    utils::{StreamReadable, extract_with_blocking_task},
};

pub async fn extract_bin<S>(
    stream: S,
    path: &Path,
    mut budget: UnpackBudget,
) -> Result<ExtractedFiles, DownloadError>
where
    S: Stream<Item = Result<Bytes, DownloadError>> + Send + Sync + Unpin,
{
    debug!("Writing to `{}`", path.display());

    extract_with_blocking_decoder(stream, path, move |rx, path| {
        let mut extracted_files = ExtractedFiles::new();

        extracted_files.add_file(Path::new(path.file_name().unwrap()));

        write_stream_to_file(rx, budget.writer(fs::File::create(path)?))?;

        Ok(extracted_files)
    })
    .await
}

/// Decompress a single binary that was compressed without an archive around
/// it, and write it to `path` as [`extract_bin`] does.
pub async fn extract_compressed_bin<S>(
    stream: S,
    path: &Path,
    fmt: CompressionFmt,
    budget: UnpackBudget,
) -> Result<ExtractedFiles, DownloadError>
where
    S: Stream<Item = Result<Bytes, DownloadError>> + Send + Sync + Unpin,
{
    debug!("Decompressing {fmt} stream");

    let reader = StreamReader::new(stream);

    // A file made by concatenating compressed streams, which `cat a.gz b.gz`
    // gives and parallel compressors such as pigz and pbzip2 write, is still
    // one valid file, so read past the end of the first stream.
    macro_rules! decoder {
        ($decoder:ident) => {{
            let mut decoder = bufread::$decoder::new(reader);
            decoder.multiple_members(true);
            Box::pin(decoder) as Pin<Box<dyn AsyncRead + Send + Sync + '_>>
        }};
    }

    let decoder = match fmt {
        CompressionFmt::Gz => decoder!(GzipDecoder),
        CompressionFmt::Bz2 => decoder!(BzDecoder),
        CompressionFmt::Xz => decoder!(XzDecoder),
        CompressionFmt::Zst => decoder!(ZstdDecoder),
    };

    extract_bin(
        ReaderStream::new(decoder).map(|res| res.map_err(DownloadError::from)),
        path,
        budget,
    )
    .await
}

pub async fn extract_zip<S>(
    stream: S,
    path: &Path,
    mut budget: UnpackBudget,
) -> Result<ExtractedFiles, DownloadError>
where
    S: Stream<Item = Result<Bytes, DownloadError>> + Unpin + Send + Sync,
{
    debug!("Downloading from zip archive to tempfile");

    extract_with_blocking_decoder(stream, path, move |rx, path| {
        debug!("Decompressing from zip archive to `{}`", path.display());

        // The spool is written to disk too, and reqwest has already undone any
        // `Content-Encoding`, so it is counted like the files extracted from it.
        let spool = write_stream_to_file(rx, budget.writer(create_tmpfile()?))?.into_inner();
        do_extract_zip(spool, path, &mut budget).map_err(io::Error::from)
    })
    .await
}

pub async fn extract_tar_based_stream<S>(
    stream: S,
    dst: &Path,
    fmt: TarBasedFmt,
    mut budget: UnpackBudget,
) -> Result<ExtractedFiles, DownloadError>
where
    S: Stream<Item = Result<Bytes, DownloadError>> + Send + Sync + Unpin,
{
    debug!("Extracting from {fmt} archive to {}", dst.display());

    extract_with_blocking_decoder(stream, dst, move |rx, dst| {
        // Adapted from https://docs.rs/tar/latest/src/tar/archive.rs.html#189-219

        if dst.symlink_metadata().is_err() {
            fs::create_dir_all(dst)?;
        }

        // Canonicalizing the dst directory will prepend the path with '\\?\'
        // on windows which will allow windows APIs to treat the path as an
        // extended-length path with a 32,767 character limit. Otherwise all
        // unpacked paths over 260 characters will fail on creation with a
        // NotFound exception.
        let dst = &dst
            .canonicalize()
            .map(Cow::Owned)
            .unwrap_or(Cow::Borrowed(dst));

        let mut tar = create_tar_decoder(StreamReadable::new(rx), fmt)?;
        let mut entries = tar.entries()?;

        let mut extracted_files = ExtractedFiles::new();

        // Delay any directory entries until the end (they will be created if needed by
        // descendants), to ensure that directory permissions do not interfere with descendant
        // extraction.
        let mut directories = Vec::new();

        while let Some(mut entry) = entries.next().transpose()? {
            let entry_type = entry.header().entry_type();
            if entry_type == tar::EntryType::Regular {
                // unpack_in writes all of it, itself.
                budget.take(entry.size())?;
            }

            match entry_type {
                // unpack_in returns false if the path contains ".."
                // and is skipped.
                tar::EntryType::Regular if entry.unpack_in(dst)? => {
                    let path = entry.path()?;

                    // create normalized_path in the same way
                    // tar::Entry::unpack_in would normalize the path.
                    let mut normalized_path = PathBuf::new();

                    for part in path.components() {
                        match part {
                            Component::Prefix(..) | Component::RootDir | Component::CurDir => {
                                continue;
                            }

                            // unpack_in would return false if this happens.
                            Component::ParentDir => unreachable!(),

                            Component::Normal(part) => normalized_path.push(part),
                        }
                    }

                    extracted_files.add_file(&normalized_path);
                }
                tar::EntryType::Directory => {
                    directories.push(entry);
                }
                _ => (),
            }
        }

        for mut dir in directories {
            if dir.unpack_in(dst)? {
                extracted_files.add_dir(&dir.path()?);
            }
        }

        Ok(extracted_files)
    })
    .await
}

fn extract_with_blocking_decoder<S, F, T>(
    stream: S,
    path: &Path,
    f: F,
) -> impl Future<Output = Result<T, DownloadError>> + use<S, F, T>
where
    S: Stream<Item = Result<Bytes, DownloadError>> + Send + Sync + Unpin,
    F: FnOnce(mpsc::Receiver<Bytes>, &Path) -> io::Result<T> + Send + Sync + 'static,
    T: Send + 'static,
{
    let path = path.to_owned();

    extract_with_blocking_task(stream, move |rx| {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        f(rx, &path)
    })
}

fn write_stream_to_file<W: Write>(mut rx: mpsc::Receiver<Bytes>, f: W) -> io::Result<W> {
    let mut f = io::BufWriter::new(f);

    while let Some(bytes) = rx.blocking_recv() {
        f.write_all(&bytes)?;
    }

    f.flush()?;

    f.into_inner().map_err(io::IntoInnerError::into_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::UnpackLimit;

    use std::io::Write;

    use futures_util::stream;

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
    fn chunked(data: Vec<u8>) -> impl Stream<Item = Result<Bytes, DownloadError>> + Unpin {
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

    #[tokio::test]
    async fn compressed_bin_is_decompressed_to_path() {
        let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();

        for fmt in FMTS {
            let dir = binstalk_types::TempDir::new().unwrap();
            let path = dir.path().join("bin-mycrate");

            let extracted = extract_compressed_bin(
                chunked(compress(fmt, &content)),
                &path,
                fmt,
                UnpackBudget::new(UnpackLimit::DEFAULT),
            )
            .await
            .unwrap();

            assert_eq!(fs::read(&path).unwrap(), content, "{fmt}");
            assert!(extracted.has_file(Path::new("bin-mycrate")), "{fmt}");
        }
    }

    #[tokio::test]
    async fn concatenated_streams_are_one_file() {
        for fmt in FMTS {
            let dir = binstalk_types::TempDir::new().unwrap();
            let path = dir.path().join("bin");

            let mut data = compress(fmt, b"hello, ");
            data.extend(compress(fmt, b"world"));

            extract_compressed_bin(
                chunked(data),
                &path,
                fmt,
                UnpackBudget::new(UnpackLimit::DEFAULT),
            )
            .await
            .unwrap();

            assert_eq!(fs::read(&path).unwrap(), b"hello, world", "{fmt}");
        }
    }

    #[tokio::test]
    async fn truncated_stream_is_an_error() {
        for fmt in FMTS {
            let dir = binstalk_types::TempDir::new().unwrap();
            let path = dir.path().join("bin");

            let mut data = compress(fmt, &[0x42; 4096]);
            data.truncate(data.len() / 2);

            extract_compressed_bin(
                chunked(data),
                &path,
                fmt,
                UnpackBudget::new(UnpackLimit::DEFAULT),
            )
            .await
            .unwrap_err();
        }
    }

    #[tokio::test]
    async fn uncompressed_data_is_an_error() {
        for fmt in FMTS {
            let dir = binstalk_types::TempDir::new().unwrap();
            let path = dir.path().join("bin");

            extract_compressed_bin(
                chunked(b"\x7fELF not compressed".to_vec()),
                &path,
                fmt,
                UnpackBudget::new(UnpackLimit::DEFAULT),
            )
            .await
            .unwrap_err();
        }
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

        let budget = UnpackBudget::new(UnpackLimit::new((1 << 20) + (1 << 19)));
        let err = extract_tar_based_stream(chunked(tgz.clone()), &path, TarBasedFmt::Tgz, budget)
            .await
            .unwrap_err();
        assert!(
            matches!(err, DownloadError::UnpackLimitExceeded { .. }),
            "{err:?}"
        );
        assert!(!path.join("b").exists());

        fs::remove_dir_all(&path).unwrap();
        let budget = UnpackBudget::new(UnpackLimit::new(2 << 20));
        let extracted = extract_tar_based_stream(chunked(tgz), &path, TarBasedFmt::Tgz, budget)
            .await
            .unwrap();
        assert!(extracted.has_file(Path::new("b")));
    }

    #[tokio::test]
    async fn compressed_bin_bomb_is_stopped() {
        let zeros = vec![0; 4 << 20];

        for fmt in FMTS {
            let data = compress(fmt, &zeros);
            let dir = binstalk_types::TempDir::new().unwrap();
            let path = dir.path().join("bin");

            let budget = UnpackBudget::new(UnpackLimit::new(1 << 20));
            let err = extract_compressed_bin(chunked(data.clone()), &path, fmt, budget)
                .await
                .unwrap_err();
            assert!(
                matches!(err, DownloadError::UnpackLimitExceeded { limit } if limit == 1 << 20),
                "{fmt}: {err:?}"
            );
            let written = fs::metadata(&path).map_or(0, |m| m.len());
            assert!(written <= 1 << 20, "{fmt}: {written}");

            let budget = UnpackBudget::new(UnpackLimit::new(4 << 20));
            extract_compressed_bin(chunked(data), &path, fmt, budget)
                .await
                .unwrap();
            assert_eq!(fs::metadata(&path).unwrap().len(), 4 << 20, "{fmt}");
        }
    }

    #[tokio::test]
    async fn stream_error_waits_for_the_writer() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let path = dir.path().join("bin");
        let chunks = stream::iter([
            Ok(Bytes::from(vec![1; 1 << 20])),
            Ok(Bytes::from(vec![2; 1 << 20])),
            Err(DownloadError::from(io::Error::other("connection reset"))),
        ]);

        extract_bin(chunks, &path, UnpackBudget::new(UnpackLimit::DEFAULT))
            .await
            .unwrap_err();

        // Nothing writes to `path` any more, so it can be removed.
        assert_eq!(fs::metadata(&path).unwrap().len(), 2 << 20);
    }
}
