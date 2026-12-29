//! Helpers the tests of the single binary and archive readers share.

use std::{env, fs, io::Write, path::Path, sync::Arc};

use binstalk::fs::NativeFs;
use binstalk_types::{errors::Result, fs::TempDir};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, stream};
use tar_framing::BLOCK_SIZE;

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

/// A xorshift generator, so that a run is the same on every platform.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    /// Seeds spread out, so that nearby ones give unrelated runs. `seed`
    /// must not be 0, which only ever gives 0.
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15))
    }

    /// A number below `n`, of the type of `n`.
    pub(crate) fn below<T: TryFrom<u64> + TryInto<u64>>(&mut self, n: T) -> T {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        T::try_from(self.0 % n.try_into().ok().unwrap())
            .ok()
            .unwrap()
    }

    pub(crate) fn one_in(&mut self, n: u64) -> bool {
        self.below(n) == 0
    }

    pub(crate) fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }

    /// Random bytes, fewer than `max`, compressible half the time.
    pub(crate) fn bytes(&mut self, max: u64) -> Vec<u8> {
        let len = self.below(max);
        let range = *self.pick(&[2, 256]);
        (0..len).map(|_| self.below(range) as u8).collect()
    }
}

/// `name` split into the ustar prefix and name fields, if they hold it.
pub(super) fn ustar_split(name: &[u8]) -> Option<(&[u8], &[u8])> {
    if name.len() <= 100 {
        return Some((b"", name));
    }
    // The last slash leaving at most 100 bytes after it.
    let i = (name.len() - 101..name.len()).find(|&i| name[i] == b'/')?;
    (i <= 155).then(|| (&name[..i], &name[i + 1..]))
}

/// A header block, with `name` in the name field, or in the ustar prefix
/// and name fields of a pax archive, or its first 100 bytes in a `gnu` one.
pub(super) fn header(
    typeflag: u8,
    name: &[u8],
    link: &[u8],
    size: usize,
    gnu: bool,
) -> [u8; BLOCK_SIZE] {
    let (prefix, name) = match ustar_split(name) {
        Some(split) if !gnu => split,
        _ => (&b""[..], &name[..name.len().min(100)]),
    };
    let link = &link[..link.len().min(100)];
    let mut header = [0; BLOCK_SIZE];
    header[..name.len()].copy_from_slice(name);
    header[100..107].copy_from_slice(b"0000644");
    header[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
    header[156] = typeflag;
    header[157..157 + link.len()].copy_from_slice(link);
    header[257..265].copy_from_slice(if gnu { b"ustar  \0" } else { b"ustar\x0000" });
    header[345..345 + prefix.len()].copy_from_slice(prefix);
    fix_checksum(&mut header, 0);
    header
}

/// Append a header and its data, padded to whole blocks.
pub(super) fn push(tar: &mut Vec<u8>, header: [u8; BLOCK_SIZE], data: &[u8]) {
    tar.extend_from_slice(&header);
    tar.extend_from_slice(data);
    tar.resize(tar.len().next_multiple_of(BLOCK_SIZE), 0);
}

/// Set the checksum of the header at `offset` to fit it.
pub(super) fn fix_checksum(tar: &mut [u8], offset: usize) {
    let header = &mut tar[offset..offset + BLOCK_SIZE];
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}
