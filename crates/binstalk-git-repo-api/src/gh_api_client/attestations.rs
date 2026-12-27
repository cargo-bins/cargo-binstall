use std::sync::Arc;

use binstalk_types::{downloader::PostRemote, errors::Result};
use compact_str::format_compact;
use futures_util::TryFutureExt;
use serde::{Deserialize, de::DeserializeOwned};

use super::{GhRepo, common::issue_restful_api};

#[derive(Deserialize)]
struct Attestations<T> {
    attestations: Vec<Attestation<T>>,
}

#[derive(Deserialize)]
struct Attestation<T> {
    /// Missing for large bundles, which are only available, snappy
    /// compressed, at `bundle_url`.
    bundle: Option<T>,
}

pub(super) fn fetch_attestations_restful_api<T: DeserializeOwned>(
    client: &Arc<dyn PostRemote>,
    GhRepo { owner, repo }: &GhRepo,
    sha256: &str,
    auth_token: Option<&str>,
) -> impl Future<Output = Result<Vec<T>>> + use<T> {
    let subject_digest = format_compact!("sha256:{sha256}");
    issue_restful_api(
        client,
        &["repos", owner, repo, "attestations", &subject_digest],
        auth_token,
    )
    .map_ok(|Attestations { attestations }| {
        attestations
            .into_iter()
            .filter_map(|attestation| attestation.bundle)
            .collect()
    })
}
