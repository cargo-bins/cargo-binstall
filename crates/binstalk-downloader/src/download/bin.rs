//! A single binary, compressed or not, extracted as one file.

use std::{path::Path, pin::Pin};

use async_compression::tokio::bufread;
use binstalk_types::errors::{IntoExn, Result};
use tokio::io::AsyncRead;
use tracing::debug;

use super::{
    CompressionFmt, DynStream, PkgFmt,
    extract_fs::{EntryName, ExtractFs},
};
use crate::utils::stream_reader;

/// Write the single binary `stream` holds, decompressed as `fmt` says if it
/// is compressed, to `fs` as the file [`PkgFmt::SINGLE_FILE_NAME`].
pub(super) async fn extract_bin(
    stream: &mut DynStream<'_>,
    fs: &mut impl ExtractFs,
    fmt: Option<CompressionFmt>,
) -> Result<()> {
    let name = EntryName::new(Path::new(PkgFmt::SINGLE_FILE_NAME)).expect("a plain name");
    let mut reader = stream_reader(stream);

    let Some(fmt) = fmt else {
        debug!("Writing to `{}`", name.as_path().display());
        return fs.write_file(&name, &mut reader).await.into_exn();
    };
    debug!("Decompressing {fmt} stream");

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
    fs.write_file(&name, &mut decoder).await.into_exn()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::download::{
        UnpackLimit, UnpackLimitExceeded,
        extract_fs::{
            ExtractDir,
            mem::{MemFs, Node},
        },
        test_utils::{NAMES, chunked, compress, extract, stored},
    };

    use std::{fs, io};

    use binstalk_types::errors::{Exn, FrameExt};
    use bytes::Bytes;
    use futures_util::stream;

    const FMTS: [PkgFmt; 4] = [PkgFmt::Gz, PkgFmt::Bz2, PkgFmt::Xz, PkgFmt::Zst];

    #[tokio::test]
    async fn compressed_bin_is_decompressed_to_path() {
        let content: Vec<u8> = (0..100_000u32).flat_map(u32::to_le_bytes).collect();

        for fmt in FMTS {
            let mem = extract(chunked(compress(fmt, &content)), MemFs::default(), fmt)
                .await
                .unwrap();

            assert_eq!(
                mem.0[Path::new(PkgFmt::SINGLE_FILE_NAME)],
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

            let mem = extract(chunked(data), MemFs::default(), fmt).await.unwrap();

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

            extract(chunked(data), MemFs::default(), fmt)
                .await
                .unwrap_err();
        }
    }

    #[tokio::test]
    async fn uncompressed_data_is_an_error() {
        for fmt in FMTS {
            extract(
                chunked(b"\x7fELF not compressed".to_vec()),
                MemFs::default(),
                fmt,
            )
            .await
            .unwrap_err();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn compressed_bin_bomb_is_stopped() {
        let zeros = vec![0; 4 << 20];

        for fmt in FMTS {
            let data = compress(fmt, &zeros);
            let tmp = binstalk_types::TempDir::new().unwrap();
            let (failed, ok) = (tmp.path().join("failed"), tmp.path().join("ok"));

            let dir = ExtractDir::new(&failed, UnpackLimit::new(1 << 20)).keep(true);
            let err = extract(chunked(data.clone()), dir, fmt).await.unwrap_err();
            assert!(
                matches!(err.find::<UnpackLimitExceeded>(), Some(UnpackLimitExceeded { limit }) if *limit == 1 << 20),
                "{fmt}: {err:?}"
            );
            let written = stored(&failed);
            assert!(written <= 1 << 20, "{fmt}: {written}");

            let dir = ExtractDir::new(&ok, UnpackLimit::new((4 << 20) + NAMES));
            let files = extract(chunked(data), dir, fmt)
                .await
                .unwrap()
                .into_extracted_files();
            let bin = files.stored_file(Path::new("bin")).unwrap();
            assert_eq!(fs::metadata(bin.path()).unwrap().len(), 4 << 20, "{fmt}");
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn stream_error_waits_for_the_writer() {
        let dir = binstalk_types::TempDir::new().unwrap();
        let chunks = stream::iter([
            Ok(Bytes::from(vec![1; 1 << 20])),
            Ok(Bytes::from(vec![2; 1 << 20])),
            Err(Exn::from(io::Error::other("connection reset"))),
        ]);

        let out = ExtractDir::new(dir.path(), UnpackLimit::DEFAULT);
        extract(chunks, out, PkgFmt::Bin).await.unwrap_err();

        // Nothing writes to `bin` any more, so it was dropped, and removed.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
