//! What `binstalk_downloader` downloads with, and gives to those who use it.

use std::{path::Path, time::SystemTime};

use tokio::io::AsyncRead;

pub use bytes::Bytes;
pub use http::{Method, StatusCode, header};
pub use url::Url;

use crate::errors::Result;

mod error;
pub use error::{HttpError, HttpErrorExt, MirrorUnauthorized};

mod rate_limit;
pub use rate_limit::{DEFAULT_RATE_LIMIT_DELAY, MAX_RETRY_DURATION, rate_limit_retry_after};

mod request;
pub use request::{basic_auth, parse_url, sensitive_header_value};

/// Sees the data of a download as it arrives, e.g. to hash it.
///
/// It only takes the data in: its owner checks the result once the download is done, and
/// reports why the data is invalid, if it is.
pub trait DataVerifier: Send {
    /// When the data was last modified, e.g. uploaded, as its server says in the
    /// `Last-Modified` header of its response. Called before [`DataVerifier::update`], and
    /// not at all if the response doesn't say.
    fn last_modified(&mut self, _time: SystemTime) {}

    /// Digest input data.
    ///
    /// This method can be called repeatedly for use with streaming messages, it will be
    /// called in the order of the message received.
    fn update(&mut self, data: &Bytes);
}

impl DataVerifier for () {
    fn update(&mut self, _: &Bytes) {}
}

/// What an [`ArchiveEntry`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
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
