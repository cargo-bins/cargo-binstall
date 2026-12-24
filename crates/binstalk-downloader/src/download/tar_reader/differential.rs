//! The tar reader against the `tar` crate, on random archives with every way
//! tar has of naming a member, and on those archives corrupted: what the
//! reader accepts, the `tar` crate reads the same.

use std::{io::Read, path::Path};

use binstalk_types::errors::{IntoExn, Result};
use tar::EntryType;
use tar_framing::BLOCK_SIZE;
use tokio::io::AsyncReadExt;

use super::{CHUNK, read_tar};
use crate::download::{
    PkgFmt, TarBasedFmt,
    archive::{ArchiveEntry, ArchiveVisitor, EntryKind},
    test_utils::{Rng, compress, slow_pieces},
};

/// What a member is, as both readers can say it.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Kind {
    Regular,
    Directory,
    Symlink(String),
    HardLink(String),
    Other,
}

/// A member: its path, what it is, and its content, or the start of it if the
/// visitor stopped before its end. Paths are strings, as `Path`s that differ
/// only in `.` or a trailing `/` are equal.
type Member = (String, Kind, Vec<u8>);

/// A random name, sometimes long enough to need a GNU or pax record or the
/// ustar prefix.
fn name(rng: &mut Rng) -> String {
    let mut name = String::new();
    for i in 0..1 + rng.below(3) {
        if i > 0 {
            name.push('/');
        }
        let part = *rng.pick(&["a", "b", "bin", "..", ".", "é", "x y"]);
        name.push_str(part);
        if rng.one_in(6) {
            // Up to 150 bytes, so past the 100 of the name field.
            for _ in 0..rng.below(150) {
                name.push(char::from(b'a' + rng.below(26) as u8));
            }
        }
    }
    if rng.one_in(8) {
        name.insert(0, '/');
    }
    name
}

/// `name` split into the ustar prefix and name fields, if they hold it.
fn ustar_split(name: &[u8]) -> Option<(&[u8], &[u8])> {
    if name.len() <= 100 {
        return Some((b"", name));
    }
    // The last slash leaving at most 100 bytes after it.
    let i = (name.len() - 101..name.len()).find(|&i| name[i] == b'/')?;
    (i <= 155).then(|| (&name[..i], &name[i + 1..]))
}

/// A header block, with `name` in the name field, or in the ustar prefix
/// and name fields of a pax archive, or its first 100 bytes in a `gnu` one.
fn header(typeflag: u8, name: &[u8], link: &[u8], size: usize, gnu: bool) -> [u8; BLOCK_SIZE] {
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
fn push(tar: &mut Vec<u8>, header: [u8; BLOCK_SIZE], data: &[u8]) {
    tar.extend_from_slice(&header);
    tar.extend_from_slice(data);
    tar.resize(tar.len().next_multiple_of(BLOCK_SIZE), 0);
}

/// Pax records, each `<length> <key>=<value>\n`.
fn pax(records: &[(&str, &[u8])]) -> Vec<u8> {
    let mut data = Vec::new();
    for (key, value) in records {
        let tail = 3 + key.len() + value.len();
        let mut len = tail + 1;
        while len != tail + len.to_string().len() {
            len = tail + len.to_string().len();
        }
        data.extend_from_slice(format!("{len} {key}=").as_bytes());
        data.extend_from_slice(value);
        data.push(b'\n');
    }
    data
}

/// Append a member, its path and link target in the header if it holds
/// them, or in GNU long name records in a `gnu` archive, or in pax records,
/// at random too, in a pax one.
fn append(
    tar: &mut Vec<u8>,
    rng: &mut Rng,
    gnu: bool,
    typeflag: u8,
    path: &[u8],
    link: &[u8],
    data: &[u8],
) {
    let (mut path, mut link) = (path, link);
    let mut records: Vec<(&str, &[u8])> = Vec::new();
    if !gnu && (ustar_split(path).is_none() || rng.one_in(3)) {
        records.push(("path", path));
        path = b"in-pax";
    }
    if !gnu && (link.len() > 100 || !link.is_empty() && rng.one_in(3)) {
        records.push(("linkpath", link));
        link = b"in-pax";
    }
    if !gnu && rng.one_in(8) {
        records.push(("comment", b"x"));
    }
    if !gnu && rng.one_in(8) {
        records.push(("SCHILY.xattr.user.x", b"1"));
    }
    // The size in the header is only a fallback for the one in the records.
    let size = data.len().to_string();
    let mut header_size = data.len();
    if !gnu && !data.is_empty() && rng.one_in(6) {
        records.push(("size", size.as_bytes()));
        header_size = rng.below(3) as usize * BLOCK_SIZE;
    }
    if !records.is_empty() {
        let records = pax(&records);
        push(
            tar,
            header(b'x', b"PaxHeaders/x", b"", records.len(), false),
            &records,
        );
    }
    for (long, typeflag) in [(link, b'K'), (path, b'L')] {
        if gnu && long.len() > 100 {
            let mut name = long.to_vec();
            name.push(0);
            push(
                tar,
                header(typeflag, b"././@LongLink", b"", name.len(), true),
                &name,
            );
        }
    }
    push(tar, header(typeflag, path, link, header_size, gnu), data);
}

/// A random tar, GNU or pax: members of every kind, named every way, with
/// random content.
fn random_tar(rng: &mut Rng) -> Vec<u8> {
    let mut tar = Vec::new();
    // Tar readers disagree on archives mixing the two, so they are refused.
    let gnu = rng.one_in(2);
    for _ in 0..rng.below(8) {
        let path = name(rng);
        let link = name(rng);
        let (path, link) = (path.as_bytes(), link.as_bytes());
        match rng.below(8) {
            0 | 1 => {
                let typeflag = *rng.pick(b"00\0");
                // Now and then more than is read at a time.
                let max = if rng.one_in(40) {
                    3 * CHUNK as u64
                } else {
                    1200
                };
                let data = rng.bytes(max);
                append(&mut tar, rng, gnu, typeflag, path, b"", &data);
            }
            2 => {
                let data = rng.bytes(600);
                append(&mut tar, rng, gnu, b'7', path, b"", &data);
            }
            3 => append(&mut tar, rng, gnu, b'5', path, b"", &[]),
            4 => append(&mut tar, rng, gnu, b'2', path, link, &[]),
            5 => append(&mut tar, rng, gnu, b'1', path, link, &[]),
            6 => {
                let typeflag = *rng.pick(b"346");
                append(&mut tar, rng, gnu, typeflag, path, b"", &[]);
            }
            _ if gnu => (),
            _ => {
                // A global header of records that change nothing.
                let comment: Vec<_> = (0..rng.below(40))
                    .map(|_| b'a' + rng.below(26) as u8)
                    .collect();
                let records = pax(&[("comment", &comment)]);
                push(
                    &mut tar,
                    header(b'g', b"pax_global_header", b"", records.len(), false),
                    &records,
                );
            }
        }
    }
    // With the end-of-archive marker, only half of it, or none.
    tar.resize(tar.len() + rng.below(3) as usize * BLOCK_SIZE, 0);
    tar
}

/// The offsets of the headers of `tar`, up to its first zero block.
fn headers(tar: &[u8]) -> Vec<usize> {
    let mut offsets = Vec::new();
    let mut offset = 0;
    while let Some(block) = tar.get(offset..offset + BLOCK_SIZE) {
        if block.iter().all(|&byte| byte == 0) {
            break;
        }
        offsets.push(offset);
        offset += BLOCK_SIZE + (size(block) as usize).next_multiple_of(BLOCK_SIZE);
    }
    offsets
}

/// The size in a header, if it is an octal number, else 0.
fn size(header: &[u8]) -> u64 {
    std::str::from_utf8(&header[124..135])
        .ok()
        .and_then(|size| u64::from_str_radix(size.trim_matches(['\0', ' ']), 8).ok())
        .unwrap_or(0)
}

/// Set the checksum of the header at `offset` to fit it.
fn fix_checksum(tar: &mut [u8], offset: usize) {
    let header = &mut tar[offset..offset + BLOCK_SIZE];
    header[148..156].fill(b' ');
    let sum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
}

/// Corrupt `tar`: a field of a header, most of the time keeping its
/// checksum right, or any byte, or its end.
fn corrupt(rng: &mut Rng, tar: &mut Vec<u8>) {
    let offsets = headers(tar);
    if offsets.is_empty() || rng.one_in(4) {
        match rng.below(3) {
            0 if !tar.is_empty() => {
                let at = rng.below(tar.len() as u64) as usize;
                tar[at] = rng.below(256) as u8;
            }
            1 => {
                let mut len = rng.below(tar.len() as u64 + 1) as usize;
                if rng.one_in(2) {
                    // Between blocks, not to end in the middle of one.
                    len = len / BLOCK_SIZE * BLOCK_SIZE;
                }
                tar.truncate(len);
            }
            _ => tar.extend_from_slice(&rng.bytes(2 * BLOCK_SIZE as u64)),
        }
        return;
    }

    let offset = *rng.pick(&offsets);
    let header = &mut tar[offset..offset + BLOCK_SIZE];
    match rng.below(9) {
        // The typeflag, often of a pax header made global.
        0 if header[156] == b'x' && rng.one_in(2) => header[156] = b'g',
        0 => header[156] = *rng.pick(b"\x000123456789xgLKSVMDN "),
        // The size, a few blocks off, or not a number.
        1 => {
            let size = (size(header) + rng.below(4) * BLOCK_SIZE as u64)
                .saturating_sub(rng.below(4) * BLOCK_SIZE as u64)
                + rng.below(3);
            let field = match rng.below(4) {
                0 => format!("{size:o}"),
                1 => format!("{size:011o} "),
                2 => format!(" {size:o}\0"),
                _ => "8x".into(),
            };
            header[124..136].fill(0);
            header[124..124 + field.len().min(12)]
                .copy_from_slice(&field.as_bytes()[..field.len().min(12)]);
        }
        // The name, the link name or the prefix: cut, or made to end in a
        // slash, or another name.
        2..=4 => {
            let range = rng.pick(&[0..100, 157..257, 345..500]).clone();
            let field = &mut header[range];
            match rng.below(3) {
                0 => field[rng.below(field.len() as u64) as usize] = 0,
                1 => {
                    let end = field
                        .iter()
                        .position(|&byte| byte == 0)
                        .unwrap_or(field.len());
                    field[end.min(field.len() - 1)] = b'/';
                }
                _ => {
                    let name = name(rng);
                    field.fill(0);
                    let len = name.len().min(field.len());
                    field[..len].copy_from_slice(&name.as_bytes()[..len]);
                }
            }
        }
        // The magic and version: ustar, GNU or none.
        5 => {
            let magic: [u8; 8] = *rng.pick(&[*b"ustar\x0000", *b"ustar  \0", [0; 8]]);
            header[257..265].copy_from_slice(&magic);
        }
        // A byte of the data after the header: a pax record or a GNU long
        // name, often.
        6 => {
            if let Some(byte) = tar.get_mut(offset + BLOCK_SIZE + rng.below(64) as usize) {
                *byte = *rng.pick(b"0123456789 =\0/apthlinksize.");
            }
        }
        // Any byte of the header.
        _ => header[rng.below(BLOCK_SIZE as u64) as usize] = rng.below(256) as u8,
    }
    if !rng.one_in(5) {
        fix_checksum(tar, offset);
    }
}

/// The members of `tar`, as the `tar` crate reads them, until the first
/// error, if any.
fn read_with_tar_crate(tar: &[u8]) -> (Vec<Member>, Option<std::io::Error>) {
    let mut members = Vec::new();
    let mut archive = tar::Archive::new(tar);
    let entries = match archive.entries() {
        Ok(entries) => entries,
        Err(err) => return (members, Some(err)),
    };
    for entry in entries {
        let member = (|| {
            let mut entry = entry?;
            // The tar crate keeps all but one of the NULs that pad a GNU long
            // name record, which GNU tar and Python end the name at.
            let to_path = |bytes: &[u8]| {
                let name = String::from_utf8_lossy(bytes);
                name.trim_end_matches('\0').to_owned()
            };
            let path = to_path(&entry.path_bytes());
            let link = || to_path(&entry.link_name_bytes().unwrap_or_default());
            let kind = match entry.header().entry_type() {
                EntryType::Regular | EntryType::Continuous => Kind::Regular,
                EntryType::Directory => Kind::Directory,
                EntryType::Symlink => Kind::Symlink(link()),
                EntryType::Link => Kind::HardLink(link()),
                EntryType::Char | EntryType::Block | EntryType::Fifo => Kind::Other,
                // Not a member: what it says applies to the ones after.
                EntryType::XGlobalHeader => return Ok(None),
                other => {
                    return Err(std::io::Error::other(format!("member of type {other:?}")));
                }
            };
            let mut content = Vec::new();
            if kind == Kind::Regular {
                entry.read_to_end(&mut content)?;
            }
            Ok(Some((path, kind, content)))
        })();
        match member {
            Ok(Some(member)) => members.push(member),
            Ok(None) => (),
            Err(err) => return (members, Some(err)),
        }
    }
    (members, None)
}

/// Reads a random part of the content of each regular member, a random few
/// bytes at a time, leaving the rest.
struct Visitor {
    rng: Rng,
    /// Each member, and how much of it at most was read.
    members: Vec<(Member, u64)>,
}

#[async_trait::async_trait]
impl ArchiveVisitor for Visitor {
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
        let to_buf = |path: &Path| path.to_string_lossy().into_owned();
        let kind = match entry.kind {
            EntryKind::Regular => Kind::Regular,
            EntryKind::Directory => Kind::Directory,
            EntryKind::Symlink(target) => Kind::Symlink(to_buf(target)),
            EntryKind::HardLink(target) => Kind::HardLink(to_buf(target)),
            _ => Kind::Other,
        };
        let mut content = Vec::new();
        let limit = match self.rng.below(8) {
            0 => 0,
            1 => self.rng.below(700),
            _ => u64::MAX,
        };
        if kind == Kind::Regular {
            let mut take = (&mut entry.content).take(limit);
            loop {
                let mut buf = vec![0; 1 + self.rng.below(700) as usize];
                let n = take.read(&mut buf).await.into_exn()?;
                if n == 0 {
                    break;
                }
                content.extend_from_slice(&buf[..n]);
            }
        }
        self.members
            .push(((to_buf(entry.path), kind, content), limit));
        Ok(())
    }
}

/// Read `tar` here, plain most of the time, or compressed, fed in random
/// pieces that are ready only on their second poll.
async fn read_here(rng: &mut Rng, tar: &[u8]) -> Result<Vec<(Member, u64)>> {
    let (fmt, data) = match rng.below(8) {
        0 => (TarBasedFmt::Tgz, compress(PkgFmt::Tgz, tar)),
        1 => (TarBasedFmt::Tzstd, compress(PkgFmt::Tzstd, tar)),
        2 => (TarBasedFmt::Txz, compress(PkgFmt::Txz, tar)),
        3 => (TarBasedFmt::Tbz2, compress(PkgFmt::Tbz2, tar)),
        _ => (TarBasedFmt::Tar, tar.to_vec()),
    };
    let stream = slow_pieces(&data, 1 + rng.below(2000) as usize);
    let mut visitor = Visitor {
        rng: Rng(rng.0 | 1),
        members: Vec::new(),
    };
    read_tar(stream, fmt, &mut visitor).await?;
    Ok(visitor.members)
}

/// Each random tar, whole, is read here as the `tar` crate reads it; each
/// corrupted one read here at all is read as the `tar` crate reads it too.
#[tokio::test]
async fn tar_reads_like_the_tar_crate() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut whole, mut corrupted_read, mut corrupted_rejected) = (0, 0, 0);

    for case in 0..3000 {
        let mut tar = random_tar(&mut rng);
        let corrupted = rng.one_in(2);
        if corrupted {
            for _ in 0..1 + rng.below(2) {
                corrupt(&mut rng, &mut tar);
            }
        }

        let (theirs, their_err) = read_with_tar_crate(&tar);
        match read_here(&mut rng, &tar).await {
            // A pax record may hold a newline, which the tar crate takes for
            // the end of the record, unlike GNU tar and Python.
            Ok(ours)
                if ours.iter().any(|((path, kind, _), _)| {
                    let link = match kind {
                        Kind::Symlink(link) | Kind::HardLink(link) => link,
                        _ => "",
                    };
                    path.contains('\n') || link.contains('\n')
                }) => {}
            Ok(ours) => {
                assert!(their_err.is_none(), "case {case}: {their_err:?}");
                assert_eq!(ours.len(), theirs.len(), "case {case}: members read");
                for (i, ((ours, limit), mut theirs)) in ours.into_iter().zip(theirs).enumerate() {
                    theirs.2.truncate(limit.min(usize::MAX as u64) as usize);
                    let short = |(path, kind, content): &Member| {
                        format!("{path:?} {kind:?}, {} bytes", content.len())
                    };
                    assert!(
                        ours == theirs,
                        "case {case}: member {i} read here as {}\nbut by the tar crate as {}",
                        short(&ours),
                        short(&theirs),
                    );
                }
                if corrupted {
                    corrupted_read += 1;
                } else {
                    whole += 1;
                }
            }
            Err(err) => {
                assert!(corrupted, "case {case}: {err:?}");
                corrupted_rejected += 1;
            }
        }
    }
    // Enough of each.
    assert!(
        whole > 1000 && corrupted_read > 300 && corrupted_rejected > 300,
        "{whole} {corrupted_read} {corrupted_rejected}"
    );
}
