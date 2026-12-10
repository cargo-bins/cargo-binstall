use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_downloader::download::ExtractedFiles;
use binstalk_types::cargo_toml_binstall::PkgMeta;
use compact_str::CompactString;

use crate::FetchError;

/// A package that [`Found::fetch_and_extract`](crate::Found::fetch_and_extract)
/// extracted, maybe for other crates in the same package too.
#[derive(Debug)]
pub struct Extracted {
    dir: PathBuf,
    files: ExtractedFiles,
}

impl Extracted {
    /// Extract it with `extract` to `dst`, in the install's temp dir: what a
    /// failed extraction wrote, which can be as much as the unpack limit for
    /// a decompression bomb, is removed before this returns, unless `keep`
    /// (`--no-cleanup`). One that extracted, or was cancelled, is removed
    /// with the install's temp dir.
    pub(crate) async fn extract_to(
        dst: &Path,
        keep: bool,
        extract: impl AsyncFnOnce(&Path) -> Result<ExtractedFiles, FetchError>,
    ) -> Result<Self, FetchError> {
        // A package of a single binary is extracted to the file `dst`.
        match extract(dst).await {
            Ok(files) => Ok(Self {
                dir: dst.to_path_buf(),
                files,
            }),
            Err(err) => {
                if !keep {
                    let dst = dst.to_path_buf();
                    // Awaited, so that nothing removes it in the background,
                    // which races with removing the install's temp dir: on
                    // Windows that leaves the latter behind.
                    let _ = tokio::task::spawn_blocking(move || {
                        if dst.is_dir() {
                            std::fs::remove_dir_all(dst)
                        } else {
                            std::fs::remove_file(dst)
                        }
                    })
                    .await;
                }
                Err(err)
            }
        }
    }

    /// Where it was extracted to.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn files(&self) -> &ExtractedFiles {
        &self.files
    }
}

/// A package that [`Found::fetch_and_extract`](crate::Found::fetch_and_extract)
/// fetched.
#[derive(Debug)]
pub struct Fetched {
    /// The binary it is the package of, when each binary is in its own
    /// package because `pkg-url` contains `{ bin }`. `None` if it provides
    /// all of them.
    ///
    /// Optional binaries whose package was not found have none, see
    /// [`Data::with_bins`](crate::Data::with_bins).
    pub bin: Option<CompactString>,
    /// The metadata to find the binaries in it with, see
    /// [`Found::target_meta`](crate::Found::target_meta).
    pub meta: PkgMeta,
    pub extracted: Arc<Extracted>,
}
