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
//! to the end record). Any disagreement is an error.

use std::{
    collections::HashMap,
    future::Future,
    io,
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
    errors::{Error, Exn, IntoExn, Result, ResultExt, bail, from_io},
    message,
};
use futures_util::io::{AsyncBufRead, AsyncRead, AsyncReadExt};

/// One entry of a zip archive, as its local file header describes it, and
/// its content.
pub(super) struct ZipEntry<'a> {
    raw_name: Vec<u8>,
    name: Option<String>,
    content: &'a mut (dyn AsyncRead + Unpin + Send),
    read: u64,
    limit: u64,
}

impl ZipEntry<'_> {
    /// The name, if it is UTF-8 by the archive's own account.
    pub(super) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// The name, for messages.
    pub(super) fn display_name(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.raw_name)
    }

    /// How much of the content was read.
    pub(super) fn bytes_read(&self) -> u64 {
        self.read
    }
}

/// The decompressed content, ending after one byte more than the local file
/// header says, which [`read_zip`] then rejects.
impl AsyncRead for ZipEntry<'_> {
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
        let n = ready!(Pin::new(&mut *self.content).poll_read(cx, &mut buf[..len]))?;
        coop.made_progress();
        self.read += n as u64;
        Poll::Ready(Ok(n))
    }
}

/// What to do with each entry of [`read_zip`].
pub(super) trait ZipVisitor: Send {
    type Output: Send;

    /// Read `entry` to its end.
    fn visit(
        &mut self,
        entry: &mut ZipEntry<'_>,
    ) -> impl Future<Output = Result<Self::Output>> + Send;
}

/// One entry of a [`read_zip`] archive, once the central directory agrees.
pub(super) struct Visited<T> {
    /// What [`ZipVisitor::visit`] returned for it.
    pub(super) output: T,
    /// The unix mode, from the central directory.
    pub(super) unix_mode: Option<u32>,
}

/// What [`read_zip`] has checked of one local entry.
struct Local<T> {
    name: Vec<u8>,
    compression: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    output: T,
}

/// An error of `async_zip`, with an error of the download it read from
/// recovered.
fn zip_error(err: ZipError) -> Error {
    match err {
        ZipError::UpstreamReadError(err) => from_io(err),
        err => Exn::new(err).into(),
    }
}

/// Read the zip archive `reader` streams, handing each entry to `visitor` as
/// it arrives, and give back what it made of them in the order of the
/// archive, once the whole archive is known to be valid.
pub(super) async fn read_zip<V: ZipVisitor>(
    mut reader: impl AsyncBufRead + Unpin + Send,
    visitor: &mut V,
) -> Result<Vec<Visited<V::Output>>> {
    let (locals, cd_offset) = read_local_entries(&mut reader, visitor).await?;
    check_central_directory(&mut reader, cd_offset, locals).await
}

/// Read every entry from its local file header, verifying its CRC32 and
/// sizes against the header or its data descriptor.
///
/// Returns the entries by offset, and the offset of the central directory.
async fn read_local_entries<V: ZipVisitor>(
    reader: &mut (impl AsyncBufRead + Unpin + Send),
    visitor: &mut V,
) -> Result<(Vec<(u64, Local<V::Output>)>, u64)> {
    let mut locals = Vec::new();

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
        let compression = header.compression().into();
        let header_crc32 = header.crc32();
        let header_size = header.uncompressed_size();
        let header_compressed_size = header.compressed_size();
        let data_descriptor = header.data_descriptor();
        let mut content = ZipEntry {
            raw_name: header.filename().as_bytes().to_vec(),
            name: header.filename().as_str().ok().map(str::to_owned),
            content: entry.reader_mut(),
            read: 0,
            // What the entry may decompress to before it is known to be
            // wrong.
            limit: if data_descriptor {
                u64::MAX
            } else {
                header_size
            },
        };

        let output = visitor.visit(&mut content).await?;
        let name = content.display_name().into_owned();
        if content.read > content.limit {
            bail!(message!(
                "zip entry {name} is larger than its local file header says"
            ));
        }
        if content.read(&mut [0]).await.into_exn()? != 0 {
            bail!(message!("zip entry {name} was not read to its end"));
        }
        let ZipEntry {
            raw_name,
            read: size,
            ..
        } = content;

        let reader = entry.reader_mut();
        let compressed_size = reader.bytes_read();
        let crc32 = reader.compute_hash();

        let (descriptor, next) = entry.done().await.map_err(zip_error)?;
        zip = next;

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

        locals.push((
            file_offset,
            Local {
                name: raw_name,
                compression,
                crc32,
                compressed_size,
                uncompressed_size: size,
                output,
            },
        ));
    };

    Ok((locals, cd_offset))
}

/// Check the local entries against the central directory at `cd_offset`.
async fn check_central_directory<T>(
    reader: &mut (impl AsyncBufRead + Unpin + Send),
    cd_offset: u64,
    locals: Vec<(u64, Local<T>)>,
) -> Result<Vec<Visited<T>>> {
    let num_locals = locals.len();
    // The offsets only grow as the archive is read.
    let mut by_offset: HashMap<_, _> = locals
        .into_iter()
        .enumerate()
        .map(|(index, (offset, local))| (offset, (index, local)))
        .collect();
    let mut visited = Vec::with_capacity(num_locals);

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

                visited.push((
                    index,
                    Visited {
                        output: local.output,
                        unix_mode: entry.unix_permissions(),
                    },
                ));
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

    visited.sort_unstable_by_key(|(index, _)| *index);
    Ok(visited.into_iter().map(|(_, visited)| visited).collect())
}
