use std::{fs::File, path::Path};

use rc_zip_sync::{ReadZip, rc_zip::parse::EntryKind};
use tracing::warn;

use super::{DownloadError, extract_fs::ExtractFs};

#[cfg(any(unix, target_os = "wasi"))]
const MAX_LINK_TARGET: u64 = 4096;

pub(super) fn do_extract_zip(f: File, fs: &mut impl ExtractFs) -> Result<(), DownloadError> {
    for entry in f.read_zip()?.entries() {
        let Some(name) = entry.sanitized_name() else {
            warn!("Skip zip entry {} for suspected zip slip", entry.name);
            continue;
        };
        let name = Path::new(name);

        match entry.kind() {
            #[cfg(any(unix, target_os = "wasi"))]
            EntryKind::Symlink => {
                use std::{ffi::OsStr, io::Read};

                #[cfg(unix)]
                use std::os::unix::ffi::OsStrExt;

                #[cfg(target_os = "wasi")]
                use std::os::wasi::ffi::OsStrExt;

                let mut target = Vec::new();
                entry
                    .reader()
                    .take(MAX_LINK_TARGET + 1)
                    .read_to_end(&mut target)?;
                if target.len() as u64 > MAX_LINK_TARGET {
                    warn!("Skip zip symlink {} with too long a target", name.display());
                    continue;
                }

                fs.symlink(name, Path::new(OsStr::from_bytes(&target)))?;
            }
            EntryKind::Directory => fs.create_dir(name)?,
            #[cfg_attr(any(unix, target_os = "wasi"), allow(unreachable_patterns))]
            EntryKind::File | EntryKind::Symlink => fs.write_file(name, &mut entry.reader())?,
        }
    }

    Ok(())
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
        ExtractedFiles, UnpackBudget, UnpackLimit,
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

        fn extract(&self, entries: &[TestEntry]) -> Result<ExtractedFiles, DownloadError> {
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(&build_zip(entries)).unwrap();
            f.rewind().unwrap();

            let out = self.out();
            fs::create_dir_all(&out).unwrap();
            let mut dir = ExtractDir::new(&out, UnpackBudget::new(UnpackLimit::DEFAULT));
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

        assert_eq!(fs::read(sb.out().join("d/a.txt")).unwrap(), b"a");
        assert_eq!(fs::read(sb.out().join("b.txt")).unwrap(), b"b");
        assert!(files.has_file(Path::new("d/a.txt")));
        assert!(files.has_file(Path::new("b.txt")));
    }

    #[test]
    fn entries_escaping_the_extraction_dir_are_skipped() {
        let sb = Sandbox::new();
        sb.extract(&[
            TestEntry::file("../escape1.txt", b"x"),
            TestEntry::file("a/../../escape2.txt", b"x"),
            TestEntry::file("ok.txt", b"ok"),
        ])
        .unwrap();

        sb.assert_root_contains_only(&["out"]);
        assert!(sb.out().join("ok.txt").is_file());
    }

    #[test]
    fn rooted_entry_names_stay_inside() {
        let sb = Sandbox::new();
        sb.extract(&[
            TestEntry::file("/escape/rooted.txt", b"x"),
            TestEntry::file("ok.txt", b"ok"),
        ])
        .unwrap();

        // Depending on the platform the rooted entry is either skipped or
        // extracted relative to the extraction dir, but it never leaves it.
        sb.assert_root_contains_only(&["out"]);
        assert!(sb.out().join("ok.txt").is_file());
    }

    #[test]
    fn dotdot_inside_entry_name_never_escapes() {
        let sb = Sandbox::new();
        // rc-zip's `sanitized_name()` drops names containing `..`, so this
        // entry is skipped before our own normalization sees it.
        sb.extract(&[TestEntry::file("a/../b.txt", b"b")]).unwrap();

        sb.assert_root_contains_only(&["out"]);
    }

    #[test]
    fn later_duplicate_entry_wins() {
        let sb = Sandbox::new();
        sb.extract(&[TestEntry::file("x", b"1"), TestEntry::file("x", b"2")])
            .unwrap();

        assert_eq!(fs::read(sb.out().join("x")).unwrap(), b"2");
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

        let link = if cfg!(any(unix, target_os = "wasi")) {
            Node::Symlink("d/a".into())
        } else {
            Node::File(b"d/a".to_vec())
        };
        assert_eq!(
            mem.0.into_iter().collect::<Vec<_>>(),
            [
                // rc-zip's `sanitized_name()` drops names with `..`.
                ("d".into(), Node::Dir),
                ("d/a".into(), Node::File(b"a".to_vec())),
                ("l".into(), link),
            ]
        );
    }

    #[cfg(unix)]
    mod unix {
        use std::os::unix::ffi::OsStrExt;

        use super::*;

        fn exists_nofollow(path: &Path) -> bool {
            fs::symlink_metadata(path).is_ok()
        }

        #[test]
        fn absolute_target_is_skipped_and_cannot_be_written_through() {
            let sb = Sandbox::new();
            let victim = sb.root.path().join("victim");
            fs::write(&victim, b"original").unwrap();

            sb.extract(&[
                TestEntry::symlink("link", victim.as_os_str().as_bytes()),
                TestEntry::file("link", b"PWNED"),
            ])
            .unwrap();

            assert_eq!(fs::read(&victim).unwrap(), b"original");
            sb.assert_root_contains_only(&["out", "victim"]);

            // The symlink was skipped, so the file entry is just a regular file.
            let meta = fs::symlink_metadata(sb.out().join("link")).unwrap();
            assert!(meta.is_file());
        }

        #[test]
        fn target_pointing_outside_is_skipped() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::symlink("l", "../victim"),
                TestEntry::symlink("a/l", "../../victim"),
                TestEntry::symlink("b/l", "x/../../victim"),
            ])
            .unwrap();

            sb.assert_root_contains_only(&["out"]);
            assert!(!exists_nofollow(&sb.out().join("l")));
            assert!(!exists_nofollow(&sb.out().join("a/l")));
            assert!(!exists_nofollow(&sb.out().join("b/l")));
        }

        #[test]
        fn chained_symlinks_cannot_escape() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::symlink("a/u", ".."),
                TestEntry::symlink("a/u/l", "../../x"),
                TestEntry::file("a/u/f", b"x"),
            ])
            .unwrap();

            sb.assert_root_contains_only(&["out"]);
        }

        #[test]
        fn valid_relative_symlink_is_created_relative_to_its_dir() {
            let sb = Sandbox::new();
            let files = sb
                .extract(&[
                    TestEntry::file("bin/foo-1.0", b"binary"),
                    TestEntry::symlink("bin/foo", "foo-1.0"),
                ])
                .unwrap();

            let link = sb.out().join("bin/foo");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("foo-1.0"));
            assert_eq!(fs::read(&link).unwrap(), b"binary");
            assert!(files.has_file(Path::new("bin/foo")));
        }

        #[test]
        fn dangling_symlink_is_allowed() {
            let sb = Sandbox::new();
            let files = sb.extract(&[TestEntry::symlink("l", "missing")]).unwrap();

            let link = sb.out().join("l");
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("missing"));
            assert!(files.has_file(Path::new("l")));
        }

        #[test]
        fn symlink_target_is_normalized() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::symlink("m", "a/../b"),
                // "." used to normalize to an empty path, which `symlink` rejects.
                TestEntry::symlink("n", "."),
            ])
            .unwrap();

            assert_eq!(fs::read_link(sb.out().join("m")).unwrap(), Path::new("b"));
            assert_eq!(fs::read_link(sb.out().join("n")).unwrap(), Path::new("."));
        }

        #[test]
        fn write_through_directory_symlink_stays_inside() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::dir("real"),
                TestEntry::symlink("d", "real"),
                TestEntry::file("d/x.txt", b"x"),
            ])
            .unwrap();

            assert_eq!(
                fs::read_link(sb.out().join("d")).unwrap(),
                Path::new("real")
            );
            assert_eq!(fs::read(sb.out().join("real/x.txt")).unwrap(), b"x");
            sb.assert_root_contains_only(&["out"]);
        }

        #[test]
        fn write_through_dangling_directory_symlink_fails() {
            let sb = Sandbox::new();
            let res = sb.extract(&[
                TestEntry::symlink("d", "missing"),
                TestEntry::file("d/x.txt", b"x"),
            ]);

            assert!(res.is_err());
            assert!(!sb.out().join("missing").exists());
            sb.assert_root_contains_only(&["out"]);
        }

        #[test]
        fn file_entry_replaces_symlink_not_its_target() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::file("target", b"A"),
                TestEntry::symlink("l", "target"),
                TestEntry::file("l", b"B"),
            ])
            .unwrap();

            assert_eq!(fs::read(sb.out().join("target")).unwrap(), b"A");
            let l = sb.out().join("l");
            assert!(fs::symlink_metadata(&l).unwrap().is_file());
            assert_eq!(fs::read(l).unwrap(), b"B");
        }

        #[test]
        fn symlink_loops_are_skipped() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::symlink("l", "l"),
                TestEntry::symlink("a/l", "l"),
                TestEntry::file("ok.txt", b"ok"),
            ])
            .unwrap();

            assert!(!exists_nofollow(&sb.out().join("l")));
            assert!(!exists_nofollow(&sb.out().join("a/l")));
            assert!(sb.out().join("ok.txt").is_file());
        }

        #[test]
        fn invalid_targets_are_skipped_without_failing_extraction() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::symlink("empty", b""),
                TestEntry::symlink("nul", b"a\0b"),
                TestEntry::symlink("long", vec![b'a'; 4097]),
                TestEntry::file("ok.txt", b"ok"),
            ])
            .unwrap();

            for name in ["empty", "nul", "long"] {
                assert!(!exists_nofollow(&sb.out().join(name)), "{name}");
            }
            assert!(sb.out().join("ok.txt").is_file());
        }

        #[test]
        fn symlink_entry_replaces_file_or_symlink() {
            let sb = Sandbox::new();
            sb.extract(&[
                TestEntry::file("x", b"1"),
                TestEntry::symlink("x", "y"),
                TestEntry::symlink("x", "z"),
            ])
            .unwrap();

            assert_eq!(fs::read_link(sb.out().join("x")).unwrap(), Path::new("z"));
        }

        #[cfg(target_os = "linux")]
        #[test]
        fn non_utf8_target_is_supported() {
            use std::{ffi::OsString, os::unix::ffi::OsStringExt};

            let sb = Sandbox::new();
            let target = vec![0xff, b'x'];
            sb.extract(&[TestEntry::symlink("l", &target)]).unwrap();

            assert_eq!(
                fs::read_link(sb.out().join("l")).unwrap(),
                PathBuf::from(OsString::from_vec(target))
            );
        }
    }
}
