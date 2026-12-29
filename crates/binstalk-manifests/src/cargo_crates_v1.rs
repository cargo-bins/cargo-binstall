//! Cargo's `.crates.toml` manifest.
//!
//! This manifest is used by Cargo to record which crates were installed by `cargo-install` and by
//! other Cargo (first and third party) tooling to act upon these crates (e.g. upgrade them, list
//! them, etc).
//!
//! Binstall writes to this manifest when installing a crate, for interoperability with the Cargo
//! ecosystem.

use std::{
    borrow::Cow,
    collections::{BTreeMap, HashSet},
    fs::File,
    io,
    str::FromStr,
};

use binstalk_types::errors::Result;
use compact_str::CompactString;
use semver::Version;
use serde::{Deserialize, Serialize};

use super::{crate_info::CrateInfo, overwrite::overwrite};

pub mod crate_version_source;
pub use crate_version_source::*;

/// In the cargo root.
pub(crate) const CARGO_CRATES_V1: &str = ".crates.toml";

pub type CratesVersionsMap = BTreeMap<CompactString, Version>;
pub type CratesDetailsMap = BTreeMap<CompactString, (Version, Source<'static>, Vec<CompactString>)>;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct CratesToml<'a> {
    #[serde(with = "tuple_vec_map")]
    v1: Vec<(Box<str>, Cow<'a, [CompactString]>)>,
}

impl<'v1> CratesToml<'v1> {
    pub fn load_from_reader<R: io::Read>(mut reader: R) -> Result<Self> {
        fn inner(reader: &mut dyn io::Read) -> Result<CratesToml<'static>> {
            let mut vec = Vec::new();
            reader.read_to_end(&mut vec)?;

            if vec.is_empty() {
                Ok(CratesToml::default())
            } else {
                Ok(toml::from_slice(&vec)?)
            }
        }

        inner(&mut reader)
    }

    pub fn remove(&mut self, name: &str) {
        self.remove_all(&[name]);
    }

    /// * `sorted_names` - must be sorted
    pub fn remove_all(&mut self, sorted_names: &[&str]) {
        self.v1.retain(|(s, _bin)| {
            s.split_once(' ')
                .map(|(crate_name, _rest)| sorted_names.binary_search(&crate_name).is_err())
                .unwrap_or_default()
        });
    }

    pub fn write_to_writer<W: io::Write>(&self, mut writer: W) -> Result<()> {
        fn inner(this: &CratesToml<'_>, writer: &mut dyn io::Write) -> Result<()> {
            let data = toml::to_string_pretty(&this)?;
            writer.write_all(data.as_bytes())?;
            Ok(())
        }

        inner(self, &mut writer)
    }

    pub fn write_to_file(&self, file: &mut File) -> Result<()> {
        Ok(overwrite(file, toml::to_string_pretty(self)?.as_bytes())?)
    }

    pub fn add_crate(&mut self, metadata: &'v1 CrateInfo) {
        self.v1
            .push((package_id(metadata).into(), Cow::Borrowed(&metadata.bins)));
    }

    /// No two of `crates` can have the same bin.
    pub fn append_to_file(file: &mut File, crates: &[CrateInfo]) -> Result<()> {
        Self::append_to_file_and_get(file, crates).map(drop)
    }

    /// Same as [`CratesToml::append_to_file`], but returns the manifest as
    /// written, so that `.crates2.json` can be synchronised with it.
    pub(crate) fn append_to_file_and_get<'a>(
        file: &mut File,
        crates: &'a [CrateInfo],
    ) -> Result<CratesToml<'a>> {
        let mut c1 = CratesToml::load_from_reader(&mut *file)?;

        c1.remove_all(&{
            let mut crate_names: Vec<_> = crates
                .iter()
                .map(|metadata| metadata.name.as_str())
                .collect();
            crate_names.sort_unstable();
            crate_names
        });

        c1.v1.reserve_exact(crates.len());

        // As cargo does: a file is only of the crate that installed it last.
        let new_bins: HashSet<_> = crates.iter().flat_map(|metadata| &metadata.bins).collect();
        c1.v1.retain_mut(|(_, bins)| {
            bins.to_mut().retain(|bin| !new_bins.contains(bin));
            !bins.is_empty()
        });
        for metadata in crates.iter().filter(|metadata| !metadata.bins.is_empty()) {
            c1.add_crate(metadata);
        }

        c1.write_to_file(file)?;

        Ok(c1)
    }

    /// Iterate over the package ids (`"{name} {version} ({source})"`) and
    /// the binaries installed by each of them.
    pub(crate) fn entries(&self) -> impl Iterator<Item = (&str, &[CompactString])> {
        self.v1.iter().map(|(id, bins)| (&**id, &**bins))
    }

    /// Return both crate name -> version and crate name -> (version, source, bins).
    pub fn collect_into_crates_details(self) -> Result<(CratesVersionsMap, CratesDetailsMap)> {
        let mut versions = BTreeMap::new();
        let mut details = BTreeMap::new();

        for (s, bins) in self.v1 {
            let cvs = CrateVersionSource::from_str(&s)?;
            versions.insert(cvs.name.clone(), cvs.version.clone());
            details.insert(cvs.name, (cvs.version, cvs.source, bins.into_owned()));
        }

        Ok((versions, details))
    }

    /// Return BTreeMap with crate name as key and its corresponding version
    /// as value.
    pub fn collect_into_crates_versions(self) -> Result<BTreeMap<CompactString, Version>> {
        self.collect_into_crates_details()
            .map(|(versions, _details)| versions)
    }
}

/// The key cargo uses for a package in both `.crates.toml` and
/// `.crates2.json`, i.e. its serialised `PackageId`.
pub(crate) fn package_id(metadata: &CrateInfo) -> String {
    let name = &metadata.name;
    let version = &metadata.current_version;
    let source = Source::from(&metadata.source);

    format!("{name} {version} ({source})")
}

#[cfg(test)]
mod tests {
    use std::io::Seek;

    use super::*;
    use crate::crate_info::CrateSource;

    use detect_targets::TARGET;
    use semver::Version;

    #[test]
    fn test_empty() {
        let mut file = tempfile::tempfile().unwrap();

        CratesToml::append_to_file(
            &mut file,
            &[CrateInfo {
                name: "cargo-binstall".into(),
                version_req: "*".into(),
                current_version: Version::new(0, 11, 1),
                source: CrateSource::cratesio_registry(),
                target: TARGET.into(),
                bins: vec!["cargo-binstall".into()],
                pkg_url_hint: None,
            }],
        )
        .unwrap();

        file.rewind().unwrap();
        let crates = CratesToml::load_from_reader(&file)
            .unwrap()
            .collect_into_crates_versions()
            .unwrap();

        assert_eq!(crates.len(), 1);

        assert_eq!(
            crates.get("cargo-binstall").unwrap(),
            &Version::new(0, 11, 1)
        );

        // Update
        file.rewind().unwrap();
        CratesToml::append_to_file(
            &mut file,
            &[CrateInfo {
                name: "cargo-binstall".into(),
                version_req: "*".into(),
                current_version: Version::new(0, 12, 0),
                source: CrateSource::cratesio_registry(),
                target: TARGET.into(),
                bins: vec!["cargo-binstall".into()],
                pkg_url_hint: None,
            }],
        )
        .unwrap();

        file.rewind().unwrap();
        let crates = CratesToml::load_from_reader(&file)
            .unwrap()
            .collect_into_crates_versions()
            .unwrap();

        assert_eq!(crates.len(), 1);

        assert_eq!(
            crates.get("cargo-binstall").unwrap(),
            &Version::new(0, 12, 0)
        );
    }

    #[test]
    fn a_file_is_only_of_the_crate_that_installed_it_last() {
        let install = |name: &str, bins: &[&str]| CrateInfo {
            name: name.into(),
            version_req: "*".into(),
            current_version: Version::new(1, 0, 0),
            source: CrateSource::cratesio_registry(),
            target: TARGET.into(),
            bins: bins.iter().copied().map(CompactString::from).collect(),
            pkg_url_hint: None,
        };
        let mut file = tempfile::tempfile().unwrap();
        let recorded = |file: &mut File| {
            file.rewind().unwrap();
            let crates = CratesToml::load_from_reader(file).unwrap();
            crates
                .entries()
                .map(|(id, bins)| format!("{} {}", id.split_once(' ').unwrap().0, bins.join(" ")))
                .collect::<Vec<_>>()
        };

        CratesToml::append_to_file(&mut file, &[install("foo", &["a", "b"])]).unwrap();
        file.rewind().unwrap();
        CratesToml::append_to_file(&mut file, &[install("bar", &["b"]), install("baz", &["c"])])
            .unwrap();
        assert_eq!(recorded(&mut file), ["foo a", "bar b", "baz c"]);

        file.rewind().unwrap();
        CratesToml::append_to_file(&mut file, &[install("bar", &["a"])]).unwrap();
        assert_eq!(recorded(&mut file), ["baz c", "bar a"]);
    }

    #[test]
    fn test_empty_file() {
        assert!(CratesToml::load_from_reader(&[][..]).unwrap().v1.is_empty());
    }

    #[test]
    fn test_loading() {
        let raw_data = br#"
[v1]
"alacritty 0.10.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["alacritty"]
"cargo-audit 0.17.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-audit"]
"cargo-binstall 0.10.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-binstall"]
"cargo-criterion 1.1.0 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-criterion"]
"cargo-edit 0.10.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-add", "cargo-rm", "cargo-set-version", "cargo-upgrade"]
"cargo-expand 1.0.27 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-expand"]
"cargo-geiger 0.11.3 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-geiger"]
"cargo-hack 0.5.15 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-hack"]
"cargo-nextest 0.9.26 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-nextest"]
"cargo-supply-chain 0.3.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-supply-chain"]
"cargo-tarpaulin 0.20.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-tarpaulin"]
"cargo-update 8.1.4 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-install-update", "cargo-install-update-config"]
"cargo-watch 8.1.2 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-watch"]
"cargo-with 0.3.2 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-with"]
"cross 0.2.4 (registry+https://github.com/rust-lang/crates.io-index)" = ["cross", "cross-util"]
"irust 1.63.3 (registry+https://github.com/rust-lang/crates.io-index)" = ["irust"]
"tokei 12.1.2 (registry+https://github.com/rust-lang/crates.io-index)" = ["tokei"]
"xargo 0.3.26 (registry+https://github.com/rust-lang/crates.io-index)" = ["xargo", "xargo-check"]
        "#;

        CratesToml::load_from_reader(raw_data.as_slice()).unwrap();
    }

    #[test]
    fn test_loading_sparse_source() {
        let raw_data = br#"
[v1]
"cargo-watch 8.5.3 (sparse+https://rsproxy.cn/index/)" = ["cargo-watch"]
"cargo-edit 0.10.1 (registry+https://github.com/rust-lang/crates.io-index)" = ["cargo-add"]
        "#;

        let (versions, details) = CratesToml::load_from_reader(raw_data.as_slice())
            .unwrap()
            .collect_into_crates_details()
            .unwrap();

        assert_eq!(versions.len(), 2);
        assert_eq!(versions.get("cargo-watch").unwrap(), &Version::new(8, 5, 3));

        let (_, source, bins) = details.get("cargo-watch").unwrap();
        assert!(matches!(source, Source::Sparse(_)));
        assert_eq!(source.to_string(), "sparse+https://rsproxy.cn/index/");
        assert_eq!(bins, &["cargo-watch"]);
    }
}
