//! Helpers the tests of the single binary and archive readers share.

use std::{env, fs, io::Write, path::Path, sync::Arc};

use binstalk::fs::NativeFs;
use binstalk_types::{errors::Result, fs::TempDir};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};

use super::{ExtractFs, PkgFmt};

/// Extract the `fmt` download `stream` holds to `fs`, as
/// `Download::extract_to` does.
pub(super) async fn extract<F: ExtractFs>(
    mut stream: impl Stream<Item = Result<Bytes>> + Send + Unpin,
    mut fs: F,
    fmt: PkgFmt,
) -> Result<F> {
    super::extract(&mut stream, &mut fs, fmt).await?;
    Ok(fs)
}

/// Compress `data` as `fmt`, a compressed binary or tar, says.
pub(super) fn compress(fmt: PkgFmt, data: &[u8]) -> Vec<u8> {
    match fmt {
        PkgFmt::Gz | PkgFmt::Tgz => {
            let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        PkgFmt::Bz2 | PkgFmt::Tbz2 => {
            let mut e = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::default());
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        PkgFmt::Xz | PkgFmt::Txz => {
            let mut e = liblzma::write::XzEncoder::new(Vec::new(), 6);
            e.write_all(data).unwrap();
            e.finish().unwrap()
        }
        PkgFmt::Zst | PkgFmt::Tzstd => zstd::stream::encode_all(data, 0).unwrap(),
        PkgFmt::Tar | PkgFmt::Zip | PkgFmt::Bin => panic!("{fmt} is not compressed"),
    }
}

/// Feed `data` to the extractor a few bytes at a time, so that the
/// decoders see stream boundaries in the middle of their headers.
pub(super) fn chunked(data: Vec<u8>) -> impl Stream<Item = Result<Bytes>> + Send + Unpin {
    let chunks: Vec<_> = data
        .chunks(7)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    stream::iter(chunks)
}

/// A directory in `dir`, not removed if `keep`.
pub(super) fn temp_dir_in(dir: &Path, keep: bool) -> Arc<dyn TempDir> {
    let dir = NativeFs::default().create_temp_dir("test", dir, keep);
    Arc::new(dir.unwrap())
}

pub(crate) fn temp_dir() -> Arc<dyn TempDir> {
    temp_dir_in(&env::temp_dir(), false)
}

/// Room in the budget for the tree of what is extracted.
pub(super) const NAMES: u64 = 1024;

/// The bytes of the files in `dir`, which kept them.
pub(super) fn stored(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().metadata().unwrap().len())
        .sum()
}

/// Feed `data` in pieces of `len` bytes, each ready only on its second
/// poll, as a download read while it arrives.
pub(super) fn slow_pieces(
    data: &[u8],
    len: usize,
) -> impl Stream<Item = Result<Bytes>> + Send + Unpin + use<> {
    let chunks: Vec<_> = data
        .chunks(len)
        .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
        .collect();
    Box::pin(stream::iter(chunks).then(|chunk| async {
        tokio::task::yield_now().await;
        chunk
    }))
}

/// A xorshift generator, for random but repeatable tests.
pub(super) struct Rng(pub(super) u64);

impl Rng {
    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    pub(super) fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    pub(super) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }

    /// Random bytes, fewer than `max`, compressible half the time.
    pub(super) fn bytes(&mut self, max: u64) -> Vec<u8> {
        let len = self.below(max);
        let range = *self.pick(&[2, 256]);
        (0..len).map(|_| self.below(range) as u8).collect()
    }
}
