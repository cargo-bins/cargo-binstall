use std::{borrow::Cow, fmt::Debug, io, path::Path, pin::Pin};

use async_compression::tokio::bufread;
use binstalk_types::errors::{IntoExn, Result};
use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use tokio::io::AsyncRead;
use tokio_tar::{Archive, Entry, EntryType};
use tracing::debug;

use super::TarBasedFmt::{self, *};
use crate::utils::stream_reader;

pub trait TarEntry: AsyncRead + Send + Unpin + Debug {
    /// Returns the path name for this entry.
    ///
    /// This method may fail if the pathname is not valid Unicode and
    /// this is called on a Windows platform.
    ///
    /// Note that this function will convert any `\` characters to
    /// directory separators.
    fn path(&self) -> io::Result<Cow<'_, Path>>;

    fn size(&self) -> io::Result<u64>;

    fn entry_type(&self) -> TarEntryType;
}

impl<T: TarEntry + ?Sized> TarEntry for &mut T {
    fn path(&self) -> io::Result<Cow<'_, Path>> {
        T::path(self)
    }

    fn size(&self) -> io::Result<u64> {
        T::size(self)
    }

    fn entry_type(&self) -> TarEntryType {
        T::entry_type(self)
    }
}

impl<R: AsyncRead + Unpin + Send> TarEntry for Entry<R> {
    fn path(&self) -> io::Result<Cow<'_, Path>> {
        Entry::path(self)
    }

    fn size(&self) -> io::Result<u64> {
        self.header().raw_file_size()
    }

    fn entry_type(&self) -> TarEntryType {
        match self.header().entry_type() {
            EntryType::Regular => TarEntryType::Regular,
            EntryType::Link => TarEntryType::Link,
            EntryType::Symlink => TarEntryType::Symlink,
            EntryType::Char => TarEntryType::Char,
            EntryType::Block => TarEntryType::Block,
            EntryType::Directory => TarEntryType::Directory,
            EntryType::Fifo => TarEntryType::Fifo,
            // Implementation-defined ‘high-performance’ type, treated as regular file
            EntryType::Continuous => TarEntryType::Regular,
            _ => TarEntryType::Unknown,
        }
    }
}

#[derive(Copy, Clone, Debug)]
#[non_exhaustive]
pub enum TarEntryType {
    Regular,
    Link,
    Symlink,
    Char,
    Block,
    Directory,
    Fifo,
    Unknown,
}

/// Visitor must iterate over all entries.
/// Entries can be in arbitrary order.
#[async_trait::async_trait]
pub trait TarEntriesVisitor: Send + Sync {
    /// Will be called once per entry
    async fn visit(&mut self, entry: &mut dyn TarEntry) -> Result<()>;
}

pub(crate) async fn extract_tar_based_stream_and_visit<S>(
    stream: S,
    fmt: TarBasedFmt,
    visitor: &mut dyn TarEntriesVisitor,
) -> Result<()>
where
    S: Stream<Item = Result<Bytes>> + Send,
{
    debug!("Extracting from {fmt} archive to process it in memory");

    let reader = stream_reader(stream);
    let decoder: Pin<Box<dyn AsyncRead + Send>> = match fmt {
        Tar => Box::pin(reader),
        Tbz2 => Box::pin(bufread::BzDecoder::new(reader)),
        Tgz => Box::pin(bufread::GzipDecoder::new(reader)),
        Txz => Box::pin(bufread::XzDecoder::new(reader)),
        Tzstd => Box::pin(bufread::ZstdDecoder::new(reader)),
    };

    let mut tar = Archive::new(decoder);
    let mut entries = tar.entries().into_exn()?;

    // Data of an entry the visitor leaves is skipped by the next
    // `entries.next()`, not read, so a sparse entry's holes are never
    // expanded.
    while let Some(res) = entries.next().await {
        let mut entry = res.into_exn()?;
        visitor.visit(&mut entry).await?;
    }

    Ok(())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    use futures_util::stream;

    /// A tar of a GNU sparse entry `sparse` with a 2^60 byte hole, then a
    /// file `after` holding `hi`.
    pub(crate) fn sparse_tar() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::GNUSparse);
        header.set_path("sparse").unwrap();
        header.set_size(512);
        // Base-256 numbers, which are what can hold 2^60.
        let b256 = |n: u64| {
            let mut field = [0; 12];
            field[0] = 0x80;
            field[4..].copy_from_slice(&n.to_be_bytes());
            field
        };
        let hole = 1 << 60;
        let gnu = header.as_gnu_mut().unwrap();
        gnu.sparse[0].offset = b256(hole);
        gnu.sparse[0].numbytes = b256(512);
        gnu.realsize = b256(hole + 512);
        header.set_cksum();
        builder.append(&header, &[7; 512][..]).unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        builder
            .append_data(&mut header, "after", &b"hi"[..])
            .unwrap();
        builder.into_inner().unwrap()
    }

    /// The paths of the entries visited.
    #[derive(Default)]
    struct Paths(Vec<String>);

    #[async_trait::async_trait]
    impl TarEntriesVisitor for Paths {
        async fn visit(&mut self, entry: &mut dyn TarEntry) -> Result<()> {
            self.0.push(entry.path()?.display().to_string());
            Ok(())
        }
    }

    /// The data a visitor leaves is skipped, not read, so the holes of a
    /// sparse entry are never expanded.
    #[tokio::test]
    async fn left_sparse_entry_holes_are_not_read() {
        let mut paths = Paths::default();
        tokio::time::timeout(
            std::time::Duration::from_secs(10),
            extract_tar_based_stream_and_visit(
                stream::iter([Ok(Bytes::from(sparse_tar()))]),
                TarBasedFmt::Tar,
                &mut paths,
            ),
        )
        .await
        .expect("the hole is not read")
        .unwrap();
        assert_eq!(paths.0, ["sparse", "after"]);
    }
}
