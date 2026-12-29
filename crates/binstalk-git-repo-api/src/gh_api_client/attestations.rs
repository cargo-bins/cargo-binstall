use std::sync::Arc;

use binstalk_types::{
    downloader::{Remote, parse_url},
    errors::{FrameExt, Result, ResultExt, bail},
    message,
};
use compact_str::format_compact;
use serde::{Deserialize, de::DeserializeOwned};
use tracing::warn;

use super::{
    GhRepo,
    common::{from_json, issue_restful_api},
    remote::GhRemote,
};

/// The largest bundle to get from a `bundle_url`, compressed or not. The
/// provenance of the 49 files of a cargo-binstall release takes 20 KB.
const MAX_BUNDLE_LEN: usize = 8 * 1024 * 1024;

#[derive(Deserialize)]
struct Attestations<T> {
    attestations: Vec<Attestation<T>>,
}

#[derive(Deserialize)]
struct Attestation<T> {
    /// Missing if it is only at `bundle_url`, e.g. as it is large.
    bundle: Option<T>,
    /// Where it is, compressed with snappy. The url is signed, so it is a
    /// secret and needs no token.
    bundle_url: Option<String>,
}

/// * `client` - One that doesn't have the token.
async fn fetch_bundle<T: DeserializeOwned>(client: &dyn Remote, url: &str) -> Result<T> {
    let download = client.get(parse_url(url)?, &[]).await?;
    let compressed = download.bytes(Some(MAX_BUNDLE_LEN as u64)).await?;

    const MSG: &str = "Failed to decompress the bundle of an attestation";
    let len = snap::raw::decompress_len(&compressed).or_raise_simple_msg(MSG)?;
    if len > MAX_BUNDLE_LEN {
        bail!(message!(
            "The bundle of an attestation is too large: {len} bytes"
        ));
    }
    let bundle = snap::raw::Decoder::new()
        .decompress_vec(&compressed)
        .or_raise_simple_msg(MSG)?;
    from_json(&bundle)
}

/// Fails if there are attestations, but none could be got.
pub(super) async fn fetch_attestations_restful_api<T: DeserializeOwned>(
    client: &Arc<GhRemote>,
    GhRepo { owner, repo }: &GhRepo,
    sha256: &str,
) -> Result<Vec<T>> {
    let subject_digest = format_compact!("sha256:{sha256}");
    let Attestations { attestations } = issue_restful_api(
        client,
        &["repos", owner, repo, "attestations", &subject_digest],
    )
    .await?;

    let mut bundles = Vec::with_capacity(attestations.len());
    let mut failure = None;
    for Attestation { bundle, bundle_url } in attestations {
        if let Some(bundle) = bundle {
            bundles.push(bundle);
        } else if let Some(url) = bundle_url {
            match fetch_bundle(&**client.inner(), &url).await {
                Ok(bundle) => bundles.push(bundle),
                // Another one may be enough.
                Err(err) => {
                    warn!("Failed to get an attestation: {}", err.display_chain());
                    failure = Some(err);
                }
            }
        }
    }
    match failure {
        Some(err) if bundles.is_empty() => Err(err),
        _ => Ok(bundles),
    }
}

#[cfg(test)]
mod test {
    use binstalk_downloader::fake_remote::FakeRemote;

    use super::*;
    use crate::gh_api_client::GhApiClient;

    const URL: &str = "https://example.com/bundle.json.sn?sig=SECRET";

    fn compress(data: &[u8]) -> Vec<u8> {
        snap::raw::Encoder::new().compress_vec(data).unwrap()
    }

    async fn get(attestations: &str, at_url: Option<Vec<u8>>) -> Result<Vec<u32>> {
        let mut remote = FakeRemote::default().content(
            "https://api.github.com/repos/o/r/attestations/sha256:00",
            format!(r#"{{"attestations":[{attestations}]}}"#),
        );
        if let Some(content) = at_url {
            remote = remote.content(URL, content);
        }
        let repo = GhRepo {
            owner: "o".into(),
            repo: "r".into(),
        };
        GhApiClient::new(Arc::new(remote), None)
            .get_attestations(&repo, "00", false)
            .await
    }

    #[tokio::test]
    async fn bundles_are_got_from_their_url_if_missing() {
        let inline = format!(r#"{{"bundle":1,"bundle_url":"{URL}"}}"#);
        let linked = format!(r#"{{"bundle":null,"bundle_url":"{URL}"}}"#);
        let both = format!("{inline},{linked}");
        let too_large = compress(&[&vec![b' '; MAX_BUNDLE_LEN][..], b"2"].concat());

        assert_eq!(get(&both, Some(compress(b"2"))).await.unwrap(), [1, 2]);
        for at_url in [None, Some(b"2".to_vec()), Some(too_large)] {
            assert_eq!(get(&both, at_url.clone()).await.unwrap(), [1]);
            // Not as if there was none.
            get(&linked, at_url).await.unwrap_err();
        }
        assert!(get("", None).await.unwrap().is_empty());
    }
}
