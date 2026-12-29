//! Requests to github.com itself instead of its API: they don't count against
//! the API rate limit, which is 60 requests per hour per IP address without a
//! token.
//!
//! They only work for public repositories, github.com answers 404 for a
//! private one without the user's cookies.

use std::collections::HashSet;

use compact_str::CompactString;
use url::Url;

use super::{GhRelease, GhReleaseArtifact, GhRepo};

fn github_com() -> Url {
    Url::parse("https://github.com/").expect("Literal provided must be a valid url")
}

/// The page github.com loads the asset list of a release from when showing it.
pub(crate) fn asset_list_url(
    GhRelease {
        repo: GhRepo { owner, repo },
        tag,
    }: &GhRelease,
) -> Url {
    let mut url = github_com();
    url.path_segments_mut()
        .expect("https url can be a base")
        .extend([owner.as_str(), repo, "releases", "expanded_assets", tag]);
    url
}

/// The names of all assets of `release`, from its [`asset_list_url`].
///
/// The page is not documented, so `None` if it doesn't look like expected:
/// github.com may have changed it.
pub(crate) fn asset_names(release: &GhRelease, html: &str) -> Option<HashSet<CompactString>> {
    let github_com = github_com();
    let links = html
        .split("href=\"")
        .skip(1)
        .filter_map(|rest| github_com.join(rest.split_once('"')?.0).ok());

    let names: HashSet<_> = links
        .clone()
        .filter_map(|link| GhReleaseArtifact::try_extract_from_url(&link))
        .filter(|artifact| artifact.release == *release)
        .map(|artifact| artifact.artifact_name)
        .collect();

    // github.com lists the source code archives for every release, and also
    // for a tag without one. If it links to assets, it isn't the way expected
    // for this release.
    let has_no_assets = || {
        !html.contains("/releases/download/")
            && links.clone().any(|link| {
                link.path().contains("/archive/refs/tags/")
                    && GhRepo::try_extract_from_url(&link).as_ref() == Some(&release.repo)
            })
    };
    (!names.is_empty() || has_no_assets()).then_some(names)
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn test_asset_list_url() {
        let release = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("rustsec"),
                repo: CompactString::const_new("rustsec"),
            },
            tag: CompactString::const_new("cargo-audit/v0.17.6"),
        };

        assert_eq!(
            asset_list_url(&release).as_str(),
            "https://github.com/rustsec/rustsec/releases/expanded_assets/cargo-audit%2Fv0.17.6"
        );
    }

    fn cargo_audit() -> GhRelease {
        GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("rustsec"),
                repo: CompactString::const_new("rustsec"),
            },
            tag: CompactString::const_new("cargo-audit/v0.17.6"),
        }
    }

    fn gh_release(owner: &'static str, repo: &'static str, tag: &'static str) -> GhRelease {
        GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new(owner),
                repo: CompactString::const_new(repo),
            },
            tag: CompactString::const_new(tag),
        }
    }

    /// [`asset_names`], sorted.
    fn listed(release: &GhRelease, html: &str) -> Option<Vec<CompactString>> {
        let mut names: Vec<_> = asset_names(release, html)?.into_iter().collect();
        names.sort();
        Some(names)
    }

    /// An asset list item as github.com writes it.
    fn asset_link(path: &str) -> String {
        format!(
            r#"<li><div><a href="{path}" rel="nofollow" data-turbo="false" class="wb-break-all"></div></li>"#
        )
    }

    #[test]
    fn test_release_asset_list_cargo_quickinstall() {
        // A tag with `+`: percent-encoded in the tag, not in the name.
        let release = gh_release(
            "cargo-bins",
            "cargo-quickinstall",
            "cargo-c-0.10.26+cargo-0.100.0",
        );
        let html = [
            "/cargo-bins/cargo-quickinstall/releases/download/cargo-c-0.10.26%2Bcargo-0.100.0/cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz",
            "/cargo-bins/cargo-quickinstall/releases/download/cargo-c-0.10.26%2Bcargo-0.100.0/cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz.sig",
            "/cargo-bins/cargo-quickinstall/archive/refs/tags/cargo-c-0.10.26+cargo-0.100.0.zip",
            "/cargo-bins/cargo-quickinstall/archive/refs/tags/cargo-c-0.10.26+cargo-0.100.0.tar.gz",
        ]
        .map(asset_link)
        .concat();
        assert_eq!(
            listed(&release, &html).unwrap(),
            [
                "cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz",
                "cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz.sig",
            ]
        );

        // A tag that is a prefix of another one.
        let release = gh_release("cargo-bins", "cargo-quickinstall", "ripgrep-14.1.1");
        let html = [
            "/cargo-bins/cargo-quickinstall/releases/download/ripgrep-14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz",
            "/cargo-bins/cargo-quickinstall/releases/download/ripgrep-14.1.10/ripgrep-14.1.10-x86_64-unknown-linux-musl.tar.gz",
            "/cargo-bins/cargo-quickinstall/archive/refs/tags/ripgrep-14.1.1.tar.gz",
        ]
        .map(asset_link)
        .concat();
        assert_eq!(
            listed(&release, &html).unwrap(),
            ["ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz",]
        );
    }

    #[test]
    fn test_release_asset_list_cargo_binstall() {
        let release = gh_release("cargo-bins", "cargo-binstall", "v1.28.0");
        let html = [
            "/cargo-bins/cargo-binstall/releases/download/v1.28.0/cargo-binstall-aarch64-apple-darwin.full.zip",
            "/cargo-bins/cargo-binstall/releases/download/v1.28.0/cargo-binstall-aarch64-apple-darwin.full.zip.sig",
            "/cargo-bins/cargo-binstall/releases/download/v1.28.0/cargo-binstall-x86_64-unknown-linux-musl.tgz",
            "/cargo-bins/cargo-binstall/releases/download/v1.28.0/minisign.pub",
            "/cargo-bins/cargo-binstall/archive/refs/tags/v1.28.0.zip",
            "/cargo-bins/cargo-binstall/archive/refs/tags/v1.28.0.tar.gz",
        ]
        .map(asset_link)
        .concat();
        assert_eq!(
            listed(&release, &html).unwrap(),
            [
                "cargo-binstall-aarch64-apple-darwin.full.zip",
                "cargo-binstall-aarch64-apple-darwin.full.zip.sig",
                "cargo-binstall-x86_64-unknown-linux-musl.tgz",
                "minisign.pub",
            ]
        );

        // The repository in `Cargo.toml` in other case.
        let other_case = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("Cargo-Bins"),
                repo: CompactString::const_new("CARGO-BINSTALL"),
            },
            tag: release.tag.clone(),
        };
        let html = asset_link(
            "/cargo-bins/cargo-binstall/releases/download/v1.28.0/cargo-binstall-x86_64-unknown-linux-musl.tgz",
        );
        assert_eq!(
            listed(&other_case, &html).unwrap(),
            ["cargo-binstall-x86_64-unknown-linux-musl.tgz",]
        );
    }

    #[test]
    fn test_release_asset_list_unexpected() {
        // A repository that moved: github.com links to the new owner.
        let moved = gh_release("alsuren", "cargo-quickinstall", "ripgrep-14.1.1");
        let html = [
            "/cargo-bins/cargo-quickinstall/releases/download/ripgrep-14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz",
            "/cargo-bins/cargo-quickinstall/archive/refs/tags/ripgrep-14.1.1.tar.gz",
        ]
        .map(asset_link)
        .concat();
        assert!(asset_names(&moved, &html).is_none());

        // Only the assets of another release.
        let release = gh_release("cargo-bins", "cargo-binstall", "v1.28.0");
        let html = [
            "/cargo-bins/cargo-binstall/releases/download/v1.27.0/cargo-binstall-x86_64-unknown-linux-musl.tgz",
            "/cargo-bins/cargo-binstall/archive/refs/tags/v1.28.0.tar.gz",
        ]
        .map(asset_link)
        .concat();
        assert!(asset_names(&release, &html).is_none());

        // An error page, or a login page.
        let html = r#"<html><body><a href="/login">Sign in</a></body></html>"#;
        assert!(asset_names(&release, html).is_none());
    }

    #[test]
    fn test_release_asset_list() {
        let release = cargo_audit();

        // Shortened from what github.com serves.
        let html = r#"
<a href="/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/cargo-audit-x86_64-unknown-linux-musl-v0.17.6.tgz" rel="nofollow" data-turbo="false" data-view-component="true" class="Truncate">
<a href="/RustSec/RUSTSEC/releases/download/cargo-audit%2Fv0.17.6/other-case.zip" rel="nofollow">
<a href="/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/signed.tgz.sig" rel="nofollow">
<a href="/rustsec/rustsec/releases/download/v0.17.6/other-tag.tgz" rel="nofollow">
<a href="/rustsec/rustsec/archive/refs/tags/cargo-audit/v0.17.6.zip" rel="nofollow">
<a href="/rustsec/rustsec/archive/refs/tags/cargo-audit/v0.17.6.tar.gz" rel="nofollow">
<a href="https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/absolute.tgz">
<a href="/rustsec/other/releases/download/cargo-audit%2Fv0.17.6/other-repo.tgz">
<a href="/other/rustsec/releases/download/cargo-audit%2Fv0.17.6/other-owner.tgz">
<a href="/xrustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/longer-owner.tgz">
<span>/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/not-a-link.tgz"</span>
"#;

        assert_eq!(
            listed(&release, html).unwrap(),
            [
                "absolute.tgz",
                "cargo-audit-x86_64-unknown-linux-musl-v0.17.6.tgz",
                "other-case.zip",
                "signed.tgz.sig",
            ]
        );
    }

    #[test]
    fn test_release_asset_list_empty() {
        let release = cargo_audit();

        // A tag without a release, or a release without assets.
        let html = r#"
<a href="/rustsec/rustsec/archive/refs/tags/cargo-audit/v0.17.6.zip" rel="nofollow">
<a href="/rustsec/rustsec/archive/refs/tags/cargo-audit/v0.17.6.tar.gz" rel="nofollow">
"#;
        assert_eq!(asset_names(&release, html), Some(HashSet::new()));

        // Not an asset list: github.com may have changed it.
        assert!(asset_names(&release, "").is_none());
        assert!(
            asset_names(
                &release,
                r#"<a href="/rustsec/other/archive/refs/tags/cargo-audit/v0.17.6.tar.gz">"#
            )
            .is_none()
        );

        // Asset links not the way expected for this release, e.g. the tag
        // encoded differently: they may be its assets.
        assert!(
            asset_names(
                &release,
                r#"<a href="/rustsec/rustsec/releases/download/cargo-audit/v0.17.6/a.tgz">
<a href="/rustsec/rustsec/archive/refs/tags/cargo-audit/v0.17.6.tar.gz">"#
            )
            .is_none()
        );
    }
}
