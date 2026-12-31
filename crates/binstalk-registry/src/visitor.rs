use std::path::{Path, PathBuf};

use cargo_toml_workspace::cargo_toml::{Manifest, Value};
use normalize_path::NormalizePath;
use tokio::io::AsyncReadExt;
use tracing::debug;

use binstalk_types::{
    cargo_toml_binstall::Meta,
    downloader::{ArchiveEntry, ArchiveVisitor},
    errors::{Result, ResultExt, bail},
    fetcher::BinInfo,
    message,
    registry::CrateManifest,
};

use crate::{cargo_manifest_error, vfs::Vfs};

/// The most of a crate's `Cargo.toml` that is read into memory.
///
/// A normalised `Cargo.toml` is kilobytes even for crates with thousands of
/// features, and the tarball's checksum is only checked once all of it has
/// been read, so a larger one is refused before then.
const MAX_CARGO_TOML_SIZE: u64 = 16 * 1024 * 1024;

#[derive(Debug)]
pub(super) struct ManifestVisitor {
    cargo_toml_content: Vec<u8>,
    /// manifest_dir_path is treated as the current dir.
    manifest_dir_path: PathBuf,

    vfs: Vfs,
}

impl ManifestVisitor {
    pub(super) fn new(manifest_dir_path: PathBuf) -> Self {
        Self {
            // Cargo.toml is quite large usually.
            cargo_toml_content: Vec::with_capacity(2000),
            manifest_dir_path,
            vfs: Vfs::default(),
        }
    }
}

#[async_trait::async_trait]
impl ArchiveVisitor for ManifestVisitor {
    async fn visit(&mut self, entry: &mut ArchiveEntry<'_>) -> Result<()> {
        let path = entry.path.normalize();

        let path = if let Ok(path) = path.strip_prefix(&self.manifest_dir_path) {
            path
        } else {
            // The path is outside of the curr dir (manifest dir),
            // ignore it.
            return Ok(());
        };

        if path == Path::new("Cargo.toml")
            || path == Path::new("src/main.rs")
            || path.starts_with("src/bin")
        {
            self.vfs.add_path(path);
        }

        if path == Path::new("Cargo.toml") {
            // Since it is possible for the same Cargo.toml to appear
            // multiple times using `tar --keep-old-files`, here we
            // clear the buffer first before reading into it.
            self.cargo_toml_content.clear();
            entry
                .content
                .take(MAX_CARGO_TOML_SIZE + 1)
                .read_to_end(&mut self.cargo_toml_content)
                .await?;
            if self.cargo_toml_content.len() as u64 > MAX_CARGO_TOML_SIZE {
                bail!(message!(
                    "Cargo.toml is larger than {MAX_CARGO_TOML_SIZE} bytes"
                ));
            }
        }

        Ok(())
    }
}

impl ManifestVisitor {
    /// Load binstall metadata using the extracted information stored in memory.
    pub(super) fn load_manifest(self) -> Result<CrateManifest> {
        debug!("Loading manifest directly from extracted file");

        // Load and parse manifest
        let mut manifest = Manifest::<Meta>::from_slice_with_metadata(&self.cargo_toml_content)
            .or_raise_else(cargo_manifest_error)?;
        // Checks vfs for binary output names
        manifest
            .complete_from_abstract_filesystem::<Value, _>(&self.vfs, None)
            .or_raise_else(cargo_manifest_error)?;

        let Some(package) = &mut manifest.package else {
            bail!(message!("Cargo.toml does not have section \"Package\""));
        };
        Ok(CrateManifest {
            version: package.version().clone(),
            repository: package.repository().map(Into::into),
            meta: package
                .metadata
                .take()
                .and_then(|meta| meta.binstall)
                .unwrap_or_default(),
            bins: manifest
                .bin
                .into_iter()
                .filter_map(|bin| {
                    Some(BinInfo {
                        name: bin.name?.into(),
                        required_features: bin
                            .required_features
                            .into_iter()
                            .map(Into::into)
                            .collect(),
                    })
                })
                .collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::downloader::EntryKind;

    use super::*;

    /// Visit a `Cargo.toml` of `len` bytes of `#`, a TOML comment.
    async fn visit(len: u64) -> Result<usize> {
        let mut visitor = ManifestVisitor::new("krate-1.0.0".into());
        visitor
            .visit(&mut ArchiveEntry {
                path: Path::new("krate-1.0.0/Cargo.toml"),
                kind: EntryKind::Regular,
                content: &mut tokio::io::repeat(b'#').take(len),
            })
            .await?;
        Ok(visitor.cargo_toml_content.len())
    }

    #[tokio::test]
    async fn oversized_cargo_toml_is_rejected() {
        assert_eq!(
            visit(MAX_CARGO_TOML_SIZE).await.unwrap() as u64,
            MAX_CARGO_TOML_SIZE
        );
        visit(MAX_CARGO_TOML_SIZE + 1).await.unwrap_err();
        visit(u64::MAX).await.unwrap_err();
    }
}
