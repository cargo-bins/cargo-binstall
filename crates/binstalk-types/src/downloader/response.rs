use std::{
    fmt,
    future::poll_fn,
    pin::Pin,
    time::{Duration, SystemTime},
};

use bytes::BytesMut;
use futures_core::Stream;
use serde::de::DeserializeOwned;

use super::Bytes;
use crate::errors::{Result, ResultExt};

/// The body of a [`Response`], which ends after its first error.
pub type Body = Pin<Box<dyn Stream<Item = Result<Bytes>> + Send + Sync>>;

/// A successful answer to a [`Request`](super::Request).
pub struct Response {
    /// When the content was last modified, e.g. uploaded, if the server says.
    pub last_modified: Option<SystemTime>,
    /// How long to wait before the next request, if this was the last one the rate limit
    /// of the server allows.
    pub retry_after: Option<Duration>,
    pub body: Body,
}

impl Response {
    /// The next chunk of the body, or `None` once it has all been read.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        poll_fn(|cx| self.body.as_mut().poll_next(cx))
            .await
            .transpose()
    }

    /// The whole body.
    ///
    /// One that arrives in a single chunk is returned as-is, and one that arrives in several
    /// is copied once into a buffer allocated to fit all of them, rather than into one that
    /// grows (and reallocates) as each chunk comes in.
    pub async fn bytes(mut self) -> Result<Bytes> {
        let Some(first) = self.chunk().await? else {
            return Ok(Bytes::new());
        };
        let Some(second) = self.chunk().await? else {
            return Ok(first);
        };

        let mut chunks = vec![first, second];
        while let Some(chunk) = self.chunk().await? {
            chunks.push(chunk);
        }

        let mut bytes = BytesMut::with_capacity(chunks.iter().map(Bytes::len).sum());
        for chunk in chunks {
            bytes.extend_from_slice(&chunk);
        }
        Ok(bytes.freeze())
    }

    pub async fn json<T: DeserializeOwned>(self) -> Result<T> {
        serde_json::from_slice(&self.bytes().await?)
            .or_raise_simple_msg("Failed to parse http response body as Json")
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response").finish_non_exhaustive()
    }
}
