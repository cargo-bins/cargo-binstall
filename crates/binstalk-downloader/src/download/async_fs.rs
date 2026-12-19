//! Drive an [`ExtractFs`] from async code.

use std::io::{self, Read};

use binstalk_types::errors::{IntoExn, Result};
use futures_util::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;

use super::extract_fs::{EntryName, ExtractFs};
use crate::utils::asyncify;

/// How much of a file is handed to the blocking thread at a time.
const CHUNK: usize = 1 << 16; // 64 KiB

/// How much memory queued operations may take before they are run.
const MAX_QUEUED: usize = 1 << 20; // 1 MiB

/// An [`ExtractFs`] whose operations run on a blocking thread, so that an
/// archive can be parsed and decompressed in async code, right as it is
/// downloaded.
///
/// Operations that need no more than what is in memory are queued, and run
/// together with the next file that is streamed in, once they take more
/// than [`MAX_QUEUED`], or by [`into_inner`](Self::into_inner), so that an archive of many small entries
/// does not take a blocking task each.
pub(super) struct AsyncFs<F> {
    /// Taken while an operation runs.
    fs: Option<F>,
    queue: Vec<Queued>,
    /// The memory taken by the operations queued.
    queued: usize,
    /// Buffers handed back by the blocking thread, for the next file.
    bufs: Vec<Box<[u8]>>,
}

enum Queued {
    Dir(EntryName),
    Symlink(EntryName, EntryName),
    File(EntryName, Vec<u8>),
}

impl Queued {
    /// The memory taken by this operation.
    fn size(&self) -> usize {
        let len = |name: &EntryName| name.as_path().as_os_str().len();
        size_of::<Self>()
            + match self {
                Self::Dir(name) => len(name),
                Self::Symlink(name, target) => len(name) + len(target),
                Self::File(name, data) => len(name) + data.capacity(),
            }
    }

    fn run(self, fs: &mut impl ExtractFs) -> io::Result<()> {
        match self {
            Self::Dir(name) => fs.create_dir(&name),
            Self::Symlink(name, target) => fs.symlink(&name, &target),
            Self::File(name, data) => fs.write_file(&name, &mut data.as_slice()),
        }
    }
}

impl<F: ExtractFs + Send + 'static> AsyncFs<F> {
    pub(super) fn new(fs: F) -> Self {
        Self {
            fs: Some(fs),
            queue: Vec::new(),
            queued: 0,
            bufs: Vec::new(),
        }
    }

    /// Run what is queued, and give the fs back.
    pub(super) async fn into_inner(mut self) -> Result<F> {
        if !self.queue.is_empty() {
            self.run(|_| Ok(())).await?;
        }
        Ok(self.fs.expect("no operation is running"))
    }

    /// Run what is queued, then `f`.
    async fn run<T: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut F) -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut fs = self.fs.take().expect("no operation is running");
        let queue = std::mem::take(&mut self.queue);
        self.queued = 0;
        let (fs, res) = asyncify(move || {
            let res = queue
                .into_iter()
                .try_for_each(|op| op.run(&mut fs))
                .and_then(|()| f(&mut fs));
            Ok((fs, res))
        })
        .await
        .into_exn()?;
        self.fs = Some(fs);
        res.into_exn()
    }

    /// Queue `op`, and run the queue once it takes more than [`MAX_QUEUED`].
    async fn queue(&mut self, op: Queued) -> Result<()> {
        self.queued += op.size();
        self.queue.push(op);
        if self.queued > MAX_QUEUED {
            self.run(|_| Ok(())).await?;
        }
        Ok(())
    }

    pub(super) async fn create_dir(&mut self, name: EntryName) -> Result<()> {
        self.queue(Queued::Dir(name)).await
    }

    pub(super) async fn symlink(&mut self, name: EntryName, target: EntryName) -> Result<()> {
        self.queue(Queued::Symlink(name, target)).await
    }

    /// Write `data` as the file `name`.
    pub(super) async fn write_data(&mut self, name: EntryName, data: Vec<u8>) -> Result<()> {
        self.queue(Queued::File(name, data)).await
    }

    /// Write `content` as the file `name`, after what is queued.
    ///
    /// It is read in chunks of [`CHUNK`] bytes, which are written on the
    /// blocking thread while the next one is read, and then handed back to
    /// be filled again.
    pub(super) async fn write_file(
        &mut self,
        name: EntryName,
        mut content: impl AsyncRead + Unpin,
    ) -> Result<()> {
        // Two buffers: one being written while the other is filled.
        let (full_tx, full_rx) = mpsc::channel(1);
        let (empty_tx, mut empty_rx) = mpsc::channel(2);
        let mut spare = Vec::with_capacity(2);
        while spare.len() < 2 {
            spare.push(
                self.bufs
                    .pop()
                    .unwrap_or_else(|| vec![0; CHUNK].into_boxed_slice()),
            );
        }

        let mut chunks = Chunks {
            full: full_rx,
            empty: empty_tx,
            buf: None,
            pos: 0,
        };
        let writer = self.run(move |fs| fs.write_file(&name, &mut chunks));

        let reader = async {
            // Dropped at the end, which ends the file.
            let full_tx = full_tx;
            loop {
                let buf = match spare.pop() {
                    Some(buf) => Some(buf),
                    None => empty_rx.recv().await,
                };
                let Some(mut buf) = buf else {
                    // The writer is done, failing.
                    return Ok::<_, io::Error>(());
                };
                let len = content.read(&mut buf).await?;
                if len == 0 {
                    spare.push(buf);
                    return Ok(());
                }
                if full_tx.send((buf, len)).await.is_err() {
                    return Ok(());
                }
            }
        };

        {
            tokio::pin!(writer, reader);
            tokio::select! {
                read = &mut reader => {
                    // The writer still has the fs, so it has to finish before
                    // returning, which it does since the reading stopped.
                    let written = writer.await;
                    // Whatever stopped the reading is what failed, rather
                    // than the file it cut short.
                    read.into_exn()?;
                    written?;
                }
                // Without waiting for more of a download that may be stalled.
                written = &mut writer => {
                    written?;
                    reader.await.into_exn()?;
                }
            }
        }

        self.bufs.append(&mut spare);
        while let Ok(buf) = empty_rx.try_recv() {
            self.bufs.push(buf);
        }
        Ok(())
    }
}

/// The content of a file, as handed over by [`AsyncFs::write_file`].
struct Chunks {
    full: mpsc::Receiver<(Box<[u8]>, usize)>,
    empty: mpsc::Sender<Box<[u8]>>,
    buf: Option<(Box<[u8]>, usize)>,
    pos: usize,
}

impl Chunks {
    fn give_back(&mut self) {
        if let Some((buf, _)) = self.buf.take() {
            // Never full: there are only two buffers.
            let _ = self.empty.try_send(buf);
        }
    }
}

impl Read for Chunks {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() {
            return Ok(0);
        }
        loop {
            if let Some((buf, len)) = &self.buf
                && self.pos < *len
            {
                let n = out.len().min(len - self.pos);
                out[..n].copy_from_slice(&buf[self.pos..self.pos + n]);
                self.pos += n;
                return Ok(n);
            }

            self.give_back();
            match self.full.blocking_recv() {
                Some(chunk) => {
                    self.buf = Some(chunk);
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
    }
}

impl Drop for Chunks {
    fn drop(&mut self) {
        self.give_back();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        path::Path,
        pin::Pin,
        task::{Context, Poll},
        thread::sleep,
        time::Duration,
    };

    use super::*;

    /// Counts what it did, slowly.
    #[derive(Default)]
    struct SlowFs(usize);

    impl ExtractFs for SlowFs {
        fn create_dir(&mut self, _: &EntryName) -> io::Result<()> {
            sleep(Duration::from_millis(1));
            self.0 += 1;
            Ok(())
        }

        fn write_file(&mut self, _: &EntryName, content: &mut dyn Read) -> io::Result<()> {
            io::copy(content, &mut io::sink())?;
            sleep(Duration::from_millis(100));
            self.0 += 1;
            Ok(())
        }

        fn symlink(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }

        fn hard_link(&mut self, _: &EntryName, _: &EntryName) -> io::Result<()> {
            unreachable!()
        }
    }

    /// Gives one chunk, then fails.
    struct Failing(bool);

    impl AsyncRead for Failing {
        fn poll_read(
            mut self: Pin<&mut Self>,
            _: &mut Context<'_>,
            buf: &mut [u8],
        ) -> Poll<io::Result<usize>> {
            if std::mem::replace(&mut self.0, true) {
                Poll::Ready(Err(io::Error::other("download failed")))
            } else {
                buf.fill(0);
                Poll::Ready(Ok(buf.len()))
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_download_waits_for_the_fs() {
        let name = |n: &str| EntryName::new(Path::new(n)).unwrap();
        let mut fs = AsyncFs::new(SlowFs::default());
        for i in 0..100 {
            fs.create_dir(name(&format!("d{i}"))).await.unwrap();
        }
        let err = fs.write_file(name("f"), Failing(false)).await.unwrap_err();
        assert!(err.to_string().contains("download failed"), "{err}");
        // The fs is back, with everything before the file done.
        assert_eq!(fs.into_inner().await.unwrap().0, 101);
    }
}
