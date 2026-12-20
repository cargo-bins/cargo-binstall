//! Synthesis of minimal dynamically-linked ELF executables used as
//! loader probes.
//!
//! The synthesized binary consists of an ELF header, six program
//! headers (`PT_PHDR`, `PT_INTERP`, two `PT_LOAD`s, `PT_DYNAMIC`,
//! `PT_GNU_STACK`), an empty-but-valid dynamic section (empty `DT_HASH`,
//! one null `DT_SYMTAB` entry, a `DT_STRTAB` — glibc's loader
//! dereferences these for the main program without checking they
//! exist), a tiny `exit_group(0)` stub as the entry point and the
//! interpreter path string. There are no section headers, no
//! relocations and, unless glibc versions are given (see below), no
//! `DT_NEEDED` entries, so a clean `exit(0)` proves exactly one thing:
//! the kernel found and successfully ran the dynamic loader at the
//! embedded `PT_INTERP` path.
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
//! All probes of one class share one [`Layout`], computed at compile
//! time, with room for the longest stub and interpreter path of the
//! table. [`synthesize`] writes the ELF and program headers, the tables
//! and the dynamic section as whole structures, then the stub, the
//! interpreter path, and the glibc versions, which go after the layout.

use goblin::elf::{
    dynamic::{
        DT_HASH, DT_NEEDED, DT_STRSZ, DT_STRTAB, DT_SYMENT, DT_SYMTAB, DT_VERNEED, DT_VERNEEDNUM,
        DT_VERSYM, dyn32, dyn64,
    },
    header::{
        EI_CLASS, EI_DATA, EI_VERSION, ELFMAG, ET_DYN, EV_CURRENT, SIZEOF_IDENT, header32, header64,
    },
    program_header::{
        PF_R, PF_W, PF_X, PT_DYNAMIC, PT_GNU_STACK, PT_INTERP, PT_LOAD, PT_NULL, PT_PHDR,
        program_header32, program_header64,
    },
    sym::{sym32, sym64},
    symver::{VER_NDX_GLOBAL, VER_NDX_LOCAL, VERSYM_VERSION},
};

use super::table::{InTable, MAX_INTERP, MAX_STUB};

/// How far above its file offset the dynamic section is mapped
/// read+write. Its page must not overlap the read+execute mapping's, so
/// this is the largest page size of any probed architecture (64 KiB,
/// e.g. arm64, ppc64 and loongarch64), and the whole file must fit
/// below it.
const RW_BIAS: usize = 0x10000;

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

/// The ELF class and data encoding of a probe: those of the table's
/// probes (none is 32-bit big-endian).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Format {
    Elf32Le,
    Elf64Le,
    Elf64Be,
}

impl Format {
    pub(crate) const fn class(self) -> Class {
        match self {
            Self::Elf32Le => Class::Elf32,
            Self::Elf64Le | Self::Elf64Be => Class::Elf64,
        }
    }

    pub(crate) const fn endian(self) -> Endian {
        match self {
            Self::Elf32Le | Self::Elf64Le => Endian::Little,
            Self::Elf64Be => Endian::Big,
        }
    }
}

/// Everything needed to synthesize one probe executable.
///
/// Only the probe table makes these (see [`InTable`]), and its longest
/// stub and interpreter path size the [`Layout`], so every spec fits.
pub(crate) struct ElfSpec {
    pub(crate) format: Format,
    pub(crate) e_machine: u16,
    pub(crate) e_flags: u32,
    /// Absolute path of the dynamic loader to put in `PT_INTERP`.
    pub(crate) interp: &'static str,
    /// Machine code performing `exit_group(0)`, used as the entry point.
    pub(crate) stub: &'static [u8],
    pub(crate) _in_table: InTable,
}

/// How a probe is linked.
pub(crate) enum Linking<'a> {
    /// Static, without `PT_INTERP`: the kernel jumps straight to the
    /// stub, so a clean exit only proves the kernel can execute this
    /// architecture (natively, via compat mode, or through a binfmt
    /// handler).
    Static,
    /// With `PT_INTERP`: running it exercises the dynamic loader at
    /// `spec.interp`.
    Dynamic,
    /// Dynamic, and also needing `libc.so.6` defining these versions.
    NeedingGlibc(&'a GlibcVersions),
}

/// The glibc versions a probe needs: 1 to [`Self::MAX`] names that are
/// [glibc-like](Self::is_glibc_like), so that every probe fits below
/// [`RW_BIAS`] (checked at compile time).
pub(crate) struct GlibcVersions(Vec<String>);

impl GlibcVersions {
    /// A binary needs a few dozen. The bound keeps a crafted one from
    /// making a huge probe.
    pub(crate) const MAX: usize = 256;
    /// glibc's longest so far is `GLIBC_ABI_DT_X86_64_PLT`. Names are
    /// offsets into a string table, so every suffix of a string is one
    /// too: without a bound, a crafted binary's names could add up to the
    /// square of its size.
    pub(crate) const MAX_LEN: usize = 64;

    /// `None` if there are no `names`, too many, or one isn't glibc-like.
    pub(crate) fn new(names: Vec<String>) -> Option<Self> {
        let valid = (1..=Self::MAX).contains(&names.len())
            && names.iter().all(|name| Self::is_glibc_like(name));
        valid.then_some(Self(names))
    }

    /// Whether `name` is like the versions glibc defines, e.g.
    /// `GLIBC_2.39`, of at most [`Self::MAX_LEN`] bytes. Other names are
    /// never passed on, nor printed, so they can't carry e.g. terminal
    /// escapes.
    pub(crate) fn is_glibc_like(name: &str) -> bool {
        let glibc_like = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '.';
        name.len() <= Self::MAX_LEN
            && name
                .strip_prefix("GLIBC_")
                .is_some_and(|rest| !rest.is_empty() && rest.chars().all(glibc_like))
    }

    pub(crate) fn iter(&self) -> impl ExactSizeIterator<Item = &str> {
        self.0.iter().map(String::as_str)
    }
}

// Every probe fits below RW_BIAS, whatever glibc versions it needs, and
// their indices fit in 15 bits.
const _: () = {
    let (max, max_len) = (GlibcVersions::MAX, GlibcVersions::MAX_LEN);
    let layout = Layout::of(Class::Elf64).total;
    assert!(Layout::of(Class::Elf32).total <= layout);
    let strtab = 1 + (LIBC.len() + 1) + max * (max_len + 1);
    let padding = align_of::<Verneed>() - 1;
    let verneed = size_of::<Verneed>() + max * size_of::<Vernaux>();
    assert!(layout + strtab + padding + verneed <= RW_BIAS);
    assert!(max < (VERSYM_VERSION - VER_NDX_GLOBAL) as usize);
};

/// Synthesize the probe executable described by `spec`, linked as
/// `linking` says.
pub(crate) fn synthesize(spec: &ElfSpec, linking: Linking<'_>) -> Vec<u8> {
    let (class, endian) = (spec.format.class(), spec.format.endian());
    let l = Layout::of(class);
    let mut buf = vec![0; l.total];
    let dynamic = match linking {
        Linking::Static | Linking::Dynamic => Dynamic::without_versions(l),
        Linking::NeedingGlibc(versions) => need_glibc(&mut buf, endian, versions),
    };
    let total = buf.len();
    let with_interp = !matches!(linking, Linking::Static);

    let mut w = Writer::new(&mut buf, class, endian);
    w.headers(&Headers {
        e_machine: spec.e_machine,
        e_flags: spec.e_flags,
        interp: with_interp.then_some(spec.interp.len() + 1), // including NUL
        total,
    });
    w.tables();
    w.dynamic(&dynamic);
    w.at(l.stub).bytes(spec.stub);
    if with_interp {
        // NUL-terminated by the zeroed byte that follows.
        w.at(l.interp).bytes(spec.interp.as_bytes());
    }
    buf
}

/// Append to the probe `buf` a string table with `libc.so.6` and
/// `versions`, and `DT_VERNEED` (a `Verneed` for libc.so.6 and a
/// `Vernaux` per version), and return the dynamic section needing them.
fn need_glibc(buf: &mut Vec<u8>, e: Endian, versions: &GlibcVersions) -> Dynamic {
    // The initial NUL, then NUL-terminated names.
    let strtab = buf.len();
    buf.extend_from_slice(&[0]); // Not `push`, which costs more code.
    let mut add_name = |name: &str| {
        let offset = buf.len() - strtab;
        buf.extend_from_slice(name.as_bytes());
        buf.extend_from_slice(&[0]);
        offset
    };
    let libc = add_name(LIBC);
    let names: Vec<usize> = versions.iter().map(add_name).collect();
    let strsz = buf.len() - strtab;

    // Zero padding, to align the `Verneed`.
    buf.resize(buf.len().next_multiple_of(align_of::<Verneed>()), 0);
    let verneed = buf.len();
    buf.extend_from_slice(bytes_of(&Verneed {
        vn_version: e.u16(VER_NEED_CURRENT),
        vn_cnt: e.u16(names.len() as u16),
        vn_file: e.u32(libc as u32),
        vn_aux: e.u32(const { size_of::<Verneed>() as u32 }),
        vn_next: 0,
    }));
    for (i, (version, &name)) in versions.iter().zip(&names).enumerate() {
        let last = i + 1 == names.len();
        buf.extend_from_slice(bytes_of(&Vernaux {
            vna_hash: e.u32(elf_hash(version.as_bytes())),
            vna_flags: 0,
            // Version indices come after VER_NDX_GLOBAL.
            vna_other: e.u16(const { VER_NDX_GLOBAL + 1 } + i as u16),
            vna_name: e.u32(name as u32),
            vna_next: if last {
                0
            } else {
                e.u32(const { size_of::<Vernaux>() as u32 })
            },
        }));
    }

    Dynamic {
        strtab,
        strsz,
        needed: Some(Needed { libc, verneed }),
    }
}

/// What differs in the ELF and program headers.
struct Headers {
    e_machine: u16,
    e_flags: u32,
    /// The size of the `PT_INTERP` path with its NUL. Without it, that
    /// program header is `PT_NULL`.
    interp: Option<usize>,
    /// The file size.
    total: usize,
}

/// What differs in the dynamic section.
struct Dynamic {
    strtab: usize,
    strsz: usize,
    needed: Option<Needed>,
}

impl Dynamic {
    /// Without glibc versions: just the initial NUL as the string table.
    const fn without_versions(l: &Layout) -> Self {
        Self {
            strtab: l.strtab,
            strsz: 1,
            needed: None,
        }
    }
}

/// `DT_NEEDED` libc.so.6 and its versions.
struct Needed {
    /// The name's offset in the string table.
    libc: usize,
    /// The offset of the `Verneed`.
    verneed: usize,
}

/// The program headers, in this order (the gABI wants `PT_PHDR` and
/// `PT_INTERP` before any `PT_LOAD`):
///
/// `PT_PHDR`, `PT_INTERP`, `PT_LOAD` (R+X), `PT_LOAD` (R+W, the dynamic
/// section), `PT_DYNAMIC`, `PT_GNU_STACK`
///
/// `PT_PHDR` is required: it is how the dynamic loader computes the load
/// base of an `ET_DYN` main program (`l_addr = AT_PHDR - PT_PHDR.p_vaddr`);
/// without it glibc assumes a load base of 0 and crashes dereferencing
/// unrelocated `p_vaddr` values.
const PHNUM: usize = 6;

/// The dynamic entries, in this order:
///
/// `DT_HASH`, `DT_STRTAB`, `DT_SYMTAB`, `DT_STRSZ`, `DT_SYMENT`, then
/// `DT_NEEDED`, `DT_VERSYM`, `DT_VERNEED`, `DT_VERNEEDNUM` with glibc
/// versions, then `DT_NULL`.
const DYNNUM: usize = 10;

/// The file offsets of a probe's parts. Since it is `ET_DYN`, virtual
/// addresses equal file offsets (the read+execute `PT_LOAD` maps the
/// whole file at base 0), except for the dynamic section, see
/// [`RW_BIAS`].
struct Layout {
    ehsize: usize,
    phentsize: usize,
    dynent: usize,
    syment: usize,
    /// `DT_HASH`, empty: `nbucket = 1, nchain = 1, bucket[0] = 0, chain[0] = 0`.
    hash: usize,
    /// `DT_SYMTAB` with only the mandatory null symbol.
    symtab: usize,
    /// `DT_VERSYM`: the null symbol's version, an `Elf_Versym` (u16).
    versym: usize,
    /// `DT_STRTAB` without glibc versions: just the initial NUL.
    strtab: usize,
    dynamic: usize,
    stub: usize,
    interp: usize,
    total: usize,
}

impl Layout {
    const fn of(class: Class) -> &'static Self {
        match class {
            Class::Elf32 => const { &Layout::new(Class::Elf32) },
            Class::Elf64 => const { &Layout::new(Class::Elf64) },
        }
    }

    const fn new(class: Class) -> Self {
        macro_rules! sizes {
            ($header:ident, $program_header:ident, $dyn:ident, $sym:ident) => {
                (
                    $header::SIZEOF_EHDR,
                    $program_header::SIZEOF_PHDR,
                    $dyn::SIZEOF_DYN,
                    $sym::SIZEOF_SYM,
                )
            };
        }
        let (ehsize, phentsize, dynent, syment) = match class {
            Class::Elf32 => sizes!(header32, program_header32, dyn32, sym32),
            Class::Elf64 => sizes!(header64, program_header64, dyn64, sym64),
        };

        let hash = (ehsize + PHNUM * phentsize).next_multiple_of(8);
        let symtab = hash + 4 * size_of::<u32>();
        let versym = symtab + syment;
        let strtab = versym + size_of::<u16>();
        let dynamic = (strtab + 1).next_multiple_of(8);
        let stub = (dynamic + DYNNUM * dynent).next_multiple_of(16);
        let interp = stub + MAX_STUB;
        let total = interp + MAX_INTERP + 1;
        Self {
            ehsize,
            phentsize,
            dynent,
            syment,
            hash,
            symtab,
            versym,
            strtab,
            dynamic,
            stub,
            interp,
            total,
        }
    }
}

/// Writes ELF data of a class and byte order at `pos`, advancing it.
struct Writer<'a> {
    buf: &'a mut [u8],
    pos: usize,
    class: Class,
    endian: Endian,
}

impl<'a> Writer<'a> {
    const fn new(buf: &'a mut [u8], class: Class, endian: Endian) -> Self {
        Self {
            buf,
            pos: 0,
            class,
            endian,
        }
    }

    /// Continue at `pos`.
    const fn at(&mut self, pos: usize) -> &mut Self {
        self.pos = pos;
        self
    }

    const fn bytes(&mut self, bytes: &[u8]) -> &mut Self {
        let (_, rest) = self.buf.split_at_mut(self.pos);
        rest.split_at_mut(bytes.len()).0.copy_from_slice(bytes);
        self.pos += bytes.len();
        self
    }

    /// The low `size` bytes of `value`.
    const fn uint(&mut self, value: u64, size: usize) -> &mut Self {
        let (bytes, start) = match self.endian {
            Endian::Little => (value.to_le_bytes(), 0),
            Endian::Big => (value.to_be_bytes(), 8 - size),
        };
        self.bytes(bytes.split_at(start).1.split_at(size).0)
    }

    const fn u16(&mut self, value: u16) -> &mut Self {
        self.uint(value as u64, 2)
    }

    const fn u32(&mut self, value: u32) -> &mut Self {
        self.uint(value as u64, 4)
    }

    /// The ELF header and the program headers, at the start.
    const fn headers(&mut self, h: &Headers) {
        let (l, e) = (Layout::of(self.class), self.endian);
        let mut e_ident = [0; SIZEOF_IDENT];
        e_ident.split_at_mut(ELFMAG.len()).0.copy_from_slice(ELFMAG);
        e_ident[EI_CLASS] = self.class as u8;
        e_ident[EI_DATA] = e as u8;
        e_ident[EI_VERSION] = EV_CURRENT;
        self.at(0);
        per_class!(
            self,
            header::Header {
                e_ident,
                e_type: e.u16(ET_DYN),
                e_machine: e.u16(h.e_machine),
                e_version: e.u32(EV_CURRENT as u32),
                e_entry: word(e, l.stub),
                e_phoff: word(e, l.ehsize),
                e_shoff: 0, // no section headers
                e_flags: e.u32(h.e_flags),
                e_ehsize: e.u16(l.ehsize as u16),
                e_phentsize: e.u16(l.phentsize as u16),
                e_phnum: e.u16(PHNUM as u16),
                e_shentsize: 0,
                e_shnum: 0,
                e_shstrndx: 0,
            }
        );

        let (dynamic, dynamic_size) = (l.dynamic, DYNNUM * l.dynent);
        self.phdr(PT_PHDR, PF_R, l.ehsize, 0, PHNUM * l.phentsize, 8);
        match h.interp {
            Some(size) => self.phdr(PT_INTERP, PF_R, l.interp, 0, size, 1),
            None => self.phdr(PT_NULL, PF_R, l.interp, 0, 0, 1),
        }
        self.phdr(PT_LOAD, PF_R | PF_X, 0, 0, h.total, 0x1000);
        self.phdr(PT_LOAD, PF_R | PF_W, dynamic, RW_BIAS, dynamic_size, 0x1000);
        self.phdr(PT_DYNAMIC, PF_R | PF_W, dynamic, RW_BIAS, dynamic_size, 8);
        self.phdr(PT_GNU_STACK, PF_R | PF_W, 0, 0, 0, 0x10);
    }

    /// `DT_HASH`, empty (`nbucket = nchain = 1`), and `DT_VERSYM`. The
    /// symbol and string tables are zero.
    const fn tables(&mut self) {
        let l = Layout::of(self.class);
        self.at(l.hash).u32(1).u32(1);
        self.at(l.versym).u16(VER_NDX_LOCAL);
    }

    /// The dynamic section. Entries left out stay zero, that is `DT_NULL`.
    const fn dynamic(&mut self, d: &Dynamic) {
        let l = Layout::of(self.class);
        self.at(l.dynamic);
        self.dyn_entry(DT_HASH, l.hash);
        self.dyn_entry(DT_STRTAB, d.strtab);
        self.dyn_entry(DT_SYMTAB, l.symtab);
        self.dyn_entry(DT_STRSZ, d.strsz);
        self.dyn_entry(DT_SYMENT, l.syment);
        if let Some(needed) = &d.needed {
            self.dyn_entry(DT_NEEDED, needed.libc);
            self.dyn_entry(DT_VERSYM, l.versym);
            self.dyn_entry(DT_VERNEED, needed.verneed);
            self.dyn_entry(DT_VERNEEDNUM, 1);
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
        let e = self.endian;
        per_class!(
            self,
            program_header::ProgramHeader {
                p_type: e.u32(p_type),
                p_flags: e.u32(p_flags),
                p_offset: word(e, offset),
                p_vaddr: word(e, bias + offset),
                p_paddr: word(e, bias + offset),
                p_filesz: word(e, size),
                p_memsz: word(e, size),
                p_align: word(e, align),
            }
        );
    }

    /// An `Elf_Dyn`.
    const fn dyn_entry(&mut self, d_tag: u64, d_val: usize) {
        let e = self.endian;
        per_class!(
            self,
            dynamic::Dyn {
                d_tag: word(e, d_tag as usize),
                d_val: word(e, d_val),
            }
        );
    }
}

/// Write `$value`, an ELF structure of the writer's class, with `$w`.
///
/// `$value` names the class's goblin modules as `header`,
/// `program_header` and `dynamic`, and gives class-sized fields (addresses,
/// offsets, sizes and `Elf_Dyn` fields) with `word(endian, value)`.
macro_rules! per_class {
    ($w:expr, $value:expr) => {
        match $w.class {
            Class::Elf32 => {
                #[allow(unused_imports)] // only one of them is named
                use goblin::elf::{
                    dynamic::dyn32 as dynamic, header::header32 as header,
                    program_header::program_header32 as program_header,
                };
                const fn word(endian: Endian, value: usize) -> u32 {
                    endian.u32(value as u32)
                }
                $w.bytes(bytes_of(&$value))
            }
            Class::Elf64 => {
                #[allow(unused_imports)] // only one of them is named
                use goblin::elf::{
                    dynamic::dyn64 as dynamic, header::header64 as header,
                    program_header::program_header64 as program_header,
                };
                const fn word(endian: Endian, value: usize) -> u64 {
                    endian.u64(value as u64)
                }
                $w.bytes(bytes_of(&$value))
            }
        }
    };
}
use per_class;

const LIBC: &str = "libc.so.6";

/// ELF structures written with [`bytes_of`]: `repr(C)`, with only integer
/// fields, in the byte order of the executable (see [`Endian::u16`]).
///
/// # Safety
///
/// The type must have no padding, so that all its bytes are initialized.
unsafe trait Plain {}

// SAFETY: all `repr(C)` with integer fields, and their sizes are their
// on-disk sizes, the sums of their fields' sizes, so no padding.
unsafe impl Plain for header32::Header {}
unsafe impl Plain for header64::Header {}
unsafe impl Plain for program_header32::ProgramHeader {}
unsafe impl Plain for program_header64::ProgramHeader {}
unsafe impl Plain for dyn32::Dyn {}
unsafe impl Plain for dyn64::Dyn {}
unsafe impl Plain for Verneed {}
unsafe impl Plain for Vernaux {}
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

const fn bytes_of<T: Plain>(value: &T) -> &[u8] {
    // SAFETY: `T: Plain` has no padding, so all its bytes are initialized.
    unsafe { core::slice::from_raw_parts((value as *const T).cast(), size_of::<T>()) }
}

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
    /// `value` in this byte order, stored as a native integer: its native
    /// bytes are the bytes of the field in the executable.
    const fn u16(self, value: u16) -> u16 {
        match self {
            Endian::Little => value.to_le(),
            Endian::Big => value.to_be(),
        }
    }

    /// See [`Self::u16`].
    const fn u32(self, value: u32) -> u32 {
        match self {
            Endian::Little => value.to_le(),
            Endian::Big => value.to_be(),
        }
    }

    /// See [`Self::u16`].
    const fn u64(self, value: u64) -> u64 {
        match self {
            Endian::Little => value.to_le(),
            Endian::Big => value.to_be(),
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
        let container = match spec.format.class() {
            Class::Elf32 => Container::Little,
            Class::Elf64 => Container::Big,
        };
        let endian = match spec.format.endian() {
            Endian::Little => scroll::Endian::Little,
            Endian::Big => scroll::Endian::Big,
        };
        Ctx::new(container, endian)
    }

    /// The spec of `target` in the probe table, the only place specs
    /// come from.
    fn spec(target: &str) -> &'static ElfSpec {
        &crate::probe::find(target).unwrap().spec
    }

    fn x86_64_gnu_spec() -> &'static ElfSpec {
        spec("x86_64-unknown-linux-gnu")
    }

    fn versions(names: &[&str]) -> GlibcVersions {
        GlibcVersions::new(names.iter().map(|name| name.to_string()).collect()).unwrap()
    }

    #[test]
    fn elf64_layout() {
        let spec = x86_64_gnu_spec();
        let elf = synthesize(spec, Linking::Dynamic);

        // ELF magic, class, endian
        assert_eq!(&elf[..6], &[0x7f, b'E', b'L', b'F', 2, 1]);
        // e_type = ET_DYN, e_machine = EM_X86_64
        assert_eq!(&elf[16..20], &[3, 0, 62, 0]);
        // e_phoff = 64
        assert_eq!(&elf[32..40], 64u64.to_le_bytes());
        // e_phnum = 6
        assert_eq!(&elf[56..58], 6u16.to_le_bytes());

        // PT_INTERP segment contains the loader path with NUL
        let interp = interp_of(&elf).unwrap();
        assert_eq!(interp, b"/lib64/ld-linux-x86-64.so.2\0");

        // entry points at the stub
        let entry = u64::from_le_bytes(elf[24..32].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..][..spec.stub.len()], spec.stub);
        // and is 16-byte aligned
        assert_eq!(entry % 16, 0);
    }

    /// The contents of the `PT_INTERP` segment, if any.
    fn interp_of(elf: &[u8]) -> Option<&[u8]> {
        let elf_ = goblin::elf::Elf::parse(elf).unwrap();
        let interp = elf_
            .program_headers
            .iter()
            .find(|p| p.p_type == goblin::elf::program_header::PT_INTERP)?;
        Some(&elf[interp.file_range()])
    }

    #[test]
    fn elf32_layout() {
        let spec = spec("i686-unknown-linux-gnu");
        let elf = synthesize(spec, Linking::Dynamic);

        assert_eq!(&elf[..6], &[0x7f, b'E', b'L', b'F', 1, 1]);
        // e_phoff = 52
        assert_eq!(&elf[28..32], 52u32.to_le_bytes());

        assert_eq!(interp_of(&elf).unwrap(), b"/lib/ld-linux.so.2\0");

        let entry = u32::from_le_bytes(elf[24..28].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..][..spec.stub.len()], spec.stub);
    }

    #[test]
    fn big_endian_fields() {
        let spec = spec("s390x-unknown-linux-gnu");
        let elf = synthesize(spec, Linking::Dynamic);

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

        let bytes = synthesize(
            x86_64_gnu_spec(),
            Linking::NeedingGlibc(&versions(&["GLIBC_2.3", "GLIBC_2.16"])),
        );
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
        let bytes = synthesize(x86_64_gnu_spec(), Linking::Dynamic);
        assert!(Elf::parse(&bytes).unwrap().libraries.is_empty());
    }

    #[test]
    fn glibc_versions_bounded() {
        let names = |n: usize, name: &str| vec![name.to_owned(); n];
        let longest = format!("GLIBC_{}", "9".repeat(GlibcVersions::MAX_LEN - 6));
        assert!(GlibcVersions::new(names(GlibcVersions::MAX, &longest)).is_some());
        assert!(GlibcVersions::new(names(1, "GLIBC_2.39")).is_some());
        assert!(GlibcVersions::new(vec![]).is_none());
        assert!(GlibcVersions::new(names(GlibcVersions::MAX + 1, "GLIBC_2.39")).is_none());
        assert!(GlibcVersions::new(names(1, &format!("{longest}9"))).is_none());
        assert!(GlibcVersions::new(names(1, "GLIBC_2.39\0")).is_none());
        assert!(GlibcVersions::new(names(1, "GCC_3.0")).is_none());
    }

    /// The largest probe of every table entry fits below `RW_BIAS`: the
    /// compile-time check restates `need_glibc`'s layout.
    #[test]
    fn largest_probes_fit() {
        let longest: Vec<String> = (0..GlibcVersions::MAX)
            .map(|i| format!("GLIBC_{i:9>58}"))
            .collect();
        assert!(
            longest
                .iter()
                .all(|name| name.len() == GlibcVersions::MAX_LEN)
        );
        let versions = GlibcVersions::new(longest).unwrap();
        for probe in crate::probe::probes() {
            let elf = synthesize(&probe.spec, Linking::NeedingGlibc(&versions));
            assert!(elf.len() <= RW_BIAS, "{}", probe.target);
        }
    }

    /// glibc < 2.34 writes to the dynamic section of a PIE, so it must
    /// be in a writable segment that shares no page with the executable
    /// one, for every page size up to 64 KiB.
    #[test]
    fn dynamic_section_writable() {
        const MAX_PAGE: u64 = 0x10000;
        for probe in crate::probe::probes() {
            let target = probe.target;
            let elf = synthesize(&probe.spec, Linking::Dynamic);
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
        let elf = synthesize(spec, Linking::Static);

        // no PT_INTERP
        assert_eq!(interp_of(&elf), None);
        // and no interpreter path anywhere in the file
        assert!(
            !elf.windows(spec.interp.len())
                .any(|w| w == spec.interp.as_bytes())
        );

        // entry still points at the stub
        let entry = u64::from_le_bytes(elf[24..32].try_into().unwrap()) as usize;
        assert_eq!(&elf[entry..][..spec.stub.len()], spec.stub);
    }
}
