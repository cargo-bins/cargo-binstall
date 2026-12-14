use std::{
    fs::File,
    io::Read,
    path::{Path, PathBuf},
};

use binstalk_types::{
    errors::{Result, ResultExt},
    message,
};
use rc_zip_sync::{ReadZip, rc_zip::parse::EntryKind};
use tracing::warn;

use super::extract_fs::{EntryName, ExtractFs};

const MAX_LINK_TARGET: u64 = 4096;

pub(super) fn do_extract_zip(f: File, fs: &mut impl ExtractFs) -> Result<()> {
    for entry in f
        .read_zip()
        .or_raise_err(message!("Failed to extract zipfile"))?
        .entries()
    {
        let Some(name) = EntryName::new(Path::new(&entry.name)) else {
            continue;
        };

        match entry.kind() {
            EntryKind::Symlink => {
                let mut target = Vec::new();
                entry
                    .reader()
                    .take(MAX_LINK_TARGET + 1)
                    .read_to_end(&mut target)?;
                if target.len() as u64 > MAX_LINK_TARGET {
                    warn!(
                        "Skip zip symlink {} with too long a target",
                        name.as_path().display()
                    );
                    continue;
                }
                let Some(target) = path_from_bytes(target) else {
                    warn!(
                        "Skip zip symlink {} with invalid target",
                        name.as_path().display()
                    );
                    continue;
                };
                let Some(target) = name.resolve(&target) else {
                    continue;
                };

                fs.symlink(&name, &target)?;
            }
            EntryKind::Directory => fs.create_dir(&name)?,
            EntryKind::File => fs.write_file(&name, &mut entry.reader())?,
        }
    }

    Ok(())
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};

    Some(OsString::from_vec(bytes).into())
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> Option<PathBuf> {
    String::from_utf8(bytes).ok().map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        io::{Seek, Write},
        path::{Path, PathBuf},
    };

    use binstalk_types::TempDir;

    use super::*;
    use crate::download::{
        ExtractedFiles, UnpackLimit,
        extract_fs::{
            ExtractDir,
            mem::{MemFs, Node},
        },
    };

    const MODE_FILE: u32 = 0o100_644;
    const MODE_DIR: u32 = 0o040_755;
    const MODE_SYMLINK: u32 = 0o120_777;

    struct TestEntry {
        name: Vec<u8>,
        mode: u32,
        data: Vec<u8>,
    }

    impl TestEntry {
        fn file(name: &str, data: &[u8]) -> Self {
            Self {
                name: name.into(),
                mode: MODE_FILE,
                data: data.to_vec(),
            }
        }

        fn dir(name: &str) -> Self {
            Self {
                name: format!("{}/", name.trim_end_matches('/')).into(),
                mode: MODE_DIR,
                data: Vec::new(),
            }
        }

        /// A zip symlink entry stores the link target as its content.
        fn symlink(name: &str, target: impl AsRef<[u8]>) -> Self {
            Self {
                name: name.into(),
                mode: MODE_SYMLINK,
                data: target.as_ref().to_vec(),
            }
        }
    }

    /// Hand-rolled, STORE-only zip writer so the tests need no extra dependency
    /// and can produce entries that real archivers refuse to create.
    fn build_zip(entries: &[TestEntry]) -> Vec<u8> {
        const DOS_DATE: u16 = (1 << 5) | 1; // 1980-01-01
        const UTF8_FLAG: u16 = 1 << 11;

        let mut out = Vec::new();
        let mut central = Vec::new();

        for e in entries {
            let offset = u32::try_from(out.len()).unwrap();
            let mut crc = flate2::Crc::new();
            crc.update(&e.data);
            let crc = crc.sum();
            let size = u32::try_from(e.data.len()).unwrap();
            let name_len = u16::try_from(e.name.len()).unwrap();

            // Local file header
            out.extend(0x0403_4b50u32.to_le_bytes());
            out.extend(20u16.to_le_bytes()); // version needed
            out.extend(UTF8_FLAG.to_le_bytes());
            out.extend(0u16.to_le_bytes()); // method: stored
            out.extend(0u16.to_le_bytes()); // time
            out.extend(DOS_DATE.to_le_bytes());
            out.extend(crc.to_le_bytes());
            out.extend(size.to_le_bytes()); // compressed size
            out.extend(size.to_le_bytes()); // uncompressed size
            out.extend(name_len.to_le_bytes());
            out.extend(0u16.to_le_bytes()); // extra len
            out.extend(&e.name);
            out.extend(&e.data);

            // Central directory header
            central.extend(0x0201_4b50u32.to_le_bytes());
            central.extend(((3u16 << 8) | 20).to_le_bytes()); // made by: Unix
            central.extend(20u16.to_le_bytes()); // version needed
            central.extend(UTF8_FLAG.to_le_bytes());
            central.extend(0u16.to_le_bytes()); // method: stored
            central.extend(0u16.to_le_bytes()); // time
            central.extend(DOS_DATE.to_le_bytes());
            central.extend(crc.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend(size.to_le_bytes());
            central.extend(name_len.to_le_bytes());
            central.extend(0u16.to_le_bytes()); // extra len
            central.extend(0u16.to_le_bytes()); // comment len
            central.extend(0u16.to_le_bytes()); // disk number
            central.extend(0u16.to_le_bytes()); // internal attrs
            central.extend((e.mode << 16).to_le_bytes()); // external attrs: unix mode
            central.extend(offset.to_le_bytes());
            central.extend(&e.name);
        }

        let cd_offset = u32::try_from(out.len()).unwrap();
        let cd_size = u32::try_from(central.len()).unwrap();
        let count = u16::try_from(entries.len()).unwrap();
        out.extend(central);

        // End of central directory
        out.extend(0x0605_4b50u32.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(count.to_le_bytes());
        out.extend(cd_size.to_le_bytes());
        out.extend(cd_offset.to_le_bytes());
        out.extend(0u16.to_le_bytes());
        out
    }

    /// `<root>/out` is the extraction dir; anything else under `<root>` means
    /// the extraction escaped.
    struct Sandbox {
        root: TempDir,
    }

    impl Sandbox {
        fn new() -> Self {
            Self {
                root: TempDir::new().unwrap(),
            }
        }

        fn out(&self) -> PathBuf {
            self.root.path().join("out")
        }

        fn extract(&self, entries: &[TestEntry]) -> Result<ExtractedFiles> {
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(&build_zip(entries)).unwrap();
            f.rewind().unwrap();

            let out = self.out();
            fs::create_dir_all(&out).unwrap();
            let mut dir = ExtractDir::new(&out, UnpackLimit::DEFAULT);
            do_extract_zip(f, &mut dir)?;
            Ok(dir.into_extracted_files())
        }

        fn assert_root_contains_only(&self, expected: &[&str]) {
            let mut names: Vec<String> = fs::read_dir(self.root.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();

            let mut expected = expected.to_vec();
            expected.sort();

            assert_eq!(
                names, expected,
                "nothing may be created outside the extraction dir"
            );
        }
    }

    fn read(files: &ExtractedFiles, name: &str) -> Vec<u8> {
        fs::read(files.stored_file(Path::new(name)).unwrap().path()).unwrap()
    }

    #[test]
    fn extracts_regular_files_and_dirs() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::dir("d"),
                TestEntry::file("d/a.txt", b"a"),
                TestEntry::file("b.txt", b"b"),
            ])
            .unwrap();

        assert_eq!(read(&files, "d/a.txt"), b"a");
        assert_eq!(read(&files, "b.txt"), b"b");
        assert!(files.get_dir(Path::new("d")).is_some());
    }

    #[test]
    fn entries_escaping_the_extraction_dir_are_skipped() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("../escape1.txt", b"x"),
                TestEntry::file("a/../../escape2.txt", b"x"),
                TestEntry::file("/escape/rooted.txt", b"x"),
                TestEntry::file("ok.txt", b"ok"),
            ])
            .unwrap();

        sb.assert_root_contains_only(&["out"]);
        assert_eq!(read(&files, "ok.txt"), b"ok");
        assert!(!files.has_file(Path::new("escape1.txt")));
        assert!(!files.has_file(Path::new("escape2.txt")));
        // Skipped like in tar, rather than made relative.
        assert!(!files.has_file(Path::new("escape/rooted.txt")));
    }

    #[test]
    fn dots_in_a_file_name_are_fine() {
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("foo..bar", b"x")]).unwrap();

        assert_eq!(read(&files, "foo..bar"), b"x");
    }

    #[test]
    fn dotdot_inside_entry_name_is_resolved() {
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("a/../b.txt", b"b")]).unwrap();

        sb.assert_root_contains_only(&["out"]);
        assert_eq!(read(&files, "b.txt"), b"b");
    }

    #[test]
    fn later_duplicate_entry_wins() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[TestEntry::file("x", b"1"), TestEntry::file("x", b"2")])
            .unwrap();

        assert_eq!(read(&files, "x"), b"2");
    }

    #[test]
    fn entries_are_passed_on_as_named() {
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&build_zip(&[
            TestEntry::dir("d"),
            TestEntry::file("d/a", b"a"),
            TestEntry::symlink("l", "d/a"),
            TestEntry::file("../x", b"x"),
        ]))
        .unwrap();

        let mut mem = MemFs::default();
        do_extract_zip(f, &mut mem).unwrap();

        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [
                // Names leading outside are dropped.
                ("d".into(), Node::Dir),
                ("d/a".into(), Node::File(b"a".to_vec())),
                ("l".into(), Node::Symlink("d/a".into())),
            ]
        );
    }

    #[test]
    fn symlinks_are_followed_inside_the_package() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("pkg-1.0/bin/foo-1.0", b"binary"),
                TestEntry::symlink("pkg-1.0/bin/foo", "foo-1.0"),
                TestEntry::symlink("pkg", "pkg-1.0/"),
                TestEntry::symlink("dangling", "missing"),
            ])
            .unwrap();

        assert_eq!(read(&files, "pkg/bin/foo"), b"binary");
        assert!(files.get_dir(Path::new("pkg/bin")).is_some());
        assert!(!files.has_file(Path::new("dangling")));
        // Only the file is on disk.
        assert_eq!(fs::read_dir(sb.out()).unwrap().count(), 1);
    }

    #[test]
    fn symlinks_leading_outside_lead_nowhere() {
        let sb = Sandbox::new();
        let victim = sb.root.path().join("victim");
        fs::write(&victim, b"original").unwrap();

        let files = sb
            .extract(&[
                TestEntry::symlink("abs", victim.to_str().unwrap()),
                TestEntry::symlink("up", "../victim"),
                TestEntry::symlink("a/u", ".."),
                TestEntry::symlink("a/l", "u/../victim"),
                TestEntry::symlink("loop", "loop"),
            ])
            .unwrap();

        for name in ["abs", "up", "a/l", "a/u/victim", "loop"] {
            assert!(!files.has_file(Path::new(name)), "{name}");
        }
        assert_eq!(fs::read(&victim).unwrap(), b"original");
    }

    #[test]
    fn later_entry_replaces_symlink_not_its_target() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("target", b"A"),
                TestEntry::symlink("l", "target"),
                TestEntry::file("l", b"B"),
                TestEntry::file("x", b"1"),
                TestEntry::symlink("x", "target"),
            ])
            .unwrap();

        assert_eq!(read(&files, "target"), b"A");
        assert_eq!(read(&files, "l"), b"B");
        assert_eq!(read(&files, "x"), b"A");
    }

    #[test]
    fn invalid_targets_are_skipped_without_failing_extraction() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("ok.txt", b"ok"),
                TestEntry::symlink("empty", b""),
                TestEntry::symlink("long", vec![b'a'; 4097]),
            ])
            .unwrap();

        assert!(files.get_dir(Path::new("empty")).is_none());
        assert!(!files.has_file(Path::new("long")));
        assert_eq!(read(&files, "ok.txt"), b"ok");
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_target_is_supported() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let target = [0xff, b'x'];
        let mut f = tempfile::tempfile().unwrap();
        f.write_all(&build_zip(&[TestEntry::symlink("l", target)]))
            .unwrap();

        let mut mem = MemFs::default();
        do_extract_zip(f, &mut mem).unwrap();

        assert_eq!(
            mem.0[Path::new("l")],
            Node::Symlink(OsStr::from_bytes(&target).into())
        );
    }
}
