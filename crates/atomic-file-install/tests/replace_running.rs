//! Installing over an exe that is running, which Windows doesn't let be
//! deleted or overwritten, but does let be renamed.
#![cfg(windows)]

use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, ChildStdout, Command, Stdio},
    thread,
    time::Duration,
};

use atomic_file_install::{atomic_hard_link_file, atomic_install, atomic_symlink_file};

const SLEEP: &str = "ATOMIC_FILE_INSTALL_TEST_SLEEP";

/// Run from copies of this test binary, so that they keep running.
#[test]
#[ignore = "only run by installing_over_running_exes"]
fn sleep() {
    if env::var_os(SLEEP).is_some() {
        thread::sleep(Duration::from_secs(60));
    }
}

/// Killed when dropped, even if the test fails. Its stdout is kept open, as
/// it fails on a write to a closed pipe.
struct Running {
    child: Child,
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
        .args(["sleep", "--exact", "--ignored"])
        .env(SLEEP, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The test harness prints a line before it runs `sleep`, so it has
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
        child,
        _stdout: stdout,
    }
}

/// The names in `dir`, with what an exe was moved aside to as `.{exe}.old`.
fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            match name.strip_suffix(".old") {
                // `.{exe}.{random}.old`
                Some(name) => format!("{}.old", name.rsplit_once('.').unwrap().0),
                None => name,
            }
        })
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

    drop(running);
    atomic_install(&write("3"), &bin).unwrap();
    assert_eq!(fs::read(&bin).unwrap(), b"3");
    atomic_symlink_file(&bin, &alias).unwrap();
    assert_eq!(fs::read(&alias).unwrap(), b"3");
    assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);
    assert_eq!(names(&temp), Vec::<String>::new());
}
