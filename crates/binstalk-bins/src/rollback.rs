use std::{
    collections::BTreeMap,
    io,
    path::{Path, PathBuf},
    sync::Mutex,
};

use binstalk_types::fs::{FileLock, Fs, NamedTempFile, WriteDir};
use tracing::{debug, warn};

/// A [`WriteDir`] that removes the new files installed with it when dropped, unless
/// [`Self::keep`] is called. A file that replaced another is kept, with what it links to.
#[derive(Debug)]
pub(crate) struct RollbackDir<'a> {
    fs: &'a dyn Fs,
    dir: &'a dyn WriteDir,
    /// Each new file, with its target if it is a symlink.
    new_files: Mutex<BTreeMap<PathBuf, Option<PathBuf>>>,
}

impl<'a> RollbackDir<'a> {
    pub(crate) fn new(fs: &'a dyn Fs, dir: &'a dyn WriteDir) -> Self {
        Self {
            fs,
            dir,
            new_files: Mutex::default(),
        }
    }

    pub(crate) fn keep(self) {
        self.new_files.lock().unwrap().clear();
    }

    /// Only recorded once installed: what makes it fail may be that another process
    /// has installed it.
    fn install(
        &self,
        path: &Path,
        mut target: Option<PathBuf>,
        install: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let is_new = self
            .fs
            .symlink_metadata(path)
            .is_err_and(|err| err.kind() == io::ErrorKind::NotFound);
        install()?;
        let mut new_files = self.new_files.lock().unwrap();
        if is_new {
            new_files.insert(path.to_owned(), target);
        } else {
            // The target can be a symlink too.
            while let Some(path) = target {
                target = new_files.remove(&path).flatten();
            }
        }
        Ok(())
    }
}

impl Drop for RollbackDir<'_> {
    fn drop(&mut self) {
        for path in self.new_files.get_mut().unwrap().keys() {
            match self.dir.remove_file(path) {
                Ok(()) => debug!("Removed '{}'", path.display()),
                Err(err) => warn!("Failed to remove '{}': {err}", path.display()),
            }
        }
    }
}

impl WriteDir for RollbackDir<'_> {
    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.dir.create_dir_all(path)
    }

    fn lock(&self, path: &Path) -> io::Result<FileLock> {
        self.dir.lock(path)
    }

    fn create_temp_file(&self) -> io::Result<NamedTempFile> {
        self.dir.create_temp_file()
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.dir.remove_file(path)
    }

    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.dir.remove_dir_all(path)
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.dir.rename(from, to)
    }

    fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
        self.install(to, None, || self.dir.install_file(from, to, overwrite))
    }

    fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
        let path = link.parent().map(|dir| dir.join(target));
        self.install(link, path, || {
            self.dir.install_symlink(target, link, overwrite)
        })
    }

    fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>> {
        self.dir.uncancellable()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        collections::BTreeSet,
        ffi::OsStr,
        fs, io,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use binstalk::fs::{NativeFs, NativeWriteDir};
    use binstalk_types::{
        LinkKind, PackageFile, PackageFiles,
        bins::Bins,
        fs::{FileLock, NamedTempFile},
    };
    use compact_str::CompactString;
    use itertools::Itertools;
    use leon::Template;

    use crate::{self as bins, BinFile, BinFiles};

    use super::*;

    /// Runs out of space once `installs` files are installed.
    #[derive(Debug)]
    struct FullDir {
        dir: NativeWriteDir,
        installs: AtomicUsize,
    }

    impl FullDir {
        fn install(&self) -> io::Result<()> {
            self.installs
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                .map(drop)
                .map_err(|_| io::ErrorKind::StorageFull.into())
        }
    }

    impl WriteDir for FullDir {
        fn path(&self) -> &Path {
            self.dir.path()
        }

        fn create_dir_all(&self, _: &Path) -> io::Result<()> {
            unimplemented!()
        }

        fn lock(&self, _: &Path) -> io::Result<FileLock> {
            unimplemented!()
        }

        fn create_temp_file(&self) -> io::Result<NamedTempFile> {
            unimplemented!()
        }

        fn remove_file(&self, path: &Path) -> io::Result<()> {
            self.dir.remove_file(path)
        }

        fn remove_dir_all(&self, _: &Path) -> io::Result<()> {
            unimplemented!()
        }

        fn rename(&self, _: &Path, _: &Path) -> io::Result<()> {
            unimplemented!()
        }

        fn install_file(&self, from: &Path, to: &Path, overwrite: bool) -> io::Result<()> {
            self.install()?;
            self.dir.install_file(from, to, overwrite)
        }

        fn install_symlink(&self, target: &Path, link: &Path, overwrite: bool) -> io::Result<()> {
            self.install()?;
            self.dir.install_symlink(target, link, overwrite)
        }

        fn uncancellable(&self) -> io::Result<Box<dyn WriteDir>> {
            unimplemented!()
        }
    }

    /// The same file under any name.
    #[derive(Debug)]
    struct Package(Arc<NamedTempFile>);

    impl PackageFiles for Package {
        fn sole_root_dir(&self) -> Option<&OsStr> {
            None
        }

        fn has_dir(&self, _: &Path) -> bool {
            false
        }

        fn package_file(&self, path: &Path) -> Option<PackageFile> {
            let link_kind = match path.to_str()? {
                "ls" => Some(LinkKind::Symlink),
                "cp" => Some(LinkKind::HardLink),
                _ => None,
            };
            Some(PackageFile {
                source: self.0.clone(),
                link_kind,
            })
        }
    }

    /// A multicall binary with 2 links, and `other` with an alias, for `tmp/bin`.
    fn bin_files(native: &NativeFs, tmp: &Path) -> BinFiles {
        let package = || Package(Arc::new(native.write_dir(tmp).create_temp_file().unwrap()));
        let bin_file = |package: &Package, name, aliases: &[CompactString]| {
            let data = bins::Data {
                name: "a",
                target: "x86_64-unknown-linux-gnu",
                version: "1.0.0",
                repo: None,
                meta: Default::default(),
                install_path: &tmp.join("bin"),
                target_related_info: &[("", ""); 0],
            };
            let template = Template::parse("{ bin }").unwrap();
            BinFile::new(&data, name, &template, package, false, aliases).unwrap()
        };
        let multicall = package();
        let mut bin_files = bins::link_bins(
            ["multi", "ls", "cp"]
                .map(|name| bin_file(&multicall, name, &[]))
                .into(),
        );
        bin_files.push(bin_file(&package(), "other", &["alias".into()]));
        BinFiles(bin_files)
    }

    fn file_names(dir: &Path) -> BTreeSet<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Whatever install runs out of space, no new file is left, and none that was there
    /// is gone.
    #[test]
    fn new_files_are_removed_when_the_disk_is_full() {
        let native = NativeFs::default();
        let tmp = tempfile::TempDir::new().unwrap();
        let install_path = tmp.path().join("bin");
        let bin_files = bin_files(&native, tmp.path());

        // `other` and `ls` replace one of an older version, and link to `kept` then.
        for (existing, kept) in [
            (&["unrelated"][..], &[][..]),
            (&["other", "unrelated"], &["other-v1.0.0"]),
            (&["ls", "unrelated"], &["ls-v1.0.0", "multi-v1.0.0"]),
        ] {
            for installs in 0.. {
                fs::create_dir(&install_path).unwrap();
                for name in existing {
                    fs::write(install_path.join(name), b"").unwrap();
                }
                let dir = FullDir {
                    dir: native.write_dir(&install_path),
                    installs: installs.into(),
                };
                let res = bin_files.install(&native, &dir, true);
                let files = file_names(&install_path);
                let replaced = fs::read_link(install_path.join(existing[0])).is_ok();
                fs::remove_dir_all(&install_path).unwrap();

                if res.is_ok() {
                    // The bin of each of 4 with its version, a link to it, and the alias.
                    assert_eq!(installs, 9);
                    assert_eq!(files.len(), 10);
                    break;
                }
                let kept = if replaced { kept } else { &[] };
                assert!(
                    files.iter().eq(existing.iter().chain(kept).sorted()),
                    "{installs}: {files:?}"
                );
            }
        }
    }

    /// Without `overwrite`, only the file that made it fail is left.
    #[test]
    fn new_files_are_removed_when_one_exists() {
        let native = NativeFs::default();
        let tmp = tempfile::TempDir::new().unwrap();
        let install_path = tmp.path().join("bin");
        let bin_files = bin_files(&native, tmp.path());

        for existing in [
            "multi-v1.0.0",
            "multi",
            "ls-v1.0.0",
            "ls",
            "cp-v1.0.0",
            "cp",
            "other-v1.0.0",
            "other",
            "alias",
        ] {
            fs::create_dir(&install_path).unwrap();
            fs::write(install_path.join(existing), b"").unwrap();

            bin_files
                .install(&native, &native.write_dir(&install_path), false)
                .unwrap_err();
            let files = file_names(&install_path);
            fs::remove_dir_all(&install_path).unwrap();

            assert!(files.iter().eq([existing]), "{existing}: {files:?}");
        }
    }
}
