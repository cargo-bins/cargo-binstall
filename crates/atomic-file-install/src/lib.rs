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

fn copy_to_tempfile(src: &Path, dst: &Path) -> io::Result<NamedTempFile> {
    let parent = parent(dst)?;
    debug!("Creating named tempfile at '{}'", parent.display());
    let tempfile = NamedTempFile::new_in(parent)?;

    debug!(
        "Copying from '{}' to '{}'",
        src.display(),
        tempfile.path().display()
    );
    fs::remove_file(tempfile.path())?;
    // src and dst is likely to be on the same filesystem.
    // Uses reflink if the fs support it, or fallback to
    // `fs::copy` if it doesn't support it or it is not on the
    // same filesystem.
    reflink_or_copy(src, tempfile.path())?;

    debug!("Retrieving permissions of '{}'", src.display());
    let permissions = src.metadata()?.permissions();

    debug!(
        "Setting permissions of '{}' to '{permissions:#?}'",
        tempfile.path().display()
    );
    tempfile.as_file().set_permissions(permissions)?;

    Ok(tempfile)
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
        tempfile.path().display(),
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
        if !win::is_cross_device(&err) {
            match win::rename_replacing(src, dst) {
                Ok(()) => return Ok(()),
                Err(err) => {
                    warn!("Replacing failed: {err}, fallback to using tempfile plus rename")
                }
            }
        }

        // src and dst is not on the same filesystem/mountpoint.
        // Fallback to creating NamedTempFile on the parent dir of
        // dst.

        persist(copy_to_tempfile(src, dst)?.into_temp_path(), dst)?;
    } else {
        debug!("Attempting at atomically succeeded.");
    }

    #[cfg(windows)]
    win::remove_moved_aside(dst);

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
    let link = NamedTempFile::new_in(parent(dst)?)?.into_temp_path();
    fs::remove_file(&link)?;

    debug!("Hard linking '{}' to '{}'", src.display(), link.display());
    if let Err(err) = fs::hard_link(src, &link) {
        debug!("Hard linking failed: {err}, fallback to reflink or copy");
        reflink_or_copy(src, &link)?;
        fs::set_permissions(&link, src.metadata()?.permissions())?;
    }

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
    let parent = parent(link)?;

    debug!("Creating tempPath at '{}'", parent.display());
    let temp_path = NamedTempFile::new_in(parent)?.into_temp_path();
    // Remove this file so that we can create a symlink
    // with the name.
    fs::remove_file(&temp_path)?;

    debug!(
        "Creating symlink '{}' to file '{}'",
        temp_path.display(),
        dest.display()
    );

    match symlink_file_inner(dest, &temp_path) {
        Ok(()) => persist(temp_path, link),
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
        Ok(()) => {}
        #[cfg(windows)]
        Err(tempfile::PathPersistError {
            error,
            path: temp_path,
        }) => {
            warn!(
                "Failed to persist '{}' to '{}': {error}, fallback to other methods",
                temp_path.display(),
                to.display(),
            );
            // `temp_path` is removed when dropped if this fails.
            win::rename_replacing(&temp_path, to)?;
        }
        #[cfg(not(windows))]
        Err(err) => return Err(err.into()),
    }

    #[cfg(windows)]
    win::remove_moved_aside(to);

    Ok(())
}

#[cfg(windows)]
mod win {
    use std::{ffi::OsString, fs, io, os::windows::ffi::OsStrExt, path::Path, ptr};

    use tracing::{debug, warn};
    use windows_sys::Win32::{
        Foundation::ERROR_NOT_SAME_DEVICE, Storage::FileSystem::ReplaceFileW,
    };

    use super::parent;

    /// Whether `err` is from moving a file to another volume.
    pub(super) fn is_cross_device(err: &io::Error) -> bool {
        err.raw_os_error() == Some(ERROR_NOT_SAME_DEVICE as i32)
    }

    /// Replace `dst` with `src`, which is on the same volume, after a rename
    /// failed, such as because `dst` is running, which keeps it from being
    /// deleted or overwritten, but not from being renamed.
    ///
    /// So `dst` is moved aside first, to a name in the same dir that doesn't
    /// run from `PATH`, and removed once `src` is in its place, or the next
    /// time a file is installed as `dst`, if it is still running.
    pub(super) fn rename_replacing(src: &Path, dst: &Path) -> io::Result<()> {
        match replace_file(src, dst) {
            Ok(()) => {
                debug!("ReplaceFileW succeeded.");
                return Ok(());
            }
            Err(err) => debug!("ReplaceFileW failed: {err}, fallback to moving dst aside"),
        }

        let aside = tempfile::Builder::new()
            .prefix(&moved_aside_prefix(dst)?)
            .suffix(MOVED_ASIDE_SUFFIX)
            .make_in(parent(dst)?, |aside| fs::rename(dst, aside))?
            .into_temp_path()
            .keep()?;
        debug!("Moved '{}' aside to '{}'", dst.display(), aside.display());

        if let Err(err) = fs::rename(src, dst) {
            // So that `dst` is not left missing.
            if let Err(err) = fs::rename(&aside, dst) {
                warn!(
                    "Failed to move '{}' back to '{}': {err}",
                    aside.display(),
                    dst.display()
                );
            }
            return Err(err);
        }

        if let Err(err) = fs::remove_file(&aside) {
            debug!(
                "Failed to remove '{}', so it is removed next time: {err}",
                aside.display()
            );
        }
        Ok(())
    }

    const MOVED_ASIDE_SUFFIX: &str = ".old";

    /// The start of the names `dst` is moved aside to: a dot, its file name
    /// and a dot, followed by random characters and [`MOVED_ASIDE_SUFFIX`].
    fn moved_aside_prefix(dst: &Path) -> io::Result<OsString> {
        let name = dst.file_name().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("`{}` does not have a file name", dst.display()),
            )
        })?;
        let mut prefix = OsString::from(".");
        prefix.push(name);
        prefix.push(".");
        Ok(prefix)
    }

    /// Remove what `dst` was moved aside to by [`rename_replacing`] before,
    /// unless it is still running.
    pub(super) fn remove_moved_aside(dst: &Path) {
        let (Ok(dir), Ok(prefix)) = (parent(dst), moved_aside_prefix(dst)) else {
            return;
        };
        let Some(prefix) = prefix.to_str() else {
            return;
        };
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if name.starts_with(prefix) && name.ends_with(MOVED_ASIDE_SUFFIX) {
                match fs::remove_file(entry.path()) {
                    Ok(()) => debug!("Removed '{name}', which was moved aside before"),
                    Err(err) => debug!("Failed to remove '{name}', which may still run: {err}"),
                }
            }
        }
    }

    fn replace_file(src: &Path, dst: &Path) -> io::Result<()> {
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
    use std::os::unix::fs::{MetadataExt, symlink};

    use super::*;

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
