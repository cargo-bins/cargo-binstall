//! Extract a zip archive as it is downloaded, read by [`read_zip`].
//!
//! Since zip implementations disagree on which of two entries with the same
//! name wins, such archives are rejected too.
//!
//! Unlike tar archives and single files, which are read on a blocking task,
//! a zip archive is read in async code, so the fs is written to in
//! [`block_in_place`], which needs a multi-thread runtime.

use std::{
    collections::HashSet,
    io,
    path::{Path, PathBuf},
};

use binstalk_types::{
    errors::{IntoExn, Result, bail},
    message,
};
use futures_util::io::{AsyncBufRead, AsyncReadExt};
use tokio::{
    runtime::Handle,
    task::{block_in_place, coop::unconstrained},
};
use tracing::warn;

use super::{
    extract_fs::{EntryName, ExtractFs},
    zip_reader::{ZipEntry, ZipEntryType, ZipVisitor, read_zip},
};

/// Extracts each entry as it is visited, writing to the fs in
/// [`block_in_place`], straight from the decompressed stream.
struct Extractor<'f, F> {
    fs: &'f mut F,
    names: HashSet<EntryName>,
}

impl<F: ExtractFs + Send> ZipVisitor for Extractor<'_, F> {
    async fn visit(&mut self, entry: &mut ZipEntry<'_>) -> Result<()> {
        let Some(name) = entry.name() else {
            warn!(
                "Skip zip entry {} with a non-UTF-8 name, report to packager please",
                entry.display_name()
            );
            return Ok(());
        };
        let Some(name) = EntryName::new(Path::new(name)) else {
            return Ok(());
        };

        let entry_type = entry.entry_type();
        if entry_type == ZipEntryType::Directory {
            return block_in_place(|| self.fs.create_dir(&name)).into_exn();
        }

        if !self.names.insert(name.clone()) {
            bail!(message!(
                "zip archive has two entries named {}",
                name.as_path().display()
            ));
        }

        match entry_type {
            ZipEntryType::Symlink => {
                let mut target = Vec::new();
                entry.read_to_end(&mut target).await.into_exn()?;
                match path_from_bytes(target) {
                    Some(target) => {
                        if let Some(target) = name.resolve(&target) {
                            block_in_place(|| self.fs.symlink(&name, &target)).into_exn()?;
                        }
                    }
                    None => warn!(
                        "Skip zip symlink {} with invalid target",
                        name.as_path().display()
                    ),
                }
                Ok(())
            }
            _ => block_in_place(|| {
                let mut content = BlockingRead(Handle::current(), entry);
                self.fs.write_file(&name, &mut content)
            })
            .into_exn(),
        }
    }
}

/// Reads `self.1` in [`block_in_place`].
struct BlockingRead<R>(Handle, R);

impl<R: futures_util::io::AsyncRead + Unpin> io::Read for BlockingRead<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // The decompressor takes time in proportion to the whole buffer for
        // each chunk of input (64 MiB from `read_to_end` took 37 s), so
        // read a bit at a time.
        let len = buf.len().min(1 << 16);
        // Off the worker threads, so without the budget that makes tasks
        // yield to others, which would only make this wait.
        self.0.block_on(unconstrained(self.1.read(&mut buf[..len])))
    }
}

/// Extract the zip archive `reader` streams into `fs`.
pub(super) async fn do_extract_zip<F: ExtractFs + Send>(
    reader: impl AsyncBufRead + Unpin + Send,
    fs: &mut F,
) -> Result<()> {
    let mut extractor = Extractor {
        fs,
        names: HashSet::new(),
    };
    read_zip(reader, &mut extractor).await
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
        path::{Path, PathBuf},
    };

    use binstalk_types::TempDir;

    use super::*;
    use crate::download::TooManyFiles;
    use crate::download::zip_reader::{MAX_HELD, MAX_LINK_TARGET, MAX_SKIPPED};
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
        /// Overrides the CRC32 recorded in both headers.
        crc: Option<u32>,
        /// Overrides the name in the local file header.
        local_name: Option<Vec<u8>>,
        /// Leaves the entry out of the central directory.
        hidden: bool,
    }

    impl TestEntry {
        fn file(name: &str, data: &[u8]) -> Self {
            Self {
                name: name.into(),
                mode: MODE_FILE,
                data: data.to_vec(),
                crc: None,
                local_name: None,
                hidden: false,
            }
        }

        fn dir(name: &str) -> Self {
            Self {
                name: format!("{}/", name.trim_end_matches('/')).into(),
                mode: MODE_DIR,
                data: Vec::new(),
                crc: None,
                local_name: None,
                hidden: false,
            }
        }

        /// A zip symlink entry stores the link target as its content.
        fn symlink(name: &str, target: impl AsRef<[u8]>) -> Self {
            Self {
                name: name.into(),
                mode: MODE_SYMLINK,
                data: target.as_ref().to_vec(),
                crc: None,
                local_name: None,
                hidden: false,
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
            let crc = e.crc.unwrap_or(crc.sum());
            let size = u32::try_from(e.data.len()).unwrap();
            let name_len = u16::try_from(e.name.len()).unwrap();
            let local_name = e.local_name.as_ref().unwrap_or(&e.name);
            let local_name_len = u16::try_from(local_name.len()).unwrap();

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
            out.extend(local_name_len.to_le_bytes());
            out.extend(0u16.to_le_bytes()); // extra len
            out.extend(local_name);
            out.extend(&e.data);

            if e.hidden {
                continue;
            }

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
        let count = u16::try_from(entries.iter().filter(|e| !e.hidden).count()).unwrap();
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

    /// The download of `zip`, in small chunks.
    fn chunks(zip: &[u8]) -> impl futures_util::Stream<Item = Result<bytes::Bytes>> + use<> {
        let chunks: Vec<_> = zip
            .chunks(1000)
            .map(|chunk| Ok(bytes::Bytes::copy_from_slice(chunk)))
            .collect();
        futures_util::stream::iter(chunks)
    }

    /// Extract `zip` to `fs` the way it is downloaded: in small chunks, in a
    /// task on a worker thread.
    fn extract_to<F: ExtractFs + Send + 'static>(zip: &[u8], fs: F) -> Result<F> {
        extract_stream_to(chunks(zip), fs)
    }

    /// Extract the download `stream` to `fs` in a task on a worker thread.
    fn extract_stream_to<F: ExtractFs + Send + 'static>(
        stream: impl futures_util::Stream<Item = Result<bytes::Bytes>> + Unpin + Send + 'static,
        fs: F,
    ) -> Result<F> {
        let extract = super::super::extract_zip(stream, fs);
        tokio::runtime::Builder::new_multi_thread()
            .build()
            .unwrap()
            .block_on(async { tokio::spawn(extract).await.unwrap() })
    }

    #[test]
    fn current_thread_runtime_is_an_error() {
        use binstalk_types::errors::FrameExt;

        let zip = build_zip(&[TestEntry::file("a", b"a")]);
        let err = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(super::super::extract_zip(chunks(&zip), MemFs::default()))
            .unwrap_err();
        assert!(
            err.display_chain().to_string().contains("multi-thread"),
            "{err:?}"
        );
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
            self.extract_raw(&build_zip(entries))
        }

        fn extract_raw(&self, zip: &[u8]) -> Result<ExtractedFiles> {
            let out = self.out();
            fs::create_dir_all(&out).unwrap();
            let dir = ExtractDir::new(&out, UnpackLimit::DEFAULT);
            Ok(extract_to(zip, dir)?.into_extracted_files())
        }

        fn assert_out_is_empty(&self) {
            assert!(
                fs::read_dir(self.out()).unwrap().next().is_none(),
                "whatever a rejected archive wrote must be cleaned up"
            );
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
    fn duplicate_entries_are_an_error() {
        // Parsers disagree on which of the two wins.
        for entries in [
            [TestEntry::file("x", b"1"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::file("a/../x", b"2")],
            [TestEntry::symlink("x", "t"), TestEntry::file("x", b"2")],
            [TestEntry::file("x", b"1"), TestEntry::symlink("x", "t")],
        ] {
            let sb = Sandbox::new();
            assert!(sb.extract(&entries).is_err());
            sb.assert_out_is_empty();
        }
    }

    // Parser differentials (CVE-2025-54368 class): archives that zip
    // implementations disagree on must be rejected rather than extracted.

    #[test]
    fn prepended_data_is_rejected() {
        // rc-zip used to silently re-base the central directory here, while
        // parsers trusting the recorded offset see something else.
        let mut zip = b"garbage".to_vec();
        zip.extend(build_zip(&[TestEntry::file("a.txt", b"a")]));

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn trailing_data_is_rejected() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        zip.extend(b"PK\x05\x06 trailing");

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn trailing_nul_padding_is_allowed() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        zip.extend([0; 16]);

        let sb = Sandbox::new();
        let files = sb.extract_raw(&zip).unwrap();
        assert_eq!(read(&files, "a.txt"), b"a");
    }

    #[test]
    fn appended_zip_is_rejected() {
        // A second archive concatenated after the first: some tools see
        // the first one, others the last one.
        let mut zip = build_zip(&[TestEntry::file("benign.txt", b"a")]);
        zip.extend(build_zip(&[TestEntry::file("evil.txt", b"b")]));

        let sb = Sandbox::new();
        assert!(sb.extract_raw(&zip).is_err());
        sb.assert_root_contains_only(&["out"]);
        sb.assert_out_is_empty();
    }

    #[test]
    fn crc_mismatch_is_rejected() {
        let mut entry = TestEntry::file("a.txt", b"a");
        entry.crc = Some(0xdead_beef);
        assert!(Sandbox::new().extract(&[entry]).is_err());
    }

    #[test]
    fn zero_crc_is_still_checked() {
        // rc-zip skipped the check when the declared CRC32 was 0.
        let mut entry = TestEntry::file("a.txt", b"a");
        entry.crc = Some(0);
        assert!(Sandbox::new().extract(&[entry]).is_err());
    }

    #[test]
    fn local_entry_missing_from_central_directory_is_rejected() {
        // Streaming parsers see it, central-directory parsers don't.
        let mut hidden = TestEntry::file("hidden.txt", b"evil");
        hidden.hidden = true;

        let sb = Sandbox::new();
        assert!(
            sb.extract(&[TestEntry::file("a.txt", b"a"), hidden])
                .is_err()
        );
        sb.assert_out_is_empty();
    }

    #[test]
    fn local_header_name_mismatch_is_rejected() {
        let mut entry = TestEntry::file("benign.txt", b"a");
        entry.local_name = Some(b"evil.txt".to_vec());

        let sb = Sandbox::new();
        assert!(sb.extract(&[entry]).is_err());
        sb.assert_out_is_empty();
    }

    #[test]
    fn entries_are_passed_on_as_named() {
        let zip = build_zip(&[
            TestEntry::dir("d"),
            TestEntry::file("d/a", b"a"),
            TestEntry::symlink("l", "d/a"),
            TestEntry::file("../x", b"x"),
        ]);

        let mem = extract_to(&zip, MemFs::default()).unwrap();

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
    fn invalid_targets_are_skipped_without_failing_extraction() {
        let sb = Sandbox::new();
        let files = sb
            .extract(&[
                TestEntry::file("ok.txt", b"ok"),
                TestEntry::symlink("empty", b""),
            ])
            .unwrap();

        assert!(files.get_dir(Path::new("empty")).is_none());
        assert_eq!(read(&files, "ok.txt"), b"ok");
    }

    #[test]
    fn large_files_are_streamed() {
        let data: Vec<u8> = (0..100_000u32).map(|i| i as u8).collect();
        let sb = Sandbox::new();
        let files = sb.extract(&[TestEntry::file("big", &data)]).unwrap();

        assert_eq!(read(&files, "big"), data);
    }

    #[test]
    fn symlink_with_too_long_a_target_is_an_error() {
        // Its content was already streamed to disk as a file by the time
        // the central directory says it is a symlink.
        for len in [MAX_LINK_TARGET as usize + 1, 10_000] {
            let sb = Sandbox::new();
            assert!(
                sb.extract(&[TestEntry::symlink("l", vec![b'a'; len])])
                    .is_err()
            );
            sb.assert_out_is_empty();
        }
    }

    /// The error of extracting `zip`, with its causes.
    fn extract_err(sb: &Sandbox, zip: &[u8]) -> String {
        use binstalk_types::errors::FrameExt;

        let err = sb.extract_raw(zip).unwrap_err();
        sb.assert_out_is_empty();
        err.display_chain().to_string()
    }

    /// The offset of `field` in the first header with `signature`.
    fn field_offset(zip: &[u8], signature: &[u8; 4], field: usize) -> usize {
        zip.windows(4).position(|w| w == signature).unwrap() + field
    }

    #[test]
    fn compression_method_mismatch_is_rejected() {
        // Parsers going by the central directory would read other bytes.
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        let at = field_offset(&zip, b"PK\x01\x02", 10);
        zip[at..at + 2].copy_from_slice(&8u16.to_le_bytes()); // deflate

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("compression method is 8 in the central directory but 0"),
            "{err}"
        );
    }

    #[test]
    fn unsupported_formats_say_so() {
        let mut zip = build_zip(&[TestEntry::file("a.txt", b"a")]);
        let at = field_offset(&zip, b"PK\x03\x04", 8);
        zip[at..at + 2].copy_from_slice(&14u16.to_le_bytes()); // LZMA

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("zip entry at offset 0 uses a format not supported yet"),
            "{err}"
        );
    }

    #[test]
    fn too_many_files_fail_while_streaming() {
        use binstalk_types::errors::FrameExt;

        let entries: Vec<_> = (0..=ExtractDir::MAX_FILES.get())
            .map(|n| TestEntry::file(&n.to_string(), b""))
            .collect();
        let mut zip = build_zip(&entries);
        // Cut off before the central directory: the limit is hit first.
        zip.truncate(field_offset(&zip, b"PK\x01\x02", 0));

        let err = Sandbox::new().extract_raw(&zip).unwrap_err();
        assert!(
            matches!(err.find::<TooManyFiles>(), Some(TooManyFiles { limit }) if *limit == ExtractDir::MAX_FILES.get()),
            "{err:?}"
        );
    }

    #[test]
    fn entries_kept_until_the_central_directory_are_bounded() {
        // Directories, which hold nothing, count too: each takes more than
        // 64 bytes.
        let entries: Vec<_> = (0..MAX_HELD / 64)
            .map(|n| TestEntry::dir(&format!("{n}/")))
            .collect();
        let mut zip = build_zip(&entries);
        zip.truncate(field_offset(&zip, b"PK\x01\x02", 0));

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains(
                "zip archive has more entries than can be kept until its central directory"
            ),
            "{err}"
        );
    }

    #[test]
    fn directory_with_content_is_rejected() {
        let zip = build_zip(&[TestEntry::file("d/", b"x")]);
        let err = extract_err(&Sandbox::new(), &zip);
        assert!(err.contains("zip directory d/ has content"), "{err}");
    }

    #[test]
    fn entry_larger_than_its_local_header_says_is_rejected() {
        let mut zip = build_zip(&[TestEntry::file("big", &[0; 100_000])]);
        let at = field_offset(&zip, b"PK\x03\x04", 22);
        zip[at..at + 4].copy_from_slice(&10u32.to_le_bytes());

        let err = extract_err(&Sandbox::new(), &zip);
        assert!(
            err.contains("zip entry big is larger than its local file header says"),
            "{err}"
        );
    }

    #[test]
    fn entries_not_extracted_are_bounded_too() {
        let data = vec![0; MAX_SKIPPED as usize / 2];
        let sb = Sandbox::new();

        let files = sb
            .extract(&[
                TestEntry::file("../a", &data),
                TestEntry::file("../b", &data),
                TestEntry::file("ok", b"ok"),
            ])
            .unwrap();
        assert_eq!(read(&files, "ok"), b"ok");

        let zip = build_zip(&[
            TestEntry::file("../a", &data),
            TestEntry::file("../b", &data),
            // Too large to be held, so its head is read before the visitor
            // skips it.
            TestEntry::file("../c", &[0; MAX_LINK_TARGET as usize + 1]),
        ]);
        let err = extract_err(&Sandbox::new(), &zip);
        assert!(err.contains("zip entries decompress to more than"), "{err}");
    }

    #[test]
    fn small_entries_held_in_memory_are_bounded() {
        let data = [0; MAX_LINK_TARGET as usize];
        let entries: Vec<_> = (0..MAX_HELD / data.len() + 1)
            .map(|n| TestEntry::file(&n.to_string(), &data))
            .collect();

        let sb = Sandbox::new();
        assert!(sb.extract(&entries).is_err());
        sb.assert_out_is_empty();

        // Under the limit, with what each entry takes besides, is fine.
        let files = sb
            .extract(&entries[..MAX_HELD / (data.len() + 256)])
            .unwrap();
        assert_eq!(read(&files, "0"), data);
    }

    #[test]
    fn errors_of_the_fs_and_the_download_are_kept() {
        use binstalk_types::errors::FrameExt;

        use crate::download::UnpackLimitExceeded;

        let zip = build_zip(&[TestEntry::file("big", &[0; 100_000])]);

        let sb = Sandbox::new();
        let dir = ExtractDir::new(&sb.out(), UnpackLimit::new(50_000));
        let err = extract_to(&zip, dir).unwrap_err();
        assert!(err.contains::<UnpackLimitExceeded>(), "{err:?}");

        // The download fails halfway through the file.
        let chunks = [
            Ok(bytes::Bytes::copy_from_slice(&zip[..50_000])),
            Err(binstalk_types::errors::Exn::new(message!("connection reset")).into()),
        ];
        let err =
            extract_stream_to(futures_util::stream::iter(chunks), MemFs::default()).unwrap_err();
        assert!(
            err.display_chain().to_string().contains("connection reset"),
            "{err:?}"
        );
    }

    /// Write the entries of [`extracts_archives_of_another_writer`] with
    /// the `zip` crate, seeking back to fill in each local file header, or
    /// as a stream with data descriptors. It stores symlinks, so a stream
    /// leaves them out: stored entries with a data descriptor are rejected.
    fn write_with_zip_crate(
        method: zip::CompressionMethod,
        zip64: bool,
        stream: bool,
        big: &[u8],
    ) -> zip::result::ZipResult<Vec<u8>> {
        use std::io::{Cursor, Write};
        use zip::{ZipWriter, write::SimpleFileOptions};

        fn write<W: Write + io::Seek>(
            mut zip: ZipWriter<W>,
            options: SimpleFileOptions,
            big: &[u8],
            symlink: bool,
        ) -> zip::result::ZipResult<W> {
            zip.add_directory("pkg/bin", options)?;
            zip.start_file("pkg/bin/tool-1.0", options.unix_permissions(0o755))?;
            zip.write_all(big)?;
            zip.start_file("pkg/README", options)?;
            zip.write_all(b"small enough to be held until the central directory")?;
            if symlink {
                zip.add_symlink("pkg/bin/tool", "tool-1.0", options)?;
            }
            zip.finish()
        }

        let options = SimpleFileOptions::default()
            .compression_method(method)
            .large_file(zip64);
        Ok(if stream {
            write(ZipWriter::new_stream(Vec::new()), options, big, false)?.into_inner()
        } else {
            write(ZipWriter::new(Cursor::new(Vec::new())), options, big, true)?.into_inner()
        })
    }

    #[test]
    fn extracts_archives_of_another_writer() {
        use zip::CompressionMethod::*;

        // Not compressible (xorshift), so that it is large in the archive too.
        let mut x = 1u32;
        let big: Vec<u8> = (0..300_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        for method in [Stored, Deflated, Bzip2, Zstd, Xz] {
            for zip64 in [false, true] {
                for stream in [false, true] {
                    let case = format!("{method:?}, zip64: {zip64}, stream: {stream}");
                    let zip = write_with_zip_crate(method, zip64, stream, &big).unwrap();
                    let sb = Sandbox::new();
                    let files = sb.extract_raw(&zip);
                    if method == Stored && stream {
                        // Only the central directory says where stored
                        // content with a data descriptor ends.
                        assert!(files.is_err(), "{case}");
                        sb.assert_out_is_empty();
                        continue;
                    }
                    let files = files.unwrap_or_else(|err| panic!("{case}: {err:?}"));

                    assert_eq!(read(&files, "pkg/bin/tool-1.0"), big, "{case}");
                    if !stream {
                        // A symlink to it, not a copy.
                        let file = |name| files.stored_file(Path::new(name)).unwrap();
                        assert!(
                            std::sync::Arc::ptr_eq(file("pkg/bin/tool"), file("pkg/bin/tool-1.0")),
                            "{case}"
                        );
                    }
                    assert_eq!(
                        read(&files, "pkg/README"),
                        b"small enough to be held until the central directory",
                        "{case}"
                    );
                    sb.assert_root_contains_only(&["out"]);
                }
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_target_is_supported() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

        let target = [0xff, b'x'];
        let zip = build_zip(&[TestEntry::symlink("l", target)]);

        let mem = extract_to(&zip, MemFs::default()).unwrap();

        assert_eq!(
            mem.0[Path::new("l")],
            Node::Symlink(OsStr::from_bytes(&target).into())
        );
    }
}
