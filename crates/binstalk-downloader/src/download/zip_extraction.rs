//! Streaming zip extraction, backed by Astral's hardened fork of `async_zip`.
//!
//! Entries are extracted from their local file headers while the archive is
//! still being downloaded. Once the central directory is reached, every entry
//! is reconciled against it, the way uv does since CVE-2025-54368: names,
//! compression method, CRC32 and sizes must agree, every local file header must have a central
//! directory entry and vice versa, the entry count must match, and nothing may
//! follow the archive (`async_zip` also rejects zip-in-comment and a central
//! directory not bound to the end record). Any disagreement is an error, and
//! the caller drops what was extracted.
//!
//! Since zip implementations disagree on which of two entries with the same
//! name wins, such archives are rejected too.
//!
//! Symlinks are only known from the central directory (unix mode). Entries
//! small enough to be one are held in memory until then; longer ones are
//! extracted as they arrive, and an archive turning one of those into a
//! symlink is rejected.
//!
//! Entries that are not extracted, such as ones named outside the extraction
//! dir, are still read to check them, up to [`MAX_SKIPPED`] bytes in all.
//!
//! The archive is parsed and decompressed in async code as it is downloaded,
//! and written by an [`AsyncFs`] on a blocking thread.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    pin::Pin,
    task::{Context, Poll},
};

use async_zip::{
    base::read::{
        cd::{CentralDirectoryReader, Entry},
        stream::ZipFileReader,
    },
    error::ZipError,
};
use binstalk_types::{
    errors::{Error, Exn, IntoExn, Result, ResultExt, bail, from_io},
    message,
};
use futures_util::io::{AsyncBufRead, AsyncRead, AsyncReadExt, Cursor};
use tracing::warn;

use super::{
    TooManyFiles,
    async_fs::AsyncFs,
    extract_fs::{EntryName, ExtractDir, ExtractFs},
};

const MAX_LINK_TARGET: u64 = 1 << 12; // 4 KiB

/// How much of the small entries may be held in memory until the central
/// directory is reached, so that a small archive of many entries that each
/// decompress to [`MAX_LINK_TARGET`] cannot exhaust memory.
/// That is still more than [`ExtractDir::MAX_FILES`](super::ExtractDir::MAX_FILES)
/// entries of that size.
const MAX_PENDING: usize = if cfg!(test) {
    1 << 16 // 64 KiB
} else {
    1 << 26 // 64 MiB
};

/// How much the entries that are not extracted may decompress to in all. They
/// are only read to get past them, their content is never needed.
const MAX_SKIPPED: u64 = if cfg!(test) {
    1 << 16 // 64 KiB
} else {
    1 << 31 // 2 GiB
};

const S_IFMT: u32 = 0o170_000;
const S_IFLNK: u32 = 0o120_000;

/// Where the streaming pass put a local entry.
enum Output {
    /// Skipped, or a directory.
    Nothing,
    /// Extracted as a regular file.
    Written,
    /// Held until the central directory tells whether it is a symlink.
    Pending(EntryName, Vec<u8>),
}

/// What the streaming pass computed for one local file header.
struct LocalEntry {
    name: Vec<u8>,
    compression: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    output: Output,
}

/// Reads an entry, counting the bytes read, and ending after one byte more
/// than `limit`.
struct Counted<R> {
    reader: R,
    read: u64,
    limit: u64,
}

impl<R: AsyncRead + Unpin> AsyncRead for Counted<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let left = self.limit.saturating_add(1) - self.read;
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = std::task::ready!(Pin::new(&mut self.reader).poll_read(cx, &mut buf[..len]))?;
        self.read += n as u64;
        Poll::Ready(Ok(n))
    }
}

/// An error of `async_zip`, with an error of the download it read from
/// recovered.
fn zip_error(err: ZipError) -> Error {
    match err {
        ZipError::UpstreamReadError(err) => from_io(err),
        err => Exn::new(err).into(),
    }
}

/// Extract the zip archive `reader` streams into `fs`.
pub(super) async fn do_extract_zip<F: ExtractFs + Send + 'static>(
    mut reader: impl AsyncBufRead + Unpin,
    fs: &mut AsyncFs<F>,
) -> Result<()> {
    let (mut locals, cd_offset) = extract_local_entries(&mut reader, fs).await?;

    let mut num_entries = 0;
    let mut deferred = Vec::new();
    let mut cd = CentralDirectoryReader::new(&mut reader, cd_offset);
    loop {
        match cd.next().await.map_err(zip_error)? {
            Entry::CentralDirectoryEntry(entry) => {
                num_entries += 1;
                let cd_name = entry.filename().as_bytes();

                let Some(local) = locals.remove(&entry.file_offset()) else {
                    bail!(message!(
                        "zip central directory entry {} has no local file header",
                        String::from_utf8_lossy(cd_name)
                    ));
                };
                let name = String::from_utf8_lossy(&local.name);
                if cd_name != local.name.as_slice() {
                    bail!(message!(
                        "zip entry is {name} in its local file header but {} in the central directory",
                        String::from_utf8_lossy(cd_name)
                    ));
                }
                for (what, in_cd, in_local) in [
                    (
                        "compression method",
                        entry.compression_method().into(),
                        local.compression.into(),
                    ),
                    ("CRC32", entry.crc32().into(), local.crc32.into()),
                    ("size", entry.uncompressed_size(), local.uncompressed_size),
                    (
                        "compressed size",
                        entry.compressed_size(),
                        local.compressed_size,
                    ),
                ] {
                    if in_cd != in_local {
                        bail!(message!(
                            "zip entry {name}: {what} is {in_cd} in the central directory but {in_local} in the entry"
                        ));
                    }
                }

                let is_symlink = entry
                    .unix_permissions()
                    .is_some_and(|mode| mode & S_IFMT == S_IFLNK);
                match local.output {
                    Output::Written if is_symlink => {
                        bail!(message!("zip symlink {name} has a target that is too long"))
                    }
                    Output::Pending(name, data) => deferred.push((name, data, is_symlink)),
                    Output::Nothing | Output::Written => (),
                }
            }
            Entry::EndOfCentralDirectoryRecord {
                record, extensible, ..
            } => {
                if extensible {
                    bail!(message!(
                        "zip64 end of central directory record with extensible data"
                    ));
                }
                if record.num_entries() != num_entries {
                    bail!(message!(
                        "zip end record lists {} entries but the central directory has {num_entries}",
                        record.num_entries()
                    ));
                }
                break;
            }
        }
    }

    if let Some(local) = locals.values().next() {
        bail!(message!(
            "zip local file header {} has no central directory entry",
            String::from_utf8_lossy(&local.name)
        ));
    }

    // The archive is valid, now extract what had to wait for it.
    for (name, data, is_symlink) in deferred {
        if !is_symlink {
            fs.write_file(name, Cursor::new(data)).await?;
        } else if let Some(target) = path_from_bytes(data) {
            if let Some(target) = name.resolve(&target) {
                fs.symlink(name, target).await?;
            }
        } else {
            warn!(
                "Skip zip symlink {} with invalid target",
                name.as_path().display()
            );
        }
    }

    Ok(())
}

/// Extract every entry from its local file header, verifying its CRC32 and
/// sizes against the header or its data descriptor.
///
/// Returns the entries by offset, and the offset of the central directory.
async fn extract_local_entries<R: AsyncBufRead + Unpin, F: ExtractFs + Send + 'static>(
    reader: &mut R,
    fs: &mut AsyncFs<F>,
) -> Result<(HashMap<u64, LocalEntry>, u64)> {
    let mut locals = HashMap::new();
    let mut names = HashSet::new();
    let mut pending = 0;
    let mut skipped = 0;
    let mut files = 0;

    let mut zip = ZipFileReader::new(reader);
    let cd_offset = loop {
        // Reaching the central directory consumes the reader, so keep where
        // it starts.
        let offset = zip.offset();
        let next = zip.next_with_entry().await;
        let unsupported = matches!(
            next,
            Err(ZipError::CompressionNotSupported(_) | ZipError::FeatureNotSupported(_))
        );
        let next = next.map_err(zip_error).or_raise_else(|| {
            if unsupported {
                message!("the zip entry at offset {offset} uses a format not supported yet")
            } else {
                message!("cannot read the zip entry at offset {offset}")
            }
        })?;

        let Some(mut entry) = next else {
            break offset;
        };

        let header = entry.reader().entry();
        let file_offset = header.file_offset();
        let raw_name = header.filename().as_bytes().to_vec();
        let compression = header.compression().into();
        let header_crc32 = header.crc32();
        let header_size = header.uncompressed_size();
        let header_compressed_size = header.compressed_size();
        let data_descriptor = header.data_descriptor();
        let name = match header.filename().as_str() {
            Ok(name) => EntryName::new(Path::new(name)).map(|n| (n, name.ends_with('/'))),
            Err(_) => {
                warn!(
                    "Skip zip entry {} with a non-UTF-8 name, report to packager please",
                    String::from_utf8_lossy(&raw_name)
                );
                None
            }
        };
        // What the entry may decompress to before it is known to be wrong.
        let limit = if data_descriptor {
            u64::MAX
        } else {
            header_size
        };

        let mut content = Counted {
            reader: entry.reader_mut(),
            read: 0,
            limit,
        };
        let output = match name {
            None => {
                content.limit = limit.min(MAX_SKIPPED - skipped);
                futures_util::io::copy(&mut content, &mut futures_util::io::sink())
                    .await
                    .into_exn()?;
                if content.read > content.limit && content.limit < limit {
                    bail!(message!(
                        "zip entries that are not extracted decompress to more than {MAX_SKIPPED} bytes, at {}",
                        String::from_utf8_lossy(&raw_name)
                    ));
                }
                skipped += content.read;
                Output::Nothing
            }
            Some((name, true)) => {
                if content.read(&mut [0]).await.into_exn()? != 0 {
                    bail!(message!(
                        "zip directory {} has content",
                        name.as_path().display()
                    ));
                }
                fs.create_dir(name).await?;
                Output::Nothing
            }
            Some((name, false)) => {
                // Checked here already, so that an archive of too many
                // entries fails before they are all held.
                files += 1;
                if files > ExtractDir::MAX_FILES.get() {
                    bail!(TooManyFiles {
                        limit: ExtractDir::MAX_FILES.get(),
                    });
                }
                if !names.insert(name.clone()) {
                    bail!(message!(
                        "zip archive has two entries named {}",
                        name.as_path().display()
                    ));
                }

                let mut head = Vec::with_capacity(MAX_LINK_TARGET as usize + 1);
                (&mut content)
                    .take(MAX_LINK_TARGET + 1)
                    .read_to_end(&mut head)
                    .await
                    .into_exn()?;
                if head.len() as u64 <= MAX_LINK_TARGET {
                    head.shrink_to_fit();
                    pending += head.capacity() + name.as_path().as_os_str().len();
                    if pending > MAX_PENDING {
                        bail!(message!(
                            "zip archive has more small entries than can be held until its central directory"
                        ));
                    }
                    Output::Pending(name, head)
                } else {
                    fs.write_file(name, Cursor::new(head).chain(&mut content))
                        .await?;
                    Output::Written
                }
            }
        };

        let size = content.read;
        if size > limit {
            bail!(message!(
                "zip entry {} is larger than its local file header says",
                String::from_utf8_lossy(&raw_name)
            ));
        }
        let reader = entry.reader_mut();
        let compressed_size = reader.bytes_read();
        let crc32 = reader.compute_hash();

        let (descriptor, next) = entry.skip().await.map_err(zip_error)?;
        zip = next;

        let name = String::from_utf8_lossy(&raw_name);
        let expected = match (data_descriptor, descriptor) {
            (false, None) => (header_crc32, header_size, header_compressed_size),
            (true, Some(descriptor)) => {
                // With a data descriptor, the local header usually has zeros.
                let agrees = |header: u64, actual: u64| header == 0 || header == actual;
                if !agrees(header_crc32.into(), crc32.into())
                    || !agrees(header_size, size)
                    || !agrees(header_compressed_size, compressed_size)
                {
                    bail!(message!(
                        "zip entry {name}: local file header disagrees with its data descriptor"
                    ));
                }
                (
                    descriptor.crc,
                    descriptor.uncompressed_size,
                    descriptor.compressed_size,
                )
            }
            _ => bail!(message!(
                "zip entry {name}: data descriptor flag disagrees with the archive"
            )),
        };
        for (what, want, actual) in [
            ("CRC32", expected.0.into(), crc32.into()),
            ("size", expected.1, size),
            ("compressed size", expected.2, compressed_size),
        ] {
            if want != actual {
                bail!(message!(
                    "zip entry {name}: {what} should be {want}, is {actual}"
                ));
            }
        }

        let local = LocalEntry {
            name: raw_name,
            compression,
            crc32,
            compressed_size,
            uncompressed_size: size,
            output,
        };
        if locals.insert(file_offset, local).is_some() {
            bail!(message!(
                "zip archive has two local file headers at {file_offset}"
            ));
        }
    };

    Ok((locals, cd_offset))
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    Some(OsString::from_vec(bytes).into())
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use binstalk_types::TempDir;

    use super::*;
    use crate::download::{
        ExtractedFiles, UnpackLimit,
        extract_fs::{
            ExtractDir,
            mem::{MemFs, Node},
        },
    };

    const MODE_FILE: u32 = 0o100_644;
    const MODE_DIR: u32 = 0o040_755;
    const MODE_SYMLINK: u32 = 0o120_777;

    struct TestEntry {
        name: Vec<u8>,
        mode: u32,
        data: Vec<u8>,
        /// Overrides the CRC32 recorded in both headers.
        crc: Option<u32>,
        /// Overrides the name in the local file header.
        local_name: Option<Vec<u8>>,
        /// Leaves the entry out of the central directory.
        hidden: bool,
    }

    impl TestEntry {
        fn file(name: &str, data: &[u8]) -> Self {
            Self {
                name: name.into(),
                mode: MODE_FILE,
                data: data.to_vec(),
                crc: None,
                local_name: None,
                hidden: false,
            }
        }

        fn dir(name: &str) -> Self {
            Self {
                name: format!("{}/", name.trim_end_matches('/')).into(),
                mode: MODE_DIR,
                data: Vec::new(),
                crc: None,
                local_name: None,
                hidden: false,
            }
        }

        /// A zip symlink entry stores the link target as its content.
        fn symlink(name: &str, target: impl AsRef<[u8]>) -> Self {
            Self {
                name: name.into(),
                mode: MODE_SYMLINK,
                data: target.as_ref().to_vec(),
                crc: None,
                local_name: None,
                hidden: false,
            }
        }
    }

    /// Hand-rolled, STORE-only zip writer so the tests need no extra dependency
    /// and can produce entries that real archivers refuse to create.
    fn build_zip(entries: &[TestEntry]) -> Vec<u8> {
        const DOS_DATE: u16 = (1 << 5) | 1; // 1980-01-01
        const UTF8_FLAG: u16 = 1 << 11;

        let mut out = Vec::new();
        let mut central = Vec::new();

        for e in entries {
            let offset = u32::try_from(out.len()).unwrap();
            let mut crc = flate2::Crc::new();
            crc.update(&e.data);
            let crc = e.crc.unwrap_or(crc.sum());
            let size = u32::try_from(e.data.len()).unwrap();
            let name_len = u16::try_from(e.name.len()).unwrap();
            let local_name = e.local_name.as_ref().unwrap_or(&e.name);
            let local_name_len = u16::try_from(local_name.len()).unwrap();

            // Local file header
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend(20u16.to_le_bytes()); // version needed
            out.extend(UTF8_FLAG.to_le_bytes());
            out.extend(0u16.to_le_bytes()); // method: stored
            out.extend(0u16.to_le_bytes()); // time
            out.extend(DOS_DATE.to_le_bytes());
            out.extend(crc.to_le_bytes());
            out.extend(size.to_le_bytes()); // compressed size
            out.extend(size.to_le_bytes()); // uncompressed size
            out.extend(local_name_len.to_le_bytes());
            out.extend(0u16.to_le_bytes()); // extra len
            out.extend(local_name);
            out.extend(&e.data);

            if e.hidden {
                continue;
            }

            // Central directory header
            central.extend(0x0201_4b50u32.to_le_bytes());
            central.extend(((3u16 << 8) | 20).to_le_bytes()); // made by: Unix
            central.extend(20u16.to_le_bytes()); // version needed
            central.extend(UTF8_FLAG.to_le_bytes());
            central.extend(0u16.to_le_bytes()); // method: stored
            central.extend(0u16.to_le_bytes()); // time
            central.extend(DOS_DATE.to_le_bytes());
            central.extend(crc.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend(name_len.to_le_bytes());
            central.extend(0u16.to_le_bytes()); // extra len
            central.extend(0u16.to_le_bytes()); // comment len
            central.extend(0u16.to_le_bytes()); // disk number
            central.extend(0u16.to_le_bytes()); // internal attrs
            central.extend((e.mode << 16).to_le_bytes()); // external attrs: unix mode
            central.extend(offset.to_le_bytes());
            central.extend(&e.name);
        }

        let cd_offset = u32::try_from(out.len()).unwrap();
        let cd_size = u32::try_from(central.len()).unwrap();
        let count = u16::try_from(entries.iter().filter(|e| !e.hidden).count()).unwrap();
        out.extend(central);

        // End of central directory
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    /// Extract `zip` to `fs` the way it is downloaded, in small chunks.
    fn extract_to<F: ExtractFs + Send + 'static>(zip: &[u8], fs: F) -> Result<F> {
        let chunks: Vec<_> = zip
            .chunks(1000)
            .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
            .collect();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(super::super::extract_zip(
                futures_util::stream::iter(chunks),
                fs,
            ))
    }

    /// `<root>/out` is the extraction dir; anything else under `<root>` means
    /// the extraction escaped.
    struct Sandbox {
        root: TempDir,
    }

    impl Sandbox {
        fn new() -> Self {
            Self {
                root: TempDir::new().unwrap(),
            }
        }

        fn out(&self) -> PathBuf {
            self.root.path().join("out")
        }

        fn extract(&self, entries: &[TestEntry]) -> Result<ExtractedFiles> {
            self.extract_raw(&build_zip(entries))
        }

        fn extract_raw(&self, zip: &[u8]) -> Result<ExtractedFiles> {
            let out = self.out();
            fs::create_dir_all(&out).unwrap();
            let dir = ExtractDir::new(&out, UnpackLimit::DEFAULT);
            Ok(extract_to(zip, dir)?.into_extracted_files())
        }

        fn assert_out_is_empty(&self) {
            assert!(
                fs::read_dir(self.out()).unwrap().next().is_none(),
                "whatever a rejected archive wrote must be cleaned up"
            );
        }

        fn assert_root_contains_only(&self, expected: &[&str]) {
            let mut names: Vec<String> = fs::read_dir(self.root.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();

            let mut expected = expected.to_vec();
            expected.sort();

            assert_eq!(
                names, expected,
                "nothing may be created outside the extraction dir"
            );
        }
    }

    fn read(files: &ExtractedFiles, name: &str) -> Vec<u8> {
        fs::read(files.stored_file(Path::new(name)).unwrap().path()).unwrap()
    }

    #[test]
    fn extracts_regular_files_and_dirs() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::dir("d"),
                TestEntry::file("d/a.txt", b"a"),
                TestEntry::file("b.txt", b"b"),
            ])
            .unwrap();

        assert_eq!(read(&files, "d/a.txt"), b"a");
        assert_eq!(read(&files, "b.txt"), b"b");
        assert!(files.get_dir(Path::new("d")).is_some());
    }

    #[test]
    fn entries_escaping_the_extraction_dir_are_skipped() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("../escape1.txt", b"x"),
                TestEntry::file("a/../../escape2.txt", b"x"),
                TestEntry::file("/escape/rooted.txt", b"x"),
                TestEntry::file("ok.txt", b"ok"),
            ])
            .unwrap();

        sb.assert_root_contains_only(&["out"]);
        assert_eq!(read(&files, "ok.txt"), b"ok");
        assert!(!files.has_file(Path::new("escape1.txt")));
        assert!(!files.has_file(Path::new("escape2.txt")));
        // Skipped like in tar, rather than made relative.
        assert!(!files.has_file(Path::new("escape/rooted.txt")));
    }

    #[test]
    fn dots_in_a_file_name_are_fine() {
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("foo..bar", b"x")]).unwrap();

        assert_eq!(read(&files, "foo..bar"), b"x");
    }

    #[test]
    fn dotdot_inside_entry_name_is_resolved() {
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("a/../b.txt", b"b")]).unwrap();

        sb.assert_root_contains_only(&["out"]);
        assert_eq!(read(&files, "b.txt"), b"b");
    }

    #[test]
    fn duplicate_entries_are_an_error() {
        // Parsers disagree on which of the two wins.
        for entries in [
            [TestEntry::file("x", b"1"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::file("a/../x", b"2")],
            [TestEntry::symlink("x", "t"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::symlink("x", "t")],
        ] {
            let sb = Sandbox::new();
            assert!(sb.extract(&entries).is_err());
            sb.assert_out_is_empty();
        }
    }

    // Parser differentials (CVE-2025-54368 class): archives that zip
    // implementations disagree on must be rejected rather than extracted.

    #[test]
    fn prepended_data_is_rejected() {
        // rc-zip used to silently re-base the central directory here, while
        // parsers trusting the recorded offset see something else.
        let mut zip = b"garbage".to_vec();
        zip.extend(build_zip(&[TestEntry::file("a.txt", b"a")]));

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn trailing_data_is_rejected() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        zip.extend(b"PK\x05\x06 trailing");

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn trailing_nul_padding_is_allowed() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        zip.extend([0; 16]);

        let sb = Sandbox::new();
        let files = sb.extract_raw(&zip).unwrap();
        assert_eq!(read(&files, "a.txt"), b"a");
    }

    #[test]
    fn appended_zip_is_rejected() {
        // A second archive concatenated after the first: some tools see
        // the first one, others the last one.
        let mut zip = build_zip(&[TestEntry::file("benign.txt", b"a")]);
        zip.extend(build_zip(&[TestEntry::file("evil.txt", b"b")]));

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_root_contains_only(&["out"]);
        sb.assert_out_is_empty();
    }

    #[test]
    fn crc_mismatch_is_rejected() {
        let mut entry = TestEntry::file("a.txt", b"a");
        entry.crc = Some(0xdead_beef);
        assert!(Sandbox::new().extract(&[entry]).is_err());
    }

    #[test]
    fn zero_crc_is_still_checked() {
        // rc-zip skipped the check when the declared CRC32 was 0.
        let mut entry = TestEntry::file("a.txt", b"a");
        entry.crc = Some(0);
        assert!(Sandbox::new().extract(&[entry]).is_err());
    }

    #[test]
    fn local_entry_missing_from_central_directory_is_rejected() {
        // Streaming parsers see it, central-directory parsers don't.
        let mut hidden = TestEntry::file("hidden.txt", b"evil");
        hidden.hidden = true;

        let sb = Sandbox::new();
        assert!(
            sb.extract(&[TestEntry::file("a.txt", b"a"), hidden])
                .is_err()
        );
        sb.assert_out_is_empty();
    }

    #[test]
    fn local_header_name_mismatch_is_rejected() {
        let mut entry = TestEntry::file("benign.txt", b"a");
        entry.local_name = Some(b"evil.txt".to_vec());

        let sb = Sandbox::new();
        assert!(sb.extract(&[entry]).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn entries_are_passed_on_as_named() {
        let zip = build_zip(&[
            TestEntry::dir("d"),
            TestEntry::file("d/a", b"a"),
            TestEntry::symlink("l", "d/a"),
            TestEntry::file("../x", b"x"),
        ]);

        let mem = extract_to(&zip, MemFs::default()).unwrap();

        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [
                // Names leading outside are dropped.
                ("d".into(), Node::Dir),
                ("d/a".into(), Node::File(b"a".to_vec())),
                ("l".into(), Node::Symlink("d/a".into())),
            ]
        );
    }

    #[test]
    fn symlinks_are_followed_inside_the_package() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("pkg-1.0/bin/foo-1.0", b"binary"),
                TestEntry::symlink("pkg-1.0/bin/foo", "foo-1.0"),
                TestEntry::symlink("pkg", "pkg-1.0/"),
                TestEntry::symlink("dangling", "missing"),
            ])
            .unwrap();

        assert_eq!(read(&files, "pkg/bin/foo"), b"binary");
        assert!(files.get_dir(Path::new("pkg/bin")).is_some());
        assert!(!files.has_file(Path::new("dangling")));
        // Only the file is on disk.
        assert_eq!(fs::read_dir(sb.out()).unwrap().count(), 1);
    }

    #[test]
    fn symlinks_leading_outside_lead_nowhere() {
        let sb = Sandbox::new();
        let victim = sb.root.path().join("victim");
        fs::write(&victim, b"original").unwrap();

        let files = sb
            .extract(&[
                TestEntry::symlink("abs", victim.to_str().unwrap()),
                TestEntry::symlink("up", "../victim"),
                TestEntry::symlink("a/u", ".."),
                TestEntry::symlink("a/l", "u/../victim"),
                TestEntry::symlink("loop", "loop"),
            ])
            .unwrap();

        for name in ["abs", "up", "a/l", "a/u/victim", "loop"] {
            assert!(!files.has_file(Path::new(name)), "{name}");
        }
        assert_eq!(fs::read(&victim).unwrap(), b"original");
    }

    #[test]
    fn invalid_targets_are_skipped_without_failing_extraction() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("ok.txt", b"ok"),
                TestEntry::symlink("empty", b""),
            ])
            .unwrap();

        assert!(files.get_dir(Path::new("empty")).is_none());
        assert_eq!(read(&files, "ok.txt"), b"ok");
    }

    #[test]
    fn large_files_are_streamed() {
        let data: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("big", &data)]).unwrap();

        assert_eq!(read(&files, "big"), data);
    }

    #[test]
    fn symlink_with_too_long_a_target_is_an_error() {
        // Its content was already streamed to disk as a file by the time
        // the central directory says it is a symlink.
        for len in [MAX_LINK_TARGET as usize + 1, 10_000] {
            let sb = Sandbox::new();
            assert!(
                sb.extract(&[TestEntry::symlink("l", vec![b'a'; len])])
                    .is_err()
            );
            sb.assert_out_is_empty();
        }
    }

    /// The error of extracting `zip`, with its causes.
    fn extract_err(sb: &Sandbox, zip: &[u8]) -> String {
        use binstalk_types::errors::FrameExt;

        let err = sb.extract_raw(zip).unwrap_err();
        sb.assert_out_is_empty();
        err.display_chain().to_string()
    }

    /// The offset of `field` in the first header with `signature`.
    fn field_offset(zip: &[u8], signature: &[u8; 4], field: usize) -> usize {
        zip.windows(4).position(|w| w == signature).unwrap() + field
    }

    #[test]
    fn compression_method_mismatch_is_rejected() {
        // Parsers going by the central directory would read other bytes.
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        let at = field_offset(&zip, b"PK\x01\x02", 10);
        zip[at..at + 2].copy_from_slice(&8u16.to_le_bytes()); // deflate

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("compression method is 8 in the central directory but 0"),
            "{err}"
        );
    }

    #[test]
    fn unsupported_formats_say_so() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        let at = field_offset(&zip, b"PK\x03\x04", 8);
        zip[at..at + 2].copy_from_slice(&14u16.to_le_bytes()); // LZMA

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("zip entry at offset 0 uses a format not supported yet"),
            "{err}"
        );
    }

    #[test]
    fn too_many_files_fail_while_streaming() {
        use binstalk_types::errors::FrameExt;

        let entries: Vec<_> = (0..=ExtractDir::MAX_FILES.get())
            .map(|n| TestEntry::file(&n.to_string(), b""))
            .collect();
        let mut zip = build_zip(&entries);
        // Cut off before the central directory: the limit is hit first.
        zip.truncate(field_offset(&zip, b"PK\x01\x02", 0));

        let err = Sandbox::new().extract_raw(&zip).unwrap_err();
        assert!(
            matches!(err.find::<TooManyFiles>(), Some(TooManyFiles { limit }) if *limit == ExtractDir::MAX_FILES.get()),
            "{err:?}"
        );
    }

    #[test]
    fn entry_larger_than_its_local_header_says_is_rejected() {
        let mut zip = build_zip(&[TestEntry::file("big", &[0; 100_000])]);
        let at = field_offset(&zip, b"PK\x03\x04", 22);
        zip[at..at + 4].copy_from_slice(&10u32.to_le_bytes());

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("zip entry big is larger than its local file header says"),
            "{err}"
        );
    }

    #[test]
    fn entries_not_extracted_are_bounded_too() {
        let data = vec![0; MAX_SKIPPED as usize / 2];
        let sb = Sandbox::new();

        let files = sb
            .extract(&[
                TestEntry::file("../a", &data),
                TestEntry::file("../b", &data),
                TestEntry::file("ok", b"ok"),
            ])
            .unwrap();
        assert_eq!(read(&files, "ok"), b"ok");

        let zip = build_zip(&[
            TestEntry::file("../a", &data),
            TestEntry::file("../b", &data),
            TestEntry::file("../c", b"x"),
        ]);
        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("zip entries that are not extracted decompress to more than"),
            "{err}"
        );
    }

    #[test]
    fn small_entries_held_in_memory_are_bounded() {
        let data = [0; MAX_LINK_TARGET as usize];
        let entries: Vec<_> = (0..MAX_PENDING / data.len() + 1)
            .map(|n| TestEntry::file(&n.to_string(), &data))
            .collect();

        let sb = Sandbox::new();
        assert!(sb.extract(&entries).is_err());
        sb.assert_out_is_empty();

        // Just under the limit is fine.
        let files = sb.extract(&entries[..entries.len() - 2]).unwrap();
        assert_eq!(read(&files, "0"), data);
    }

    #[test]
    fn errors_of_the_fs_and_the_download_are_kept() {
        use binstalk_types::errors::FrameExt;

        use crate::download::UnpackLimitExceeded;

        let zip = build_zip(&[TestEntry::file("big", &[0; 100_000])]);

        let sb = Sandbox::new();
        let dir = ExtractDir::new(&sb.out(), UnpackLimit::new(50_000));
        let err = extract_to(&zip, dir).unwrap_err();
        assert!(err.contains::<UnpackLimitExceeded>(), "{err:?}");

        // The download fails halfway through the file.
        let chunks = [
            Ok(bytes::Bytes::copy_from_slice(&zip[..50_000])),
            Err(Exn::new(message!("connection reset")).into()),
        ];
        let err = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(super::super::extract_zip(
                futures_util::stream::iter(chunks),
                MemFs::default(),
            ))
            .unwrap_err();
        assert!(
            err.display_chain().to_string().contains("connection reset"),
            "{err:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_target_is_supported() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let target = [0xff, b'x'];
        let zip = build_zip(&[TestEntry::symlink("l", target)]);

        let mem = extract_to(&zip, MemFs::default()).unwrap();

        assert_eq!(
            mem.0[Path::new("l")],
            Node::Symlink(OsStr::from_bytes(&target).into())
        );
    }
}
