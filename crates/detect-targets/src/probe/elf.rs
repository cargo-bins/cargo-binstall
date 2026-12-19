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
    header::{ELFMAG, ET_DYN, EV_CURRENT, SIZEOF_IDENT, header32, header64},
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
/// The size of `Elf32_Verneed` and `Elf64_Verneed`, which are the same.
const VERNEED_SIZE: usize = 16;
/// The size of `Elf32_Vernaux` and `Elf64_Vernaux`, which are the same.
const VERNAUX_SIZE: usize = 16;
/// `vn_version` of the only `Verneed` format there is.
const VER_NEED_CURRENT: u16 = 1;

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
            VERNEED_SIZE + glibc_versions.len() * VERNAUX_SIZE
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
        endian: spec.endian,
    };

    // Elf_Ehdr
    w.bytes(ELFMAG);
    w.bytes(&[spec.class as u8, spec.endian as u8, EV_CURRENT]);
    w.pos = SIZEOF_IDENT;
    w.u16(ET_DYN); // e_type
    w.u16(spec.e_machine);
    w.u32(EV_CURRENT as u32); // e_version
    w.word(l.stub); // e_entry
    w.word(l.phoff); // e_phoff
    w.word(0); // e_shoff: no section headers
    w.u32(spec.e_flags);
    w.u16(l.ehsize as u16); // e_ehsize
    w.u16(l.phentsize as u16); // e_phentsize
    w.u16(l.phnum as u16);
    w.u16(0); // e_shentsize
    w.u16(0); // e_shnum
    w.u16(0); // e_shstrndx

    // The gABI wants PT_PHDR and PT_INTERP before any PT_LOAD.
    //
    // PT_PHDR is required: it is how the dynamic loader computes the
    // load base of an ET_DYN main program (l_addr = AT_PHDR -
    // PT_PHDR.p_vaddr); without it glibc assumes a load base of 0 and
    // crashes dereferencing unrelocated p_vaddr values.
    w.phdr(PT_PHDR, PF_R, l.phoff, 0, l.phnum * l.phentsize, 8);
    if l.with_interp {
        w.phdr(PT_INTERP, PF_R, l.interp, 0, l.interp_size, 1);
    }
    w.phdr(PT_LOAD, PF_R | PF_X, 0, 0, l.total, 0x1000);
    w.phdr(
        PT_LOAD,
        PF_R | PF_W,
        l.dynamic,
        RW_BIAS,
        l.dynamic_size,
        0x1000,
    );
    w.phdr(
        PT_DYNAMIC,
        PF_R | PF_W,
        l.dynamic,
        RW_BIAS,
        l.dynamic_size,
        8,
    );
    w.phdr(PT_GNU_STACK, PF_R | PF_W, 0, 0, 0, 0x10);

    if l.with_interp {
        // NUL-terminated by the zeroed byte that follows.
        w.bytes(spec.interp.as_bytes());
    }

    // Hash table: nbucket = nchain = 1.
    w.pos = l.hash;
    w.u32(1);
    w.u32(1);

    w.pos = l.versym;
    w.u16(VER_NDX_LOCAL);

    // The string table's names, after its initial NUL, and the version
    // needs, each naming one of them.
    if !glibc_versions.is_empty() {
        let libc = 1;
        w.pos = l.strtab + libc;
        w.bytes(LIBC.as_bytes());

        w.pos = l.verneed;
        w.u16(VER_NEED_CURRENT); // vn_version
        w.u16(glibc_versions.len() as u16); // vn_cnt
        w.u32(libc as u32); // vn_file
        w.u32(VERNEED_SIZE as u32); // vn_aux
        w.u32(0); // vn_next

        let mut name = libc + LIBC.len() + 1;
        let mut i = 0;
        while i < glibc_versions.len() {
            let version = glibc_versions[i].as_bytes();
            let last = i + 1 == glibc_versions.len();
            w.u32(elf_hash(version)); // vna_hash
            w.u16(0); // vna_flags
            w.u16(VER_NDX_GLOBAL + 1 + i as u16); // vna_other
            w.u32(name as u32); // vna_name
            w.u32(if last { 0 } else { VERNAUX_SIZE as u32 }); // vna_next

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

/// Writes the fields of ELF structures in the class and byte order of
/// the executable.
struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
    class: Class,
    endian: Endian,
}

impl Writer<'_> {
    const fn bytes(&mut self, bytes: &[u8]) {
        let (_, rest) = self.buf.split_at_mut(self.pos);
        rest.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.pos += bytes.len();
    }

    /// The low `size` bytes of `value`.
    const fn uint(&mut self, value: u64, size: usize) {
        assert!(size == 8 || value >> (8 * size) == 0, "the value must fit");
        let bytes = match self.endian {
            Endian::Little => value.to_le_bytes(),
            Endian::Big => value.to_be_bytes(),
        };
        let start = match self.endian {
            Endian::Little => 0,
            Endian::Big => 8 - size,
        };
        self.bytes(bytes.split_at(start).1.split_at(size).0);
    }

    const fn u16(&mut self, value: u16) {
        self.uint(value as u64, 2);
    }

    const fn u32(&mut self, value: u32) {
        self.uint(value as u64, 4);
    }

    /// An address, offset, size or `Dyn` field, which are as wide as the
    /// class.
    const fn word(&mut self, value: usize) {
        let size = match self.class {
            Class::Elf32 => 4,
            Class::Elf64 => 8,
        };
        self.uint(value as u64, size);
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
        p_align: usize,
    ) {
        let elf64 = matches!(self.class, Class::Elf64);
        self.u32(p_type);
        if elf64 {
            self.u32(p_flags);
        }
        self.word(offset); // p_offset
        self.word(bias + offset); // p_vaddr
        self.word(bias + offset); // p_paddr
        self.word(size); // p_filesz
        self.word(size); // p_memsz
        if !elf64 {
            self.u32(p_flags);
        }
        self.word(p_align);
    }

    /// An `Elf_Dyn`.
    const fn dyn_entry(&mut self, d_tag: u64, d_val: usize) {
        self.word(d_tag as usize);
        self.word(d_val);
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
