use std::io;

use binstalk_types::errors::{IntoIo, Result};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio_util::io::StreamReader;

/// Read `stream` as an [`AsyncRead`](tokio::io::AsyncRead), its errors
/// carried through [`io::Error`] by [`IntoIo`], to be recovered by
/// [`IntoExn`](binstalk_types::errors::IntoExn).
pub(super) fn stream_reader<S>(
    stream: S,
) -> StreamReader<impl Stream<Item = io::Result<Bytes>>, Bytes>
where
    S: Stream<Item = Result<Bytes>>,
{
    StreamReader::new(stream.map(|res| res.map_err(IntoIo::into_io)))
}
