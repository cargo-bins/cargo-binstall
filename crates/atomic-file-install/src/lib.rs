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

/// Install `src` at `dst` as a hard link to it, or as a copy if that fails,
/// keeping `src`. This fails if `dst` already exists.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_install_noclobber_keep_src(src: &Path, dst: &Path) -> io::Result<()> {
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
        // Fallback to creating NamedTempFile on the parent dir of
        // dst.

        persist(copy_to_tempfile(src, dst)?.into_temp_path(), dst)?;
    } else {
        debug!("Attempting at atomically succeeded.");
    }

    Ok(())
}

/// Like [`atomic_install`], but `src` is left where it is: a hard link to it
/// is made next to it and installed instead, or a reflink or copy if hard
/// links aren't supported there.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_install_keep_src(src: &Path, dst: &Path) -> io::Result<()> {
    // A hard link to a symlink would be the symlink itself, which may be
    // relative to where `src` is.
    let src = &fs::canonicalize(src)?;
    let parent = parent(src)?;
    // Removed when dropped, if `atomic_install` copied it rather than
    // moved it.
    let link = NamedTempFile::new_in(parent)?.into_temp_path();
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
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_file_noclobber(dest: &Path, link: &Path) -> io::Result<()> {
    // Symlinks on Windows are disabled in some editions, so creating one is
    // unreliable. Fallback to copy if it fails.
    #[cfg(windows)]
    let fallback: Option<Fallback> = Some(atomic_install_noclobber);
    #[cfg(not(windows))]
    let fallback: Option<Fallback> = None;
    symlink_file_noclobber_or(dest, link, fallback)
}

/// Atomically create a symlink at `link` to `dest`, this atomically replace
/// `link` if it already exists.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_file(dest: &Path, link: &Path) -> io::Result<()> {
    // Symlinks on Windows are disabled in some editions, so creating one is
    // unreliable. Fallback to copy if it fails.
    //
    // Do not use `atomic_install`, which would move `dest` to `link`.
    #[cfg(windows)]
    let fallback: Option<Fallback> =
        Some(|dest, link| persist(copy_to_tempfile(dest, link)?.into_temp_path(), link));
    #[cfg(not(windows))]
    let fallback: Option<Fallback> = None;
    symlink_file_or(dest, link, fallback)
}

/// Like [`atomic_symlink_file_noclobber`], but if no symlink can be made, on
/// any platform, `link` is a hard link to what `dest` leads to, or a copy.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_or_hard_link_file_noclobber(dest: &Path, link: &Path) -> io::Result<()> {
    symlink_file_noclobber_or(
        dest,
        link,
        Some(|dest, link| atomic_install_noclobber_keep_src(&symlink_target(dest, link), link)),
    )
}

/// Like [`atomic_symlink_file`], but if no symlink can be made, on any
/// platform, `link` is a hard link to what `dest` leads to, or a copy.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_symlink_or_hard_link_file(dest: &Path, link: &Path) -> io::Result<()> {
    symlink_file_or(
        dest,
        link,
        Some(|dest, link| atomic_install_keep_src(&symlink_target(dest, link), link)),
    )
}

/// Makes `link` some other way when no symlink to `dest` can be made.
type Fallback = fn(&Path, &Path) -> io::Result<()>;

fn symlink_file_noclobber_or(
    dest: &Path,
    link: &Path,
    fallback: Option<Fallback>,
) -> io::Result<()> {
    match (symlink_file_inner(dest, link), fallback) {
        (Ok(()), _) => Ok(()),
        (Err(err), Some(fallback)) if err.kind() != io::ErrorKind::AlreadyExists => {
            debug!("Creating symlink failed: {err}, fallback");
            fallback(dest, link)
        }
        (Err(err), _) => Err(err),
    }
}

fn symlink_file_or(dest: &Path, link: &Path, fallback: Option<Fallback>) -> io::Result<()> {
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

    match (symlink_file_inner(dest, &temp_path), fallback) {
        (Ok(()), _) => persist(temp_path, link),
        (Err(err), Some(fallback)) => {
            debug!("Creating symlink failed: {err}, fallback");
            fallback(dest, link)
        }
        (Err(err), None) => Err(err),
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
    use std::os::unix::fs::{MetadataExt, symlink};

    use super::*;

    /// A symlink as `src` is installed as the file it leads to, not as a
    /// link to it, which may be relative and lead nowhere from `dst`.
    #[test]
    fn keep_src_installs_what_a_symlink_leads_to() {
        let tmp = tempfile::tempdir().unwrap();
        let (pkg, install) = (tmp.path().join("pkg"), tmp.path().join("install"));
        fs::create_dir_all(pkg.join("bin")).unwrap();
        fs::create_dir(&install).unwrap();
        fs::write(pkg.join("real"), b"bin").unwrap();
        symlink("../real", pkg.join("bin/link")).unwrap();

        atomic_install_keep_src(&pkg.join("bin/link"), &install.join("a")).unwrap();
        atomic_install_noclobber_keep_src(&pkg.join("bin/link"), &install.join("b")).unwrap();

        let ino = fs::metadata(pkg.join("real")).unwrap().ino();
        for name in ["a", "b"] {
            let dst = install.join(name);
            assert!(fs::symlink_metadata(&dst).unwrap().is_file(), "{name}");
            assert_eq!(fs::read(&dst).unwrap(), b"bin", "{name}");
            assert_eq!(fs::metadata(&dst).unwrap().ino(), ino, "{name}");
        }
        assert_eq!(
            atomic_install_noclobber_keep_src(&pkg.join("real"), &install.join("b"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::AlreadyExists
        );
    }
}
