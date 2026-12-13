//! Atomically install a regular file or a symlink to destination,
//! can be either noclobber (fail if destination already exists) or
//! replacing it atomically if it exists.

use std::{fs, io, path::Path};

use reflink_copy::reflink_or_copy;
use tempfile::{NamedTempFile, TempPath};
use tracing::{debug, warn};

#[cfg(unix)]
use std::os::unix::fs::symlink as symlink_file_inner;

#[cfg(windows)]
use std::os::windows::fs::symlink_file as symlink_file_inner;

fn parent(p: &Path) -> io::Result<&Path> {
    p.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("`{}` does not have a parent", p.display()),
        )
    })
}

/// A new file at a random name in `dir`, made by `make`, which fails with
/// `AlreadyExists` if the name is taken, to try another. Removed when
/// dropped.
fn temp_path_in(dir: &Path, make: &mut dyn FnMut(&Path) -> io::Result<()>) -> io::Result<TempPath> {
    tempfile::Builder::new()
        .make_in(dir, make)
        .map(NamedTempFile::into_temp_path)
        .map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("{err}, while making a temp file in '{}'", dir.display()),
            )
        })
}

/// Reflink or copy `src` to `to`, with its permissions. `to` is removed if
/// this fails, unless it was there already.
fn copy_file(src: &Path, to: &Path) -> io::Result<()> {
    debug!("Copying from '{}' to '{}'", src.display(), to.display());
    // src and dst is likely to be on the same filesystem.
    // Uses reflink if the fs support it, or fallback to
    // `fs::copy` if it doesn't support it or it is not on the
    // same filesystem.
    reflink_or_copy(src, to)
        .and_then(|_| fs::set_permissions(to, src.metadata()?.permissions()))
        .inspect_err(|err| {
            if err.kind() != io::ErrorKind::AlreadyExists {
                let _ = fs::remove_file(to);
            }
        })
}

/// A copy of `src` next to `dst`.
fn copy_to_tempfile(src: &Path, dst: &Path) -> io::Result<TempPath> {
    temp_path_in(parent(dst)?, &mut |path| copy_file(src, path))
}

/// Install a file, this fails if the `dst` already exists.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_install_noclobber(src: &Path, dst: &Path) -> io::Result<()> {
    debug!(
        "Attempting to rename from '{}' to '{}'.",
        src.display(),
        dst.display()
    );

    let tempfile = copy_to_tempfile(src, dst)?;

    debug!(
        "Persisting '{}' to '{}', fail if dst already exists",
        tempfile.display(),
        dst.display()
    );
    tempfile.persist_noclobber(dst)?;

    Ok(())
}

/// Install `src` at `dst` as a hard link to it, or as a reflink or copy if
/// hard links aren't supported there, keeping `src`. This fails if `dst`
/// already exists.
///
/// A symlink as `src` is followed, so `dst` is the file it leads to.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_hard_link_file_noclobber(src: &Path, dst: &Path) -> io::Result<()> {
    // A hard link to a symlink would be the symlink itself, which may be
    // relative to where `src` is.
    let src = &fs::canonicalize(src)?;
    debug!("Hard linking '{}' to '{}'", src.display(), dst.display());
    // A hard link is made in one step and never replaces anything.
    match fs::hard_link(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(err) => {
            debug!("Hard linking failed: {err}, fallback to reflink or copy");
            atomic_install_noclobber(src, dst)
        }
    }
}

/// Atomically install a file, this atomically replace `dst` if it exists.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_install(src: &Path, dst: &Path) -> io::Result<()> {
    debug!(
        "Attempting to atomically rename from '{}' to '{}'",
        src.display(),
        dst.display()
    );

    if let Err(err) = fs::rename(src, dst) {
        warn!("Attempting at atomic rename failed: {err}, fallback to other methods.");

        #[cfg(windows)]
        {
            match win::replace_file(src, dst) {
                Ok(()) => {
                    debug!("ReplaceFileW succeeded.");
                    return Ok(());
                }
                Err(err) => {
                    warn!("ReplaceFileW failed: {err}, fallback to using tempfile plus rename")
                }
            }
        }

        // src and dst is not on the same filesystem/mountpoint.
        // Fallback to a copy in the parent dir of dst.

        persist(copy_to_tempfile(src, dst)?, dst)?;
    } else {
        debug!("Attempting at atomically succeeded.");
    }

    Ok(())
}

/// Like [`atomic_install`], but `src` is left where it is: `dst` is a hard
/// link to it, made next to `dst` and then moved there, or a reflink or copy
/// if hard links aren't supported there, such as across file systems.
///
/// A symlink as `src` is followed, so `dst` is the file it leads to.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_hard_link_file(src: &Path, dst: &Path) -> io::Result<()> {
    // A hard link to a symlink would be the symlink itself, which may be
    // relative to where `src` is.
    let src = &fs::canonicalize(src)?;
    // Next to `dst`, so that it is moved there by a rename, and nothing is
    // written next to `src`, which may not be writable. Removed when dropped
    // if it is not moved.
    let link = temp_path_in(parent(dst)?, &mut |link| {
        debug!("Hard linking '{}' to '{}'", src.display(), link.display());
        match fs::hard_link(src, link) {
            Err(err) if err.kind() != io::ErrorKind::AlreadyExists => {
                debug!("Hard linking failed: {err}, fallback to reflink or copy");
                copy_file(src, link)
            }
            res => res,
        }
    })?;

    atomic_install(&link, dst)
}

/// Create a symlink at `link` to `dest`, this fails if the `link`
/// already exists.
///
/// If no symlink can be made, such as on Windows editions where they are
/// disabled, `link` is a hard link to what `dest` leads to, or else a copy
/// of it, as with [`atomic_hard_link_file_noclobber`].
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_file_noclobber(dest: &Path, link: &Path) -> io::Result<()> {
    match symlink_file_inner(dest, link) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(err) => {
            debug!("Creating symlink failed: {err}, fallback to hard link or copy");
            atomic_hard_link_file_noclobber(&symlink_target(dest, link), link)
        }
    }
}

/// Atomically create a symlink at `link` to `dest`, this atomically replace
/// `link` if it already exists.
///
/// If no symlink can be made, such as on Windows editions where they are
/// disabled, `link` is a hard link to what `dest` leads to, or else a copy
/// of it, as with [`atomic_hard_link_file`].
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_file(dest: &Path, link: &Path) -> io::Result<()> {
    // Next to `link`, so that it is moved there by a rename. Removed when
    // dropped if it is not moved.
    let symlink = temp_path_in(parent(link)?, &mut |temp_path| {
        debug!(
            "Creating symlink '{}' to file '{}'",
            temp_path.display(),
            dest.display()
        );
        symlink_file_inner(dest, temp_path)
    });

    match symlink {
        Ok(temp_path) => persist(temp_path, link),
        Err(err) => {
            debug!("Creating symlink failed: {err}, fallback to hard link or copy");
            // `atomic_hard_link_file` keeps `dest`, which `atomic_install`
            // would move to `link`.
            atomic_hard_link_file(&symlink_target(dest, link), link)
        }
    }
}

/// Where a symlink at `link` to `dest` leads, as `dest` may be relative to
/// the dir `link` is in.
fn symlink_target(dest: &Path, link: &Path) -> std::path::PathBuf {
    link.parent().unwrap_or(Path::new("")).join(dest)
}

fn persist(temp_path: TempPath, to: &Path) -> io::Result<()> {
    debug!("Persisting '{}' to '{}'", temp_path.display(), to.display());
    match temp_path.persist(to) {
        Ok(()) => Ok(()),
        #[cfg(windows)]
        Err(tempfile::PathPersistError {
            error,
            path: temp_path,
        }) => {
            warn!(
                "Failed to persist symlink '{}' to '{}': {error}, fallback to ReplaceFileW",
                temp_path.display(),
                to.display(),
            );
            win::replace_file(&temp_path, to)
        }
        #[cfg(not(windows))]
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
mod win {
    use std::{io, os::windows::ffi::OsStrExt, path::Path, ptr};

    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    pub(super) fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
        let mut src: Vec<_> = src.as_os_str().encode_wide().collect();
        let mut dst: Vec<_> = dst.as_os_str().encode_wide().collect();

        // Ensure it is terminated with 0
        src.push(0);
        dst.push(0);

        // SAFETY: We use it according its doc
        // https://learn.microsoft.com/en-nz/windows/win32/api/winbase/nf-winbase-replacefilew
        //
        // NOTE that this function is available since windows XP, so we don't need to
        // lazily load this function.
        let ret = unsafe {
            ReplaceFileW(
                dst.as_ptr(), // lpreplacedfilename
                src.as_ptr(), // lpreplacementfilename
                ptr::null(),  // lpbackupfilename, null for no backup file
                0,            // dwreplaceflags
                ptr::null(),  // lpexclude, unused
                ptr::null(),  // lpreserved, unused
            )
        };

        if ret == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    use super::*;

    /// As across file systems, where a hard link can't be made.
    ///
    /// `fs::copy` and reflink-copy already copy the mode on unix, so this
    /// guards against a change of `copy_file` rather than testing its
    /// `set_permissions`, which is for platforms or copies that don't.
    #[test]
    fn copies_keep_the_permissions() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::write(&src, b"bin").unwrap();
        fs::set_permissions(&src, fs::Permissions::from_mode(0o751)).unwrap();

        let copy = copy_to_tempfile(&src, &tmp.path().join("dst")).unwrap();
        let mode = fs::metadata(&copy).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o751);
        assert_eq!(fs::read(&copy).unwrap(), b"bin");
    }

    #[test]
    fn errors_name_the_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        fs::write(&src, b"bin").unwrap();
        let dir = tmp.path().join("missing");

        let err = atomic_hard_link_file(&src, &dir.join("dst")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(err.to_string().contains(&*dir.to_string_lossy()), "{err}");
    }

    /// A symlink as `src` is installed as the file it leads to, not as a
    /// link to it, which may be relative and lead nowhere from `dst`.
    #[test]
    fn hard_links_are_to_what_a_symlink_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        let (pkg, install) = (tmp.path().join("pkg"), tmp.path().join("install"));
        fs::create_dir_all(pkg.join("bin")).unwrap();
        fs::create_dir(&install).unwrap();
        fs::write(pkg.join("real"), b"bin").unwrap();
        symlink("../real", pkg.join("bin/link")).unwrap();

        atomic_hard_link_file(&pkg.join("bin/link"), &install.join("a")).unwrap();
        atomic_hard_link_file_noclobber(&pkg.join("bin/link"), &install.join("b")).unwrap();

        let ino = fs::metadata(pkg.join("real")).unwrap().ino();
        for name in ["a", "b"] {
            let dst = install.join(name);
            assert!(fs::symlink_metadata(&dst).unwrap().is_file(), "{name}");
            assert_eq!(fs::read(&dst).unwrap(), b"bin", "{name}");
            assert_eq!(fs::metadata(&dst).unwrap().ino(), ino, "{name}");
        }
        assert_eq!(
            atomic_hard_link_file_noclobber(&pkg.join("real"), &install.join("b"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
