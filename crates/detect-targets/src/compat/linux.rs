use std::{collections::BTreeSet, fs::File, path::Path};

use goblin::{
    container::Ctx,
    elf::{Dynamic, Elf, ProgramHeader, SectionHeader, VerneedSection, program_header::PT_INTERP},
    error::Result as ParseResult,
    strtab::Strtab,
};
use memmap2::Mmap;
use tokio::task::spawn_blocking;

use super::{Incompatible, MAX_GLIBC_VERSIONS};
use crate::{
    TARGET,
    probe::{GlibcVersions, Probe, find, missing_versions, probes},
};

/// Check whether the executable at `path` can run on this system, see
/// the [module docs](super).
///
/// Returns `Ok` if it can, or if that can't be determined, including when
/// `path` is not an ELF file or can't be read.
pub async fn check(path: &Path) -> Result<(), Incompatible> {
    let path = path.to_owned();
    let needs = spawn_blocking(move || parse(&path, needs))
        .await
        .ok()
        .flatten();
    let Some((probe, versions)) = needs.transpose()?.flatten() else {
        return Ok(());
    };
    // The loader decides, from the same versions in a probe of our own:
    // the binary itself is never run.
    let Ok(Ok(out)) = probe.run_needing(&versions).await else {
        return Ok(());
    };
    let versions: Vec<&str> = versions.iter().collect();
    match missing_glibc(&String::from_utf8_lossy(&out.stderr), &versions) {
        #[allow(deprecated)]
        Some(missing) => Err(Incompatible::Glibc {
            needed: missing.strip_prefix("GLIBC_").unwrap_or(missing).to_owned(),
            available: String::new(),
        }),
        None => Ok(()),
    }
}

// One probe holds every version available_glibc_versions asks about.
const _: () = assert!(MAX_GLIBC_VERSIONS + 1 == GlibcVersions::MAX);

/// The `versions`, e.g. `2.36` or `ABI_DT_RELR`, that dynamically linked
/// binaries for the glibc `target` can need from `libc.so.6` and still run
/// on this system, natively or under an emulator: those that the glibc
/// there defines.
///
/// It runs one probe of our own needing all of them, plus a version that
/// no glibc defines: a loader that doesn't report that one missing doesn't
/// check versions at all, e.g. musl's under gcompat, so then none count.
/// Anything that can't be established, including an unknown target, a
/// target without glibc or an invalid version, leaves versions out.
/// Asking for more than [`MAX_GLIBC_VERSIONS`] probes none.
///
/// A glibc defines a numbered version only if that release added symbols
/// for the architecture, so ask for one that exists on `target`, e.g.
/// `2.37` doesn't on x86_64.
pub async fn available_glibc_versions<'a, V: AsRef<str>>(
    target: &str,
    versions: &'a [V],
) -> Vec<&'a str> {
    const CANARY: &str = "GLIBC_BINSTALL_CANARY";

    let Some(probe) = find(target).filter(|_| target.contains("-linux-gnu")) else {
        return Vec::new();
    };
    if versions.len() > MAX_GLIBC_VERSIONS {
        return Vec::new();
    }
    let (asked, mut names): (Vec<&'a str>, Vec<String>) = versions
        .iter()
        .map(|version| (version.as_ref(), format!("GLIBC_{}", version.as_ref())))
        .filter(|(_, name)| GlibcVersions::is_glibc_like(name) && name != CANARY)
        .unzip();
    if asked.is_empty() {
        return Vec::new();
    }

    names.push(CANARY.to_owned());
    let Some(names) = GlibcVersions::new(names) else {
        return Vec::new();
    };
    let Ok(Ok(out)) = probe.run_needing(&names).await else {
        return Vec::new();
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    let missing: BTreeSet<&str> = missing_versions(&stderr).collect();
    let available: Vec<&'a str> = if missing.contains(CANARY) {
        // `names` ends with the canary, which `zip` leaves out.
        asked
            .into_iter()
            .zip(names.iter())
            .filter(|(_, name)| !missing.contains(name))
            .map(|(version, _)| version)
            .collect()
    } else {
        // Not a loader that checks versions.
        Vec::new()
    };
    #[cfg(feature = "tracing")]
    tracing::debug!(
        "glibc versions for {target} here: {available:?} of {:?}",
        versions.iter().map(AsRef::as_ref).collect::<Vec<&str>>(),
    );
    available
}

/// The probe for the loader of `elf` and the glibc versions it needs
/// from `libc.so.6`, if there are any to check.
fn needs(elf: &Elf<'_>) -> Result<Option<(&'static Probe, GlibcVersions)>, Incompatible> {
    // A static binary has no loader: target detection already established
    // that the kernel runs it.
    let Some(interp) = interp(elf) else {
        return Ok(None);
    };
    // A foreign binary may run under an emulator that looks up its loader
    // in a sysroot of its own.
    let native = Some(elf.header.e_machine) == find(TARGET).map(Probe::e_machine);
    if native && matches!(Path::new(&interp).try_exists(), Ok(false)) {
        return Err(Incompatible::Loader { interp });
    }
    // Only a loader from the probe table is ever run, never one the binary
    // names.
    let Some(probe) = probes()
        .iter()
        .find(|probe| probe.matches(elf.is_64, elf.little_endian, elf.header.e_machine, &interp))
    else {
        return Ok(None);
    };
    Ok(glibc_needs(elf).map(|versions| (probe, versions)))
}

/// Parse the ELF file at `path` with `f`, or `None` if it is not one or
/// can't be read.
fn parse<T>(path: &Path, f: impl FnOnce(&Elf<'_>) -> T) -> Option<T> {
    // Archives may hold FIFOs and device nodes: opening a FIFO would
    // block, and opening a device can be an action of its own.
    if !std::fs::metadata(path).ok()?.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    // SAFETY: read-only mapping, only read by goblin's bounds-checked
    // parser.
    let bytes = unsafe { Mmap::map(&file) }.ok()?;
    Some(f(&parse_elf(&bytes).ok()?))
}

/// Like [`Elf::parse`], but only the parts [`needs`] reads: the loader,
/// the dynamic string table and the version needs. The symbol and
/// relocation tables of a large binary are never read, and the linker
/// drops goblin's code for them.
fn parse_elf(bytes: &[u8]) -> ParseResult<Elf<'_>> {
    let header = Elf::parse_header(bytes)?;
    let mut elf = Elf::lazy_parse(header)?;
    let ctx = Ctx::new(header.container()?, header.endianness()?);

    elf.program_headers =
        ProgramHeader::parse(bytes, header.e_phoff as usize, header.e_phnum as usize, ctx)?;
    // As in `Elf::parse`: the last one, without its NUL.
    elf.interpreter = elf
        .program_headers
        .iter()
        .rfind(|ph| ph.p_type == PT_INTERP && ph.p_filesz != 0)
        .and_then(|ph| {
            let interp = bytes.get(ph.p_offset as usize..)?;
            std::str::from_utf8(interp.get(..(ph.p_filesz - 1) as usize)?).ok()
        });
    elf.dynamic = Dynamic::parse(bytes, &elf.program_headers, ctx)?;
    if let Some(dynamic) = &elf.dynamic {
        elf.dynstrtab = Strtab::parse(bytes, dynamic.info.strtab, dynamic.info.strsz, 0)?;
    }
    let section_headers =
        SectionHeader::parse(bytes, header.e_shoff as usize, header.e_shnum as usize, ctx)?;
    elf.verneed = VerneedSection::parse(bytes, &section_headers, ctx)?;
    Ok(elf)
}

fn interp(elf: &Elf<'_>) -> Option<String> {
    Some(elf.interpreter?.split('\0').next()?.to_owned())
}

/// The version of `GLIBC_2.39`: `[2, 39, 0]`. glibc versions have two or
/// three parts, e.g. `GLIBC_2.2.5`.
fn glibc_version(name: &str) -> Option<[u32; 3]> {
    let mut version = [0; 3];
    let mut parts = name.strip_prefix("GLIBC_")?.split('.');
    for (n, part) in version.iter_mut().zip(&mut parts) {
        *n = part.parse().ok()?;
    }
    parts.next().is_none().then_some(version)
}

/// The versions `elf` requires from libc.so.6, e.g. `GLIBC_2.39` or
/// `GLIBC_ABI_DT_RELR`, or `None` if there are none, or if one can't be
/// read or isn't like glibc's.
fn glibc_needs(elf: &Elf<'_>) -> Option<GlibcVersions> {
    let mut needs = BTreeSet::new();
    for need in elf.verneed.iter().flat_map(|section| section.iter()) {
        // Other glibc libraries define versions libc.so.6 doesn't, e.g.
        // libm.so.6's GLIBC_2.40 in glibc 2.40.
        if elf.dynstrtab.get_at(need.vn_file) != Some("libc.so.6") {
            continue;
        }
        for aux in need.iter() {
            // A weak version is only required if available.
            if aux.vna_flags & goblin::elf::symver::VER_FLG_WEAK != 0 {
                continue;
            }
            let name = elf.dynstrtab.get_at(aux.vna_name)?;
            if !GlibcVersions::is_glibc_like(name) {
                return None;
            }
            needs.insert(name);
            // Stop early: the bound also limits the work here.
            if needs.len() > GlibcVersions::MAX {
                return None;
            }
        }
    }
    GlibcVersions::new(needs.into_iter().map(str::to_owned).collect())
}

/// The newest numbered version of `versions` that glibc's loader reported
/// missing in `stderr`, or else another missing one, e.g.
/// `GLIBC_ABI_DT_RELR`.
fn missing_glibc<'a>(stderr: &str, versions: &[&'a str]) -> Option<&'a str> {
    missing_versions(stderr)
        .filter_map(|name| versions.iter().find(|version| **version == name).copied())
        .max_by_key(|name| glibc_version(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(glibc_version("GLIBC_2.39"), Some([2, 39, 0]));
        assert_eq!(glibc_version("GLIBC_2.2.5"), Some([2, 2, 5]));
        assert_eq!(glibc_version("GLIBC_2.1.2.3"), None);
        assert_eq!(glibc_version("GLIBC_PRIVATE"), None);
        assert_eq!(glibc_version("GLIBCXX_3.4"), None);
        assert!(glibc_version("GLIBC_2.9") < glibc_version("GLIBC_2.10"));
        assert!(glibc_version("GLIBC_2.2") < glibc_version("GLIBC_2.2.5"));
        assert!(glibc_version("GLIBC_2.2.5") < glibc_version("GLIBC_2.3"));
    }

    #[test]
    fn loader_messages() {
        let stderr = "./p: /lib/libc.so.6: version `GLIBC_2.40' not found (required by ./p)\n\
                      ./p: /lib/libc.so.6: version `GLIBC_ABI_DT_RELR' not found (required by ./p)\n\
                      ./p: /lib/libc.so.6: version `GLIBC_2.39' not found (required by ./p)\n\
                      ./p: /lib/libc.so.6: version `GLIBC_9.9' not found (required by ./p)\n";
        let versions = ["GLIBC_2.39", "GLIBC_2.40", "GLIBC_ABI_DT_RELR"];
        // The newest numbered one, and only versions the probe needed.
        assert_eq!(missing_glibc(stderr, &versions), Some("GLIBC_2.40"));
        assert_eq!(
            missing_glibc(stderr, &versions[2..]),
            Some("GLIBC_ABI_DT_RELR")
        );
        assert_eq!(
            missing_glibc("cannot open shared object file", &versions),
            None
        );
    }

    #[test]
    fn glibc_like() {
        for name in [
            "GLIBC_2.39",
            "GLIBC_2.2.5",
            "GLIBC_ABI_DT_RELR",
            "GLIBC_PRIVATE",
        ] {
            assert!(GlibcVersions::is_glibc_like(name), "{name:?}");
        }
        let long = format!("GLIBC_{}", "9".repeat(58));
        assert!(GlibcVersions::is_glibc_like(&long));
        for name in [
            "",
            "GLIBC_",
            "GLIBCXX_3.4",
            "GLIBC_2.39\x1b[2J",
            "GLIBC_2 39",
            &long[1..],
            &format!("{long}9"),
        ] {
            assert!(!GlibcVersions::is_glibc_like(name), "{name:?}");
        }
    }

    /// This test binary runs, so it must pass the check.
    #[tokio::test]
    async fn own_executable_compatible() {
        check(&std::env::current_exe().unwrap()).await.unwrap();
    }

    /// Every glibc defines `GLIBC_2.17` (aarch64's oldest), none yet
    /// `GLIBC_2.99`; other names, other libcs and unknown targets are
    /// never matched.
    #[tokio::test]
    async fn glibc_versions_probed() {
        if TARGET.contains("-linux-gnu") && find(TARGET).is_some() {
            assert_eq!(
                available_glibc_versions(TARGET, &["2.99", "2.17", "2.17\n", "BINSTALL_CANARY"])
                    .await,
                ["2.17"]
            );
            assert_eq!(available_glibc_versions(TARGET, &["2.99"]).await, [""; 0]);
            assert_eq!(
                available_glibc_versions(TARGET, &["2.17"; MAX_GLIBC_VERSIONS]).await,
                ["2.17"; MAX_GLIBC_VERSIONS]
            );
            assert_eq!(
                available_glibc_versions(TARGET, &["2.17"; MAX_GLIBC_VERSIONS + 1]).await,
                [""; 0]
            );
        }
        assert_eq!(available_glibc_versions::<&str>(TARGET, &[]).await, [""; 0]);
        assert_eq!(
            available_glibc_versions("x86_64-unknown-linux-musl", &["2.17"]).await,
            [""; 0]
        );
        assert_eq!(
            available_glibc_versions("x86_64-unknown-none", &["2.17"]).await,
            [""; 0]
        );
    }

    /// Not an ELF file, or missing: nothing to check.
    #[tokio::test]
    async fn non_elf_skipped() {
        check(Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/Cargo.toml"
        )))
        .await
        .unwrap();
        check(Path::new("/nonexistent/binary")).await.unwrap();
    }

    /// A copy of this test binary with `from` replaced by `to`, NUL-padded
    /// to keep every offset in place.
    #[cfg(target_env = "gnu")]
    fn patched_exe(dir: &Path, from: &[u8], to: &[u8]) -> std::path::PathBuf {
        let mut to = to.to_vec();
        to.resize(from.len(), 0);
        let mut exe = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let mut i = 0;
        while let Some(pos) = exe[i..].windows(from.len()).position(|w| w == from) {
            exe[i + pos..][..from.len()].copy_from_slice(&to);
            i += pos + from.len();
        }
        assert!(i > 0, "nothing to patch");
        let path = dir.join("patched");
        std::fs::write(&path, exe).unwrap();
        path
    }

    /// A binary needing a newer glibc than the host's, or using a missing
    /// loader, is rejected.
    #[tokio::test]
    #[cfg(target_env = "gnu")]
    async fn incompatible_rejected() {
        let dir = tempfile::tempdir().unwrap();

        let exe = patched_exe(dir.path(), b"GLIBC_2.", b"GLIBC_9.");
        assert!(
            matches!(check(&exe).await, Err(Incompatible::Glibc { needed, .. }) if needed.starts_with("9."))
        );

        // A version that isn't numbered, like GLIBC_ABI_DT_RELR.
        let needed = parse(&std::env::current_exe().unwrap(), |elf| {
            let needs = glibc_needs(elf).unwrap();
            let newest = needs.iter().max_by_key(|name| glibc_version(name)).unwrap();
            format!("{newest}\0")
        })
        .unwrap();
        let exe = patched_exe(dir.path(), needed.as_bytes(), b"GLIBC_ABI");
        assert!(
            matches!(check(&exe).await, Err(Incompatible::Glibc { needed, .. }) if needed == "ABI")
        );

        let interp = parse(&std::env::current_exe().unwrap(), interp)
            .flatten()
            .unwrap();
        let exe = patched_exe(dir.path(), interp.as_bytes(), b"/nonexistent/ld.so");
        assert_eq!(
            check(&exe).await,
            Err(Incompatible::Loader {
                interp: "/nonexistent/ld.so".into()
            })
        );
    }

    /// A binary for a machine no probe knows is not checked.
    #[tokio::test]
    #[cfg(target_env = "gnu")]
    async fn unknown_machine_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        let exe = patched_exe(dir.path(), b"GLIBC_2.", b"GLIBC_9.");
        let mut bytes = std::fs::read(&exe).unwrap();
        // `e_machine`, with a value no probe has.
        bytes[18..20].fill(0xff);
        std::fs::write(&exe, bytes).unwrap();
        check(&exe).await.unwrap();
    }

    /// Targets given explicitly are not checked.
    #[tokio::test]
    #[cfg(target_env = "gnu")]
    async fn explicit_targets_not_checked() {
        let dir = tempfile::tempdir().unwrap();
        let exe = patched_exe(dir.path(), b"GLIBC_2.", b"GLIBC_9.");
        assert!(check(&exe).await.is_err());

        let targets = crate::get_desired_targets(Some(vec![crate::TARGET.into()]));
        targets.check_binary(&exe).await.unwrap();
    }
}
