//! Installing over an exe that is running, which Windows doesn't let be
//! deleted or overwritten, but does let be renamed.
#![cfg(windows)]

use std::{
    env, fs,
    io::{BufRead, BufReader},
    path::Path,
    process::{Child, Command, Stdio},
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

/// Killed when dropped, even if the test fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Run a copy of this test binary as `exe`.
fn run(exe: &Path) -> Running {
    fs::copy(env::current_exe().unwrap(), exe).unwrap();
    let mut child = Command::new(exe)
        .args(["sleep", "--exact", "--ignored"])
        .env(SLEEP, "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // The test harness prints a line before it runs `sleep`, so it has
    // started, and no longer has `exe` open while it is loaded.
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    // Its image is mapped once it is created, so it can't be written to.
    assert!(
        fs::OpenOptions::new().write(true).open(exe).is_err(),
        "{} is not running",
        exe.display()
    );
    Running(child)
}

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
    // Rounds, as an exe that just started may still be opened by the
    // loader.
    for round in 0..3 {
        eprintln!("round {round}");
        let tmp = tempfile::tempdir().unwrap();
        let (pkg, dir) = (tmp.path().join("pkg"), tmp.path().join("bin"));
        fs::create_dir(&pkg).unwrap();
        fs::create_dir(&dir).unwrap();
        let (bin, alias) = (dir.join("bin.exe"), dir.join("alias.exe"));
        let running = [run(&bin), run(&alias)];

        let new = pkg.join("new");
        fs::write(&new, b"new").unwrap();
        atomic_hard_link_file(&new, &bin).unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"new");
        // A symlink, or a hard link or copy without the privilege for one.
        atomic_symlink_file(&bin, &alias).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"new");
        // Not running, so replaced by a plain rename.
        let newer = pkg.join("newer");
        fs::write(&newer, b"newer").unwrap();
        atomic_install(&newer, &bin).unwrap();
        assert_eq!(fs::read(&bin).unwrap(), b"newer");
        // Still running, so they couldn't be removed.
        let names_running = names(&dir);
        assert_eq!(names_running.len(), 4, "{names_running:?}");
        assert!(
            names_running
                .iter()
                .all(|name| name.ends_with(".exe") || name.ends_with(".old")),
            "{names_running:?}"
        );

        // What was moved aside is removed by the next install of each.
        drop(running);
        atomic_install(&new, &bin).unwrap();
        atomic_symlink_file(&bin, &alias).unwrap();
        assert_eq!(fs::read(&alias).unwrap(), b"new");
        assert_eq!(names(&dir), ["alias.exe", "bin.exe"]);
    }
}
