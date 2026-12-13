use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_downloader::download::{DownloadError, ExtractedFiles};
use binstalk_types::{TempDir, cargo_toml_binstall::PkgMeta};
use compact_str::CompactString;

use crate::{FetchContext, FetchError};

/// A package that [`Found::fetch_and_extract`](crate::Found::fetch_and_extract)
/// extracted, maybe for other crates in the same package too.
#[derive(Debug)]
pub struct Extracted {
    dir: PathBuf,
    files: ExtractedFiles,
}

impl Extracted {
    /// Extract it with `extract` to a new temporary directory next to `dst`,
    /// named after it, in [`FetchContext::temp_dir`] if set: what a failed
    /// extraction wrote, which can be as much as the unpack limit for a
    /// decompression bomb, is removed in the background, unless
    /// [`FetchContext::keep_extracted`] (`--no-cleanup`), and so is a
    /// cancelled one. One that extracted is removed with the install's temp
    /// dir, or, file by file, once its [`ExtractedFiles`] is dropped, unless
    /// `extract` keeps them as well.
    pub(crate) async fn extract_to(
        context: &FetchContext,
        dst: &Path,
        extract: impl AsyncFnOnce(&Path) -> Result<ExtractedFiles, FetchError>,
    ) -> Result<Self, FetchError> {
        let (Some(parent), Some(name)) = (dst.parent(), dst.file_name()) else {
            panic!("{} is not a file name in a directory", dst.display());
        };
        let temp_dir = match &context.temp_dir {
            // Removed before the install's temp dir, which is only gone if
            // the install is aborted.
            Some(outer) => match outer.upgrade() {
                Some(outer) => {
                    debug_assert_eq!(parent, outer.path());
                    TempDir::with_prefix_in_temp_dir(name, &outer)
                }
                None => Err(io::ErrorKind::NotFound.into()),
            },
            None => TempDir::with_prefix_in(name, parent),
        }
        .map_err(DownloadError::from)?;
        let dir = temp_dir.path().join(name);
        let res = extract(&dir).await;
        if res.is_ok() || context.keep_extracted {
            temp_dir.keep();
        }
        res.map(|files| Self { dir, files })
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
