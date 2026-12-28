use std::{borrow::Cow, path::Path, sync::Arc};

use binstalk_bins::BinFile;
use binstalk_types::cargo_toml_binstall::{
    GithubAttestations, PkgFmt, PkgMeta, PkgSigning, Strategy,
};
use futures_util::{FutureExt, TryFutureExt, future::BoxFuture};
use tokio::sync::OnceCell;
use tracing::{error, info, trace};
use url::Url;

use crate::{
    Data, FetchContext, Fetched, Found, InvalidSignature, SignaturePolicy, SignatureVerifier,
    SigningAlgorithm, TargetDataErased, Verified, bin_files::bin_files, common::*,
};

const FETCHER_QUICKINSTALL: &str = "QuickInstall";

const BASE_URL: &str = "https://github.com/cargo-bins/cargo-quickinstall/releases/download";
pub const QUICKINSTALL_STATS_URL: &str =
    "https://cargo-quickinstall-stats-server.fly.dev/record-install";

const QUICKINSTALL_SIGN_KEY: Cow<'static, str> =
    Cow::Borrowed("RWTdnnab2pAka9OdwgCMYyOE66M/BlQoFWaJ/JjwcPV+f3n24IRTj97t");
const QUICKINSTALL_SUPPORTED_TARGETS_URL: &str =
    "https://raw.githubusercontent.com/cargo-bins/cargo-quickinstall/main/supported-targets";

fn is_universal_macos(target: &str) -> bool {
    ["universal-apple-darwin", "universal2-apple-darwin"].contains(&target)
}

async fn get_quickinstall_supported_targets(client: &dyn Remote) -> Result<Vec<CompactString>> {
    let url = parse_url(QUICKINSTALL_SUPPORTED_TARGETS_URL)?;
    let bytes = client.get(url, &[]).await?.bytes(None).await?;

    let mut v: Vec<CompactString> = String::from_utf8_lossy(&bytes)
        .split_whitespace()
        .map(CompactString::new)
        .collect();
    v.sort_unstable();
    v.dedup();
    Ok(v)
}

/// Finds the packages cargo-quickinstall built.
#[derive(Debug)]
pub struct QuickInstall {
    client: Arc<dyn PostRemote>,
    context: Arc<FetchContext>,
    signature_policy: SignaturePolicy,
    /// Send [`Status`] to quickinstall's stats server.
    telemetry: bool,
    /// The targets it builds packages for, sorted.
    supported_targets: OnceCell<Vec<CompactString>>,
}

impl QuickInstall {
    /// `telemetry`: whether to report to quickinstall how finding and
    /// installing the packages went.
    pub fn new(
        client: Arc<dyn PostRemote>,
        context: Arc<FetchContext>,
        signature_policy: SignaturePolicy,
        telemetry: bool,
    ) -> Self {
        Self {
            client,
            context,
            signature_policy,
            telemetry,
            supported_targets: OnceCell::new(),
        }
    }
}

/// [`QuickInstall`] for one crate and target.
struct PkgFetcher {
    quickinstall: Arc<QuickInstall>,
    data: Arc<Data>,
    target_data: Arc<TargetDataErased>,
    package: String,
    package_url: Url,
    signature_url: Url,
}

#[derive(Debug, Clone, Copy)]
enum Status {
    Start,
    NotFound,
    AttemptingInstall,
    InvalidSignature,
    InstalledFromTarball,
}

impl Status {
    fn as_str(&self) -> &'static str {
        match self {
            Status::Start => "start",
            Status::NotFound => "not-found",
            Status::AttemptingInstall => "attempting-install",
            Status::InvalidSignature => "invalid-signature",
            Status::InstalledFromTarball => "installed-from-tarball",
        }
    }
}

impl PkgFetcher {
    async fn is_supported(&self) -> Result<bool> {
        let quickinstall = &self.quickinstall;
        Ok(quickinstall
            .supported_targets
            .get_or_try_init(|| get_quickinstall_supported_targets(&*quickinstall.client))
            .await?
            .binary_search(&CompactString::new(&self.target_data.target))
            .is_ok())
    }

    fn download_signature(self: Arc<Self>) -> AutoAbortJoinHandle<Result<SignatureVerifier>> {
        AutoAbortJoinHandle::spawn(async move {
            if self.quickinstall.signature_policy == SignaturePolicy::Ignore {
                Ok(SignatureVerifier::Noop)
            } else {
                debug!(url=%self.signature_url, "Downloading signature");
                let signature = self
                    .quickinstall
                    .client
                    .get(self.signature_url.clone(), &[])
                    .and_then(|download| download.bytes(None))
                    .await;
                match signature {
                    Ok(signature) => {
                        trace!(?signature, "got signature contents");
                        let config = PkgSigning {
                            algorithm: SigningAlgorithm::Minisign,
                            pubkey: QUICKINSTALL_SIGN_KEY,
                            file: None,
                            identity: None,
                            issuer: None,
                            github_attestations: GithubAttestations::No,
                        };
                        let verifier = SignatureVerifier::new(&config, &signature)?;
                        self.check_signed_file_name(&verifier)?;
                        Ok(verifier)
                    }
                    Err(err) => {
                        if self.quickinstall.signature_policy == SignaturePolicy::Require {
                            error!("Failed to download signature: {}", err.display_chain());
                            Err(crate::missing_signature())
                        } else {
                            debug!(
                                "Failed to download signature, skipping verification: {}",
                                err.display_chain()
                            );
                            Ok(SignatureVerifier::Noop)
                        }
                    }
                }
            }
        })
    }

    /// The signature only covers the file's contents, so a valid signature
    /// for another crate, version or target would verify too. quickinstall
    /// signs with `minisign -S`, which puts the file name in the trusted
    /// comment, and that comment is covered by the signature: check it.
    ///
    /// The comment is only authenticated once the download is verified,
    /// which happens before the package is used.
    fn check_signed_file_name(&self, verifier: &SignatureVerifier) -> Result<()> {
        let expected = format!("{}.tar.gz", self.package);
        let signed = verifier.trusted_comment().and_then(signed_file_name);

        if signed == Some(expected.as_str()) {
            Ok(())
        } else {
            Err(crate::invalid_signature(&format_args!(
                "Signature is for a different file: {}, expected {expected}",
                signed.unwrap_or("<none>")
            )))
        }
    }

    async fn find_package(self: Arc<Self>) -> Result<Option<Box<dyn Found>>> {
        if !self.is_supported().await? {
            return Ok(None);
        }

        let download_signature_task = self.clone().download_signature();

        debug!("Checking for package at: '{}'", self.package_url);
        let Some(download) = self
            .quickinstall
            .client
            .get_if_exists(self.package_url.clone())
            .await?
        else {
            return Ok(None);
        };
        let verifier = download_signature_task.await??;

        Ok(Some(Box::new(QuickInstallFound {
            fetcher: self,
            verifier,
            download: Some(download),
        }) as Box<dyn Found>))
    }

    /// Sends `status` to quickinstall's stats server in the background.
    fn send_report(self: Arc<Self>, status: Status) {
        if !self.quickinstall.telemetry {
            return;
        }

        if cfg!(debug_assertions) {
            debug!("Not sending quickinstall report in debug mode");
        } else if is_universal_macos(&self.target_data.target) {
            debug!(
                r#"Not sending quickinstall report for universal-apple-darwin
and universal2-apple-darwin.
Quickinstall does not support these targets, it only supports targets supported
by rust officially."#,
            );
        } else {
            tokio::spawn(async move {
                if let Err(err) = self.report(status).await {
                    warn!(
                        "Failed to send quickinstall report for package {} (NOTE that this does not affect package resolution): {}",
                        self.package,
                        err.display_chain()
                    )
                }
            });
        }
    }
}

#[async_trait::async_trait]
impl super::Fetcher for QuickInstall {
    async fn find(
        self: Arc<Self>,
        data: Arc<Data>,
        target_data: Arc<TargetDataErased>,
    ) -> Result<Option<Box<dyn Found>>> {
        let crate_name = &data.name;
        let version = &data.version;
        let target = &target_data.target;

        let package = format!("{crate_name}-{version}-{target}");

        let url = format!("{BASE_URL}/{crate_name}-{version}/{package}.tar.gz");

        Arc::new(PkgFetcher {
            quickinstall: self,
            data,
            target_data,
            package_url: Url::parse(&url)
                .expect("package_url is pre-generated and should never be invalid url"),
            signature_url: Url::parse(&format!("{url}.sig"))
                .expect("signature_url is pre-generated and should never be invalid url"),
            package,
        })
        .find()
        .await
    }

    fn fetcher_name(&self) -> &'static str {
        FETCHER_QUICKINSTALL
    }

    fn strategy(&self) -> Strategy {
        Strategy::QuickInstall
    }
}

impl PkgFetcher {
    async fn find(self: Arc<Self>) -> Result<Option<Box<dyn Found>>> {
        let ret = self.clone().find_package().await;

        let status = match &ret {
            // Reported by `QuickInstallFound::fetch_and_extract`.
            Ok(Some(_)) => None,
            Ok(None) => Some(Status::NotFound),
            Err(err) if err.contains::<InvalidSignature>() => Some(Status::InvalidSignature),
            Err(_) => Some(Status::Start),
        };
        if let Some(status) = status {
            self.send_report(status);
        }

        ret
    }
}

/// The package [`QuickInstall`] found.
struct QuickInstallFound {
    fetcher: Arc<PkgFetcher>,
    verifier: SignatureVerifier,
    /// The package from the GET that found it, not read yet,
    /// which `fetch_bins` takes and downloads instead of asking again.
    download: Option<Box<dyn Download>>,
}

impl QuickInstallFound {
    async fn download_and_extract(
        &self,
        download: Option<Box<dyn Download>>,
    ) -> Result<Arc<dyn PackageFiles>> {
        let fetcher = &self.fetcher;

        debug!(url=%fetcher.package_url, "Downloading package");
        let mut data_verifier = self.verifier.data_verifier();
        let download = match download {
            Some(download) => download,
            None => {
                fetcher
                    .quickinstall
                    .client
                    .get(fetcher.package_url.clone(), &[])
                    .await?
            }
        };
        let dir = fetcher
            .quickinstall
            .context
            .extract_dir(
                FETCHER_QUICKINSTALL,
                &fetcher.data.name,
                &fetcher.target_data.target,
            )
            .await?;
        let files = download
            .extract(PkgFmt::Tgz, dir, Some(&mut data_verifier))
            .await?;
        trace!("validating signature (if any)");
        if let Some(Verified { info, .. }) = data_verifier.finish().await? {
            info!(
                "Verified signature for package '{}': {info}",
                fetcher.package
            );
        }
        Ok(files)
    }
}

impl QuickInstallFound {
    fn fetch_and_extract(
        &self,
        download: Option<Box<dyn Download>>,
    ) -> impl Future<Output = Result<Vec<Fetched>>> {
        // Its URLs are per crate, so it is not kept in `FetchContext`.
        self.download_and_extract(download).map(|ret| {
            self.fetcher.clone().send_report(match &ret {
                Ok(_) => Status::InstalledFromTarball,
                Err(err) if err.contains::<InvalidSignature>() => Status::InvalidSignature,
                Err(_) => Status::AttemptingInstall,
            });
            ret.map(|files| {
                vec![Fetched {
                    bin: None,
                    meta: self.target_meta(),
                    files,
                }]
            })
        })
    }
}

impl Found for QuickInstallFound {
    fn fetch_bins<'a>(
        &'a mut self,
        install_path: &'a Path,
        no_symlinks: bool,
    ) -> BoxFuture<'a, Result<Vec<BinFile>>> {
        let download = self.download.take();
        let this = &*self;
        this.fetch_and_extract(download)
            .map(move |packages| {
                let fetcher = &this.fetcher;
                // Its URL has no `{ target-arch }` alias.
                bin_files(
                    &fetcher.data,
                    &fetcher.target_data,
                    None,
                    packages?,
                    install_path,
                    no_symlinks,
                )
            })
            .boxed()
    }

    fn target_meta(&self) -> PkgMeta {
        let mut meta = self.fetcher.target_data.meta.clone();
        meta.pkg_fmt = Some(PkgFmt::Tgz);
        meta.bin_dir = Some("{ bin }{ binary-ext }".to_string());
        meta
    }

    fn is_third_party(&self) -> bool {
        true
    }

    fn target(&self) -> &str {
        &self.fetcher.target_data.target
    }

    fn source_name(&self) -> CompactString {
        CompactString::from(FETCHER_QUICKINSTALL)
    }
}

impl PkgFetcher {
    async fn report(&self, status: Status) -> Result<()> {
        if !self.is_supported().await? {
            debug!(
                "Not sending quickinstall report for {} since Quickinstall does not support these targets.",
                self.target_data.target
            );

            return Ok(());
        }

        let mut url = Url::parse(QUICKINSTALL_STATS_URL)
            .expect("stats_url is pre-generated and should never be invalid url");
        url.query_pairs_mut()
            .append_pair("crate", &self.data.name)
            .append_pair("version", &self.data.version)
            .append_pair("target", &self.target_data.target)
            .append_pair(
                "agent",
                concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            )
            .append_pair("status", status.as_str());
        debug!("Sending installation report to quickinstall ({url})");

        self.quickinstall
            .client
            .post(url, &[], Bytes::new())
            .await?;

        Ok(())
    }
}

/// Returns the `file:` field of a trusted comment written by `minisign -S`,
/// such as `timestamp:1757327413\tfile:ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz\thashed`.
fn signed_file_name(trusted_comment: &str) -> Option<&str> {
    trusted_comment
        .split('\t')
        .find_map(|field| field.strip_prefix("file:"))
}

#[cfg(test)]
mod test {
    use super::{CompactString, get_quickinstall_supported_targets, signed_file_name};
    use binstalk_downloader::remote::Client;
    use std::num::NonZeroU16;

    /// Mark this as an async fn so that you won't accidentally use it in
    /// sync context.
    async fn create_client() -> Client {
        Client::new(
            concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            None,
            false,
            Default::default(),
            NonZeroU16::new(10).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap()
    }

    #[tokio::test]
    async fn test_get_quickinstall_supported_targets() {
        let supported_targets = get_quickinstall_supported_targets(&create_client().await)
            .await
            .unwrap();

        [
            "x86_64-pc-windows-msvc",
            "x86_64-apple-darwin",
            "aarch64-apple-darwin",
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "aarch64-unknown-linux-gnu",
            "aarch64-unknown-linux-musl",
            "aarch64-pc-windows-msvc",
            "armv7-unknown-linux-musleabihf",
            "armv7-unknown-linux-gnueabihf",
        ]
        .into_iter()
        .for_each(|known_supported_target| {
            supported_targets
                .binary_search(&CompactString::new(known_supported_target))
                .unwrap();
        });
    }

    #[test]
    fn test_signed_file_name() {
        assert_eq!(
            signed_file_name(
                "timestamp:1757327413\tfile:ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz\thashed"
            ),
            Some("ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz")
        );
        assert_eq!(
            signed_file_name("timestamp:1555779966\tfile:test"),
            Some("test")
        );
        assert_eq!(signed_file_name("timestamp:1555779966"), None);
        assert_eq!(signed_file_name("my file:x.tar.gz"), None);
    }
}
