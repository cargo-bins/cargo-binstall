//! Read a tar archive as it streams in, with `tar-framing`, the layer of
//! Astral's `tar-codec` that frames the members. `tar-codec` itself does not
//! give the pax records, which describe GNU sparse files, so members are
//! decoded here instead, with the checks of `tar-codec` that matter here.
//!
//! A GNU sparse file is expanded, its holes read as zeros, in the pax 1.0
//! format, the only one release archives have (bsdtar on macOS writes it).
//! The others, old GNU `S` members and pax 0.x, are rejected, and so is a
//! sparse map that tar implementations read differently.

use std::{io, path::PathBuf, pin::Pin, sync::Arc};

use async_compression::tokio::bufread;
use binstalk_types::{
    errors::{IntoIo, Result, bail},
    message,
};
use bytes::Bytes;
use futures_util::{Stream, stream};
use tar_framing::{
    BLOCK_SIZE, DEFAULT_MAX_PAX_EXTENSION_SIZE, FrameError, FrameErrorInner, PaxKind, PaxRecord,
    PaxState, PaxValue, StreamPolicy, TrailingDataPolicy, UstarKind,
    logical::{self, MemberExtensions, MemberPayload},
};
use tokio::io::AsyncRead;
use tokio_util::io::StreamReader;

use super::{
    TarBasedFmt,
    archive::{ArchiveEntry, ArchiveVisitor, EntryKind, path_from_bytes},
};
use crate::utils::stream_reader;

/// How much of a member's data is read at a time, whole blocks.
const CHUNK: u64 = 1 << 16;
const _: () = assert!(CHUNK.is_multiple_of(BLOCK_SIZE as u64));

type Decoder<'r> = Pin<Box<dyn AsyncRead + Send + 'r>>;
type Content<'a> = StreamReader<Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send + 'a>>, Bytes>;

/// Read the `fmt` archive `stream` holds, handing each member to `visitor`.
pub(super) async fn read_tar<S>(
    stream: S,
    fmt: TarBasedFmt,
    visitor: &mut dyn ArchiveVisitor,
) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Send,
{
    let mut tar = TarReader::new(stream, fmt);

    // Data of a member the visitor leaves is skipped by the next
    // `next_member()`, not read, so a sparse member's holes are never
    // expanded.
    while let Some(Member {
        path,
        kind,
        link,
        mut content,
    }) = tar.next_member().await?
    {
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
        visitor
            .visit(&mut ArchiveEntry {
                path: &path,
                kind,
                content: &mut content,
            })
            .await?;
    }

    Ok(())
}

/// A tar archive, read as it is downloaded.
struct TarReader<'r>(logical::TarReader<Decoder<'r>>);

/// One member of a tar archive.
struct Member<'a> {
    /// Its name in the archive, not normalized.
    path: PathBuf,
    kind: UstarKind,
    /// What a symlink or hard link points to, empty for other members.
    link: PathBuf,
    /// Its content, holes included.
    content: Content<'a>,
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

impl<'r> TarReader<'r> {
    /// Decompress `stream`, a `fmt` archive, and read it as a tar archive.
    fn new<S>(stream: S, fmt: TarBasedFmt) -> Self
    where
        S: Stream<Item = Result<Bytes>> + Send + 'r,
    {
        use TarBasedFmt::*;

        let reader = stream_reader(stream);
        let decoder: Decoder<'r> = match fmt {
            Tar => Box::pin(reader),
            Tbz2 => Box::pin(bufread::BzDecoder::new(reader)),
            Tgz => Box::pin(bufread::GzipDecoder::new(reader)),
            Txz => Box::pin(bufread::XzDecoder::new(reader)),
            Tzstd => Box::pin(bufread::ZstdDecoder::new(reader)),
        };
        let policy = StreamPolicy::default()
            // Some writers fill these 32-byte fields to the end, which GNU
            // tar and bsdtar read fine.
            .allow_header_uname_and_gname_without_terminator(true)
            // The `tar` crate writes large uids, e.g. in some `.crate` files,
            // like GNU tar does. They are not used here anyway.
            .allow_pax_base256_uid_and_gid(true)
            // Nothing reads what follows the end of the archive, and a
            // signature that does not cover it is reported as such.
            .trailing_data_policy(TrailingDataPolicy::Ignore);
        Self(logical::TarReader::new(decoder).with_policy(policy))
    }

    /// The next member, once what is left of the one before is read.
    async fn next_member(&mut self) -> Result<Option<Member<'_>>> {
        let frame = match self.0.next_frame().await {
            Ok(Some(frame)) => frame,
            // GNU tar and Python also end without the end-of-archive marker,
            // or at its first zero block.
            Ok(None)
            | Err(FrameError {
                inner: FrameErrorInner::MissingEndMarker | FrameErrorInner::InvalidEndMarker,
                ..
            }) => return Ok(None),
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
                let regions = read_sparse_map(&mut payload, position, stored, real_size).await?;
                (name.map_or(path, |name| name.to_vec()), regions)
            }
        };

        let to_path = |bytes, field| {
            path_from_bytes(bytes)
                .ok_or_else(|| message!("at byte {position}: the {field} of a member is not UTF-8"))
        };
        Ok(Some(Member {
            path: to_path(path, "path")?,
            kind,
            link: to_path(link, "link target")?,
            content: StreamReader::new(Box::pin(content(payload, regions))),
        }))
    }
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
    position: u64,
    stored: u64,
    real_size: u64,
) -> Result<Vec<Region>> {
    let invalid = |what| message!("at byte {position}: invalid GNU sparse map: {what}");
    // The number of regions, then their offsets and lengths, all read.
    let read = |numbers: &[u64]| {
        numbers
            .first()
            .and_then(|count| count.checked_mul(2)?.checked_add(1))
            == Some(numbers.len() as u64)
    };

    let (mut numbers, mut digits, mut block, mut map_size) =
        (Vec::new(), Vec::new(), Vec::new(), 0);
    while !read(&numbers) {
        // Bounded like a pax header, which holds the map in the other formats.
        if map_size >= DEFAULT_MAX_PAX_EXTENSION_SIZE {
            bail!(invalid("too long"));
        }
        if !payload.next_chunk(&mut block, BLOCK_SIZE).await? {
            bail!(invalid("truncated"));
        }
        map_size += block.len() as u64;
        for &byte in &block {
            match byte {
                0 if read(&numbers) => {}
                _ if read(&numbers) => bail!(invalid("not padded with NULs")),
                b'0'..=b'9' if digits.len() < 20 => digits.push(byte),
                b'\n' => {
                    numbers.push(parse_decimal(&digits).ok_or_else(|| invalid("not a number"))?);
                    digits.clear();
                }
                _ => bail!(invalid("not a number")),
            }
        }
    }

    let regions: Vec<_> = numbers[1..]
        .as_chunks()
        .0
        .iter()
        .map(|&[offset, len]| Region { offset, len })
        .collect();
    check_regions(&regions, stored - map_size, real_size).map_err(invalid)?;
    Ok(regions)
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

/// The content of a member, `regions` of data, read from `payload` back to
/// back, with zeros in between.
fn content<'a, R: AsyncRead + Unpin + Send + 'a>(
    payload: MemberPayload<'a, R>,
    regions: Vec<Region>,
) -> impl Stream<Item = io::Result<Bytes>> + Send + 'a {
    struct State<'a, R> {
        payload: MemberPayload<'a, R>,
        regions: std::vec::IntoIter<Region>,
        end: u64,
        hole: u64,
        data: u64,
        zeros: Bytes,
    }

    let state = State {
        payload,
        regions: regions.into_iter(),
        end: 0,
        hole: 0,
        data: 0,
        zeros: Bytes::new(),
    };
    stream::try_unfold(state, |mut state| async move {
        loop {
            if state.hole > 0 {
                let len = state.hole.min(CHUNK);
                state.hole -= len;
                if state.zeros.is_empty() {
                    state.zeros = vec![0; CHUNK as usize].into();
                }
                let zeros = state.zeros.slice(..len as usize);
                return Ok(Some((zeros, state)));
            }
            if state.data > 0 {
                // Each region before the last fills whole blocks, so whole
                // blocks of it are read, and only the last can end with the
                // payload: no more than the region is ever read.
                let target = state.data.min(CHUNK) as usize;
                let mut chunk = Vec::with_capacity(target);
                if !state
                    .payload
                    .next_chunk(&mut chunk, target)
                    .await
                    .map_err(IntoIo::into_io)?
                    || chunk.len() as u64 > state.data
                {
                    return Err(io::Error::other("GNU sparse data region read wrong"));
                }
                state.data -= chunk.len() as u64;
                return Ok(Some((Bytes::from(chunk), state)));
            }
            let Some(region) = state.regions.next() else {
                return Ok(None);
            };
            state.hole = region.offset - state.end;
            state.data = region.len;
            state.end = region.offset + region.len;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::path::Path;

    use binstalk_types::errors::{FrameExt, IntoExn};
    use futures_util::stream;
    use tokio::io::AsyncReadExt;

    use crate::download::{
        ExtractDir, PkgFmt, UnpackLimit, UnpackLimitExceeded,
        test_utils::{chunked, extract},
    };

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
    fn sparse_member(records: &[(&str, String)], map: &str, data: &[u8]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        builder
            .append_pax_extensions(records.iter().map(|(key, value)| (*key, value.as_bytes())))
            .unwrap();
        let mut payload = map.as_bytes().to_vec();
        payload.resize(payload.len().next_multiple_of(BLOCK_SIZE), 0);
        payload.extend_from_slice(data);
        for (name, data) in [("GNUSparseFile.0/sparse", &payload[..]), ("after", b"hi")] {
            let mut header = tar::Header::new_ustar();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            builder.append_data(&mut header, name, data).unwrap();
        }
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
}
