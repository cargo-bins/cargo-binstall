//! Helpers the tests of the single binary and archive readers share.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk::fs::{NativeFs, NativeTempBins};
use binstalk_types::{TempDir, errors::Result, fs::TempBins};
use bytes::Bytes;
use futures_util::{Stream, stream};

use super::{ExtractFs, PkgFmt};

/// Extract the `fmt` download `stream` holds to `fs`, as
/// `Download::and_extract` does.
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

/// Extracts to `dir`, and the path of `dir`, which is there as long as the [`TempBins`]
/// is, or if `keep`.
pub(super) fn temp_bins_in(dir: TempDir, keep: bool) -> (Arc<dyn TempBins>, PathBuf) {
    let path = dir.path().to_owned();
    let temp_bins = NativeTempBins::new(NativeFs::default(), dir, keep);
    (Arc::new(temp_bins), path)
}

pub(super) fn new_temp_bins() -> Arc<dyn TempBins> {
    temp_bins_in(TempDir::new().unwrap(), false).0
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
