//! What the SSH and OpenPGP verifiers share: reading big-endian data.

/// Reads big-endian data. SSH and OpenPGP add their own formats.
pub(super) struct Reader<'a>(pub(super) &'a [u8]);

impl<'a> Reader<'a> {
    pub(super) fn take(&mut self, len: usize) -> Result<&'a [u8], String> {
        let (taken, rest) = self.0.split_at_checked(len).ok_or("truncated")?;
        self.0 = rest;
        Ok(taken)
    }

    pub(super) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_be_bytes(self.take(4)?.try_into().unwrap()))
    }

    pub(super) fn finish(&self) -> Result<(), String> {
        if self.0.is_empty() {
            Ok(())
        } else {
            Err("trailing data".into())
        }
    }
}

/// `int`, left-padded with zeros to `len` bytes, if it isn't longer.
pub(super) fn left_pad(int: &[u8], len: usize) -> Option<Vec<u8>> {
    let pad = len.checked_sub(int.len())?;
    Some([&vec![0; pad][..], int].concat())
}
