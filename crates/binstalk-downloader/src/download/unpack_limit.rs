//! A cap on how much a download may write to disk when extracted, against
//! decompression bombs.
//!
//! Extraction runs before the download's checksum or signature is checked
//! (both are only known once the whole body has been read) and before the
//! user is asked to confirm the install, so an archive that inflates to far
//! more than any real release would fill the disk before anything else gets
//! a chance to reject it.
//!
//! What is counted is what extraction writes to disk, through
//! [`UnpackBudget::writer`] at each place that writes an extracted file, or
//! [`UnpackBudget::take`] before a library writes one, so the cap does not
//! depend on which library decompresses or parses the archive.
//!
//! It is a fixed number of bytes rather than a multiple of the download's
//! size, since the size of the body reqwest hands over is the size after any
//! `Content-Encoding` the server chose was decoded, which says nothing about
//! how much was actually sent.

use std::io::{self, Write};

use super::DownloadError;

/// How many bytes extracting a download may write to disk.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub struct UnpackLimit(u64);

impl UnpackLimit {
    /// The default, 2 GiB, well over what real releases unpack to.
    pub const DEFAULT: Self = Self::new(2 << 30);

    /// Allow writing at most `max` bytes.
    pub const fn new(max: u64) -> Self {
        Self(max)
    }

    /// The most bytes extracting may write.
    pub const fn max(&self) -> u64 {
        self.0
    }
}

/// How much one download has written so far, checked against its
/// [`UnpackLimit`].
#[derive(Debug)]
pub(crate) struct UnpackBudget {
    limit: u64,
    written: u64,
}

impl UnpackBudget {
    pub(crate) fn new(limit: UnpackLimit) -> Self {
        Self {
            limit: limit.max(),
            written: 0,
        }
    }

    /// Wrap the writer of an extracted file so what is written to it draws
    /// from this budget.
    pub(crate) fn writer<W>(&mut self, inner: W) -> LimitedWriter<'_, W> {
        LimitedWriter {
            inner,
            budget: self,
        }
    }

    /// Draw `n` bytes about to be written by something that writes the file
    /// itself, so can't be given a [`UnpackBudget::writer`], such as the tar
    /// crate.
    pub(crate) fn take(&mut self, n: u64) -> io::Result<()> {
        self.check(n)?;
        self.written = self.written.saturating_add(n);
        Ok(())
    }

    fn check(&self, n: u64) -> io::Result<()> {
        if self.written.saturating_add(n) > self.limit {
            Err(self.exceeded())
        } else {
            Ok(())
        }
    }

    fn exceeded(&self) -> io::Error {
        io::Error::other(DownloadError::UnpackLimitExceeded { limit: self.limit })
    }
}

/// A writer of an extracted file that writes up to what is left of its
/// download's [`UnpackBudget`], and fails once nothing is.
#[derive(Debug)]
pub(crate) struct LimitedWriter<'a, W> {
    inner: W,
    budget: &'a mut UnpackBudget,
}

impl<W: Write> Write for LimitedWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        // Write what is left of the budget: the caller writes the rest with
        // the next call, which fails if nothing is left.
        let left = self.budget.limit - self.budget.written;
        if left == 0 && !buf.is_empty() {
            return Err(self.budget.exceeded());
        }
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = self.inner.write(&buf[..len])?;
        self.budget.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<W> LimitedWriter<'_, W> {
    pub(crate) fn into_inner(self) -> W {
        self.inner
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit_of(err: io::Error) -> u64 {
        match err.downcast::<DownloadError>() {
            Ok(DownloadError::UnpackLimitExceeded { limit }) => limit,
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[test]
    fn up_to_the_limit_is_allowed() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(100));
        let mut out = Vec::new();
        budget.writer(&mut out).write_all(&[0; 100]).unwrap();
        assert_eq!(out.len(), 100);
    }

    #[test]
    fn going_over_writes_up_to_the_limit_and_is_shared_between_files() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(100));

        let (mut a, mut b) = (Vec::new(), Vec::new());
        budget.writer(&mut a).write_all(&[0; 70]).unwrap();

        // The second file pushes the download as a whole past 100 bytes.
        let err = budget.writer(&mut b).write_all(&[0; 70]).unwrap_err();
        assert_eq!(limit_of(err), 100);
        assert_eq!(b.len(), 30);
    }

    #[test]
    fn take_shares_the_budget_with_writers() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(100));
        budget.take(60).unwrap();
        assert_eq!(limit_of(budget.take(41).unwrap_err()), 100);

        let mut out = Vec::new();
        budget.writer(&mut out).write_all(&[0; 40]).unwrap();
        budget.writer(&mut out).write_all(&[0]).unwrap_err();
    }

    #[test]
    fn take_unlimited_does_not_overflow() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(u64::MAX));
        budget.take(10).unwrap();
        budget.take(u64::MAX - 5).unwrap();
    }

    #[test]
    fn short_writes_are_counted_once() {
        /// Takes at most one byte per write.
        struct OneByte(Vec<u8>);

        impl Write for OneByte {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.extend(buf.first());
                Ok(buf.len().min(1))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let mut budget = UnpackBudget::new(UnpackLimit::new(10));
        let mut writer = budget.writer(OneByte(Vec::new()));
        // A buffer over what is left is fine as long as what is written fits.
        assert_eq!(writer.write(&[1; 100]).unwrap(), 1);
        writer.write_all(&[1; 9]).unwrap();
        assert_eq!(writer.inner.0, [1; 10]);
        writer.write_all(&[1]).unwrap_err();
    }
}
