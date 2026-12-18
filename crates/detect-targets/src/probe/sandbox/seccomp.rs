//! A seccomp filter making system calls no probe needs fail with EPERM.
//!
//! It denies rather than allows: a probe runs a loader, and maybe an
//! emulator such as qemu-user, whose system calls vary by version.

use std::{io, mem::offset_of};

use linux_raw_sys::ptrace::{
    BPF_ABS, BPF_JEQ, BPF_JMP, BPF_K, BPF_LD, BPF_RET, BPF_W, SECCOMP_RET_ALLOW, SECCOMP_RET_ERRNO,
    seccomp_data, sock_filter, sock_fprog,
};

/// Networking, debugging or writing to other processes, namespaces and
/// mounts, kernel modules, keyrings and BPF, as numbered by
/// `syscall_numbers::$arch`, followed by `$extra` calls.
macro_rules! denied {
    ($arch:ident $(, $extra:ident)*) => {{
        use syscall_numbers::$arch::*;
        &[
            SYS_socket, SYS_ptrace, SYS_process_vm_readv, SYS_process_vm_writev,
            SYS_mount, SYS_umount2, SYS_unshare, SYS_setns, SYS_bpf,
            SYS_perf_event_open, SYS_keyctl, SYS_add_key, SYS_request_key,
            SYS_init_module, SYS_finit_module, SYS_kexec_load, SYS_userfaultfd,
            SYS_io_uring_setup, SYS_open_by_handle_at, $($extra),*
        ]
    }};
}

/// The calls to deny, by the architecture making them, as
/// `AUDIT_ARCH_*`. A compat architecture, e.g. i686 on x86_64, has calls
/// of its own. Calls of an architecture not listed are allowed.
const DENIED: &[(u32, &[&[libc::c_long]])] = {
    use linux_raw_sys::ptrace::*;

    cfg_select! {
        target_arch = "x86_64" => &[
            // x32 calls have their own numbers, with the same arch.
            (AUDIT_ARCH_X86_64, &[denied!(x86_64), denied!(x32)]),
            (AUDIT_ARCH_I386, &[denied!(x86, SYS_socketcall)]),
        ],
        target_arch = "x86" => &[(AUDIT_ARCH_I386, &[denied!(x86, SYS_socketcall)])],
        target_arch = "aarch64" => &[
            (AUDIT_ARCH_AARCH64, &[denied!(aarch64)]),
            (AUDIT_ARCH_ARM, &[denied!(arm)]),
        ],
        target_arch = "arm" => &[(AUDIT_ARCH_ARM, &[denied!(arm)])],
        target_arch = "riscv64" => &[(AUDIT_ARCH_RISCV64, &[denied!(riscv64)])],
        target_arch = "loongarch64" => &[(AUDIT_ARCH_LOONGARCH64, &[denied!(loongarch64)])],
        all(target_arch = "powerpc64", target_endian = "little") => {
            &[(AUDIT_ARCH_PPC64LE, &[denied!(powerpc64, SYS_socketcall)])]
        }
        all(target_arch = "powerpc64", target_endian = "big") => {
            &[(AUDIT_ARCH_PPC64, &[denied!(powerpc64, SYS_socketcall)])]
        }
        target_arch = "s390x" => &[(AUDIT_ARCH_S390X, &[denied!(s390x, SYS_socketcall)])],
        _ => &[],
    }
};

/// The filter has, for each architecture, a check of `arch`, a load of
/// the call's number, a check and deny for each call, and an allow. At
/// the end, an allow for any other architecture.
const LEN: usize = {
    let mut len = 0;
    let mut i = 0;
    while i < DENIED.len() {
        len += 4 + 2 * calls(DENIED[i].1);
        i += 1;
    }
    if len > 0 { len + 1 } else { 0 }
};

const fn calls(lists: &[&[libc::c_long]]) -> usize {
    let mut n = 0;
    let mut i = 0;
    while i < lists.len() {
        n += lists[i].len();
        i += 1;
    }
    n
}

/// The filter, empty if nothing is denied on this architecture.
pub(super) static FILTER: [sock_filter; LEN] = {
    const fn stmt(code: u32, k: u32) -> sock_filter {
        sock_filter {
            code: code as u16,
            jt: 0,
            jf: 0,
            k,
        }
    }
    const fn load(offset: usize) -> sock_filter {
        stmt(BPF_LD | BPF_W | BPF_ABS, offset as u32)
    }
    const fn ret(k: u32) -> sock_filter {
        stmt(BPF_RET | BPF_K, k)
    }
    /// If the loaded value is `k`, run the next instruction, else skip
    /// `skip` of them.
    const fn if_eq(k: u32, skip: usize) -> sock_filter {
        assert!(skip <= u8::MAX as usize);
        sock_filter {
            jf: skip as u8,
            ..stmt(BPF_JMP | BPF_JEQ | BPF_K, k)
        }
    }

    let mut filter = [ret(SECCOMP_RET_ALLOW); LEN];
    let mut at = 0;
    let mut i = 0;
    while i < DENIED.len() {
        let (arch, lists) = DENIED[i];
        // Past the load, the calls and the allow.
        filter[at] = load(offset_of!(seccomp_data, arch));
        filter[at + 1] = if_eq(arch, 1 + 2 * calls(lists) + 1);
        filter[at + 2] = load(offset_of!(seccomp_data, nr));
        at += 3;
        let mut j = 0;
        while j < lists.len() {
            let mut k = 0;
            while k < lists[j].len() {
                filter[at] = if_eq(lists[j][k] as u32, 1);
                filter[at + 1] = ret(SECCOMP_RET_ERRNO | libc::EPERM as u32);
                at += 2;
                k += 1;
            }
            j += 1;
        }
        // The allow, already in place.
        at += 1;
        i += 1;
    }
    // Then the final allow, if any.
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

    /// A denied call fails with EPERM, and others, such as `execve`, work.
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
                let fd = libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0);
                match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EPERM) if fd < 0 => Ok(()),
                    _ => Err(io::Error::other("socket wasn't denied")),
                }
            })
        };
        assert!(command.status().unwrap().success());
    }
}
