//! Resolves and installs a crate with the real crates.io and GitHub urls,
//! answered from memory by a [`FakeRemote`].

use std::{
    env::temp_dir,
    sync::{Arc, Mutex},
    time::Duration,
};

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
use binstalk_types::{
    crate_info::CrateInfo,
    downloader::ErrorKind,
    errors::Result,
    fs::{TempDir, WriteDir},
};
use compact_str::CompactString;
use flate2::{Compression, write::GzEncoder};
use sha2::{Digest, Sha256};
use tracing_subscriber::fmt::{MakeWriter, format::FmtSpan};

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
    let asset = format!("/o/demo/releases/download/v1.2.3/demo-{target}-v1.2.3.tgz");
    let assets = format!(r#"<a href="{asset}">"#);

    registry(
        "https://index.crates.io",
        "https://static.crates.io/crates",
        &manifest("https://github.com/o/demo", ""),
    )
    .content("https://github.com/o/demo", "")
    .content("https://github.com/o/demo.git/git-upload-pack", TAGS)
    .content(
        "https://github.com/o/demo/releases/expanded_assets/v1.2.3",
        assets,
    )
    .content(format!("https://github.com{asset}"), tgz(bin, BIN))
}

/// The answer of a git server to listing the tags: only `v1.2.3`.
const TAGS: &str = "003e0000000000000000000000000000000000000000 refs/tags/v1.2.3\n0000";

/// The manifest of `demo` 1.2.3 in `repo`, with `metadata`.
fn manifest(repo: &str, metadata: &str) -> String {
    format!(
        r#"
[package]
name = "demo"
version = "1.2.3"
repository = "{repo}"
{metadata}
[[bin]]
name = "demo"
path = "src/main.rs"
"#
    )
}

/// Answers for `demo` 1.2.3 with `manifest`, from the sparse registry at
/// `index` with its crates at `dl`.
fn registry(index: &str, dl: &str, manifest: &str) -> FakeRemote {
    let krate = tgz("demo-1.2.3/Cargo.toml", manifest.as_bytes());
    let checksum: String = Sha256::digest(&krate)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let index_entry = format!(
        r#"{{"name":"demo","vers":"1.2.3","deps":[],"cksum":"{checksum}","features":{{}},"yanked":false}}"#
    );

    FakeRemote::default()
        .content(
            format!("{index}/config.json"),
            format!(r#"{{"dl":"{dl}"}}"#),
        )
        .content(format!("{index}/de/mo/demo"), index_entry)
        .content(format!("{dl}/demo/1.2.3/download"), krate)
}

/// Installs `bins` of `demo` for `target`, whose package has `bin`, and checks what is
/// installed and recorded.
async fn install_demo(target: &str, bin: &str, bins: Option<Vec<CompactString>>) {
    let client = Arc::new(pages(target, bin));
    let registry = Registry::crates_io_sparse_registry();
    let (installed, info) = install(client.clone(), None, registry, &[target], bin, bins)
        .await
        .unwrap();
    assert_eq!(installed, BIN);
    assert_eq!(info.bins, [bin]);

    // No more requests than these, so that a change can't quietly add one.
    let asset =
        format!("https://github.com/o/demo/releases/download/v1.2.3/demo-{target}-v1.2.3.tgz");
    assert_eq!(client.requests(), [&RELEASE[..], &[&asset]].concat());
}

/// The requests up to the assets of the release of `demo` 1.2.3.
const RELEASE: [&str; 6] = [
    "https://index.crates.io/config.json",
    "https://index.crates.io/de/mo/demo",
    "https://static.crates.io/crates/demo/1.2.3/download",
    // The repository exists, its tags, and the assets of the release.
    "https://github.com/o/demo",
    "https://github.com/o/demo.git/git-upload-pack",
    "https://github.com/o/demo/releases/expanded_assets/v1.2.3",
];

/// Resolves and installs `bins` of `demo` for the first of `targets` with a package
/// from `registry`, with the GitHub `token`, and returns what is installed as `bin` and
/// the record.
async fn install(
    client: Arc<FakeRemote>,
    token: Option<&str>,
    registry: Registry,
    targets: &[&str],
    bin: &str,
    bins: Option<Vec<CompactString>>,
) -> Result<(Vec<u8>, CrateInfo)> {
    let fs = NativeFs::default();
    let root = fs.create_temp_dir("test", &temp_dir(), false).unwrap();
    let install_path = root.path().join("bin");
    let install_dir = fs.write_dir(&install_path);
    install_dir.create_dir_all(&install_path).unwrap();

    let bin_finder = BinFinder {
        install_path: install_path.clone(),
        versioned: false,
    };
    let token = token.map(|token| Box::<str>::from(token).into());
    let fetcher = GhCrateMeta::new(
        client.clone(),
        Arc::new(LazyGhApiClient::new(client.clone(), token)),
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
        desired_targets: get_desired_targets(Some(targets.iter().map(|&t| t.into()).collect())),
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
        registry: ResolvedRegistry::new(registry, None),
        maximum_resolution_timeout: Duration::from_secs(10),
    });

    let resolution = resolve(opts.clone(), "demo".parse().unwrap(), None, None).await?;
    let Resolution::Fetch(fetch) = resolution else {
        panic!("no package to fetch");
    };
    let info = fetch.install(InstallRoot::new(&opts, &install_dir).unwrap())?;

    Ok((opts.fs.read(&install_path.join(bin)).unwrap(), info))
}

/// For targets without a package in the release, the list of its assets is
/// the last request, and they share all of them.
#[tokio::test(flavor = "multi_thread")]
async fn no_requests_past_the_assets_without_a_package() {
    let client = Arc::new(pages("x86_64-unknown-linux-gnu", "demo"));
    let registry = Registry::crates_io_sparse_registry();
    let targets = ["aarch64-apple-darwin", "x86_64-apple-darwin"];
    install(client.clone(), None, registry, &targets, "demo", None)
        .await
        .unwrap_err();
    assert_eq!(client.requests(), RELEASE);
}

/// A private repository takes two API queries, whatever the number of targets, and the
/// download from the API.
#[tokio::test(flavor = "multi_thread")]
async fn requests_for_a_private_repository() {
    const GRAPHQL: &str = "https://api.github.com/graphql";
    const ASSET: &str = "https://api.github.com/repos/o/demo/releases/assets/1";

    let targets = ["x86_64-unknown-linux-gnu", "x86_64-unknown-linux-musl"];
    // Answers both queries: whether it is private, and the assets of the release.
    let answer = format!(
        r#"{{"data":{{"repository":{{"owner":{{"login":"o"}},"name":"demo","private":true,
        "release":{{"releaseAssets":{{
            "nodes":[{{"name":"demo-{}-v1.2.3.tgz","url":"{ASSET}"}}],
            "pageInfo":{{"endCursor":null,"hasNextPage":false}}}}}}}}}}}}"#,
        targets[1]
    );
    // github.com has no page of it.
    let client = registry(
        "https://index.crates.io",
        "https://static.crates.io/crates",
        &manifest("https://github.com/o/demo", ""),
    )
    .content("https://github.com/o/demo.git/git-upload-pack", TAGS)
    .content(GRAPHQL, answer)
    .content(ASSET, tgz("demo", BIN));
    let client = Arc::new(client);

    let registry = Registry::crates_io_sparse_registry();
    install(
        client.clone(),
        Some("token"),
        registry,
        &targets,
        "demo",
        None,
    )
    .await
    .unwrap();
    let [index, entry, krate, page, tags, _] = RELEASE;
    assert_eq!(
        client.requests(),
        [index, entry, krate, page, GRAPHQL, tags, GRAPHQL, ASSET]
    );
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

/// Credentials in the urls of the registry, its crates, the repository and
/// `pkg-url` show in no log line and no error, from resolving to installing,
/// whether the package is found or not.
#[tokio::test(flavor = "multi_thread")]
async fn no_credentials_in_logs_or_errors() {
    const SECRETS: [&str; 3] = ["CANARY-USER", "CANARY-PASSWORD", "CANARY-QUERY"];

    static LOGS: Mutex<Vec<u8>> = Mutex::new(Vec::new());

    // Global, as the install runs on other threads too. The other tests only
    // add lines without secrets.
    tracing::subscriber::set_global_default(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            // Also the spans without a line in them.
            .with_span_events(FmtSpan::NEW)
            .with_writer(|| LOGS.make_writer())
            .finish(),
    )
    .unwrap();

    let target = "x86_64-unknown-linux-gnu";
    let creds = "CANARY-USER:CANARY-PASSWORD@";
    let index = format!("https://{creds}index.example");
    let repo = format!("https://{creds}git.example/o/demo");
    let remote = |manifest: &str| {
        registry(
            &index,
            &format!("https://{creds}static.example/crates"),
            manifest,
        )
        .content(&repo, "")
    };
    let sparse = || format!("sparse+{index}/").parse::<Registry>().unwrap();

    // Found.
    let with_pkg_url = manifest(
        &repo,
        r#"
[package.metadata.binstall]
pkg-url = "{ repo }/releases/download/v{ version }/{ name }-{ target }.tgz?CANARY-QUERY"
pkg-fmt = "tgz"
bin-dir = "{ bin }{ binary-ext }"
"#,
    );
    let asset = format!("{repo}/releases/download/v1.2.3/demo-{target}.tgz?CANARY-QUERY");
    let client = Arc::new(remote(&with_pkg_url).content(&asset, tgz("demo", BIN)));
    let (installed, _) = install(client.clone(), None, sparse(), &[target], "demo", None)
        .await
        .unwrap();
    assert_eq!(installed, BIN);
    // The urls with the secrets were asked for.
    let requests = client.requests().join("\n");
    for host in ["index.example", "static.example", "git.example"] {
        assert!(requests.contains(&format!("{creds}{host}")), "{requests}");
    }

    // Not found: no connection to `pkg-url`, not at one `pkg-fmt` is guessed from, not
    // on GitHub, for a repository on an unknown host, and with no registry at all.
    let guessed = manifest(
        &repo,
        &format!(
            r#"
[package.metadata.binstall]
pkg-url = "https://{creds}dl.example/{{ name }}-{{ target }}.tgz"
"#
        ),
    );
    let github = format!("https://{creds}github.com/o/demo");
    let mut shown = Vec::new();
    for client in [
        remote(&with_pkg_url).error(&asset, ErrorKind::Connect),
        remote(&guessed),
        remote(&manifest(&github, "")).content(&github, ""),
        remote(&manifest(&repo, "")),
        FakeRemote::default(),
    ] {
        let err = install(Arc::new(client), None, sparse(), &[target], "demo", None)
            .await
            .unwrap_err();
        shown.push(format!("{err}\n{err:?}"));
    }

    let logs = String::from_utf8(LOGS.lock().unwrap().clone()).unwrap();
    // Else the check below would pass without them.
    for line in [
        "able to guess",
        "Unknown repository",
        "?<redacted>: Connect",
        "Listing tags at: 'https://<redacted>@github.com",
    ] {
        assert!(logs.contains(line), "{line} not in:\n{logs}");
    }
    for text in [&logs].into_iter().chain(&shown) {
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} in:\n{text}");
        }
    }
}
