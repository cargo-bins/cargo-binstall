use std::{path::PathBuf, sync::Arc};

use binstalk::fs::NativeFs;
use binstalk_registry::WorkspaceRegistry;
use binstalk_types::registry::Registry;
use semver::VersionReq;

#[tokio::test(flavor = "multi_thread")]
async fn parse_meta() {
    let mut manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap());
    manifest_dir.push("tests/parse-meta.Cargo.toml");

    let registry = WorkspaceRegistry::new(manifest_dir, Arc::new(NativeFs::default()));
    let found = registry
        .find_crate("cargo-binstall-test", &VersionReq::STAR, None)
        .await
        .expect("Error parsing metadata")
        .unwrap();
    let manifest = found.manifest;

    assert_eq!(
        manifest.meta.pkg_url.as_deref().unwrap(),
        "{ repo }/releases/download/v{ version }/{ name }-{ target }.{ archive-format }"
    );

    let bins: Vec<_> = manifest.bins.iter().map(|bin| &*bin.name).collect();
    assert_eq!(bins, ["cargo-binstall"]);

    // Already installed.
    let found = registry
        .find_crate(
            "cargo-binstall-test",
            &VersionReq::STAR,
            Some(&manifest.version),
        )
        .await
        .unwrap();
    assert!(found.is_none(), "{found:?}");
}
