use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_downloader::download::{DownloadError, ExtractedFiles};
use binstalk_types::{TempDir, cargo_toml_binstall::PkgMeta};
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
    /// Extract it with `extract` to a new temporary directory next to `dst`,
    /// named after it: what a failed extraction wrote, which can be as much
    /// as the unpack limit for a decompression bomb, is removed before this
    /// returns, unless `keep` (`--no-cleanup`). One that extracted is
    /// removed with the install's temp dir.
    pub(crate) async fn extract_to(
        dst: &Path,
        keep: bool,
        extract: impl AsyncFnOnce(&Path) -> Result<ExtractedFiles, FetchError>,
    ) -> Result<Self, FetchError> {
        let (Some(parent), Some(name)) = (dst.parent(), dst.file_name()) else {
            panic!("{} is not a file name in a directory", dst.display());
        };
        let temp_dir = TempDir::with_prefix_in(name, parent).map_err(DownloadError::from)?;
        // A package of a single binary is extracted to the file `dir`.
        let dir = temp_dir.path().join(name);
        match extract(&dir).await {
            Ok(files) => {
                // Removed along with the install's temp dir it is in: removing
                // it on its own too races with that, which on Windows leaves
                // the latter behind.
                let _ = temp_dir.keep();
                Ok(Self { dir, files })
            }
            Err(err) => {
                if keep {
                    let _ = temp_dir.keep();
                } else {
                    let _ = tokio::task::spawn_blocking(move || temp_dir.close()).await;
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
