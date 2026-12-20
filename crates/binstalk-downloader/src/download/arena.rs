//! [`BufArena`]: the file the files of an archive are written to, one after
//! another, through memory.

use std::{fs::File, io::Write, mem, sync::Arc};

use tempfile::NamedTempFile;
use tokio::task::{JoinHandle, spawn_blocking};

use std::io;

/// How much is written to the file at once.
const BUF: usize = 1 << 20; // 1 MiB

/// A file written to through a buffer in memory, which an extractor
/// decompresses into, so that only a full buffer waits: it is written on a
/// blocking task, while the other buffer fills.
///
/// Call [`finish`](Self::finish) at the end, or the last bytes are not
/// written, and an error writing may be lost.
#[derive(Debug)]
pub(super) struct BufArena {
    file: Arc<NamedTempFile>,
    /// A handle of its own to `file` for the writes, so that `file` is
    /// removed as soon as it is dropped, even with a write in flight.
    out: Arc<File>,
    buf: Vec<u8>,
    /// How much of `buf` is written to.
    filled: usize,
    /// Where `buf` goes in the file.
    base: u64,
    /// The write of the other buffer, which gives the buffer back.
    in_flight: Option<JoinHandle<io::Result<Vec<u8>>>>,
}

impl BufArena {
    pub(super) fn new(file: Arc<NamedTempFile>) -> io::Result<Self> {
        Ok(Self {
            out: Arc::new(file.as_file().try_clone()?),
            file,
            buf: vec![0; BUF],
            filled: 0,
            base: 0,
            in_flight: None,
        })
    }

    pub(super) fn file(&self) -> &Arc<NamedTempFile> {
        &self.file
    }

    /// Where the next byte goes in the file.
    pub(super) fn pos(&self) -> u64 {
        self.base + self.filled as u64
    }

    /// The memory the next bytes are written into, never empty: the rest of
    /// the buffer, once the full one is handed over to be written.
    pub(super) async fn spare(&mut self) -> io::Result<&mut [u8]> {
        if self.filled == self.buf.len() {
            self.flush_buf().await?;
        }
        Ok(&mut self.buf[self.filled..])
    }

    /// `n` bytes of [`spare`](Self::spare) were written to.
    pub(super) fn advance(&mut self, n: usize) {
        self.filled += n;
    }

    /// Wait for the write in flight, and get its buffer back.
    async fn wait(&mut self) -> io::Result<Option<Vec<u8>>> {
        match self.in_flight.take() {
            Some(write) => write.await.map_err(io::Error::other)?.map(Some),
            None => Ok(None),
        }
    }

    async fn flush_buf(&mut self) -> io::Result<()> {
        let next = match self.wait().await? {
            Some(buf) => buf,
            None => vec![0; BUF],
        };
        let full = mem::replace(&mut self.buf, next);
        let (filled, out) = (self.filled, self.out.clone());
        // Only one write is in flight at a time, and each goes after the
        // last, so the file's own cursor places it.
        self.in_flight = Some(spawn_blocking(move || {
            (&*out).write_all(&full[..filled])?;
            Ok(full)
        }));
        self.base += filled as u64;
        self.filled = 0;
        Ok(())
    }

    /// Write what is left, and wait for it.
    pub(super) async fn finish(&mut self) -> io::Result<()> {
        if self.filled > 0 {
            self.flush_buf().await?;
        }
        self.wait().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use super::*;

    #[tokio::test]
    async fn bytes_go_where_pos_says() {
        let file = Arc::new(NamedTempFile::new().unwrap());
        let mut arena = BufArena::new(file.clone()).unwrap();
        let data: Vec<u8> = (0..3 * BUF + 7).map(|n| n as u8).collect();

        let mut left = &data[..];
        while !left.is_empty() {
            let spare = arena.spare().await.unwrap();
            // Odd sizes, so writes straddle the buffers.
            let n = spare.len().min(left.len()).min(100_003);
            spare[..n].copy_from_slice(&left[..n]);
            arena.advance(n);
            left = &left[n..];
        }
        assert_eq!(arena.pos(), data.len() as u64);
        arena.finish().await.unwrap();

        let mut written = Vec::new();
        file.reopen().unwrap().read_to_end(&mut written).unwrap();
        assert!(written == data);
    }
}
