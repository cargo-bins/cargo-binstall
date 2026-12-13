use std::borrow::Cow;

use base16::{decode as decode_base16, encode_lower as encode_base16};
use binstalk_downloader::{
    bytes::Bytes,
    download::{DataVerifier, Download},
    remote::{Client, RequestBuilder, Url},
};
use binstalk_types::cargo_toml_binstall::{Meta, TarBasedFmt};
use cargo_toml_workspace::cargo_toml::Manifest;
use compact_str::{CompactString, ToCompactString, format_compact};
use jiff::Timestamp;
use leon::{Template, Values};
use semver::{Version, VersionReq};
use serde::Deserialize;
use serde_json::Error as JsonError;
use sha2::{Digest, Sha256};
use tracing::{debug, info, instrument};

use crate::{RegistryAuth, RegistryError, publish_age::is_too_new, visitor::ManifestVisitor};

#[derive(Clone, Debug, Deserialize)]
pub(super) struct RegistryConfig {
    pub(super) dl: CompactString,
    #[serde(rename = "auth-required", default)]
    pub(super) auth_required: bool,
}

struct Sha256Digest {
    expected: Vec<u8>,
    actual: Option<Vec<u8>>,
    state: Option<Sha256>,
}

impl Sha256Digest {
    fn new(checksum: Vec<u8>) -> Self {
        Self {
            expected: checksum,
            actual: None,
            state: Some(Sha256::new()),
        }
    }
}

impl DataVerifier for Sha256Digest {
    fn update(&mut self, data: &Bytes) {
        if let Some(state) = &mut self.state {
            state.update(data);
        }
    }

    fn validate(&mut self) -> bool {
        if let Some(state) = self.state.take() {
            self.actual = Some(state.finalize().to_vec());
        }

        self.actual.as_ref().unwrap() == &self.expected
    }
}

#[instrument(
    skip(client, crate_url),
    fields(
        crate_url = format_args!("{crate_url}"),
    ),
)]
async fn parse_manifest(
    client: Client,
    crate_name: &str,
    crate_url: Url,
    MatchedVersion { version, cksum, .. }: MatchedVersion,
    auth: Option<&RegistryAuth>,
) -> Result<Manifest<Meta>, RegistryError> {
    debug!("Fetching crate from: {crate_url} and extracting Cargo.toml from it");

    let mut manifest_visitor = ManifestVisitor::new(format!("{crate_name}-{version}").into());

    let checksum = decode_base16(cksum.as_bytes()).map_err(RegistryError::from)?;
    let mut digest = Sha256Digest::new(checksum);

    Download::from_response_with_data_verifier(
        apply_auth(client.get(crate_url), auth).send(true).await?,
        &mut digest,
    )
    .and_visit_tar(TarBasedFmt::Tgz, &mut manifest_visitor)
    .await?;

    if !digest.validate() {
        Err(RegistryError::UnmatchedChecksum {
            expected: encode_base16(digest.expected.as_slice()).into(),
            actual: encode_base16(digest.actual.unwrap().as_slice()).into(),
        })
    } else {
        manifest_visitor.load_manifest()
    }
}

/// A crate version found in the registry index.
///
/// Its manifest is only downloaded by [`MatchedCrate::fetch_manifest`], so the
/// version can be checked first, e.g. to skip a crate that is already
/// installed without downloading it.
#[derive(Debug)]
pub struct MatchedCrate {
    client: Client,
    name: CompactString,
    crate_url: Url,
    matched_version: MatchedVersion,
    /// Where to download [`MatchedVersion::newest`] from.
    newest_url: Option<Url>,
    auth: Option<RegistryAuth>,
}

impl MatchedCrate {
    /// `crate_url` says where to download a version of the crate from.
    pub(super) fn new(
        client: Client,
        name: &str,
        matched_version: MatchedVersion,
        crate_url: impl Fn(&MatchedVersion) -> Result<Url, RegistryError>,
        auth: Option<&RegistryAuth>,
    ) -> Result<Self, RegistryError> {
        Ok(Self {
            client,
            name: name.into(),
            crate_url: crate_url(&matched_version)?,
            // Only needed for revocations, so a bad entry doesn't stop the
            // install.
            newest_url: matched_version
                .newest
                .as_deref()
                .and_then(|newest| crate_url(newest).ok()),
            matched_version,
            auth: auth.cloned(),
        })
    }

    /// The matched version, as written in the registry index.
    pub fn version(&self) -> &str {
        &self.matched_version.version
    }

    /// Publish time (RFC 3339) of the matched version, if the registry index
    /// records it.
    pub fn pubtime(&self) -> Option<&str> {
        self.matched_version.pubtime.as_deref()
    }

    /// The highest version of the crate that is not yanked, if it is higher
    /// than the matched one. Neither the version asked for nor min-publish-age
    /// apply to it.
    pub fn newest_version(&self) -> Option<&str> {
        Some(&self.matched_version.newest.as_ref()?.version)
    }

    /// Download the crate and read its manifest, inferring all its bins.
    pub async fn fetch_manifest(self) -> Result<Manifest<Meta>, RegistryError> {
        parse_manifest(
            self.client,
            &self.name,
            self.crate_url,
            self.matched_version,
            self.auth.as_ref(),
        )
        .await
    }

    /// Download the [newest version](Self::newest_version), if any, and read
    /// its manifest. It is only downloaded once the future is polled, so this
    /// can be called before [`Self::fetch_manifest`] and the future only
    /// polled if needed.
    pub fn fetch_newest_manifest(
        &self,
    ) -> Option<impl Future<Output = Result<Manifest<Meta>, RegistryError>> + 'static> {
        let newest = self.matched_version.newest.as_deref()?.clone();
        let (client, name, url, auth) = (
            self.client.clone(),
            self.name.clone(),
            self.newest_url.clone()?,
            self.auth.clone(),
        );
        Some(async move { parse_manifest(client, &name, url, newest, auth.as_ref()).await })
    }
}

pub(super) fn apply_auth(request: RequestBuilder, auth: Option<&RegistryAuth>) -> RequestBuilder {
    if let Some(auth) = auth {
        request.sensitive_header("Authorization", auth.header().clone())
    } else {
        request
    }
}

/// Return components of crate prefix
pub(super) fn crate_prefix_components(
    crate_name: &str,
) -> Result<(CompactString, Option<CompactString>), RegistryError> {
    let mut chars = crate_name.chars();

    match (chars.next(), chars.next(), chars.next(), chars.next()) {
        (None, None, None, None) => Err(RegistryError::NotFound(crate_name.into())),
        (Some(_), None, None, None) => Ok((CompactString::const_new("1"), None)),
        (Some(_), Some(_), None, None) => Ok((CompactString::const_new("2"), None)),
        (Some(ch), Some(_), Some(_), None) => Ok((
            CompactString::const_new("3"),
            Some(ch.to_lowercase().to_compact_string()),
        )),
        (Some(a), Some(b), Some(c), Some(d)) => Ok((
            format_compact!("{}{}", a.to_lowercase(), b.to_lowercase()),
            Some(format_compact!("{}{}", c.to_lowercase(), d.to_lowercase())),
        )),
        _ => unreachable!(),
    }
}

pub(super) fn render_dl_template(
    dl_template: &str,
    crate_name: &str,
    (c1, c2): &(CompactString, Option<CompactString>),
    MatchedVersion { version, cksum, .. }: &MatchedVersion,
) -> Result<String, RegistryError> {
    let template = Template::parse(dl_template)?;
    if template.keys().next().is_some() {
        let mut crate_prefix = c1.clone();
        if let Some(c2) = c2 {
            crate_prefix.push('/');
            crate_prefix.push_str(c2);
        }

        struct Context<'a> {
            crate_name: &'a str,
            crate_prefix: CompactString,
            crate_lowerprefix: CompactString,
            version: &'a str,
            cksum: &'a str,
        }
        impl Values for Context<'_> {
            fn get_value(&self, key: &str) -> Option<Cow<'_, str>> {
                match key {
                    "crate" => Some(Cow::Borrowed(self.crate_name)),
                    "version" => Some(Cow::Borrowed(self.version)),
                    "prefix" => Some(Cow::Borrowed(&self.crate_prefix)),
                    "lowerprefix" => Some(Cow::Borrowed(&self.crate_lowerprefix)),
                    "sha256-checksum" => Some(Cow::Borrowed(self.cksum)),
                    _ => None,
                }
            }
        }
        Ok(template.render(&Context {
            crate_name,
            crate_lowerprefix: crate_prefix.to_lowercase(),
            crate_prefix,
            version,
            cksum,
        })?)
    } else {
        Ok(format!("{dl_template}/{crate_name}/{version}/download"))
    }
}

#[derive(Deserialize)]
pub(super) struct RegistryIndexEntry {
    pub(super) name: CompactString,
    pub(super) vers: CompactString,
    pub(super) yanked: bool,
    pub(super) cksum: String,
    pub(super) pubtime: Option<CompactString>,
}

#[derive(Clone, Debug)]
pub(super) struct MatchedVersion {
    pub(super) version: CompactString,
    /// sha256 checksum encoded in base16
    pub(super) cksum: String,
    /// Publish time (RFC 3339), if the registry index records it
    pub(super) pubtime: Option<CompactString>,
    /// The highest version of the crate that is not yanked, if it is higher
    /// than this one, whatever was asked for and when it was published.
    pub(super) newest: Option<Box<MatchedVersion>>,
}

impl MatchedVersion {
    /// Find the highest version of `crate_name` matching `version_req` that
    /// is not yanked and, if `cutoff` is set, was not published after
    /// `cutoff`.
    pub(super) fn find(
        it: &mut dyn Iterator<Item = Result<RegistryIndexEntry, JsonError>>,
        crate_name: &str,
        version_req: &VersionReq,
        cutoff: Option<Timestamp>,
    ) -> Result<Self, RegistryError> {
        let mut ret = Option::<(Self, Version)>::None;
        // Highest matching version skipped for being too new
        let mut too_new = Option::<(Self, Version)>::None;
        let mut newest = Option::<(Self, Version)>::None;

        for res in it {
            let entry = res.map_err(RegistryError::from)?;

            // The index is looked up by the lowercase name, and the crates.io
            // API also treats `-` and `_` as the same, so this can be a crate
            // whose name is spelled differently. Like for cargo, that is
            // another crate, and its download url has the name as written here.
            if entry.name != crate_name {
                return Err(RegistryError::NotFound(crate_name.into()));
            }

            if entry.yanked {
                continue;
            }

            let num = entry.vers;

            // Parse out version
            let Ok(ver) = Version::parse(&num) else {
                continue;
            };

            let matched = Self {
                version: num,
                cksum: entry.cksum,
                pubtime: entry.pubtime,
                newest: None,
            };

            if newest.as_ref().is_none_or(|(_, max_ver)| ver > *max_ver) {
                newest = Some((matched.clone(), ver.clone()));
            }

            // Filter by version match
            if !version_req.matches(&ver) {
                continue;
            }

            let is_too_new =
                cutoff.is_some_and(|cutoff| is_too_new(matched.pubtime.as_deref(), cutoff));

            let slot = if is_too_new { &mut too_new } else { &mut ret };
            if slot.as_ref().is_none_or(|(_, max_ver)| ver > *max_ver) {
                *slot = Some((matched, ver));
            }
        }

        match (ret, too_new) {
            (Some((mut matched, ver)), too_new) => {
                matched.newest = newest
                    .filter(|(_, newest_ver)| *newest_ver > ver)
                    .map(|(newest, _)| Box::new(newest));
                if let Some((too_new, _)) = too_new.filter(|(_, too_new_ver)| *too_new_ver > ver) {
                    info!(
                        "Skipping version {} published at {}, it is newer than min-publish-age",
                        too_new.version,
                        too_new.pubtime.as_deref().unwrap_or_default(),
                    );
                }
                Ok(matched)
            }
            (None, Some((too_new, _))) => Err(RegistryError::TooNew {
                req: version_req.clone(),
                version: too_new.version,
                pubtime: too_new.pubtime.unwrap_or_default(),
            }),
            (None, None) => Err(RegistryError::VersionMismatch {
                req: version_req.clone(),
            }),
        }
    }
}

#[cfg(test)]
mod test {
    use serde_json::Deserializer as JsonDeserializer;

    use super::*;

    #[test]
    fn test_matched_version_pubtime() {
        let index = br#"{"name":"foo","vers":"0.1.0","deps":[],"cksum":"00","features":{},"yanked":false,"pubtime":"2018-06-07T16:11:07Z"}
{"name":"foo","vers":"0.2.0","deps":[],"cksum":"11","features":{},"yanked":false}
"#;
        let find = |req| {
            MatchedVersion::find(
                &mut JsonDeserializer::from_slice(index).into_iter(),
                "foo",
                &VersionReq::parse(req).unwrap(),
                None,
            )
            .unwrap()
        };

        assert_eq!(
            find("=0.1.0").pubtime.as_deref(),
            Some("2018-06-07T16:11:07Z")
        );
        // Older registries may not record a publish time.
        assert_eq!(find("=0.2.0").pubtime, None);
    }

    #[test]
    fn test_matched_version_newest() {
        let index = br#"{"name":"foo","vers":"1.0.0","deps":[],"cksum":"00","features":{},"yanked":false,"pubtime":"2026-10-01T00:00:00Z"}
{"name":"foo","vers":"1.2.0","deps":[],"cksum":"11","features":{},"yanked":false,"pubtime":"2026-10-20T00:00:00Z"}
{"name":"foo","vers":"1.3.0","deps":[],"cksum":"22","features":{},"yanked":true,"pubtime":"2026-10-21T00:00:00Z"}
{"name":"foo","vers":"1.1.0","deps":[],"cksum":"44","features":{},"yanked":false,"pubtime":"2026-10-10T00:00:00Z"}
"#;
        let find = |index: &[u8], req, cutoff: Option<&str>| {
            let matched = MatchedVersion::find(
                &mut JsonDeserializer::from_slice(index).into_iter(),
                "foo",
                &VersionReq::parse(req).unwrap(),
                cutoff.map(|cutoff| cutoff.parse().unwrap()),
            )
            .unwrap();
            matched
                .newest
                .map(|newest| (newest.version.to_string(), newest.cksum))
        };
        let newest = Some(("1.2.0".to_string(), "11".to_string()));

        // Not yanked, whatever was asked for.
        assert_eq!(find(index, "=1.0.0", None), newest);
        // Only if newer than the matched version.
        assert_eq!(find(index, "*", None), None);
        // Even if too new for min-publish-age.
        assert_eq!(find(index, "*", Some("2026-10-15T00:00:00Z")), newest);
        // Pre-releases count too.
        let mut with_rc = index.to_vec();
        with_rc.extend_from_slice(
            br#"{"name":"foo","vers":"2.0.0-rc.1","deps":[],"cksum":"33","features":{},"yanked":false}
"#,
        );
        let rc = Some(("2.0.0-rc.1".to_string(), "33".to_string()));
        assert_eq!(find(&with_rc, "*", None), rc);
        assert_eq!(find(&with_rc, "=2.0.0-rc.1", None), None);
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
        let find = |req| {
            MatchedVersion::find(
                &mut JsonDeserializer::from_slice(index).into_iter(),
                "foo",
                &VersionReq::parse(req).unwrap(),
                cutoff,
            )
        };

        // Too new versions are skipped in favour of older matching ones.
        assert_eq!(find("*").unwrap().version, "1.1.0");
        assert_eq!(find("^1").unwrap().version, "1.1.0");
        assert_eq!(find("=1.0.0").unwrap().version, "1.0.0");
        // Versions without pubtime are not affected.
        assert_eq!(find("=0.1.0").unwrap().version, "0.1.0");

        // Error out when every matching version is too new, even if it is
        // requested explicitly, reporting the latest one.
        match find("^1.2").err().unwrap() {
            RegistryError::TooNew {
                version, pubtime, ..
            } => {
                assert_eq!(version, "1.3.0");
                assert_eq!(pubtime, "2026-11-13T00:00:00Z");
            }
            err => panic!("unexpected error {err}"),
        }
        assert!(matches!(
            find("=2.0.0").err().unwrap(),
            RegistryError::TooNew { version, .. } if version == "2.0.0"
        ));
        assert!(matches!(
            find("=3.0.0").err().unwrap(),
            RegistryError::VersionMismatch { .. }
        ));
    }

    #[test]
    fn test_matched_version_name_differs_in_case() {
        let index = br#"{"name":"ripgrep","vers":"14.1.1","deps":[],"cksum":"00","features":{},"yanked":false}
"#;
        let find = |name| {
            MatchedVersion::find(
                &mut JsonDeserializer::from_slice(index).into_iter(),
                name,
                &VersionReq::STAR,
                None,
            )
        };

        assert_eq!(find("ripgrep").unwrap().version, "14.1.1");
        assert!(matches!(
            find("Ripgrep").err().unwrap(),
            RegistryError::NotFound(name) if name == "Ripgrep"
        ));
    }
}
