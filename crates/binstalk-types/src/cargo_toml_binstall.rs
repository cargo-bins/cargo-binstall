//! The format of the `[package.metadata.binstall]` manifest.
//!
//! This manifest defines how a particular binary crate may be installed by Binstall.

use std::{borrow::Cow, collections::BTreeMap, fmt};

use cargo_platform::{Cfg, CfgExpr, Platform};
use compact_str::CompactString;
use indexmap::{IndexMap, IndexSet};
use semver::{Comparator, Op, Version};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, Visitor},
};
use strum_macros::{EnumCount, VariantArray};

use crate::{errors::Message, message};

mod package_formats;
mod target_triple;

#[doc(inline)]
pub use package_formats::*;
#[doc(inline)]
pub use target_triple::*;

/// `binstall` metadata container
///
/// Required to nest metadata under `package.metadata.binstall`
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Meta {
    pub binstall: Option<PkgMeta>,
}

/// Strategies to use for binary discovery
#[derive(
    Debug,
    Copy,
    Clone,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    EnumCount,
    VariantArray,
    Deserialize,
    Serialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum Strategy {
    /// Attempt to download official pre-built artifacts using
    /// information provided in `Cargo.toml`.
    CrateMetaData,
    /// Query third-party QuickInstall for the crates.
    QuickInstall,
    /// Build the crates from source using `cargo-build`.
    Compile,
}

impl Strategy {
    pub const fn to_str(self) -> &'static str {
        match self {
            Strategy::CrateMetaData => "crate-meta-data",
            Strategy::QuickInstall => "quick-install",
            Strategy::Compile => "compile",
        }
    }
}

/// Metadata for binary installation use.
///
/// Exposed via `[package.metadata]` in `Cargo.toml`
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct PkgMeta {
    /// URL template for package downloads
    pub pkg_url: Option<String>,

    /// Format for package downloads
    pub pkg_fmt: Option<PkgFmt>,

    /// Path template for binary files in packages
    ///
    /// Renders to the path of the binary in the package, or to the dir
    /// holding it, in which case `{ bin }{ binary-ext }` is appended.
    pub bin_dir: Option<String>,

    /// Package signing configuration
    pub signing: Option<PkgSigning>,

    /// Strategies to disable
    pub disabled_strategies: Option<Box<[Strategy]>>,

    /// Per-binary configuration, keyed by binary name.
    ///
    /// Exposed via `[package.metadata.binstall.binary.NAME]` in `Cargo.toml`.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub binary: BTreeMap<CompactString, BinaryMeta>,

    /// Target specific overrides
    pub overrides: PkgOverrides,
}

impl PkgMeta {
    /// Merge configuration overrides into object
    pub fn merge(&mut self, pkg_override: &PkgOverride) {
        if let Some(o) = &pkg_override.pkg_url {
            self.pkg_url = Some(o.clone());
        }
        if let Some(o) = &pkg_override.pkg_fmt {
            self.pkg_fmt = Some(*o);
        }
        if let Some(o) = &pkg_override.bin_dir {
            self.bin_dir = Some(o.clone());
        }
        for (name, bin_meta) in &pkg_override.binary {
            self.binary.insert(name.clone(), bin_meta.clone());
        }
    }

    /// Merge configuration overrides into object
    ///
    ///  * `pkg_overrides` - ordered in preference
    pub fn merge_overrides<'a, It>(&self, pkg_overrides: It) -> Self
    where
        It: IntoIterator<Item = &'a PkgOverride> + Clone,
    {
        let ignore_disabled_strategies = pkg_overrides
            .clone()
            .into_iter()
            .any(|pkg_override| pkg_override.ignore_disabled_strategies);

        Self {
            pkg_url: pkg_overrides
                .clone()
                .into_iter()
                .find_map(|pkg_override| pkg_override.pkg_url.clone())
                .or_else(|| self.pkg_url.clone()),

            pkg_fmt: pkg_overrides
                .clone()
                .into_iter()
                .find_map(|pkg_override| pkg_override.pkg_fmt)
                .or(self.pkg_fmt),

            bin_dir: pkg_overrides
                .clone()
                .into_iter()
                .find_map(|pkg_override| pkg_override.bin_dir.clone())
                .or_else(|| self.bin_dir.clone()),

            signing: pkg_overrides
                .clone()
                .into_iter()
                .find_map(|pkg_override| pkg_override.signing.clone())
                .or_else(|| self.signing.clone()),

            binary: {
                // Like the fields above, the first override (the most
                // preferred one) to set a binary's entry wins, and the
                // manifest's own entry is the fallback.
                let mut binary = BTreeMap::new();
                for (name, bin_meta) in pkg_overrides
                    .clone()
                    .into_iter()
                    .flat_map(|pkg_override| &pkg_override.binary)
                    .chain(&self.binary)
                {
                    binary
                        .entry(name.clone())
                        .or_insert_with(|| bin_meta.clone());
                }
                binary
            },

            disabled_strategies: if ignore_disabled_strategies {
                None
            } else {
                let mut disabled_strategies = pkg_overrides
                    .into_iter()
                    .filter_map(|pkg_override| pkg_override.disabled_strategies.as_deref())
                    .flatten()
                    .chain(self.disabled_strategies.as_deref().into_iter().flatten())
                    .copied()
                    .collect::<Vec<Strategy>>();

                disabled_strategies.sort_unstable();
                disabled_strategies.dedup();

                Some(disabled_strategies.into_boxed_slice())
            },

            overrides: Default::default(),
        }
    }
}

/// A target-specific override for binary installation.
///
/// Exposed via `[package.metadata.overrides.TARGET]` in `Cargo.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct PkgOverride {
    /// URL template override for package downloads
    pub pkg_url: Option<String>,

    /// Format override for package downloads
    pub pkg_fmt: Option<PkgFmt>,

    /// Path template override for binary files in packages
    pub bin_dir: Option<String>,

    /// Strategies to disable
    pub disabled_strategies: Option<Box<[Strategy]>>,

    /// Package signing configuration
    pub signing: Option<PkgSigning>,

    /// Per-binary configuration override, keyed by binary name.
    ///
    /// An entry here replaces the entry for the same binary in
    /// [`PkgMeta::binary`].
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub binary: BTreeMap<CompactString, BinaryMeta>,

    #[serde(skip)]
    pub ignore_disabled_strategies: bool,
}

/// Configuration for one binary of the package.
///
/// Exposed via `[package.metadata.binstall.binary.NAME]` in `Cargo.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", default)]
pub struct BinaryMeta {
    /// Extra names to symlink to the installed binary, in the same dir.
    ///
    /// Only created when symlinks are (i.e. not with `--no-symlinks`), and
    /// recorded like the binary itself so that uninstalling removes them.
    pub aliases: Vec<CompactString>,
}

/// An ordered map of target-specific overrides.
///
/// Exposed via `[package.metadata.overrides]` in `Cargo.toml`.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PkgOverrides(IndexMap<Platform, PkgOverride>);

impl PkgOverrides {
    /// Returns all matching overrides for a target, in order of precedence:
    /// exact name matches first, followed by `cfg(...)` matches
    /// in declaration order.
    pub fn get_matching<'a>(
        &'a self,
        target: &str,
        cfgs: &'a [Cfg],
        binstall_version: &Version,
    ) -> impl Iterator<Item = &'a PkgOverride> + Clone + use<'a> {
        let name = self.0.get(&Platform::Name(target.to_owned()));
        // Cloning a version without pre-release or build metadata doesn't
        // allocate.
        let binstall_version = binstall_version.clone();
        let cfgs = self.0.iter().filter_map(move |(p, o)| match p {
            Platform::Cfg(p) if cfg_matches(p, cfgs, &binstall_version) => Some(o),
            _ => None,
        });
        name.into_iter().chain(cfgs)
    }

    /// The glibc versions that `cfg(binstall_host_glibc_has = "VERSION")`
    /// overrides ask about, each once, in declaration order. Those the
    /// host has for a target go into the `cfgs` passed to
    /// [`Self::get_matching`] for it, as [`host_glibc_has`].
    ///
    /// Errors if one is inside `not(...)`, which Binstall before 1.32
    /// matches whatever the host's glibc.
    pub fn host_glibc_versions(&self) -> Result<Vec<&str>, Message> {
        fn collect<'a>(
            expr: &'a CfgExpr,
            negated: bool,
            versions: &mut IndexSet<&'a str>,
        ) -> Result<(), Message> {
            match expr {
                CfgExpr::Not(e) => collect(e, true, versions),
                CfgExpr::All(e) | CfgExpr::Any(e) => {
                    e.iter().try_for_each(|e| collect(e, negated, versions))
                }
                CfgExpr::Value(Cfg::KeyPair(key, version)) if key.name == HOST_GLIBC_HAS => {
                    if negated {
                        return Err(message!(
                            "`not({HOST_GLIBC_HAS} = \"{version}\")` is not supported"
                        )
                        .with_help(
                            "Binstall before 1.32 matches it whatever the host's glibc: \
                             keep the metadata for older glibc versions as the default",
                        ));
                    }
                    versions.insert(version);
                    Ok(())
                }
                _ => Ok(()),
            }
        }

        let mut versions = IndexSet::new();
        for platform in self.0.keys() {
            if let Platform::Cfg(expr) = platform {
                collect(expr, false, &mut versions)?;
            }
        }
        Ok(versions.into_iter().collect())
    }
}

const HOST_GLIBC_HAS: &str = "binstall_host_glibc_has";

/// `cfg(binstall_host_glibc_has = "VERSION")`: binaries for the target that
/// need `GLIBC_VERSION` from `libc.so.6`, e.g. `2.36` or `ABI_DT_RELR`, run
/// on this host. See [`PkgOverrides::host_glibc_versions`].
pub fn host_glibc_has(version: &str) -> Cfg {
    Cfg::KeyPair(
        cargo_platform::Ident {
            name: HOST_GLIBC_HAS.to_owned(),
            raw: false,
        },
        version.to_owned(),
    )
}

/// [`CfgExpr::matches`], plus `binstall_version_at_least = "X.Y[.Z]"`
/// matching `binstall_version` >= `X.Y[.Z]`.
fn cfg_matches(expr: &CfgExpr, cfgs: &[Cfg], binstall_version: &Version) -> bool {
    let matches = |e: &CfgExpr| cfg_matches(e, cfgs, binstall_version);
    match expr {
        CfgExpr::Not(e) => !matches(e),
        CfgExpr::All(e) => e.iter().all(matches),
        CfgExpr::Any(e) => e.iter().any(matches),
        CfgExpr::Value(Cfg::KeyPair(key, min)) if key.name == "binstall_version_at_least" => {
            // `Comparator` also parses an operator, which `op` would replace.
            min.starts_with(|c: char| c.is_ascii_digit())
                && min.parse().is_ok_and(|min| {
                    Comparator {
                        op: Op::GreaterEq,
                        ..min
                    }
                    .matches(binstall_version)
                })
        }
        e => e.matches(cfgs),
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct BinMeta {
    /// Binary name
    pub name: String,

    /// Binary template (path within package)
    pub path: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct PkgSigning {
    /// Signing algorithm supported by Binstall.
    pub algorithm: SigningAlgorithm,

    /// Signing public key, not used by [`SigningAlgorithm::GithubAttestations`]
    /// and [`SigningAlgorithm::Sigstore`]
    #[serde(default)]
    pub pubkey: Cow<'static, str>,

    /// Signature file override template (url to download)
    #[serde(default)]
    pub file: Option<String>,

    /// Template of the identity the signing certificate must be issued to,
    /// for [`SigningAlgorithm::Sigstore`]: an email address or a URI, such as
    /// a CI workflow's.
    #[serde(default)]
    pub identity: Option<String>,

    /// OIDC issuer that must have issued the signing certificate, for
    /// [`SigningAlgorithm::Sigstore`].
    #[serde(default)]
    pub issuer: Option<String>,

    /// Whether to also check the package's
    /// [GitHub attestations](SigningAlgorithm::GithubAttestations), besides
    /// the signature checked with `algorithm`.
    #[serde(default, skip_serializing_if = "GithubAttestations::is_no")]
    pub github_attestations: GithubAttestations,
}

/// Whether to check a package's GitHub attestations: `false` (the default),
/// `true` to require one, or `"if-present"` to check them if it has any.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum GithubAttestations {
    #[default]
    No,
    IfPresent,
    Required,
    /// Any other string: a value from a newer Binstall, or a typo. Parsed so
    /// that a newer value in a `cfg(binstall_version_at_least)` override
    /// doesn't fail the whole manifest; the package is refused if it is in
    /// effect.
    Unknown,
}

impl GithubAttestations {
    pub fn is_no(&self) -> bool {
        *self == Self::No
    }
}

impl Serialize for GithubAttestations {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::No => serializer.serialize_bool(false),
            Self::IfPresent => serializer.serialize_str("if-present"),
            Self::Required => serializer.serialize_bool(true),
            Self::Unknown => serializer.serialize_str("unknown"),
        }
    }
}

impl<'de> Deserialize<'de> for GithubAttestations {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct GithubAttestationsVisitor;

        impl Visitor<'_> for GithubAttestationsVisitor {
            type Value = GithubAttestations;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str(r#"true, false or "if-present""#)
            }

            fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
                Ok(if v {
                    GithubAttestations::Required
                } else {
                    GithubAttestations::No
                })
            }

            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                Ok(match v {
                    "if-present" => GithubAttestations::IfPresent,
                    _ => GithubAttestations::Unknown,
                })
            }
        }

        deserializer.deserialize_any(GithubAttestationsVisitor)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
#[non_exhaustive]
pub enum SigningAlgorithm {
    /// [minisign](https://jedisct1.github.io/minisign/)
    Minisign,

    /// [GitHub artifact attestations](https://docs.github.com/en/actions/concepts/security/artifact-attestations)
    /// of the release asset, made by the repository hosting the release
    GithubAttestations,

    /// Detached [OpenPGP](https://www.rfc-editor.org/rfc/rfc9580) signatures,
    /// as made by `gpg --detach-sign`
    #[serde(rename = "openpgp", alias = "gpg")]
    OpenPgp,

    /// [Sigstore](https://www.sigstore.dev/) bundles of keyless signatures,
    /// as made by `cosign sign-blob --new-bundle-format --bundle`, or of SLSA
    /// provenance
    Sigstore,

    /// SSH signatures made by `ssh-keygen -Y sign -n file`
    /// ([sshsig](https://github.com/openssh/openssh-portable/blob/master/PROTOCOL.sshsig))
    Ssh,

    /// An algorithm added in a newer Binstall: its signatures are not
    /// verified, and a package that must be signed is refused.
    #[serde(other)]
    Unknown,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use serde_json::json;
    use strum::VariantArray;

    use super::*;

    static V1: Version = Version::new(1, 0, 0);

    #[test]
    fn test_strategy_ser() {
        Strategy::VARIANTS.iter().for_each(|strategy| {
            assert_eq!(
                serde_json::to_string(&strategy).unwrap(),
                format!(r#""{}""#, strategy.to_str())
            )
        });
    }

    #[test]
    fn test_signing_github_attestations() {
        let signing = |extra: serde_json::Value| {
            let mut json = json!({ "algorithm": "minisign", "pubkey": "key" });
            json.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            serde_json::from_value::<PkgSigning>(json).unwrap()
        };
        let plain = signing(json!({}));
        assert_eq!(plain.github_attestations, GithubAttestations::No);
        // Not written out unless set, as before.
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("github-attestations")
        );
        for (value, expected) in [
            (json!(false), GithubAttestations::No),
            (json!(true), GithubAttestations::Required),
            (json!("if-present"), GithubAttestations::IfPresent),
        ] {
            let parsed = signing(json!({ "github-attestations": value })).github_attestations;
            assert_eq!(parsed, expected);
            assert_eq!(serde_json::to_value(parsed).unwrap(), value);
        }
        assert_eq!(
            signing(json!({ "github-attestations": "yes" })).github_attestations,
            GithubAttestations::Unknown
        );
        let err = serde_json::from_value::<PkgSigning>(json!({
            "algorithm": "minisign",
            "github-attestations": 1,
        }))
        .unwrap_err();
        assert!(err.to_string().contains(r#"true, false or "if-present""#));
    }

    #[test]
    fn test_pkg_overrides_parse_target_name() {
        let json = json!({
            "x86_64-unknown-linux-gnu": {
                "pkg-fmt": "tgz",
            },
        });
        let overrides: PkgOverrides = serde_json::from_value(json).unwrap();
        assert!(matches!(overrides, PkgOverrides(map) if !map.is_empty()));
    }

    #[test]
    fn test_pkg_overrides_parse_cfg_expression() {
        let json = json!({
            r#"cfg(target_os = "linux")"#: {
                "pkg-fmt": "tgz",
            },
        });
        let overrides: PkgOverrides = serde_json::from_value(json).unwrap();
        assert!(matches!(overrides, PkgOverrides(map) if !map.is_empty()));
    }

    #[test]
    fn test_pkg_overrides_parse_mixed() {
        let json = json!({
            "x86_64-unknown-linux-gnu": {
                "pkg-fmt": "tar",
            },
            r#"cfg(target_os = "linux")"#: {
                "pkg-fmt": "tgz",
            },
            "cfg(unix)": {
                "bin-dir": "bin",
            },
        });
        let overrides: PkgOverrides = serde_json::from_value(json).unwrap();
        assert!(matches!(overrides, PkgOverrides(map) if !map.is_empty()));
    }

    #[test]
    fn test_pkg_overrides_exact_match_precedence() {
        let json = json!({
            r#"cfg(target_os = "linux")"#: {
                "pkg-fmt": "tgz",
            },
            "x86_64-unknown-linux-gnu": {
                "pkg-fmt": "tar",
            },
        });
        let overrides: PkgOverrides = serde_json::from_value(json).unwrap();

        // `x86_64-unknown-linux-gnu` should match all these.
        let cfgs = vec![
            Cfg::from_str(r#"target_os="linux""#).unwrap(),
            Cfg::from_str(r#"target_arch="x86_64""#).unwrap(),
            Cfg::from_str("unix").unwrap(),
        ];

        let matches: Vec<_> = overrides
            .get_matching("x86_64-unknown-linux-gnu", &cfgs, &V1)
            .collect();

        // The exact match should come first, followed by the `cfg` match.
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].pkg_fmt, Some(PkgFmt::Tar));
        assert_eq!(matches[1].pkg_fmt, Some(PkgFmt::Tgz));
    }

    #[test]
    fn test_pkg_overrides_cfg_match_order() {
        // `serde_json::Map` is backed by a `BTreeMap` by default,
        // so we parse directly from a JSON string instead of using
        // the `json!(...)` macro.
        let json = r#"{
            "cfg(unix)": {
                "pkg-fmt": "tgz"
            },
            "cfg(target_os = \"linux\")": {
                "pkg-fmt": "tar"
            }
        }"#;
        let overrides: PkgOverrides = serde_json::from_str(json).unwrap();

        let cfgs = vec![
            Cfg::from_str(r#"target_os="linux""#).unwrap(),
            Cfg::from_str("unix").unwrap(),
        ];

        let matches: Vec<_> = overrides
            .get_matching("x86_64-unknown-linux-gnu", &cfgs, &V1)
            .collect();

        // `cfg` matches should be returned in declaration order.
        assert_eq!(matches.len(), 2);
        assert_eq!(matches[0].pkg_fmt, Some(PkgFmt::Tgz)); // Unix.
        assert_eq!(matches[1].pkg_fmt, Some(PkgFmt::Tar)); // Linux.
    }

    #[test]
    fn test_pkg_overrides_binstall_host_glibc_has() {
        let overrides: PkgOverrides = serde_json::from_value(json!({
            r#"cfg(all(target_env = "gnu", binstall_host_glibc_has = "ABI_DT_RELR"))"#: { "pkg-fmt": "zip" },
            r#"cfg(any(binstall_host_glibc_has = "2.39", binstall_host_glibc_has = "ABI_DT_RELR"))"#: { "pkg-fmt": "tar" },
            "x86_64-unknown-linux-gnu": { "pkg-fmt": "tgz" },
        }))
        .unwrap();
        assert_eq!(
            overrides.host_glibc_versions().unwrap(),
            ["ABI_DT_RELR", "2.39"]
        );

        let target = "x86_64-unknown-linux-gnu";
        let fmts = |host: &[&str]| {
            let mut cfgs = TargetTriple::from_str(target).unwrap().cfgs();
            cfgs.extend(host.iter().map(|version| host_glibc_has(version)));
            overrides
                .get_matching(target, &cfgs, &V1)
                .map(|o| o.pkg_fmt.unwrap())
                .collect::<Vec<_>>()
        };
        assert_eq!(fmts(&[]), [PkgFmt::Tgz]);
        assert_eq!(fmts(&["2.39"]), [PkgFmt::Tgz, PkgFmt::Tar]);
        assert_eq!(
            fmts(&["ABI_DT_RELR"]),
            [PkgFmt::Tgz, PkgFmt::Zip, PkgFmt::Tar]
        );

        let negated: PkgOverrides = serde_json::from_value(json!({
            r#"cfg(all(target_env = "gnu", not(any(unix, binstall_host_glibc_has = "2.36"))))"#: {},
        }))
        .unwrap();
        assert!(negated.host_glibc_versions().is_err());
    }

    #[test]
    fn test_pkg_overrides_binstall_version_at_least() {
        let overrides: PkgOverrides = serde_json::from_value(json!({
            r#"cfg(binstall_version_at_least = "1.30")"#: { "pkg-fmt": "zip" },
        }))
        .unwrap();

        let matches = |version| {
            overrides
                .get_matching(
                    "x86_64-unknown-linux-gnu",
                    &[],
                    &Version::parse(version).unwrap(),
                )
                .count()
                == 1
        };

        assert!(!matches("1.29.0"));
        assert!(matches("1.30.0"));
        assert!(matches("1.31.2"));
        assert!(matches("2.0.0"));
    }

    #[test]
    fn test_pkg_overrides_binstall_version_at_least_rejects_operators() {
        let overrides: PkgOverrides = serde_json::from_value(json!({
            r#"cfg(binstall_version_at_least = "<2")"#: { "pkg-fmt": "zip" },
            r#"cfg(binstall_version_at_least = "=1.29")"#: { "pkg-fmt": "tar" },
        }))
        .unwrap();

        for version in ["1.29.0", "1.30.0", "2.0.0"] {
            let version = Version::parse(version).unwrap();
            assert_eq!(
                overrides
                    .get_matching("x86_64-unknown-linux-gnu", &[], &version)
                    .count(),
                0
            );
        }
    }

    #[test]
    fn test_pkg_overrides_get_matching_outlives_binstall_version() {
        let overrides = PkgOverrides::default();
        let matching = {
            let version = Version::new(1, 30, 0);
            overrides.get_matching("x86_64-unknown-linux-gnu", &[], &version)
        };
        assert_eq!(matching.count(), 0);
    }

    #[test]
    fn test_binary_aliases_parse_and_override() {
        let base: PkgMeta = serde_json::from_value(json!({
            "binary": {
                "mycrate": { "aliases": ["mcr"] },
                "other": { "aliases": ["oth"] },
            },
        }))
        .unwrap();
        assert_eq!(base.binary["mycrate"].aliases, ["mcr"]);
        assert_eq!(base.binary["other"].aliases, ["oth"]);

        let bin_meta = |aliases: &[&str]| BinaryMeta {
            aliases: aliases.iter().copied().map(CompactString::from).collect(),
        };
        let pkg_override = |name: &str, aliases: &[&str]| PkgOverride {
            binary: BTreeMap::from([(name.into(), bin_meta(aliases))]),
            ..Default::default()
        };

        // An override replaces the entry of the binary it names, and leaves
        // the others alone.
        let win = pkg_override("mycrate", &["mcr", "mycrate-win"]);
        let merged = base.merge_overrides([&win]);
        assert_eq!(merged.binary["mycrate"].aliases, ["mcr", "mycrate-win"]);
        assert_eq!(merged.binary["other"].aliases, ["oth"]);

        // The most preferred override wins.
        let cli = pkg_override("mycrate", &["cli"]);
        let merged = base.merge_overrides([&cli, &win]);
        assert_eq!(merged.binary["mycrate"].aliases, ["cli"]);

        // An empty list removes the aliases.
        let none = pkg_override("other", &[]);
        assert!(
            base.merge_overrides([&none]).binary["other"]
                .aliases
                .is_empty()
        );

        let mut merged = base.clone();
        merged.merge(&cli);
        assert_eq!(merged.binary["mycrate"].aliases, ["cli"]);
        assert_eq!(merged.binary["other"].aliases, ["oth"]);

        // Without an override the base is kept.
        assert_eq!(
            base.merge_overrides([&PkgOverride::default()]).binary,
            base.binary
        );
    }

    #[test]
    fn test_pkg_overrides_no_match() {
        let json = json!({
            r#"cfg(target_os = "windows")"#: {
                "pkg-fmt": "zip",
            },
        });
        let overrides: PkgOverrides = serde_json::from_value(json).unwrap();

        let cfgs = vec![
            Cfg::from_str(r#"target_os="linux""#).unwrap(),
            Cfg::from_str("unix").unwrap(),
        ];

        let matches: Vec<_> = overrides
            .get_matching("x86_64-unknown-linux-gnu", &cfgs, &V1)
            .collect();

        assert!(matches.is_empty());
    }
}
