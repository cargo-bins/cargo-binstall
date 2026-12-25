use std::{
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_downloader::download::ExtractedFiles;
use binstalk_types::cargo_toml_binstall::PkgMeta;
use compact_str::CompactString;

use crate::FetchContext;
use binstalk_types::errors::Result;

/// A package that a [`Found`](crate::Found) extracted, maybe for other crates
/// in the same package too.
#[derive(Debug)]
pub struct Extracted {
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
    pub(crate) async fn extract_to<F>(
        context: &FetchContext,
        dst: &Path,
        extract: impl FnOnce(PathBuf) -> F,
    ) -> Result<Self>
    where
        F: Future<Output = Result<ExtractedFiles>>,
    {
        let (Some(parent), Some(name)) = (dst.parent(), dst.file_name()) else {
            panic!("{} is not a file name in a directory", dst.display());
        };
        let temp_dir = match &context.temp_dir {
            // Removed before the install's temp dir, which is only gone if
            // the install is aborted.
            Some(outer) => match outer.upgrade() {
                Some(outer) => {
                    debug_assert_eq!(parent, outer.path());
                    context
                        .fs
                        .create_temp_dir(name, outer.path())
                        .map(|dir| dir.removed_before(&outer))
                }
                None => Err(io::ErrorKind::NotFound.into()),
            },
            None => context.fs.create_temp_dir(name, parent),
        }?;
        let res = extract(temp_dir.path().join(name)).await;
        if res.is_ok() || context.keep_extracted {
            temp_dir.keep();
        }
        res.map(|files| Self { files })
    }

    pub fn files(&self) -> &ExtractedFiles {
        &self.files
    }
}

/// A package that a [`Found`](crate::Found) fetched.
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
