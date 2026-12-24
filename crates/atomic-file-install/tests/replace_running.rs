//! Installing over an exe that is running, which Windows doesn't let be
//! deleted or overwritten, but does let be renamed.
#![cfg(windows)]

use std::{
    env, fs,
    io::{self, BufRead, BufReader, Read},
    os::windows::fs::MetadataExt,
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

use atomic_file_install::{
    atomic_hard_link_file, atomic_install, atomic_symlink_file, remove_file,
};

const RUN: &str = "ATOMIC_FILE_INSTALL_TEST_RUN";
const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;

/// Run from copies of this test binary, so that they keep running until
/// their stdin is closed.
#[test]
#[ignore = "only run by installing_over_running_exes"]
fn run_until_stdin_is_closed() {
    if env::var_os(RUN).is_some() {
        io::stdin().read_to_end(&mut Vec::new()).unwrap();
    }
}

/// Killed when dropped, even if the test fails. Its stdout is kept open, as
/// it fails on a write to a closed pipe, and so is its stdin, until then.
struct Running {
    child: Child,
    _stdin: ChildStdin,
    _stdout: BufReader<ChildStdout>,
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Run a copy of this test binary as `exe`.
fn run(exe: &Path) -> Running {
    // Not through a hard link to another file.
    let _ = fs::remove_file(exe);
    fs::copy(env::current_exe().unwrap(), exe).unwrap();
    let mut child = Command::new(exe)
        .args(["run_until_stdin_is_closed", "--exact", "--ignored"])
        .env(RUN, "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The test harness prints a line before it runs the test, so it has
    // started, and the loader no longer has `exe` open.
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdout.read_line(&mut String::new()).unwrap();
    // Its image is mapped, so it can't be written to.
    assert!(
        fs::OpenOptions::new().write(true).open(exe).is_err(),
        "{} is not running",
        exe.display()
    );
    Running {
        _stdin: child.stdin.take().unwrap(),
        child,
        _stdout: stdout,
    }
}

/// The names in `dir`.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

#[test]
fn installing_over_running_exes() {
    // Shown if it fails, to see which step did.
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_test_writer()
        .try_init();
    let tmp = tempfile::tempdir().unwrap();
    let (pkg, dir) = (tmp.path().join("pkg"), tmp.path().join("bin"));
    fs::create_dir(&pkg).unwrap();
    fs::create_dir(&dir).unwrap();
    // The temp dir that running exes are moved aside to, which is missing
    // at first, as one that can't be moved to, such as on another volume.
    let temp = tmp.path().join("temp");
    // SAFETY: on Windows, std and Win32 serialize environment access, and
    // this file only builds there; nothing else in this process reads `TMP`.
    unsafe { env::set_var("TMP", &temp) };
    assert_eq!(env::temp_dir(), temp);
    let (bin, alias) = (dir.join("bin.exe"), dir.join("alias.exe"));
    let write = |name: &str| {
        let path = pkg.join(name);
        fs::write(&path, name).unwrap();
        path
    };

    let running = [run(&bin), run(&alias)];
    // Nothing is moved for any other error.
    atomic_install(&pkg.join("missing"), &bin).unwrap_err();
    assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);

    atomic_hard_link_file(&write("1"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"1");
    // A symlink, or a hard link or copy without the privilege for one.
    atomic_symlink_file(&bin, &alias).unwrap();
    assert_eq!(fs::read(&alias).unwrap(), b"1");
    // Not marked temporary, as a failed `TempPath::persist` does, which only
    // a real symlink alias goes through (CI runs with the privilege).
    for path in [&bin, &alias] {
        let attributes = fs::symlink_metadata(path).unwrap().file_attributes();
        assert_eq!(
            attributes & FILE_ATTRIBUTE_TEMPORARY,
            0,
            "{}",
            path.display()
        );
    }
    // Still running, so they couldn't be removed, and in the same dir, as
    // the temp dir is missing.
    assert_eq!(
        names(&dir),
        [".alias.exe.old", ".bin.exe.old", "alias.exe", "bin.exe"]
    );

    // Replaced while running again, which moves them to the temp dir now,
    // and removes what was moved aside before, now that it has stopped.
    fs::create_dir(&temp).unwrap();
    drop(running);
    let running = [run(&bin), run(&alias)];
    atomic_hard_link_file(&write("2"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"2");
    // As an alias is without the privilege for symlinks.
    atomic_hard_link_file(&bin, &alias).unwrap();
    assert_eq!(fs::read(&alias).unwrap(), b"2");
    assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);
    assert_eq!(names(&temp), [".alias.exe.old", ".bin.exe.old"]);

    // Replaced while running again, while what was moved to the temp dir
    // still runs too, so it is moved aside to the dir of `bin` instead.
    let running_bin = run(&bin);
    atomic_install(&write("3"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"3");
    assert_eq!(names(&dir), [".bin.exe.old", "alias.exe", "bin.exe"]);

    // Both places to move it aside to still run, so it can't be replaced.
    let running_bin2 = run(&bin);
    let err = atomic_install(&write("x"), &bin).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::ExecutableFileBusy, "{err}");
    assert!(err.to_string().contains(".bin.exe.old"), "{err}");
    assert_eq!(
        fs::read(&bin).unwrap(),
        fs::read(env::current_exe().unwrap()).unwrap()
    );
    assert!(pkg.join("x").exists());
    assert_eq!(names(&dir), [".bin.exe.old", "alias.exe", "bin.exe"]);
    assert_eq!(names(&temp), [".alias.exe.old", ".bin.exe.old"]);

    // Once they stop, it is moved over the old one in the temp dir.
    drop((running, running_bin));
    atomic_install(&write("4"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"4");
    assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);
    assert_eq!(names(&temp), [".alias.exe.old", ".bin.exe.old"]);

    drop(running_bin2);
    atomic_install(&write("5"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"5");
    atomic_symlink_file(&bin, &alias).unwrap();
    assert_eq!(fs::read(&alias).unwrap(), b"5");
    assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);
    assert_eq!(names(&temp), Vec::<String>::new());

    // A running exe is removed by moving it aside, as when replacing it.
    let running_bin = run(&bin);
    remove_file(&bin).unwrap();
    assert_eq!(names(&dir), ["alias.exe"]);
    assert_eq!(names(&temp), [".bin.exe.old"]);

    // One that has stopped is deleted, along with what was moved aside for
    // its name before.
    drop(running_bin);
    // Not `atomic_install`, which would remove what was moved aside itself.
    fs::rename(write("6"), &bin).unwrap();
    assert_eq!(names(&temp), [".bin.exe.old"]);
    remove_file(&bin).unwrap();
    remove_file(&alias).unwrap();
    assert_eq!(names(&dir), Vec::<String>::new());
    assert_eq!(names(&temp), Vec::<String>::new());
    // A file that isn't there is an error, as with `fs::remove_file`.
    let err = remove_file(&bin).unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::NotFound, "{err}");
}
