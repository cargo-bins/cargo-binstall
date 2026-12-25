//! Empirical detection of runnable Linux targets by probing dynamic
//! loaders.
//!
//! For each known (architecture × libc) combination this module can
//! synthesize a minimal dynamically-linked executable whose
//! `PT_INTERP` is the ABI-standard loader path of that combination,
//! run it, and observe whether the kernel + loader can execute it.
//! This is the same mechanism any real downloaded binary uses, so the
//! result cannot disagree with reality — unlike heuristics based on
//! loader version banners, which distros rebrand (e.g. Gentoo), or on
//! filesystem paths, which vary.
//!
//! A probe for a non-native architecture succeeds if and only if the
//! system can actually run such binaries, e.g. multilib glibc for
//! `i686-unknown-linux-gnu` on x86_64, or a qemu-user binfmt handler
//! plus the matching libc for a fully foreign architecture.
//!
//! ```no_run
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() {
//! use detect_targets::probe::{find, ProbeResult};
//!
//! let probe = find("x86_64-unknown-linux-gnu").unwrap();
//! match probe.run().await {
//!     ProbeResult::Runnable => println!("glibc binaries run here"),
//!     ProbeResult::NotRunnable => println!("no usable glibc loader"),
//!     ProbeResult::Inconclusive(err) => println!("could not test: {err}"),
//! }
//! # }
//! ```

use std::{
    fs::Permissions,
    io,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Output, Stdio},
};

use tokio::{
    fs,
    process::{Child, Command},
    sync::RwLock,
};
#[cfg(feature = "tracing")]
use tracing::debug;

mod elf;
mod memfd;
mod sandbox;
mod table;

pub(crate) use elf::GlibcVersions;
use elf::{Class, ElfSpec, Endian, Linking};
use memfd::SealedExecutable;

/// A loader probe attesting one Rust target triple.
pub struct Probe {
    /// The Rust target triple whose binaries this probe stands in for.
    pub target: &'static str,
    spec: ElfSpec,
}

/// The outcome of running a [`Probe`].
#[derive(Debug)]
pub enum ProbeResult {
    /// The probe executed and exited cleanly: binaries for this target
    /// run on this system.
    Runnable,
    /// The loader is missing (`ENOENT`), the architecture cannot be
    /// executed (`ENOEXEC`), or the loader failed to run the probe:
    /// binaries for this target do not run here.
    NotRunnable,
    /// The environment prevented the test from happening at all, e.g.
    /// memfds are disabled and the temporary directory is `noexec`, or
    /// SELinux or seccomp blocked the exec. Nothing
    /// can be concluded about the target; callers should fall back to
    /// other detection methods.
    Inconclusive(io::Error),
}

/// All known probes.
pub fn probes() -> &'static [Probe] {
    table::PROBES
}

/// Find the probe attesting `target`, if one is known.
pub fn find(target: &str) -> Option<&'static Probe> {
    table::PROBES.iter().find(|p| p.target == target)
}

impl Probe {
    /// The ELF machine (`e_machine`) of this target.
    pub(crate) fn e_machine(&self) -> u16 {
        self.spec.e_machine
    }

    /// Whether binaries with this ELF class, endianness and machine, and
    /// this `PT_INTERP`, are of this probe's kind.
    pub(crate) fn matches(
        &self,
        is_64: bool,
        little_endian: bool,
        e_machine: u16,
        interp: &str,
    ) -> bool {
        let spec = &self.spec;
        (spec.format.class() == Class::Elf64) == is_64
            && (spec.format.endian() == Endian::Little) == little_endian
            && spec.e_machine == e_machine
            && spec.interp == interp
    }

    /// The synthesized dynamically-linked probe executable.
    pub fn synthesize(&self) -> Vec<u8> {
        elf::synthesize(&self.spec, Linking::Dynamic)
    }

    /// The synthesized static probe executable (no `PT_INTERP`).
    pub fn synthesize_static(&self) -> Vec<u8> {
        elf::synthesize(&self.spec, Linking::Static)
    }

    /// Run the dynamically-linked probe executable.
    ///
    /// See [`Self::run_static`] for where the executable is stored.
    ///
    /// [`ProbeResult::Runnable`] proves both that the kernel can
    /// execute this architecture and that the dynamic loader of this
    /// target's libc is present and working — i.e. dynamically-linked
    /// binaries for this target run here.
    pub fn run(&self) -> impl Future<Output = ProbeResult> {
        self.exec(self.synthesize())
    }

    /// Run the static probe executable.
    ///
    /// The executable is written to a sealed `memfd` and run through
    /// `/proc/self/fd`. If memfds are unavailable, can't be executed, or
    /// `/proc` isn't mounted, it is written to a temporary directory
    /// instead.
    ///
    /// [`ProbeResult::Runnable`] proves only that the kernel can
    /// execute binaries of this architecture — natively, via compat
    /// mode (e.g. ia32 on x86_64, aarch32 on arm64), or through a
    /// binfmt handler. That is the requirement for *statically*
    /// linked binaries, which Rust musl artifacts typically are.
    pub fn run_static(&self) -> impl Future<Output = ProbeResult> {
        self.exec(self.synthesize_static())
    }

    /// Run the dynamically-linked probe executable, needing `libc.so.6`
    /// with all of `glibc_versions`, such as `GLIBC_2.39`.
    ///
    /// The outer error means nothing was tested, as for
    /// [`ProbeResult::Inconclusive`]. Otherwise glibc's loader reports
    /// each missing version on stderr: ``version `GLIBC_2.39' not found``.
    ///
    /// If the probe fails from a memfd and then can't be run from disk at
    /// all, e.g. as `/tmp` is `noexec`, the memfd's output is returned:
    /// a failure caused by running from a memfd never names a version.
    pub(crate) fn run_needing(
        &self,
        glibc_versions: &GlibcVersions,
    ) -> impl Future<Output = io::Result<io::Result<Output>>> {
        let executable = elf::synthesize(&self.spec, Linking::NeedingGlibc(glibc_versions));
        self.output(executable, true)
    }

    async fn exec(&self, executable: Vec<u8>) -> ProbeResult {
        match self.output(executable, false).await {
            Ok(result) => self.classify(result),
            Err(err) => ProbeResult::Inconclusive(err),
        }
    }

    /// Run `executable`, see [`Self::run_static`] for where it is stored.
    /// The outer error means it could not be written anywhere, and so
    /// nothing was tested.
    ///
    /// With `keep_memfd_output`, a run that fails from a memfd and can't
    /// be retried from disk returns the memfd's output, see
    /// [`Self::run_needing`].
    async fn output(
        &self,
        executable: Vec<u8>,
        keep_memfd_output: bool,
    ) -> io::Result<io::Result<Output>> {
        let Some(result) = exec_from_memfd(self.target, &executable).await else {
            return exec_from_tempdir(self.target, executable).await;
        };

        match result {
            // The probe started, but the loader or binfmt handler
            // failed. Some of them look the program up by path, which a
            // memfd doesn't have: gcompat's `ld-linux-x86-64.so.2` shim
            // reports "cannot load /memfd:... (deleted)", and a binfmt
            // handler without the `O` flag is handed a `/proc/self/fd`
            // path that is closed once the exec is done. Real binaries
            // run from disk, so check from disk before saying no.
            // A loader that reports a missing version did run the probe.
            Ok(out) if !Self::exited_cleanly(&out) && !reports_version(&out) => {
                // CI's detect-targets-qemu-container-test greps for
                // "retrying from disk"; keep the two in sync.
                #[cfg(feature = "tracing")]
                debug!(
                    "probe {}: failed from a memfd ({:?}, stderr={:?}), retrying from disk",
                    self.target,
                    out.status,
                    String::from_utf8_lossy(&out.stderr),
                );
                match exec_from_tempdir(self.target, executable).await {
                    Ok(Err(_)) if keep_memfd_output => Ok(Ok(out)),
                    Ok(result) => Ok(result),
                    // Nothing could be written to disk, so the memfd's
                    // answer is the best there is.
                    Err(_err) => {
                        #[cfg(feature = "tracing")]
                        debug!("probe {}: can't retry from disk: {_err}", self.target);
                        Ok(Ok(out))
                    }
                }
            }
            result => Ok(result),
        }
    }

    /// The stub only ever calls exit_group(0); an unclean exit or
    /// anything on stderr is the loader complaining. Stdout isn't read:
    /// emulators print notes there, e.g. QEMU 10.2.3 and later "Could not
    /// resolve /proc/self/fd/N" for a memfd, while still running the
    /// probe.
    fn exited_cleanly(out: &Output) -> bool {
        out.status.success() && out.stderr.is_empty()
    }

    fn classify(&self, result: io::Result<Output>) -> ProbeResult {
        match result {
            Ok(out) => {
                #[cfg(feature = "tracing")]
                debug!(
                    "probe {}: status={:?}, stderr={:?}",
                    self.target,
                    out.status,
                    String::from_utf8_lossy(&out.stderr),
                );
                if Self::exited_cleanly(&out) {
                    ProbeResult::Runnable
                } else {
                    ProbeResult::NotRunnable
                }
            }
            Err(err) => {
                #[cfg(feature = "tracing")]
                debug!("probe {}: exec failed: {err:?}", self.target);
                match err.raw_os_error() {
                    // ENOENT: we just wrote the file (and checked that
                    // its `/proc` path resolves), so the missing thing
                    // is the PT_INTERP loader.
                    Some(2) => ProbeResult::NotRunnable,
                    // ENOEXEC: no binfmt handler for this architecture.
                    Some(8) => ProbeResult::NotRunnable,
                    // Anything else (EACCES from a noexec mount, EPERM
                    // from seccomp, ...) blocked the test itself.
                    _ => ProbeResult::Inconclusive(err),
                }
            }
        }
    }
}

/// Serializes writing a probe to disk against every probe's spawn.
///
/// A fork performed while a probe file is still open for writing leaves
/// a copy of the write fd in the forked child until its execve
/// completes, making the exec of that file fail with ETXTBSY. `CLOEXEC`
/// can't prevent this: it closes the copy at the child's exec, not at
/// its fork.
///
/// A memfd doesn't have this problem. The kernel only takes write access
/// to an inode when it is opened through `open(2)`, and `memfd_create`
/// doesn't go through it, so a copy of a memfd's fd never makes an exec
/// fail. Memfd probes therefore take the lock shared, just so their
/// forks stay out of a temporary-directory probe's write window, while
/// temporary-directory probes take it exclusively.
static EXEC_LOCK: RwLock<()> = RwLock::const_new(());

/// Whether glibc's loader reported a missing version, as for
/// [`Probe::run_needing`]: then it ran the probe, wherever it was stored.
fn reports_version(out: &Output) -> bool {
    missing_versions(&String::from_utf8_lossy(&out.stderr))
        .next()
        .is_some()
}

/// The versions glibc's loader reported missing in `stderr`, see
/// [`Probe::run_needing`].
pub(crate) fn missing_versions(stderr: &str) -> impl Iterator<Item = &str> {
    stderr
        .lines()
        .filter_map(|line| Some(line.split_once("version `")?.1.split_once("' not found")?.0))
}

/// Run the probe from a sealed memfd, or return `None` if that isn't
/// possible here and a temporary directory should be tried.
async fn exec_from_memfd(target: &str, executable: &[u8]) -> Option<io::Result<Output>> {
    let memfd = match SealedExecutable::new(target, executable) {
        Ok(memfd) => memfd,
        Err(_err) => {
            #[cfg(feature = "tracing")]
            debug!("probe {target}: memfd unavailable: {_err}");
            return None;
        }
    };

    let spawned = {
        let _guard = EXEC_LOCK.read().await;
        spawn(memfd.path())
    };
    // The spawn only returns once the child has exec'd.
    drop(memfd);

    match spawned {
        Ok(child) => Some(child.wait_with_output().await),
        // EACCES: the kernel or an LSM refused to execute a memfd, but a
        // file on disk may still be allowed.
        Err(err) if err.raw_os_error() == Some(13) => {
            #[cfg(feature = "tracing")]
            debug!("probe {target}: memfd not executable: {err}");
            None
        }
        Err(err) => Some(Err(err)),
    }
}

/// Run the probe from a file in a fresh temporary directory.
///
/// The outer error means the file could not be written, and so nothing
/// was tested.
async fn exec_from_tempdir(target: &str, executable: Vec<u8>) -> io::Result<io::Result<Output>> {
    let progdir = tempfile::tempdir()?;
    let res = exec_from(&progdir.path().join(target), executable).await;
    // Removing it is blocking I/O.
    let _ = tokio::task::spawn_blocking(move || drop(progdir)).await;
    res
}

/// Write `executable` to `prog` and run it, see [`exec_from_tempdir`].
async fn exec_from(prog: &Path, executable: Vec<u8>) -> io::Result<io::Result<Output>> {
    let spawned = {
        let _guard = EXEC_LOCK.write().await;

        // `tokio::fs` runs these on the blocking pool, and closes the
        // file before returning, so the spawn below can't race with our
        // own write fd.
        fs::write(prog, executable).await?;
        fs::set_permissions(prog, Permissions::from_mode(0o755)).await?;

        // The lock does not cover forks performed elsewhere in the
        // process, so a residual ETXTBSY is still possible; it resolves
        // as soon as the offending child execs, so retry after yielding.
        // Memfd probes don't need this, as `EXEC_LOCK` explains.
        let mut attempts = 0;
        loop {
            match spawn(prog) {
                // ETXTBSY
                Err(err) if err.raw_os_error() == Some(26) && attempts < 10 => {
                    attempts += 1;
                    tokio::task::yield_now().await;
                }
                spawned => break spawned,
            }
        }
    };

    Ok(match spawned {
        Ok(child) => child.wait_with_output().await,
        Err(err) => Err(err),
    })
}

fn spawn(prog: &Path) -> io::Result<Child> {
    let mut command = Command::new(prog);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        // The probe runs in a session of its own, so Ctrl-C doesn't reach
        // it.
        .kill_on_drop(true);
    let exec = sandbox::Exec::new(prog)?;
    // SAFETY: `run` only makes system calls, which are async-signal-safe,
    // as needed between fork and exec.
    unsafe { command.pre_exec(move || Err(exec.run())) };
    command.spawn()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_targets_unique() {
        let mut targets: Vec<_> = probes().iter().map(|p| p.target).collect();
        targets.sort_unstable();
        let len = targets.len();
        targets.dedup();
        assert_eq!(len, targets.len());
    }

    /// The probe result for the native gnu target must agree with the
    /// presence of its loader, and must never be inconclusive in a
    /// regular test environment.
    #[tokio::test]
    async fn native_gnu_probe_agrees_with_loader_presence() {
        #[cfg(target_arch = "x86_64")]
        let target = "x86_64-unknown-linux-gnu";
        #[cfg(target_arch = "aarch64")]
        let target = "aarch64-unknown-linux-gnu";
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            let probe = find(target).unwrap();
            let loader_exists = std::path::Path::new(probe.spec.interp).exists();
            match probe.run().await {
                ProbeResult::Runnable => assert!(loader_exists),
                ProbeResult::NotRunnable => assert!(!loader_exists),
                ProbeResult::Inconclusive(err) => panic!("probe inconclusive: {err}"),
            }
        }
    }

    /// The static probe for the native architecture must always run:
    /// the kernel can execute its own architecture by definition.
    #[tokio::test]
    async fn native_static_probe_runnable() {
        #[cfg(target_arch = "x86_64")]
        let target = "x86_64-unknown-linux-musl";
        #[cfg(target_arch = "aarch64")]
        let target = "aarch64-unknown-linux-musl";
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return;

        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        match find(target).unwrap().run_static().await {
            ProbeResult::Runnable => (),
            res => panic!("expected Runnable, got {res:?}"),
        }
    }

    /// Probes run without inherited file descriptors, privileges to
    /// gain, or capabilities.
    #[tokio::test]
    async fn probes_are_restricted() {
        use rustix::io::{FdFlags, fcntl_setfd};

        let dir = tempfile::tempdir().unwrap();
        // A file descriptor our parent could have left without CLOEXEC.
        let inherited = std::fs::File::create(dir.path().join("inherited")).unwrap();
        fcntl_setfd(&inherited, FdFlags::empty()).unwrap();

        let script = String::from(
            "#!/bin/sh\n\
             exec >&2\n\
             grep -E '^(NoNewPrivs|Seccomp_filters|CapInh|CapPrm|CapEff|CapAmb):' /proc/self/status\n\
             ls -l /proc/self/fd/ | grep -q inherited && echo leaked\n\
             exit 0\n",
        );
        let out = exec_from(&dir.path().join("probe"), script.into_bytes())
            .await
            .unwrap()
            .unwrap();
        // The probe's stdout is /dev/null, so the script reports on stderr.
        let report = String::from_utf8(out.stderr).unwrap();
        assert!(report.contains("NoNewPrivs:\t1"), "{report}");
        // One seccomp filter more than ours, if the kernel counts them.
        let status = std::fs::read_to_string("/proc/self/status").unwrap();
        if let Some(ours) = status
            .lines()
            .find_map(|l| l.strip_prefix("Seccomp_filters:\t"))
        {
            let theirs = ours.parse::<u32>().unwrap() + 1;
            assert!(
                report.contains(&format!("Seccomp_filters:\t{theirs}\n")),
                "{report}"
            );
        }
        for set in ["CapInh", "CapPrm", "CapEff", "CapAmb"] {
            assert!(
                report.contains(&format!("{set}:\t0000000000000000")),
                "{report}"
            );
        }
        assert!(!report.contains("leaked"), "{report}");
    }

    /// No system has a uClibc loader unless deeply embedded; this
    /// exercises the NotRunnable path on any CI host.
    #[tokio::test]
    async fn uclibc_probe_not_runnable() {
        if std::path::Path::new("/lib/ld-uClibc.so.0").exists() {
            return;
        }
        let probe = find("armv7-unknown-linux-uclibceabihf").unwrap();
        match probe.run().await {
            ProbeResult::NotRunnable => (),
            res => panic!("expected NotRunnable, got {res:?}"),
        }
    }
}
