//! The binaries to install from the packages a [`Found`] fetched.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{BTreeSet, HashMap, hash_map::Entry},
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};

use binstalk_bins::{BinFile, PackageFile, PackageFiles};
use binstalk_downloader::download::{ExtractedFiles, StoredFile};
use binstalk_types::{
    errors::{FrameExt, Result, bail},
    message,
};
use compact_str::CompactString;
use itertools::Itertools;
use leon::Template;
use tempfile::NamedTempFile;
use tokio::task::spawn_blocking;
use tracing::{debug, error, warn};

use crate::{Data, Fetched, Found, TargetArchOverride, TargetDataErased};

impl dyn Found + '_ {
    /// Fetch the package, as [`Found::fetch_and_extract`] does, and find the
    /// binaries of [`Data::with_bins`] in it, to be installed to
    /// `install_path`. A missing one is an error, unless it is optional.
    ///
    /// The bins of the same file in the package, such as a multicall binary
    /// under several names, are added to one of them, see
    /// [`binstalk_bins::link_bins`]. The file of each other bin is copied
    /// out of the package to a temporary file of its own, next to it, so
    /// that the package can be removed once no crate needs it any more,
    /// see [`FetchContext::clear_packages`](crate::FetchContext::clear_packages).
    ///
    /// Can return an empty `Vec` if all of them are optional and none is in
    /// the package.
    pub async fn fetch_bins(
        &mut self,
        dst: &Path,
        install_path: &Path,
        no_symlinks: bool,
    ) -> Result<Vec<BinFile>> {
        let packages = self.fetch_and_extract(dst).await?;
        debug!("packages = {packages:#?}");

        let found = FoundInfo {
            data: self.data().clone(),
            target: self.target().into(),
            target_data: self.target_data().clone(),
            target_arch: self.resolved_target_arch().map(Into::into),
            install_path: install_path.into(),
            no_symlinks,
        };
        // Copying the files is blocking.
        spawn_blocking(move || {
            let mut bin_files = Vec::new();
            for package in packages {
                bin_files.extend(found.bin_files(package)?);
            }
            Ok(bin_files)
        })
        .await
        .map_err(io::Error::from)?
    }
}

/// What [`dyn Found::fetch_bins`] needs of it, owned to find the binaries
/// on a blocking thread.
struct FoundInfo {
    data: Arc<Data>,
    target: CompactString,
    target_data: Arc<TargetDataErased>,
    target_arch: Option<CompactString>,
    install_path: PathBuf,
    no_symlinks: bool,
}

impl FoundInfo {
    /// The bin files of `package`, of the binaries of [`Data::with_bins`]
    /// in it: all of them, or its own one.
    fn bin_files(&self, package: Fetched) -> Result<Vec<BinFile>> {
        let extracted = &package.extracted;
        let files = BinSources::new(
            extracted.files(),
            extracted.dir(),
            self.data.context.keep_extracted,
        );

        // `bin-dir` must use the same `{ target-arch }` as the URL the
        // package was found at.
        let target_related_info = TargetArchOverride {
            values: &self.target_data.target_related_info,
            target_arch: self.target_arch.as_deref(),
        };
        let bin_data = binstalk_bins::Data {
            name: &self.data.name,
            target: &self.target,
            version: &self.data.version,
            repo: self.data.repo.as_deref(),
            meta: package.meta,
            install_path: &self.install_path,
            target_related_info: &target_related_info,
        };

        let bin_dir = bin_data
            .meta
            .bin_dir
            .as_deref()
            .map(Cow::Borrowed)
            .unwrap_or_else(|| {
                let sole_root_dir = files
                    .files
                    .get_dir(Path::new("."))
                    .and_then(|names| names.exactly_one().ok())
                    .filter(|name| files.has_dir(Path::new(name)))
                    .and_then(|name| name.to_str());
                binstalk_bins::infer_bin_dir_template(&bin_data, &files, sole_root_dir)
            });
        let template = Template::parse(&bin_dir)?;

        let name = &self.data.name;
        let bins = self
            .data
            .bins
            .iter()
            .filter(|bin| package.bin.as_deref().is_none_or(|name| name == bin.name));
        let mut bin_files = Vec::with_capacity(self.data.bins.len());
        for bin in bins {
            let aliases = bin_data
                .meta
                .binary
                .get(bin.name.as_str())
                .map(|bin_meta| &*bin_meta.aliases)
                .unwrap_or_default();
            let res = BinFile::new(
                &bin_data,
                &bin.name,
                &template,
                &files,
                self.no_symlinks,
                aliases,
            );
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
}

/// The files of an extracted package, with the content of each file a bin
/// is installed from copied to a temporary file of its own in `dir`, once,
/// so that names of the same file share it.
struct BinSources<'a> {
    files: &'a ExtractedFiles,
    dir: &'a Path,
    keep: bool,
    /// By the stored file they are a copy of.
    copies: RefCell<HashMap<*const StoredFile, Arc<NamedTempFile>>>,
}

impl<'a> BinSources<'a> {
    fn new(files: &'a ExtractedFiles, dir: &'a Path, keep: bool) -> Self {
        Self {
            files,
            dir,
            keep,
            copies: RefCell::default(),
        }
    }
}

impl PackageFiles for BinSources<'_> {
    fn has_dir(&self, path: &Path) -> bool {
        self.files.has_dir(path)
    }

    fn package_file(&self, path: &Path) -> io::Result<Option<PackageFile>> {
        let Some((stored, link_kind)) = self.files.package_file(path) else {
            return Ok(None);
        };
        let source = match self.copies.borrow_mut().entry(Arc::as_ptr(stored)) {
            Entry::Occupied(copy) => copy.get().clone(),
            Entry::Vacant(entry) => entry
                .insert(Arc::new(copy_to_temp_file(stored, self.dir, self.keep)?))
                .clone(),
        };
        Ok(Some(PackageFile { source, link_kind }))
    }
}

/// A copy of `stored` in a temporary file in `dir`, kept if `keep`.
fn copy_to_temp_file(stored: &StoredFile, dir: &Path, keep: bool) -> io::Result<NamedTempFile> {
    // A plain file, which `tempfile` would mark temporary on Windows, for
    // the bin installed as a hard link to it.
    let mut file = tempfile::Builder::new()
        .disable_cleanup(keep)
        .make_in(dir, |path| File::create_new(path))?;
    stored.copy_to(file.as_file_mut())?;

    // Held open only for reading, or a bin installed as a hard link to it
    // can't be run while it is (ETXTBSY).
    let (file, path) = file.into_parts();
    drop(file);
    Ok(NamedTempFile::from_parts(File::open(&path)?, path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use binstalk_bins as bins;
    use binstalk_downloader::download::{EntryName, ExtractDir, ExtractFs, UnpackLimit};
    use binstalk_types::cargo_toml_binstall::PkgMeta;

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
        let tmp = binstalk_types::TempDir::new().unwrap();
        let name = |name: &str| EntryName::new(Path::new(name)).unwrap();
        let pkg = tmp.path().join("pkg");
        let mut dir = ExtractDir::new(&pkg, UnpackLimit::DEFAULT);
        let write = |dir: &mut ExtractDir, path: &str, content: &[u8]| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(async {
                dir.write_file(&name(path), &mut &*content).await.unwrap();
                dir.finish().await.unwrap();
            });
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
        let files = BinSources::new(&files, &pkg, false);

        let data = bins::Data {
            name: "multicall",
            target: "x86_64-unknown-linux-gnu",
            version: "1.0.0",
            repo: None,
            meta: PkgMeta::default(),
            install_path: &tmp.path().join("bin"),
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
        // The package, and a copy of each file installed from.
        let copies = std::fs::read_dir(&pkg).unwrap().count() - 1;
        assert_eq!(copies, linked.len());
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
}
