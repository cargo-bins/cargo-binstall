use std::{
    future::Future,
    io::{self, BufRead, Read},
};

use binstalk_types::errors::{Exn, IntoExn, IntoIo, Result};
use bytes::{Buf, Bytes};
use futures_util::{FutureExt, Stream, StreamExt};
use tokio::{sync::mpsc, task};
use tokio_util::io::StreamReader;

/// Errors returned by `f` are recovered with [`IntoExn`], so `f`
/// may use [`IntoIo`] to propagate an [`Exn`].
pub(super) fn extract_with_blocking_task<S, F, T>(
    stream: S,
    f: F,
) -> impl Future<Output = Result<T>>
where
    T: Send + 'static,
    S: Stream<Item = Result<Bytes>> + Send + Unpin,
    F: FnOnce(mpsc::Receiver<Bytes>) -> io::Result<T> + Send + 'static,
{
    async fn inner<S, Fut, T>(mut stream: S, task: Fut, tx: mpsc::Sender<Bytes>) -> Result<T>
    where
        // We do not use trait object for S since there will only be one
        // S used with this function.
        S: Stream<Item = Result<Bytes>> + Send + Unpin,
        // asyncify would always return the same future, so no need to
        // use trait object here.
        Fut: Future<Output = io::Result<T>> + Send + Sync,
    {
        let read_fut = async move {
            while let Some(bytes) = stream.next().await.transpose()? {
                if bytes.is_empty() {
                    continue;
                }

                if tx.send(bytes).await.is_err() {
                    // The extract tar returns, which could be that:
                    //  - Extraction fails with an error
                    //  - Extraction success without the rest of the data
                    //
                    //
                    // It's hard to tell the difference here, so we assume
                    // the first scienario occurs.
                    //
                    // Even if the second scienario occurs, it won't affect the
                    // extraction process anyway, so we can just ignore it.
                    return Ok(());
                }
            }

            Ok::<_, Exn>(())
        };
        tokio::pin!(read_fut);

        let task_fut = task.map(IntoExn::into_exn);
        tokio::pin!(task_fut);

        tokio::select! {
            biased;

            res = &mut read_fut => {
                // The stream ends or fails, or the task stopped reading: wait
                // for the task either way, so that nothing writes to the
                // destination any more. A stream error wins over the task's.
                let task_res = task_fut.await;
                res?;
                task_res
            },
            res = &mut task_fut => {
                // The task finishes before the read task, return early
                // after checking for errors in read_fut.
                if let Some(Err(err)) = read_fut.now_or_never() {
                    Err(err)
                } else {
                    res
                }
            }
        }
    }

    // Use channel size = 5 to minimize the waiting time in the extraction task
    let (tx, rx) = mpsc::channel(5);

    let task = asyncify(move || f(rx));

    inner(stream, task, tx)
}

/// Copied from tokio https://docs.rs/tokio/latest/src/tokio/fs/mod.rs.html#132
pub(super) fn asyncify<F, T>(f: F) -> impl Future<Output = io::Result<T>> + Send + Sync + 'static
where
    F: FnOnce() -> io::Result<T> + Send + 'static,
    T: Send + 'static,
{
    task::spawn_blocking(f).map(|res| match res {
        Ok(res) => res,
        Err(err) => Err(io::Error::other(format!("background task failed: {err}"))),
    })
}

/// This wraps an AsyncIterator as a `Read`able.
/// It must be used in non-async context only,
/// meaning you have to use it with
/// `tokio::task::{block_in_place, spawn_blocking}` or
/// `std::thread::spawn`.
pub(super) struct StreamReadable {
    rx: mpsc::Receiver<Bytes>,
    bytes: Bytes,
}

impl StreamReadable {
    pub(super) fn new(rx: mpsc::Receiver<Bytes>) -> Self {
        Self {
            rx,
            bytes: Bytes::new(),
        }
    }
}

impl Read for StreamReadable {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }

        if self.fill_buf()?.is_empty() {
            return Ok(0);
        }

        let bytes = &mut self.bytes;

        // copy_to_slice requires the bytes to have enough remaining bytes
        // to fill buf.
        let n = buf.len().min(bytes.remaining());

        // <Bytes as Buf>::copy_to_slice copies and consumes the bytes
        bytes.copy_to_slice(&mut buf[..n]);

        Ok(n)
    }
}

impl BufRead for StreamReadable {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        let bytes = &mut self.bytes;

        if !bytes.has_remaining()
            && let Some(new_bytes) = self.rx.blocking_recv()
        {
            // new_bytes are guaranteed to be non-empty.
            *bytes = new_bytes;
        }

        Ok(&*bytes)
    }

    fn consume(&mut self, amt: usize) {
        self.bytes.advance(amt);
    }
}

/// Read `stream` as an [`AsyncRead`](tokio::io::AsyncRead), its errors
/// carried through [`io::Error`] by [`IntoIo`], to be recovered by
/// [`IntoExn`].
pub(super) fn stream_reader<S>(
    stream: S,
) -> StreamReader<impl Stream<Item = io::Result<Bytes>>, Bytes>
where
    S: Stream<Item = Result<Bytes>>,
{
    StreamReader::new(stream.map(|res| res.map_err(IntoIo::into_io)))
}

/// Read `stream` as a futures [`AsyncBufRead`](futures_util::io::AsyncBufRead),
/// like [`stream_reader`].
///
/// A function, so that the closure is hidden in its return type: in the type
/// of a future, it trips up the compiler's check that the future is `Send`.
pub(super) fn async_stream_reader<S>(stream: S) -> impl futures_util::io::AsyncBufRead + Unpin
where
    S: Stream<Item = Result<Bytes>> + Unpin,
{
    use futures_util::TryStreamExt;

    stream
        .map(|res| res.map_err(IntoIo::into_io))
        .into_async_read()
}
