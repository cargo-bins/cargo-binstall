use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Seek,
    mem,
    path::Path,
};

use binstalk_types::errors::{Exn, Result, ResultExt};
use fs_lock::FileLock;
use tracing::warn;

use crate::{
    CompactString, Version,
    binstall_crates_v1::{
        Data as BinstallRecord, Records as BinstallCratesV1Records, read_records,
    },
    cargo_crates_v1::{CrateVersionSource, CratesDetailsMap, CratesToml, Source},
    cargo_crates_v2::{CratesV2, CratesV2ParseError},
    crate_info::CrateInfo,
    helpers::{create_if_not_exist, open_if_exists},
};

const BINSTALL_CRATES_V1: &str = "binstall/crates-v1.json";
const CARGO_CRATES_V1: &str = ".crates.toml";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum InstalledMethod {
    Binstall,
    CargoInstall,
    LocalPath,
    Git,
    Drifted {
        binstall_version: Version,
        cargo_version: Version,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InstalledCrateInfo {
    pub name: CompactString,
    pub cargo_version: Version,
    pub binstall_version: Option<Version>,
    pub method: InstalledMethod,
    pub bins: Vec<CompactString>,
}

/// The crates recorded as installed.
///
/// Loading it creates and changes no file, unlike [`Manifests`].
pub struct InstalledCrates {
    details: CratesDetailsMap,
    binstall: BTreeSet<BinstallRecord>,
}

impl InstalledCrates {
    /// A manifest that doesn't exist is read as an empty one.
    pub fn load(cargo_root: &Path) -> Result<Self> {
        // Locked first, and until `.crates.toml` is read, as
        // `Manifests::open_exclusive` does, so that both are from before or
        // after an install, except the first one, which creates them.
        let mut binstall_file = open_if_exists(&cargo_root.join(BINSTALL_CRATES_V1))?;
        let binstall = binstall_file
            .as_mut()
            .map(read_records)
            .transpose()
            .or_raise_simple_msg("failed to parse binstall crates-v1 manifest")?
            .unwrap_or_default();

        let (_, details) = open_if_exists(&cargo_root.join(CARGO_CRATES_V1))?
            .map_or_else(|| Ok(CratesToml::default()), CratesToml::load_from_reader)
            .and_then(CratesToml::collect_into_crates_details)
            .or_raise_simple_msg("failed to parse cargo v1 manifest")?;

        Ok(Self { details, binstall })
    }

    /// `cargo-uninstall` can be called to uninstall crates,
    /// but it only updates .crates.toml.
    ///
    /// So here we will honour .crates.toml only.
    pub fn version(&self, name: &str) -> Option<&Version> {
        self.details.get(name).map(|(version, ..)| version)
    }

    /// The binstall record of an installed crate, if it was installed by
    /// binstall.
    pub fn binstall_record(&self, name: &str) -> Option<&CrateInfo> {
        self.binstall.get(name).map(|record| &record.crate_info)
    }

    pub fn list_crates(&self) -> Vec<InstalledCrateInfo> {
        self.details
            .iter()
            .map(|(name, (cargo_version, source, bins))| {
                let binstall_info = self.binstall_record(name);
                let binstall_version = binstall_info.map(|info| info.current_version.clone());

                let method = match source {
                    Source::Path(_) => InstalledMethod::LocalPath,
                    Source::Git(_) => InstalledMethod::Git,
                    _ => match &binstall_version {
                        None => InstalledMethod::CargoInstall,
                        Some(b_ver) if b_ver == cargo_version => InstalledMethod::Binstall,
                        Some(b_ver) => InstalledMethod::Drifted {
                            binstall_version: b_ver.clone(),
                            cargo_version: cargo_version.clone(),
                        },
                    },
                };

                InstalledCrateInfo {
                    name: name.clone(),
                    cargo_version: cargo_version.clone(),
                    binstall_version,
                    method,
                    bins: bins.clone(),
                }
            })
            .collect()
    }
}

/// A package recorded in `.crates.toml`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedPackage {
    pub name: CompactString,
    pub version: Version,
    /// The file names recorded for it in the install dir.
    pub bins: Vec<CompactString>,
}

/// The packages recorded in `.crates.toml` under `cargo_root`, in its
/// order. A name is there more than once if cargo recorded it in several
/// versions, each with some of its binaries.
///
/// Like [`InstalledCrates::load`], this creates and changes no file.
pub fn recorded_packages(cargo_root: &Path) -> Result<Vec<RecordedPackage>> {
    let v1 = open_if_exists(&cargo_root.join(CARGO_CRATES_V1))?
        .map_or_else(|| Ok(CratesToml::default()), CratesToml::load_from_reader)
        .or_raise_simple_msg("failed to parse cargo v1 manifest")?;
    packages_in(&v1)
}

fn packages_in(v1: &CratesToml<'_>) -> Result<Vec<RecordedPackage>> {
    v1.entries()
        .map(|(id, bins)| {
            let cvs = id
                .parse::<CrateVersionSource>()
                .or_raise_simple_msg("failed to parse cargo v1 manifest")?;
            Ok(RecordedPackage {
                name: cvs.name,
                version: cvs.version,
                bins: bins.to_vec(),
            })
        })
        .collect()
}

/// The manifests, locked to record installed crates in them.
pub struct Manifests {
    binstall: BinstallCratesV1Records,
    cargo_crates_v1: FileLock,
    /// `.crates.toml` as read when it was locked.
    cargo_crates_v1_toml: CratesToml<'static>,
    /// `None` if `.crates2.json` could not be parsed, in which case it is
    /// left alone.
    cargo_crates_v2: Option<(FileLock, CratesV2)>,
    installed_crates: BTreeMap<CompactString, Version>,
}

impl Manifests {
    pub fn open_exclusive(cargo_roots: &Path) -> Result<Self> {
        // Read cargo_binstall_metadata
        let metadata_path = cargo_roots.join(BINSTALL_CRATES_V1);
        fs::create_dir_all(metadata_path.parent().unwrap())?;

        let binstall = BinstallCratesV1Records::load_from_path(&metadata_path)
            .or_raise_simple_msg("failed to parse binstall crates-v1 manifest")?;

        // Read cargo_install_v1_metadata
        let mut cargo_crates_v1 = create_if_not_exist(&cargo_roots.join(CARGO_CRATES_V1))?;

        let cargo_crates_v1_toml = CratesToml::load_from_reader(&mut cargo_crates_v1)
            .or_raise_simple_msg("failed to parse cargo v1 manifest")?;
        let installed_crates = cargo_crates_v1_toml
            .clone()
            .collect_into_crates_versions()
            .or_raise_simple_msg("failed to parse cargo v1 manifest")?;

        // Read cargo_install_v2_metadata.
        //
        // Cargo locks `.crates.toml` first, then `.crates2.json`; take the
        // locks in the same order so neither can deadlock the other.
        let manifest_path = cargo_roots.join(".crates2.json");

        let mut file = create_if_not_exist(&manifest_path)?;

        let cargo_crates_v2 = match CratesV2::load_from_reader(&mut file) {
            Ok(v2) => Some((file, v2)),
            Err(CratesV2ParseError::Io(err)) => return Err(Exn::from(err)),
            Err(err) => {
                warn!(
                    "Failed to parse {}, it will not be updated: {err}",
                    manifest_path.display()
                );
                None
            }
        };

        Ok(Self {
            binstall,
            cargo_crates_v1,
            cargo_crates_v1_toml,
            cargo_crates_v2,
            installed_crates,
        })
    }

    fn rewind_cargo_crates_v1(&mut self) -> Result<()> {
        Ok(self.cargo_crates_v1.rewind()?)
    }

    pub fn prune_stale(mut self) -> Result<Vec<CompactString>> {
        let mut pruned = Vec::new();
        let installed = &self.installed_crates;

        self.binstall.retain(|crate_info| {
            let is_valid = installed.get(&crate_info.name) == Some(&crate_info.current_version);

            if !is_valid {
                pruned.push(crate_info.name.clone());
            }
            is_valid
        });

        if !pruned.is_empty() {
            self.binstall
                .overwrite()
                .or_raise_simple_msg("failed to parse binstall crates-v1 manifest")?;
        }

        Ok(pruned)
    }

    /// The packages recorded in `.crates.toml`, see [`recorded_packages`].
    pub fn recorded_packages(&self) -> Result<Vec<RecordedPackage>> {
        packages_in(&self.cargo_crates_v1_toml)
    }

    /// Forget the crates in `names`: remove them from `.crates.toml`,
    /// `.crates2.json` and binstall's own records.
    ///
    /// This only updates the manifests, removing the installed binaries is
    /// up to the caller.
    pub fn remove(mut self, names: &[&str]) -> Result<()> {
        let mut sorted_names = names.to_vec();
        sorted_names.sort_unstable();

        let mut v1 = mem::take(&mut self.cargo_crates_v1_toml);
        v1.remove_all(&sorted_names);
        self.rewind_cargo_crates_v1()?;
        v1.write_to_file(&mut self.cargo_crates_v1)
            .or_raise_simple_msg("failed to write cargo v1 manifest")?;

        if let Some((file, v2)) = &mut self.cargo_crates_v2 {
            v2.sync_v1(&v1);
            v2.write_to_file(file)
                .or_raise_simple_msg("failed to write cargo v2 manifest")?;
        }

        for name in sorted_names {
            self.binstall.remove(name);
        }
        self.binstall
            .overwrite()
            .or_raise_simple_msg("failed to write binstall crates-v1 manifest")?;

        Ok(())
    }

    pub fn update(mut self, metadata_vec: Vec<CrateInfo>) -> Result<()> {
        self.rewind_cargo_crates_v1()?;

        let v1 = CratesToml::append_to_file_and_get(&mut self.cargo_crates_v1, &metadata_vec)
            .or_raise_simple_msg("failed to parse cargo v1 manifest")?;

        if let Some((file, v2)) = &mut self.cargo_crates_v2 {
            v2.update(&metadata_vec, &v1);
            v2.write_to_file(file)
                .or_raise_simple_msg("failed to write cargo v2 manifest")?;
        }

        // Automatically prune uninstalled and version-drifted records
        let installed = &self.installed_crates;
        self.binstall.retain(|crate_info| {
            installed.get(&crate_info.name) == Some(&crate_info.current_version)
        });

        for metadata in metadata_vec {
            self.binstall.replace(metadata);
        }
        self.binstall
            .overwrite()
            .or_raise_simple_msg("failed to parse binstall crates-v1 manifest")?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binstall_crates_v1::append_to_path;
    use binstalk_types::TempDir;
    use binstalk_types::crate_info::{CrateInfo, CrateSource};
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn test_list_and_prune() {
        let tempdir = TempDir::new().unwrap();
        let cargo_roots = tempdir.path();

        // 1. Write mock .crates.toml
        let crates_toml_path = cargo_roots.join(".crates.toml");
        let toml_data = br#"
[v1]
"cargo-watch 8.5.3 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-watch"]
"sccache 0.18.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["sccache"]
"cargo-update 22.1.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-install-update"]
"my-local 0.1.0 (path+file:///some/local/path)" = ["my-local"]
"my-git 0.2.0 (git+https://github.com/user/repo)" = ["my-git"]
"#;
        File::create(&crates_toml_path)
            .unwrap()
            .write_all(toml_data)
            .unwrap();

        // 2. Write mock binstall crates-v1.json
        let binstall_dir = cargo_roots.join("binstall");
        fs::create_dir_all(&binstall_dir).unwrap();
        let binstall_json_path = binstall_dir.join("crates-v1.json");

        let binstall_data = vec![
            CrateInfo {
                name: "cargo-watch".into(),
                version_req: "8.5.3".into(),
                current_version: Version::new(8, 5, 3),
                source: CrateSource::cratesio_registry(),
                target: "x86_64-unknown-linux-gnu".into(),
                bins: vec!["cargo-watch".into()],
                pkg_url_hint: None,
            },
            // sccache drifted: binstall has 0.17.0, cargo has 0.18.0
            CrateInfo {
                name: "sccache".into(),
                version_req: "0.17.0".into(),
                current_version: Version::new(0, 17, 0),
                source: CrateSource::cratesio_registry(),
                target: "x86_64-unknown-linux-gnu".into(),
                bins: vec!["sccache".into()],
                pkg_url_hint: None,
            },
            // uninstalled-crate: in binstall manifest, but absent from .crates.toml
            CrateInfo {
                name: "uninstalled-crate".into(),
                version_req: "1.0.0".into(),
                current_version: Version::new(1, 0, 0),
                source: CrateSource::cratesio_registry(),
                target: "x86_64-unknown-linux-gnu".into(),
                bins: vec!["uninstalled-crate".into()],
                pkg_url_hint: None,
            },
        ];
        append_to_path(&binstall_json_path, binstall_data).unwrap();

        // Test list_crates
        let installed = InstalledCrates::load(cargo_roots).unwrap();
        assert_eq!(
            installed.version("cargo-watch"),
            Some(&Version::new(8, 5, 3))
        );
        let record = installed.binstall_record("cargo-watch").unwrap();
        assert_eq!(record.version_req, "8.5.3");
        let list = installed.list_crates();
        assert_eq!(list.len(), 5);

        let find = |name: &str| list.iter().find(|c| c.name == name).unwrap();

        let watch = find("cargo-watch");
        assert_eq!(watch.method, InstalledMethod::Binstall);
        assert_eq!(watch.cargo_version, Version::new(8, 5, 3));
        assert_eq!(
            watch.binstall_version.as_ref(),
            Some(&Version::new(8, 5, 3))
        );

        let sccache = find("sccache");
        assert_eq!(
            sccache.method,
            InstalledMethod::Drifted {
                binstall_version: Version::new(0, 17, 0),
                cargo_version: Version::new(0, 18, 0),
            }
        );

        let update = find("cargo-update");
        assert_eq!(update.method, InstalledMethod::CargoInstall);
        assert_eq!(update.binstall_version, None);

        let local = find("my-local");
        assert_eq!(local.method, InstalledMethod::LocalPath);

        let git = find("my-git");
        assert_eq!(git.method, InstalledMethod::Git);

        // Test prune_stale
        let pruned = Manifests::open_exclusive(cargo_roots)
            .unwrap()
            .prune_stale()
            .unwrap();
        assert_eq!(pruned.len(), 2);
        assert!(pruned.iter().any(|c| c == "sccache"));
        assert!(pruned.iter().any(|c| c == "uninstalled-crate"));

        // Verify state after pruning: sccache and uninstalled-crate gone from binstall
        let list_after = InstalledCrates::load(cargo_roots).unwrap().list_crates();

        let sccache_after = list_after.iter().find(|c| c.name == "sccache").unwrap();
        assert_eq!(sccache_after.method, InstalledMethod::CargoInstall);
        assert_eq!(sccache_after.binstall_version, None);

        let watch_after = list_after.iter().find(|c| c.name == "cargo-watch").unwrap();
        assert_eq!(watch_after.method, InstalledMethod::Binstall);

        // Second prune should prune 0 crates
        let pruned_again = Manifests::open_exclusive(cargo_roots)
            .unwrap()
            .prune_stale()
            .unwrap();
        assert!(pruned_again.is_empty());
    }

    #[test]
    fn loading_installed_crates_creates_nothing() {
        let tempdir = TempDir::new().unwrap();
        let cargo_root = tempdir.path().join("root");

        for _ in 0..2 {
            let installed = InstalledCrates::load(&cargo_root).unwrap();
            assert_eq!(installed.version("cargo-watch"), None);
            assert!(installed.binstall_record("cargo-watch").is_none());
            assert!(cargo_root.read_dir().is_err() || cargo_root.read_dir().unwrap().count() == 0);
            // Once without a root, and once with an empty one.
            fs::create_dir_all(&cargo_root).unwrap();
        }
    }

    #[test]
    fn recorded_packages_lists_every_version() {
        let tempdir = TempDir::new().unwrap();
        let cargo_root = tempdir.path().join("root");

        // Nothing is created for a missing root.
        assert_eq!(recorded_packages(&cargo_root).unwrap(), []);
        assert!(!cargo_root.exists());

        fs::create_dir(&cargo_root).unwrap();
        fs::write(
            cargo_root.join(".crates.toml"),
            br#"[v1]
"foo 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["a"]
"foo 2.0.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["b"]
"bar 0.1.0 (path+file:///bar)" = ["bar", "baz"]
"#,
        )
        .unwrap();

        let package = |name: &str, version, bins: &[&str]| RecordedPackage {
            name: name.into(),
            version,
            bins: bins.iter().map(|&bin| bin.into()).collect(),
        };
        let expected = [
            package("foo", Version::new(1, 0, 0), &["a"]),
            package("foo", Version::new(2, 0, 0), &["b"]),
            package("bar", Version::new(0, 1, 0), &["bar", "baz"]),
        ];
        assert_eq!(recorded_packages(&cargo_root).unwrap(), expected);
        assert_eq!(
            Manifests::open_exclusive(&cargo_root)
                .unwrap()
                .recorded_packages()
                .unwrap(),
            expected
        );
    }

    #[test]
    fn test_remove() {
        let tempdir = TempDir::new().unwrap();
        let cargo_roots = tempdir.path();

        let crate_info = |name: &str| CrateInfo {
            name: name.into(),
            version_req: "*".into(),
            current_version: Version::new(1, 0, 0),
            source: CrateSource::cratesio_registry(),
            target: "x86_64-unknown-linux-gnu".into(),
            bins: vec![name.into()],
            pkg_url_hint: None,
        };

        Manifests::open_exclusive(cargo_roots)
            .unwrap()
            .update(vec![crate_info("a"), crate_info("b"), crate_info("c")])
            .unwrap();

        Manifests::open_exclusive(cargo_roots)
            .unwrap()
            .remove(&["c", "a"])
            .unwrap();

        let manifests = InstalledCrates::load(cargo_roots).unwrap();
        let names: Vec<_> = manifests
            .list_crates()
            .into_iter()
            .map(|info| info.name)
            .collect();
        assert_eq!(names, ["b"]);
        assert!(manifests.binstall_record("a").is_none());
        assert!(manifests.binstall_record("b").is_some());
        assert!(manifests.binstall_record("c").is_none());

        let v2: serde_json::Value =
            serde_json::from_slice(&fs::read(cargo_roots.join(".crates2.json")).unwrap()).unwrap();
        let ids: Vec<_> = v2["installs"].as_object().unwrap().keys().collect();
        assert_eq!(
            ids,
            ["b 1.0.0 (registry+https://github.com/rust-lang/crates.io-index)"]
        );
    }

    #[test]
    fn test_update_auto_prunes_drift() {
        let tempdir = TempDir::new().unwrap();
        let cargo_roots = tempdir.path();

        let crates_toml_path = cargo_roots.join(".crates.toml");
        let toml_data = br#"
[v1]
"sccache 0.18.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["sccache"]
"#;
        File::create(&crates_toml_path)
            .unwrap()
            .write_all(toml_data)
            .unwrap();

        let binstall_dir = cargo_roots.join("binstall");
        fs::create_dir_all(&binstall_dir).unwrap();
        let binstall_json_path = binstall_dir.join("crates-v1.json");

        let binstall_data = vec![CrateInfo {
            name: "sccache".into(),
            version_req: "0.17.0".into(),
            current_version: Version::new(0, 17, 0),
            source: CrateSource::cratesio_registry(),
            target: "x86_64-unknown-linux-gnu".into(),
            bins: vec!["sccache".into()],
            pkg_url_hint: None,
        }];
        append_to_path(&binstall_json_path, binstall_data).unwrap();

        let manifests = Manifests::open_exclusive(cargo_roots).unwrap();
        let new_crate = CrateInfo {
            name: "new-tool".into(),
            version_req: "1.0.0".into(),
            current_version: Version::new(1, 0, 0),
            source: CrateSource::cratesio_registry(),
            target: "x86_64-unknown-linux-gnu".into(),
            bins: vec!["new-tool".into()],
            pkg_url_hint: None,
        };
        manifests.update(vec![new_crate]).unwrap();

        let records =
            crate::binstall_crates_v1::Records::load_from_path(&binstall_json_path).unwrap();
        assert_eq!(records.len(), 1);
        assert!(records.get("new-tool").is_some());
        assert!(records.get("sccache").is_none());
    }
}
