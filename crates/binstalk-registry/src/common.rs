use std::{borrow::Cow, sync::Arc};

use base16::{decode as decode_base16, encode_lower as encode_base16};
use binstalk_types::{
    SecretString,
    cargo_toml_binstall::{Meta, PkgFmt},
    downloader::{BoxFuture, Bytes, DataVerifier, Download, Remote, Url, parse_url},
    errors::{Exn, OptionExt, Result, ResultExt, bail},
    fetcher::BinInfo,
    message, redact_url,
    registry::{CrateManifest, FoundCrate, Registry},
};
use cargo_toml_workspace::cargo_toml::Manifest;
use compact_str::{CompactString, format_compact};
use jiff::Timestamp;
use leon::{Template, Values};
use semver::{Version, VersionReq};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Deserializer as JsonDeserializer;
use sha2::{Digest, Sha256};
use tracing::{debug, info, instrument};

#[cfg(feature = "git")]
use crate::git_registry::LazyGitIndex;
use crate::{
    RegistryBuilder, auth_required, not_found,
    publish_age::{is_too_new, publish_cutoff},
    sparse_registry::SparseIndex,
    visitor::ManifestVisitor,
};

#[derive(Clone, Debug, Deserialize)]
pub(super) struct RegistryConfig {
    pub(super) dl: CompactString,
    #[serde(rename = "auth-required", default)]
    pub(super) auth_required: bool,
}

struct Sha256Digest(Sha256);

impl DataVerifier for Sha256Digest {
    fn update(&mut self, data: &Bytes) {
        self.0.update(data);
    }
}

#[instrument(
    skip(client, crate_url),
    fields(
        crate_url = format_args!("{}", redact_url(crate_url.as_str())),
    ),
)]
async fn parse_manifest(
    client: &dyn Remote,
    crate_name: &str,
    crate_url: Url,
    MatchedVersion { version, cksum, .. }: MatchedVersion,
    token: Option<&SecretString>,
) -> Result<CrateManifest> {
    debug!(
        "Fetching crate from: {} and extracting Cargo.toml from it",
        redact_url(crate_url.as_str())
    );

    let mut manifest_visitor = ManifestVisitor::new(format!("{crate_name}-{version}").into());

    let checksum = decode_base16(cksum.as_bytes())
        .or_raise_simple_msg("Failed to parse checksum encoded in hex")?;
    let mut digest = Sha256Digest(Sha256::new());

    get(client, crate_url, token)
        .await?
        .visit(PkgFmt::Tgz, &mut manifest_visitor, Some(&mut digest))
        .await
        .or_raise_simple_msg("Failed to download crate")?;

    let actual = digest.0.finalize();
    if actual[..] != checksum[..] {
        bail!(message!(
            "Expected checksum `{}`, actual checksum `{}`",
            encode_base16(&checksum),
            encode_base16(&actual)
        ))
    } else {
        manifest_visitor.load_manifest()
    }
}

pub(super) fn to_crate_manifest(mut manifest: Manifest<Meta>) -> Result<CrateManifest> {
    let Some(package) = &mut manifest.package else {
        bail!(message!("Cargo.toml does not have section \"Package\""));
    };
    Ok(CrateManifest {
        version: package.version().clone(),
        repository: package.repository().map(Into::into),
        meta: package
            .metadata
            .take()
            .and_then(|meta| meta.binstall)
            .unwrap_or_default(),
        bins: manifest
            .bin
            .into_iter()
            .filter_map(|bin| {
                Some(BinInfo {
                    name: bin.name?.into(),
                    required_features: bin.required_features.into_iter().map(Into::into).collect(),
                })
            })
            .collect(),
        dir: None,
    })
}

/// Whether `version` of the crate `name` is the one `installed`, which is logged.
pub(super) fn is_installed(name: &str, version: &Version, installed: Option<&Version>) -> bool {
    let is_installed = installed == Some(version);
    if is_installed {
        info!("{name} v{version} is already installed, use --force to override");
    }
    is_installed
}

impl RegistryBuilder {
    /// The token to send, if the registry needs one.
    pub(super) fn token(&self, config: &RegistryConfig) -> Result<Option<&SecretString>> {
        if config.auth_required && self.token.is_none() {
            bail!(auth_required(&self.url));
        }
        Ok(self.token.as_ref().filter(|_| config.auth_required))
    }
}

/// A registry with an index, git or sparse.
#[derive(Debug)]
pub(super) struct IndexRegistry {
    pub(super) builder: RegistryBuilder,
    pub(super) client: Arc<dyn Remote>,
    pub(super) index: Index,
}

/// How the index is read, what was read of it is kept.
#[derive(Debug)]
pub(super) enum Index {
    Sparse(SparseIndex),
    #[cfg(feature = "git")]
    Git(LazyGitIndex),
}

impl IndexRegistry {
    #[instrument(
        skip(self, version_req, installed),
        fields(
            registry_url = format_args!("{}", redact_url(self.builder.url.as_str())),
            version_req = format_args!("{version_req}"),
        )
    )]
    async fn find_crate_matched(
        &self,
        name: &str,
        version_req: &VersionReq,
        installed: Option<&Version>,
    ) -> Result<Option<FoundCrate>> {
        let Self {
            builder,
            client,
            index,
        } = self;
        let client = &**client;

        let path = index_path(name)?;
        let (config, index_file) = match index {
            Index::Sparse(index) => index.read(builder, client, &path).await?,
            #[cfg(feature = "git")]
            Index::Git(index) => index.read(builder, client, path).await?,
        };
        let index_file = index_file.ok_or_raise_else(|| not_found(name))?;

        let cutoff = builder
            .min_publish_age
            .and_then(|min_age| publish_cutoff(Timestamp::now(), min_age));
        let matched_version = MatchedVersion::find(&index_file, name, version_req, cutoff)?;
        // It can be large, so don't keep it during the download.
        drop(index_file);
        if is_installed(name, &matched_version.version.parse()?, installed) {
            return Ok(None);
        }

        let crate_url = parse_url(&render_dl_template(&config.dl, name, &matched_version)?)?;
        let token = builder.token(&config)?;

        Ok(Some(FoundCrate {
            pubtime: matched_version.pubtime.clone(),
            source: builder.crate_source(),
            manifest: parse_manifest(client, name, crate_url, matched_version, token).await?,
        }))
    }
}

impl Registry for IndexRegistry {
    fn find_crate<'a>(
        &'a self,
        name: &'a str,
        version_req: &'a VersionReq,
        installed: Option<&'a Version>,
    ) -> BoxFuture<'a, Result<Option<FoundCrate>>> {
        Box::pin(self.find_crate_matched(name, version_req, installed))
    }
}

/// Get `url` of a registry, with `token` if any: as it is, like cargo sends it,
/// neither as `Bearer` nor as `Basic`.
pub(super) async fn get(
    client: &dyn Remote,
    url: Url,
    token: Option<&SecretString>,
) -> Result<Box<dyn Download>> {
    let authorization = token.map(|token| -> (_, &str) { ("Authorization", token) });
    client.get(url, authorization.as_slice()).await
}

pub(super) fn from_json<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).or_raise_simple_msg("Failed to parse http response body as Json")
}

/// The directory of a crate in an index, before it is lowercased.
fn crate_prefix(crate_name: &str) -> Result<CompactString> {
    let mut chars = crate_name.chars();

    Ok(
        match (chars.next(), chars.next(), chars.next(), chars.next()) {
            (None, ..) => bail!(not_found(crate_name)),
            (Some(_), None, ..) => CompactString::const_new("1"),
            (Some(_), Some(_), None, _) => CompactString::const_new("2"),
            (Some(a), Some(_), Some(_), None) => format_compact!("3/{a}"),
            (Some(a), Some(b), Some(c), Some(d)) => format_compact!("{a}{b}/{c}{d}"),
        },
    )
}

/// The path of the file of a crate in an index, separated by `/`.
pub(super) fn index_path(crate_name: &str) -> Result<CompactString> {
    Ok(format_compact!("{}/{crate_name}", crate_prefix(crate_name)?).to_lowercase())
}

fn render_dl_template(
    dl_template: &str,
    crate_name: &str,
    MatchedVersion { version, cksum, .. }: &MatchedVersion,
) -> Result<String> {
    let Ok(template) = Template::parse(dl_template) else {
        // The error quotes the template, so give the one of its redacted version,
        // unless what is wrong with it is in what was redacted.
        let redacted = redact_url(dl_template).to_string();
        Template::parse(&redacted).or_raise_simple_msg("Failed to parse dl config")?;
        bail!(message!(
            "Failed to parse dl config `{redacted}`: the mistake is in a redacted part"
        ));
    };
    if template.keys().next().is_some() {
        struct Context<'a> {
            crate_name: &'a str,
            crate_prefix: CompactString,
            version: &'a str,
            cksum: &'a str,
        }
        impl Values for Context<'_> {
            fn get_value(&self, key: &str) -> Option<Cow<'_, str>> {
                match key {
                    "crate" => Some(Cow::Borrowed(self.crate_name)),
                    "version" => Some(Cow::Borrowed(self.version)),
                    "prefix" => Some(Cow::Borrowed(&self.crate_prefix)),
                    "lowerprefix" => Some(Cow::Owned(self.crate_prefix.to_lowercase().into())),
                    "sha256-checksum" => Some(Cow::Borrowed(self.cksum)),
                    _ => None,
                }
            }
        }
        Ok(template
            .render(&Context {
                crate_name,
                crate_prefix: crate_prefix(crate_name)?,
                version,
                cksum,
            })
            .or_raise_simple_msg("Failed to render dl config")?)
    } else {
        Ok(format!("{dl_template}/{crate_name}/{version}/download"))
    }
}

#[derive(Deserialize)]
struct RegistryIndexEntry {
    name: CompactString,
    vers: CompactString,
    yanked: bool,
    cksum: String,
    pubtime: Option<CompactString>,
}

#[derive(Debug)]
struct MatchedVersion {
    version: CompactString,
    /// sha256 checksum encoded in base16
    cksum: String,
    /// Publish time (RFC 3339), if the registry index records it
    pubtime: Option<CompactString>,
}

impl MatchedVersion {
    /// Find the highest version of `crate_name` matching `version_req` that
    /// is not yanked and, if `cutoff` is set, was not published after
    /// `cutoff`.
    fn find(
        index_file: &[u8],
        crate_name: &str,
        version_req: &VersionReq,
        cutoff: Option<Timestamp>,
    ) -> Result<Self> {
        let mut ret = Option::<(Self, Version)>::None;
        // Highest matching version skipped for being too new
        let mut too_new = Option::<(Self, Version)>::None;

        for res in JsonDeserializer::from_slice(index_file).into_iter::<RegistryIndexEntry>() {
            let entry = res?;

            // The index is looked up by the lowercase name, so this can be a
            // crate whose name is spelled differently. Like for cargo, that is
            // another crate, and its download url has the name as written here.
            if entry.name != crate_name {
                bail!(not_found(crate_name));
            }

            if entry.yanked {
                continue;
            }

            let num = entry.vers;

            // Parse out version
            let Ok(ver) = Version::parse(&num) else {
                continue;
            };

            // Filter by version match
            if !version_req.matches(&ver) {
                continue;
            }

            let is_too_new =
                cutoff.is_some_and(|cutoff| is_too_new(entry.pubtime.as_deref(), cutoff));

            let matched = Self {
                version: num,
                cksum: entry.cksum,
                pubtime: entry.pubtime,
            };

            let slot = if is_too_new { &mut too_new } else { &mut ret };
            if slot.as_ref().is_none_or(|(_, max_ver)| ver > *max_ver) {
                *slot = Some((matched, ver));
            }
        }

        match (ret, too_new) {
            (Some((matched, ver)), too_new) => {
                if let Some((too_new, _)) = too_new.filter(|(_, too_new_ver)| *too_new_ver > ver) {
                    info!(
                        "Skipping version {} of {crate_name} published at {}, it is newer than min-publish-age",
                        too_new.version,
                        too_new.pubtime.as_deref().unwrap_or_default(),
                    );
                }
                Ok(matched)
            }
            (None, Some((too_new, _))) => Err(Exn::from(
                message!(
                    "every version matching requirement '{version_req}' is newer than min-publish-age, the latest one {} was published at {}",
                    too_new.version,
                    too_new.pubtime.unwrap_or_default(),
                )
                .with_help("Wait until the version is old enough, or lower the min-publish-age."),
            )),
            (None, None) => bail!(message!(
                "no version matching requirement '{version_req}'"
            )),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn index_paths() {
        for (name, path) in [
            ("a", "1/a"),
            ("Ab", "2/ab"),
            ("Syn", "3/s/syn"),
            ("Serde", "se/rd/serde"),
        ] {
            assert_eq!(index_path(name).unwrap(), path);
        }
        assert_eq!(index_path("").unwrap_err().to_string(), " is not found");
    }

    #[test]
    fn dl_template_prefixes() {
        let version = MatchedVersion {
            version: "0.1.0".into(),
            cksum: "00".into(),
            pubtime: None,
        };
        // As in cargo's docs.
        assert_eq!(
            render_dl_template("{prefix}|{lowerprefix}", "MyCrate", &version).unwrap(),
            "My/Cr|my/cr"
        );
    }

    #[test]
    fn invalid_dl_template_error_hides_credentials() {
        for dl in [
            "https://user:fake-secret@example.com/dl/{crate",
            // The mistake is in the query, which is redacted
            "https://user:fake-secret@example.com/dl/{crate}?token=fake-secret{",
        ] {
            let err = render_dl_template(
                dl,
                "foo",
                &MatchedVersion {
                    version: "0.1.0".into(),
                    cksum: "00".into(),
                    pubtime: None,
                },
            )
            .unwrap_err();
            let err = format!("{err} {err:?}");
            assert!(
                err.contains("https://<redacted>@example.com/dl/{crate"),
                "{err}"
            );
            assert!(!err.contains("fake-secret"), "{err}");
        }
    }

    #[test]
    fn test_matched_version_pubtime() {
        let index = br#"{"name":"foo","vers":"0.1.0","deps":[],"cksum":"00","features":{},"yanked":false,"pubtime":"2018-06-07T16:11:07Z"}
{"name":"foo","vers":"0.2.0","deps":[],"cksum":"11","features":{},"yanked":false}
"#;
        let find = |req| {
            MatchedVersion::find(index, "foo", &VersionReq::parse(req).unwrap(), None).unwrap()
        };

        assert_eq!(
            find("=0.1.0").pubtime.as_deref(),
            Some("2018-06-07T16:11:07Z")
        );
        // Older registries may not record a publish time.
        assert_eq!(find("=0.2.0").pubtime, None);
    }

    #[test]
    fn test_matched_version_min_publish_age() {
        let index = br#"{"name":"foo","vers":"1.0.0","deps":[],"cksum":"00","features":{},"yanked":false,"pubtime":"2026-10-01T00:00:00Z"}
{"name":"foo","vers":"1.1.0","deps":[],"cksum":"11","features":{},"yanked":false,"pubtime":"2026-11-01T00:00:00Z"}
{"name":"foo","vers":"1.2.0","deps":[],"cksum":"22","features":{},"yanked":false,"pubtime":"2026-11-10T00:00:00Z"}
{"name":"foo","vers":"1.3.0","deps":[],"cksum":"33","features":{},"yanked":false,"pubtime":"2026-11-13T00:00:00Z"}
{"name":"foo","vers":"2.0.0","deps":[],"cksum":"44","features":{},"yanked":false,"pubtime":"2026-11-13T12:00:00Z"}
{"name":"foo","vers":"0.1.0","deps":[],"cksum":"55","features":{},"yanked":false}
"#;
        // 7 days before 2026-11-14
        let cutoff = Some("2026-11-07T00:00:00Z".parse().unwrap());
        let find =
            |req| MatchedVersion::find(index, "foo", &VersionReq::parse(req).unwrap(), cutoff);

        // Too new versions are skipped in favour of older matching ones.
        assert_eq!(find("*").unwrap().version, "1.1.0");
        assert_eq!(find("^1").unwrap().version, "1.1.0");
        assert_eq!(find("=1.0.0").unwrap().version, "1.0.0");
        // Versions without pubtime are not affected.
        assert_eq!(find("=0.1.0").unwrap().version, "0.1.0");

        // Error out when every matching version is too new, even if it is
        // requested explicitly, reporting the latest one.
        assert_eq!(
            find("^1.2").err().unwrap().to_string(),
            "every version matching requirement '^1.2' is newer than min-publish-age, the latest one 1.3.0 was published at 2026-11-13T00:00:00Z"
        );
        assert!(
            find("=2.0.0")
                .err()
                .unwrap()
                .to_string()
                .contains("the latest one 2.0.0 was published")
        );
        assert_eq!(
            find("=3.0.0").err().unwrap().to_string(),
            "no version matching requirement '=3.0.0'"
        );
    }

    #[test]
    fn test_matched_version_name_differs_in_case() {
        let index = br#"{"name":"ripgrep","vers":"14.1.1","deps":[],"cksum":"00","features":{},"yanked":false}
"#;
        let find = |name| MatchedVersion::find(index, name, &VersionReq::STAR, None);

        assert_eq!(find("ripgrep").unwrap().version, "14.1.1");
        assert_eq!(
            find("Ripgrep").err().unwrap().to_string(),
            "Ripgrep is not found"
        );
    }
}
