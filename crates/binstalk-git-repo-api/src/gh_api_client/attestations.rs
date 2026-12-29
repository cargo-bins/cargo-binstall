use std::sync::Arc;

use binstalk_types::{
    downloader::{Remote, parse_url},
    errors::{Result, ResultExt, bail},
    message,
};
use compact_str::format_compact;
use futures_util::TryFutureExt;
use serde::{Deserialize, de::DeserializeOwned};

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

/// An artifact attestation, see [`GhApiClient::get_attestations`].
///
/// [`GhApiClient::get_attestations`]: super::GhApiClient::get_attestations
#[derive(Deserialize)]
pub struct Attestation<T> {
    /// Missing if it is only at `bundle_url`, e.g. as it is large.
    pub bundle: Option<T>,
    /// Where [`GhApiClient::get_attestation_bundle`] gets it from. It is
    /// signed, so it is a secret.
    ///
    /// [`GhApiClient::get_attestation_bundle`]: super::GhApiClient::get_attestation_bundle
    pub bundle_url: Option<String>,
}

pub(super) fn fetch_attestations_restful_api<T: DeserializeOwned>(
    client: &Arc<GhRemote>,
    GhRepo { owner, repo }: &GhRepo,
    sha256: &str,
) -> impl Future<Output = Result<Vec<Attestation<T>>>> + use<T> {
    let subject_digest = format_compact!("sha256:{sha256}");
    issue_restful_api(
        client,
        &["repos", owner, repo, "attestations", &subject_digest],
    )
    .map_ok(|Attestations { attestations }| attestations)
}

/// * `client` - One without the token, which the url doesn't need.
pub(super) async fn fetch_bundle<T: DeserializeOwned>(client: &dyn Remote, url: &str) -> Result<T> {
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

#[cfg(test)]
mod test {
    use binstalk_downloader::fake_remote::FakeRemote;

    use super::*;

    #[tokio::test]
    async fn bundle_is_decompressed_up_to_a_length() {
        const URL: &str = "https://example.com/bundle.json.sn";
        let compress = |data: &[u8]| snap::raw::Encoder::new().compress_vec(data).unwrap();
        let padded = |len| compress(&[&vec![b' '; len - 1][..], b"1"].concat());

        for (content, expected) in [
            (padded(MAX_BUNDLE_LEN), Some(1)),
            (padded(MAX_BUNDLE_LEN + 1), None),
            (b"1".to_vec(), None),
        ] {
            let remote = FakeRemote::default().content(URL, content);
            assert_eq!(fetch_bundle::<u32>(&remote, URL).await.ok(), expected);
        }
    }
}
