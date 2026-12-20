//! Read a zip archive as it streams in, backed by Astral's hardened fork of
//! `async_zip`, rejecting the archives that zip implementations read
//! differently (CVE-2025-54368), the way uv does.
//!
//! Every entry is read from its local file header, and checked against its
//! data descriptor. Once the central directory is reached, every entry is
//! checked against it: names, compression method, CRC32 and sizes must agree,
//! every local file header must have a central directory entry and vice
//! versa, the entry count must match, and nothing may follow the archive
//! (`async_zip` also rejects zip-in-comment and a central directory not bound
//! to the end record). Any disagreement is an error, and so are two entries
//! with the same name, as implementations disagree on which one wins.
//!
//! Symlinks are only known from the central directory (unix mode), so
//! entries small enough to be one are held in memory until then, and visited
//! once the archive is known to be valid. Larger ones are visited as they
//! arrive, as regular files, and an archive turning one of those into a
//! symlink is rejected.
//!
//! What the visitor does not read of an entry is read here, to check it, like
//! the tar reader does, up to [`MAX_SKIPPED`] bytes in all.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    io,
    path::Path,
    pin::Pin,
    task::{Context, Poll, ready},
};

use async_zip::{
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
use futures_util::io::{AsyncBufRead, AsyncRead, AsyncReadExt, Cursor, copy, sink};

use super::{
    TooManyFiles,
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

/// How much the entries, or what of them, that the visitor does not read may
/// decompress to in all. They are only read to get past and check them.
pub(super) const MAX_SKIPPED: u64 = if cfg!(test) {
    1 << 16 // 64 KiB
} else {
    1 << 31 // 2 GiB
};

const S_IFMT: u32 = 0o170_000;
const S_IFLNK: u32 = 0o120_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ZipEntryType {
    Regular,
    Directory,
    /// Its content is the target.
    Symlink,
}

/// One entry of a zip archive, and its decompressed content.
pub(super) struct ZipEntry<'a> {
    raw_name: &'a [u8],
    name: Option<&'a str>,
    entry_type: ZipEntryType,
    content: &'a mut (dyn AsyncRead + Unpin + Send),
}

impl ZipEntry<'_> {
    /// The name, if it is UTF-8 by the archive's own account.
    pub(super) fn name(&self) -> Option<&str> {
        self.name
    }

    /// The name, for messages.
    pub(super) fn display_name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(self.raw_name)
    }

    pub(super) fn entry_type(&self) -> ZipEntryType {
        self.entry_type
    }

    /// The decompressed content.
    pub(super) fn reader(&mut self) -> &mut (dyn AsyncRead + Unpin + Send) {
        self.content
    }
}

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

/// What to do with each entry of [`read_zip`].
pub(super) trait ZipVisitor: Send {
    /// Called once per entry: directories and larger files as they arrive,
    /// then the entries held until the central directory once it checked
    /// out, in the order of the archive.
    fn visit(&mut self, entry: &mut ZipEntry<'_>) -> impl Future<Output = Result<()>> + Send;
}

/// An entry held until the central directory.
struct Held {
    name: Option<String>,
    data: Vec<u8>,
}

/// What [`read_zip`] has checked of one local entry.
struct Local {
    name: Vec<u8>,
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
/// Returns `visitor`.
pub(super) async fn read_zip<V: ZipVisitor>(
    mut reader: impl AsyncBufRead + Unpin + Send,
    mut visitor: V,
) -> Result<V> {
    let (locals, cd_offset) = read_local_entries(&mut reader, &mut visitor).await?;
    let modes = check_central_directory(&mut reader, cd_offset, &locals).await?;

    for ((_, local), mode) in locals.into_iter().zip(modes) {
        let is_symlink = mode.is_some_and(|mode| mode & S_IFMT == S_IFLNK);
        // The others were visited as they arrived, as regular files or
        // dirs, and `check_central_directory` rejected the archive if any of
        // them is a symlink.
        let Some(Held { name, data }) = local.held else {
            continue;
        };
        visitor
            .visit(&mut ZipEntry {
                raw_name: &local.name,
                name: name.as_deref(),
                entry_type: if is_symlink {
                    ZipEntryType::Symlink
                } else {
                    ZipEntryType::Regular
                },
                content: &mut Cursor::new(data),
            })
            .await?;
    }
    Ok(visitor)
}

/// Read every entry from its local file header, verifying its CRC32 and
/// sizes against the header or its data descriptor.
///
/// Returns the entries by offset, and the offset of the central directory.
async fn read_local_entries(
    reader: &mut (impl AsyncBufRead + Unpin + Send),
    visitor: &mut impl ZipVisitor,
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
        let raw_name = header.filename().as_bytes().to_vec();
        let utf8_name = header.filename().as_str().ok().map(str::to_owned);
        let name = String::from_utf8_lossy(&raw_name).into_owned();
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
            .read_entry(&mut content, &raw_name, &name, dir, utf8_name, visitor)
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
                name: raw_name,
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
    /// How much of the entries the visitor did not read.
    skipped: u64,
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
        utf8_name: Option<String>,
        visitor: &mut impl ZipVisitor,
    ) -> Result<Option<Held>> {
        let mut held = None;
        // What the visitor did not read of what was read before it.
        let mut unread = 0;
        if dir {
            if content.read(&mut [0]).await.into_exn()? != 0 {
                bail!(message!("zip directory {name} has content"));
            }
            visitor
                .visit(&mut ZipEntry {
                    raw_name,
                    name: utf8_name.as_deref(),
                    entry_type: ZipEntryType::Directory,
                    content,
                })
                .await?;
        } else {
            let mut head = Vec::with_capacity(MAX_LINK_TARGET as usize + 1);
            (&mut *content)
                .take(MAX_LINK_TARGET + 1)
                .read_to_end(&mut head)
                .await
                .into_exn()?;
            if head.len() as u64 <= MAX_LINK_TARGET {
                held = Some(self.hold(head, utf8_name)?);
            } else {
                let mut head = Cursor::new(head);
                visitor
                    .visit(&mut ZipEntry {
                        raw_name,
                        name: utf8_name.as_deref(),
                        entry_type: ZipEntryType::Regular,
                        content: &mut (&mut head).chain(&mut *content),
                    })
                    .await?;
                unread = head.get_ref().len() as u64 - head.position();
            }
        }

        // Like the tar reader, read what the visitor left, to check it.
        let left = MAX_SKIPPED - self.skipped;
        let rest = (&mut *content).take((left + 1).saturating_sub(unread));
        let skipped = unread + copy(rest, &mut sink()).await.into_exn()?;
        if skipped > left {
            bail!(message!(
                "zip entries decompress to more than {MAX_SKIPPED} bytes that are not extracted, at {name}"
            ));
        }
        self.skipped += skipped;
        Ok(held)
    }

    /// Fail on a second entry named `name`, as zip implementations disagree
    /// on which one wins.
    fn check_unique(&mut self, name: Option<&str>) -> Result<()> {
        // Without the warning the visitor gives such names.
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
    fn hold(&mut self, mut data: Vec<u8>, name: Option<String>) -> Result<Held> {
        // Bounded by count too, so that an archive of more files than are
        // extracted fails right away, however small they are.
        self.held += 1;
        if self.held > ExtractDir::MAX_FILES.get() {
            bail!(TooManyFiles {
                limit: ExtractDir::MAX_FILES.get(),
            });
        }
        data.shrink_to_fit();
        self.size += data.capacity() + name.as_ref().map_or(0, String::len);
        Ok(Held { name, data })
    }

    fn keep(&mut self, offset: u64, local: Local) -> Result<()> {
        self.size += size_of::<(u64, Local)>() + local.name.len();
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
            String::from_utf8_lossy(&local.name)
        ));
    }

    Ok(modes)
}
