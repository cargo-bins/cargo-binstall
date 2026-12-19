//! Drive an [`ExtractFs`] from async code.

use std::io::{self, Read};

use binstalk_types::errors::{IntoExn, Result};
use futures_util::io::{AsyncRead, AsyncReadExt};
use tokio::sync::mpsc;

use super::extract_fs::{EntryName, ExtractFs};
use crate::utils::asyncify;

/// How much of a file is handed to the blocking thread at a time.
const CHUNK: usize = 1 << 16; // 64 KiB

/// An [`ExtractFs`] whose operations each run on a blocking thread, so that an
/// archive can be parsed and decompressed in async code, right as it is
/// downloaded.
pub(super) struct AsyncFs<F> {
    /// Taken while an operation runs.
    fs: Option<F>,
    /// Buffers handed back by the blocking thread, for the next file.
    bufs: Vec<Box<[u8]>>,
}

impl<F: ExtractFs + Send + 'static> AsyncFs<F> {
    pub(super) fn new(fs: F) -> Self {
        Self {
            fs: Some(fs),
            bufs: Vec::new(),
        }
    }

    pub(super) fn into_inner(self) -> F {
        self.fs.expect("no operation is running")
    }

    async fn run<T: Send + 'static>(
        &mut self,
        f: impl FnOnce(&mut F) -> io::Result<T> + Send + 'static,
    ) -> Result<T> {
        let mut fs = self.fs.take().expect("no operation is running");
        let (fs, res) = asyncify(move || {
            let res = f(&mut fs);
            Ok((fs, res))
        })
        .await
        .into_exn()?;
        self.fs = Some(fs);
        res.into_exn()
    }

    pub(super) async fn create_dir(&mut self, name: EntryName) -> Result<()> {
        self.run(move |fs| fs.create_dir(&name)).await
    }

    pub(super) async fn symlink(&mut self, name: EntryName, target: EntryName) -> Result<()> {
        self.run(move |fs| fs.symlink(&name, &target)).await
    }

    /// Write `content` as the file `name`.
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

        let (written, read) = tokio::join!(writer, reader);
        // Whatever stopped the reading is what failed, rather than the file
        // it cut short.
        read.into_exn()?;
        written?;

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
