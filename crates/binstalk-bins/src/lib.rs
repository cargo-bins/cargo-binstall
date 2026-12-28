#![cfg_attr(test, allow(clippy::disallowed_methods))]

use std::{
    borrow::Cow,
    collections::BTreeSet,
    ffi::{OsStr, OsString},
    fmt, iter, mem,
    path::{self, Component, Path, PathBuf},
    sync::Arc,
};

pub use binstalk_types::{LinkKind, PackageFile, PackageFiles};
use binstalk_types::{
    bins::Bins,
    cargo_toml_binstall::{PkgFmt, PkgMeta},
    errors::{Exn, OptionExt, Result, bail},
    fs::{Fs, NamedTempFile, WriteDir},
};
use compact_str::{CompactString, format_compact};
use itertools::Itertools;
use leon::Template;
use normalize_path::NormalizePath;
use thiserror::Error as ThisError;
use tracing::{debug, info, warn};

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

    /// `binary.NAME` is set for a binary the crate does not have.
    #[error("`binary.{0}` is set, but the crate has no binary named {0}")]
    UnknownBinary(CompactString),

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

/// Return true if `name` is safe to use as a file name inside the install dir.
///
/// Bin names come from the crate's `Cargo.toml`, which is controlled by the
/// crate publisher, so they must not contain anything that lets
/// `install_path.join(name)` escape `install_path`: path separators of any
/// platform, `.`/`..`, drive prefixes (`C:`) or NUL.
///
/// The check is the same on every platform so that a name rejected on
/// Windows is also rejected on unix and vice versa.
pub fn is_valid_bin_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && matches!(
            Path::new(name).components().collect::<Vec<_>>().as_slice(),
            [Component::Normal(_)]
        )
}

/// Return `Err` if an alias of any of `bin_files` has the same file name as
/// a file installed for one of the binaries (`dest` or `link`), or as
/// another alias.
pub fn check_aliases_unique(bin_files: &[BinFile]) -> Result<()> {
    let bin_files = || bin_files.iter().flat_map(BinFile::iter);
    let mut names: BTreeSet<&OsStr> = bin_files()
        .flat_map(|bin| iter::once(&bin.dest).chain(&bin.link))
        .filter_map(|path| path.file_name())
        .collect();

    bin_files()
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

/// `bin_files`, with the bins of the same file in the package, such as a
/// multicall binary under several names, added with [`BinFile::add_link`] to
/// one of them, so that they are installed as links to it.
///
/// The same file is the same stored [`PackageFile::source`], by
/// [`Arc::ptr_eq`], so a hard link to a file that a later entry replaced,
/// as in a tar appended to, is a file of its own.
///
/// That one is the first that is a file in the package, or else a hard link,
/// or else a symlink, so that symlinks in the package stay symlinks.
pub fn link_bins(mut bin_files: Vec<BinFile>) -> Vec<BinFile> {
    bin_files.sort_by_key(BinFile::link_kind);

    let mut roots: Vec<BinFile> = Vec::with_capacity(bin_files.len());
    for bin in bin_files {
        match roots
            .iter_mut()
            .find(|root| Arc::ptr_eq(&root.source, &bin.source))
        {
            Some(root) => root.add_link(bin),
            None => roots.push(bin),
        }
    }
    roots
}

/// Path of the file `name` with `binary_ext` appended, in `install_path`.
///
/// The extension is appended rather than set with [`PathBuf::set_extension`],
/// which would replace the part of `name` after a dot.
fn install_file_path(install_path: &Path, name: &str, binary_ext: &str) -> PathBuf {
    install_path.join(bin_file_name(name, binary_ext))
}

/// `name` with `binary_ext` appended.
fn bin_file_name(name: &str, binary_ext: &str) -> OsString {
    let mut file_name = OsString::with_capacity(name.len() + binary_ext.len());
    file_name.push(name);
    file_name.push(binary_ext);
    file_name
}

/// Directories in the extracted archive that may hold the binaries of
/// `name`, in the order [`infer_bin_dir_template`] tries them.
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

/// Must be called after the archive is downloaded and extracted.
/// This function might uses blocking I/O.
///
/// * `sole_root_dir` - the name of the only entry at the top of the
///   extracted archive, if it is a dir. It is tried after
///   [`possible_bin_dirs`], as archives named in other ways, such as
///   `foo_1.2.3_x86_64-unknown-linux-gnu.tar.gz`, usually hold a dir named
///   like them.
pub fn infer_bin_dir_template(
    data: &Data,
    files: &dyn PackageFiles,
    sole_root_dir: Option<&str>,
) -> Cow<'static, str> {
    let name = data.name;
    let target = data.target;
    let version = data.version;

    let default_bin_dir_template = Cow::Borrowed("{ bin }{ binary-ext }");

    possible_bin_dirs(name, target, version)
        .find(|dirname| files.has_dir(Path::new(&dirname)))
        .or_else(|| {
            // It is a file name in the archive, not a template.
            let mut dir = String::new();
            for c in sole_root_dir?.chars() {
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

pub struct BinFile {
    pub base_name: CompactString,
    /// The binary, on disk.
    source: Arc<NamedTempFile>,
    /// Where the binary is in the package.
    pub archive_source_path: PathBuf,
    pub dest: PathBuf,
    pub link: Option<PathBuf>,
    /// Extra symlinks in the install dir pointing at `dest`, like `link`,
    /// with the binary extension (e.g. `.exe` on Windows).
    ///
    /// They are created whether or not `link` is.
    pub aliases: Vec<PathBuf>,
    /// How the binary is a link in the package, if it is one.
    link_kind: Option<LinkKind>,
    /// The bins of the same file in the package, installed with this one as
    /// links to it, of their [`BinFile::link_kind`], or hard links.
    links: Vec<BinFile>,
}

impl BinFile {
    /// * `tt` - the `bin-dir` template, rendering to the path of the binary
    ///   in the extracted archive, or to the dir holding it.
    /// * `files` - the extracted package. If the rendered `tt` is a dir in
    ///   it, the binary is looked up in it as `{ bin }{ binary-ext }`. The
    ///   binary is installed from the file found, and if there is none, this
    ///   returns [`Error::BinFileNotFound`].
    pub fn new(
        data: &Data<'_>,
        base_name: &str,
        tt: &Template<'_>,
        files: &dyn PackageFiles,
        no_symlinks: bool,
        aliases: &[CompactString],
    ) -> Result<Self> {
        if !is_valid_bin_name(base_name) {
            bail!(Error::InvalidBinName(base_name.into()));
        }
        // An alias becomes a file name in the install dir, just like a bin name.
        if let Some(alias) = aliases.iter().find(|alias| !is_valid_bin_name(alias)) {
            bail!(Error::InvalidBinName(alias.clone()));
        }

        let binary_ext = if data.target.contains("windows") {
            ".exe"
        } else {
            ""
        };

        let ctx = Context {
            name: data.name,
            repo: data.repo,
            target: data.target,
            version: data.version,
            bin: base_name,
            binary_ext,

            target_related_info: data.target_related_info,
        };

        // The download is the binary itself, raw or compressed on its own.
        let is_single_file = data.meta.pkg_fmt.is_some_and(PkgFmt::is_single_file);

        let archive_source_path = if is_single_file {
            PkgFmt::SINGLE_FILE_NAME.into()
        } else {
            // Generate install paths
            // Source path is the download dir + the generated binary path
            let path = tt.render(&ctx)?;

            let mut path_normalized = Path::new(&path).normalize();

            if path_normalized.components().next().is_none() {
                bail!(Error::EmptySourceFilePath);
            }

            if !is_valid_path(&path_normalized) {
                bail!(Error::InvalidSourceFilePath(path_normalized.into()));
            }

            // `bin-dir` may name the dir holding the binary instead of the
            // binary itself. `base_name` is a plain file name, so this
            // cannot leave the dir.
            if files.has_dir(&path_normalized) {
                path_normalized.push(bin_file_name(base_name, binary_ext));
            }

            path_normalized
        };

        // Destination at install dir + base-name{.extension}
        let dest = install_file_path(data.install_path, ctx.bin, binary_ext);

        let (dest, link) = if no_symlinks {
            (dest, None)
        } else {
            // Destination path is the install dir + base-name-version{.extension}
            let dest_file_path_with_ver = format!("{}-v{}{}", ctx.bin, ctx.version, ctx.binary_ext);
            let dest_with_ver = data.install_path.join(dest_file_path_with_ver);

            (dest_with_ver, Some(dest))
        };

        let aliases = aliases
            .iter()
            .map(|alias| install_file_path(data.install_path, alias, binary_ext))
            .collect();

        let PackageFile { source, link_kind } = files
            .package_file(&archive_source_path)
            .ok_or_raise_else(|| Error::BinFileNotFound((&*archive_source_path).into()))?;

        Ok(Self {
            base_name: format_compact!("{base_name}{binary_ext}"),
            source,
            archive_source_path,
            dest,
            link,
            aliases,
            link_kind,
            links: Vec::new(),
        })
    }

    fn preview_bin(&self) -> impl fmt::Display + '_ {
        struct PreviewBin<'a> {
            base_name: &'a str,
            dest: path::Display<'a>,
            aliases: &'a [PathBuf],
        }

        impl fmt::Display for PreviewBin<'_> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{} => {}", self.base_name, self.dest)?;
                if !self.aliases.is_empty() {
                    let names = self.aliases.iter().map(|alias| {
                        // Aliases are always created with a file name.
                        alias.file_name().unwrap().display()
                    });
                    write!(f, " (aliases: {})", names.format(", "))?;
                }
                Ok(())
            }
        }

        PreviewBin {
            base_name: &self.base_name,
            dest: self.dest.display(),
            aliases: &self.aliases,
        }
    }

    /// Only with a link, so not with `--no-symlinks`.
    fn preview_link(&self) -> Option<impl fmt::Display + '_> {
        self.link.as_ref().map(|link| LazyFormat {
            base_name: &self.base_name,
            source: link.display(),
            dest: self.link_dest().display(),
        })
    }

    /// Where the binary is on disk.
    pub fn source(&self) -> &Path {
        self.source.path()
    }

    fn pre_install_bin(&self) -> Result<&Path> {
        #[cfg(unix)]
        self.source
            .file
            .set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o755))?;

        Ok(self.source())
    }

    /// How the binary is a link in the package, if it is one.
    pub fn link_kind(&self) -> Option<LinkKind> {
        self.link_kind
    }

    /// Install `bin`, a bin of the same file in the package, with this one,
    /// as a link to it, so that the binary is stored once when installed
    /// under several names, such as a multicall one, even if the package is
    /// on another file system.
    ///
    /// The link is a symlink if `bin` is one in the package, or else a hard
    /// link. A symlink falls back to a hard link, and a hard link to a copy,
    /// when it can't be made. The links of `bin` become links to this one
    /// too, after it.
    pub fn add_link(&mut self, mut bin: BinFile) {
        let links = mem::take(&mut bin.links);
        self.links.push(bin);
        self.links.extend(links);
    }

    /// The bins installed as links to this one, from [`BinFile::add_link`].
    pub fn links(&self) -> &[BinFile] {
        &self.links
    }

    /// This bin, then the bins installed as links to it.
    pub fn iter(&self) -> impl Iterator<Item = &BinFile> {
        iter::once(self).chain(&self.links)
    }

    /// The file name of this bin, then those of its aliases.
    fn names(&self) -> impl Iterator<Item = &str> {
        // Always created with a file name, from a `str`.
        let aliases = self
            .aliases
            .iter()
            .map(|alias| alias.file_name().unwrap().to_str().unwrap());
        iter::once(&*self.base_name).chain(aliases)
    }

    /// Install the binary, then the bins that are links to it. It fails if any of
    /// them exists, unless `overwrite`.
    ///
    /// The source is left where it is, as it may be installed by other
    /// crates in the same package too.
    fn install_bin(&self, dir: &mut Rollback, overwrite: bool) -> Result<()> {
        let source = self.pre_install_bin()?;

        debug!(
            overwrite,
            "Installing file '{}' from '{}' to '{}'",
            self.archive_source_path.display(),
            source.display(),
            self.dest.display()
        );

        dir.install_file(source, &self.dest, overwrite)?;

        for bin in &self.links {
            // A bin that is a file in the package is linked to another one
            // only when both are the same entry, such as `a/tool` and
            // `b/tool` with `b` a symlink to `a`, so a hard link fits.
            match bin.link_kind.unwrap_or(LinkKind::HardLink) {
                LinkKind::Symlink => {
                    let to = self.link_dest();
                    debug!(
                        overwrite,
                        "Create symlink '{}' pointing to '{}'",
                        bin.dest.display(),
                        to.display()
                    );
                    dir.install_symlink(to, &bin.dest, overwrite)?;
                }
                LinkKind::HardLink => {
                    debug!(
                        overwrite,
                        "Create hard link '{}' to '{}'",
                        bin.dest.display(),
                        self.dest.display()
                    );
                    dir.install_file(&self.dest, &bin.dest, overwrite)?;
                }
            }
        }

        Ok(())
    }

    /// Create `link` (if any) and the aliases, pointing at `dest`, for this
    /// bin and the bins that are links to it. It fails if any of them exists,
    /// unless `overwrite`.
    ///
    /// A hard link to `dest`, or a copy, is made if creating a symlink fails.
    fn install_link(&self, dir: &mut Rollback, overwrite: bool) -> Result<()> {
        for bin in self.iter() {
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

        Ok(())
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

/// The bins of a crate, see [`link_bins`] and [`check_aliases_unique`].
pub struct BinFiles(pub Vec<BinFile>);

impl BinFiles {
    /// All bins, those that are links to another right after it.
    fn iter(&self) -> impl Iterator<Item = &BinFile> {
        self.0.iter().flat_map(BinFile::iter)
    }

    /// Where the bins are installed, each on a new line.
    fn preview(&self) -> impl fmt::Display {
        fmt::from_fn(|f| {
            self.iter()
                .try_for_each(|bin| write!(f, "\n  - {}", bin.preview_bin()))
        })
    }
}

impl Bins for BinFiles {
    fn names(&self) -> Vec<CompactString> {
        self.iter().flat_map(BinFile::names).map_into().collect()
    }

    fn sources(&self) -> Box<dyn Iterator<Item = (&str, &Path)> + Send + '_> {
        // Bins that are links to these are of the same file.
        Box::new(self.0.iter().map(|bin| (&*bin.base_name, bin.source())))
    }

    fn log_preview(&self, fs: &dyn Fs, path: Option<&OsStr>, pathext: Option<&str>) {
        info!(
            "This will install the following binaries:{}",
            self.preview()
        );

        if self.iter().any(|bin| bin.link.is_some()) {
            info!(
                "And create (or update) the following symlinks:{}",
                fmt::from_fn(|f| {
                    self.iter()
                        .filter_map(BinFile::preview_link)
                        .try_for_each(|link| write!(f, "\n  - {link}"))
                })
            );
        }

        let Some(path) = path else {
            return;
        };
        let pathext = pathext.unwrap_or(DEFAULT_PATHEXT);
        for bin in self.iter() {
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

        // Bins that are links to another in the package are installed with it.
        for bin in &self.0 {
            bin.install_bin(&mut dir, overwrite)?;
        }

        // Generate symlinks: `link` is only set without `--no-symlinks`, but
        // the aliases are always created.
        for bin in &self.0 {
            bin.install_link(&mut dir, overwrite)?;
        }

        dir.keep();
        Ok(())
    }
}

/// Data required to get bin paths
pub struct Data<'a> {
    pub name: &'a str,
    pub target: &'a str,
    pub version: &'a str,
    pub repo: Option<&'a str>,
    pub meta: PkgMeta,
    pub install_path: &'a Path,
    /// More target related info, it's recommend to provide the following keys:
    ///  - target_family,
    ///  - target_arch
    ///  - target_libc
    ///  - target_vendor
    pub target_related_info: &'a dyn leon::Values,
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

struct LazyFormat<'a> {
    base_name: &'a str,
    source: path::Display<'a>,
    dest: path::Display<'a>,
}

impl fmt::Display for LazyFormat<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({} -> {})", self.base_name, self.source, self.dest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use binstalk::fs::NativeFs;
    use binstalk_types::fs::TempPath;

    use binstalk_types::errors::FrameExt;

    /// The [`Error`] kind `res` failed with, if any.
    fn kind<T>(res: &Result<T>) -> Option<&Error> {
        res.as_ref().err()?.find()
    }

    /// The file at `path`, which is kept, if there is one, else an empty
    /// temporary file.
    fn source_file(path: &Path) -> Arc<NamedTempFile> {
        Arc::new(match std::fs::File::open(path) {
            Ok(file) => NamedTempFile {
                file,
                path: Box::new(KeptPath(path.into())),
            },
            Err(_) => temp_file(),
        })
    }

    fn temp_file() -> NamedTempFile {
        NativeFs::default()
            .write_dir(std::env::temp_dir())
            .create_temp_file()
            .unwrap()
    }

    #[derive(Debug)]
    struct KeptPath(PathBuf);

    impl TempPath for KeptPath {
        fn path(&self) -> &Path {
            &self.0
        }

        fn keep(&mut self) {}

        fn persist(self: Box<Self>, _: &Path) -> std::io::Result<()> {
            unimplemented!()
        }

        fn persist_noclobber(self: Box<Self>, _: &Path) -> std::io::Result<()> {
            unimplemented!()
        }
    }

    /// Package files with dirs where `has_dir` says, and files from
    /// `package_file`.
    struct Files<H, G>(H, G);

    impl<H, G> fmt::Debug for Files<H, G> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Files").finish_non_exhaustive()
        }
    }

    impl<H, G> PackageFiles for Files<H, G>
    where
        H: Fn(&Path) -> bool + Send + Sync,
        G: Fn(&Path) -> Option<PackageFile> + Send + Sync,
    {
        fn sole_root_dir(&self) -> Option<&OsStr> {
            None
        }

        fn has_dir(&self, path: &Path) -> bool {
            (self.0)(path)
        }

        fn package_file(&self, path: &Path) -> Option<PackageFile> {
            (self.1)(path)
        }
    }

    /// No dirs, and every path a file of its own, `source_file` of it.
    fn files_at_their_paths() -> impl PackageFiles {
        Files(
            |_: &Path| false,
            |p: &Path| Some(package_file(source_file(p))),
        )
    }

    /// A file of its own, `source`.
    fn package_file(source: Arc<NamedTempFile>) -> PackageFile {
        PackageFile {
            source,
            link_kind: None,
        }
    }

    #[test]
    fn infer_bin_dir() {
        let data = Data {
            name: "foo",
            target: "x86_64-unknown-linux-gnu",
            version: "1.2.3",
            repo: None,
            meta: PkgMeta::default(),
            install_path: Path::new("/tmp/bin"),
            target_related_info: &leon::vals(|_| None),
        };
        let infer = |dirs: &[&str], sole_root_dir| {
            infer_bin_dir_template(
                &data,
                &Files(
                    |path: &Path| dirs.iter().any(|dir| Path::new(dir) == path),
                    |_: &Path| None,
                ),
                sole_root_dir,
            )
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

    #[test]
    fn valid_bin_names() {
        for name in [
            "foo",
            "foo-bar",
            "foo_bar",
            "foo.bar",
            "cargo-binstall",
            "..foo",
            "foo..",
        ] {
            assert!(is_valid_bin_name(name), "{name:?} should be valid");
        }
    }

    #[test]
    fn invalid_bin_names() {
        for name in [
            "",
            ".",
            "..",
            "../foo",
            "../../.bashrc",
            "foo/bar",
            "foo/",
            "/etc/passwd",
            "..\\foo",
            "foo\\bar",
            "C:foo",
            "C:\\Windows\\foo",
            "\\\\server\\share\\foo",
            "foo\0",
        ] {
            assert!(!is_valid_bin_name(name), "{name:?} should be invalid");
        }
    }

    mod aliases {
        use super::*;
        use binstalk_types::cargo_toml_binstall::PkgMeta;

        struct NoValues;
        impl leon::Values for NoValues {
            fn get_value(&self, _key: &str) -> Option<Cow<'_, str>> {
                None
            }
        }

        fn new_bin_file(
            install_path: &Path,
            target: &str,
            no_symlinks: bool,
            aliases: &[&str],
        ) -> Result<BinFile> {
            let data = Data {
                name: "mycrate",
                target,
                version: "1.2.3",
                repo: None,
                meta: PkgMeta {
                    pkg_fmt: Some(PkgFmt::Bin),
                    ..Default::default()
                },
                install_path,
                target_related_info: &NoValues,
            };
            let aliases: Vec<CompactString> = aliases.iter().copied().map(Into::into).collect();

            // With `PkgFmt::Bin` the template is never rendered, but `new` still
            // requires one.
            let tt = Template::parse("{ bin }{ binary-ext }").unwrap();
            BinFile::new(
                &data,
                "mycrate",
                &tt,
                // Next to the install dir, as `aliases_are_relative_symlinks` has it.
                &Files(
                    |_: &Path| false,
                    |_: &Path| {
                        Some(package_file(source_file(
                            &install_path.with_file_name("pkg").join("mycrate"),
                        )))
                    },
                ),
                no_symlinks,
                &aliases,
            )
        }

        fn bin_file(target: &str, no_symlinks: bool, aliases: &[&str]) -> BinFile {
            new_bin_file(
                Path::new("/home/user/.cargo/bin"),
                target,
                no_symlinks,
                aliases,
            )
            .unwrap()
        }

        #[test]
        fn aliases_are_named_alongside_the_binary() {
            let bin = bin_file("x86_64-unknown-linux-gnu", true, &["mcr", "myc"]);

            assert!(bin.link.is_none());
            assert_eq!(bin.dest, Path::new("/home/user/.cargo/bin/mycrate"));
            assert_eq!(
                bin.aliases,
                [
                    Path::new("/home/user/.cargo/bin/mcr"),
                    Path::new("/home/user/.cargo/bin/myc"),
                ]
            );
            assert_eq!(
                bin.preview_bin().to_string(),
                "mycrate => /home/user/.cargo/bin/mycrate (aliases: mcr, myc)"
            );
        }

        #[test]
        fn names_and_preview_have_the_links_and_aliases() {
            let mut bin = bin_file("x86_64-unknown-linux-gnu", true, &["mcr"]);
            let mut link = bin_file("x86_64-unknown-linux-gnu", true, &["myc"]);
            link.base_name = "link".into();
            link.dest = "/home/user/.cargo/bin/link".into();
            bin.add_link(link);

            let bins = BinFiles(vec![bin]);
            assert_eq!(bins.names().join(" "), "mycrate mcr link myc");
            assert_eq!(
                bins.preview().to_string(),
                "\n  - mycrate => /home/user/.cargo/bin/mycrate (aliases: mcr)\
                 \n  - link => /home/user/.cargo/bin/link (aliases: myc)"
            );
        }

        #[test]
        fn single_file_formats_install_the_download_itself() {
            let source = |pkg_fmt| {
                let data = Data {
                    name: "mycrate",
                    target: "x86_64-unknown-linux-gnu",
                    version: "1.2.3",
                    repo: None,
                    meta: PkgMeta {
                        pkg_fmt: Some(pkg_fmt),
                        ..Default::default()
                    },
                    install_path: Path::new("/home/user/.cargo/bin"),
                    target_related_info: &NoValues,
                };
                let tt = Template::parse("mycrate-dir/{ bin }{ binary-ext }").unwrap();
                BinFile::new(&data, "mycrate", &tt, &files_at_their_paths(), true, &[])
                    .unwrap()
                    .archive_source_path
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

            assert_eq!(source(PkgFmt::Tgz), Path::new("mycrate-dir/mycrate"));
        }

        #[test]
        fn aliases_do_not_depend_on_the_versioned_link() {
            let bin = bin_file("x86_64-unknown-linux-gnu", false, &["mcr"]);

            assert_eq!(
                bin.link.as_deref(),
                Some(Path::new("/home/user/.cargo/bin/mycrate"))
            );
            assert_eq!(bin.dest, Path::new("/home/user/.cargo/bin/mycrate-v1.2.3"));
            assert_eq!(bin.aliases, [Path::new("/home/user/.cargo/bin/mcr")]);
            assert_eq!(
                bin.preview_link().unwrap().to_string(),
                "mycrate (/home/user/.cargo/bin/mycrate -> mycrate-v1.2.3)"
            );
        }

        #[test]
        fn aliases_get_the_windows_binary_extension() {
            let bin = bin_file("x86_64-pc-windows-msvc", true, &["mcr", "mcr.v2"]);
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
            let new_with = |name: &str, no_symlinks: bool, aliases: &[&str]| {
                let aliases: Vec<CompactString> = aliases.iter().copied().map(Into::into).collect();
                let data = Data {
                    name: "mycrate",
                    target: "x86_64-unknown-linux-gnu",
                    version: "1.2.3",
                    repo: None,
                    meta: PkgMeta::default(),
                    install_path: Path::new("/home/user/.cargo/bin"),
                    target_related_info: &NoValues,
                };
                let tt = Template::parse("{ bin }{ binary-ext }").unwrap();
                BinFile::new(
                    &data,
                    name,
                    &tt,
                    &files_at_their_paths(),
                    no_symlinks,
                    &aliases,
                )
                .unwrap()
            };
            let new = |name: &str, aliases: &[&str]| new_with(name, true, aliases);

            check_aliases_unique(&[new("a", &["x"]), new("b", &["y"])]).unwrap();

            for bin_files in [
                // An alias named like the versioned file of a binary
                [new_with("a", false, &["a-v1.2.3"]), new("b", &[])],
                // ... or like the link to it
                [new_with("a", false, &["x"]), new_with("b", false, &["a"])],
                // An alias of a binary named like another binary
                [new("a", &["b"]), new("b", &[])],
                // ... or like itself
                [new("a", &["a"]), new("b", &[])],
                // Two binaries with the same alias
                [new("a", &["x"]), new("b", &["x"])],
            ] {
                assert!(matches!(
                    kind(&check_aliases_unique(&bin_files)),
                    Some(Error::AliasClash(_))
                ));
            }
        }

        #[test]
        fn aliases_must_be_plain_file_names() {
            for alias in ["", "..", "../mcr", "sub/mcr", "/usr/bin/mcr", "C:mcr"] {
                let res = new_bin_file(
                    Path::new("/home/user/.cargo/bin"),
                    "x86_64-unknown-linux-gnu",
                    false,
                    &["mcr", alias],
                );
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
                let tmp = tempfile::TempDir::new().unwrap();
                let pkg = tmp.path().join("pkg");
                let install = tmp.path().join("install");
                fs::create_dir(&pkg).unwrap();
                fs::create_dir(&install).unwrap();
                fs::write(pkg.join("mycrate"), b"bin").unwrap();

                let bin = new_bin_file(&install, "x86_64-unknown-linux-gnu", no_symlinks, &["mcr"])
                    .unwrap();
                let bins = BinFiles(vec![bin]);
                let native = &NativeFs::default();
                let dir = &native.write_dir(&install);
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

                // But not without clobbering.
                bins.install(native, dir, false).unwrap_err();
            }
        }
    }

    mod bin_dir {
        use super::*;
        use binstalk_types::cargo_toml_binstall::PkgMeta;

        struct NoValues;
        impl leon::Values for NoValues {
            fn get_value(&self, _key: &str) -> Option<Cow<'_, str>> {
                None
            }
        }

        /// The archive source path of binary `mybin` with `bin-dir` set to
        /// `bin_dir`, in an archive whose only dirs are `dirs`.
        fn source_path(bin_dir: &str, target: &str, dirs: &[&str]) -> PathBuf {
            let data = Data {
                name: "mycrate",
                target,
                version: "1.2.3",
                repo: None,
                meta: PkgMeta::default(),
                install_path: Path::new("/home/user/.cargo/bin"),
                target_related_info: &NoValues,
            };
            let tt = Template::parse(bin_dir).unwrap();
            let has_dir = |p: &Path| dirs.iter().any(|dir| p == Path::new(dir));
            let bin = BinFile::new(
                &data,
                "mybin",
                &tt,
                &Files(has_dir, |p: &Path| Some(package_file(source_file(p)))),
                true,
                &[],
            )
            .unwrap();
            bin.archive_source_path
        }

        #[test]
        fn missing_source_is_an_error() {
            let data = Data {
                name: "mycrate",
                target: LINUX,
                version: "1.2.3",
                repo: None,
                meta: PkgMeta::default(),
                install_path: Path::new("/home/user/.cargo/bin"),
                target_related_info: &NoValues,
            };
            let tt = Template::parse("bin/{ bin }").unwrap();
            let res = BinFile::new(
                &data,
                "mybin",
                &tt,
                &Files(|_: &Path| false, |_: &Path| None),
                true,
                &[],
            );
            assert!(
                matches!(kind(&res), Some(Error::BinFileNotFound(path)) if **path == *Path::new("bin/mybin")),
                "{:?}",
                res.map(|bin| bin.archive_source_path)
            );
        }

        const LINUX: &str = "x86_64-unknown-linux-gnu";
        const WINDOWS: &str = "x86_64-pc-windows-msvc";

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
        use binstalk_types::cargo_toml_binstall::PkgMeta;

        struct NoValues;
        impl leon::Values for NoValues {
            fn get_value(&self, _key: &str) -> Option<Cow<'_, str>> {
                None
            }
        }

        fn data(install: &Path) -> Data<'_> {
            Data {
                name: "mycrate",
                target: "x86_64-unknown-linux-gnu",
                version: "1.2.3",
                repo: None,
                meta: PkgMeta::default(),
                install_path: install,
                target_related_info: &NoValues,
            }
        }

        /// A bin `name` installed from `source`, which is a `kind` link in the
        /// package.
        fn package_bin(
            install: &Path,
            name: &str,
            source: &Arc<NamedTempFile>,
            kind: Option<LinkKind>,
        ) -> BinFile {
            BinFile::new(
                &data(install),
                name,
                &Template::parse("{ bin }").unwrap(),
                &Files(
                    |_: &Path| false,
                    |_: &Path| {
                        Some(PackageFile {
                            source: source.clone(),
                            link_kind: kind,
                        })
                    },
                ),
                true,
                &[],
            )
            .unwrap()
        }

        #[test]
        fn link_bins_links_to_the_one_most_a_file() {
            let names = |bins: &[BinFile]| {
                (bins.iter())
                    .map(|bin| bin.iter().map(|bin| &*bin.base_name).join(" "))
                    .collect::<Vec<_>>()
            };
            let install = Path::new("install");
            let a = &Arc::new(temp_file());
            let b = &Arc::new(temp_file());
            let bins = link_bins(vec![
                package_bin(install, "ls", a, Some(LinkKind::Symlink)),
                package_bin(install, "cp", a, Some(LinkKind::HardLink)),
                package_bin(install, "multi", a, None),
                package_bin(install, "cat", b, None),
                package_bin(install, "rm", b, Some(LinkKind::Symlink)),
            ]);
            assert_eq!(names(&bins), ["multi cp ls", "cat rm"]);

            // Without a file, a hard link is linked to before a symlink.
            let bins = link_bins(vec![
                package_bin(install, "ls", a, Some(LinkKind::Symlink)),
                package_bin(install, "cp", a, Some(LinkKind::HardLink)),
            ]);
            assert_eq!(names(&bins), ["cp ls"]);
        }

        /// Bins of the same file in the package are installed as links to
        /// one of them, of their kind, clobbering or not, rather than as
        /// other copies of the package's file.
        #[test]
        #[cfg(unix)]
        fn links_are_installed_as_links() {
            use std::{fs, io, os::unix::fs::MetadataExt};

            let tmp = tempfile::TempDir::new().unwrap();
            let (pkg, install) = (tmp.path().join("pkg"), tmp.path().join("install"));
            fs::create_dir(&pkg).unwrap();
            fs::create_dir(&install).unwrap();
            fs::write(pkg.join("multi"), b"bin").unwrap();
            // What links are installed from if not from the bin they link to.
            fs::write(pkg.join("decoy"), b"decoy").unwrap();

            let bin = |name: &str, kind| {
                let source = pkg.join(if name == "multi" { "multi" } else { "decoy" });
                package_bin(&install, name, &source_file(&source), kind)
            };
            let ino = |path: &Path| fs::metadata(path).unwrap().ino();
            let native = NativeFs::default();

            for overwrite in [true, false] {
                for name in ["multi", "ls", "cat", "rm", "cp"] {
                    let _ = fs::remove_file(install.join(name));
                }
                let mut rm = bin("rm", Some(LinkKind::Symlink));
                // Becomes a link to `multi`, too.
                rm.add_link(bin("cp", Some(LinkKind::Symlink)));
                let mut multi = bin("multi", None);
                multi.add_link(bin("ls", Some(LinkKind::HardLink)));
                multi.add_link(bin("cat", None));
                multi.add_link(rm);
                assert_eq!(
                    multi.iter().map(|bin| &*bin.base_name).collect::<Vec<_>>(),
                    ["multi", "ls", "cat", "rm", "cp"]
                );

                BinFiles(vec![multi])
                    .install(&native, &native.write_dir(&install), overwrite)
                    .unwrap();

                // A hard link to the package's file, the first time, too.
                assert_eq!(
                    ino(&install.join("multi")),
                    ino(&pkg.join("multi")),
                    "{overwrite}"
                );
                for name in ["ls", "cat", "rm", "cp"] {
                    assert_eq!(
                        fs::read(install.join(name)).unwrap(),
                        b"bin",
                        "{name} {overwrite}"
                    );
                    assert_eq!(
                        ino(&install.join(name)),
                        ino(&install.join("multi")),
                        "{name} {overwrite}"
                    );
                }
                for name in ["rm", "cp"] {
                    assert_eq!(
                        fs::read_link(install.join(name)).unwrap(),
                        Path::new("multi"),
                        "{name} {overwrite}"
                    );
                }
            }

            // Nothing is replaced without clobbering, a link neither.
            fs::remove_file(install.join("multi")).unwrap();
            fs::remove_file(install.join("cat")).unwrap();
            fs::write(install.join("cat"), b"cat").unwrap();
            let mut multi = bin("multi", None);
            multi.add_link(bin("cat", None));
            let res = BinFiles(vec![multi]).install(&native, &native.write_dir(&install), false);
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
