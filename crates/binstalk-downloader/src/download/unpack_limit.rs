//! A cap on how much a download may write to disk when extracted, against
//! decompression bombs.
//!
//! Extraction runs before the download's checksum or signature is checked
//! (both are only known once the whole body has been read) and before the
//! user is asked to confirm the install, so an archive that inflates to far
//! more than any real release would fill the disk before anything else gets
//! a chance to reject it.
//!
//! What is counted, through [`UnpackBudget::take`], is what extraction writes
//! to disk, where [`ExtractDir`](super::extract_fs::ExtractDir) writes a file,
//! so the cap does not depend on which library decompresses or parses the
//! archive, and what it keeps of the archive's tree in memory.
//!
//! It is a fixed number of bytes rather than a multiple of the download's
//! size, since the size of the body reqwest hands over is the size after any
//! `Content-Encoding` the server chose was decoded, which says nothing about
//! how much was actually sent.

use std::io;

use binstalk_types::errors::IntoIo;

use super::UnpackLimitExceeded;

/// How many bytes extracting a download may write to disk, plus what it keeps
/// in memory of the package's layout.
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

    /// Take `n` bytes from what is left, or fail if fewer are left.
    pub(crate) fn take(&mut self, n: u64) -> io::Result<()> {
        if n > self.limit - self.written {
            return Err(self.exceeded());
        }
        self.written += n;
        Ok(())
    }

    fn exceeded(&self) -> io::Error {
        UnpackLimitExceeded { limit: self.limit }.into_io()
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::errors::{FrameExt, IntoExn};

    use super::*;

    fn limit_of(err: io::Error) -> u64 {
        let err = err.into_exn();
        match err.find::<UnpackLimitExceeded>() {
            Some(&UnpackLimitExceeded { limit }) => limit,
            None => panic!("unexpected error {err:?}"),
        }
    }

    #[test]
    fn up_to_the_limit_is_allowed() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(100));
        budget.take(70).unwrap();
        budget.take(30).unwrap();
        assert_eq!(limit_of(budget.take(1).unwrap_err()), 100);
    }

    #[test]
    fn take_is_all_or_nothing() {
        let mut budget = UnpackBudget::new(UnpackLimit::new(100));
        budget.take(60).unwrap();
        assert_eq!(limit_of(budget.take(50).unwrap_err()), 100);
        budget.take(40).unwrap();
    }
}
