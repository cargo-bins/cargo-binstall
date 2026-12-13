//! Atomically install a regular file or a symlink to destination,
//! can be either noclobber (fail if destination already exists) or
//! replacing it atomically if it exists, except for a running destination
//! on Windows, as [`atomic_install`] says.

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
/// On Windows, a running `dst` can't be replaced atomically: it is moved
/// aside to `.{name}.{random}.old` first, so `dst` is missing for a moment.
/// That is in the temp dir, or in the dir of `dst` if it can't be moved
/// there, such as to another volume. The old file is left there while it
/// runs, to be removed by the next install that replaces a file of the same
/// name, and maybe by Windows' temp file cleanup.
///
/// This is a blocking function, must be called in `block_in_place` mode.
pub fn atomic_install(src: &Path, dst: &Path) -> io::Result<()> {
    debug!(
        "Attempting to atomically rename from '{}' to '{}'",
        src.display(),
        dst.display()
    );

    if let Err(err) = fs::rename(src, dst) {
        debug!("Attempting at atomic rename failed: {err}");

        #[cfg(windows)]
        let err = win::rename_replacing(src, dst, err).err();
        #[cfg(not(windows))]
        let err = Some(err);

        if let Some(err) = err {
            // src and dst is not on the same filesystem/mountpoint, or the
            // replace failed. Fallback to a copy in the parent dir of dst,
            // which `persist` moves over a running dst the same way.
            warn!("Atomic rename failed: {err}, fallback to using tempfile plus rename");
            persist(copy_to_tempfile(src, dst)?, dst)?;
        }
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
/// A symlink as `src` is followed, so `dst` is the file it leads to. A
/// running `dst` is replaced as with [`atomic_install`].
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
/// of it, as with [`atomic_hard_link_file`]. A running `link` is replaced
/// as with [`atomic_install`].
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
        Ok(temp_path) => {
            persist(temp_path, link)?;
            #[cfg(windows)]
            win::remove_moved_aside(link);
            Ok(())
        }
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
            debug!("Persisting failed: {error}");
            // `temp_path` is removed when dropped if this fails.
            win::rename_replacing(&temp_path, to, error).inspect_err(|err| {
                warn!(
                    "Failed to persist '{}' to '{}': {err}",
                    temp_path.display(),
                    to.display(),
                )
            })
        }
        #[cfg(not(windows))]
        Err(err) => Err(err.into()),
    }
}

#[cfg(windows)]
mod win {
    use std::{env, ffi::OsString, fs, io, os::windows::fs::FileTypeExt, path::Path};

    use tracing::{debug, warn};

    use super::parent;

    /// Replace `dst` with `src`, which is on the same volume, after
    /// `fs::rename(src, dst)` failed with `err`.
    ///
    /// A running `dst` can't be deleted or overwritten, which is
    /// `PermissionDenied`, but can be renamed. So `dst` is moved aside first,
    /// and removed once `src` is in its place, or by [`remove_moved_aside`]
    /// the next time a file replaces `dst`, if it is still running.
    ///
    /// As self-replace does, it is moved to the temp dir, which Windows'
    /// temp file cleanup may empty too, or else, if it can't be moved there,
    /// such as to another volume, to a name in the same dir that doesn't run
    /// from `PATH`.
    ///
    /// `ReplaceFileW` does the same, but leaves `dst` behind as
    /// `{name}~RF{random}.TMP`, which nothing removes.
    ///
    /// `err` is returned for any other error, and for a dir `dst`, or a
    /// symlink or junction to one, which can't be removed as a file.
    pub(super) fn rename_replacing(src: &Path, dst: &Path, err: io::Error) -> io::Result<()> {
        if err.kind() != io::ErrorKind::PermissionDenied
            || fs::symlink_metadata(dst)
                .is_ok_and(|metadata| metadata.is_dir() || metadata.file_type().is_symlink_dir())
        {
            return Err(err);
        }
        debug!("'{}' may be running, so it is moved aside", dst.display());

        let prefix = moved_aside_prefix(dst)?;
        let mut builder = tempfile::Builder::new();
        builder
            .prefix(&prefix)
            .rand_bytes(RANDOM_LEN)
            .suffix(MOVED_ASIDE_SUFFIX)
            // Kept when dropped: it is the old `dst` until `src` is in its
            // place.
            .disable_cleanup(true);
        let move_aside = |aside: &Path| fs::rename(dst, aside);
        let aside = match builder.make_in(env::temp_dir(), move_aside) {
            Ok(aside) => aside,
            Err(err) => {
                debug!("Moving aside to the temp dir failed: {err}, so to the dir of dst");
                builder.make_in(parent(dst)?, move_aside)?
            }
        };
        let aside = aside.path().to_owned();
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

    const RANDOM_LEN: usize = 6;
    const MOVED_ASIDE_SUFFIX: &str = ".old";

    /// The start of the names `dst` is moved aside to: a dot, its file name
    /// and a dot, followed by [`RANDOM_LEN`] random alphanumerics and
    /// [`MOVED_ASIDE_SUFFIX`].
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
    /// in the temp dir or the dir of `dst`, unless it is still running.
    pub(super) fn remove_moved_aside(dst: &Path) {
        let (Ok(dir), Ok(prefix)) = (parent(dst), moved_aside_prefix(dst)) else {
            return;
        };
        for entries in [env::temp_dir().as_path(), dir].map(fs::read_dir) {
            for entry in entries.into_iter().flatten().flatten() {
                let name = entry.file_name();
                let is_moved_aside = name
                    .as_encoded_bytes()
                    .strip_prefix(prefix.as_encoded_bytes())
                    .and_then(|rest| rest.strip_suffix(MOVED_ASIDE_SUFFIX.as_bytes()))
                    .is_some_and(|random| {
                        random.len() == RANDOM_LEN && random.iter().all(u8::is_ascii_alphanumeric)
                    });
                if is_moved_aside {
                    let name = name.display();
                    match fs::remove_file(entry.path()) {
                        Ok(()) => debug!("Removed '{name}', which was moved aside before"),
                        Err(err) => debug!("Failed to remove '{name}', which may still run: {err}"),
                    }
                }
            }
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
