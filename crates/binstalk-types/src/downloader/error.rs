use thiserror::Error as ThisError;

use super::{Method, StatusCode, Url};
use crate::{errors::FrameExt, redact_url};

/// A failed HTTP request, with why as its child frame.
///
/// Find it in an error tree with [`FrameExt::find`] to inspect the status code.
#[derive(Debug, ThisError)]
#[error("could not {method} {}", redact_url(url.as_str()))]
pub struct HttpError {
    pub method: Method,
    /// The one asked for, not that of a mirror.
    pub url: Url,
    /// The status the server answered with, if that is the error.
    pub status: Option<StatusCode>,
}

/// Inspect the [`HttpError`] in an error tree.
pub trait HttpErrorExt: FrameExt {
    /// The status the server answered with, if the tree has an [`HttpError`] from a status.
    fn http_status(&self) -> Option<StatusCode> {
        self.find::<HttpError>().and_then(|err| err.status)
    }
}

impl<T: FrameExt + ?Sized> HttpErrorExt for T {}

/// A mirror answered 401 Unauthorized.
#[derive(Debug, ThisError)]
#[error(
    "the mirror answered 401 Unauthorized for {url}: {}",
    if *.sent_credentials { "it rejected the credentials sent to it" } else { "it needs credentials" }
)]
pub struct MirrorUnauthorized {
    /// Where the request was sent, without credentials.
    pub url: Box<Url>,
    /// Whether credentials were sent to the mirror.
    pub sent_credentials: bool,
}
