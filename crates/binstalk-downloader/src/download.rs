use std::{
    fmt, io,
    path::Path,
    pin::{Pin, pin},
    time::SystemTime,
};

use binstalk_types::cargo_toml_binstall::PkgFmtDecomposed;
use bytes::{Bytes, BytesMut};
use futures_util::{Stream, StreamExt, stream::FusedStream};
use thiserror::Error as ThisError;
use tracing::{debug, error, instrument};

pub use binstalk_types::cargo_toml_binstall::{CompressionFmt, PkgFmt, TarBasedFmt};
pub use rc_zip_sync::rc_zip::error::Error as ZipError;

use crate::remote::{Client, Error as RemoteError, GetResponse, Response, Url};

mod async_extractor;
use async_extractor::*;

mod async_tar_visitor;
use async_tar_visitor::extract_tar_based_stream_and_visit;
pub use async_tar_visitor::{TarEntriesVisitor, TarEntry, TarEntryType};

mod extractor;

mod extracted_files;
pub use extracted_files::{ExtractedFiles, ExtractedFilesEntry};

mod zip_extraction;

mod extract_fs;
use extract_fs::ExtractDir;

mod resumable;
use resumable::resumable_stream;

mod unpack_limit;
use unpack_limit::UnpackBudget;
pub use unpack_limit::UnpackLimit;

#[derive(Debug, ThisError)]
#[non_exhaustive]
pub enum DownloadError {
    #[error("Failed to extract zipfile: {0}")]
    Unzip(#[from] ZipError),

    #[error("Failed to download from remote: {0}")]
    Remote(#[from] RemoteError),

    /// Extraction would have written more than the download's
    /// [`UnpackLimit`] allows, which is most likely a decompression bomb.
    #[error(
        "Extraction would write more than {} MiB, refusing to extract further (possible decompression bomb)",
        *limit as f64 / (1024.0 * 1024.0)
    )]
    UnpackLimitExceeded { limit: u64 },

    /// A generic I/O error.
    ///
    /// - Code: `binstall::io`
    /// - Exit: 74
    #[error("I/O Error: {0}")]
    Io(io::Error),
}

impl From<io::Error> for DownloadError {
    fn from(err: io::Error) -> Self {
        err.downcast::<DownloadError>()
            .unwrap_or_else(DownloadError::Io)
    }
}

impl From<DownloadError> for io::Error {
    fn from(e: DownloadError) -> io::Error {
        match e {
            DownloadError::Io(io_error) => io_error,
            e => io::Error::other(e),
        }
    }
}

pub trait DataVerifier: Send + Sync {
    /// When the data was last modified, e.g. uploaded, as its server says in
    /// the `Last-Modified` header of its response. Called before
    /// [`DataVerifier::update`], and not at all if the response doesn't say.
    fn last_modified(&mut self, _time: SystemTime) {}

    /// Digest input data.
    ///
    /// This method can be called repeatedly for use with streaming messages,
    /// it will be called in the order of the message received.
    fn update(&mut self, data: &Bytes);

    /// Finalise the data verification.
    ///
    /// Return false if the data is invalid.
    fn validate(&mut self) -> bool;
}

impl DataVerifier for () {
    fn update(&mut self, _: &Bytes) {}
    fn validate(&mut self) -> bool {
        true
    }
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
    async fn into_byte_stream(
        self,
        resume: bool,
    ) -> Result<
        (
            Option<SystemTime>,
            Pin<Box<dyn Stream<Item = Result<Bytes, RemoteError>> + Send + Sync>>,
        ),
        DownloadError,
    > {
        let response = self.into_response().await?;
        let last_modified = last_modified(&response.1);
        let stream: Pin<Box<dyn Stream<Item = _> + Send + Sync>> = match response {
            (Some((client, url)), response) if resume => {
                Box::pin(resumable_stream(client, url, response))
            }
            (_, response) => Box::pin(response.bytes_stream()),
        };
        Ok((last_modified, stream))
    }

    /// The response to read the body of, with what to continue it with if it
    /// is the response to a plain `GET`.
    async fn into_response(self) -> Result<(Option<(Client, Url)>, Response), RemoteError> {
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
    async fn into_bytes(self, resume: bool) -> Result<(Option<SystemTime>, Bytes), RemoteError> {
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
async fn collect_bytes(
    mut stream: Pin<&mut impl Stream<Item = Result<Bytes, RemoteError>>>,
) -> Result<Bytes, RemoteError> {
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

/// Where a single binary goes: the file `path`, in the dir it is in.
fn bin_dir_and_name(path: &Path, budget: UnpackBudget) -> (ExtractDir, &Path) {
    (
        ExtractDir::new(
            path.parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or(Path::new(".")),
            budget,
        ),
        Path::new(path.file_name().unwrap_or_default()),
    )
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

    async fn get_stream(
        self,
    ) -> Result<
        impl FusedStream<Item = Result<Bytes, DownloadError>> + Send + Sync + Unpin + 'a,
        DownloadError,
    > {
        let mut data_verifier = self.data_verifier;
        let (last_modified, stream) = self.content.into_byte_stream(self.resume).await?;
        if let (Some(data_verifier), Some(time)) = (&mut data_verifier, last_modified) {
            data_verifier.last_modified(time);
        }
        Ok(stream
            .map(move |res| {
                let bytes = res?;

                if let Some(data_verifier) = &mut data_verifier {
                    data_verifier.update(&bytes);
                }

                Ok(bytes)
            })
            // Call `fuse` at the end to make sure `data_verifier` is only
            // called when the stream still has elements left.
            .fuse())
    }
}

/// Make sure `stream` is an alias instead of taking the value to avoid
/// exploding size of the future generated.
///
/// Accept `FusedStream` only since the `stream` could be already consumed.
async fn consume_stream<S>(stream: &mut S)
where
    S: Stream<Item = Result<Bytes, DownloadError>> + FusedStream + Unpin,
{
    while let Some(res) = stream.next().await {
        if let Err(err) = res {
            error!(?err, "failed to consume stream");
            break;
        }
    }
}

impl Download<'_> {
    /// Download a file from the provided URL and process it in memory.
    ///
    /// This does not support verifying a checksum due to the partial extraction
    /// and will ignore one if specified.
    ///
    /// NOTE that this API does not support gnu extension sparse file unlike
    /// [`Download::and_extract`].
    #[instrument(skip(self, visitor))]
    pub async fn and_visit_tar(
        self,
        fmt: TarBasedFmt,
        visitor: &mut dyn TarEntriesVisitor,
    ) -> Result<(), DownloadError> {
        let has_data_verifier = self.data_verifier.is_some();
        let mut stream = self.get_stream().await?;

        debug!("Downloading and extracting then in-memory processing");

        let res = extract_tar_based_stream_and_visit(&mut stream, fmt, visitor).await;

        if has_data_verifier {
            consume_stream(&mut stream).await;
        }

        if res.is_ok() {
            debug!("Download, extraction and in-memory procession OK");
        }

        res
    }

    /// Download a file from the provided URL and extract it to the provided path.
    ///
    /// NOTE that this will only extract directory and regular files.
    #[instrument(
        skip(self, path),
        fields(path = format_args!("{}", path.as_ref().display()))
    )]
    pub async fn and_extract(
        self,
        fmt: PkgFmt,
        path: impl AsRef<Path>,
    ) -> Result<ExtractedFiles, DownloadError> {
        async fn inner(
            this: Download<'_>,
            fmt: PkgFmt,
            path: &Path,
        ) -> Result<ExtractedFiles, DownloadError> {
            let has_data_verifier = this.data_verifier.is_some();
            let budget = UnpackBudget::new(match &this.content {
                DownloadContent::ToIssue { client, .. } => client.unpack_limit(),
                DownloadContent::Got(response) => response.unpack_limit,
                DownloadContent::Response(response) => response.unpack_limit,
            });
            let mut stream = this.get_stream().await?;

            debug!("Downloading and extracting to: '{}'", path.display());

            let res = match fmt.decompose() {
                PkgFmtDecomposed::Tar(fmt) => {
                    extract_tar_based_stream(&mut stream, ExtractDir::new(path, budget), fmt).await
                }
                PkgFmtDecomposed::Bin => {
                    let (dir, name) = bin_dir_and_name(path, budget);
                    extract_bin(&mut stream, dir, name).await
                }
                PkgFmtDecomposed::CompressedBin(fmt) => {
                    let (dir, name) = bin_dir_and_name(path, budget);
                    extract_compressed_bin(&mut stream, dir, name, fmt).await
                }
                PkgFmtDecomposed::Zip => {
                    extract_zip(&mut stream, ExtractDir::new(path, budget)).await
                }
            }
            .map(ExtractDir::into_extracted_files);

            if has_data_verifier {
                consume_stream(&mut stream).await;
            }

            if res.is_ok() {
                debug!("Download OK, extracted to: '{}'", path.display());
            }

            res
        }

        inner(self, fmt, path.as_ref()).await
    }

    #[instrument(skip(self))]
    pub async fn into_bytes(self) -> Result<Bytes, DownloadError> {
        let (last_modified, bytes) = self.content.into_bytes(self.resume).await?;
        if let Some(verifier) = self.data_verifier {
            if let Some(time) = last_modified {
                verifier.last_modified(time);
            }
            verifier.update(&bytes);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod test {
    use super::*;

    use binstalk_types::TempDir;
    use std::{
        collections::{HashMap, HashSet},
        ffi::OsStr,
        num::NonZeroU16,
    };

    #[test]
    fn bin_is_extracted_in_the_dir_it_is_in() {
        let budget = || UnpackBudget::new(UnpackLimit::DEFAULT);
        for (path, dir) in [("foo", "."), ("/a/b", "/a"), ("a/b", "a")] {
            let (extract_dir, name) = bin_dir_and_name(Path::new(path), budget());
            assert_eq!(extract_dir.root(), Path::new(dir), "{path}");
            assert_eq!(name, Path::new(path).file_name().unwrap(), "{path}");
        }
    }

    /// The data verifier learns when the data was uploaded, before the data.
    #[tokio::test]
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
            fn validate(&mut self) -> bool {
                true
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
                        .and_extract(PkgFmt::Bin, dir.path().join("bin"))
                        .await
                        .unwrap();
                }
                assert_eq!(recorder.last_modified, expected);
                assert!(!recorder.seen_data_first || expected.is_none());
            }
        }
    }

    #[tokio::test]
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
                .and_extract(PkgFmt::Tgz, TempDir::new().unwrap())
                .await
                .unwrap();

        assert!(extracted_files.has_file(Path::new("cargo-binstall")));
        assert!(!extracted_files.has_file(Path::new("1234")));

        let files = HashSet::from([OsStr::new("cargo-binstall").into()]);
        assert_eq!(extracted_files.get_dir(Path::new(".")).unwrap(), &files);

        assert_eq!(
            extracted_files.0,
            HashMap::from([
                (
                    Path::new("cargo-binstall").into(),
                    ExtractedFilesEntry::File
                ),
                (
                    Path::new(".").into(),
                    ExtractedFilesEntry::Dir(Box::new(files))
                )
            ])
        );

        // cargo-watch
        let cargo_watch_url = "https://github.com/watchexec/cargo-watch/releases/download/v8.4.0/cargo-watch-v8.4.0-aarch64-unknown-linux-gnu.tar.xz";

        let extracted_files = Download::new(client.clone(), Url::parse(cargo_watch_url).unwrap())
            .and_extract(PkgFmt::Txz, TempDir::new().unwrap())
            .await
            .unwrap();

        let dir = Path::new("cargo-watch-v8.4.0-aarch64-unknown-linux-gnu");

        assert_eq!(
            extracted_files.get_dir(Path::new(".")).unwrap(),
            &HashSet::from([dir.as_os_str().into()])
        );

        assert_eq!(
            extracted_files.get_dir(dir).unwrap(),
            &HashSet::from_iter(
                [
                    "README.md",
                    "LICENSE",
                    "completions",
                    "cargo-watch",
                    "cargo-watch.1"
                ]
                .iter()
                .map(OsStr::new)
                .map(Box::<OsStr>::from)
            ),
        );

        assert_eq!(
            extracted_files.get_dir(&dir.join("completions")).unwrap(),
            &HashSet::from([OsStr::new("zsh").into()]),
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
                .and_extract(fmt, TempDir::new().unwrap())
                .await
                .unwrap();

            let dir = Path::new("sccache-v0.3.3-x86_64-pc-windows-msvc");

            assert_eq!(
                extracted_files.get_dir(Path::new(".")).unwrap(),
                &HashSet::from([dir.as_os_str().into()])
            );

            assert_eq!(
                extracted_files.get_dir(dir).unwrap(),
                &HashSet::from_iter(
                    ["README.md", "LICENSE", "sccache.exe"]
                        .iter()
                        .map(OsStr::new)
                        .map(Box::<OsStr>::from)
                ),
            );
        }
    }
}
