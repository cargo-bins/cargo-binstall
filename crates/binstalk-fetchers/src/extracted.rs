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
///
/// It is removed once dropped, unless it is kept for `--no-cleanup`.
#[derive(Debug)]
pub struct Extracted {
    dir: PathBuf,
    files: ExtractedFiles,
    _temp_dir: Option<TempDir>,
}

impl Extracted {
    /// Extract it with `extract` to a new temporary directory next to `dst`,
    /// named after it: what a failed extraction wrote, which can be as much
    /// as the unpack limit for a decompression bomb, is removed before the
    /// next fetcher is tried. One that extracted is removed once dropped.
    /// With `keep` (`--no-cleanup`), neither is removed.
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
        let temp_dir = if keep {
            temp_dir.keep();
            None
        } else {
            Some(temp_dir)
        };
        match extract(&dir).await {
            Ok(files) => Ok(Self {
                dir,
                files,
                _temp_dir: temp_dir,
            }),
            Err(err) => {
                if let Some(temp_dir) = temp_dir {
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
