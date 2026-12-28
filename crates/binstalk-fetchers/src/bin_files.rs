use std::path::Path;

use binstalk_bins::{BinFiles, Package};
use binstalk_types::{
    bins::Bins,
    errors::Result,
    fetcher::{Data, TargetData},
};
use tracing::debug;

use crate::TargetArchOverride;

/// The bins in `packages`, fetched for `data` and `target_data`, see
/// [`Found::fetch_bins`](binstalk_types::fetcher::Found::fetch_bins).
///
/// `target_arch` is the name `{ target-arch }` was rendered as in their URL,
/// see [`TargetArchOverride`].
pub(crate) fn bin_files(
    data: &Data,
    target_data: &TargetData,
    target_arch: Option<&str>,
    packages: &[Package],
    install_path: &Path,
    no_symlinks: bool,
) -> Result<Box<dyn Bins>> {
    debug!("packages = {packages:#?}");

    let data = binstalk_bins::Data {
        name: &data.name,
        target: &target_data.target,
        version: &data.version,
        repo: data.repo.as_deref(),
        bins: &data.bins,
        install_path,
        no_symlinks,
        // `bin-dir` must use the same `{ target-arch }` as the URL the
        // packages were found at.
        target_related_info: &TargetArchOverride {
            triple: &target_data.triple,
            target_arch,
        },
    };
    Ok(Box::new(BinFiles::new(&data, packages)?))
}
