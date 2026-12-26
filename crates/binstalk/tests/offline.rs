//! Resolves and installs a crate with the real crates.io and GitHub urls,
//! answered from memory by a [`Remote`].

use std::{
    collections::HashMap,
    env::temp_dir,
    future::ready,
    sync::Arc,
    time::{Duration, SystemTime},
};

use binstalk::{
    fetchers::{FetchContext, Fetcher, GhCrateMeta, SignaturePolicy},
    fs::NativeFs,
    get_desired_targets,
    helpers::{jobserver_client::LazyJobserverClient, lazy_gh_api_client::LazyGhApiClient},
    ops::{
        InstallRoot, Options,
        resolve::{Resolution, resolve},
    },
    registry::{Registry, ResolvedRegistry},
};
use binstalk_downloader::download::{Download, ExtractDir, UnpackLimit};
use binstalk_types::{
    PackageFiles,
    cargo_toml_binstall::PkgFmt,
    downloader::{
        ArchiveVisitor, BoxFuture, Bytes, DataVerifier, Downloader, ErrorKind, Git, Remote,
        RequestBuilder, Response, Url,
    },
    errors::{Error, Exn, Result},
    fs::{TempDir, WriteDir},
    message,
};
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

const TARGET: &str = "x86_64-unknown-linux-gnu";
const BIN: &[u8] = b"#!/bin/sh\necho hi\n";

/// Has a body for each of the urls, and [`ErrorKind::NotFound`] for all others.
#[derive(Debug)]
struct Pages(HashMap<String, Bytes>);

/// A request, which already knows its answer.
struct PageRequest(Result<Page>);

/// The body, until it is read.
struct Page(Option<Bytes>);

impl RequestBuilder for PageRequest {
    fn header(self: Box<Self>, _: &str, _: &str) -> Box<dyn RequestBuilder> {
        self
    }

    fn sensitive_header(self: Box<Self>, _: &str, _: &str) -> Box<dyn RequestBuilder> {
        self
    }

    fn basic_auth(self: Box<Self>, _: &str, _: &str) -> Box<dyn RequestBuilder> {
        self
    }

    fn bearer_auth(self: Box<Self>, _: &str) -> Box<dyn RequestBuilder> {
        self
    }

    fn send(self: Box<Self>) -> BoxFuture<'static, Result<Box<dyn Response>>> {
        Box::pin(ready(self.0.map(|page| Box::new(page) as _)))
    }
}

impl Response for Page {
    fn last_modified(&self) -> Option<SystemTime> {
        None
    }

    fn retry_after(&self) -> Option<Duration> {
        None
    }

    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(ready(Ok(self.0.take())))
    }
}

impl Remote for Pages {
    fn get(&self, url: Url) -> Box<dyn RequestBuilder> {
        Box::new(PageRequest(match self.0.get(url.as_str()) {
            Some(body) => Ok(Page(Some(body.clone()))),
            None => Err(Exn::from(message!("no page for {url}"))),
        }))
    }

    fn post(&self, url: Url, _: Bytes) -> Box<dyn RequestBuilder> {
        Box::new(PageRequest(Err(Exn::from(message!("can't post to {url}")))))
    }

    fn error_kind(&self, _: &Error) -> Option<ErrorKind> {
        Some(ErrorKind::NotFound)
    }

    fn is_mirrored(&self, _: &Url) -> bool {
        false
    }

    fn get_redirected_final_url(&self, url: Url, _: bool) -> BoxFuture<'_, Result<Url>> {
        Box::pin(async {
            self.get(url.clone()).send().await?;
            Ok(url)
        })
    }

    fn git(&self) -> Option<Arc<dyn Git>> {
        None
    }
}

impl Downloader for Pages {
    fn visit<'a>(
        &'a self,
        response: Box<dyn Response>,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(Download::from_remote(response, data_verifier).and_visit(fmt, visitor))
    }

    fn extract<'a>(
        &'a self,
        response: Box<dyn Response>,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>> {
        Box::pin(async move {
            let dir = ExtractDir::new(dir, UnpackLimit::DEFAULT);
            let dir = Download::from_remote(response, data_verifier)
                .and_extract(fmt, dir)
                .await?;
            Ok(Arc::new(dir.into_extracted_files()) as _)
        })
    }
}

/// A `.tar.gz` with the one file `path`.
fn tgz(path: &str, content: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(content.len() as u64);
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    tar.append_data(&mut header, path, content).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// The pages of crates.io and GitHub for `demo` 1.2.3 and its release.
fn pages() -> Pages {
    let manifest = r#"
[package]
name = "demo"
version = "1.2.3"
repository = "https://github.com/o/demo"

[[bin]]
name = "demo"
path = "src/main.rs"
"#;
    let krate = tgz("demo-1.2.3/Cargo.toml", manifest.as_bytes());
    let checksum: String = Sha256::digest(&krate)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let index = format!(
        r#"{{"name":"demo","vers":"1.2.3","deps":[],"cksum":"{checksum}","features":{{}},"yanked":false}}"#
    );

    let asset = format!("/o/demo/releases/download/v1.2.3/demo-{TARGET}-v1.2.3.tgz");
    let assets = format!(r#"<a href="{asset}">"#);

    Pages(
        [
            (
                "https://index.crates.io/config.json",
                br#"{"dl":"https://static.crates.io/crates"}"#.to_vec(),
            ),
            ("https://index.crates.io/de/mo/demo", index.into_bytes()),
            ("https://static.crates.io/crates/demo/1.2.3/download", krate),
            ("https://github.com/o/demo", Vec::new()),
            (
                "https://github.com/o/demo/releases/expanded_assets/v1.2.3",
                assets.into_bytes(),
            ),
            (&format!("https://github.com{asset}"), tgz("demo", BIN)),
        ]
        .map(|(url, body)| (url.to_owned(), body.into()))
        .into(),
    )
}

#[tokio::test(flavor = "multi_thread")]
async fn resolves_and_installs_without_a_network() {
    let client = Arc::new(pages());
    let fs = NativeFs::default();
    let root = fs.create_temp_dir("test", &temp_dir(), false).unwrap();
    let install_path = root.path().join("bin");
    let install_dir = fs.write_dir(&install_path);
    install_dir.create_dir_all(&install_path).unwrap();

    let opts = Arc::new(Options {
        fs: Arc::new(fs),
        no_symlinks: true,
        dry_run: false,
        force: false,
        quiet: false,
        locked: false,
        no_track: true,
        cargo_toml_fetch_override: None,
        cli_overrides: Default::default(),
        binstall_version: "1.0.0".parse().unwrap(),
        desired_targets: get_desired_targets(Some(vec![TARGET.into()])),
        resolvers: vec![GhCrateMeta::new],
        cargo_install_fallback: false,
        bins: None,
        features: None,
        no_default_features: false,
        all_features: false,
        install_path: install_path.clone(),
        has_overriden_install_path: true,
        cargo_root: None,
        cargo_install_registry: None,
        cargo_install_index: None,
        cargo: "cargo".into(),
        path_env: None,
        pathext_env: None,
        gh_api_client: LazyGhApiClient::new(client.clone(), None),
        jobserver_client: LazyJobserverClient::new(),
        client,
        registry: ResolvedRegistry::new(Registry::crates_io_sparse_registry(), None),
        signature_policy: SignaturePolicy::IfPresent,
        disable_telemetry: true,
        maximum_resolution_timeout: Duration::from_secs(10),
        fetch_context: Arc::new(FetchContext::new(Arc::new(root))),
    });

    let resolution = resolve(opts.clone(), "demo".parse().unwrap(), None, None)
        .await
        .unwrap();
    let Resolution::Fetch(fetch) = resolution else {
        panic!("no package to fetch");
    };
    fetch
        .install(InstallRoot::new(&opts, &install_dir).unwrap())
        .unwrap();

    assert_eq!(opts.fs.read(&install_path.join("demo")).unwrap(), BIN);
}
