#![cfg_attr(test, allow(clippy::disallowed_methods))]

use std::{
    borrow::Cow,
    collections::BTreeSet,
    ffi::OsStr,
    fmt, iter,
    path::{Component, Path, PathBuf},
    sync::Arc,
};

use binstalk_types::{
    LinkKind, PackageFile, PackageFiles,
    bins::{Bins, is_valid_bin_name},
    cargo_toml_binstall::{PkgFmt, PkgMeta},
    errors::{Exn, Result, bail},
    fetcher::BinInfo,
    fs::{Fs, NamedTempFile, WriteDir},
    message,
};
use compact_str::CompactString;
use itertools::Itertools;
use leon::Template;
use normalize_path::NormalizePath;
use thiserror::Error as ThisError;
use tracing::{debug, error, info, warn};

mod rollback;
use rollback::Rollback;

mod shadow;
use shadow::{DEFAULT_PATHEXT, shadowing_file};

/// Kinds of errors raised by this crate, found in an error tree with
/// [`FrameExt::find`](binstalk_types::errors::FrameExt::find).
#[derive(Debug, ThisError)]
#[non_exhaustive]
pub enum Error {
    /// bin-dir configuration provided generates source path outside
    /// of the temporary dir.
    #[error(
        "bin-dir configuration provided generates source path outside of the temporary dir: {}", .0.display()
    )]
    InvalidSourceFilePath(Box<Path>),

    /// bin-dir configuration provided generates empty source path.
    #[error("bin-dir configuration provided generates empty source path")]
    EmptySourceFilePath,

    /// Bin file is not found.
    #[error("bin file {} not found", .0.display())]
    BinFileNotFound(Box<Path>),

    /// Bin name from the crate manifest is not a plain file name, so it
    /// would place the binary outside of the install dir.
    #[error("invalid bin name {0:?}: must be a plain file name")]
    InvalidBinName(CompactString),

    /// An alias has the name of a binary, or of another alias, of the crate,
    /// so installing it would replace that file.
    #[error("alias {0:?} clashes with a binary or another alias of the same name")]
    AliasClash(CompactString),
}

/// Return true if the path does not look outside of current dir
///
///  * `path` - must be normalized before passing to this function
fn is_valid_path(path: &Path) -> bool {
    !matches!(
        path.components().next(),
        // normalized path cannot have curdir or parentdir,
        // so checking prefix/rootdir is enough.
        Some(Component::Prefix(..) | Component::RootDir)
    )
}

/// Directories in the extracted archive that may hold the binaries of
/// `name`, in the order they are tried in.
///
/// SUPPORT.md lists these, see binstalk-fetchers' `support_md` test.
///
/// Make sure to update
/// fetchers::gh_crate_meta::hosting::{FULL_FILENAMES,
/// NOVERSION_FILENAMES} if you update this list.
pub fn possible_bin_dirs<'a>(
    name: &'a str,
    target: &'a str,
    version: &'a str,
) -> impl Iterator<Item = String> + 'a {
    let gen_possible_dirs: [for<'r> fn(&'r str, &'r str, &'r str) -> String; 8] = [
        |name, target, version| format!("{name}-{target}-v{version}"),
        |name, target, version| format!("{name}-{target}-{version}"),
        |name, target, version| format!("{name}-{version}-{target}"),
        |name, target, version| format!("{name}-v{version}-{target}"),
        |name, target, _version| format!("{name}-{target}"),
        // Ignore the following when updating hosting::{FULL_FILENAMES, NOVERSION_FILENAMES}
        |name, _target, version| format!("{name}-{version}"),
        |name, _target, version| format!("{name}-v{version}"),
        |name, _target, _version| name.to_string(),
    ];

    gen_possible_dirs
        .into_iter()
        .map(move |gen_possible_dir| gen_possible_dir(name, target, version))
}

/// The `bin-dir` template of a package without one: the first of [`possible_bin_dirs`]
/// that is in it, or else its [`PackageFiles::sole_root_dir`], as archives named in other
/// ways, such as `foo_1.2.3_x86_64-unknown-linux-gnu.tar.gz`, usually hold a dir named
/// like them.
fn infer_bin_dir_template(data: &Data, files: &dyn PackageFiles) -> Cow<'static, str> {
    let name = data.name;
    let target = data.target;
    let version = data.version;

    let default_bin_dir_template = Cow::Borrowed("{ bin }{ binary-ext }");

    possible_bin_dirs(name, target, version)
        .find(|dirname| files.has_dir(Path::new(&dirname)))
        .or_else(|| {
            // It is a file name in the archive, not a template.
            let mut dir = String::new();
            for c in files.sole_root_dir()?.to_str()?.chars() {
                if matches!(c, '\\' | '{' | '}') {
                    dir.push('\\');
                }
                dir.push(c);
            }
            Some(dir)
        })
        .map(|mut dir| {
            dir.reserve_exact(1 + default_bin_dir_template.len());
            dir += "/";
            dir += &default_bin_dir_template;
            Cow::Owned(dir)
        })
        // Fallback to no dir
        .unwrap_or(default_bin_dir_template)
}

/// The bins of a crate, found in its packages.
pub struct BinFiles(Vec<BinFile>);

/// A file in a package, with the bins that are installed from it.
struct BinFile {
    /// The file on disk.
    source: Arc<NamedTempFile>,
    /// Where the file is in the package.
    path: PathBuf,
    /// Installed from `source`.
    bin: Bin,
    /// The other bins of the same file, such as the names of a multicall binary. They
    /// are installed as links of this kind to `bin`, so that the file is stored once,
    /// even if the package is on another file system.
    links: Vec<(LinkKind, Bin)>,
}

/// Where a bin is installed.
struct Bin {
    /// With the extension.
    name: String,
    dest: PathBuf,
    /// A symlink to `dest`, which has the version in its name then.
    link: Option<PathBuf>,
    /// Extra symlinks in the install dir pointing at `dest`, like `link`,
    /// with the binary extension (e.g. `.exe` on Windows).
    ///
    /// They are created whether or not `link` is.
    aliases: Vec<PathBuf>,
}

impl Bin {
    fn new(data: &Data<'_>, name: &str, aliases: &[CompactString]) -> Result<Self> {
        // An alias becomes a file name in the install dir, just like a bin name.
        for name in iter::once(name).chain(aliases.iter().map(|alias| &**alias)) {
            if !is_valid_bin_name(name) {
                bail!(Error::InvalidBinName(name.into()));
            }
        }

        let binary_ext = data.binary_ext();
        // The extension is appended rather than set with [`PathBuf::set_extension`],
        // which would replace the part of the name after a dot.
        let path = |name: &str| data.install_path.join(format!("{name}{binary_ext}"));

        let (dest, link) = if data.no_symlinks {
            (path(name), None)
        } else {
            (path(&format!("{name}-v{}", data.version)), Some(path(name)))
        };

        Ok(Self {
            name: format!("{name}{binary_ext}"),
            dest,
            link,
            aliases: aliases.iter().map(|alias| path(alias)).collect(),
        })
    }

    /// The file name of this bin, then those of its aliases.
    fn names(&self) -> impl Iterator<Item = &str> {
        // Always created with a file name, from a `str`.
        let aliases = self
            .aliases
            .iter()
            .map(|alias| alias.file_name().unwrap().to_str().unwrap());
        iter::once(&*self.name).chain(aliases)
    }

    /// Target of the symlinks to `dest` created in the install dir.
    fn link_dest(&self) -> &Path {
        if cfg!(target_family = "unix") {
            Path::new(self.dest.file_name().unwrap())
        } else {
            &self.dest
        }
    }
}

/// The path in the package of the bin `bin`.
///
/// * `template` - the `bin-dir` template, rendering to the path of the bin in the
///   package, or to the dir holding it. If it is a dir in `files`, the bin is looked up
///   in it as `{ bin }{ binary-ext }`.
fn path_in_package(
    data: &Data<'_>,
    pkg_fmt: Option<PkgFmt>,
    template: &Template<'_>,
    files: &dyn PackageFiles,
    bin: &str,
) -> Result<PathBuf> {
    // The download is the binary itself, raw or compressed on its own.
    if pkg_fmt.is_some_and(PkgFmt::is_single_file) {
        return Ok(PkgFmt::SINGLE_FILE_NAME.into());
    }

    let binary_ext = data.binary_ext();
    let path = template.render(&Context {
        name: data.name,
        repo: data.repo,
        target: data.target,
        version: data.version,
        bin,
        binary_ext,

        target_related_info: data.target_related_info,
    })?;

    let mut path = Path::new(&path).normalize();

    if path.components().next().is_none() {
        bail!(Error::EmptySourceFilePath);
    }

    if !is_valid_path(&path) {
        bail!(Error::InvalidSourceFilePath(path.into()));
    }

    // `bin-dir` may name the dir holding the binary instead of the
    // binary itself. `bin` is a plain file name, so this cannot leave the dir.
    if files.has_dir(&path) {
        path.push(format!("{bin}{binary_ext}"));
    }

    Ok(path)
}

/// The files of the bins of `data` that are in `package`: all of them, or its own one.
///
/// Bins of the same file are installed as links to the first of them that is a file in
/// the package, or else a hard link, or else a symlink, so that symlinks in the package
/// stay symlinks.
///
/// The same file is the same stored [`PackageFile::source`], by [`Arc::ptr_eq`], so a
/// hard link to a file that a later entry replaced, as in a tar appended to, is a file
/// of its own.
fn find_in_package(data: &Data<'_>, package: &Package) -> Result<Vec<BinFile>> {
    let Package { meta, files, .. } = package;
    let files = &**files;
    let name = data.name;

    let bin_dir = meta
        .bin_dir
        .as_deref()
        .map(Cow::Borrowed)
        .unwrap_or_else(|| infer_bin_dir_template(data, files));
    let template = Template::parse(&bin_dir)?;

    let mut found: Vec<(PathBuf, PackageFile, Bin)> = Vec::with_capacity(data.bins.len());
    for info in data
        .bins
        .iter()
        .filter(|bin| package.bin.as_ref().is_none_or(|name| *name == bin.name))
    {
        let bin_name = &info.name;
        let aliases = meta
            .binary
            .get(bin_name)
            .map(|bin_meta| &*bin_meta.aliases)
            .unwrap_or_default();
        let bin = Bin::new(data, bin_name, aliases)?;
        let path = path_in_package(data, meta.pkg_fmt, &template, files, bin_name)?;

        if let Some(file) = files.package_file(&path) {
            if found.iter().any(|(other, ..)| *other == path) {
                bail!(message!(
                    "bin-dir configuration provided generates duplicate source path: {}",
                    path.display()
                ));
            }
            found.push((path, file, bin));
        } else if info.optional() {
            let features = info.required_features.iter().format(",");
            warn!(
                "When resolving {name} bin {bin_name} is not found. \
But since it requires features {features}, this bin is ignored."
            );
        } else {
            error!(
                "When resolving {name} bin {bin_name} is not found. \
This binary is not optional so it must be included in the archive, please contact with \
upstream to fix this issue."
            );
            bail!(Error::BinFileNotFound(path.into()));
        }
    }

    found.sort_by_key(|(_, file, _)| file.link_kind);

    let mut bin_files: Vec<BinFile> = Vec::with_capacity(found.len());
    for (path, PackageFile { source, link_kind }, bin) in found {
        match bin_files
            .iter_mut()
            .find(|file| Arc::ptr_eq(&file.source, &source))
        {
            // A bin that is a file in the package is linked to another one
            // only when both are the same entry, such as `a/tool` and
            // `b/tool` with `b` a symlink to `a`, so a hard link fits.
            Some(file) => file
                .links
                .push((link_kind.unwrap_or(LinkKind::HardLink), bin)),
            None => bin_files.push(BinFile {
                source,
                path,
                bin,
                links: Vec::new(),
            }),
        }
    }
    Ok(bin_files)
}

impl BinFile {
    /// All bins of the file, first the one that the others are links to.
    fn bins(&self) -> impl Iterator<Item = &Bin> {
        iter::once(&self.bin).chain(self.links.iter().map(|(_, bin)| bin))
    }

    /// Install `bin` from the file, then the links to it.
    ///
    /// The source is left where it is, as it may be installed by other
    /// crates in the same package too.
    fn install(&self, dir: &mut Rollback, overwrite: bool) -> Result<()> {
        #[cfg(unix)]
        self.source
            .file
            .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;

        let source = self.source.path();
        let dest = &self.bin.dest;
        debug!(
            overwrite,
            "Installing file '{}' from '{}' to '{}'",
            self.path.display(),
            source.display(),
            dest.display()
        );
        dir.install_file(source, dest, overwrite)?;

        for (kind, link) in &self.links {
            let link = &link.dest;
            match kind {
                LinkKind::Symlink => {
                    let to = self.bin.link_dest();
                    debug!(
                        overwrite,
                        "Create symlink '{}' pointing to '{}'",
                        link.display(),
                        to.display()
                    );
                    dir.install_symlink(to, link, overwrite)?;
                }
                LinkKind::HardLink => {
                    debug!(
                        overwrite,
                        "Create hard link '{}' to '{}'",
                        link.display(),
                        dest.display()
                    );
                    dir.install_file(dest, link, overwrite)?;
                }
            }
        }

        Ok(())
    }
}

impl BinFiles {
    /// Find the bins of `data` in `packages`. It is an error if one that is not optional
    /// is missing, or all of them are.
    pub fn new(data: &Data<'_>, packages: &[Package]) -> Result<Self> {
        let mut bin_files = Vec::new();
        for package in packages {
            bin_files.extend(find_in_package(data, package)?);
        }
        if bin_files.is_empty() {
            bail!(message!("none of the binaries is in the package"));
        }

        let this = Self(bin_files);
        this.check_aliases_unique()?;
        Ok(this)
    }

    /// Return `Err` if an alias has the same file name as a file installed for one of
    /// the bins (`dest` or `link`), or as another alias.
    fn check_aliases_unique(&self) -> Result<()> {
        let mut names: BTreeSet<&OsStr> = self
            .bins()
            .flat_map(|bin| iter::once(&bin.dest).chain(&bin.link))
            .filter_map(|path| path.file_name())
            .collect();

        self.bins()
            .flat_map(|bin| &bin.aliases)
            .try_for_each(|alias| {
                let name = alias.file_name().unwrap();
                if names.insert(name) {
                    Ok(())
                } else {
                    Err(Exn::from(Error::AliasClash(name.to_string_lossy().into())))
                }
            })
    }

    /// All bins, those that are links to another right after it.
    fn bins(&self) -> impl Iterator<Item = &Bin> {
        self.0.iter().flat_map(BinFile::bins)
    }

    /// Where the bins are installed, each on a new line.
    fn preview(&self) -> impl fmt::Display {
        fmt::from_fn(|f| {
            self.bins().try_for_each(|bin| {
                write!(f, "\n  - {} => {}", bin.name, bin.dest.display())?;
                if !bin.aliases.is_empty() {
                    let aliases = bin.names().skip(1);
                    write!(f, " (aliases: {})", aliases.format(", "))?;
                }
                Ok(())
            })
        })
    }

    /// The symlinks to bins that are named with the version, each on a new line. Empty
    /// if there are none.
    fn preview_links(&self) -> impl fmt::Display {
        fmt::from_fn(|f| {
            self.bins().try_for_each(|bin| {
                let Some(link) = &bin.link else {
                    return Ok(());
                };
                let (link, dest) = (link.display(), bin.link_dest().display());
                write!(f, "\n  - {} ({link} -> {dest})", bin.name)
            })
        })
    }
}

impl Bins for BinFiles {
    fn names(&self) -> Vec<CompactString> {
        self.bins().flat_map(Bin::names).map_into().collect()
    }

    fn sources(&self) -> Box<dyn Iterator<Item = (&str, &Path)> + Send + '_> {
        Box::new(
            self.0
                .iter()
                .map(|file| (&*file.bin.name, file.source.path())),
        )
    }

    fn log_preview(&self, fs: &dyn Fs, path: Option<&OsStr>, pathext: Option<&str>) {
        info!(
            "This will install the following binaries:{}",
            self.preview()
        );

        if self.bins().any(|bin| bin.link.is_some()) {
            info!(
                "And create (or update) the following symlinks:{}",
                self.preview_links()
            );
        }

        let Some(path) = path else {
            return;
        };
        let pathext = pathext.unwrap_or(DEFAULT_PATHEXT);
        for bin in self.bins() {
            // Always created in the install dir.
            let install_path = bin.dest.parent().unwrap();
            for name in bin.names() {
                if let Some(other) = shadowing_file(fs, path, pathext, install_path, name) {
                    warn!(
                        "{name} is also at {}, which PATH finds before the one installed to {}",
                        other.display(),
                        install_path.display(),
                    );
                }
            }
        }
    }

    fn install(&self, fs: &dyn Fs, dir: &dyn WriteDir, overwrite: bool) -> Result<()> {
        let mut dir = Rollback::new(fs, dir);

        for file in &self.0 {
            file.install(&mut dir, overwrite)?;
        }

        // `link` is only set without `--no-symlinks`, but the aliases are always created.
        // A hard link, or a copy, is made if creating a symlink fails.
        for bin in self.bins() {
            let dest = bin.link_dest();

            for link in bin.link.iter().chain(&bin.aliases) {
                debug!(
                    overwrite,
                    "Create link '{}' pointing to '{}'",
                    link.display(),
                    dest.display()
                );
                dir.install_symlink(dest, link, overwrite)?;
            }
        }

        dir.keep();
        Ok(())
    }
}

/// What the bins of a crate are found with.
pub struct Data<'a> {
    pub name: &'a str,
    pub target: &'a str,
    pub version: &'a str,
    pub repo: Option<&'a str>,
    /// The bins to find.
    pub bins: &'a [BinInfo],
    pub install_path: &'a Path,
    /// Install the bins under their names, instead of with the version and a symlink
    /// of that name.
    pub no_symlinks: bool,
    /// More target related info, it's recommend to provide the following keys:
    ///  - target_family,
    ///  - target_arch
    ///  - target_libc
    ///  - target_vendor
    pub target_related_info: &'a dyn leon::Values,
}

impl Data<'_> {
    /// The extension of bins, with the dot.
    fn binary_ext(&self) -> &'static str {
        if self.target.contains("windows") {
            ".exe"
        } else {
            ""
        }
    }
}

/// An extracted package of a crate.
#[derive(Debug)]
pub struct Package {
    /// The bin it is the package of, when each bin is in its own package because
    /// `pkg-url` contains `{ bin }`. `None` if it provides all of them.
    ///
    /// Optional bins whose package was not found have none.
    pub bin: Option<CompactString>,
    /// The metadata to find the bins in it with: that of the target, with the format of
    /// the package.
    pub meta: PkgMeta,
    /// Shared with other crates in the same package.
    pub files: Arc<dyn PackageFiles>,
}

#[derive(Clone)]
struct Context<'c> {
    name: &'c str,
    repo: Option<&'c str>,
    target: &'c str,
    version: &'c str,
    bin: &'c str,

    /// Filename extension on the binary, i.e. .exe on Windows, nothing otherwise
    binary_ext: &'c str,

    target_related_info: &'c dyn leon::Values,
}

impl leon::Values for Context<'_> {
    fn get_value<'s>(&'s self, key: &str) -> Option<Cow<'s, str>> {
        match key {
            "name" => Some(Cow::Borrowed(self.name)),
            "repo" => self.repo.map(Cow::Borrowed),
            "target" => Some(Cow::Borrowed(self.target)),
            "version" => Some(Cow::Borrowed(self.version)),
            "bin" => Some(Cow::Borrowed(self.bin)),
            "binary-ext" => Some(Cow::Borrowed(self.binary_ext)),
            // Soft-deprecated alias for binary-ext
            "format" => Some(Cow::Borrowed(self.binary_ext)),

            key => self.target_related_info.get_value(key),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use binstalk::fs::NativeFs;
    use binstalk_types::{cargo_toml_binstall::BinaryMeta, errors::FrameExt};

    use super::*;

    const LINUX: &str = "x86_64-unknown-linux-gnu";
    const WINDOWS: &str = "x86_64-pc-windows-msvc";

    /// The [`Error`] kind `res` failed with, if any.
    fn kind<T>(res: &Result<T>) -> Option<&Error> {
        res.as_ref().err()?.find()
    }

    fn temp_file() -> NamedTempFile {
        NativeFs::default()
            .write_dir(std::env::temp_dir())
            .create_temp_file()
            .unwrap()
    }

    /// The dirs and files of a package.
    #[derive(Debug, Default)]
    pub(crate) struct Files {
        sole_root_dir: Option<&'static str>,
        dirs: Vec<PathBuf>,
        files: BTreeMap<PathBuf, PackageFile>,
    }

    impl Files {
        /// No dirs, and an empty file of its own for each of `paths`.
        pub(crate) fn new(paths: &[&str]) -> Self {
            paths.iter().fold(Self::default(), |files, path| {
                files.with(path, Arc::new(temp_file()), None)
            })
        }

        fn with_dirs(dirs: &[&str]) -> Self {
            Self {
                dirs: dirs.iter().map(PathBuf::from).collect(),
                ..Self::default()
            }
        }

        fn with(
            mut self,
            path: &str,
            source: Arc<NamedTempFile>,
            link_kind: Option<LinkKind>,
        ) -> Self {
            let file = PackageFile { source, link_kind };
            self.files.insert(path.into(), file);
            self
        }

        /// Add `path`, the same file as `to`.
        pub(crate) fn link(self, path: &str, to: &str, kind: Option<LinkKind>) -> Self {
            let source = self.files[Path::new(to)].source.clone();
            self.with(path, source, kind)
        }
    }

    impl PackageFiles for Files {
        fn sole_root_dir(&self) -> Option<&OsStr> {
            self.sole_root_dir.map(OsStr::new)
        }

        fn has_dir(&self, path: &Path) -> bool {
            self.dirs.iter().any(|dir| dir == path)
        }

        fn package_file(&self, path: &Path) -> Option<PackageFile> {
            self.files.get(path).cloned()
        }
    }

    pub(crate) fn bin_infos(names: &[&str]) -> Vec<BinInfo> {
        names
            .iter()
            .map(|&name| BinInfo {
                name: name.into(),
                required_features: Vec::new(),
            })
            .collect()
    }

    pub(crate) fn data<'a>(bins: &'a [BinInfo], install_path: &'a Path) -> Data<'a> {
        Data {
            name: "mycrate",
            target: LINUX,
            version: "1.2.3",
            repo: None,
            bins,
            install_path,
            no_symlinks: true,
            target_related_info: &[("", ""); 0],
        }
    }

    /// A package of all bins, with the aliases of some of them.
    pub(crate) fn package(
        files: impl PackageFiles + 'static,
        aliases: &[(&str, &[&str])],
    ) -> Package {
        let binary = aliases.iter().map(|&(bin, aliases)| {
            let aliases = aliases.iter().copied().map(Into::into).collect();
            (bin.into(), BinaryMeta { aliases })
        });
        Package {
            bin: None,
            meta: PkgMeta {
                binary: binary.collect(),
                ..Default::default()
            },
            files: Arc::new(files),
        }
    }

    #[test]
    fn infer_bin_dir() {
        let data = Data {
            name: "foo",
            ..data(&[], Path::new("bin"))
        };
        let infer = |dirs: &[&str], sole_root_dir| {
            let files = Files {
                sole_root_dir,
                ..Files::with_dirs(dirs)
            };
            infer_bin_dir_template(&data, &files)
        };

        assert_eq!(infer(&[], None), "{ bin }{ binary-ext }");
        assert_eq!(
            infer(&["foo-x86_64-unknown-linux-gnu"], None),
            "foo-x86_64-unknown-linux-gnu/{ bin }{ binary-ext }"
        );
        // The dirs named after the crate come first.
        assert_eq!(
            infer(&["foo-v1.2.3"], Some("foo_1.2.3_x86_64-unknown-linux-gnu")),
            "foo-v1.2.3/{ bin }{ binary-ext }"
        );
        assert_eq!(
            infer(&[], Some("foo_1.2.3_x86_64-unknown-linux-gnu")),
            "foo_1.2.3_x86_64-unknown-linux-gnu/{ bin }{ binary-ext }"
        );

        // It is not a template.
        let template = infer(&[], Some(r"{ name }\"));
        assert_eq!(template, r"\{ name \}\\/{ bin }{ binary-ext }");
        assert_eq!(
            Template::parse(&template)
                .unwrap()
                .render(&[("bin", "foo"), ("binary-ext", "")])
                .unwrap(),
            r"{ name }\/foo"
        );
    }

    mod found {
        use super::*;

        fn find(bins: &[BinInfo], packages: &[Package]) -> Result<BinFiles> {
            BinFiles::new(&data(bins, Path::new("bin")), packages)
        }

        #[test]
        fn missing_bin_is_an_error() {
            let res = find(
                &bin_infos(&["there", "mybin"]),
                &[package(Files::new(&["there"]), &[])],
            );
            assert!(
                matches!(kind(&res), Some(Error::BinFileNotFound(path)) if **path == *Path::new("mybin"))
            );
        }

        #[test]
        fn missing_optional_bins_are_left_out_unless_all_are() {
            let mut bins = bin_infos(&["there", "mybin"]);
            bins[1].required_features.push("feature".into());
            let package = || package(Files::new(&["there"]), &[]);

            assert_eq!(find(&bins, &[package()]).unwrap().names(), ["there"]);
            assert!(find(&bins[1..], &[package()]).is_err());
        }

        #[test]
        fn a_package_of_one_bin_has_no_others() {
            let package = |bin: &str| Package {
                bin: Some(bin.into()),
                ..package(Files::new(&[bin]), &[])
            };
            let bins = bin_infos(&["a", "b"]);
            let found = find(&bins, &[package("a"), package("b")]).unwrap();
            assert_eq!(found.names(), ["a", "b"]);
        }

        #[test]
        fn the_bin_of_a_single_file_package_is_that_file() {
            let mut package = package(Files::new(&[PkgFmt::SINGLE_FILE_NAME]), &[]);
            package.meta.pkg_fmt = Some(PkgFmt::Gz);
            let found = find(&bin_infos(&["mybin"]), &[package]).unwrap();
            assert_eq!(found.names(), ["mybin"]);
        }

        #[test]
        fn bins_must_not_have_the_same_path() {
            let package = Package {
                meta: PkgMeta {
                    bin_dir: Some("mybin".into()),
                    ..Default::default()
                },
                ..package(Files::new(&["mybin"]), &[])
            };
            let err = find(&bin_infos(&["a", "b"]), &[package]).err().unwrap();
            assert!(
                format!("{err:?}").contains("generates duplicate source path: mybin"),
                "{err:?}"
            );
        }
    }

    mod aliases {
        use super::*;

        const INSTALL_PATH: &str = "/home/user/.cargo/bin";

        fn new_bin(target: &str, no_symlinks: bool, aliases: &[&str]) -> Result<Bin> {
            let data = Data {
                target,
                no_symlinks,
                ..data(&[], Path::new(INSTALL_PATH))
            };
            let aliases: Vec<CompactString> = aliases.iter().copied().map(Into::into).collect();
            Bin::new(&data, "mycrate", &aliases)
        }

        fn bin(target: &str, no_symlinks: bool, aliases: &[&str]) -> Bin {
            new_bin(target, no_symlinks, aliases).unwrap()
        }

        #[test]
        fn aliases_are_named_alongside_the_binary() {
            let bin = bin(LINUX, true, &["mcr", "myc"]);

            assert!(bin.link.is_none());
            assert_eq!(bin.dest, Path::new("/home/user/.cargo/bin/mycrate"));
            assert_eq!(
                bin.aliases,
                [
                    Path::new("/home/user/.cargo/bin/mcr"),
                    Path::new("/home/user/.cargo/bin/myc"),
                ]
            );
        }

        #[test]
        fn names_and_preview_have_the_links_and_aliases() {
            let files = Files::new(&["mycrate"]).link("link", "mycrate", None);
            let package = package(files, &[("mycrate", &["mcr", "my"]), ("link", &["myc"])]);
            let bins = bin_infos(&["mycrate", "link"]);
            let bins = BinFiles::new(&data(&bins, Path::new("bin")), &[package]).unwrap();

            assert_eq!(bins.names().join(" "), "mycrate mcr my link myc");
            assert_eq!(
                bins.preview().to_string().replace('\\', "/"),
                "\n  - mycrate => bin/mycrate (aliases: mcr, my)\
                 \n  - link => bin/link (aliases: myc)"
            );
            assert_eq!(bins.preview_links().to_string(), "");
        }

        #[test]
        fn aliases_do_not_depend_on_the_versioned_link() {
            let bin = bin(LINUX, false, &["mcr"]);

            assert_eq!(
                bin.link.as_deref(),
                Some(Path::new("/home/user/.cargo/bin/mycrate"))
            );
            assert_eq!(bin.dest, Path::new("/home/user/.cargo/bin/mycrate-v1.2.3"));
            assert_eq!(bin.aliases, [Path::new("/home/user/.cargo/bin/mcr")]);

            let bins = BinFiles(vec![BinFile {
                source: Arc::new(temp_file()),
                path: "mycrate".into(),
                bin,
                links: Vec::new(),
            }]);
            assert_eq!(
                bins.preview_links().to_string(),
                "\n  - mycrate (/home/user/.cargo/bin/mycrate -> mycrate-v1.2.3)"
            );
        }

        #[test]
        fn aliases_get_the_windows_binary_extension() {
            let bin = bin(WINDOWS, true, &["mcr", "mcr.v2"]);
            assert_eq!(bin.dest, Path::new("/home/user/.cargo/bin/mycrate.exe"));
            assert_eq!(
                bin.aliases,
                [
                    Path::new("/home/user/.cargo/bin/mcr.exe"),
                    // The extension is appended, not replacing `.v2`.
                    Path::new("/home/user/.cargo/bin/mcr.v2.exe"),
                ]
            );
        }

        #[test]
        fn aliases_must_not_clash() {
            let find = |no_symlinks, a: &[&str], b: &[&str]| {
                let bins = bin_infos(&["a", "b"]);
                let data = Data {
                    no_symlinks,
                    ..data(&bins, Path::new(INSTALL_PATH))
                };
                let package = package(Files::new(&["a", "b"]), &[("a", a), ("b", b)]);
                BinFiles::new(&data, &[package])
            };

            find(true, &["x"], &["y"]).unwrap();

            for (no_symlinks, a, b) in [
                // An alias named like the versioned file of a binary
                (false, &["a-v1.2.3"], &[][..]),
                // ... or like the link to it
                (false, &["x"], &["a"]),
                // An alias of a binary named like another binary
                (true, &["b"], &[]),
                // ... or like itself
                (true, &["a"], &[]),
                // Two binaries with the same alias
                (true, &["x"], &["x"]),
            ] {
                let res = find(no_symlinks, a, b);
                assert!(
                    matches!(kind(&res), Some(Error::AliasClash(_))),
                    "{a:?} {b:?}"
                );
            }
        }

        #[test]
        fn aliases_must_be_plain_file_names() {
            for alias in ["", "..", "../mcr", "sub/mcr", "/usr/bin/mcr", "C:mcr"] {
                let res = new_bin(LINUX, false, &["mcr", alias]);
                assert!(
                    matches!(kind(&res), Some(Error::InvalidBinName(name)) if name == alias),
                    "{alias:?}: {:?}",
                    res.map(|bin| bin.aliases)
                );
            }
        }

        /// Aliases are relative symlinks to the installed binary, so that the
        /// install dir can be moved or copied without breaking them.
        #[cfg(unix)]
        #[test]
        fn aliases_are_relative_symlinks() {
            use std::fs;

            for (no_symlinks, target) in [(true, "mycrate"), (false, "mycrate-v1.2.3")] {
                let install = tempfile::TempDir::new().unwrap();
                let install = install.path();
                let files = Files::new(&["mycrate"]);
                fs::write(files.files[Path::new("mycrate")].source.path(), b"bin").unwrap();

                let bins = bin_infos(&["mycrate"]);
                let data = Data {
                    no_symlinks,
                    ..data(&bins, install)
                };
                let bins =
                    BinFiles::new(&data, &[package(files, &[("mycrate", &["mcr"])])]).unwrap();
                let native = &NativeFs::default();
                let dir = &native.write_dir(install);
                bins.install(native, dir, true).unwrap();

                let alias = install.join("mcr");
                assert_eq!(fs::read_link(&alias).unwrap(), Path::new(target));
                if !no_symlinks {
                    assert_eq!(
                        fs::read_link(install.join("mycrate")).unwrap(),
                        Path::new(target)
                    );
                }
                assert_eq!(fs::read(&alias).unwrap(), b"bin");

                // Installing again over an existing alias is fine.
                bins.install(native, dir, true).unwrap();
                assert_eq!(fs::read(&alias).unwrap(), b"bin");
            }
        }
    }

    mod bin_dir {
        use super::*;

        /// The path of binary `mybin` in a package of the format `pkg_fmt`, with `bin-dir`
        /// set to `bin_dir`, and `dirs` as its only dirs.
        fn path(pkg_fmt: Option<PkgFmt>, bin_dir: &str, target: &str, dirs: &[&str]) -> PathBuf {
            let data = Data {
                target,
                ..data(&[], Path::new("bin"))
            };
            let template = Template::parse(bin_dir).unwrap();
            path_in_package(&data, pkg_fmt, &template, &Files::with_dirs(dirs), "mybin").unwrap()
        }

        fn source_path(bin_dir: &str, target: &str, dirs: &[&str]) -> PathBuf {
            path(None, bin_dir, target, dirs)
        }

        #[test]
        fn single_file_formats_install_the_download_itself() {
            let source = |pkg_fmt| {
                path(
                    Some(pkg_fmt),
                    "mycrate-dir/{ bin }{ binary-ext }",
                    LINUX,
                    &[],
                )
            };

            // The file the download was decompressed to is the binary, and
            // `bin-dir` is not used, since there is no archive to look in.
            for pkg_fmt in [
                PkgFmt::Bin,
                PkgFmt::Gz,
                PkgFmt::Bz2,
                PkgFmt::Xz,
                PkgFmt::Zst,
            ] {
                assert_eq!(
                    source(pkg_fmt),
                    Path::new(PkgFmt::SINGLE_FILE_NAME),
                    "{pkg_fmt}"
                );
            }

            assert_eq!(source(PkgFmt::Tgz), Path::new("mycrate-dir/mybin"));
        }

        #[test]
        fn file_path_is_used_as_is() {
            assert_eq!(
                source_path(
                    "{ name }-{ target }/{ bin }{ binary-ext }",
                    LINUX,
                    &["mycrate-x86_64-unknown-linux-gnu"]
                ),
                Path::new("mycrate-x86_64-unknown-linux-gnu/mybin")
            );
            assert_eq!(
                source_path("{ bin }-{ target }{ binary-ext }", WINDOWS, &[]),
                Path::new("mybin-x86_64-pc-windows-msvc.exe")
            );
        }

        #[test]
        fn dir_path_gets_the_bin_file_name() {
            for bin_dir in ["{ name }-{ target }", "{ name }-{ target }/"] {
                assert_eq!(
                    source_path(bin_dir, LINUX, &["mycrate-x86_64-unknown-linux-gnu"]),
                    Path::new("mycrate-x86_64-unknown-linux-gnu/mybin")
                );
            }
            assert_eq!(
                source_path("{ name }/bin", WINDOWS, &["mycrate", "mycrate/bin"]),
                Path::new("mycrate/bin/mybin.exe")
            );
        }

        /// A binary in a dir of the same name, e.g. `mybin/mybin`.
        #[test]
        fn dir_named_like_the_bin() {
            assert_eq!(
                source_path("{ bin }", LINUX, &["mybin"]),
                Path::new("mybin/mybin")
            );
        }

        #[test]
        fn missing_path_is_used_as_is() {
            assert_eq!(
                source_path("{ name }-{ target }", LINUX, &[]),
                Path::new("mycrate-x86_64-unknown-linux-gnu")
            );
        }
    }

    mod links {
        use super::*;

        /// The bins `bins` of `files`, as the names of the bin of each file and its links.
        fn linked(files: Files, bins: &[&str]) -> Vec<String> {
            let package = package(files, &[]);
            let bins = bin_infos(bins);
            let linked = BinFiles::new(&data(&bins, Path::new("bin")), &[package]).unwrap();

            let tree = |file: &BinFile| {
                let links = file
                    .links
                    .iter()
                    .map(|(kind, link)| format!("{kind:?} {}", link.name));
                format!("{}[{}]", file.bin.name, links.format(", "))
            };
            linked.0.iter().map(tree).collect()
        }

        fn multicall() -> Files {
            Files::new(&["multi", "cat"])
                .link("ls", "multi", Some(LinkKind::Symlink))
                .link("rm", "multi", Some(LinkKind::Symlink))
                .link("cp", "multi", Some(LinkKind::HardLink))
        }

        #[test]
        fn bins_of_one_file_are_linked_to_the_one_most_a_file() {
            assert_eq!(
                linked(multicall(), &["ls", "rm", "cp", "cat", "multi"]),
                ["cat[]", "multi[HardLink cp, Symlink ls, Symlink rm]"]
            );
            assert_eq!(
                linked(multicall(), &["ls", "rm", "cp", "cat"]),
                ["cat[]", "cp[Symlink ls, Symlink rm]"]
            );
        }

        #[test]
        fn a_hard_link_to_a_replaced_file_is_a_file_of_its_own() {
            let files = multicall().with("multi", Arc::new(temp_file()), None).link(
                "ls",
                "multi",
                Some(LinkKind::Symlink),
            );
            assert_eq!(
                linked(files, &["ls", "cp", "multi"]),
                ["multi[Symlink ls]", "cp[]"]
            );
        }

        /// Bins of the same file in the package are installed as links to
        /// one of them, of their kind, clobbering or not.
        #[test]
        #[cfg(unix)]
        fn links_are_installed_as_links() {
            use std::{fs, io, os::unix::fs::MetadataExt};

            let install = tempfile::TempDir::new().unwrap();
            let install = install.path();
            let files = Files::new(&["multi"])
                .link("ls", "multi", Some(LinkKind::HardLink))
                .link("cat", "multi", None)
                .link("rm", "multi", Some(LinkKind::Symlink))
                .link("cp", "multi", Some(LinkKind::Symlink));
            let source = files.files[Path::new("multi")].source.clone();
            fs::write(source.path(), b"bin").unwrap();

            let names = ["multi", "cat", "ls", "rm", "cp"];
            let bins = bin_infos(&names);
            let bins = BinFiles::new(&data(&bins, install), &[package(files, &[])]).unwrap();
            assert_eq!(bins.names(), names);

            let ino = |path: &Path| fs::metadata(path).unwrap().ino();
            let native = NativeFs::default();

            for overwrite in [true, false] {
                for name in names {
                    let _ = fs::remove_file(install.join(name));
                }
                bins.install(&native, &native.write_dir(install), overwrite)
                    .unwrap();

                for name in names {
                    let path = install.join(name);
                    assert_eq!(fs::read(&path).unwrap(), b"bin", "{name} {overwrite}");
                    assert_eq!(
                        ino(&path),
                        ino(&install.join("multi")),
                        "{name} {overwrite}"
                    );
                    let link = fs::read_link(&path).ok();
                    let expected = matches!(name, "rm" | "cp").then(|| "multi".into());
                    assert_eq!(link, expected, "{name} {overwrite}");
                }
            }

            // Nothing is replaced without clobbering, a link neither.
            for name in names {
                fs::remove_file(install.join(name)).unwrap();
            }
            fs::write(install.join("cat"), b"cat").unwrap();
            let res = bins.install(&native, &native.write_dir(install), false);
            assert!(
                res.as_ref()
                    .err()
                    .and_then(|err| err.find::<io::Error>())
                    .is_some_and(|err| err.kind() == io::ErrorKind::AlreadyExists),
                "{res:?}"
            );
            assert!(!install.join("multi").exists());
            assert_eq!(fs::read(install.join("cat")).unwrap(), b"cat");
        }
    }
}
