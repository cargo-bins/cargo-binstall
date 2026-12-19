//! Synthesis of minimal dynamically-linked ELF executables used as
//! loader probes.
//!
//! The synthesized binary consists of an ELF header, six program
//! headers (`PT_PHDR`, two `PT_LOAD`s, `PT_INTERP`, `PT_DYNAMIC`,
//! `PT_GNU_STACK`), the interpreter path string, an empty-but-valid
//! dynamic section (empty `DT_HASH`, one null `DT_SYMTAB` entry, a
//! `DT_STRTAB` — glibc's loader dereferences these for the
//! main program without checking they exist) and a tiny
//! `exit_group(0)` stub as the entry point. There are no section
//! headers, no relocations and, unless glibc versions are given (see
//! below), no `DT_NEEDED` entries, so a clean `exit(0)` proves exactly
//! one thing: the kernel found and successfully ran the dynamic loader
//! at the embedded `PT_INTERP` path.
//!
//! Given glibc version names, the probe also needs `libc.so.6` with
//! those versions (`DT_NEEDED`, `DT_VERNEED`, and a `DT_VERSYM` that
//! glibc's loader requires along with it), so a clean exit also proves
//! that the loader found a `libc.so.6` defining all of them.
//!
//! The binary is emitted as `ET_DYN` (PIE-style) since every loader
//! accepts that, including Android's bionic linker which rejects
//! `ET_EXEC`. The stub contains no absolute addresses, so it needs no
//! relocations regardless of the load base.
//!
//! The dynamic section must be writable: glibc before 2.34 relocates
//! the `DT_HASH`, `DT_STRTAB`, `DT_SYMTAB`, ... pointers of a PIE in
//! place, and crashes on a read-only one. A writable+executable
//! segment would be refused by hardened kernels, so a second, read+write
//! `PT_LOAD` maps the dynamic section again at [`RW_BIAS`] above the
//! read+execute one, and `PT_DYNAMIC` points there.
//!
//! [`write()`] is a `const fn`, so the table's probes without glibc
//! versions are also synthesized at compile time (see `table.rs`). They
//! are still synthesized at run time too: storing them would take more
//! space than the code, which the glibc versions need anyway.

use goblin::elf::{
    dynamic::{
        DT_HASH, DT_NEEDED, DT_NULL, DT_STRSZ, DT_STRTAB, DT_SYMENT, DT_SYMTAB, DT_VERNEED,
        DT_VERNEEDNUM, DT_VERSYM, dyn32, dyn64,
    },
    header::{
        EI_CLASS, EI_DATA, EI_VERSION, ELFMAG, ET_DYN, EV_CURRENT, SIZEOF_IDENT, header32, header64,
    },
    program_header::{
        PF_R, PF_W, PF_X, PT_DYNAMIC, PT_GNU_STACK, PT_INTERP, PT_LOAD, PT_PHDR, program_header32,
        program_header64,
    },
    sym::{sym32, sym64},
    symver::{VER_NDX_GLOBAL, VER_NDX_LOCAL, VERSYM_VERSION},
};

/// How far above its file offset the dynamic section is mapped
/// read+write. Its page must not overlap the read+execute mapping's, so
/// this is the largest page size of any probed architecture (64 KiB,
/// e.g. arm64, ppc64 and loongarch64), and the whole file must fit
/// below it.
pub(crate) const RW_BIAS: usize = 0x10000;

/// ELF file class, `e_ident[EI_CLASS]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Class {
    Elf32 = 1,
    Elf64 = 2,
}

/// ELF data encoding, `e_ident[EI_DATA]`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub(crate) enum Endian {
    Little = 1,
    Big = 2,
}

/// Everything needed to synthesize one probe executable.
pub(crate) struct ElfSpec {
    pub(crate) class: Class,
    pub(crate) endian: Endian,
    pub(crate) e_machine: u16,
    pub(crate) e_flags: u32,
    /// Absolute path of the dynamic loader to put in `PT_INTERP`.
    pub(crate) interp: &'static str,
    /// Machine code performing `exit_group(0)`, used as the entry point.
    pub(crate) stub: &'static [u8],
}

/// Synthesize the probe executable described by `spec`.
///
/// With `with_interp` set, the executable carries a `PT_INTERP` and
/// running it exercises the dynamic loader at `spec.interp`. Without
/// it, the executable is static: the kernel jumps straight to the
/// stub, so a clean exit only proves the kernel can execute this
/// architecture (natively, via compat mode, or through a binfmt
/// handler).
///
/// With `glibc_versions`, such as `GLIBC_2.39`, the executable also
/// needs `libc.so.6` defining all of them. They need a loader, and so
/// `with_interp`.
pub(crate) fn synthesize(spec: &ElfSpec, with_interp: bool, glibc_versions: &[&str]) -> Vec<u8> {
    let mut buf = vec![0; Layout::new(spec, with_interp, glibc_versions).total];
    write(spec, with_interp, glibc_versions, &mut buf);
    buf
}

/// The file offsets of a probe executable's parts. Since it is
/// `ET_DYN`, virtual addresses equal file offsets (the read+execute
/// `PT_LOAD` maps the whole file at base 0), except for the dynamic
/// section, see [`RW_BIAS`].
struct Layout {
    with_interp: bool,
    ehsize: usize,
    /// The program headers, which follow the ELF header.
    phoff: usize,
    phentsize: usize,
    phnum: usize,
    interp: usize,
    interp_size: usize,
    /// `DT_HASH`, empty: `nbucket = 1, nchain = 1, bucket[0] = 0, chain[0] = 0`.
    hash: usize,
    /// `DT_SYMTAB` with only the mandatory null symbol.
    symtab: usize,
    syment: usize,
    /// `DT_VERSYM`: the null symbol's version, an `Elf_Versym` (u16).
    versym: usize,
    /// `DT_STRTAB`: the initial NUL, then any names of `DT_VERNEED`.
    strtab: usize,
    strsz: usize,
    /// `DT_VERNEED`, if any: a `Verneed` for libc.so.6 and a `Vernaux` per
    /// version.
    verneed: usize,
    dynamic: usize,
    dynamic_size: usize,
    stub: usize,
    total: usize,
}

const LIBC: &str = "libc.so.6";

impl Layout {
    /// The layout of [`synthesize`]'s executable, see [`write()`] for the
    /// panics.
    const fn new(spec: &ElfSpec, with_interp: bool, glibc_versions: &[&str]) -> Self {
        let (ehsize, phentsize, dynent, syment) = match spec.class {
            Class::Elf32 => (
                header32::SIZEOF_EHDR,
                program_header32::SIZEOF_PHDR,
                dyn32::SIZEOF_DYN,
                sym32::SIZEOF_SYM,
            ),
            Class::Elf64 => (
                header64::SIZEOF_EHDR,
                program_header64::SIZEOF_PHDR,
                dyn64::SIZEOF_DYN,
                sym64::SIZEOF_SYM,
            ),
        };
        assert!(with_interp || glibc_versions.is_empty());
        // Version indices (`vna_other`) are 15-bit, after VER_NDX_GLOBAL.
        assert!(glibc_versions.len() < (VERSYM_VERSION - VER_NDX_GLOBAL) as usize);

        // PT_PHDR, [PT_INTERP,] PT_LOAD (R+X), PT_LOAD (R+W), PT_DYNAMIC,
        // PT_GNU_STACK
        let phnum = if with_interp { 6 } else { 5 };
        let phoff = ehsize;
        let interp = phoff + phnum * phentsize;
        let interp_size = if with_interp {
            spec.interp.len() + 1 // including NUL
        } else {
            0
        };
        let hash = (interp + interp_size).next_multiple_of(8);
        let symtab = hash + 4 * size_of::<u32>();
        let versym = symtab + syment;
        let strtab = versym + size_of::<u16>();
        let mut strsz = 1;
        // DT_HASH, DT_STRTAB, DT_SYMTAB, DT_STRSZ, DT_SYMENT, DT_NULL
        let mut dynamic_count = 6;
        if !glibc_versions.is_empty() {
            strsz += LIBC.len() + 1;
            let mut i = 0;
            while i < glibc_versions.len() {
                strsz += glibc_versions[i].len() + 1;
                i += 1;
            }
            // DT_NEEDED, DT_VERSYM, DT_VERNEED, DT_VERNEEDNUM
            dynamic_count += 4;
        }
        let verneed = (strtab + strsz).next_multiple_of(8);
        let verneed_size = if glibc_versions.is_empty() {
            0
        } else {
            size_of::<Verneed>() + glibc_versions.len() * size_of::<Vernaux>()
        };
        let dynamic = (verneed + verneed_size).next_multiple_of(8);
        let dynamic_size = dynamic_count * dynent;
        let stub = (dynamic + dynamic_size).next_multiple_of(16);
        let total = stub + spec.stub.len();
        assert!(total <= RW_BIAS, "the probe must fit below RW_BIAS");
        Self {
            with_interp,
            ehsize,
            phoff,
            phentsize,
            phnum,
            interp,
            interp_size,
            hash,
            symtab,
            syment,
            versym,
            strtab,
            strsz,
            verneed,
            dynamic,
            dynamic_size,
            stub,
            total,
        }
    }
}

/// Write the executable of [`synthesize`] to the start of `buf`, which
/// must be zeros: everything not written (padding, the null symbol, the
/// hash table's bucket and chain) is zero.
///
/// Panics if `buf` is too small, the executable doesn't fit below
/// [`RW_BIAS`], or it has more versions than a `vna_other` can number.
pub(crate) const fn write(
    spec: &ElfSpec,
    with_interp: bool,
    glibc_versions: &[&str],
    buf: &mut [u8],
) {
    let l = &Layout::new(spec, with_interp, glibc_versions);
    let mut w = Writer {
        buf,
        pos: 0,
        class: spec.class,
        e: spec.endian,
    };

    w.ehdr(spec, l);

    // The gABI wants PT_PHDR and PT_INTERP before any PT_LOAD.
    //
    // PT_PHDR is required: it is how the dynamic loader computes the
    // load base of an ET_DYN main program (l_addr = AT_PHDR -
    // PT_PHDR.p_vaddr); without it glibc assumes a load base of 0 and
    // crashes dereferencing unrelocated p_vaddr values.
    let (dynamic, dynamic_size) = (l.dynamic, l.dynamic_size);
    w.phdr(PT_PHDR, PF_R, l.phoff, 0, l.phnum * l.phentsize, 8);
    if l.with_interp {
        w.phdr(PT_INTERP, PF_R, l.interp, 0, l.interp_size, 1);
    }
    w.phdr(PT_LOAD, PF_R | PF_X, 0, 0, l.total, 0x1000);
    w.phdr(PT_LOAD, PF_R | PF_W, dynamic, RW_BIAS, dynamic_size, 0x1000);
    w.phdr(PT_DYNAMIC, PF_R | PF_W, dynamic, RW_BIAS, dynamic_size, 8);
    w.phdr(PT_GNU_STACK, PF_R | PF_W, 0, 0, 0, 0x10);

    if l.with_interp {
        // NUL-terminated by the zeroed byte that follows.
        w.bytes(spec.interp.as_bytes());
    }

    // Hash table: nbucket = nchain = 1.
    w.pos = l.hash;
    let e = w.e;
    w.bytes(&bytes_of!([e.u32(1), e.u32(1)], [u32; 2]));

    w.pos = l.versym;
    w.bytes(&e.u16(VER_NDX_LOCAL).to_ne_bytes());

    // The string table's names, after its initial NUL, and the version
    // needs, each naming one of them.
    if !glibc_versions.is_empty() {
        let libc = 1;
        w.pos = l.strtab + libc;
        w.bytes(LIBC.as_bytes());

        w.pos = l.verneed;
        let need = Verneed {
            vn_version: e.u16(VER_NEED_CURRENT),
            vn_cnt: e.u16(glibc_versions.len() as u16),
            vn_file: e.u32(libc as u32),
            vn_aux: e.u32(size_of::<Verneed>() as u32),
            vn_next: 0,
        };
        w.bytes(&bytes_of!(need, Verneed));

        let mut name = libc + LIBC.len() + 1;
        let mut i = 0;
        while i < glibc_versions.len() {
            let version = glibc_versions[i].as_bytes();
            let last = i + 1 == glibc_versions.len();
            let aux = Vernaux {
                vna_hash: e.u32(elf_hash(version)),
                vna_flags: 0,
                vna_other: e.u16(VER_NDX_GLOBAL + 1 + i as u16),
                vna_name: e.u32(name as u32),
                vna_next: if last {
                    0
                } else {
                    e.u32(size_of::<Vernaux>() as u32)
                },
            };
            w.bytes(&bytes_of!(aux, Vernaux));

            let vernaux = w.pos;
            w.pos = l.strtab + name;
            w.bytes(version);
            w.pos = vernaux;
            name += version.len() + 1;
            i += 1;
        }
    }

    w.pos = l.dynamic;
    w.dyn_entry(DT_HASH, l.hash);
    w.dyn_entry(DT_STRTAB, l.strtab);
    w.dyn_entry(DT_SYMTAB, l.symtab);
    w.dyn_entry(DT_STRSZ, l.strsz);
    w.dyn_entry(DT_SYMENT, l.syment);
    if !glibc_versions.is_empty() {
        w.dyn_entry(DT_NEEDED, 1);
        w.dyn_entry(DT_VERSYM, l.versym);
        w.dyn_entry(DT_VERNEED, l.verneed);
        w.dyn_entry(DT_VERNEEDNUM, 1);
    }
    w.dyn_entry(DT_NULL, 0);

    w.pos = l.stub;
    w.bytes(spec.stub);
}

/// The bytes of `$value`, of type `$ty`, which must be `repr(C)` with only
/// integer fields and no padding, and hold its fields in the byte order
/// of the executable (see [`Endian::u16`]).
macro_rules! bytes_of {
    ($value:expr, $ty:ty) => {{
        let value: $ty = $value;
        // SAFETY: `$ty` has no padding (checked below), so all
        // its bytes are initialized integer bytes.
        unsafe { core::mem::transmute::<$ty, [u8; size_of::<$ty>()]>(value) }
    }};
}
use bytes_of;

// The structures `bytes_of!` is used on are their on-disk sizes, the sums
// of their fields' sizes, so they have no padding.
const _: () = {
    assert!(size_of::<header32::Header>() == header32::SIZEOF_EHDR);
    assert!(size_of::<header64::Header>() == header64::SIZEOF_EHDR);
    assert!(size_of::<program_header32::ProgramHeader>() == program_header32::SIZEOF_PHDR);
    assert!(size_of::<program_header64::ProgramHeader>() == program_header64::SIZEOF_PHDR);
    assert!(size_of::<dyn32::Dyn>() == dyn32::SIZEOF_DYN);
    assert!(size_of::<dyn64::Dyn>() == dyn64::SIZEOF_DYN);
    assert!(size_of::<Verneed>() == 2 + 2 + 4 + 4 + 4);
    assert!(size_of::<Vernaux>() == 4 + 2 + 2 + 4 + 4);
};

/// `Elf32_Verneed` and `Elf64_Verneed`, which are the same: the versions
/// needed from one library. goblin's is private.
#[repr(C)]
struct Verneed {
    vn_version: u16,
    vn_cnt: u16,
    vn_file: u32,
    vn_aux: u32,
    vn_next: u32,
}

/// `Elf32_Vernaux` and `Elf64_Vernaux`, which are the same: one version
/// needed. goblin's is private.
#[repr(C)]
struct Vernaux {
    vna_hash: u32,
    vna_flags: u16,
    vna_other: u16,
    vna_name: u32,
    vna_next: u32,
}

/// `vn_version` of the only `Verneed` format there is.
const VER_NEED_CURRENT: u16 = 1;

impl Endian {
    const fn is_native(self) -> bool {
        matches!(self, Endian::Little) == cfg!(target_endian = "little")
    }

    /// `value` in this byte order, stored as a native integer: its native
    /// bytes are the bytes of the field in the executable.
    const fn u16(self, value: u16) -> u16 {
        if self.is_native() {
            value
        } else {
            value.swap_bytes()
        }
    }

    /// See [`Self::u16`].
    const fn u32(self, value: u32) -> u32 {
        if self.is_native() {
            value
        } else {
            value.swap_bytes()
        }
    }

    /// See [`Self::u16`].
    const fn u64(self, value: u64) -> u64 {
        if self.is_native() {
            value
        } else {
            value.swap_bytes()
        }
    }
}

/// Writes ELF structures of the executable's class and byte order.
struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
    class: Class,
    e: Endian,
}

impl Writer<'_> {
    const fn bytes(&mut self, bytes: &[u8]) {
        let (_, rest) = self.buf.split_at_mut(self.pos);
        rest.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.pos += bytes.len();
    }

    /// The `Elf_Ehdr`.
    const fn ehdr(&mut self, spec: &ElfSpec, l: &Layout) {
        let e = self.e;
        let mut e_ident = [0; SIZEOF_IDENT];
        e_ident.split_at_mut(ELFMAG.len()).0.copy_from_slice(ELFMAG);
        e_ident[EI_CLASS] = spec.class as u8;
        e_ident[EI_DATA] = spec.endian as u8;
        e_ident[EI_VERSION] = EV_CURRENT;
        match self.class {
            Class::Elf32 => self.bytes(&bytes_of!(
                header32::Header {
                    e_ident,
                    e_type: e.u16(ET_DYN),
                    e_machine: e.u16(spec.e_machine),
                    e_version: e.u32(EV_CURRENT as u32),
                    e_entry: e.u32(l.stub as u32),
                    e_phoff: e.u32(l.phoff as u32),
                    e_shoff: 0, // no section headers
                    e_flags: e.u32(spec.e_flags),
                    e_ehsize: e.u16(l.ehsize as u16),
                    e_phentsize: e.u16(l.phentsize as u16),
                    e_phnum: e.u16(l.phnum as u16),
                    e_shentsize: 0,
                    e_shnum: 0,
                    e_shstrndx: 0,
                },
                header32::Header
            )),
            Class::Elf64 => self.bytes(&bytes_of!(
                header64::Header {
                    e_ident,
                    e_type: e.u16(ET_DYN),
                    e_machine: e.u16(spec.e_machine),
                    e_version: e.u32(EV_CURRENT as u32),
                    e_entry: e.u64(l.stub as u64),
                    e_phoff: e.u64(l.phoff as u64),
                    e_shoff: 0, // no section headers
                    e_flags: e.u32(spec.e_flags),
                    e_ehsize: e.u16(l.ehsize as u16),
                    e_phentsize: e.u16(l.phentsize as u16),
                    e_phnum: e.u16(l.phnum as u16),
                    e_shentsize: 0,
                    e_shnum: 0,
                    e_shstrndx: 0,
                },
                header64::Header
            )),
        }
    }

    /// An `Elf_Phdr` of a segment whose size in memory equals its size in
    /// the file, mapped at `bias` above its file offset.
    const fn phdr(
        &mut self,
        p_type: u32,
        p_flags: u32,
        offset: usize,
        bias: usize,
        size: usize,
        align: usize,
    ) {
        let e = self.e;
        let vaddr = bias + offset;
        match self.class {
            Class::Elf32 => self.bytes(&bytes_of!(
                program_header32::ProgramHeader {
                    p_type: e.u32(p_type),
                    p_offset: e.u32(offset as u32),
                    p_vaddr: e.u32(vaddr as u32),
                    p_paddr: e.u32(vaddr as u32),
                    p_filesz: e.u32(size as u32),
                    p_memsz: e.u32(size as u32),
                    p_flags: e.u32(p_flags),
                    p_align: e.u32(align as u32),
                },
                program_header32::ProgramHeader
            )),
            Class::Elf64 => self.bytes(&bytes_of!(
                program_header64::ProgramHeader {
                    p_type: e.u32(p_type),
                    p_flags: e.u32(p_flags),
                    p_offset: e.u64(offset as u64),
                    p_vaddr: e.u64(vaddr as u64),
                    p_paddr: e.u64(vaddr as u64),
                    p_filesz: e.u64(size as u64),
                    p_memsz: e.u64(size as u64),
                    p_align: e.u64(align as u64),
                },
                program_header64::ProgramHeader
            )),
        }
    }

    /// An `Elf_Dyn`.
    const fn dyn_entry(&mut self, d_tag: u64, d_val: usize) {
        let e = self.e;
        match self.class {
            Class::Elf32 => self.bytes(&bytes_of!(
                dyn32::Dyn {
                    d_tag: e.u32(d_tag as u32),
                    d_val: e.u32(d_val as u32),
                },
                dyn32::Dyn
            )),
            Class::Elf64 => self.bytes(&bytes_of!(
                dyn64::Dyn {
                    d_tag: e.u64(d_tag),
                    d_val: e.u64(d_val as u64),
                },
                dyn64::Dyn
            )),
        }
    }
}

/// The System V ABI `elf_hash` of a version name, `vna_hash`, which the
/// loader compares with the `vd_hash` of the library's definition.
const fn elf_hash(name: &[u8]) -> u32 {
    let mut h: u32 = 0;
    let mut i = 0;
    while i < name.len() {
        h = (h << 4).wrapping_add(name[i] as u32);
        let g = h & 0xf000_0000;
        h = (h ^ (g >> 24)) & !g;
        i += 1;
    }
    h
}

#[cfg(test)]
mod tests {
    use goblin::{
        container::{Container, Ctx},
        elf::{Header, ProgramHeader},
    };
    use scroll::{IOwrite, Pread, SizeWith, ctx::SizeWith as _};

    use super::*;

    /// `Elf32_Verneed` and `Elf64_Verneed`, which are the same: the
    /// versions needed from one library.
    #[derive(IOwrite, SizeWith)]
    struct Verneed {
        vn_version: u16,
        vn_cnt: u16,
        vn_file: u32,
        vn_aux: u32,
        vn_next: u32,
    }

    /// `Elf32_Vernaux` and `Elf64_Vernaux`, which are the same: one
    /// version needed.
    #[derive(IOwrite, SizeWith)]
    struct Vernaux {
        vna_hash: u32,
        vna_flags: u16,
        vna_other: u16,
        vna_name: u32,
        vna_next: u32,
    }

    /// goblin's parsing context for `spec`.
    fn ctx(spec: &ElfSpec) -> Ctx {
        let container = match spec.class {
            Class::Elf32 => Container::Little,
            Class::Elf64 => Container::Big,
        };
        let endian = match spec.endian {
            Endian::Little => scroll::Endian::Little,
            Endian::Big => scroll::Endian::Big,
        };
        Ctx::new(container, endian)
    }

    fn x86_64_gnu_spec() -> ElfSpec {
        ElfSpec {
            class: Class::Elf64,
            endian: Endian::Little,
            e_machine: 62, // EM_X86_64
            e_flags: 0,
            interp: "/lib64/ld-linux-x86-64.so.2",
            stub: &[0xb8, 0xe7, 0, 0, 0, 0x31, 0xff, 0x0f, 0x05],
        }
    }

    #[test]
    fn elf64_layout() {
        let spec = x86_64_gnu_spec();
        let elf = synthesize(&spec, true, &[]);

        // ELF magic, class, endian
        assert_eq!(&elf[..6], &[0x7f, b'E', b'L', b'F', 2, 1]);
        // e_type = ET_DYN, e_machine = EM_X86_64
        assert_eq!(&elf[16..20], &[3, 0, 62, 0]);
        // e_phoff = 64
        assert_eq!(&elf[32..40], 64u64.to_le_bytes());
        // e_phnum = 6
        assert_eq!(&elf[56..58], 6u16.to_le_bytes());

        // PT_INTERP segment contains the loader path with NUL
        let interp_off = 64 + 6 * 56;
        assert_eq!(
            &elf[interp_off..interp_off + spec.interp.len() + 1],
            b"/lib64/ld-linux-x86-64.so.2\0",
        );

        // entry points at the stub, which sits at the end of the file
        let entry = u64::from_le_bytes(elf[24..32].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..], spec.stub);
        // and is 16-byte aligned
        assert_eq!(entry % 16, 0);
    }

    #[test]
    fn elf32_layout() {
        let spec = ElfSpec {
            class: Class::Elf32,
            endian: Endian::Little,
            e_machine: 3, // EM_386
            e_flags: 0,
            interp: "/lib/ld-linux.so.2",
            stub: &[0x31, 0xdb, 0xb8, 0xfc, 0, 0, 0, 0xcd, 0x80],
        };
        let elf = synthesize(&spec, true, &[]);

        assert_eq!(&elf[..6], &[0x7f, b'E', b'L', b'F', 1, 1]);
        // e_phoff = 52
        assert_eq!(&elf[28..32], 52u32.to_le_bytes());

        let interp_off = 52 + 6 * 32;
        assert_eq!(
            &elf[interp_off..interp_off + spec.interp.len() + 1],
            b"/lib/ld-linux.so.2\0",
        );

        let entry = u32::from_le_bytes(elf[24..28].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..], spec.stub);
    }

    #[test]
    fn big_endian_fields() {
        let spec = ElfSpec {
            class: Class::Elf64,
            endian: Endian::Big,
            e_machine: 22, // EM_S390
            e_flags: 0,
            interp: "/lib/ld64.so.1",
            stub: &[0xa7, 0x29, 0, 0, 0x0a, 0xf8],
        };
        let elf = synthesize(&spec, true, &[]);

        assert_eq!(&elf[..6], &[0x7f, b'E', b'L', b'F', 2, 2]);
        assert_eq!(&elf[16..20], &[0, 3, 0, 22]);
        assert_eq!(&elf[32..40], 64u64.to_be_bytes());
    }

    /// Hashes as in `readelf -V` of a glibc binary.
    #[test]
    fn version_hashes() {
        assert_eq!(elf_hash(b"GLIBC_2.3"), 0x0d69_6913);
        assert_eq!(elf_hash(b"GLIBC_2.3.4"), 0x0969_1974);
        assert_eq!(elf_hash(b"GLIBC_2.16"), 0x0696_9196);
    }

    #[test]
    fn glibc_versions_need_libc() {
        use goblin::elf::{Elf, dynamic::DT_VERNEED};

        let bytes = synthesize(&x86_64_gnu_spec(), true, &["GLIBC_2.3", "GLIBC_2.16"]);
        let elf = Elf::parse(&bytes).unwrap();
        assert_eq!(elf.libraries, ["libc.so.6"]);

        // goblin reads version needs from section headers only, which the
        // probe has none of: compare what DT_VERNEED points at instead.
        let dynamic = elf.dynamic.as_ref().unwrap();
        let verneed_off = dynamic
            .dyns
            .iter()
            .find(|d| d.d_tag == DT_VERNEED)
            .unwrap()
            .d_val as usize;
        // Where `name` is in the string table (addresses are offsets).
        let strtab = &bytes[dynamic.info.strtab..][..dynamic.info.strsz];
        let str_off = |name: &str| {
            let entry = format!("\0{name}\0");
            let pos = strtab
                .windows(entry.len())
                .position(|w| w == entry.as_bytes());
            pos.unwrap() as u32 + 1
        };
        let le = scroll::LE;
        let (verneed_size, vernaux_size) = (Verneed::size_with(&le), Vernaux::size_with(&le));
        let mut expected = Vec::new();
        let verneed = Verneed {
            vn_version: VER_NEED_CURRENT,
            vn_cnt: 2,
            vn_file: str_off("libc.so.6"),
            vn_aux: verneed_size as u32,
            vn_next: 0,
        };
        expected.iowrite_with(verneed, le).unwrap();
        for (i, version) in ["GLIBC_2.3", "GLIBC_2.16"].into_iter().enumerate() {
            let vernaux = Vernaux {
                vna_hash: elf_hash(version.as_bytes()),
                vna_flags: 0,
                vna_other: VER_NDX_GLOBAL + 1 + i as u16,
                vna_name: str_off(version),
                vna_next: if i == 0 { vernaux_size as u32 } else { 0 },
            };
            expected.iowrite_with(vernaux, le).unwrap();
        }
        assert_eq!(&bytes[verneed_off..][..expected.len()], expected);

        // Without versions, libc.so.6 isn't needed.
        let bytes = synthesize(&x86_64_gnu_spec(), true, &[]);
        assert!(Elf::parse(&bytes).unwrap().libraries.is_empty());
    }

    /// glibc < 2.34 writes to the dynamic section of a PIE, so it must
    /// be in a writable segment that shares no page with the executable
    /// one, for every page size up to 64 KiB.
    #[test]
    fn dynamic_section_writable() {
        const MAX_PAGE: u64 = 0x10000;
        for probe in crate::probe::probes() {
            let target = probe.target;
            let elf = synthesize(&probe.spec, true, &[]);
            let ctx = ctx(&probe.spec);
            let phnum: u16 = elf
                .pread_with(if ctx.is_big() { 56 } else { 44 }, ctx.le)
                .unwrap();
            let phdrs = ProgramHeader::parse(&elf, Header::size(ctx), phnum.into(), ctx).unwrap();
            let loads: Vec<_> = phdrs.iter().filter(|p| p.p_type == PT_LOAD).collect();
            let dynamic = phdrs.iter().find(|p| p.p_type == PT_DYNAMIC).unwrap();

            let rw = loads
                .iter()
                .find(|p| p.vm_range().contains(&(dynamic.p_vaddr as usize)))
                .unwrap();
            assert!(dynamic.vm_range().end <= rw.vm_range().end, "{target}");
            assert_eq!(rw.p_flags & (PF_W | PF_X), PF_W, "{target}");

            let pages =
                |p: &ProgramHeader| p.p_vaddr / MAX_PAGE..=(p.p_vaddr + p.p_memsz - 1) / MAX_PAGE;
            for load in &loads {
                // mappable with any page size up to MAX_PAGE
                assert_eq!((load.p_vaddr - load.p_offset) % MAX_PAGE, 0, "{target}");
                if load.p_flags & PF_X != 0 {
                    let (x, w) = (pages(load), pages(rw));
                    assert!(x.end() < w.start() || w.end() < x.start(), "{target}");
                }
            }
        }
    }

    #[test]
    fn static_layout() {
        let spec = x86_64_gnu_spec();
        let elf = synthesize(&spec, false, &[]);

        // e_phnum = 5: no PT_INTERP
        assert_eq!(&elf[56..58], 5u16.to_le_bytes());
        // and no interpreter path anywhere in the file
        assert!(
            !elf.windows(spec.interp.len())
                .any(|w| w == spec.interp.as_bytes())
        );

        // entry still points at the stub at the end of the file
        let entry = u64::from_le_bytes(elf[24..32].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..], spec.stub);
    }
}
