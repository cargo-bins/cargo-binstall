use std::sync::Arc;

use binstalk_types::{
    downloader::{BoxFuture, Remote, parse_url},
    errors::{OptionExt, Result},
    redact_url,
    registry::{FoundCrate, Registry},
};
use jiff::Timestamp;
use semver::{Version, VersionReq};
use tracing::instrument;

#[cfg(feature = "git")]
use crate::git_registry::LazyGitIndex;
use crate::{
    RegistryBuilder, common::*, not_found, publish_age::publish_cutoff,
    sparse_registry::SparseIndex,
};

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
        level = "debug",
        skip(self, version_req, installed),
        fields(
            registry_url = format_args!("{}", redact_url(self.builder.url.as_str())),
            version_req = format_args!("{version_req}"),
        )
    )]
    async fn find_crate_matched(
        &self,
        crate_name: &str,
        version_req: &VersionReq,
        installed: Option<&Version>,
    ) -> Result<Option<FoundCrate>> {
        let Self {
            builder,
            client,
            index,
        } = self;
        let client = &**client;

        let path = index_path(crate_name)?;
        let (config, index_file) = match index {
            Index::Sparse(index) => index.read(builder, client, &path).await?,
            #[cfg(feature = "git")]
            Index::Git(index) => index.read(builder, client, path).await?,
        };
        let index_file = index_file.ok_or_raise_else(|| not_found(crate_name))?;

        let cutoff = builder
            .min_publish_age
            .and_then(|min_age| publish_cutoff(Timestamp::now(), min_age));
        let matched_version = MatchedVersion::find(&index_file, crate_name, version_req, cutoff)?;
        // It can be large, so don't keep it during the download.
        drop(index_file);
        if is_installed(crate_name, &matched_version.version.parse()?, installed) {
            return Ok(None);
        }

        let crate_url = parse_url(&render_dl_template(
            &config.dl,
            crate_name,
            &matched_version,
        )?)?;
        let token = builder.token(&config)?;

        Ok(Some(FoundCrate {
            pubtime: matched_version.pubtime.clone(),
            source: builder.crate_source(),
            manifest: parse_manifest(client, crate_name, crate_url, matched_version, token).await?,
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
