//! Read a zip archive as it streams in, backed by Astral's hardened fork of
//! `async_zip`, rejecting the archives that zip implementations read
//! differently (CVE-2025-54368), the way uv does.
//!
//! Every entry is read from its local file header, and checked against its
//! data descriptor. Once the central directory is reached, every entry is
//! checked against it: names (also those a Unicode path extra field
//! replaces) and whether they are UTF-8, compression method, CRC32 and sizes
//! must agree, every local file header must have a central directory entry
//! and vice versa, the entry count must match, and nothing may follow the
//! archive (`async_zip` also rejects zip-in-comment and a central directory
//! not bound to the end record). Any disagreement is an error, and so are two
//! entries with the same name, as implementations disagree on which one wins.
//!
//! Symlinks are only known from the central directory (unix mode), so
//! entries small enough to be one are held in memory until then, and visited
//! once the archive is known to be valid. Larger ones are visited as they
//! arrive, as regular files, and an archive turning one of those into a
//! symlink is rejected.
//!
//! What the visitor does not read of an entry is read here, to check it, like
//! the tar reader does.

use std::{
    collections::{HashMap, HashSet},
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll, ready},
};

use async_zip::{
    ZipString,
    base::read::{
        cd::{CentralDirectoryReader, Entry},
        stream::ZipFileReader,
    },
    error::ZipError,
};
use binstalk_types::{
    errors::{Error, Exn, IntoExn, Result, bail, from_io},
    message,
};
use compact_str::CompactString;
use futures_util::io::{AsyncBufRead, AsyncRead, AsyncReadExt, Cursor, copy, sink};
use tokio_util::compat::FuturesAsyncReadCompatExt;
use tracing::warn;

use super::{
    TooManyFiles,
    archive::{ArchiveEntry, ArchiveVisitor, EntryKind, path_from_bytes},
    extract_fs::{EntryName, ExtractDir},
};

/// The longest symlink target, `PATH_MAX` on Linux (it is 1024 on macOS).
pub(super) const MAX_LINK_TARGET: u64 = 1 << 12; // 4 KiB

/// About how much memory the entries kept until the central directory may
/// take, held contents included, so that a small archive of many entries
/// cannot exhaust it.
pub(super) const MAX_HELD: usize = if cfg!(test) {
    1 << 21 // 2 MiB, more than ExtractDir::MAX_FILES empty files take
} else {
    1 << 26 // 64 MiB
};

const S_IFMT: u32 = 0o170_000;
const S_IFLNK: u32 = 0o120_000;

/// The decompressed content of an entry as it arrives, ending after one byte
/// more than `limit`, which [`read_zip`] then rejects.
struct Content<R> {
    inner: R,
    read: u64,
    limit: u64,
}

impl<R: AsyncRead + Unpin> AsyncRead for Content<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        // Decompressing what is already downloaded never waits, so give the
        // other tasks a turn now and then.
        let coop = ready!(tokio::task::coop::poll_proceed(cx));
        let left = self.limit.saturating_add(1) - self.read;
        let len = buf.len().min(usize::try_from(left).unwrap_or(usize::MAX));
        let n = ready!(Pin::new(&mut self.inner).poll_read(cx, &mut buf[..len]))?;
        coop.made_progress();
        self.read += n as u64;
        Poll::Ready(Ok(n))
    }
}

/// The name in the header itself, which a Unicode path extra field may
/// replace.
fn header_name(name: &ZipString) -> &[u8] {
    name.alternative().unwrap_or(name.as_bytes())
}

/// The name `raw_name` of an entry as a path, if it is UTF-8 by the
/// archive's own account.
fn utf8_path<'a>(raw_name: &[u8], name: Option<&'a str>) -> Option<&'a Path> {
    if name.is_none() {
        warn!(
            "Skip zip entry {} with a non-UTF-8 name, report to packager please",
            String::from_utf8_lossy(raw_name)
        );
    }
    name.map(Path::new)
}

/// An entry held until the central directory.
struct Held {
    name: Option<CompactString>,
    data: Vec<u8>,
}

/// What [`read_zip`] has checked of one local entry.
struct Local {
    name: ZipString,
    compression: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    held: Option<Held>,
    /// Visited as a regular file as it arrived.
    streamed: bool,
}

/// An error of `async_zip`, with an error of the download it read from
/// recovered.
fn zip_error(err: ZipError) -> Error {
    match err {
        ZipError::UpstreamReadError(err) => from_io(err),
        err => Exn::new(err).into(),
    }
}

/// Read the zip archive `reader` streams, handing each entry to `visitor`
/// once: directories and larger files as they arrive, and the entries held
/// until the central directory once the whole archive is known to be valid.
pub(super) async fn read_zip(
    mut reader: impl AsyncBufRead + Unpin + Send,
    visitor: &mut dyn ArchiveVisitor,
) -> Result<()> {
    let (locals, cd_offset) = read_local_entries(&mut reader, visitor).await?;
    let modes = check_central_directory(&mut reader, cd_offset, &locals).await?;

    for ((_, local), mode) in locals.into_iter().zip(modes) {
        let is_symlink = mode.is_some_and(|mode| mode & S_IFMT == S_IFLNK);
        // The others were visited as they arrived, as dirs or regular files,
        // and `check_central_directory` rejected the archive if any of those
        // files is a symlink.
        let Some(Held { name, data }) = local.held else {
            continue;
        };
        let Some(path) = utf8_path(local.name.as_bytes(), name.as_deref()) else {
            continue;
        };
        if !is_symlink {
            visitor
                .visit(&mut ArchiveEntry {
                    path,
                    kind: EntryKind::Regular,
                    content: &mut io::Cursor::new(data),
                })
                .await?;
        } else if let Some(target) = path_from_bytes(&data) {
            // A symlink's content is its target.
            visitor
                .visit(&mut ArchiveEntry {
                    path,
                    kind: EntryKind::Symlink(target),
                    content: &mut tokio::io::empty(),
                })
                .await?;
        } else {
            warn!("Skip zip symlink {} with invalid target", path.display());
        }
    }
    Ok(())
}

/// Read every entry from its local file header, verifying its CRC32 and
/// sizes against the header or its data descriptor.
///
/// Returns the entries by offset, and the offset of the central directory.
async fn read_local_entries(
    reader: &mut (impl AsyncBufRead + Unpin + Send),
    visitor: &mut dyn ArchiveVisitor,
) -> Result<(Vec<(u64, Local)>, u64)> {
    let mut kept = Kept::default();

    let mut zip = ZipFileReader::new(reader);
    let cd_offset = loop {
        // Reaching the central directory consumes the reader, so keep where
        // it starts.
        let offset = zip.offset();
        let Some(mut entry) = zip
            .next_with_entry()
            .await
            .map_err(|err| entry_error(err, offset))?
        else {
            break offset;
        };

        let header = entry.reader().entry();
        let file_offset = header.file_offset();
        let compression = header.compression().into();
        let expected = Sizes {
            crc32: header.crc32(),
            size: header.uncompressed_size(),
            compressed_size: header.compressed_size(),
        };
        let data_descriptor = header.data_descriptor();
        let zip_name = header.filename().clone();
        let raw_name = zip_name.as_bytes();
        let utf8_name = zip_name.as_str().ok().map(CompactString::from);
        let name = String::from_utf8_lossy(raw_name).into_owned();
        let dir = raw_name.ends_with(b"/");
        if !dir {
            kept.check_unique(utf8_name.as_deref())?;
        }

        let mut content = Content {
            inner: entry.reader_mut(),
            read: 0,
            // What the entry may decompress to before it is known to be
            // wrong.
            limit: if data_descriptor {
                u64::MAX
            } else {
                expected.size
            },
        };
        let held = kept
            .read_entry(&mut content, raw_name, &name, dir, utf8_name, visitor)
            .await?;

        let size = content.read;
        if size > content.limit {
            bail!(message!(
                "zip entry {name} is larger than its local file header says"
            ));
        }
        let entry_reader = entry.reader_mut();
        let actual = Sizes {
            crc32: entry_reader.compute_hash(),
            size,
            compressed_size: entry_reader.bytes_read(),
        };
        let (descriptor, next) = entry.done().await.map_err(zip_error)?;
        zip = next;
        let descriptor = descriptor.map(|descriptor| Sizes {
            crc32: descriptor.crc,
            size: descriptor.uncompressed_size,
            compressed_size: descriptor.compressed_size,
        });
        check_sizes(&name, expected, data_descriptor, descriptor, &actual)?;

        let streamed = held.is_none() && !dir;
        kept.keep(
            file_offset,
            Local {
                name: zip_name,
                compression,
                crc32: actual.crc32,
                compressed_size: actual.compressed_size,
                uncompressed_size: actual.size,
                streamed,
                held,
            },
        )?;
    };

    Ok((kept.locals, cd_offset))
}

/// The error of reading the local file header at `offset`.
fn entry_error(err: ZipError, offset: u64) -> Error {
    let unsupported = matches!(
        err,
        ZipError::CompressionNotSupported(_) | ZipError::FeatureNotSupported(_)
    );
    zip_error(err)
        .raise(if unsupported {
            message!("the zip entry at offset {offset} uses a format not supported yet")
        } else {
            message!("cannot read the zip entry at offset {offset}")
        })
        .into()
}

/// What is kept of the entries until the central directory.
#[derive(Default)]
struct Kept {
    locals: Vec<(u64, Local)>,
    /// About how much memory `locals` takes.
    size: usize,
    held: u32,
    /// The names of the entries other than directories.
    names: HashSet<EntryName>,
}

impl Kept {
    /// Visit the entry `content` is of, or hold it if it may be a symlink,
    /// and read the rest of it.
    async fn read_entry(
        &mut self,
        content: &mut Content<impl AsyncRead + Unpin + Send>,
        raw_name: &[u8],
        name: &str,
        dir: bool,
        utf8_name: Option<CompactString>,
        visitor: &mut dyn ArchiveVisitor,
    ) -> Result<Option<Held>> {
        let mut held = None;
        if dir {
            if content.read(&mut [0]).await.into_exn()? != 0 {
                bail!(message!("zip directory {name} has content"));
            }
            if let Some(path) = utf8_path(raw_name, utf8_name.as_deref()) {
                visitor
                    .visit(&mut ArchiveEntry {
                        path,
                        kind: EntryKind::Directory,
                        content: &mut tokio::io::empty(),
                    })
                    .await?;
            }
        } else {
            let mut head = Vec::with_capacity(MAX_LINK_TARGET as usize + 1);
            (&mut *content)
                .take(MAX_LINK_TARGET + 1)
                .read_to_end(&mut head)
                .await
                .into_exn()?;
            if head.len() as u64 <= MAX_LINK_TARGET {
                held = Some(self.hold(head, utf8_name)?);
            } else if let Some(path) = utf8_path(raw_name, utf8_name.as_deref()) {
                visitor
                    .visit(&mut ArchiveEntry {
                        path,
                        kind: EntryKind::Regular,
                        content: &mut Cursor::new(head).chain(&mut *content).compat(),
                    })
                    .await?;
            }
        }

        // Like the tar reader, read what the visitor left, to check it.
        copy(&mut *content, &mut sink()).await.into_exn()?;
        Ok(held)
    }

    /// Fail on a second entry named `name`, as zip implementations disagree
    /// on which one wins.
    fn check_unique(&mut self, name: Option<&str>) -> Result<()> {
        // Without the warning `utf8_path` gives such names.
        let Some(name) = name.and_then(|name| EntryName::normalize(Path::new(name))) else {
            return Ok(());
        };
        self.size += size_of::<EntryName>() + name.as_path().as_os_str().len();
        if let Some(name) = self.names.replace(name) {
            bail!(message!(
                "zip archive has two entries named {}",
                name.as_path().display()
            ));
        }
        Ok(())
    }

    /// Hold an entry that may be a symlink until the central directory says.
    fn hold(&mut self, mut data: Vec<u8>, name: Option<CompactString>) -> Result<Held> {
        // Bounded by count too, so that an archive of more files than are
        // extracted fails right away, however small they are.
        self.held += 1;
        if self.held > ExtractDir::MAX_FILES.get() {
            bail!(TooManyFiles {
                limit: ExtractDir::MAX_FILES.get(),
            });
        }
        data.shrink_to_fit();
        self.size += data.capacity() + name.as_ref().map_or(0, CompactString::len);
        Ok(Held { name, data })
    }

    fn keep(&mut self, offset: u64, local: Local) -> Result<()> {
        self.size += size_of::<(u64, Local)>()
            + local.name.as_bytes().len()
            + local.name.alternative().map_or(0, <[u8]>::len);
        if self.size > MAX_HELD {
            bail!(message!(
                "zip archive has more entries than can be kept until its central directory"
            ));
        }
        self.locals.push((offset, local));
        Ok(())
    }
}

struct Sizes {
    crc32: u32,
    size: u64,
    compressed_size: u64,
}

/// Check what was read of the entry `name` against its local file header,
/// or its data descriptor.
fn check_sizes(
    name: &str,
    header: Sizes,
    data_descriptor: bool,
    descriptor: Option<Sizes>,
    actual: &Sizes,
) -> Result<()> {
    let expected = match (data_descriptor, descriptor) {
        (false, None) => header,
        (true, Some(descriptor)) => {
            // With a data descriptor, the local header usually has zeros.
            let agrees = |header: u64, actual: u64| header == 0 || header == actual;
            if !agrees(header.crc32.into(), actual.crc32.into())
                || !agrees(header.size, actual.size)
                || !agrees(header.compressed_size, actual.compressed_size)
            {
                bail!(message!(
                    "zip entry {name}: local file header disagrees with its data descriptor"
                ));
            }
            descriptor
        }
        _ => bail!(message!(
            "zip entry {name}: data descriptor flag disagrees with the archive"
        )),
    };
    for (what, want, actual) in [
        ("CRC32", expected.crc32.into(), actual.crc32.into()),
        ("size", expected.size, actual.size),
        (
            "compressed size",
            expected.compressed_size,
            actual.compressed_size,
        ),
    ] {
        if want != actual {
            bail!(message!(
                "zip entry {name}: {what} should be {want}, is {actual}"
            ));
        }
    }
    Ok(())
}

/// Check the local entries against the central directory at `cd_offset`.
async fn check_central_directory(
    reader: &mut (impl AsyncBufRead + Unpin + Send),
    cd_offset: u64,
    locals: &[(u64, Local)],
) -> Result<Vec<Option<u32>>> {
    // The offsets only grow as the archive is read.
    let mut by_offset: HashMap<_, _> = locals
        .iter()
        .enumerate()
        .map(|(index, (offset, local))| (*offset, (index, local)))
        .collect();
    let mut modes = vec![None; locals.len()];

    let mut num_entries = 0;
    let mut cd = CentralDirectoryReader::new(reader, cd_offset);
    loop {
        match cd.next().await.map_err(zip_error)? {
            Entry::CentralDirectoryEntry(entry) => {
                num_entries += 1;
                let cd_name = entry.filename().as_bytes();

                let Some((index, local)) = by_offset.remove(&entry.file_offset()) else {
                    bail!(message!(
                        "zip central directory entry {} has no local file header",
                        String::from_utf8_lossy(cd_name)
                    ));
                };
                let name = String::from_utf8_lossy(local.name.as_bytes());
                if cd_name != local.name.as_bytes() {
                    bail!(message!(
                        "zip entry is {name} in its local file header but {} in the central directory",
                        String::from_utf8_lossy(cd_name)
                    ));
                }
                // Else readers that don't know the extra field name it
                // otherwise.
                if header_name(entry.filename()) != header_name(&local.name) {
                    bail!(message!(
                        "zip entry {name}: a Unicode path extra field hides that its local file header and the central directory name it otherwise"
                    ));
                }
                // Else one reader skips it, or names it otherwise, as not
                // UTF-8, and another doesn't.
                if entry.filename().as_str().is_ok() != local.name.as_str().is_ok() {
                    bail!(message!(
                        "zip entry {name}: its local file header and the central directory disagree on whether its name is UTF-8"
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

                let mode = entry.unix_permissions();
                if local.streamed && mode.is_some_and(|mode| mode & S_IFMT == S_IFLNK) {
                    bail!(message!(
                        "zip symlink {name} has a target longer than {MAX_LINK_TARGET} bytes"
                    ));
                }
                modes[index] = mode;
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

    if let Some((_, local)) = by_offset.values().next() {
        bail!(message!(
            "zip local file header {} has no central directory entry",
            String::from_utf8_lossy(local.name.as_bytes())
        ));
    }

    Ok(modes)
}

#[cfg(test)]
mod differential;

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::{Path, PathBuf},
    };

    use binstalk_types::TempDir;

    use super::*;
    use crate::download::{
        ExtractedFiles, PkgFmt, UnpackLimit,
        extract_fs::{
            ExtractFs,
            mem::{MemFs, Node},
        },
        test_utils::extract,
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

    /// The download of `zip`, in small chunks.
    fn chunks(zip: &[u8]) -> impl futures_util::Stream<Item = Result<bytes::Bytes>> + use<> {
        let chunks: Vec<_> = zip
            .chunks(1000)
            .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
            .collect();
        futures_util::stream::iter(chunks)
    }

    /// Extract `zip` to `fs` the way it is downloaded: in small chunks, in a
    /// task on a worker thread.
    fn extract_to<F: ExtractFs + 'static>(zip: &[u8], fs: F) -> Result<F> {
        extract_stream_to(chunks(zip), fs)
    }

    /// Extract the download `stream` to `fs` in a task on a worker thread.
    fn extract_stream_to<F: ExtractFs + 'static>(
        stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Unpin + Send + 'static,
        fs: F,
    ) -> Result<F> {
        tokio::runtime::Builder::new_multi_thread()
            .build()
            .unwrap()
            .block_on(async {
                tokio::spawn(extract(stream, fs, PkgFmt::Zip))
                    .await
                    .unwrap()
            })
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
        let big = [0; MAX_LINK_TARGET as usize + 1];
        for entries in [
            [TestEntry::file("x", b"1"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::file("a/../x", b"2")],
            [TestEntry::symlink("x", "t"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::symlink("x", "t")],
            // Streamed as they arrive.
            [TestEntry::file("x", &big), TestEntry::file("x", &big)],
        ] {
            let sb = Sandbox::new();
            let err = extract_err(&sb, &build_zip(&entries));
            assert!(err.contains("zip archive has two entries named x"), "{err}");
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
    fn utf8_flag_mismatch_is_rejected() {
        // Parsers going by the central directory would skip the entry, or
        // name it otherwise, while the local header names it as UTF-8, or
        // the other way around.
        for (signature, field) in [(b"PK\x03\x04", 6), (b"PK\x01\x02", 8)] {
            let mut zip = build_zip(&[TestEntry::file("é.txt", b"a")]);
            let at = field_offset(&zip, signature, field);
            zip[at..at + 2].copy_from_slice(&0u16.to_le_bytes());

            let sb = Sandbox::new();
            let err = extract_err(&sb, &zip);
            assert!(
                err.contains("disagree on whether its name is UTF-8"),
                "{err}"
            );
            sb.assert_out_is_empty();
        }
    }

    #[test]
    fn name_mismatch_by_a_unicode_path_is_rejected() {
        // Named evil in the central directory, but for an extra field there
        // that says it is a.txt. The local file header, without one, names
        // it as either.
        for (local, expected) in [
            ("a.txt", "Unicode path extra field"),
            ("evil", "is evil in its local file header but a.txt"),
        ] {
            let mut zip = build_zip(&[TestEntry {
                local_name: Some(local.into()),
                ..TestEntry::file("evil", b"a")
            }]);
            let mut crc = flate2::Crc::new();
            crc.update(b"evil");
            let mut extra = vec![0x75, 0x70, 10, 0, 1];
            extra.extend(crc.sum().to_le_bytes());
            extra.extend(b"a.txt");
            let len = extra.len() as u8;

            let central = field_offset(&zip, b"PK\x01\x02", 0);
            zip[central + 30] = len;
            zip.splice(central + 50..central + 50, extra);
            let end = field_offset(&zip, b"PK\x05\x06", 0);
            zip[end + 12] += len;

            let err = extract_err(&Sandbox::new(), &zip);
            assert!(err.contains(expected), "{err}");
        }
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
    fn entries_kept_until_the_central_directory_are_bounded() {
        // Directories, which hold nothing, count too: each takes more than
        // 64 bytes.
        let entries: Vec<_> = (0..MAX_HELD / 64)
            .map(|n| TestEntry::dir(&format!("{n}/")))
            .collect();
        let mut zip = build_zip(&entries);
        zip.truncate(field_offset(&zip, b"PK\x01\x02", 0));

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains(
                "zip archive has more entries than can be kept until its central directory"
            ),
            "{err}"
        );
    }

    #[test]
    fn directory_with_content_is_rejected() {
        let zip = build_zip(&[TestEntry::file("d/", b"x")]);
        let err = extract_err(&Sandbox::new(), &zip);
        assert!(err.contains("zip directory d/ has content"), "{err}");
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
    fn entries_not_extracted_are_still_checked() {
        let data = vec![0; 100_000];
        let sb = Sandbox::new();
        let files = sb
            .extract(&[TestEntry::file("../a", &data), TestEntry::file("ok", b"ok")])
            .unwrap();
        assert_eq!(read(&files, "ok"), b"ok");

        let mut entry = TestEntry::file("../a", &data);
        entry.crc = Some(0xdead_beef);
        let err = extract_err(&Sandbox::new(), &build_zip(&[entry]));
        assert!(err.contains("CRC32"), "{err}");
    }

    #[test]
    fn small_entries_held_in_memory_are_bounded() {
        let data = [0; MAX_LINK_TARGET as usize];
        let entries: Vec<_> = (0..MAX_HELD / data.len() + 1)
            .map(|n| TestEntry::file(&n.to_string(), &data))
            .collect();

        let sb = Sandbox::new();
        assert!(sb.extract(&entries).is_err());
        sb.assert_out_is_empty();

        // Under the limit, with what each entry takes besides, is fine.
        let files = sb
            .extract(&entries[..MAX_HELD / (data.len() + 256)])
            .unwrap();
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
            Err(
                binstalk_types::errors::Exn::new(binstalk_types::message!("connection reset"))
                    .into(),
            ),
        ];
        let err =
            extract_stream_to(futures_util::stream::iter(chunks), MemFs::default()).unwrap_err();
        assert!(
            err.display_chain().to_string().contains("connection reset"),
            "{err:?}"
        );
    }

    /// Write the entries of [`extracts_archives_of_another_writer`] with
    /// the `zip` crate, seeking back to fill in each local file header, or
    /// as a stream with data descriptors. It stores symlinks, so a stream
    /// leaves them out: stored entries with a data descriptor are rejected.
    fn write_with_zip_crate(
        method: zip::CompressionMethod,
        zip64: bool,
        stream: bool,
        big: &[u8],
    ) -> zip::result::ZipResult<Vec<u8>> {
        use std::io::{Cursor, Write};
        use zip::{ZipWriter, write::SimpleFileOptions};

        fn write<W: Write + std::io::Seek>(
            mut zip: ZipWriter<W>,
            options: SimpleFileOptions,
            big: &[u8],
            symlink: bool,
        ) -> zip::result::ZipResult<W> {
            zip.add_directory("pkg/bin", options)?;
            zip.start_file("pkg/bin/tool-1.0", options.unix_permissions(0o755))?;
            zip.write_all(big)?;
            zip.start_file("pkg/README", options)?;
            zip.write_all(b"small enough to be held until the central directory")?;
            if symlink {
                zip.add_symlink("pkg/bin/tool", "tool-1.0", options)?;
            }
            zip.finish()
        }

        let options = SimpleFileOptions::default()
            .compression_method(method)
            .large_file(zip64);
        Ok(if stream {
            write(ZipWriter::new_stream(Vec::new()), options, big, false)?.into_inner()
        } else {
            write(ZipWriter::new(Cursor::new(Vec::new())), options, big, true)?.into_inner()
        })
    }

    #[test]
    fn extracts_archives_of_another_writer() {
        use zip::CompressionMethod::*;

        // Not compressible (xorshift), so that it is large in the archive too.
        let mut x = 1u32;
        let big: Vec<u8> = (0..300_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        for method in [Stored, Deflated, Bzip2, Zstd, Xz] {
            for zip64 in [false, true] {
                for stream in [false, true] {
                    let case = format!("{method:?}, zip64: {zip64}, stream: {stream}");
                    let zip = write_with_zip_crate(method, zip64, stream, &big).unwrap();
                    let sb = Sandbox::new();
                    let files = sb.extract_raw(&zip);
                    if method == Stored && stream {
                        // Only the central directory says where stored
                        // content with a data descriptor ends.
                        assert!(files.is_err(), "{case}");
                        sb.assert_out_is_empty();
                        continue;
                    }
                    let files = files.unwrap_or_else(|err| panic!("{case}: {err:?}"));

                    assert_eq!(read(&files, "pkg/bin/tool-1.0"), big, "{case}");
                    if !stream {
                        // A symlink to it, not a copy.
                        let file = |name| files.stored_file(Path::new(name)).unwrap();
                        assert!(
                            std::sync::Arc::ptr_eq(file("pkg/bin/tool"), file("pkg/bin/tool-1.0")),
                            "{case}"
                        );
                    }
                    assert_eq!(
                        read(&files, "pkg/README"),
                        b"small enough to be held until the central directory",
                        "{case}"
                    );
                    sb.assert_root_contains_only(&["out"]);
                }
            }
        }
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
