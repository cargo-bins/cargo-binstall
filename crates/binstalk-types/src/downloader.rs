//! Downloading, implemented by `binstalk_downloader::remote::Client`.

use std::{
    fmt,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime},
};

use tokio::io::AsyncRead;
use tracing::warn;

pub use bytes::Bytes;
pub use futures_core::future::BoxFuture;
pub use url::Url;

use crate::{
    PackageFiles,
    cargo_toml_binstall::PkgFmt,
    errors::{Error, FrameExt, Result, ResultExt},
    fs::TempDir,
    redact_url,
};

mod git;
pub use git::{CancelGitOnDrop, FETCHED_HEAD, Git, GitReference, GitRepository};

/// The longest rate limit a [`Remote`] waits for before it sends a request again. A longer
/// one is an error right away.
pub const MAX_RETRY_DURATION: Duration = Duration::from_secs(120);

/// The headers of a request, as names and values. A value may be a secret, such as a token,
/// and is left out of any logs.
pub type Headers<'a> = &'a [(&'a str, &'a str)];

/// Gets what is at a url, following redirects. Any answer but a success is an error, see
/// [`Remote::error_kind`].
///
/// How it connects, such as the certificates it trusts, which mirrors it asks instead and
/// how often it retries, is up to the implementation.
pub trait Remote: fmt::Debug + Send + Sync {
    /// Get `url`, whose content is left to be read.
    fn get(&self, url: Url, headers: Headers<'_>) -> BoxFuture<'_, Result<Box<dyn Download>>>;

    /// Why a request failed with `err`, if it is one of these reasons.
    fn error_kind(&self, err: &Error) -> Option<ErrorKind>;

    /// Whether requests for `url` are sent to a mirror.
    ///
    /// What a mirror answers for a host's own pages and APIs can't be relied on, e.g.
    /// [`ErrorKind::NotFound`] may only mean that it doesn't proxy them.
    fn is_mirrored(&self, url: &Url) -> bool;

    /// The url `url` redirects to in the end, without getting its content if the server
    /// can tell without.
    ///
    /// * `get_after_not_found` - Whether to get the content to be sure that `url` isn't
    ///   there: some servers can't tell without. Pass `false` for servers known to, such as
    ///   github.com.
    fn get_redirected_final_url(
        &self,
        url: Url,
        get_after_not_found: bool,
    ) -> BoxFuture<'_, Result<Url>>;

    /// Git operations, or `None` if it is built without git.
    ///
    /// Each call returns another [`Git`], and cancelling one doesn't cancel the others.
    fn git(&self) -> Option<Arc<dyn Git>>;

    /// Get `url`, or `None` if the server answered that it can't be had, with a warning if
    /// that doesn't tell whether it exists.
    ///
    /// Read the content instead of asking again, or drop it if only whether `url` exists
    /// matters.
    fn get_if_exists(&self, url: Url) -> BoxFuture<'_, Result<Option<Box<dyn Download>>>> {
        Box::pin(async move {
            match self.get(url, &[]).await {
                Ok(download) => Ok(Some(download)),
                Err(err) => match self.error_kind(&err) {
                    Some(ErrorKind::RateLimit { .. } | ErrorKind::Other) => {
                        warn!("Assuming that it doesn't exist: {}", err.display_chain());
                        Ok(None)
                    }
                    Some(kind) if kind.is_answer() => Ok(None),
                    _ => Err(err),
                },
            }
        })
    }
}

/// A [`Remote`] that can also post.
pub trait PostRemote: Remote {
    /// Post `body` to `url`. The content is that of the answer.
    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn Download>>>;
}

/// Why a request failed, see [`Remote::error_kind`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ErrorKind {
    /// The server couldn't be connected to.
    Connect,
    /// The server took too long.
    Timeout,
    /// The mirror asked instead needs credentials, or rejected those it was sent, as it then
    /// does for every other request.
    MirrorUnauthorized,

    /// The server doesn't have it.
    NotFound,
    /// The server needs credentials, or rejected those it was sent.
    Unauthorized,
    /// The server refused, whatever the credentials.
    Forbidden,
    /// The server refused because of too many requests.
    RateLimit { retry_after: Option<Duration> },
    /// The server answered with any other failure.
    Other,
}

impl ErrorKind {
    /// Whether the server that was asked for answered.
    pub fn is_answer(self) -> bool {
        match self {
            Self::Connect | Self::Timeout | Self::MirrorUnauthorized => false,
            Self::NotFound
            | Self::Unauthorized
            | Self::Forbidden
            | Self::RateLimit { .. }
            | Self::Other => true,
        }
    }
}

/// The content of a url, read as it arrives.
pub trait Download: Send + Sync {
    /// How long to wait before the next request, if this was the last one the rate limit
    /// of the server allows.
    fn retry_after(&self) -> Option<Duration>;

    /// All of it, or an error if it is longer than `max_len`.
    fn bytes(self: Box<Self>, max_len: Option<u64>) -> BoxFuture<'static, Result<Bytes>>;

    /// Hand each entry of it, a `fmt` archive, to `visitor`. A single file
    /// ([`PkgFmt::is_single_file`]) is an error.
    ///
    /// * `data_verifier` - Sees all the data, whatever the visitor leaves unread.
    fn visit<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<()>>;

    /// Extract it to files in `dir`. A single file is extracted as
    /// [`PkgFmt::SINGLE_FILE_NAME`].
    fn extract<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>>;
}

/// Without its url and headers, which may have secrets.
impl fmt::Debug for dyn Download {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Download").finish_non_exhaustive()
    }
}

/// Parse `url`, with `url` in the error message on failure, without any credentials, query
/// or fragment, see [`redact_url`].
#[track_caller]
pub fn parse_url(url: &str) -> Result<Url> {
    Url::parse(url).or_raise_msg(format_args!("Failed to parse url `{}`", redact_url(url)))
}

/// Sees all the data of a [`Download`] as it arrives, e.g. to hash it.
///
/// It only takes the data in: its owner checks the result once the download is done, and
/// reports why the data is invalid, if it is.
pub trait DataVerifier: Send {
    /// When the data was last modified, e.g. uploaded, if the server says. Called before
    /// [`DataVerifier::update`].
    fn last_modified(&mut self, _time: SystemTime) {}

    /// Digest input data.
    ///
    /// This method can be called repeatedly for use with streaming messages, it will be
    /// called in the order of the message received.
    fn update(&mut self, data: &Bytes);
}

/// What an [`ArchiveEntry`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EntryKind<'a> {
    Regular,
    Directory,
    /// A symlink to its target.
    Symlink(&'a Path),
    /// A hard link to its target, which is relative to the root of the archive. Only tar
    /// archives have them.
    HardLink(&'a Path),
    /// A device or a FIFO, which has no content.
    Other,
}

/// One entry of an archive.
pub struct ArchiveEntry<'a> {
    /// Its path in the archive, as the archive has it: it may be absolute or lead outside.
    pub path: &'a Path,
    pub kind: EntryKind<'a>,
    /// Its content. What the visitor leaves unread is skipped.
    pub content: &'a mut (dyn AsyncRead + Unpin + Send),
}

/// What to do with each entry of an archive, whatever its format.
///
/// Implement it with `#[async_trait::async_trait]` too.
#[async_trait::async_trait]
pub trait ArchiveVisitor: Send {
    /// Called once per entry, not always in the archive's order. The content it leaves
    /// unread is skipped.
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()>;
}
