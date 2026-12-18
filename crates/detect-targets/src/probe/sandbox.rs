//! Executing probes with as little as possible.
//!
//! A probe only runs our stub, a loader from the probe table and the
//! system's libc, but the loader reads version names taken from a
//! downloaded binary. So the forked child restricts itself and executes
//! the probe in [`Exec::run`], called from `pre_exec`.

use std::{
    ffi::CString,
    io,
    os::{
        fd::{BorrowedFd, RawFd},
        unix::ffi::OsStrExt,
    },
    path::Path,
};

use rustix::{
    io::{FdFlags, fcntl_getfd, fcntl_setfd},
    process::{Resource, Rlimit, setrlimit, setsid},
    thread::{
        CapabilitiesSecureBits, clear_ambient_capability_set, set_capabilities_secure_bits,
        set_no_new_privs,
    },
};

mod seccomp;

/// A probe to execute in a forked child, prepared in the parent, as the
/// child may not allocate.
pub(super) struct Exec {
    path: CString,
    /// The highest file descriptor open when the probe was prepared.
    max_fd: RawFd,
}

impl Exec {
    pub(super) fn new(prog: &Path) -> io::Result<Self> {
        // File descriptors opened later are ours, and so close-on-exec.
        // Without /proc, none are marked.
        let max_fd = std::fs::read_dir("/proc/self/fd")
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .max()
            .unwrap_or(2);
        Ok(Self {
            path: CString::new(prog.as_os_str().as_bytes())?,
            max_fd,
        })
    }

    /// Restrict the calling process, then execute the probe. Returns only
    /// if the probe couldn't be executed.
    ///
    /// Every restriction is best effort: one the kernel doesn't support,
    /// or that needs a privilege we don't have, is skipped.
    ///
    /// It runs between `fork` and `exec`, so it only makes system calls,
    /// which are async-signal-safe.
    pub(super) fn run(&self) -> io::Error {
        // Only stdin, stdout and stderr stay open in the probe. Ours are
        // all close-on-exec already, but not ones inherited from our
        // parent, e.g. cargo's jobserver pipes. `close_range` would be
        // simpler, but Android before 13 kills apps calling it, and Linux
        // before 5.11 can't mark a range close-on-exec.
        for fd in 3..=self.max_fd {
            // SAFETY: the forked child is single-threaded, so nothing can
            // close or reuse `fd` while it is borrowed. If it isn't open,
            // fcntl fails with EBADF.
            let fd = unsafe { BorrowedFd::borrow_raw(fd) };
            if let Ok(flags) = fcntl_getfd(fd)
                && !flags.contains(FdFlags::CLOEXEC)
            {
                let _ = fcntl_setfd(fd, flags | FdFlags::CLOEXEC);
            }
        }

        // Nothing the probe executes, the loader or a binfmt handler
        // included, can gain privileges through setuid or file
        // capabilities.
        let _ = set_no_new_privs(true);

        // System calls no probe needs fail, see `seccomp`. This needs
        // no_new_privs.
        let _ = seccomp::install();

        // As root, the kernel grants the probe no capabilities at exec, and
        // the ambient set is empty. This needs CAP_SETPCAP: root without it
        // keeps its other capabilities. Either way the probe still runs
        // with our uid, root included, and so with its file access.
        let _ = set_capabilities_secure_bits(
            CapabilitiesSecureBits::NO_ROOT
                | CapabilitiesSecureBits::NO_ROOT_LOCKED
                | CapabilitiesSecureBits::NO_SETUID_FIXUP
                | CapabilitiesSecureBits::NO_SETUID_FIXUP_LOCKED
                | CapabilitiesSecureBits::NO_CAP_AMBIENT_RAISE
                | CapabilitiesSecureBits::NO_CAP_AMBIENT_RAISE_LOCKED,
        );
        let _ = clear_ambient_capability_set();

        // No core dump if it crashes.
        let none = Rlimit {
            current: Some(0),
            maximum: Some(0),
        };
        let _ = setrlimit(Resource::Core, none);

        // A session of its own, without a controlling terminal to open.
        let _ = setsid();

        // Not std's `execvp`: glibc's runs a file the kernel can't execute
        // (ENOEXEC), such as a probe for an architecture without a binfmt
        // handler, as a shell script. Nor rustix's, which isn't stable API.
        // This also skips what std would do after `pre_exec`, so arguments
        // or environment variables set on the `Command` are ignored.
        ffi::execve(&self.path)
    }
}

mod ffi {
    use std::{ffi::CStr, io, ptr};

    unsafe extern "C" {
        static environ: *const *const libc::c_char;
    }

    /// Execute `path` with no arguments and our environment.
    pub(super) fn execve(path: &CStr) -> io::Error {
        let argv = [path.as_ptr(), ptr::null()];
        // SAFETY: `path` and `argv` are NUL-terminated, and `environ` is
        // the process's environment, which nothing changes in the forked
        // child.
        unsafe { libc::execve(path.as_ptr(), argv.as_ptr(), environ) };
        io::Error::last_os_error()
    }
}
