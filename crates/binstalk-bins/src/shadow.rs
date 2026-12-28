//! Finds the executables that `PATH` finds before the installed ones.

use std::{
    borrow::Cow,
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
};

use binstalk_types::fs::Fs;

/// `PATHEXT` where it isn't set.
pub(crate) const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// An executable named `file_name` in a dir of `path` (a `PATH`-like list)
/// that comes before `install_path`, so it runs instead of the one installed
/// to `install_path`.
///
/// If `install_path` is not in `path` at all, any such executable runs instead.
pub(crate) fn shadowing_file(
    fs: &dyn Fs,
    path: &OsStr,
    pathext: &str,
    install_path: &Path,
    file_name: &str,
) -> Option<PathBuf> {
    // A closure can't tie the returned `Cow` to its argument's lifetime.
    fn canonicalize<'a>(fs: &dyn Fs, dir: &'a Path) -> Cow<'a, Path> {
        fs.canonicalize(dir).map(Cow::Owned).unwrap_or(dir.into())
    }

    let canonical_install_path = canonicalize(fs, install_path);

    env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        // Compare as is first, to skip `canonicalize` in the common case.
        .take_while(|dir| dir != install_path && canonicalize(fs, dir) != canonical_install_path)
        .find_map(|dir| find_executable(fs, dir, file_name, pathext))
}

/// The file in `dir` that running `file_name` from `PATH` would pick, if any.
///
/// Each candidate is tried in the `dir` buffer itself, so it needs no other.
fn find_executable(fs: &dyn Fs, dir: PathBuf, file_name: &str, pathext: &str) -> Option<PathBuf> {
    let mut path = dir;
    path.push(file_name);

    if !cfg!(windows) {
        return is_executable(fs, &path).then_some(path);
    }

    // On Windows only a file with an extension listed in `PATHEXT` runs from
    // `PATH`, and typing `fnm` picks `fnm` with the first of them that exists,
    // so an earlier `fnm.cmd` also shadows `fnm.exe`.
    let exts = || {
        pathext
            .split(';')
            .filter_map(|ext| ext.strip_prefix('.'))
            .filter(|ext| !ext.is_empty())
    };
    let runs = path
        .extension()
        .is_some_and(|ext| exts().any(|runnable| ext.eq_ignore_ascii_case(runnable)));
    if !runs {
        // The installed file can't be run by its name either.
        return None;
    }

    for ext in exts() {
        path.set_extension(ext);
        if is_executable(fs, &path) {
            return Some(path);
        }
    }

    None
}

/// `path` is a file (following symlinks) that can be run: on unix one with an
/// execute bit set, on Windows any file, since it is picked by its extension.
fn is_executable(fs: &dyn Fs, path: &Path) -> bool {
    let Ok(metadata) = fs.metadata(path) else {
        return false;
    };

    #[cfg(unix)]
    let executable = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o111 != 0;
    #[cfg(not(unix))]
    let executable = true;

    metadata.is_file() && executable
}

#[cfg(test)]
mod tests {
    use std::fs;

    use binstalk::fs::NativeFs;

    use super::*;

    #[test]
    fn shadowing_file_is_found_before_the_install_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let [early, install, late] = ["early", "install", "late"].map(|dir| {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            dir
        });
        // Windows only runs files with an extension, as in `DEFAULT_PATHEXT`.
        let [fnm, dir] = ["fnm.EXE", "dir.EXE"];
        let write_exe = |path: PathBuf| {
            fs::write(&path, b"").unwrap();
            #[cfg(unix)]
            fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o755))
                .unwrap();
        };
        write_exe(install.join(fnm));
        write_exe(late.join(fnm));

        let path = |dirs: &[&Path]| env::join_paths(dirs).unwrap();

        // Nothing earlier in PATH has it, and later ones don't matter.
        let p = path(&[&early, &install, &late]);
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, fnm),
            None
        );

        // An earlier dir has it.
        write_exe(early.join(fnm));
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, fnm),
            Some(early.join(fnm))
        );

        // The install path comes first.
        let p = path(&[&install, &early]);
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, fnm),
            None
        );

        // The install path is not in PATH, so any match runs instead.
        let p = path(&[&late]);
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, fnm),
            Some(late.join(fnm))
        );

        // A dir with that name is not a file that runs.
        fs::create_dir(early.join(dir)).unwrap();
        let p = path(&[&early, &install]);
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, dir),
            None
        );
    }

    /// A file without an execute bit can't run, so it doesn't shadow anything.
    #[cfg(unix)]
    #[test]
    fn non_executable_file_does_not_shadow() {
        let tmp = tempfile::TempDir::new().unwrap();
        let [early, install] = ["early", "install"].map(|dir| {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            dir
        });
        fs::write(early.join("fnm"), b"").unwrap();
        fs::set_permissions(
            early.join("fnm"),
            std::os::unix::fs::PermissionsExt::from_mode(0o644),
        )
        .unwrap();

        let p = env::join_paths([&early, &install]).unwrap();
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, "fnm"),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn other_pathext_extensions_shadow() {
        let tmp = tempfile::TempDir::new().unwrap();
        let [early, install] = ["early", "install"].map(|dir| {
            let dir = tmp.path().join(dir);
            fs::create_dir(&dir).unwrap();
            dir
        });
        fs::write(early.join("fnm.cmd"), b"").unwrap();

        let p = env::join_paths([&early, &install]).unwrap();
        let found = shadowing_file(
            &NativeFs::default(),
            &p,
            DEFAULT_PATHEXT,
            &install,
            "fnm.exe",
        )
        .unwrap();
        assert!(
            found.file_name().unwrap().eq_ignore_ascii_case("fnm.cmd"),
            "{found:?}"
        );

        // A file without an extension listed in `PATHEXT` doesn't run.
        fs::write(early.join("fnm"), b"").unwrap();
        assert_eq!(
            shadowing_file(&NativeFs::default(), &p, DEFAULT_PATHEXT, &install, "fnm"),
            None
        );
    }
}
