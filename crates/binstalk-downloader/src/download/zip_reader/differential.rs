//! The zip reader against the `zip` crate, on random archives the `zip`
//! crate writes, and on those archives corrupted: what the reader accepts,
//! the `zip` crate reads the same, though one reads it entry by entry as it
//! streams in and the other from its central directory.

use std::io::{Cursor, Read, Seek, Write};

use binstalk_types::errors::{IntoExn, IntoIo, Result};
use futures_util::TryStreamExt;
use tokio::io::AsyncReadExt;
use zip::{CompressionMethod, ZipArchive, ZipWriter, write::SimpleFileOptions};

use super::{MAX_LINK_TARGET, S_IFLNK, S_IFMT, read_zip};
use crate::download::{
    ArchiveEntry, ArchiveVisitor, EntryKind,
    archive::path_from_bytes,
    test_utils::{Rng, slow_pieces},
};

/// What an entry is, as both readers can say it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Regular,
    Directory,
    Symlink(String),
}

/// An entry: its name, what it is, and its content, or the start of it if
/// the visitor stopped before its end.
type Entry = (String, Kind, Vec<u8>);

/// A random name, unique as the `zip` crate wants it.
fn name(rng: &mut Rng, index: usize) -> String {
    let mut name = String::new();
    for _ in 0..rng.below(3) {
        name.push_str(rng.pick(&["a/", "bin/", "../", "./", "é/", "x y/"]));
    }
    if rng.one_in(8) {
        name.insert(0, '/');
    }
    name + &format!("{}{index}", rng.pick(&["f", "tool-", "ü", ".."]))
}

/// A random zip, written with the `zip` crate: files of every size around
/// the largest symlink target, directories and symlinks, compressed every
/// way. As a stream, with data descriptors, it can't store symlinks, nor
/// stored entries, which only its central directory says the end of.
fn random_zip(rng: &mut Rng) -> Vec<u8> {
    if rng.one_in(3) {
        let mut zip = ZipWriter::new_stream(Vec::new());
        fill(rng, &mut zip, true).unwrap();
        zip.finish().unwrap().into_inner()
    } else {
        let mut zip = ZipWriter::new(Cursor::new(Vec::new()));
        fill(rng, &mut zip, false).unwrap();
        zip.finish().unwrap().into_inner()
    }
}

/// Write random entries to `zip`, written as a `stream` or not.
fn fill<W: Write + Seek>(
    rng: &mut Rng,
    zip: &mut ZipWriter<W>,
    stream: bool,
) -> zip::result::ZipResult<()> {
    let mut methods = vec![
        CompressionMethod::Deflated,
        CompressionMethod::Bzip2,
        CompressionMethod::Zstd,
        CompressionMethod::Xz,
    ];
    if !stream {
        methods.push(CompressionMethod::Stored);
    }
    // `async_zip` refuses an empty archive, which has no binary anyway.
    for index in 0..1 + rng.below(7) as usize {
        let options = SimpleFileOptions::default()
            .compression_method(*rng.pick(&methods))
            .large_file(rng.one_in(4))
            .unix_permissions(*rng.pick(&[0o644, 0o755]));
        let name = name(rng, index);
        match rng.below(6) {
            0 => zip.add_directory(name, options)?,
            1 if !stream => {
                let target = String::from_utf8_lossy(&rng.bytes(60)).into_owned();
                zip.add_symlink(name, target, options)?;
            }
            _ => {
                // Held until the central directory, or not.
                let max = match rng.below(4) {
                    0 => MAX_LINK_TARGET + 2,
                    1 => 3 * MAX_LINK_TARGET,
                    _ => 2000,
                };
                let data = rng.bytes(max);
                zip.start_file(name, options)?;
                zip.write_all(&data)?;
            }
        }
    }
    if rng.one_in(4) {
        // Without the bytes 1 to 8, which `async_zip` refuses in a comment
        // as maybe the records of a zip in it.
        let comment: String = (0..rng.below(40))
            .map(|_| char::from(b' ' + rng.below(95) as u8))
            .collect();
        zip.set_comment(comment)?;
    }
    Ok(())
}

/// Corrupt `zip`: the UTF-8 flag or file type of an entry, its number of
/// entries, a byte of one of its records, or any byte, or its end.
fn corrupt(rng: &mut Rng, zip: &mut Vec<u8>) {
    let records: Vec<_> = zip
        .windows(4)
        .enumerate()
        .filter(|(_, window)| {
            window[..2] == *b"PK"
                && matches!(
                    window[2..],
                    [1, 2] | [3, 4] | [5, 6] | [6, 6] | [6, 7] | [7, 8]
                )
        })
        .map(|(offset, _)| offset)
        .collect();
    if records.is_empty() || rng.one_in(4) {
        match rng.below(3) {
            0 if !zip.is_empty() => {
                let at = rng.below(zip.len() as u64) as usize;
                zip[at] = rng.below(256) as u8;
            }
            1 => zip.truncate(rng.below(zip.len() as u64 + 1) as usize),
            _ => zip.extend_from_slice(&rng.bytes(100)),
        }
        return;
    }

    let record = *rng.pick(&records);
    let (local, central) = ([3, 4], [1, 2]);
    let kind = [zip[record + 2], zip[record + 3]];
    match rng.below(4) {
        // The UTF-8 flag of an entry, in its local header or the central
        // directory.
        0 if kind == local || kind == central => {
            let at = record + if kind == local { 7 } else { 9 };
            if let Some(byte) = zip.get_mut(at) {
                *byte ^= 1 << 3;
            }
        }
        // The file type in the unix mode of an entry.
        1 if kind == central => {
            let file_type: u8 = *rng.pick(&[0o12, 0o10, 0o04, 0o17]);
            if let Some(byte) = zip.get_mut(record + 41) {
                *byte = *byte & 0x0f | file_type << 4;
            }
        }
        // The number of entries, on this disk and in all, in the end record.
        2 if kind == [5, 6] => {
            let delta = *rng.pick(&[1, 255]);
            for at in [record + 8, record + 10] {
                if let Some(byte) = zip.get_mut(at) {
                    *byte = byte.wrapping_add(delta);
                }
            }
        }
        // A byte of the fixed part of a record, or of its name.
        _ => {
            let Some(byte) = zip.get_mut(record + 4 + rng.below(56) as usize) else {
                return;
            };
            *byte = match rng.below(4) {
                0 => byte.wrapping_add(1),
                1 => byte.wrapping_sub(1),
                2 => *rng.pick(&[0, 0xff, b'/', b'.', 8]),
                _ => rng.below(256) as u8,
            };
        }
    }
}

/// The entries of `zip`, as the `zip` crate reads them from its central
/// directory, but those it does not say are named in UTF-8, which the
/// reader skips (the zip crate takes them as UTF-8 if they can be).
fn read_with_zip_crate(zip: &[u8]) -> zip::result::ZipResult<Vec<Entry>> {
    let mut archive = ZipArchive::new(Cursor::new(zip))?;
    let mut entries = Vec::new();
    for index in 0..archive.len() {
        let mut file = archive.by_index(index)?;
        let name = file.name()?.into_owned();
        let flags = file.central_header_start() as usize + 8;
        let utf8 = zip[flags + 1] & 1 << 3 != 0;
        if !utf8 && !file.name_raw().is_ascii() {
            continue;
        }
        let mut content = Vec::new();
        file.read_to_end(&mut content)?;
        // Whatever system wrote it, which `async_zip` doesn't say, while the
        // zip crate and others take none of one from DOS as a symlink. And by
        // the file type bits, as unzip does, not any with the symlink bits
        // set, as the zip crate does.
        let symlink = (file.external_attributes() >> 16) & S_IFMT == S_IFLNK;
        let kind = if file.is_dir() {
            Kind::Directory
        } else if symlink {
            // The reader skips those with a target that can't be a path, on
            // Windows one that is not UTF-8.
            let Some(target) = path_from_bytes(&content) else {
                continue;
            };
            let target = target.to_string_lossy().into_owned();
            content.clear();
            Kind::Symlink(target)
        } else {
            Kind::Regular
        };
        entries.push((name, kind, content));
    }
    Ok(entries)
}

/// Reads a random part of the content of each file, a random few bytes at a
/// time, leaving the rest.
struct Visitor {
    rng: Rng,
    /// Each entry, and how much of it at most was read.
    entries: Vec<(Entry, u64)>,
}

#[async_trait::async_trait]
impl ArchiveVisitor for Visitor {
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
        let kind = match entry.kind {
            EntryKind::Regular => Kind::Regular,
            EntryKind::Directory => Kind::Directory,
            EntryKind::Symlink(target) => Kind::Symlink(target.to_string_lossy().into_owned()),
            other => panic!("{other:?} in a zip"),
        };
        let mut content = Vec::new();
        let limit = match self.rng.below(8) {
            0 => 0,
            1 => self.rng.below(5000),
            _ => u64::MAX,
        };
        if kind == Kind::Regular {
            let mut take = (&mut entry.content).take(limit);
            loop {
                let mut buf = vec![0; 1 + self.rng.below(5000) as usize];
                let n = take.read(&mut buf).await.into_exn()?;
                if n == 0 {
                    break;
                }
                content.extend_from_slice(&buf[..n]);
            }
        }
        let name = entry.path.to_string_lossy().into_owned();
        self.entries.push(((name, kind, content), limit));
        Ok(())
    }
}

/// Read `zip` here, fed in random pieces that are ready only on their second
/// poll.
async fn read_here(rng: &mut Rng, zip: &[u8]) -> Result<Vec<(Entry, u64)>> {
    let stream = slow_pieces(zip, 1 + rng.below(5000) as usize);
    let reader = stream.map_err(IntoIo::into_io).into_async_read();
    let mut visitor = Visitor {
        rng: Rng(rng.0 | 1),
        entries: Vec::new(),
    };
    read_zip(reader, &mut visitor).await?;
    Ok(visitor.entries)
}

/// Each random zip, whole, is read here as the `zip` crate reads it; each
/// corrupted one read here at all is read as the `zip` crate reads it too.
#[tokio::test]
async fn zip_reads_like_the_zip_crate() {
    let mut rng = Rng(0x9e37_79b9_7f4a_7c15);
    let (mut whole, mut corrupted_read, mut corrupted_rejected) = (0, 0, 0);

    for case in 0..1000 {
        let mut zip = random_zip(&mut rng);
        let corrupted = rng.one_in(2);
        if corrupted {
            for _ in 0..1 + rng.below(2) {
                corrupt(&mut rng, &mut zip);
            }
        }

        let theirs = read_with_zip_crate(&zip);
        match read_here(&mut rng, &zip).await {
            // The reader reads one file, whatever disk numbers the archive
            // has, while the zip crate refuses any but the first.
            Ok(_)
                if theirs
                    .as_ref()
                    .is_err_and(|err| err.to_string().contains("Multi-disk")) => {}
            Ok(mut ours) => {
                let mut theirs = theirs.unwrap_or_else(|err| {
                    panic!("case {case}: read here, but not by the zip crate: {err}")
                });
                // In no particular order.
                ours.sort_by(|(a, _), (b, _)| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
                theirs.sort_by(|a, b| (&a.0, &a.1).cmp(&(&b.0, &b.1)));
                let names = |entries: Vec<&Entry>| -> Vec<_> {
                    entries
                        .into_iter()
                        .map(|(name, kind, _)| (name.clone(), kind.clone()))
                        .collect()
                };
                assert_eq!(
                    names(ours.iter().map(|(entry, _)| entry).collect()),
                    names(theirs.iter().collect()),
                    "case {case}: entries read"
                );
                for ((ours, limit), mut theirs) in ours.into_iter().zip(theirs) {
                    theirs.2.truncate(limit.min(usize::MAX as u64) as usize);
                    assert!(
                        ours.2 == theirs.2,
                        "case {case}: {:?} is {} bytes here, {} in the zip crate",
                        ours.0,
                        ours.2.len(),
                        theirs.2.len(),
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
        whole > 400 && corrupted_read > 30 && corrupted_rejected > 300,
        "{whole} {corrupted_read} {corrupted_rejected}"
    );
}
