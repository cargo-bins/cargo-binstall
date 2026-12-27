//! Find out which release tags exist with one request to the git server of a
//! repository, on any git hosting website that speaks git protocol v2: GitHub,
//! GitLab, Codeberg (Forgejo) and so on.
//!
//! Unlike an API, it has no rate limit to spend. Protocol v2 lists only the
//! refs asked for, instead of the hundreds of kilobytes of all the refs of a
//! repository with a long history.

use std::{
    collections::HashSet,
    io::{self, Write},
};

use base64::{encoded_len, prelude::BASE64_STANDARD, write::EncoderStringWriter};
use binstalk_types::{
    downloader::PostRemote,
    errors::{OptionExt, Result},
    redact_url,
};
use compact_str::CompactString;
use gix_packetline::{
    PacketLineRef,
    blocking_io::encode,
    decode::{self, Stream},
};
use tracing::debug;
use url::Url;
use zeroize::Zeroizing;

use crate::{gh_api_client::classify, percent_decode};

/// A release tag of a git repository.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Ord, PartialOrd)]
pub struct ReleaseTag {
    /// The repository, see [`ReleaseTag::of_asset`].
    pub repo: Url,
    pub tag: CompactString,
}

impl ReleaseTag {
    /// The release `url` downloads an asset of, if it looks like one.
    ///
    /// Knows the release asset URLs of GitHub and Codeberg
    /// (`{repo}/releases/download/{tag}/…`) and GitLab
    /// (`{repo}/-/releases/{tag}/downloads/…`), on any host.
    ///
    /// The repository is written the same way for every asset of it: on
    /// github.com, which ignores the case of owner and repository names, in
    /// lower case.
    pub fn of_asset(url: &Url) -> Option<Self> {
        let path = url.path();
        let (repo_path, tag) = if let Some((repo_path, rest)) = path.split_once("/-/releases/") {
            let (tag, rest) = rest.split_once('/')?;
            (repo_path, rest.starts_with("downloads/").then_some(tag)?)
        } else {
            let (repo_path, rest) = path.split_once("/releases/download/")?;
            (repo_path, rest.split_once('/')?.0)
        };
        if repo_path.trim_matches('/').is_empty() {
            return None;
        }

        let mut repo = url.clone();
        repo.set_query(None);
        repo.set_fragment(None);
        if url.domain() == Some("github.com") {
            repo.set_path(&repo_path.to_ascii_lowercase());
        } else {
            repo.set_path(repo_path);
        }

        Some(Self {
            repo,
            tag: percent_decode(tag)?,
        })
    }
}

/// The tags [`list_tags`] was asked about, and which of them exist.
#[derive(Clone, Debug)]
pub struct RepoTags {
    asked: HashSet<CompactString>,
    existing: HashSet<CompactString>,
}

impl RepoTags {
    /// Whether `tag` exists, `None` if it was not asked about.
    pub fn exists(&self, tag: &str) -> Option<bool> {
        self.asked
            .contains(tag)
            .then(|| self.existing.contains(tag))
    }

    /// Add what `other` knows, about other tags.
    pub fn merge(&mut self, other: Self) {
        self.asked.extend(other.asked);
        self.existing.extend(other.existing);
    }
}

/// The URL git fetches `repo` from.
fn upload_pack_url(repo: &Url) -> Url {
    let mut url = repo.clone();
    url.set_query(None);
    url.set_fragment(None);

    let path = url.path().trim_end_matches('/');
    let path = if path.ends_with(".git") {
        format!("{path}/git-upload-pack")
    } else {
        format!("{path}.git/git-upload-pack")
    };
    url.set_path(&path);
    url
}

/// The git protocol v2 request listing the refs of `tags`, in pkt-lines.
///
/// Fails only for a tag too long for a pkt-line.
fn ls_refs_request<'a>(tags: impl IntoIterator<Item = &'a str>) -> io::Result<Vec<u8>> {
    let mut request = Vec::new();
    encode::data_to_write(b"command=ls-refs\n", &mut request)?;
    // Between the command and its arguments.
    encode::delim_to_write(&mut request)?;

    let mut line = Vec::new();
    for tag in tags {
        line.clear();
        writeln!(line, "ref-prefix refs/tags/{tag}")?;
        encode::data_to_write(&line, &mut request)?;
    }

    // The end of the request.
    encode::flush_to_write(&mut request)?;
    Ok(request)
}

/// The tag names in an `ls-refs` response, `None` if it is not one.
///
/// A `ref-prefix` matches every ref starting with it, so this may return more
/// tags than were asked for.
fn parse_ls_refs(mut response: &[u8]) -> Option<HashSet<CompactString>> {
    let mut tags = HashSet::new();
    loop {
        let Stream::Complete {
            line,
            bytes_consumed,
        } = decode::streaming(response).ok()?
        else {
            // Cut off before the flush packet that ends the list.
            return None;
        };
        response = &response[bytes_consumed..];

        if let Some(err) = line.check_error() {
            debug!("git server answered: {}", String::from_utf8_lossy(err.0));
            return None;
        }
        let line = match line {
            // The end of the list.
            PacketLineRef::Flush => return Some(tags),
            PacketLineRef::Data(line) => line,
            // Only used between sections, which an `ls-refs` response has
            // none of.
            PacketLineRef::Delimiter | PacketLineRef::ResponseEnd => return None,
        };

        // `<oid> <ref>`, followed by attributes only if they were asked for.
        let line = std::str::from_utf8(line).ok()?;
        let (oid, line) = line.trim_end_matches('\n').split_once(' ')?;
        if !oid.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let name = line.split(' ').next()?;
        if let Some(tag) = name.strip_prefix("refs/tags/") {
            tags.insert(tag.into());
        }
    }
}

/// The value of the `authorization` header with `user` and `password`.
fn basic_auth(user: &str, password: &str) -> Zeroizing<String> {
    const BASIC: &str = "Basic ";
    let len = encoded_len(user.len() + 1 + password.len(), true).expect("not too long");
    // Large enough not to grow, which would leave a copy behind.
    let mut header = Zeroizing::new(String::with_capacity(BASIC.len() + len));
    header.push_str(BASIC);
    let mut encoder = EncoderStringWriter::from_consumer(&mut *header, &BASE64_STANDARD);
    write!(encoder, "{user}:{password}").expect("a String takes any text");
    encoder.into_inner();
    header
}

/// Which of `tags` exist in the git repository `repo`, with one request,
/// authenticated with `credentials` (username, password) if any.
///
/// Fails if the request failed, e.g. for a private repository without
/// credentials or a server without protocol v2: then check each release some
/// other way.
pub async fn list_tags(
    client: &dyn PostRemote,
    repo: &Url,
    tags: HashSet<CompactString>,
    credentials: Option<(&str, &str)>,
) -> Result<RepoTags> {
    let url = upload_pack_url(repo);

    debug!("Listing tags at: '{}'", redact_url(url.as_str()));

    let body = ls_refs_request(tags.iter().map(|tag| tag.as_str()))?;
    let authorization = credentials.map(|(user, password)| basic_auth(user, password));
    let mut headers = vec![
        ("Git-Protocol", "version=2"),
        ("Content-Type", "application/x-git-upload-pack-request"),
    ];
    if let Some(authorization) = &authorization {
        headers.push(("Authorization", authorization));
    }
    let response = client
        .post(url, &headers, body.into())
        .await
        .map_err(|err| classify(client, err))?
        .bytes(None)
        .await?;

    let existing = parse_ls_refs(&response).ok_or_raise_simple_msg("not an ls-refs response")?;

    Ok(RepoTags {
        asked: tags,
        existing,
    })
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::gh_api_client::GhApiErrorExt;

    #[test]
    fn test_release_tag_of_asset() {
        let tag = |url| {
            ReleaseTag::of_asset(&Url::parse(url).unwrap())
                .map(|ReleaseTag { repo, tag }| (repo.to_string(), tag))
        };
        let some = |repo: &str, tag: &str| Some((repo.to_owned(), CompactString::from(tag)));

        assert_eq!(
            tag(
                "https://github.com/cargo-bins/cargo-binstall/releases/download/v1.28.0/cargo-binstall-x86_64-unknown-linux-gnu.tgz"
            ),
            some("https://github.com/cargo-bins/cargo-binstall", "v1.28.0")
        );
        // Another repository, written in another case.
        assert_eq!(
            tag(
                "https://github.com/Cargo-Bins/Cargo-QuickInstall/releases/download/ripgrep-14.1.1/ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz"
            ),
            some(
                "https://github.com/cargo-bins/cargo-quickinstall",
                "ripgrep-14.1.1"
            )
        );
        assert_eq!(
            tag(
                "https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/cargo-audit.tgz"
            ),
            some("https://github.com/rustsec/rustsec", "cargo-audit/v0.17.6")
        );
        assert_eq!(
            tag(
                "https://gitlab.com/group/sub/project/-/releases/v1.0.0/downloads/binaries/project.tgz"
            ),
            some("https://gitlab.com/group/sub/project", "v1.0.0")
        );
        assert_eq!(
            tag("https://codeberg.org/owner/repo/releases/download/v1.0.0/repo.tgz"),
            some("https://codeberg.org/owner/repo", "v1.0.0")
        );
        // Not a release asset.
        assert_eq!(
            tag("https://gitlab.com/group/project/-/releases/v1.0.0/evidence.json"),
            None
        );
        // No repository.
        assert_eq!(
            tag("https://example.com/releases/download/v1.28.0/cargo-binstall.tgz"),
            None
        );
        // Bitbucket has no tag in its download URLs.
        assert_eq!(
            tag("https://bitbucket.org/owner/repo/downloads/repo.tgz"),
            None
        );
    }

    #[test]
    fn test_basic_auth() {
        assert_eq!(*basic_auth("user", "pass"), "Basic dXNlcjpwYXNz");
    }

    #[test]
    fn test_upload_pack_url() {
        let url = |repo| upload_pack_url(&Url::parse(repo).unwrap()).to_string();

        assert_eq!(
            url("https://github.com/cargo-bins/cargo-binstall"),
            "https://github.com/cargo-bins/cargo-binstall.git/git-upload-pack"
        );
        assert_eq!(
            url("https://gitlab.com/group/sub/project.git/"),
            "https://gitlab.com/group/sub/project.git/git-upload-pack"
        );
    }

    #[test]
    fn test_ls_refs_request() {
        assert_eq!(
            ls_refs_request(["v1.28.0", "1.28.0"]).unwrap(),
            b"0014command=ls-refs\n00010021ref-prefix refs/tags/v1.28.0\n0020ref-prefix refs/tags/1.28.0\n0000"
        );
    }

    #[test]
    fn test_parse_ls_refs() {
        let tags = |response: &[u8]| {
            parse_ls_refs(response).map(|tags| {
                let mut tags: Vec<_> = tags.into_iter().collect();
                tags.sort();
                tags
            })
        };

        // From github.com, plus a tag starting with an asked for one.
        assert_eq!(
            tags(b"003f4b6fa09d0d1ef9740a0c332e31b9ae336f97efa0 refs/tags/v1.28.0\n0042a5c8f6e2d36c0dbf4f6a1e1dc2f1a5b0a6b7c8d9 refs/tags/v1.28.0-rc\n0000"),
            Some(vec!["v1.28.0".into(), "v1.28.0-rc".into()])
        );
        // From gitlab.com, with the attributes git asks for.
        assert_eq!(
            tags(b"006fb1c9d313fc57c7677eae3eb78bddb84bc360f056 refs/tags/v17.0.0 peeled:44feccdf3a5f65891017ef143a78c7a0d22bb63b\n0000"),
            Some(vec!["v17.0.0".into()])
        );
        // Only tags are asked for.
        assert_eq!(
            tags(b"00404b6fa09d0d1ef9740a0c332e31b9ae336f97efa0 refs/heads/v1.28.0\n0000"),
            Some(vec![])
        );
        assert_eq!(tags(b"0000"), Some(vec![]));
        assert_eq!(tags(b"000fERR not ok\n0000"), None);
        // Not an object id.
        assert_eq!(tags(b"0019xyz refs/tags/v1.0.0\n0000"), None);
        assert_eq!(tags(b"0009oops\n0000"), None);
        assert_eq!(tags(b"0001"), None);
        assert_eq!(tags(b"0002"), None);
        assert_eq!(tags(b"003f4b6fa09d0d1ef9740a0c332e31b9ae336f97efa0"), None);
        assert_eq!(tags(b""), None);
    }

    #[tokio::test]
    async fn test_list_tags() {
        let client = binstalk_downloader::remote::Client::new(
            concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            None,
            false,
            Default::default(),
            std::num::NonZeroU16::new(300).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap();
        let list_tags = |repo: &str, tags: &[&str]| {
            let repo = Url::parse(repo).unwrap();
            let tags = tags.iter().copied().map(CompactString::from).collect();
            let client = &client;
            async move { list_tags(client, &repo, tags, None).await }
        };

        let tags = list_tags(
            "https://github.com/cargo-bins/cargo-binstall",
            // We would never release anything older than v0.20.1
            &["v0.20.1", "v0.18.2"],
        )
        .await
        .unwrap();
        assert_eq!(tags.exists("v0.20.1"), Some(true));
        assert_eq!(tags.exists("v0.18.2"), Some(false));
        assert_eq!(tags.exists("v0.20.2"), None);

        // A tag with `+`, and one that is a prefix of other ones
        // (`ripgrep-14.1.10`, ...) which the server lists too.
        let tags = list_tags(
            "https://github.com/cargo-bins/cargo-quickinstall",
            &[
                "cargo-c-0.10.26+cargo-0.100.0",
                "ripgrep-14.1.1",
                "ripgrep-0.0.0",
            ],
        )
        .await
        .unwrap();
        assert_eq!(tags.exists("cargo-c-0.10.26+cargo-0.100.0"), Some(true));
        assert_eq!(tags.exists("ripgrep-14.1.1"), Some(true));
        assert_eq!(tags.exists("ripgrep-0.0.0"), Some(false));

        // Not only github.com.
        let tags = list_tags(
            "https://gitlab.com/gitlab-org/gitlab-runner",
            &["v17.0.0", "17.0.0"],
        )
        .await
        .unwrap();
        assert_eq!(tags.exists("v17.0.0"), Some(true));
        assert_eq!(tags.exists("17.0.0"), Some(false));

        // In a subgroup.
        let tags = list_tags(
            "https://gitlab.com/gitlab-org/security-products/analyzers/semgrep",
            &["v5.0.0", "v0.0.0"],
        )
        .await
        .unwrap();
        assert_eq!(tags.exists("v5.0.0"), Some(true));
        assert_eq!(tags.exists("v0.0.0"), Some(false));

        let tags = list_tags(
            "https://bitbucket.org/atlassian/atlassian-connect-express",
            &["0.7.1", "v0.0.0"],
        )
        .await
        .unwrap();
        assert_eq!(tags.exists("0.7.1"), Some(true));
        assert_eq!(tags.exists("v0.0.0"), Some(false));

        // They ask for credentials too.
        for repo in [
            "https://gitlab.com/gitlab-org/ttt-binstall-test",
            "https://bitbucket.org/atlassian/ttt-binstall-test",
        ] {
            let err = list_tags(repo, &["v1.0.0"]).await.unwrap_err();
            assert!(err.is_unauthorized(), "{repo}: {err:?}");
        }

        // github.com asks for credentials, as for a private repository.
        let err = list_tags("https://github.com/cargo-bins/ttt", &["v1.0.0"])
            .await
            .unwrap_err();
        assert!(err.is_unauthorized(), "{err:?}");
    }
}
