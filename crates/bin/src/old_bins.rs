//! What to do with the files that a crate installed before it was installed again.

use binstalk_manifests::{crate_info::CrateInfo, crates_manifests::Manifests};
use binstalk_types::fs::{Fs, WriteDir};
use compact_str::CompactString;
use itertools::Itertools;
use tracing::{info, warn};

/// A crate that was just installed.
pub struct Installed {
    pub info: CrateInfo,
    /// See [`ResolutionFetch::all_names`](binstalk::ops::resolve::ResolutionFetch::all_names).
    pub all_names: Vec<CompactString>,
}

/// Remove the files that `crates` installed before, but don't have any more, except those
/// that another crate has too.
///
/// What stays is added to the record of the crate, so that `cargo uninstall` and the next
/// update remove it: those in `all_names`, which just weren't installed this time, files that
/// are linked to one that stays, in either direction, and those that can't be removed.
pub fn remove_old_bins(
    fs: &dyn Fs,
    install_dir: &dyn WriteDir,
    manifests: &Manifests,
    crates: &mut [Installed],
) {
    let path = |bin: &CompactString| install_dir.path().join(bin);
    // On Windows and macOS, and in some dirs on Linux, names that only differ in case are the
    // same file.
    let has = |bins: &[CompactString], bin: &str| bins.iter().any(|b| b.eq_ignore_ascii_case(bin));

    let new_bins = crates
        .iter()
        .flat_map(|krate| krate.info.bins.clone())
        .collect_vec();

    for Installed { info, all_names } in crates {
        let name = &info.name;
        let (old_bins, others): (Vec<_>, Vec<_>) = manifests
            .recorded_bins()
            .partition(|(krate, _)| name == krate);

        let (in_use, old_bins): (Vec<_>, Vec<_>) = old_bins
            .into_iter()
            .flat_map(|(_, bins)| bins)
            // `cargo uninstall` fails if a recorded file doesn't exist.
            .filter(|bin| fs.symlink_metadata(&path(bin)).is_ok())
            .partition(|bin| has(&new_bins, bin) || others.iter().any(|(_, bins)| has(bins, bin)));
        let (kept, gone): (Vec<_>, Vec<_>) = old_bins
            .into_iter()
            .partition(|bin| has(all_names, bin.strip_suffix(".exe").unwrap_or(bin)));

        if !kept.is_empty() {
            warn!(
                "Not updated, as only other binaries of {name} were installed: {}",
                kept.iter().join(", ")
            );
        }
        info.bins.extend(kept.into_iter().cloned());

        // What another crate has too can also be a link to a file of this one.
        let files = info
            .bins
            .iter()
            .chain(in_use)
            .filter_map(|bin| fs.canonicalize(&path(bin)).ok())
            .collect_vec();
        for bin in gone {
            let path = path(bin);
            if fs
                .canonicalize(&path)
                .is_ok_and(|file| files.contains(&file))
            {
                info.bins.push(bin.clone());
                continue;
            }

            info!(
                "Removing {}, which {name} doesn't have any more",
                path.display()
            );
            if let Err(err) = install_dir.remove_file(&path) {
                warn!("Failed to remove {}: {err}", path.display());
                info.bins.push(bin.clone());
            }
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
                ("foo 1.0.0", &["a", "b", "missing"]),
                ("foo 1.1.0", &["c", "other"]),
                ("bar 1.0.0", &["b2"]),
            ],
            &["a", "b", "b2", "c", "other"],
            vec![installed("foo", &["a"], &["a", "missing", "other"])],
            &[&["a", "other"]],
            &["a", "b2", "other"],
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
            &["a", "alias->a", "b"],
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
    fn those_another_crate_has_too_are_left_alone() {
        // `bar` has `moved` now, and `baz` isn't updated.
        for swap in [false, true] {
            let mut crates = vec![
                installed("foo", &["foo"], &["foo"]),
                installed("bar", &["moved"], &["moved"]),
            ];
            let mut recorded: [&[&str]; 2] = [&["foo"], &["moved"]];
            if swap {
                crates.swap(0, 1);
                recorded.swap(0, 1);
            }
            check(
                &[("foo 1.0.0", &["foo", "moved", "z"]), ("baz 1.0.0", &["z"])],
                &["foo", "moved", "z"],
                crates,
                &recorded,
                &["foo", "moved", "z"],
            );
        }
    }

    #[test]
    fn what_a_link_that_another_crate_has_too_leads_to_stays() {
        check(
            &[("foo 1.0.0", &["a", "x"]), ("bar 1.0.0", &["x"])],
            &["a", "b", "x->a"],
            vec![installed("foo", &["b"], &["b"])],
            &[&["b", "a"]],
            &["a", "b", "x"],
        );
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
