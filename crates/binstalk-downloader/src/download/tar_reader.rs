//! Read a tar archive as it streams in, with `tar-framing`, the layer of
//! Astral's `tar-codec` that frames the members. `tar-codec` itself does not
//! give the pax records, which describe GNU sparse files, so members are
//! decoded here instead, with the checks of `tar-codec` that matter here.
//!
//! A GNU sparse file is expanded, its holes read as zeros, in the pax 1.0
//! format, the only one release archives have (bsdtar on macOS writes it).
//! The others, old GNU `S` members and pax 0.x, are rejected, and so is a
//! sparse map that tar implementations read differently.

use std::{
    io,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll, ready},
};

use binstalk_types::{
    errors::{IntoIo, Result, bail},
    message,
};
use bytes::Bytes;
use futures_util::Stream;
use tar_framing::{
    BLOCK_SIZE, DEFAULT_MAX_PAX_EXTENSION_SIZE, FrameError, FrameErrorInner, PaxKind, PaxRecord,
    PaxState, PaxValue, StreamPolicy, TrailingDataPolicy, UstarKind,
    logical::{MemberExtensions, MemberPayload, TarReader},
};
use tokio::io::{AsyncRead, ReadBuf};

use super::{
    CompressionFmt, TarBasedFmt,
    archive::{ArchiveEntry, ArchiveVisitor, EntryKind, path_from_bytes},
    decompress,
};
use crate::utils::stream_reader;

/// How much of a member's data is read at a time, whole blocks.
const CHUNK: u64 = 1 << 16;
const _: () = assert!(CHUNK.is_multiple_of(BLOCK_SIZE as u64));

/// Read the `fmt` archive `stream` holds, handing each member to `visitor`.
pub(super) async fn read_tar<S>(
    stream: S,
    fmt: TarBasedFmt,
    visitor: &mut dyn ArchiveVisitor,
) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Send,
{
    let compression = match fmt {
        TarBasedFmt::Tar => None,
        TarBasedFmt::Tbz2 => Some(CompressionFmt::Bz2),
        TarBasedFmt::Tgz => Some(CompressionFmt::Gz),
        TarBasedFmt::Txz => Some(CompressionFmt::Xz),
        TarBasedFmt::Tzstd => Some(CompressionFmt::Zst),
    };
    let policy = StreamPolicy::default()
        // Some writers fill these 32-byte fields to the end, which GNU tar and
        // bsdtar read fine.
        .allow_header_uname_and_gname_without_terminator(true)
        // The `tar` crate writes large uids, e.g. in some `.crate` files, like
        // GNU tar does. They are not used here anyway.
        .allow_pax_base256_uid_and_gid(true)
        // Nothing reads what follows the end of the archive, and a signature
        // that does not cover it is reported as such.
        .trailing_data_policy(TrailingDataPolicy::Ignore);
    let mut tar =
        TarReader::new(decompress(stream_reader(stream), compression)).with_policy(policy);
    // What the data of every member is read into.
    let mut buffer = Vec::new();

    loop {
        let frame = match tar.next_frame().await {
            Ok(Some(frame)) => frame,
            // GNU tar and Python also end without the end-of-archive marker,
            // or at its first zero block.
            Ok(None)
            | Err(FrameError {
                inner: FrameErrorInner::MissingEndMarker | FrameErrorInner::InvalidEndMarker,
                ..
            }) => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        let (position, kind, stored) = (
            frame.header.position,
            frame.header.kind,
            frame.header.effective_size,
        );
        let path = frame.effective_path()?.to_vec();
        let link = match kind {
            UstarKind::HardLink | UstarKind::SymbolicLink => frame.effective_link_path()?.to_vec(),
            _ => Vec::new(),
        };
        let sparse = match &frame.extensions {
            MemberExtensions::Pax(state) => check_pax_records(state, position)?,
            MemberExtensions::Gnu { .. } => None,
        };
        let mut payload = frame.payload;

        let (path, regions) = match sparse {
            None => (
                path,
                vec![Region {
                    offset: 0,
                    len: stored,
                }],
            ),
            Some(Sparse { real_size, name }) => {
                if !matches!(kind, UstarKind::Regular | UstarKind::Contiguous) {
                    bail!(message!(
                        "at byte {position}: a GNU sparse member that is not a file"
                    ));
                }
                let regions =
                    read_sparse_map(&mut payload, &mut buffer, position, stored, real_size).await?;
                (name.map_or(path, |name| name.to_vec()), regions)
            }
        };

        let to_path = |bytes, field| {
            path_from_bytes(bytes)
                .ok_or_else(|| message!("at byte {position}: the {field} of a member is not UTF-8"))
        };
        let (path, link) = (to_path(path, "path")?, to_path(link, "link target")?);
        let kind = match kind {
            // `Contiguous` is an implementation-defined "high-performance"
            // file.
            UstarKind::Regular | UstarKind::Contiguous => EntryKind::Regular,
            UstarKind::Directory => EntryKind::Directory,
            UstarKind::SymbolicLink => EntryKind::Symlink(&link),
            UstarKind::HardLink => EntryKind::HardLink(&link),
            UstarKind::CharacterDevice | UstarKind::BlockDevice | UstarKind::Fifo => {
                EntryKind::Other
            }
        };

        // Data the visitor leaves is skipped by the next `next_frame()`, not
        // read, so a sparse member's holes are never expanded.
        visitor
            .visit(&mut ArchiveEntry {
                path: &path,
                kind,
                content: &mut Content::new(payload, regions, &mut buffer),
            })
            .await?;
    }
}

/// A data region of a sparse file: where it is in the file, and its length.
#[derive(Clone, Copy, Debug)]
struct Region {
    offset: u64,
    len: u64,
}

/// What the pax records of a member say of it as a GNU sparse file.
struct Sparse {
    real_size: u64,
    name: Option<Arc<[u8]>>,
}

/// Check the pax records of a member, and read the GNU sparse ones.
fn check_pax_records(state: &PaxState<'_>, position: u64) -> Result<Option<Sparse>> {
    let (mut major, mut minor, mut real_size, mut name) = (None, None, None, None);

    for extension in state.extensions() {
        let local = extension.kind == PaxKind::Local;
        for record in extension.records() {
            match record {
                PaxRecord::Vendor {
                    vendor,
                    name: key,
                    value,
                } if &**vendor == "GNU" => {
                    let (true, PaxValue::Value(value)) = (local, value) else {
                        bail!(message!(
                            "at byte {position}: pax record GNU.{key} is global or empty"
                        ));
                    };
                    let field = match &**key {
                        "sparse.major" => &mut major,
                        "sparse.minor" => &mut minor,
                        "sparse.realsize" => &mut real_size,
                        "sparse.name" => &mut name,
                        _ => bail!(message!(
                            "at byte {position}: pax record GNU.{key} is not supported, of GNU sparse files only the pax 1.0 format is"
                        )),
                    };
                    *field = Some(Arc::clone(value));
                }
                // Only `GNU.*` records change how data is read, so others,
                // such as the xattrs bsdtar writes as `LIBARCHIVE.*` and
                // `SCHILY.*`, are ignored, as tar implementations do.
                PaxRecord::Vendor { .. } => {}
                // Tar implementations disagree on which of these wins.
                PaxRecord::Path(_) if name.is_some() => bail!(message!(
                    "at byte {position}: a pax path record follows GNU.sparse.name"
                )),
                PaxRecord::Size(_) if real_size.is_some() => bail!(message!(
                    "at byte {position}: a pax size record follows GNU.sparse.realsize"
                )),
                // Tar implementations disagree on which members these apply to.
                PaxRecord::Path(_) | PaxRecord::LinkPath(_) | PaxRecord::Size(_) if !local => {
                    bail!(message!(
                        "at byte {position}: a global pax header sets a path, link path or size"
                    ))
                }
                _ => {}
            }
        }
    }

    if (&major, &minor, &real_size, &name) == (&None, &None, &None, &None) {
        return Ok(None);
    }
    if major.as_deref() != Some(b"1") || minor.as_deref() != Some(b"0") {
        bail!(message!(
            "at byte {position}: of GNU sparse files only the pax 1.0 format is supported"
        ));
    }
    let Some(real_size) = real_size.as_deref().and_then(parse_decimal) else {
        bail!(message!(
            "at byte {position}: GNU.sparse.realsize is missing or not a decimal number"
        ));
    };
    if name.as_deref().is_some_and(|name| name.contains(&0)) {
        bail!(message!("at byte {position}: GNU.sparse.name holds a NUL"));
    }
    Ok(Some(Sparse { real_size, name }))
}

/// Read the map at the start of the payload, of `stored` bytes, of a pax 1.0
/// sparse file: decimal numbers, a line each, the number of data regions,
/// then the offset and length of each, then NULs to the end of the block. The
/// data regions follow, back to back.
async fn read_sparse_map<R: AsyncRead + Unpin>(
    payload: &mut MemberPayload<'_, R>,
    buffer: &mut Vec<u8>,
    position: u64,
    stored: u64,
    real_size: u64,
) -> Result<Vec<Region>> {
    let invalid = |what| message!("at byte {position}: invalid GNU sparse map: {what}");
    buffer.clear();
    let mut map = SparseMap {
        payload,
        block: buffer,
        start: 0,
        size: 0,
        position,
    };

    let count = map.number().await?.ok_or_else(|| invalid("not a number"))?;
    let mut regions = Vec::new();
    for _ in 0..count {
        let (Some(offset), Some(len)) = (map.number().await?, map.number().await?) else {
            bail!(invalid("not a number"));
        };
        regions.push(Region { offset, len });
    }
    if map.block[map.start..].iter().any(|&byte| byte != 0) {
        bail!(invalid("not padded with NULs"));
    }
    check_regions(&regions, stored - map.size, real_size).map_err(invalid)?;
    Ok(regions)
}

/// The map of a pax 1.0 sparse file, read a block at a time.
struct SparseMap<'p, 'a, 'b, R> {
    payload: &'p mut MemberPayload<'a, R>,
    /// The block read last, read up to `start`.
    block: &'b mut Vec<u8>,
    start: usize,
    /// The bytes of the payload read.
    size: u64,
    /// Where the member is in the archive.
    position: u64,
}

impl<R: AsyncRead + Unpin> SparseMap<'_, '_, '_, R> {
    /// The next number of the map, or `None` if the next line is not a
    /// number.
    async fn number(&mut self) -> Result<Option<u64>> {
        let mut digits = Vec::new();
        loop {
            if self.start == self.block.len() {
                // Bounded like a pax header, which holds the map in the other
                // formats.
                if self.size >= DEFAULT_MAX_PAX_EXTENSION_SIZE {
                    bail!(message!(
                        "at byte {}: invalid GNU sparse map: too long",
                        self.position
                    ));
                }
                if !self.payload.next_chunk(self.block, BLOCK_SIZE).await? {
                    bail!(message!(
                        "at byte {}: invalid GNU sparse map: truncated",
                        self.position
                    ));
                }
                self.size += self.block.len() as u64;
                self.start = 0;
            }
            let byte = self.block[self.start];
            self.start += 1;
            match byte {
                b'\n' => return Ok(parse_decimal(&digits)),
                b'0'..=b'9' if digits.len() < 20 => digits.push(byte),
                _ => return Ok(None),
            }
        }
    }
}

/// Check that the data regions of a sparse file are in order, don't overlap
/// and are the `stored` bytes of data, and that the last one ends at the end
/// of the file, as GNU tar makes the file only as long as it. Every one
/// before the last must fill whole blocks: GNU tar reads each from a new
/// block, others back to back.
fn check_regions(regions: &[Region], stored: u64, real_size: u64) -> Result<(), &'static str> {
    // As GNU tar, Go and Python do.
    if real_size > i64::MAX as u64 {
        return Err("file size larger than the largest signed 64-bit number");
    }
    let (mut end, mut total, mut partial_block) = (0, 0, false);
    for region in regions {
        if region.len > 0 {
            if partial_block {
                return Err("a data region follows one that ends within a block");
            }
            partial_block = region.len % BLOCK_SIZE as u64 != 0;
        }
        if region.offset < end {
            return Err("data regions out of order or overlapping");
        }
        end = region
            .offset
            .checked_add(region.len)
            .filter(|&end| end <= real_size)
            .ok_or("a data region past the end of the file")?;
        // Can't overflow: the regions are within `real_size`, and apart.
        total += region.len;
    }
    if total != stored {
        Err("data regions not the data stored")
    } else if end != real_size {
        Err("the last data region does not end the file")
    } else {
        Ok(())
    }
}

/// `digits` as a decimal number, strictly: without a sign or leading zeros,
/// which no writer puts in a sparse map.
fn parse_decimal(digits: &[u8]) -> Option<u64> {
    let valid = !digits.is_empty()
        && digits.iter().all(u8::is_ascii_digit)
        && (digits[0] != b'0' || digits.len() == 1);
    valid.then(|| std::str::from_utf8(digits).ok()?.parse().ok())?
}

/// The content of a member: its data `regions`, read from its payload back
/// to back, with zeros in the holes between them.
struct Content<'a, 'b, R> {
    payload: MemberPayload<'a, R>,
    regions: std::vec::IntoIter<Region>,
    /// Where the region before ends in the file.
    end: u64,
    /// The zeros left before the data of the current region.
    hole: u64,
    /// The data of the current region left in the payload.
    data: u64,
    /// The data read from the payload last, read up to `start`.
    buffer: &'b mut Vec<u8>,
    start: usize,
}

impl<'a, 'b, R> Content<'a, 'b, R> {
    fn new(payload: MemberPayload<'a, R>, regions: Vec<Region>, buffer: &'b mut Vec<u8>) -> Self {
        buffer.clear();
        Self {
            payload,
            regions: regions.into_iter(),
            end: 0,
            hole: 0,
            data: 0,
            buffer,
            start: 0,
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for Content<'_, '_, R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        out: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        loop {
            if this.start < this.buffer.len() {
                let data = &this.buffer[this.start..];
                let len = data.len().min(out.remaining());
                out.put_slice(&data[..len]);
                this.start += len;
                return Poll::Ready(Ok(()));
            }
            if this.hole > 0 {
                let len = this.hole.min(out.remaining() as u64) as usize;
                out.initialize_unfilled_to(len).fill(0);
                out.advance(len);
                this.hole -= len as u64;
                return Poll::Ready(Ok(()));
            }
            if this.data > 0 {
                // Each region before the last fills whole blocks, so whole
                // blocks of it are read, and only the last can end with the
                // payload: no more than the region is ever read.
                let len = this.data.min(CHUNK) as usize;
                // A read cancelled here keeps what it read, and the buffer,
                // for the next one.
                let read = ready!(pin!(this.payload.next_chunk(this.buffer, len)).poll(cx))
                    .map_err(IntoIo::into_io)?;
                if !read || this.buffer.len() as u64 > this.data {
                    return Poll::Ready(Err(io::Error::other("GNU sparse data region read wrong")));
                }
                this.data -= this.buffer.len() as u64;
                this.start = 0;
                continue;
            }
            let Some(region) = this.regions.next() else {
                return Poll::Ready(Ok(()));
            };
            this.hole = region.offset - this.end;
            this.data = region.len;
            this.end = region.offset + region.len;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::{Path, PathBuf};

    use binstalk_types::errors::{FrameExt, IntoExn};
    use futures_util::{StreamExt, stream};
    use tokio::io::AsyncReadExt;

    use crate::download::{
        ExtractDir, PkgFmt, UnpackLimit, UnpackLimitExceeded,
        test_utils::{chunked, compress, extract},
    };

    /// Pax records: keys and values.
    type Records<'a> = [(&'a str, String)];

    /// The pax records of a pax 1.0 sparse file `sparse` of `real_size`.
    fn records(real_size: u64) -> Vec<(&'static str, String)> {
        vec![
            ("GNU.sparse.major", "1".into()),
            ("GNU.sparse.minor", "0".into()),
            ("GNU.sparse.name", "sparse".into()),
            ("GNU.sparse.realsize", real_size.to_string()),
        ]
    }

    /// A tar of a pax 1.0 sparse member, with the pax `records`, its
    /// sparse `map` and its `data`, then a file `after` holding `hi`.
    fn sparse_member(records: &Records<'_>, map: &str, data: &[u8]) -> Vec<u8> {
        sparse_members(&[(records, map, data)])
    }

    /// A tar of pax 1.0 sparse members, each with its pax records, its
    /// sparse map and its data, then a file `after` holding `hi`.
    fn sparse_members(members: &[(&Records<'_>, &str, &[u8])]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        for (records, map, data) in members {
            builder
                .append_pax_extensions(records.iter().map(|(key, value)| (*key, value.as_bytes())))
                .unwrap();
            let mut payload = map.as_bytes().to_vec();
            payload.resize(payload.len().next_multiple_of(BLOCK_SIZE), 0);
            payload.extend_from_slice(data);
            header.set_size(payload.len() as u64);
            builder
                .append_data(&mut header, "GNUSparseFile.0/sparse", &payload[..])
                .unwrap();
        }
        header.set_size(2);
        builder
            .append_data(&mut header, "after", &b"hi"[..])
            .unwrap();
        builder.into_inner().unwrap()
    }

    /// A tar of a sparse file `sparse` with a 2^60 byte hole, then a file
    /// `after` holding `hi`.
    fn sparse_tar() -> Vec<u8> {
        let hole = 1 << 60;
        sparse_member(
            &records(hole + 512),
            &format!("2\n{hole}\n512\n{}\n0\n", hole + 512),
            &[7; 512],
        )
    }

    /// Collects the members visited, and their content.
    #[derive(Default)]
    struct Members(Vec<(PathBuf, Vec<u8>)>);

    #[async_trait::async_trait]
    impl ArchiveVisitor for Members {
        async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
            let mut content = Vec::new();
            entry.content.read_to_end(&mut content).await.into_exn()?;
            self.0.push((entry.path.to_owned(), content));
            Ok(())
        }
    }

    /// The members of `tar`, and their content.
    async fn read(tar: Vec<u8>) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        let stream = stream::iter([Ok(Bytes::from(tar))]);
        let mut members = Members::default();
        read_tar(stream, TarBasedFmt::Tar, &mut members).await?;
        Ok(members.0)
    }

    /// Collects the paths of the members visited, reading nothing.
    #[derive(Default)]
    struct Paths(Vec<PathBuf>);

    #[async_trait::async_trait]
    impl ArchiveVisitor for Paths {
        async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
            self.0.push(entry.path.to_owned());
            Ok(())
        }
    }

    /// A tar compressed in two streams, one after the other, as `pbzip2`
    /// or `bgzip` write it, then padded with zeros, is read whole.
    #[tokio::test]
    async fn concatenated_compressed_streams_are_read() {
        let tar = sparse_tar();
        let half = tar.len() / BLOCK_SIZE / 2 * BLOCK_SIZE;
        for (fmt, pkg_fmt) in [
            (TarBasedFmt::Tgz, PkgFmt::Tgz),
            (TarBasedFmt::Tbz2, PkgFmt::Tbz2),
            (TarBasedFmt::Txz, PkgFmt::Txz),
            (TarBasedFmt::Tzstd, PkgFmt::Tzstd),
        ] {
            let mut compressed = compress(pkg_fmt, &tar[..half]);
            compressed.extend(compress(pkg_fmt, &tar[half..]));
            compressed.extend([0; 1024]);
            let mut paths = Paths::default();
            read_tar(chunked(compressed), fmt, &mut paths)
                .await
                .unwrap();
            assert_eq!(paths.0, [Path::new("sparse"), Path::new("after")], "{fmt}");
        }
    }

    /// The data a visitor leaves is skipped, not read, so the holes of a
    /// sparse member are never expanded.
    #[tokio::test]
    async fn left_sparse_holes_are_not_read() {
        let stream = stream::iter([Ok(Bytes::from(sparse_tar()))]);
        let mut paths = Paths::default();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            read_tar(stream, TarBasedFmt::Tar, &mut paths),
        )
        .await
        .expect("the hole is not read")
        .unwrap();
        assert_eq!(paths.0, [Path::new("sparse"), Path::new("after")]);
    }

    #[tokio::test]
    async fn sparse_files_are_expanded() {
        let data: Vec<u8> = [[1; 512].as_slice(), &[2; 100]].concat();
        let tar = sparse_member(&records(3000), "3\n512\n512\n2048\n100\n3000\n0\n", &data);

        let expected = [
            [0; 512].as_slice(),
            &[1; 512],
            &[0; 1024],
            &[2; 100],
            &[0; 852],
        ]
        .concat();
        assert_eq!(
            read(tar).await.unwrap(),
            [
                ("sparse".into(), expected),
                ("after".into(), b"hi".to_vec())
            ]
        );
    }

    /// A sparse map longer than a pax extension may be is not read to its
    /// end.
    #[tokio::test]
    async fn sparse_map_too_long_is_rejected() {
        let map = format!("300000\n{}", "0\n0\n".repeat(300_000));
        let err = read(sparse_member(&records(0), &map, &[]))
            .await
            .unwrap_err();
        assert!(format!("{err:?}").contains("too long"), "{err:?}");
    }

    #[tokio::test]
    async fn sparse_files_read_differently_are_rejected() {
        let with = |extra: (&'static str, &str)| {
            let mut records = records(1024);
            records.push((extra.0, extra.1.into()));
            records
        };
        let v01 = {
            let mut records = records(1024);
            records[1].1 = "1".into();
            records[0].1 = "0".into();
            records
        };

        for (records, map, stored) in [
            // A region before the last ends within a block.
            (records(1024), "3\n0\n100\n512\n512\n1024\n0\n", 612),
            // Regions are not all the data.
            (records(1024), "2\n0\n512\n1024\n0\n", 1024),
            (records(1024), "2\n512\n512\n0\n512\n", 1024),
            (records(1024), "1\n0\n512\n", 512),
            (records(1024), "1\n00\n1024\n", 1024),
            (records(1024), "1\n0\n1024\nx", 1024),
            (records(1024), "1\n0\n1024", 1024),
            (records(1 << 63), "1\n0\n1024\n", 1024),
            (v01, "1\n0\n1024\n", 1024),
            (with(("GNU.sparse.size", "1024")), "1\n0\n1024\n", 1024),
            (with(("path", "other")), "1\n0\n1024\n", 1024),
            (with(("size", "1536")), "1\n0\n1024\n", 1024),
            (with(("GNU.sparse.name", "a\0b")), "1\n0\n1024\n", 1024),
        ] {
            let tar = sparse_member(&records, map, &vec![1; stored]);
            read(tar).await.expect_err(map);
        }
    }

    #[tokio::test]
    async fn other_vendors_records_are_ignored() {
        let mut records = records(1024);
        records.push(("LIBARCHIVE.xattr.user.a", "x".into()));
        records.push(("SCHILY.xattr.user.a", "x".into()));
        records.push(("RHT.security.selinux", "x".into()));
        let tar = sparse_member(&records, "1\n0\n1024\n", &[1; 1024]);

        assert_eq!(
            read(tar).await.unwrap()[0],
            ("sparse".into(), vec![1; 1024])
        );
    }

    /// As the `tar` crate writes them in some `.crate` files, and other
    /// readers read them.
    #[tokio::test]
    async fn large_uids_and_odd_end_markers_are_fine() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_size(2);
        header.set_mode(0o644);
        header.set_uid(716_198_813);
        header.set_gid(716_198_813);
        builder.append_data(&mut header, "a", &b"hi"[..]).unwrap();
        let mut tar = builder.into_inner().unwrap();

        assert_eq!(
            read(tar.clone()).await.unwrap(),
            [("a".into(), b"hi".to_vec())]
        );
        tar.truncate(tar.len() - BLOCK_SIZE);
        tar.extend_from_slice(&[1; BLOCK_SIZE]);
        assert_eq!(
            read(tar.clone()).await.unwrap(),
            [("a".into(), b"hi".to_vec())]
        );
        tar.truncate(tar.len() - 2 * BLOCK_SIZE);
        assert_eq!(read(tar).await.unwrap(), [("a".into(), b"hi".to_vec())]);
    }

    /// A sparse file expanded to more than the limit, here with a 2^60
    /// byte hole, stops extraction.
    #[tokio::test(flavor = "multi_thread")]
    async fn sparse_bomb_is_stopped() {
        let tar = sparse_tar();
        let tmp = binstalk_types::TempDir::new().unwrap();
        let dir = ExtractDir::new(tmp.path(), UnpackLimit::new(1 << 20));

        let err = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            extract(chunked(tar), dir, PkgFmt::Tar),
        )
        .await
        .expect("the hole is not read past the limit")
        .unwrap_err();
        assert!(err.contains::<UnpackLimitExceeded>(), "{err:?}");
    }

    /// The files `testdata/gnu-tar-sparse.py` writes, as GNU tar 1.35 stores
    /// them, in the pax 1.0 sparse format.
    #[tokio::test]
    async fn sparse_files_from_gnu_tar() {
        const KIB: u64 = 1024;
        const MIB: u64 = 1024 * KIB;
        let layouts = [
            ("hole-first", MIB + 4 * KIB, vec![(MIB, 4 * KIB)]),
            ("hole-last", MIB, vec![(0, 4 * KIB)]),
            (
                "holes-between",
                MIB + 700,
                vec![(0, 4 * KIB), (64 * KIB, 8 * KIB), (MIB, 700)],
            ),
            ("all-hole", MIB, vec![]),
            (
                "many-regions",
                600 * 8 * KIB,
                (0..600).map(|i| (i * 8 * KIB, 4 * KIB)).collect(),
            ),
            ("no-hole", 3000, vec![(0, 3000)]),
        ];
        let expected: Vec<(PathBuf, Vec<u8>)> = layouts
            .iter()
            .enumerate()
            .map(|(index, (name, size, regions))| {
                let mut file = vec![0; *size as usize];
                for &(offset, len) in regions {
                    for offset in offset..offset + len {
                        file[offset as usize] = ((offset * 31 + index as u64 * 7) % 255 + 1) as u8;
                    }
                }
                (name.into(), file)
            })
            .collect();

        let tgz = include_bytes!("testdata/gnu-tar-sparse.tgz");
        let mut members = Members::default();
        read_tar(chunked(tgz.to_vec()), TarBasedFmt::Tgz, &mut members)
            .await
            .unwrap();
        assert!(members.0 == expected, "not what GNU tar stored");
    }

    /// A xorshift generator, for random but repeatable tests.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % n
        }
    }

    /// The members of `tar`, read by binstall-tar, which binstall read tar
    /// archives with before.
    fn read_with_binstall_tar(tar: &[u8]) -> std::io::Result<Vec<(PathBuf, Vec<u8>)>> {
        use std::io::Read;

        binstall_tar::Archive::new(tar)
            .entries()?
            .map(|entry| {
                let mut entry = entry?;
                let mut content = Vec::new();
                entry.read_to_end(&mut content)?;
                Ok((entry.path()?.into_owned(), content))
            })
            .collect()
    }

    /// Reads the content of each member a random few bytes at a time.
    struct SmallReads(Rng, Vec<(PathBuf, Vec<u8>)>);

    #[async_trait::async_trait]
    impl ArchiveVisitor for SmallReads {
        async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
            let mut content = Vec::new();
            loop {
                let mut buf = vec![0xff; 1 + self.0.below(3000) as usize];
                let n = entry.content.read(&mut buf).await.into_exn()?;
                if n == 0 {
                    break;
                }
                content.extend_from_slice(&buf[..n]);
            }
            self.1.push((entry.path.to_owned(), content));
            Ok(())
        }
    }

    /// Random pax 1.0 sparse files, valid or not, fed in random pieces that
    /// are not all ready at once and read a random few bytes at a time: each
    /// one read here is read the same by binstall-tar, and each valid one is
    /// read here.
    #[tokio::test]
    async fn sparse_files_read_like_binstall_tar() {
        let mut rng = Rng(0x2545_f491_4f6c_dd1d);
        let (mut valid, mut invalid_rejected) = (0, 0);

        for case in 0..1000 {
            let mut maps = Vec::new();
            let mut mutated = false;
            for _ in 0..1 + rng.below(3) {
                // Valid by construction: in order, apart, all but the last
                // whole blocks, the last ending the file.
                let mut regions = Vec::new();
                let mut end = 0;
                for _ in 0..rng.below(100) {
                    let offset =
                        end + rng.below(3) * BLOCK_SIZE as u64 + rng.below(2) * rng.below(700);
                    let len = rng.below(4) * BLOCK_SIZE as u64;
                    regions.push((offset, len));
                    end = offset + len;
                }
                let last = end + rng.below(2) * rng.below(2000);
                let len = rng.below(3) * rng.below(1500);
                regions.push((last, len));
                let mut real_size = last + len;

                // Then, for one in eight, made likely invalid.
                if rng.below(8) == 0 {
                    mutated = true;
                    let i = rng.below(regions.len() as u64) as usize;
                    match rng.below(3) {
                        0 => regions[i].0 = rng.below(real_size + 1),
                        1 => regions[i].1 = rng.below(2000),
                        _ => real_size = rng.below(real_size + 1000),
                    }
                }

                let mut map = format!("{}\n", regions.len());
                for (offset, len) in &regions {
                    map += &format!("{offset}\n{len}\n");
                }
                // binstall-tar reads one block too many after a map that
                // ends its block.
                if map.len() % BLOCK_SIZE == 0 {
                    continue;
                }
                let data: Vec<u8> = (0..regions.iter().map(|(_, len)| len).sum::<u64>())
                    .map(|i| (i % 251 + 1) as u8)
                    .collect();
                maps.push((records(real_size), map, data));
            }
            let members: Vec<_> = maps
                .iter()
                .map(|(records, map, data)| (&records[..], &map[..], &data[..]))
                .collect();
            let tar = sparse_members(&members);

            let chunks: Vec<_> = tar
                .chunks(1 + rng.below(1000) as usize)
                .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
                .collect();
            // Each piece is ready only on the second poll.
            let stream = stream::iter(chunks).then(|chunk| async {
                tokio::task::yield_now().await;
                chunk
            });
            let mut visitor = SmallReads(Rng(rng.0 | 1), Vec::new());
            let ours = read_tar(Box::pin(stream), TarBasedFmt::Tar, &mut visitor)
                .await
                .map(|()| visitor.1);

            match ours {
                Ok(ours) => {
                    let theirs = read_with_binstall_tar(&tar).unwrap();
                    assert!(ours == theirs, "case {case}: {maps:?}");
                    valid += 1;
                }
                Err(err) => {
                    assert!(mutated, "case {case}: {maps:?}: {err:?}");
                    invalid_rejected += 1;
                }
            }
        }
        // Enough of both.
        assert!(
            valid > 500 && invalid_rejected > 150,
            "{valid} {invalid_rejected}"
        );
    }
}
