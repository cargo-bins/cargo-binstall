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
    task::{Context, Poll, ready},
};

use binstalk_types::{
    errors::{IntoIo, Result, bail},
    message,
};
use bytes::{BufMut, Bytes};
use futures_util::Stream;
use tar_framing::{
    FrameError, FrameErrorInner, StreamPolicy, TrailingDataPolicy, UstarKind,
    logical::{MemberExtensions, MemberPayload, TarReader},
};
use tokio::io::{AsyncRead, ReadBuf};

use super::{
    CompressionFmt, TarBasedFmt,
    archive::{ArchiveEntry, ArchiveVisitor, EntryKind, path_from_bytes},
    decompress,
};

mod sparse;
use sparse::{Region, Sparse, check_pax_records, read_sparse_map};

/// How much of a member's data is read at a time.
const CHUNK: usize = 1 << 16;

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
    let mut tar = TarReader::new(decompress(stream, compression)).with_policy(policy);
    // What the data, path and link target of every member are read into.
    let (mut buffer, mut path, mut link) = (Vec::new(), Vec::new(), Vec::new());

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
        // Copied, as they borrow `frame`, which gives up its payload below.
        path.clear();
        path.extend_from_slice(frame.effective_path()?);
        link.clear();
        if matches!(kind, UstarKind::HardLink | UstarKind::SymbolicLink) {
            link.extend_from_slice(frame.effective_link_path()?);
        }
        let sparse = match &frame.extensions {
            MemberExtensions::Pax(state) => check_pax_records(state, position)?,
            MemberExtensions::Gnu { .. } => None,
        };
        let mut payload = frame.payload;

        buffer.clear();
        let (data, regions, start) = match &sparse {
            None => (stored, Vec::new(), 0),
            Some(Sparse { real_size, .. }) => {
                if !matches!(kind, UstarKind::Regular | UstarKind::Contiguous) {
                    bail!(message!(
                        "at byte {position}: a GNU sparse member that is not a file"
                    ));
                }
                let (regions, start) =
                    read_sparse_map(&mut payload, &mut buffer, position, stored, *real_size)
                        .await?;
                (0, regions, start)
            }
        };
        let path = match sparse.as_ref().and_then(|sparse| sparse.name.as_deref()) {
            Some(name) => name,
            None => &path,
        };

        let to_path = |bytes, field| {
            path_from_bytes(bytes)
                .ok_or_else(|| message!("at byte {position}: the {field} of a member is not UTF-8"))
        };
        let (path, link) = (to_path(path, "path")?, to_path(&link, "link target")?);
        let kind = match kind {
            // `Contiguous` is an implementation-defined "high-performance"
            // file.
            UstarKind::Regular | UstarKind::Contiguous => EntryKind::Regular,
            UstarKind::Directory => EntryKind::Directory,
            UstarKind::SymbolicLink => EntryKind::Symlink(link),
            UstarKind::HardLink => EntryKind::HardLink(link),
            UstarKind::CharacterDevice | UstarKind::BlockDevice | UstarKind::Fifo => {
                EntryKind::Other
            }
        };

        // Data the visitor leaves is skipped by the next `next_frame()`, not
        // read, so a sparse member's holes are never expanded.
        visitor
            .visit(&mut ArchiveEntry {
                path,
                kind,
                content: &mut Content::new(payload, data, regions, &mut buffer, start),
            })
            .await?;
    }
}

/// The content of a member. Its data is stored back to back: each of its
/// `regions` says where in the file the next of it goes, and the rest of the
/// file, the holes, is zeros.
struct Content<'a, 'b, R> {
    payload: MemberPayload<'a, R>,
    regions: std::vec::IntoIter<Region>,
    /// Where the region before ends in the file.
    end: u64,
    /// The zeros left before the data of the current region.
    hole: u64,
    /// The data of the current region left.
    data: u64,
    /// The data read from the payload last, read up to `start`.
    buffer: &'b mut Vec<u8>,
    start: usize,
}

impl<'a, 'b, R> Content<'a, 'b, R> {
    fn new(
        payload: MemberPayload<'a, R>,
        data: u64,
        regions: Vec<Region>,
        buffer: &'b mut Vec<u8>,
        start: usize,
    ) -> Self {
        Self {
            payload,
            regions: regions.into_iter(),
            end: 0,
            hole: 0,
            data,
            buffer,
            start,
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
        while this.hole == 0 && this.data == 0 {
            let Some(region) = this.regions.next() else {
                return Poll::Ready(Ok(()));
            };
            this.hole = region.offset - this.end;
            this.data = region.len;
            this.end = region.offset + region.len;
        }

        if this.hole > 0 {
            let len = this.hole.min(out.remaining() as u64) as usize;
            out.put_bytes(0, len);
            this.hole -= len as u64;
            return Poll::Ready(Ok(()));
        }
        // A read cancelled here, which may leave `buffer` empty, keeps what it
        // read, and the buffer, for the next one.
        if this.start >= this.buffer.len() {
            let read = ready!(pin!(this.payload.next_chunk(this.buffer, CHUNK)).poll(cx))
                .map_err(IntoIo::into_io)?;
            if !read {
                return Poll::Ready(Err(io::Error::other("member data truncated")));
            }
            this.start = 0;
        }
        let data = &this.buffer[this.start..];
        let len = (data.len().min(out.remaining()) as u64).min(this.data) as usize;
        out.put_slice(&data[..len]);
        this.start += len;
        this.data -= len as u64;
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use binstalk::fs::NativeFs;

    use std::path::{Path, PathBuf};

    use binstalk_types::errors::{FrameExt, IntoExn};
    use futures_util::{StreamExt, stream};
    use tar_framing::BLOCK_SIZE;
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

    /// A map longer than one read of the data, then data that takes several
    /// more, not ready at once.
    #[tokio::test]
    async fn long_sparse_map_and_data_are_read() {
        const REGIONS: usize = 12_000;
        let map = (0..REGIONS).fold(format!("{REGIONS}\n"), |map, i| {
            map + &format!("{}\n512\n", i * 1024 + 512)
        });
        let data: Vec<u8> = (0..REGIONS * 512).map(|i| (i % 251 + 1) as u8).collect();
        let expected: Vec<u8> = data
            .chunks(512)
            .flat_map(|data| [&[0; 512], data].concat())
            .collect();
        let tar = sparse_member(&records(expected.len() as u64), &map, &data);

        let chunks: Vec<_> = tar
            .chunks(7001)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let stream = stream::iter(chunks).then(|chunk| async {
            tokio::task::yield_now().await;
            chunk
        });
        let mut members = Members::default();
        read_tar(Box::pin(stream), TarBasedFmt::Tar, &mut members)
            .await
            .unwrap();
        assert!(members.0[0].1 == expected, "not what is stored");
    }

    /// A map that ends its block, so with no NULs after it.
    #[tokio::test]
    async fn sparse_map_ending_its_block_is_read() {
        let (count, step) = (48, 7168);
        let map = (0..count).fold(format!("{count}\n"), |map, i| {
            map + &format!("{}\n512\n", i * step)
        });
        assert_eq!(map.len(), BLOCK_SIZE);
        let data: Vec<u8> = (0..count * 512).map(|i| (i % 251 + 1) as u8).collect();
        let mut expected = vec![0; (count - 1) * step + 512];
        for (i, data) in data.chunks(512).enumerate() {
            expected[i * step..][..512].copy_from_slice(data);
        }

        let tar = sparse_member(&records(expected.len() as u64), &map, &data);
        let members = read(tar).await.unwrap();
        assert!(members[0].1 == expected, "not what is stored");
    }

    /// Members a visitor leaves partly read, even in the middle of a read
    /// that is not ready yet, are skipped.
    #[tokio::test]
    async fn members_left_mid_read_are_skipped() {
        struct LeaveEarly(Vec<(PathBuf, Vec<u8>)>);

        #[async_trait::async_trait]
        impl ArchiveVisitor for LeaveEarly {
            async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
                let mut content = Vec::new();
                if entry.path == Path::new("after") {
                    entry.content.read_to_end(&mut content).await.into_exn()?;
                } else {
                    // Read up to a read that is not ready: the data read
                    // along with the map is done by then.
                    let mut buf = [0; 100];
                    while let Poll::Ready(len) =
                        futures_util::poll!(pin!(entry.content.read(&mut buf)))
                    {
                        let len = len.into_exn()?;
                        assert_ne!(len, 0, "read to the end");
                        content.extend_from_slice(&buf[..len]);
                    }
                }
                self.0.push((entry.path.to_owned(), content));
                Ok(())
            }
        }

        let size = 600_000;
        let (records, map, data) = (
            records(size),
            format!("1\n0\n{size}\n"),
            vec![7; size as usize],
        );
        let tar = sparse_members(&[(&records, &map, &data), (&records, &map, &data)]);
        let chunks: Vec<_> = tar
            .chunks(1000)
            .map(|chunk| Ok(Bytes::copy_from_slice(chunk)))
            .collect();
        let stream = stream::iter(chunks).then(|chunk| async {
            tokio::task::yield_now().await;
            chunk
        });
        let mut visitor = LeaveEarly(Vec::new());
        read_tar(Box::pin(stream), TarBasedFmt::Tar, &mut visitor)
            .await
            .unwrap();
        let paths: Vec<_> = visitor.0.iter().map(|(path, _)| path.as_path()).collect();
        assert_eq!(paths, ["sparse", "sparse", "after"].map(Path::new));
        assert!(
            visitor.0[0].1.len() > 200_000,
            "stopped before the data read with the map"
        );
        assert!(
            visitor.0[..2]
                .iter()
                .all(|(_, content)| content.iter().all(|&byte| byte == 7))
                && visitor.0[2].1 == b"hi",
            "not what is stored"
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
        let dir = ExtractDir::new(
            Arc::new(NativeFs::default()),
            tmp.path(),
            UnpackLimit::new(1 << 20),
        );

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
