use std::{
    fmt,
    pin::{Pin, pin},
    time::SystemTime,
};

use async_compression::tokio::bufread;
use binstalk_types::cargo_toml_binstall::PkgFmtDecomposed;
use binstalk_types::errors::{FrameExt, Result, bail};
use binstalk_types::message;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, TryFutureExt, future::Either, stream::FusedStream};
use thiserror::Error as ThisError;
use tokio::io::AsyncRead;
use tracing::{Instrument, error, info_span};

pub use binstalk_types::cargo_toml_binstall::{CompressionFmt, PkgFmt, TarBasedFmt};

use crate::remote::{Client, GetResponse, Response, Url};
use crate::utils::stream_reader;

/// A download, as the readers of archives and single binaries take it.
type DynStream<'a> = dyn Stream<Item = Result<Bytes>> + Send + Unpin + 'a;

mod archive;
use archive::visit;
pub use archive::{ArchiveEntry, ArchiveVisitor, EntryKind};

mod bin;
use bin::extract_bin;

mod tar_reader;

mod extracted_files;
pub use extracted_files::ExtractedFiles;

mod zip_reader;

#[cfg(test)]
mod test_utils;

mod extract_fs;
pub use extract_fs::{EntryName, ExtractDir, ExtractFs};

mod resumable;
use resumable::resumable_stream;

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

/// Sees the data of a [`Download`] as it arrives, e.g. to hash it.
///
/// It only takes the data in: its owner checks the result once the download
/// is done, and reports why the data is invalid, if it is.
pub trait DataVerifier: Send {
    /// When the data was last modified, e.g. uploaded, as its server says in
    /// the `Last-Modified` header of its response. Called before
    /// [`DataVerifier::update`], and not at all if the response doesn't say.
    fn last_modified(&mut self, _time: SystemTime) {}

    /// Digest input data.
    ///
    /// This method can be called repeatedly for use with streaming messages,
    /// it will be called in the order of the message received.
    fn update(&mut self, data: &Bytes);
}

impl DataVerifier for () {
    fn update(&mut self, _: &Bytes) {}
}

#[derive(Debug)]
enum DownloadContent {
    ToIssue {
        client: Client,
        url: Url,
    },
    /// Continued like the response [`DownloadContent::ToIssue`] gets.
    Got(GetResponse),
    Response(Response),
}

/// A response body, see [`DownloadContent::into_byte_stream`].
type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + Sync>>;

impl DownloadContent {
    /// The body to read, continuing it with `Range` requests if it breaks
    /// partway.
    ///
    /// Only a download of a plain `GET` can be continued: a caller-supplied
    /// [`Response`] came from a request that isn't ours to repeat, since its
    /// headers and its authorisation are not recorded here, so its body is read
    /// as-is.
    ///
    /// Also returns the response's `Last-Modified` time, if any.
    fn into_byte_stream(
        self,
        resume: bool,
    ) -> impl Future<Output = Result<(Option<SystemTime>, ByteStream)>> {
        self.into_response().map_ok(move |response| {
            let last_modified = last_modified(&response.1);
            let stream: ByteStream = match response {
                (Some((client, url)), response) if resume => {
                    Box::pin(resumable_stream(client, url, response))
                }
                (_, response) => Box::pin(response.bytes_stream()),
            };
            (last_modified, stream)
        })
    }

    /// The response to read the body of, with what to continue it with if it
    /// is the response to a plain `GET`.
    async fn into_response(self) -> Result<(Option<(Client, Url)>, Response)> {
        Ok(match self {
            DownloadContent::ToIssue { client, url } => {
                let response = client.get(url.clone()).send(true).await?;
                (Some((client, url)), response)
            }
            DownloadContent::Got(GetResponse {
                client,
                url,
                response,
            }) => (Some((client, url)), response),
            DownloadContent::Response(response) => (None, response),
        })
    }

    /// The whole body in memory, continuing it with `Range` requests if it
    /// breaks partway, as [`Self::into_byte_stream`] does, with its
    /// `Last-Modified` time.
    async fn into_bytes(self, resume: bool) -> Result<(Option<SystemTime>, Bytes)> {
        let response = self.into_response().await?;
        let last_modified = last_modified(&response.1);
        let bytes = match response {
            (Some((client, url)), response) if resume => {
                collect_bytes(pin!(resumable_stream(client, url, response))).await
            }
            (_, response) => response.bytes().await,
        }?;
        Ok((last_modified, bytes))
    }
}

/// The time in the `Last-Modified` header of `response`, if it has a valid
/// one.
fn last_modified(response: &Response) -> Option<SystemTime> {
    let value = response.headers().get(reqwest::header::LAST_MODIFIED)?;
    httpdate::parse_http_date(value.to_str().ok()?).ok()
}

/// Join a body's chunks into one buffer, copying each byte at most once.
///
/// A body that arrived in a single chunk is returned as-is, and one that arrived
/// in several is copied once into a buffer allocated to fit all of them, rather
/// than into one that grows (and reallocates) as each chunk comes in.
///
/// `stream` is pinned by the caller, where it is created, since it is large:
/// taken by value it would have to be moved here to be pinned.
async fn collect_bytes(mut stream: Pin<&mut impl Stream<Item = Result<Bytes>>>) -> Result<Bytes> {
    let Some(first) = stream.next().await.transpose()? else {
        return Ok(Bytes::new());
    };
    let Some(second) = stream.next().await.transpose()? else {
        return Ok(first);
    };

    let mut chunks = vec![first, second];
    while let Some(chunk) = stream.next().await.transpose()? {
        chunks.push(chunk);
    }

    let mut bytes = BytesMut::with_capacity(chunks.iter().map(Bytes::len).sum());
    for chunk in chunks {
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes.freeze())
}

pub struct Download<'a> {
    content: DownloadContent,
    data_verifier: Option<&'a mut dyn DataVerifier>,
    resume: bool,
}

impl fmt::Debug for Download<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.content, f)
    }
}

impl Download<'static> {
    pub fn new(client: Client, url: Url) -> Self {
        Self {
            content: DownloadContent::ToIssue { client, url },
            data_verifier: None,
            resume: true,
        }
    }

    pub fn from_response(response: Response) -> Self {
        Self {
            content: DownloadContent::Response(response),
            data_verifier: None,
            resume: true,
        }
    }
}

/// Download the body of a response, for instance from
/// [`Client::get_if_exists`], instead of asking for it again.
///
/// Unlike [`Download::from_response`], it is continued with `Range` requests
/// if it breaks partway, as [`Download::new`] is.
impl From<GetResponse> for Download<'static> {
    fn from(response: GetResponse) -> Self {
        Self {
            content: DownloadContent::Got(response),
            data_verifier: None,
            resume: true,
        }
    }
}

impl<'a> Download<'a> {
    pub fn new_with_data_verifier(
        client: Client,
        url: Url,
        data_verifier: &'a mut dyn DataVerifier,
    ) -> Self {
        Self {
            content: DownloadContent::ToIssue { client, url },
            data_verifier: Some(data_verifier),
            resume: true,
        }
    }

    pub fn from_response_with_data_verifier(
        response: Response,
        data_verifier: &'a mut dyn DataVerifier,
    ) -> Self {
        Self {
            content: DownloadContent::Response(response),
            data_verifier: Some(data_verifier),
            resume: true,
        }
    }

    pub fn with_data_verifier(self, data_verifier: &mut dyn DataVerifier) -> Download<'_> {
        Download {
            content: self.content,
            data_verifier: Some(data_verifier),
            resume: self.resume,
        }
    }

    /// Read the body in a single request, without continuing it if it stops
    /// early.
    ///
    /// By default a body that breaks partway is picked up with a `Range`
    /// request from where it stopped, so a long transfer over a lossy link
    /// doesn't have to start again. Turn that off for a download that must be
    /// exactly one request, because the caller retries at its own level or
    /// because requests to the host are metered or rate-limited more tightly
    /// than the bytes are.
    ///
    /// A download from [`Download::from_response`] is never continued
    /// regardless, since the request behind it isn't ours to repeat.
    pub fn without_resume(self) -> Self {
        Self {
            resume: false,
            ..self
        }
    }

    fn get_stream(
        self,
    ) -> impl Future<Output = Result<impl FusedStream<Item = Result<Bytes>> + Send + Unpin + 'a>>
    {
        let mut data_verifier = self.data_verifier;
        self.content
            .into_byte_stream(self.resume)
            .map_ok(move |(last_modified, stream)| {
                if let (Some(data_verifier), Some(time)) = (&mut data_verifier, last_modified) {
                    data_verifier.last_modified(time);
                }
                stream
                    .map(move |res| {
                        let bytes = res?;

                        if let Some(data_verifier) = &mut data_verifier {
                            data_verifier.update(&bytes);
                        }

                        Ok(bytes)
                    })
                    // Call `fuse` at the end to make sure `data_verifier` is only
                    // called when the stream still has elements left.
                    .fuse()
            })
    }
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
        PkgFmtDecomposed::Tar(_) | PkgFmtDecomposed::Zip => Either::Right(visit(stream, fmt, fs)),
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

impl Download<'_> {
    /// Download a file from the provided URL, a `fmt` archive, and hand
    /// each of its entries to `visitor`. A single file `fmt` is refused
    /// before anything is downloaded.
    ///
    /// Of GNU sparse files, only the pax 1.0 format, which bsdtar writes, is
    /// supported.
    pub fn and_visit(
        self,
        fmt: PkgFmt,
        visitor: &mut dyn ArchiveVisitor,
    ) -> impl Future<Output = Result<()>> {
        // Not `#[instrument]`: it keeps the arguments twice in the future.
        async move {
            if fmt.is_single_file() {
                bail!(message!("{fmt} is a single file, not an archive"));
            }
            let has_data_verifier = self.data_verifier.is_some();
            let mut stream = self.get_stream().await?;

            let res = visit(&mut stream, fmt, visitor).await;

            if has_data_verifier {
                consume_stream(&mut stream).await;
            }
            res
        }
        .instrument(info_span!("and_visit", ?fmt))
    }

    /// Download a file from the provided URL and extract it to `fs`, such
    /// as an [`ExtractDir`], which is returned.
    ///
    /// A single binary ([`PkgFmt::is_single_file`]) is extracted as the file
    /// [`PkgFmt::SINGLE_FILE_NAME`]. Of an archive, only directories, regular
    /// files, symlinks and (from tar) hard links are extracted, of the
    /// entries [`Self::and_visit`] reads.
    ///
    /// # Panics
    ///
    /// With an [`ExtractDir`], if the tokio runtime is a current-thread one.
    pub fn and_extract<F: ExtractFs>(
        self,
        fmt: PkgFmt,
        mut fs: F,
    ) -> impl Future<Output = Result<F>> {
        // Not `#[instrument]`: it keeps the arguments twice in the future.
        async move {
            let has_data_verifier = self.data_verifier.is_some();
            let mut stream = self.get_stream().await?;

            let res = extract(&mut stream, &mut fs, fmt).await;

            if has_data_verifier {
                consume_stream(&mut stream).await;
            }
            res?;
            Ok(fs)
        }
        .instrument(info_span!("and_extract", ?fmt))
    }

    pub fn into_bytes(self) -> impl Future<Output = Result<Bytes>> {
        let data_verifier = self.data_verifier;
        self.content
            .into_bytes(self.resume)
            .map_ok(|(last_modified, bytes)| {
                if let Some(verifier) = data_verifier {
                    if let Some(time) = last_modified {
                        verifier.last_modified(time);
                    }
                    verifier.update(&bytes);
                }
                bytes
            })
            .instrument(info_span!("into_bytes"))
    }
}

#[cfg(test)]
mod test {
    use std::sync::Arc;

    use super::*;
    use binstalk::fs::NativeFs;

    use binstalk_types::TempDir;
    use std::{collections::HashSet, ffi::OsStr, num::NonZeroU16, path::Path};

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
        let dir = tempfile::tempdir().unwrap();
        for (header, expected) in [
            (
                "Last-Modified: Sat, 21 Nov 2026 15:42:00 GMT\r\n",
                Some(httpdate::parse_http_date("Sat, 21 Nov 2026 15:42:00 GMT").unwrap()),
            ),
            ("", None),
        ] {
            for into_bytes in [false, true] {
                let server = crate::test_server::TestServer::bind().await;
                let url = server.url("/bin");
                server.serve([format!(
                    "HTTP/1.1 200 OK\r\n{header}Content-Length: 4\r\nConnection: close\r\n\r\nbody"
                )]);
                let mut recorder = Recorder::default();
                let download = Download::new_with_data_verifier(client.clone(), url, &mut recorder);
                if into_bytes {
                    download.into_bytes().await.unwrap();
                } else {
                    download
                        .and_extract(
                            PkgFmt::Bin,
                            ExtractDir::new(
                                Arc::new(NativeFs::default()),
                                dir.path(),
                                UnpackLimit::DEFAULT,
                            ),
                        )
                        .await
                        .unwrap();
                }
                assert_eq!(recorder.last_modified, expected);
                assert!(!recorder.seen_data_first || expected.is_none());
            }
        }
    }

    /// A single file is refused before anything is downloaded.
    #[tokio::test]
    async fn single_file_is_not_visited() {
        struct Unused;

        #[async_trait::async_trait]
        impl ArchiveVisitor for Unused {
            async fn visit(&mut self, _: &mut ArchiveEntry<'_>) -> Result<()> {
                unreachable!()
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
        // Nothing listens there, so a request would fail with another error.
        let url = Url::parse("http://127.0.0.1:1/bin").unwrap();
        for fmt in [
            PkgFmt::Bin,
            PkgFmt::Gz,
            PkgFmt::Bz2,
            PkgFmt::Xz,
            PkgFmt::Zst,
        ] {
            let err = Download::new(client.clone(), url.clone())
                .and_visit(fmt, &mut Unused)
                .await
                .unwrap_err();
            assert!(
                format!("{err:?}").contains("is a single file, not an archive"),
                "{fmt}: {err:?}"
            );
        }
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

        let extracted_files =
            Download::new(client.clone(), Url::parse(cargo_binstall_url).unwrap())
                .and_extract(
                    PkgFmt::Tgz,
                    ExtractDir::new(
                        Arc::new(NativeFs::default()),
                        TempDir::new().unwrap().path(),
                        UnpackLimit::DEFAULT,
                    ),
                )
                .await
                .unwrap()
                .into_extracted_files();

        assert!(extracted_files.has_file(Path::new("cargo-binstall")));
        assert!(!extracted_files.has_file(Path::new("1234")));

        assert_eq!(
            names(extracted_files.get_dir(Path::new("."))),
            HashSet::from([OsStr::new("cargo-binstall")])
        );

        // cargo-watch
        let cargo_watch_url = "https://github.com/watchexec/cargo-watch/releases/download/v8.4.0/cargo-watch-v8.4.0-aarch64-unknown-linux-gnu.tar.xz";

        let extracted_files = Download::new(client.clone(), Url::parse(cargo_watch_url).unwrap())
            .and_extract(
                PkgFmt::Txz,
                ExtractDir::new(
                    Arc::new(NativeFs::default()),
                    TempDir::new().unwrap().path(),
                    UnpackLimit::DEFAULT,
                ),
            )
            .await
            .unwrap()
            .into_extracted_files();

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
            let extracted_files = Download::new(client.clone(), Url::parse(sccache_url).unwrap())
                .and_extract(
                    fmt,
                    ExtractDir::new(
                        Arc::new(NativeFs::default()),
                        TempDir::new().unwrap().path(),
                        UnpackLimit::DEFAULT,
                    ),
                )
                .await
                .unwrap()
                .into_extracted_files();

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
