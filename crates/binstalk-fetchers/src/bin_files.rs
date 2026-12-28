//! The binaries to install from the packages a [`Found`](binstalk_types::fetcher::Found)
//! fetched.

use std::{borrow::Cow, collections::BTreeSet, path::Path, sync::Arc};

use binstalk_bins::{BinFile, BinFiles, PackageFiles};
use binstalk_types::{
    bins::Bins,
    cargo_toml_binstall::PkgMeta,
    errors::{FrameExt, Result, bail},
    fetcher::{Data, TargetData},
    message,
};
use compact_str::CompactString;
use itertools::Itertools;
use leon::Template;
use tracing::{debug, error, warn};

use crate::TargetArchOverride;

/// A package that a [`Found`](binstalk_types::fetcher::Found) fetched.
#[derive(Debug)]
pub struct Fetched {
    /// The binary it is the package of, when each binary is in its own
    /// package because `pkg-url` contains `{ bin }`. `None` if it provides
    /// all of them.
    ///
    /// Optional binaries whose package was not found have none, see
    /// [`Data::bins`].
    pub bin: Option<CompactString>,
    /// The metadata to find the binaries in it with: that of the target, with
    /// the format of the package.
    pub meta: PkgMeta,
    /// Shared with other crates in the same package.
    pub files: Arc<dyn PackageFiles>,
}

/// The bin files of `packages`, fetched for `data` and `target_data`, see
/// [`Found::fetch_bins`](binstalk_types::fetcher::Found::fetch_bins).
///
/// `target_arch` is the name `{ target-arch }` was rendered as in their URL,
/// see [`TargetArchOverride`].
pub(crate) fn bin_files(
    data: &Data,
    target_data: &TargetData,
    target_arch: Option<&str>,
    packages: Vec<Fetched>,
    install_path: &Path,
    no_symlinks: bool,
) -> Result<Box<dyn Bins>> {
    debug!("packages = {packages:#?}");

    let mut bin_files = Vec::new();
    for package in packages {
        bin_files.extend(package_bin_files(
            data,
            target_data,
            target_arch,
            package,
            install_path,
            no_symlinks,
        )?);
    }
    if bin_files.is_empty() {
        bail!(message!("none of the binaries is in the package"));
    }
    binstalk_bins::check_aliases_unique(&bin_files)?;
    Ok(Box::new(BinFiles(bin_files)))
}

/// The bin files of `package`, of the binaries of [`Data::bins`] in it:
/// all of them, or its own one.
fn package_bin_files(
    data: &Data,
    target_data: &TargetData,
    target_arch: Option<&str>,
    package: Fetched,
    install_path: &Path,
    no_symlinks: bool,
) -> Result<Vec<BinFile>> {
    let files = &*package.files;

    // `bin-dir` must use the same `{ target-arch }` as the URL the
    // package was found at.
    let target_related_info = TargetArchOverride {
        triple: &target_data.triple,
        target_arch,
    };
    let bin_data = binstalk_bins::Data {
        name: &data.name,
        target: &target_data.target,
        version: &data.version,
        repo: data.repo.as_deref(),
        meta: package.meta,
        install_path,
        target_related_info: &target_related_info,
    };

    let bin_dir = bin_data
        .meta
        .bin_dir
        .as_deref()
        .map(Cow::Borrowed)
        .unwrap_or_else(|| {
            let sole_root_dir = files.sole_root_dir().and_then(|name| name.to_str());
            binstalk_bins::infer_bin_dir_template(&bin_data, files, sole_root_dir)
        });
    let template = Template::parse(&bin_dir)?;

    let name = &data.name;
    let bins = data
        .bins
        .iter()
        .filter(|bin| package.bin.as_deref().is_none_or(|name| name == bin.name));
    let mut bin_files = Vec::with_capacity(data.bins.len());
    for bin in bins {
        let aliases = bin_data
            .meta
            .binary
            .get(bin.name.as_str())
            .map(|bin_meta| &*bin_meta.aliases)
            .unwrap_or_default();
        let res = BinFile::new(&bin_data, &bin.name, &template, files, no_symlinks, aliases);
        let err = match res {
            Ok(bin_file) => {
                bin_files.push(bin_file);
                continue;
            }
            Err(err)
                if matches!(
                    err.find::<binstalk_bins::Error>(),
                    Some(binstalk_bins::Error::BinFileNotFound(_))
                ) =>
            {
                err
            }
            Err(err) => return Err(err),
        };

        let bin_name = &bin.name;
        if !bin.optional() {
            error!(
                "When resolving {name} bin {bin_name} is not found. \
This binary is not optional so it must be included in the archive, please contact with \
upstream to fix this issue."
            );
            return Err(err);
        }
        let features = bin.required_features.iter().format(",");
        warn!(
            "When resolving {name} bin {bin_name} is not found. \
But since it requires features {features}, this bin is ignored."
        );
    }

    let mut source_set = BTreeSet::new();
    for bin in &bin_files {
        if !source_set.insert(&bin.archive_source_path) {
            bail!(message!(
                "bin-dir configuration provided generates duplicate source path: {}",
                bin.archive_source_path.display()
            ));
        }
    }

    Ok(binstalk_bins::link_bins(bin_files))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch_context::temp_dir;
    use binstalk_bins as bins;
    use binstalk_downloader::download::{EntryName, ExtractDir, ExtractFs, UnpackLimit};
    use binstalk_types::{cargo_toml_binstall::PkgMeta, fetcher::BinInfo};

    struct NoValues;
    impl leon::Values for NoValues {
        fn get_value(&self, _key: &str) -> Option<Cow<'_, str>> {
            None
        }
    }

    /// The bins `bins` of a package with symlinks and a hard link to a
    /// multicall binary, at `bin-dir`, linked, as the names of each bin and
    /// its links. With `replace_multi`, the multicall binary is replaced by
    /// a later entry, as in a tar appended to.
    fn linked(bins: &[&str], bin_dir: &str, replace_multi: bool) -> Vec<String> {
        let name = |name: &str| EntryName::new(Path::new(name)).unwrap();
        let mut dir = ExtractDir::new(temp_dir(), UnpackLimit::DEFAULT);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let write = |dir: &mut ExtractDir, path: &str, content: &[u8]| {
            rt.block_on(dir.write_file(&name(path), &mut &*content))
                .unwrap();
        };
        for file in ["multi", "cat"] {
            write(&mut dir, &format!("pkg-1.0/{file}"), b"bin");
        }
        for (link, to) in [
            ("pkg", "pkg-1.0"),
            ("pkg-1.0/ls", "pkg-1.0/multi"),
            ("pkg-1.0/rm", "pkg-1.0/ls"),
            ("pkg-1.0/hidden", "pkg-1.0/multi"),
            ("pkg-1.0/other", "pkg-1.0/hidden"),
        ] {
            dir.symlink(&name(link), &name(to)).unwrap();
        }
        dir.hard_link(&name("pkg-1.0/cp"), &name("pkg-1.0/multi"))
            .unwrap();
        if replace_multi {
            write(&mut dir, "pkg-1.0/multi", b"new");
        }
        let files = dir.into_extracted_files();

        let data = bins::Data {
            name: "multicall",
            target: "x86_64-unknown-linux-gnu",
            version: "1.0.0",
            repo: None,
            meta: PkgMeta::default(),
            install_path: Path::new("bin"),
            target_related_info: &NoValues,
        };
        let tt = Template::parse(bin_dir).unwrap();
        let bin_files = bins
            .iter()
            .map(|bin| bins::BinFile::new(&data, bin, &tt, &files, true, &[]).unwrap());

        fn tree(bin: &bins::BinFile) -> String {
            let links = (bin.links().iter()).map(|link| {
                let kind = link.link_kind().unwrap_or(bins::LinkKind::HardLink);
                format!("{kind:?} {}", link.base_name)
            });
            format!("{}[{}]", bin.base_name, links.format(", "))
        }
        let linked = bins::link_bins(bin_files.collect());
        for bin in &linked {
            let content = std::fs::read(bin.source()).unwrap();
            let expected: &[u8] = if replace_multi && bin.base_name == "multi" {
                b"new"
            } else {
                b"bin"
            };
            assert_eq!(content, expected, "{}", bin.base_name);
        }
        linked.iter().map(tree).collect()
    }

    #[test]
    fn bins_of_one_file_are_added_to_the_one_that_is_not_a_link() {
        let bins = ["ls", "rm", "cp", "cat", "other", "multi"];
        // Also through a symlink to the dir they are in, and with a bin-dir
        // that is the dir or that symlink.
        for bin_dir in ["pkg-1.0/{ bin }", "pkg/{ bin }", "pkg-1.0", "pkg"] {
            assert_eq!(
                linked(&bins, bin_dir, false),
                [
                    "cat[]",
                    "multi[HardLink cp, Symlink ls, Symlink rm, Symlink other]"
                ],
                "{bin_dir}"
            );
        }
    }

    #[test]
    fn bins_of_one_file_are_added_to_a_hard_link_before_a_symlink() {
        assert_eq!(
            linked(
                &["ls", "rm", "cp", "cat", "other"],
                "pkg-1.0/{ bin }",
                false
            ),
            ["cat[]", "cp[Symlink ls, Symlink rm, Symlink other]"]
        );
    }

    #[test]
    fn a_hard_link_to_a_replaced_file_is_a_file_of_its_own() {
        assert_eq!(
            linked(&["ls", "cp", "multi"], "pkg-1.0/{ bin }", true),
            ["multi[Symlink ls]", "cp[]"]
        );
    }

    #[test]
    fn a_package_with_none_of_the_optional_bins_is_an_error() {
        let data = Data {
            bins: vec![BinInfo {
                name: "a".into(),
                required_features: vec!["feature".into()],
            }],
            ..Data::new("multicall".into(), "1.0.0".into(), None)
        };
        let target = "x86_64-unknown-linux-gnu";
        let target_data = TargetData {
            target: target.into(),
            triple: target.parse().unwrap(),
            meta: PkgMeta::default(),
        };
        let package = Fetched {
            bin: None,
            meta: PkgMeta::default(),
            files: Arc::new(
                ExtractDir::new(temp_dir(), UnpackLimit::DEFAULT).into_extracted_files(),
            ),
        };
        let res = bin_files(
            &data,
            &target_data,
            None,
            vec![package],
            Path::new("bin"),
            true,
        );
        assert!(res.is_err());
    }
}
