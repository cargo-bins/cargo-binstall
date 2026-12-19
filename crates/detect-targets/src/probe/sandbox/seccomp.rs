//! A seccomp filter making system calls no probe needs fail with EPERM.
//!
//! It denies rather than allows: a probe runs a loader, and maybe an
//! emulator such as qemu-user, whose system calls vary by version. Calls
//! needing a capability aren't listed: the probe has none, unless it runs
//! as root without CAP_SETPCAP, see [`Exec::run`](super::Exec::run).
//!
//! `socketcall`, which some 32-bit ABIs have, is denied outright, as its
//! arguments are in memory: there, a probe calling it gets no socket.
//!
//! The probe may itself be emulated, as may we. qemu-user refuses to
//! install a filter (EINVAL), so its probes run without one. FEX-Emu
//! emulates seccomp with the emulated architecture's call numbers and
//! `AUDIT_ARCH_*`, which is what [`DENIED`] is keyed by.

use std::{io, mem::offset_of};

use libc::c_long;
use linux_raw_sys::ptrace::{
    BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO,
    seccomp_data, sock_filter, sock_fprog,
};

/// The calls of one ABI to deny.
struct Calls {
    /// `socket`, denied unless for a Unix socket: an emulator may talk to
    /// a server of its own, e.g. FEX-Emu's FEXServer.
    socket: c_long,
    /// Debugging or reading other processes, keyrings, BPF, perf,
    /// userfaultfd and io_uring, and `$extra`.
    denied: &'static [c_long],
}

/// The [`Calls`] of `syscall_numbers::$abi`.
macro_rules! calls {
    ($abi:ident $(, $extra:ident)*) => {{
        use syscall_numbers::$abi::*;
        Calls {
            socket: SYS_socket,
            denied: &[
                SYS_ptrace, SYS_process_vm_readv, SYS_process_vm_writev,
                SYS_keyctl, SYS_add_key, SYS_request_key, SYS_bpf,
                SYS_perf_event_open, SYS_userfaultfd, SYS_io_uring_setup,
                $($extra),*
            ],
        }
    }};
}

/// The calls to deny, by the architecture making them, as
/// `AUDIT_ARCH_*`: ours and the other one sharing its kernel, if any,
/// e.g. i686 on x86_64, or x86_64 under a 32-bit x86 build. Calls of an
/// architecture not listed are allowed.
const DENIED: &[(u32, &[Calls])] = {
    use linux_raw_sys::ptrace::*;

    cfg_select! {
        // i686 has `socketcall`, whose arguments are in memory, so all
        // of them are denied. x32 calls have their own numbers, with
        // x86_64's arch.
        any(target_arch = "x86_64", target_arch = "x86") => &[
            (AUDIT_ARCH_X86_64, &[calls!(x86_64), calls!(x32)]),
            (AUDIT_ARCH_I386, &[calls!(x86, SYS_socketcall)]),
        ],
        any(target_arch = "aarch64", target_arch = "arm") => &[
            (AUDIT_ARCH_AARCH64, &[calls!(aarch64)]),
            (AUDIT_ARCH_ARM, &[calls!(arm)]),
        ],
        target_arch = "riscv64" => &[(AUDIT_ARCH_RISCV64, &[calls!(riscv64)])],
        target_arch = "loongarch64" => &[(AUDIT_ARCH_LOONGARCH64, &[calls!(loongarch64)])],
        all(target_arch = "powerpc64", target_endian = "little") => {
            &[(AUDIT_ARCH_PPC64LE, &[calls!(powerpc64, SYS_socketcall)])]
        }
        all(target_arch = "powerpc64", target_endian = "big") => {
            &[(AUDIT_ARCH_PPC64, &[calls!(powerpc64, SYS_socketcall)])]
        }
        target_arch = "s390x" => &[(AUDIT_ARCH_S390X, &[calls!(s390x, SYS_socketcall)])],
        _ => &[],
    }
};

/// Instructions checking `socket`, see [`socket`].
const SOCKET_LEN: usize = 5;

/// The filter has, for each architecture, a check of `arch`, a load of
/// the call's number, the checks of each [`Calls`], and an allow. At the
/// end, an allow for any other architecture.
const LEN: usize = {
    let mut len = 0;
    let mut i = 0;
    while i < DENIED.len() {
        len += 3 + calls_len(DENIED[i].1) + 1;
        i += 1;
    }
    if len > 0 { len + 1 } else { 0 }
};

const fn calls_len(abis: &[Calls]) -> usize {
    let mut len = 0;
    let mut i = 0;
    while i < abis.len() {
        len += SOCKET_LEN + 2 * abis[i].denied.len();
        i += 1;
    }
    len
}

/// A classic BPF instruction that doesn't jump. `BPF_K` in `code` says
/// its operand is the constant `k`, rather than the X register (`BPF_X`).
const fn stmt(code: u32, k: u32) -> sock_filter {
    sock_filter {
        code: code as u16,
        jt: 0,
        jf: 0,
        k,
    }
}

/// Load the 32-bit word at `offset` in [`seccomp_data`].
const fn load(offset: usize) -> sock_filter {
    stmt(BPF_LD | BPF_W | BPF_ABS, offset as u32)
}

/// Return the verdict `k` for the call.
const fn ret(k: u32) -> sock_filter {
    stmt(BPF_RET | BPF_K, k)
}

const ALLOW: sock_filter = ret(SECCOMP_RET_ALLOW);
const DENY: sock_filter = ret(SECCOMP_RET_ERRNO | libc::EPERM as u32);

/// If the loaded value is `k`, run the next instruction, else skip `skip`
/// of them.
const fn if_eq(k: u32, skip: usize) -> sock_filter {
    assert!(skip <= u8::MAX as usize);
    sock_filter {
        jf: skip as u8,
        ..stmt(BPF_JMP | BPF_JEQ | BPF_K, k)
    }
}

/// With the call's number loaded: if it is `nr`, allow it for a Unix
/// socket and deny it otherwise.
const fn socket(nr: c_long) -> [sock_filter; SOCKET_LEN] {
    // The domain, the low half of the first argument, a `u64`.
    let domain = offset_of!(seccomp_data, args) + if cfg!(target_endian = "big") { 4 } else { 0 };
    [
        if_eq(nr as u32, SOCKET_LEN - 1),
        load(domain),
        if_eq(libc::AF_UNIX as u32, 1),
        ALLOW,
        DENY,
    ]
}

/// The filter, empty if nothing is denied on this architecture. For each
/// `(arch, abis)` in [`DENIED`], it runs:
///
/// ```text
/// if data.arch == arch {
///     for calls in abis {
///         if data.nr == calls.socket {
///             return if data.args[0] as u32 == AF_UNIX { ALLOW } else { DENY };
///         }
///         for nr in calls.denied {
///             if data.nr == nr { return DENY; }
///         }
///     }
///     return ALLOW;
/// }
/// ```
///
/// and then `return ALLOW` for any other architecture.
pub(super) const FILTER: &[sock_filter] = &{
    let mut filter = [ALLOW; LEN];
    let mut at = 0;
    let mut i = 0;
    while i < DENIED.len() {
        let (arch, abis) = DENIED[i];
        // `if data.arch == arch`, else skip the rest of this block: the
        // load of `nr`, the checks of `abis` and the `return ALLOW`.
        filter[at] = load(offset_of!(seccomp_data, arch));
        filter[at + 1] = if_eq(arch, 1 + calls_len(abis) + 1);
        filter[at + 2] = load(offset_of!(seccomp_data, nr));
        at += 3;
        let mut j = 0;
        while j < abis.len() {
            let socket = socket(abis[j].socket);
            let mut k = 0;
            while k < SOCKET_LEN {
                filter[at] = socket[k];
                at += 1;
                k += 1;
            }
            let denied = abis[j].denied;
            let mut k = 0;
            while k < denied.len() {
                filter[at] = if_eq(denied[k] as u32, 1);
                filter[at + 1] = DENY;
                at += 2;
                k += 1;
            }
            j += 1;
        }
        // `return ALLOW`, already in place.
        at += 1;
        i += 1;
    }
    // Then the final `return ALLOW`, if any.
    assert!(at + 1 == LEN || LEN == 0);
    filter
};

/// Install `FILTER` for the calling thread, which needs no_new_privs.
pub(super) fn install() -> io::Result<()> {
    if FILTER.is_empty() {
        return Ok(());
    }
    let program = sock_fprog {
        len: LEN as u16,
        filter: FILTER.as_ptr().cast_mut(),
    };
    // SAFETY: the kernel copies the program, which only reads `FILTER`.
    let ret = unsafe {
        libc::prctl(
            libc::PR_SET_SECCOMP,
            libc::SECCOMP_MODE_FILTER as libc::c_ulong,
            &program as *const sock_fprog,
        )
    };
    if ret == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::process::CommandExt, process::Command};

    use super::*;

    /// What `FILTER` returns for a call, by interpreting it.
    fn run(arch: u32, nr: c_long, arg0: u64) -> u32 {
        let mut data: seccomp_data = unsafe { std::mem::zeroed() };
        data.arch = arch;
        data.nr = nr as _;
        data.args[0] = arg0;
        // SAFETY: `seccomp_data` is plain integers.
        let bytes = unsafe {
            std::slice::from_raw_parts((&raw const data).cast::<u8>(), size_of::<seccomp_data>())
        };
        let (mut acc, mut pc) = (0, 0);
        loop {
            let insn = FILTER[pc];
            pc += 1;
            match u32::from(insn.code) {
                code if code == BPF_LD | BPF_W | BPF_ABS => {
                    let at = insn.k as usize;
                    acc = u32::from_ne_bytes(bytes[at..at + 4].try_into().unwrap());
                }
                code if code == BPF_JMP | BPF_JEQ | BPF_K => {
                    pc += usize::from(if acc == insn.k { insn.jt } else { insn.jf });
                }
                code if code == BPF_RET | BPF_K => return insn.k,
                code => panic!("unexpected instruction {code:#x}"),
            }
        }
    }

    /// Every listed call is denied for its architecture only, and `socket`
    /// unless for a Unix socket.
    #[test]
    fn filter_denies_listed_calls() {
        let (allow, deny) = (ALLOW.k, DENY.k);
        let (unix, inet) = (libc::AF_UNIX as u64, libc::AF_INET as u64);
        for (arch, abis) in DENIED {
            let listed = |nr| abis.iter().any(|abi| abi.denied.contains(&nr));
            let socket = |nr| abis.iter().any(|abi| abi.socket == nr);
            // Every number of an ABI, x32's included.
            for nr in (0..0x800).chain(0x4000_0000..0x4000_0800) {
                let expected = if listed(nr) || socket(nr) {
                    deny
                } else {
                    allow
                };
                assert_eq!(run(*arch, nr, inet), expected, "{arch:#x} {nr}");
                // Only for the listed architectures.
                assert_eq!(run(0, nr, inet), allow, "{nr}");
            }
            for abi in *abis {
                assert_eq!(run(*arch, abi.socket, unix), allow);
                // Only the low half is the domain.
                assert_eq!(run(*arch, abi.socket, unix | 1 << 32), allow);
            }
        }
    }

    /// A denied call fails with EPERM, and others, such as `execve` or a Unix
    /// `socket`, work.
    #[test]
    fn denied_calls_fail() {
        if FILTER.is_empty() {
            return; // nothing denied on this architecture
        }
        let mut command = Command::new("true");
        // SAFETY: only system calls between fork and exec.
        unsafe {
            command.pre_exec(|| {
                rustix::thread::set_no_new_privs(true)?;
                install()?;
                // Not `libc::socket`, which may call `socketcall`.
                let socket = |domain: libc::c_int| {
                    libc::syscall(libc::SYS_socket, domain, libc::SOCK_STREAM, 0)
                };
                if socket(libc::AF_UNIX) < 0 {
                    return Err(io::Error::other("a Unix socket was denied"));
                }
                let fd = socket(libc::AF_INET);
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EPERM) if fd < 0 => Ok(()),
                    _ => Err(io::Error::other("an IP socket wasn't denied")),
                }
            })
        };
        assert!(command.status().unwrap().success());
    }
}
