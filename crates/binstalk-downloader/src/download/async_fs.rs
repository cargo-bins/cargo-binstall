//! Drive an [`ExtractFs`] from async code.

use std::io::{self, BufRead};

use binstalk_types::{
    errors::{IntoExn, Result, bail},
    message,
};
use bytes::{Bytes, BytesMut};
use futures_util::{
    Stream, StreamExt,
    io::{AsyncRead, AsyncReadExt},
};
use tokio::{sync::mpsc, task::JoinHandle};

use super::extract_fs::{EntryName, ExtractFs};
use crate::utils::StreamReadable;

/// How much of a file is sent to the blocking task at a time.
const CHUNK: usize = 1 << 16; // 64 KiB

/// The buffer the chunks are read into and split off, so that a new one is
/// only allocated once all of it is used.
const BUF: usize = 1 << 20; // 1 MiB

/// How much memory the operations sent to the blocking task at once may
/// take. They are sent in batches, since waking the task up for each of the
/// many directories and small files of an archive takes longer than running
/// them.
const BATCH: usize = 1 << 18; // 256 KiB

/// How many batches may wait for the blocking task.
const BATCHES: usize = 4;

/// How many chunks of a file may wait for the blocking task.
const CHUNKS: usize = 4;

/// An [`ExtractFs`] owned by a blocking task for as long as an archive is
/// extracted, which runs the operations sent to it in order, so that the
/// archive can be parsed and decompressed in async code, right as it is
/// downloaded.
///
/// [`finish`](Self::finish) must be called, also on an error, to wait for the
/// task.
pub(super) struct AsyncFs<F> {
    tx: mpsc::Sender<Vec<Op>>,
    batch: Vec<Op>,
    /// The memory taken by `batch`.
    batched: usize,
    task: JoinHandle<io::Result<F>>,
    /// Whether the task stopped, which it only does on an error.
    stopped: bool,
    /// Split into the chunks sent.
    buf: BytesMut,
}

enum Op {
    Dir(EntryName),
    Symlink(EntryName, EntryName),
    File(EntryName, Bytes),
    /// A file sent in chunks, ending when the sender is dropped.
    Stream(EntryName, mpsc::Receiver<Bytes>),
}

impl Op {
    /// The memory taken by this operation.
    fn size(&self) -> usize {
        let len = |name: &EntryName| name.as_path().as_os_str().len();
        size_of::<Self>()
            + match self {
                Self::Dir(name) | Self::Stream(name, _) => len(name),
                Self::Symlink(name, target) => len(name) + len(target),
                Self::File(name, data) => len(name) + data.len(),
            }
    }

    fn run(self, fs: &mut impl ExtractFs) -> io::Result<()> {
        let (name, at_end) = match self {
            Self::Dir(name) => return fs.create_dir(&name),
            Self::Symlink(name, target) => return fs.symlink(&name, &target),
            Self::File(name, data) => {
                let mut content = &*data;
                fs.write_file(&name, &mut content)?;
                (name, content.is_empty())
            }
            Self::Stream(name, rx) => {
                let mut content = StreamReadable::new(rx);
                fs.write_file(&name, &mut content)?;
                (name, content.fill_buf()?.is_empty())
            }
        };
        if !at_end {
            // Or the rest of the archive would be skipped without an error.
            return Err(io::Error::other(format!(
                "{} was not read to its end by the fs",
                name.as_path().display()
            )));
        }
        Ok(())
    }
}

impl<F: ExtractFs + Send + 'static> AsyncFs<F> {
    pub(super) fn new(mut fs: F) -> Self {
        let (tx, mut rx) = mpsc::channel::<Vec<Op>>(BATCHES);
        let task = tokio::task::spawn_blocking(move || {
            while let Some(batch) = rx.blocking_recv() {
                batch.into_iter().try_for_each(|op| op.run(&mut fs))?;
            }
            Ok(fs)
        });
        Self {
            tx,
            batch: Vec::new(),
            batched: 0,
            task,
            stopped: false,
            buf: BytesMut::new(),
        }
    }

    /// Wait for the blocking task to run what was sent, and give the fs back.
    ///
    /// `res` is what came of sending to it, and wins over an error of the fs
    /// unless that is what stopped the sending.
    pub(super) async fn finish(mut self, res: Result<()>) -> Result<F> {
        let res = match res {
            Ok(()) => self.flush().await,
            Err(err) => Err(err),
        };
        let Self {
            tx, task, stopped, ..
        } = self;
        drop(tx);
        let fs = match task.await {
            Ok(fs) => fs.into_exn(),
            Err(err) => Err(io::Error::other(format!("background task failed: {err}")).into_exn()),
        };
        if !stopped {
            res?;
        }
        fs
    }

    /// The error returned once the task stopped, which
    /// [`finish`](Self::finish) replaces by the task's own.
    fn stopped(&mut self) -> Result<()> {
        self.stopped = true;
        bail!(message!("extraction stopped"))
    }

    async fn send(&mut self, op: Op) -> Result<()> {
        self.batched += op.size();
        self.batch.push(op);
        if self.batched > BATCH {
            self.flush().await?;
        }
        Ok(())
    }

    async fn flush(&mut self) -> Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        self.batched = 0;
        let batch = std::mem::take(&mut self.batch);
        if self.tx.send(batch).await.is_err() {
            return self.stopped();
        }
        Ok(())
    }

    pub(super) async fn create_dir(&mut self, name: EntryName) -> Result<()> {
        self.send(Op::Dir(name)).await
    }

    pub(super) async fn symlink(&mut self, name: EntryName, target: EntryName) -> Result<()> {
        self.send(Op::Symlink(name, target)).await
    }

    /// Write `data` as the file `name`.
    pub(super) async fn write_data(&mut self, name: EntryName, data: Bytes) -> Result<()> {
        self.send(Op::File(name, data)).await
    }

    /// Write `content` as the file `name`, sent in chunks of [`CHUNK`] bytes
    /// that are written while the next one is read.
    pub(super) async fn write_file(
        &mut self,
        name: EntryName,
        mut content: impl AsyncRead + Unpin,
    ) -> Result<()> {
        let mut chunk = self.read_chunk(&mut content).await?;
        if chunk.len() < CHUNK {
            return self.write_data(name, chunk).await;
        }
        let tx = self.write_chunks(name).await?;
        while !chunk.is_empty() {
            if tx.send(chunk).await.is_err() {
                return self.stopped();
            }
            chunk = self.read_chunk(&mut content).await?;
        }
        Ok(())
    }

    /// Write `stream` as the file `name`.
    pub(super) async fn write_stream(
        &mut self,
        name: EntryName,
        mut stream: impl Stream<Item = Result<Bytes>> + Unpin,
    ) -> Result<()> {
        let tx = self.write_chunks(name).await?;
        while let Some(bytes) = stream.next().await.transpose()? {
            if bytes.is_empty() {
                continue;
            }
            if tx.send(bytes).await.is_err() {
                return self.stopped();
            }
        }
        Ok(())
    }

    /// Start writing the file `name`, from the chunks sent through what this
    /// returns, until it is dropped.
    async fn write_chunks(&mut self, name: EntryName) -> Result<mpsc::Sender<Bytes>> {
        let (tx, rx) = mpsc::channel(CHUNKS);
        self.send(Op::Stream(name, rx)).await?;
        // Or the chunks would wait for the batch.
        self.flush().await?;
        Ok(tx)
    }

    /// Read up to [`CHUNK`] bytes of `content`, fewer only at its end.
    async fn read_chunk(&mut self, content: &mut (impl AsyncRead + Unpin)) -> Result<Bytes> {
        let buf = &mut self.buf;
        if buf.capacity() < CHUNK {
            // Reuses the old buffer only if all that was split off it is
            // dropped by now, which is rare, so this mostly allocates.
            buf.reserve(BUF);
        }
        let mut len = 0;
        while len < CHUNK {
            if len == buf.len() {
                // Zero no more than is likely read, rather than a whole
                // CHUNK for each small file.
                buf.resize((2 * len).clamp(1 << 12, CHUNK), 0);
            }
            let n = content.read(&mut buf[len..]).await.into_exn()?;
            if n == 0 {
                break;
            }
            len += n;
        }
        buf.truncate(len);
        Ok(buf.split().freeze())
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        pin::Pin,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::{Context, Poll},
        thread::sleep,
        time::Duration,
    };

    use futures_util::TryStreamExt;

    use super::*;
    use crate::download::extract_fs::mem::{MemFs, Node};

    fn name(name: &str) -> EntryName {
        EntryName::new(Path::new(name)).unwrap()
    }

    /// Counts what it did, slowly.
    #[derive(Debug)]
    struct SlowFs(Arc<AtomicUsize>);

    impl ExtractFs for SlowFs {
        fn create_dir(&mut self, _: &EntryName) -> io::Result<()> {
            sleep(Duration::from_millis(1));
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn write_file(&mut self, _: &EntryName, content: &mut dyn io::Read) -> io::Result<()> {
            io::copy(content, &mut io::sink())?;
            sleep(Duration::from_millis(100));
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }

        fn symlink(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }

        fn hard_link(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }
    }

    /// Reads only the start of each file.
    #[derive(Debug)]
    struct HeadFs;

    impl ExtractFs for HeadFs {
        fn create_dir(&mut self, _: &EntryName) -> io::Result<()> {
            Ok(())
        }

        fn write_file(&mut self, _: &EntryName, content: &mut dyn io::Read) -> io::Result<()> {
            content.read_exact(&mut [0; 10])?;
            Ok(())
        }

        fn symlink(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }

        fn hard_link(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn files_not_written_to_their_end_are_an_error() {
        for size in [100, 3 * CHUNK] {
            let mut fs = AsyncFs::new(HeadFs);
            let res = fs.write_file(name("f"), &*data(size)).await;
            let res = match res {
                Ok(()) => fs.create_dir(name("d")).await,
                err => err,
            };
            let err = fs.finish(res).await.unwrap_err();
            assert!(
                err.to_string()
                    .contains("f was not read to its end by the fs"),
                "{err}"
            );
        }
    }

    /// Gives `self.0` bytes, then fails.
    struct Failing(usize);

    impl AsyncRead for Failing {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            if self.0 == 0 {
                return Poll::Ready(Err(io::Error::other("download failed")));
            }
            let n = buf.len().min(self.0);
            buf[..n].fill(0);
            self.0 -= n;
            Poll::Ready(Ok(n))
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_download_waits_for_the_fs() {
        let done = Arc::default();
        let mut fs = AsyncFs::new(SlowFs(Arc::clone(&done)));
        for i in 0..100 {
            fs.create_dir(name(&format!("d{i}"))).await.unwrap();
        }
        let res = fs.write_file(name("f"), Failing(3 * CHUNK)).await;
        let err = fs.finish(res).await.unwrap_err();
        assert!(err.to_string().contains("download failed"), "{err}");

        // Everything before the file, and the file cut short, is done by
        // now, and nothing more is done later.
        assert_eq!(done.load(Ordering::Relaxed), 101);
        sleep(Duration::from_millis(200));
        assert_eq!(done.load(Ordering::Relaxed), 101);
    }

    fn data(size: usize) -> Vec<u8> {
        (0..size).map(|n| (n % 251) as u8).collect()
    }

    #[tokio::test]
    async fn files_are_written_whole() {
        let sizes = [0, 1, 4095, 4096, CHUNK - 1, CHUNK, CHUNK + 1, 5 * CHUNK + 7];
        let mut fs = AsyncFs::new(MemFs::default());
        for (i, size) in sizes.into_iter().enumerate() {
            let data = data(size);
            // A little at a time.
            let content = futures_util::stream::iter(
                data.chunks(1000)
                    .map(|chunk| Ok::<_, io::Error>(chunk.to_vec()))
                    .collect::<Vec<_>>(),
            )
            .into_async_read();
            fs.write_file(name(&i.to_string()), content).await.unwrap();
        }
        let mem = fs.finish(Ok(())).await.unwrap();
        for (i, size) in sizes.into_iter().enumerate() {
            assert_eq!(
                mem.0[Path::new(&i.to_string())],
                Node::File(data(size)),
                "{size}"
            );
        }
    }
}
