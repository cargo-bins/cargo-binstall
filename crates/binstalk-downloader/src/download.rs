use std::pin::Pin;

use async_compression::tokio::bufread;
use binstalk_types::cargo_toml_binstall::PkgFmtDecomposed;
use binstalk_types::errors::{FrameExt, Result, bail};
use binstalk_types::message;
use bytes::Bytes;
use futures_util::{
    Stream, StreamExt, TryStreamExt,
    future::Either,
    stream::{FusedStream, try_unfold},
};
use thiserror::Error as ThisError;
use tokio::io::AsyncRead;
use tracing::{Instrument, error, info_span};

pub use binstalk_types::cargo_toml_binstall::{CompressionFmt, PkgFmt, TarBasedFmt};
pub use binstalk_types::downloader::{
    ArchiveEntry, ArchiveVisitor, DataVerifier, EntryKind, Response,
};

use crate::utils::stream_reader;

/// A download, as the readers of archives and single binaries take it.
type DynStream<'a> = dyn Stream<Item = Result<Bytes>> + Send + Unpin + 'a;

mod archive;
use archive::{extract_archive, visit_stream};

mod bin;
use bin::extract_bin;

mod tar_reader;

mod extracted_files;
pub use extracted_files::ExtractedFiles;

mod zip_reader;

#[cfg(test)]
pub(crate) mod test_utils;

mod extract_fs;
pub use extract_fs::{EntryName, ExtractDir, ExtractFs};

mod unpack_limit;
use unpack_limit::UnpackBudget;
pub use unpack_limit::UnpackLimit;

/// Extraction would have written more than the [`UnpackLimit`] of the
/// [`ExtractDir`] allows, which is most likely a decompression bomb.
#[derive(Debug, ThisError)]
#[error(
    "Extraction would write more than {} MiB, refusing to extract further (possible decompression bomb)",
    *limit as f64 / (1024.0 * 1024.0)
)]
pub struct UnpackLimitExceeded {
    pub limit: u64,
}

/// The archive has more files than an [`ExtractDir`] extracts, each of
/// which is held open, which is most likely a bomb.
#[derive(Debug, ThisError)]
#[error(
    "Archive has more than {limit} files, refusing to extract further (possible decompression bomb)"
)]
pub struct TooManyFiles {
    pub limit: u32,
}

/// The body of `response`, which `data_verifier` sees as it is read.
fn verified<'a>(
    response: Box<dyn Response>,
    mut data_verifier: Option<&'a mut dyn DataVerifier>,
) -> impl FusedStream<Item = Result<Bytes>> + Send + Unpin + 'a {
    if let (Some(data_verifier), Some(time)) = (&mut data_verifier, response.last_modified()) {
        data_verifier.last_modified(time);
    }
    body_stream(response)
        .inspect_ok(move |bytes| {
            if let Some(data_verifier) = &mut data_verifier {
                data_verifier.update(bytes);
            }
        })
        // Call `fuse` at the end to make sure `data_verifier` is only
        // called when the stream still has elements left.
        .fuse()
}

/// The body of `response`, which ends after its first error.
pub(crate) fn body_stream(
    response: Box<dyn Response>,
) -> impl Stream<Item = Result<Bytes>> + Send + Unpin {
    Box::pin(try_unfold(response, async |mut response| {
        Ok(response.chunk().await?.map(|chunk| (chunk, response)))
    }))
}

/// Make sure `stream` is an alias instead of taking the value to avoid
/// exploding size of the future generated.
///
/// Accept `FusedStream` only since the `stream` could be already consumed.
async fn consume_stream<S>(stream: &mut S)
where
    S: Stream<Item = Result<Bytes>> + FusedStream + Unpin,
{
    while let Some(res) = stream.next().await {
        if let Err(err) = res {
            error!(err = %err.display_chain(), "failed to consume stream");
            break;
        }
    }
}

/// Extract the `fmt` download `stream` holds to `fs`.
fn extract_stream<'a>(
    stream: &'a mut DynStream<'_>,
    fs: &'a mut impl ExtractFs,
    fmt: PkgFmt,
) -> impl Future<Output = Result<()>> + 'a {
    match fmt.decompose() {
        PkgFmtDecomposed::Bin => Either::Left(extract_bin(stream, fs, None)),
        PkgFmtDecomposed::CompressedBin(fmt) => Either::Left(extract_bin(stream, fs, Some(fmt))),
        PkgFmtDecomposed::Tar(_) | PkgFmtDecomposed::Zip => {
            Either::Right(extract_archive(stream, fmt, fs))
        }
    }
}

/// `stream` read, decompressed as `fmt` says if it is compressed.
///
/// A file made by concatenating compressed streams, which `cat a.gz b.gz`
/// gives and parallel compressors such as pbzip2 and bgzip write, is still
/// one valid file, so it is read past the end of the first stream.
fn decompress<'r>(
    stream: impl Stream<Item = Result<Bytes>> + Send + 'r,
    fmt: Option<CompressionFmt>,
) -> Pin<Box<dyn AsyncRead + Send + 'r>> {
    let reader = stream_reader(stream);
    macro_rules! decoder {
        ($decoder:ident) => {{
            let mut decoder = bufread::$decoder::new(reader);
            decoder.multiple_members(true);
            Box::pin(decoder)
        }};
    }

    match fmt {
        None => Box::pin(reader),
        Some(CompressionFmt::Gz) => decoder!(GzipDecoder),
        Some(CompressionFmt::Bz2) => decoder!(BzDecoder),
        Some(CompressionFmt::Xz) => decoder!(XzDecoder),
        Some(CompressionFmt::Zst) => decoder!(ZstdDecoder),
    }
}

/// Implements [`Downloader::visit`](binstalk_types::downloader::Downloader::visit)
/// for any implementation of it.
///
/// Of GNU sparse files, only the pax 1.0 format, which bsdtar writes, is
/// supported.
pub fn visit<'a>(
    response: Box<dyn Response>,
    fmt: PkgFmt,
    visitor: &'a mut dyn ArchiveVisitor,
    data_verifier: Option<&'a mut dyn DataVerifier>,
) -> impl Future<Output = Result<()>> + Send + 'a {
    // Not `#[instrument]`: it keeps the arguments twice in the future.
    async move {
        if fmt.is_single_file() {
            bail!(message!("{fmt} is a single file, not an archive"));
        }
        let has_data_verifier = data_verifier.is_some();
        let mut stream = verified(response, data_verifier);
        let res = visit_stream(&mut stream, fmt, visitor).await;
        if has_data_verifier {
            consume_stream(&mut stream).await;
        }
        res
    }
    .instrument(info_span!("visit", ?fmt))
}

/// Implements [`Downloader::extract`](binstalk_types::downloader::Downloader::extract)
/// for any implementation of it and any `fs`, such as an [`ExtractDir`], which
/// is returned.
///
/// A single binary ([`PkgFmt::is_single_file`]) is extracted as the file
/// [`PkgFmt::SINGLE_FILE_NAME`]. Of an archive, only directories, regular
/// files, symlinks and (from tar) hard links are extracted, of the entries
/// [`visit`] reads.
///
/// # Panics
///
/// With an [`ExtractDir`], if the tokio runtime is a current-thread one.
pub fn extract<'a, F: ExtractFs + 'a>(
    response: Box<dyn Response>,
    fmt: PkgFmt,
    mut fs: F,
    data_verifier: Option<&'a mut dyn DataVerifier>,
) -> impl Future<Output = Result<F>> + Send + 'a {
    // Not `#[instrument]`: it keeps the arguments twice in the future.
    async move {
        let has_data_verifier = data_verifier.is_some();
        let mut stream = verified(response, data_verifier);
        let res = extract_stream(&mut stream, &mut fs, fmt).await;
        if has_data_verifier {
            consume_stream(&mut stream).await;
        }
        res?;
        Ok(fs)
    }
    .instrument(info_span!("extract", ?fmt))
}

#[cfg(test)]
mod test {
    use super::{test_utils::temp_dir, *};

    use std::{collections::HashSet, ffi::OsStr, num::NonZeroU16, path::Path};

    use binstalk_types::downloader::{BoxFuture, Remote, Url};

    use crate::remote::Client;

    fn names<'a>(dir: Option<impl Iterator<Item = &'a OsStr>>) -> HashSet<&'a OsStr> {
        dir.unwrap().collect()
    }

    /// The data verifier learns when the data was uploaded, before the data.
    #[tokio::test(flavor = "multi_thread")]
    async fn last_modified_reaches_the_data_verifier() {
        #[derive(Default)]
        struct Recorder {
            last_modified: Option<std::time::SystemTime>,
            seen_data_first: bool,
        }

        impl DataVerifier for Recorder {
            fn last_modified(&mut self, time: std::time::SystemTime) {
                self.last_modified = Some(time);
            }
            fn update(&mut self, _: &Bytes) {
                self.seen_data_first |= self.last_modified.is_none();
            }
        }

        let client = crate::remote::Client::new(
            "cargo-binstall-test",
            None,
            true,
            Default::default(),
            NonZeroU16::new(10).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap();
        for (header, expected) in [
            (
                "Last-Modified: Sat, 21 Nov 2026 15:42:00 GMT\r\n",
                Some(httpdate::parse_http_date("Sat, 21 Nov 2026 15:42:00 GMT").unwrap()),
            ),
            ("", None),
        ] {
            let server = crate::test_server::TestServer::bind().await;
            let url = server.url("/bin");
            server.serve([format!(
                "HTTP/1.1 200 OK\r\n{header}Content-Length: 4\r\nConnection: close\r\n\r\nbody"
            )]);
            let mut recorder = Recorder::default();
            let response = Remote::get(&client, url).send().await.unwrap();
            let dir = ExtractDir::new(temp_dir(), UnpackLimit::DEFAULT);
            extract(response, PkgFmt::Bin, dir, Some(&mut recorder))
                .await
                .unwrap();
            assert_eq!(recorder.last_modified, expected);
            assert!(!recorder.seen_data_first || expected.is_none());
        }
    }

    #[tokio::test]
    async fn single_file_is_not_visited() {
        struct Unused;

        #[async_trait::async_trait]
        impl ArchiveVisitor for Unused {
            async fn visit(&mut self, _: &mut ArchiveEntry<'_>) -> Result<()> {
                unreachable!()
            }
        }

        impl Response for Unused {
            fn last_modified(&self) -> Option<std::time::SystemTime> {
                unreachable!()
            }
            fn retry_after(&self) -> Option<std::time::Duration> {
                unreachable!()
            }
            fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
                unreachable!()
            }
        }

        for fmt in [
            PkgFmt::Bin,
            PkgFmt::Gz,
            PkgFmt::Bz2,
            PkgFmt::Xz,
            PkgFmt::Zst,
        ] {
            let err = visit(Box::new(Unused), fmt, &mut Unused, None)
                .await
                .unwrap_err();
            assert!(
                format!("{err:?}").contains("is a single file, not an archive"),
                "{fmt}: {err:?}"
            );
        }
    }

    async fn get_and_extract(client: &Client, url: &str, fmt: PkgFmt) -> ExtractedFiles {
        let url = Url::parse(url).unwrap();
        let response = Remote::get(client, url).send().await.unwrap();
        let dir = ExtractDir::new(temp_dir(), UnpackLimit::DEFAULT);
        extract(response, fmt, dir, None)
            .await
            .unwrap()
            .into_extracted_files()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_extract() {
        let client = crate::remote::Client::new(
            concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            None,
            false,
            Default::default(),
            NonZeroU16::new(10).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap();

        // cargo-binstall
        let cargo_binstall_url = "https://github.com/cargo-bins/cargo-binstall/releases/download/v0.20.1/cargo-binstall-aarch64-unknown-linux-musl.tgz";

        let extracted_files = get_and_extract(&client, cargo_binstall_url, PkgFmt::Tgz).await;

        assert!(extracted_files.has_file(Path::new("cargo-binstall")));
        assert!(!extracted_files.has_file(Path::new("1234")));

        assert_eq!(
            names(extracted_files.get_dir(Path::new("."))),
            HashSet::from([OsStr::new("cargo-binstall")])
        );

        // cargo-watch
        let cargo_watch_url = "https://github.com/watchexec/cargo-watch/releases/download/v8.4.0/cargo-watch-v8.4.0-aarch64-unknown-linux-gnu.tar.xz";

        let extracted_files = get_and_extract(&client, cargo_watch_url, PkgFmt::Txz).await;

        let dir = Path::new("cargo-watch-v8.4.0-aarch64-unknown-linux-gnu");

        assert_eq!(
            names(extracted_files.get_dir(Path::new("."))),
            HashSet::from([dir.as_os_str()])
        );

        assert_eq!(
            names(extracted_files.get_dir(dir)),
            HashSet::from_iter(
                [
                    "README.md",
                    "LICENSE",
                    "completions",
                    "cargo-watch",
                    "cargo-watch.1"
                ]
                .iter()
                .map(OsStr::new)
            ),
        );

        assert_eq!(
            names(extracted_files.get_dir(&dir.join("completions"))),
            HashSet::from([OsStr::new("zsh")]),
        );

        assert!(extracted_files.has_file(&dir.join("cargo-watch")));
        assert!(extracted_files.has_file(&dir.join("cargo-watch.1")));
        assert!(extracted_files.has_file(&dir.join("LICENSE")));
        assert!(extracted_files.has_file(&dir.join("README.md")));

        assert!(!extracted_files.has_file(&dir.join("completions")));
        assert!(!extracted_files.has_file(&dir.join("asdfcqwe")));

        assert!(extracted_files.has_file(&dir.join("completions/zsh")));

        // sccache, tgz and zip
        let sccache_config = [
            (
                "https://github.com/mozilla/sccache/releases/download/v0.3.3/sccache-v0.3.3-x86_64-pc-windows-msvc.tar.gz",
                PkgFmt::Tgz,
            ),
            (
                "https://github.com/mozilla/sccache/releases/download/v0.3.3/sccache-v0.3.3-x86_64-pc-windows-msvc.zip",
                PkgFmt::Zip,
            ),
        ];

        for (sccache_url, fmt) in sccache_config {
            let extracted_files = get_and_extract(&client, sccache_url, fmt).await;

            let dir = Path::new("sccache-v0.3.3-x86_64-pc-windows-msvc");

            assert_eq!(
                names(extracted_files.get_dir(Path::new("."))),
                HashSet::from([dir.as_os_str()])
            );

            assert_eq!(
                names(extracted_files.get_dir(dir)),
                HashSet::from_iter(
                    ["README.md", "LICENSE", "sccache.exe"]
                        .iter()
                        .map(OsStr::new)
                ),
            );
        }
    }
}
