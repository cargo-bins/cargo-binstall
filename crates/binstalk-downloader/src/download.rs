use std::{
    pin::Pin,
    sync::Arc,
    time::{Duration, SystemTime},
};

use async_compression::tokio::bufread;
use binstalk_types::cargo_toml_binstall::PkgFmtDecomposed;
use binstalk_types::errors::{FrameExt, Result, bail};
use binstalk_types::{
    PackageFiles,
    downloader::{self, BoxFuture},
    fs::TempDir,
    message,
};
use bytes::Bytes;
use futures_util::{
    Stream, StreamExt, TryFutureExt, TryStreamExt, future::Either, stream::FusedStream,
};
use thiserror::Error as ThisError;
use tokio::io::AsyncRead;
use tracing::{Instrument, error, info_span};

pub use binstalk_types::cargo_toml_binstall::{CompressionFmt, PkgFmt, TarBasedFmt};
pub use binstalk_types::downloader::{ArchiveEntry, ArchiveVisitor, DataVerifier, EntryKind};

use crate::utils::stream_reader;

/// A download, as the readers of archives and single binaries take it.
type DynStream<'a> = dyn Stream<Item = Result<Bytes>> + Send + Unpin + 'a;

mod archive;
use archive::{extract_archive, visit};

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

#[cfg(test)]
mod extract_spec;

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

/// The content of a url, for any [`Remote`](downloader::Remote) to give.
pub struct Download {
    stream: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + Sync>>,
    unpack_limit: UnpackLimit,
    last_modified: Option<SystemTime>,
    retry_after: Option<Duration>,
}

impl Download {
    /// * `unpack_limit` - Of [`downloader::Download::extract`].
    pub fn new(
        stream: impl Stream<Item = Result<Bytes>> + Send + Sync + 'static,
        unpack_limit: UnpackLimit,
    ) -> Self {
        Self {
            stream: Box::pin(stream),
            unpack_limit,
            last_modified: None,
            retry_after: None,
        }
    }

    /// When the content was last modified, if its server says, for
    /// [`DataVerifier::last_modified`].
    pub fn with_last_modified(self, last_modified: Option<SystemTime>) -> Self {
        Self {
            last_modified,
            ..self
        }
    }

    /// See [`downloader::Download::retry_after`].
    pub fn with_retry_after(self, retry_after: Option<Duration>) -> Self {
        Self {
            retry_after,
            ..self
        }
    }

    /// The content, which `data_verifier` sees as it is read.
    fn verified_by<'a>(
        self,
        mut data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> impl FusedStream<Item = Result<Bytes>> + Send + Unpin + 'a {
        if let (Some(data_verifier), Some(time)) = (&mut data_verifier, self.last_modified) {
            data_verifier.last_modified(time);
        }
        self.stream
            .inspect_ok(move |bytes| {
                if let Some(data_verifier) = &mut data_verifier {
                    data_verifier.update(bytes);
                }
            })
            // Call `fuse` at the end to make sure `data_verifier` is only
            // called when the stream still has elements left.
            .fuse()
    }

    /// [`downloader::Download::extract`] to any `fs`, such as an [`ExtractDir`],
    /// which is returned.
    ///
    /// Of an archive, only directories, regular files, symlinks and (from tar)
    /// hard links are extracted, of the entries [`downloader::Download::visit`]
    /// reads.
    pub fn extract_to<'a, F: ExtractFs + 'a>(
        self,
        fmt: PkgFmt,
        mut fs: F,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> impl Future<Output = Result<F>> + Send + 'a {
        // Not `#[instrument]`: it keeps the arguments twice in the future.
        async move {
            let has_data_verifier = data_verifier.is_some();
            let mut stream = self.verified_by(data_verifier);

            let res = extract(&mut stream, &mut fs, fmt).await;

            if has_data_verifier {
                consume_stream(&mut stream).await;
            }
            res?;
            Ok(fs)
        }
        .instrument(info_span!("extract", ?fmt))
    }
}

/// Join a body's chunks into one buffer, copying each byte at most once: a single chunk is
/// returned as it is, and more are copied into a buffer that fits all of them.
///
/// More than `max_len` bytes are an error.
async fn collect_bytes(
    mut stream: impl Stream<Item = Result<Bytes>> + Unpin,
    max_len: u64,
) -> Result<Bytes> {
    let mut len = 0_usize;
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.try_next().await? {
        len += chunk.len();
        if len as u64 > max_len {
            bail!(message!("longer than {max_len} bytes"));
        }
        // HTTP/2 may end a body with an empty one.
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
    }
    Ok(match <[Bytes; 1]>::try_from(chunks) {
        Ok([chunk]) => chunk,
        Err(chunks) => {
            let mut bytes = Vec::with_capacity(len);
            // Not `concat`, which would hold all of them until the end.
            for chunk in chunks {
                bytes.extend_from_slice(&chunk);
            }
            bytes.into()
        }
    })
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
fn extract<'a>(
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

impl downloader::Download for Download {
    fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }

    fn bytes(self: Box<Self>, max_len: Option<u64>) -> BoxFuture<'static, Result<Bytes>> {
        let max_len = max_len.unwrap_or(u64::MAX);
        Box::pin(collect_bytes(self.stream, max_len).instrument(info_span!("bytes")))
    }

    /// Of GNU sparse files, only the pax 1.0 format, which bsdtar writes, is
    /// supported.
    fn visit<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<()>> {
        // Not `#[instrument]`: it keeps the arguments twice in the future.
        let visit = async move {
            if fmt.is_single_file() {
                bail!(message!("{fmt} is a single file, not an archive"));
            }
            let has_data_verifier = data_verifier.is_some();
            let mut stream = self.verified_by(data_verifier);

            let res = visit(&mut stream, fmt, visitor).await;

            if has_data_verifier {
                consume_stream(&mut stream).await;
            }
            res
        };
        Box::pin(visit.instrument(info_span!("visit", ?fmt)))
    }

    /// # Panics
    ///
    /// If the tokio runtime is a current-thread one.
    fn extract<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>> {
        let dir = ExtractDir::new(dir, self.unpack_limit);
        Box::pin(
            self.extract_to(fmt, dir, data_verifier)
                .map_ok(|dir| Arc::new(dir.into_extracted_files()) as _),
        )
    }
}

#[cfg(test)]
mod test {
    use super::{test_utils::temp_dir, *};

    use std::{collections::HashSet, ffi::OsStr, num::NonZeroU16, path::Path};

    use binstalk_types::downloader::{Download as _, Remote, Url};
    use futures_util::stream;

    use crate::remote::Client;

    fn names<'a>(dir: Option<impl Iterator<Item = &'a OsStr>>) -> HashSet<&'a OsStr> {
        dir.unwrap().collect()
    }

    /// The data verifier learns when the data was uploaded, before the data.
    #[tokio::test(flavor = "multi_thread")]
    async fn last_modified_reaches_the_data_verifier() {
        #[derive(Default)]
        struct Recorder {
            last_modified: Option<SystemTime>,
            seen_data_first: bool,
        }

        impl DataVerifier for Recorder {
            fn last_modified(&mut self, time: SystemTime) {
                self.last_modified = Some(time);
            }
            fn update(&mut self, _: &Bytes) {
                self.seen_data_first |= self.last_modified.is_none();
            }
        }

        for last_modified in [Some(SystemTime::UNIX_EPOCH), None] {
            let mut recorder = Recorder::default();
            let body = stream::iter([Ok("body".into())]);
            Box::new(Download::new(body, UnpackLimit::DEFAULT).with_last_modified(last_modified))
                .extract(PkgFmt::Bin, temp_dir(), Some(&mut recorder))
                .await
                .unwrap();
            assert_eq!(recorder.last_modified, last_modified);
            assert_eq!(recorder.seen_data_first, last_modified.is_none());
        }
    }

    #[tokio::test]
    async fn bytes_are_joined_up_to_a_length() {
        for (chunks, max_len, expected) in [
            (&[][..], Some(0), Some("")),
            (&["body"], Some(4), Some("body")),
            (&["body"], Some(3), None),
            (&["b", "o", "dy"], None, Some("body")),
            (&["b", "o", "dy"], Some(4), Some("body")),
            (&["b", "o", "dy"], Some(3), None),
        ] {
            let body = stream::iter(chunks.iter().map(|&chunk| Ok(chunk.into())));
            let download = Box::new(Download::new(body, UnpackLimit::DEFAULT));
            let bytes = download.bytes(max_len).await.ok();
            assert_eq!(bytes, expected.map(Bytes::from), "{chunks:?} {max_len:?}");
        }
    }

    #[tokio::test]
    async fn a_single_chunk_is_not_copied() {
        let chunk = Bytes::from("body".to_owned());
        let chunks = [chunk.clone(), Bytes::new()].map(Ok);
        let bytes = collect_bytes(stream::iter(chunks), 4).await;
        assert_eq!(bytes.unwrap().as_ptr(), chunk.as_ptr());
    }

    /// A single file is refused before it is read.
    #[tokio::test]
    async fn single_file_is_not_visited() {
        struct Unused;

        #[async_trait::async_trait]
        impl ArchiveVisitor for Unused {
            async fn visit(&mut self, _: &mut ArchiveEntry<'_>) -> Result<()> {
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
            let body = stream::poll_fn(|_| unreachable!());
            let err = Box::new(Download::new(body, UnpackLimit::DEFAULT))
                .visit(fmt, &mut Unused, None)
                .await
                .unwrap_err();
            assert!(
                format!("{err:?}").contains("is a single file, not an archive"),
                "{fmt}: {err:?}"
            );
        }
    }

    async fn get_and_extract(client: &Client, url: &str, fmt: PkgFmt) -> ExtractedFiles {
        let download = client.get(Url::parse(url).unwrap(), &[]).await.unwrap();
        let body = stream::iter([download.bytes(None).await]);
        Download::new(body, UnpackLimit::DEFAULT)
            .extract_to(fmt, ExtractDir::new(temp_dir(), UnpackLimit::DEFAULT), None)
            .await
            .unwrap()
            .into_extracted_files()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_and_extract() {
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
