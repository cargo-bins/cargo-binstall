//! What to do with the files that a crate installed before it was installed again.

use binstalk_manifests::{
    cargo_crates_v1::package_id, crate_info::CrateInfo, crates_manifests::Manifests,
};
use binstalk_types::{
    bins::is_valid_bin_name,
    fs::{Fs, WriteDir},
};
use compact_str::CompactString;
use itertools::Itertools;
use tracing::{info, warn};

/// A crate that was just installed.
pub struct Installed {
    pub info: CrateInfo,
    /// See [`ResolutionFetch::all_names`](binstalk::ops::resolve::ResolutionFetch::all_names).
    pub all_names: Vec<CompactString>,
}

/// Remove the files that `crates` installed before, but don't have any more.
///
/// These stay, and are added to the crate's record, so that `cargo uninstall` and the next
/// update remove them:
///
/// * Those of the same package, such as with another `--bin`.
/// * Those in `all_names`, which the new version has, but weren't installed this time.
/// * Links to a file that stays, such as an alias only given with `--aliases` back then, and
///   what such a link leads to. An alias that isn't a symlink, as on Windows, is removed.
/// * Those that can't be removed.
///
/// Those that another crate has too are left alone, and so is one whose name only differs in
/// case from a new one, although that is another file on Linux.
pub fn remove_old_bins(
    fs: &dyn Fs,
    install_dir: &dyn WriteDir,
    manifests: &Manifests,
    crates: &mut [Installed],
) {
    let path = |bin: &CompactString| install_dir.path().join(bin);
    // Names that only differ in case are the same file on most file systems of Windows and
    // macOS, and in some dirs on Linux.
    let has = |bins: &[CompactString], bin: &str| bins.iter().any(|b| b.eq_ignore_ascii_case(bin));

    // What the other crates have, and what was just installed, which isn't recorded yet.
    let mut in_use = manifests
        .recorded_bins()
        .filter(|(name, ..)| !crates.iter().any(|krate| krate.info.name == name))
        .flat_map(|(.., bins)| bins)
        .chain(crates.iter().flat_map(|krate| &krate.info.bins))
        .cloned()
        .collect_vec();

    // First what stays for all crates, as they may have the same files.
    let mut old_bins = Vec::new();
    for (i, Installed { info, all_names }) in crates.iter_mut().enumerate() {
        let new_id = package_id(info);
        let mut not_updated = Vec::new();

        for (_, id, bins) in manifests
            .recorded_bins()
            .filter(|(name, ..)| info.name == name)
        {
            for bin in bins {
                // `cargo uninstall` fails if a recorded file doesn't exist.
                if has(&in_use, bin)
                    || has(&info.bins, bin)
                    || !is_valid_bin_name(bin)
                    || fs.symlink_metadata(&path(bin)).is_err()
                {
                    continue;
                }

                if id == new_id {
                    info.bins.push(bin.clone());
                } else if has(all_names, bin.strip_suffix(".exe").unwrap_or(bin)) {
                    info.bins.push(bin.clone());
                    not_updated.push(bin);
                } else {
                    old_bins.push((i, bin));
                }
            }
        }

        if !not_updated.is_empty() {
            warn!(
                "These binaries of {} were not updated: {}. `--force` without `--bin` updates \
                 those that the package has",
                info.name,
                not_updated.iter().join(", ")
            );
        }
    }

    if old_bins.is_empty() {
        return;
    }

    in_use.extend(crates.iter().flat_map(|krate| &krate.info.bins).cloned());
    let files_in_use = in_use
        .iter()
        .filter_map(|bin| fs.canonicalize(&path(bin)).ok())
        .collect_vec();
    for (i, bin) in old_bins {
        let info = &mut crates[i].info;
        let path = path(bin);
        // The latter if two of the crates had it.
        if has(&in_use, bin) || fs.symlink_metadata(&path).is_err() {
            continue;
        }

        if fs
            .canonicalize(&path)
            .is_ok_and(|file| files_in_use.contains(&file))
        {
            info.bins.push(bin.clone());
            continue;
        }

        info!(
            "Removing {}, which {} doesn't have any more",
            path.display(),
            info.name
        );
        if let Err(err) = install_dir.remove_file(&path) {
            warn!("Failed to remove {}: {err}", path.display());
            info.bins.push(bin.clone());
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::{fs, os::unix::fs::symlink};

    use binstalk::fs::NativeFs;
    use binstalk_manifests::crate_info::CrateSource;
    use semver::Version;

    use super::*;

    fn installed(name: &str, bins: &[&str], all_names: &[&str]) -> Installed {
        let names = |names: &[&str]| names.iter().copied().map(CompactString::from).collect();
        Installed {
            info: CrateInfo {
                name: name.into(),
                version_req: "*".into(),
                current_version: Version::new(2, 0, 0),
                source: CrateSource::cratesio_registry(),
                target: "x86_64-unknown-linux-gnu".into(),
                bins: names(bins),
                pkg_url_hint: None,
            },
            all_names: names(all_names),
        }
    }

    /// Update `crates` with these `records` of (package id without source, bins), and check
    /// what is recorded of each and which of `files` are left. A file `a->b` is a symlink,
    /// and `a/` is a directory.
    #[track_caller]
    fn check(
        records: &[(&str, &[&str])],
        files: &[&str],
        mut crates: Vec<Installed>,
        recorded: &[&[&str]],
        left: &[&str],
    ) {
        let root = tempfile::TempDir::new().unwrap();
        let root = root.path();
        let records = records.iter().map(|(id, bins)| {
            format!("\"{id} (registry+https://github.com/rust-lang/crates.io-index)\" = {bins:?}\n")
        });
        fs::write(
            root.join(".crates.toml"),
            format!("[v1]\n{}", records.collect::<String>()),
        )
        .unwrap();

        let install_path = root.join("bin");
        fs::create_dir(&install_path).unwrap();
        for file in files {
            match file.split_once("->") {
                Some((link, target)) => symlink(target, install_path.join(link)).unwrap(),
                None if file.ends_with('/') => fs::create_dir(install_path.join(file)).unwrap(),
                None => fs::write(install_path.join(file), file).unwrap(),
            }
        }

        let fs = NativeFs::default();
        let manifests = Manifests::open_exclusive(&fs.write_dir(root)).unwrap();
        remove_old_bins(&fs, &fs.write_dir(&install_path), &manifests, &mut crates);

        let bins = crates.iter().map(|krate| &krate.info.bins).collect_vec();
        assert_eq!(bins, recorded);
        let names = install_path
            .read_dir()
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .sorted()
            .collect_vec();
        assert_eq!(names, left);
    }

    #[test]
    fn those_the_new_version_does_not_have_are_removed() {
        check(
            // Cargo has an entry for each version that some of the bins are of.
            &[
                ("foo 1.0.0", &["a", "b", "missing", "../bin/not-a-name"]),
                ("foo 1.1.0", &["b", "c", "other"]),
                ("bar 1.0.0", &["b2"]),
            ],
            &["a", "b", "b2", "c", "not-a-name", "other"],
            vec![installed("foo", &["a"], &["a", "missing", "other"])],
            &[&["a", "other"]],
            &["a", "b2", "not-a-name", "other"],
        );
    }

    /// Where names can differ only in case, to see that it isn't removed.
    #[cfg(target_os = "linux")]
    #[test]
    fn one_that_can_be_a_new_file_in_another_case_stays() {
        check(
            &[("foo 1.0.0", &["A"])],
            &["A", "a"],
            vec![installed("foo", &["a"], &["a"])],
            &[&["a"]],
            &["A", "a"],
        );
    }

    #[test]
    fn those_of_the_same_package_stay() {
        check(
            &[("foo 2.0.0", &["a", "alias"])],
            &["a", "alias", "b"],
            vec![installed("foo", &["b"], &["a", "b"])],
            &[&["b", "a", "alias"]],
            &["a", "alias", "b"],
        );
    }

    #[test]
    fn links_to_a_file_that_stays_and_what_a_link_leads_to_stay() {
        check(
            &[(
                "foo 1.0.0",
                &["a", "a-v1", "alias", "b", "b-v1", "gone", "gone-alias"],
            )],
            &[
                "a->a-v2",
                "a-v2",
                "a-v1",
                "alias->a",
                "b->b-v1",
                "b-v1",
                "gone",
                "gone-alias->gone",
            ],
            vec![installed("foo", &["a", "a-v2"], &["a", "b"])],
            &[&["a", "a-v2", "b", "alias", "b-v1"]],
            &["a", "a-v2", "alias", "b", "b-v1"],
        );
    }

    #[test]
    fn those_another_crate_has_too_stay() {
        // `bar` still has `x`, but didn't install it. Neither has `y`. `baz` isn't updated.
        for swap in [false, true] {
            let mut crates = vec![
                installed("foo", &["foo"], &["foo"]),
                installed("bar", &["bar"], &["bar", "x"]),
            ];
            let mut recorded: [&[&str]; 2] = [&["foo"], &["bar", "x"]];
            if swap {
                crates.swap(0, 1);
                recorded.swap(0, 1);
            }
            check(
                &[
                    ("foo 1.0.0", &["foo", "x", "y", "z"]),
                    ("bar 1.0.0", &["bar", "x", "y"]),
                    ("baz 1.0.0", &["z"]),
                ],
                &["foo", "bar", "x", "y", "z"],
                crates,
                &recorded,
                &["bar", "foo", "x", "z"],
            );
        }
    }

    #[test]
    fn one_that_can_not_be_removed_stays_recorded() {
        check(
            &[("foo 1.0.0", &["dir"])],
            &["a", "dir/"],
            vec![installed("foo", &["a"], &["a"])],
            &[&["a", "dir"]],
            &["a", "dir"],
        );
    }
}
