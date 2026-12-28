//! Resolves and installs a crate with the real crates.io and GitHub urls,
//! answered from memory by a [`FakeRemote`].

use std::{env::temp_dir, sync::Arc, time::Duration};

use binstalk::{
    fs::NativeFs,
    get_desired_targets,
    helpers::jobserver_client::LazyJobserverClient,
    ops::{
        InstallRoot, Options,
        resolve::{Resolution, resolve},
    },
    registry::{Registry, ResolvedRegistry},
};
use binstalk_bins::BinFinder;
use binstalk_downloader::fake_remote::FakeRemote;
use binstalk_fetchers::{FetchContext, GhCrateMeta, SignaturePolicy};
use binstalk_git_repo_api::gh_api_client::LazyGhApiClient;
use binstalk_types::fs::{TempDir, WriteDir};
use compact_str::CompactString;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};

const BIN: &[u8] = b"#!/bin/sh\necho hi\n";

/// A `.tar.gz` with the one file `path`.
fn tgz(path: &str, content: &[u8]) -> Vec<u8> {
    let mut header = tar::Header::new_gnu();
    header.set_mode(0o755);
    header.set_size(content.len() as u64);
    let mut tar = tar::Builder::new(GzEncoder::new(Vec::new(), Compression::fast()));
    tar.append_data(&mut header, path, content).unwrap();
    tar.into_inner().unwrap().finish().unwrap()
}

/// The pages of crates.io and GitHub for `demo` 1.2.3 and its release, with `bin`
/// for `target`.
fn pages(target: &str, bin: &str) -> FakeRemote {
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

    let asset = format!("/o/demo/releases/download/v1.2.3/demo-{target}-v1.2.3.tgz");
    let assets = format!(r#"<a href="{asset}">"#);

    FakeRemote::default()
        .content(
            "https://index.crates.io/config.json",
            r#"{"dl":"https://static.crates.io/crates"}"#,
        )
        .content("https://index.crates.io/de/mo/demo", index)
        .content("https://static.crates.io/crates/demo/1.2.3/download", krate)
        .content("https://github.com/o/demo", "")
        .content(
            "https://github.com/o/demo/releases/expanded_assets/v1.2.3",
            assets,
        )
        .content(format!("https://github.com{asset}"), tgz(bin, BIN))
}

/// Installs `bins` of `demo` for `target`, whose package has `bin`, and checks what is
/// installed and recorded.
async fn install_demo(target: &str, bin: &str, bins: Option<Vec<CompactString>>) {
    let client = Arc::new(pages(target, bin));
    let fs = NativeFs::default();
    let root = fs.create_temp_dir("test", &temp_dir(), false).unwrap();
    let install_path = root.path().join("bin");
    let install_dir = fs.write_dir(&install_path);
    install_dir.create_dir_all(&install_path).unwrap();

    let bin_finder = BinFinder {
        install_path: install_path.clone(),
        versioned: false,
    };
    let fetcher = GhCrateMeta::new(
        client.clone(),
        Arc::new(LazyGhApiClient::new(client.clone(), None)),
        Arc::new(FetchContext::new(Arc::new(root))),
        SignaturePolicy::IfPresent,
    );

    let opts = Arc::new(Options {
        fs: Arc::new(fs),
        dry_run: false,
        force: false,
        quiet: false,
        locked: false,
        no_track: true,
        cargo_toml_fetch_override: None,
        cli_overrides: Default::default(),
        binstall_version: "1.0.0".parse().unwrap(),
        desired_targets: get_desired_targets(Some(vec![target.into()])),
        fetchers: vec![Arc::new(fetcher)],
        find_bins: Arc::new(bin_finder),
        cargo_install_fallback: false,
        bins,
        features: None,
        no_default_features: false,
        all_features: false,
        has_overriden_install_path: true,
        cargo_root: None,
        cargo_install_registry: None,
        cargo_install_index: None,
        cargo: "cargo".into(),
        path_env: None,
        pathext_env: None,
        jobserver_client: LazyJobserverClient::new(),
        client,
        registry: ResolvedRegistry::new(Registry::crates_io_sparse_registry(), None),
        maximum_resolution_timeout: Duration::from_secs(10),
    });

    let resolution = resolve(opts.clone(), "demo".parse().unwrap(), None, None)
        .await
        .unwrap();
    let Resolution::Fetch(fetch) = resolution else {
        panic!("no package to fetch");
    };
    let info = fetch
        .install(InstallRoot::new(&opts, &install_dir).unwrap())
        .unwrap();

    assert_eq!(opts.fs.read(&install_path.join(bin)).unwrap(), BIN);
    assert_eq!(info.bins, [bin]);
}

#[tokio::test(flavor = "multi_thread")]
async fn resolves_and_installs_without_a_network() {
    install_demo("x86_64-unknown-linux-gnu", "demo", None).await;
}

/// `--bin demo` installs `demo.exe` for Windows.
#[tokio::test(flavor = "multi_thread")]
async fn records_the_requested_bin_with_its_extension() {
    let bins = Some(vec!["demo".into()]);
    install_demo("x86_64-pc-windows-msvc", "demo.exe", bins).await;
}
