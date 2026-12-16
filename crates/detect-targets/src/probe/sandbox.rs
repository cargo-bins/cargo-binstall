//! Restrictions on probe executables, applied in the forked child just
//! before it executes one.
//!
//! A probe only runs our stub, a loader from the probe table and the
//! system's libc, but the loader reads version names taken from a
//! downloaded binary, so the probe gets as little as possible.

use std::io;

use rustix::{
    process::{Resource, Rlimit, setrlimit, setsid},
    thread::{
        CapabilitiesSecureBits, clear_ambient_capability_set, set_capabilities_secure_bits,
        set_no_new_privs,
    },
};

/// Restrict the calling process, about to execute a probe.
///
/// Every step is best effort: one the kernel doesn't support, or that
/// needs a privilege we don't have and so has nothing to take away, is
/// skipped.
///
/// It runs between `fork` and `exec`, so it only makes system calls,
/// which are async-signal-safe.
pub(super) fn restrict() -> io::Result<()> {
    // Only stdin, stdout and stderr stay open in the probe. Ours are all
    // close-on-exec already, but not ones inherited from our parent, e.g.
    // cargo's jobserver pipes.
    let _ = ffi::close_range_cloexec(3);

    // Nothing the probe executes, the loader or a binfmt handler included,
    // can gain privileges through setuid or file capabilities.
    let _ = set_no_new_privs(true);

    // As root, the probe gets no capabilities: the kernel grants root none
    // at exec with NO_ROOT, and the ambient set is empty. Without
    // CAP_SETPCAP the secure bits can't be set, but then there are no
    // root capabilities to take away either.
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

    Ok(())
}

mod ffi {
    use std::io;

    /// Mark every file descriptor from `first` on close-on-exec: Linux
    /// 5.11 and later.
    pub(super) fn close_range_cloexec(first: u32) -> io::Result<()> {
        // From the kernel's `linux/close_range.h`; libc lacks it on Android.
        const CLOSE_RANGE_CLOEXEC: libc::c_uint = 1 << 2;

        // SAFETY: close_range only changes flags of this process's file
        // descriptors, and takes no pointers.
        let ret =
            unsafe { libc::syscall(libc::SYS_close_range, first, u32::MAX, CLOSE_RANGE_CLOEXEC) };
        match ret {
            0 => Ok(()),
            _ => Err(io::Error::last_os_error()),
        }
    }
}
