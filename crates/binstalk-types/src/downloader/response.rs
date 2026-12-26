use std::{
    fmt,
    time::{Duration, SystemTime},
};

use bytes::BytesMut;
use serde::de::DeserializeOwned;

use super::{BoxFuture, Bytes};
use crate::errors::{Result, ResultExt};

/// A successful answer to a request, whose body is read as it arrives.
pub trait Response: Send + Sync {
    /// When the content was last modified, e.g. uploaded, if the server says.
    fn last_modified(&self) -> Option<SystemTime>;

    /// How long to wait before the next request, if this was the last one the rate limit
    /// of the server allows.
    fn retry_after(&self) -> Option<Duration>;

    /// The next chunk of the body, or `None` once it has all been read. Not to be called again
    /// after an error, or if the future of an earlier call was dropped before it was done.
    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>>;
}

impl dyn Response {
    /// The whole body.
    ///
    /// One that arrives in a single chunk is returned as-is, and one that arrives in several
    /// is copied once into a buffer allocated to fit all of them, rather than into one that
    /// grows (and reallocates) as each chunk comes in.
    pub async fn bytes(mut self: Box<Self>) -> Result<Bytes> {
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

    pub async fn json<T: DeserializeOwned>(self: Box<Self>) -> Result<T> {
        serde_json::from_slice(&self.bytes().await?)
            .or_raise_simple_msg("Failed to parse http response body as Json")
    }
}

/// Without its url and headers, which may have secrets.
impl fmt::Debug for dyn Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Response").finish_non_exhaustive()
    }
}
