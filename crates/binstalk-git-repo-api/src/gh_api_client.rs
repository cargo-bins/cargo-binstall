use std::{
    collections::HashSet,
    future::Future,
    hash::{Hash, Hasher},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use binstalk_types::{
    downloader::{Download, MAX_RETRY_DURATION, PostRemote},
    errors::{Exn, OptionExt, Result, ResultExt, bail},
};
use compact_str::{CompactString, ToCompactString, format_compact};
use futures_util::FutureExt;
use tracing::{Instrument, debug, info_span, instrument, warn};
use url::Url;
use zeroize::Zeroizing;

use crate::{git_refs, percent_decode};

mod attestations;
mod common;
mod error;
mod graphql;
mod release_artifacts;
mod repo_info;
mod web;

use common::bearer;
pub(crate) use common::classify;
pub use error::{GhApiError, GhApiErrorExt, GhGraphQLErrors};
pub use release_artifacts::Artifacts as ReleaseArtifacts;
pub use repo_info::RepoInfo;
pub use web::{ReleaseAssets, ReleaseAssetsPage};

/// default retry duration if x-ratelimit-reset is not found in response header
const DEFAULT_RETRY_DURATION: Duration = Duration::from_secs(10 * 60);

/// A GitHub repository.
///
/// GitHub ignores the case of owner and repository names, so does
/// comparing and hashing it.
#[derive(Clone, Debug)]
pub struct GhRepo {
    pub owner: CompactString,
    pub repo: CompactString,
}

impl PartialEq for GhRepo {
    fn eq(&self, other: &Self) -> bool {
        self.owner.eq_ignore_ascii_case(&other.owner) && self.repo.eq_ignore_ascii_case(&other.repo)
    }
}

impl Eq for GhRepo {}

impl Hash for GhRepo {
    fn hash<H: Hasher>(&self, state: &mut H) {
        for name in [&self.owner, &self.repo] {
            // What `Hasher::write_length_prefix`, still unstable, does by
            // default, so that the names are kept apart.
            state.write_usize(name.len());
            name.bytes()
                .for_each(|b| state.write_u8(b.to_ascii_lowercase()));
        }
    }
}

impl GhRepo {
    pub fn repo_url(&self) -> Result<Url, url::ParseError> {
        Url::parse(&format_compact!(
            "https://github.com/{}/{}",
            self.owner,
            self.repo
        ))
    }

    pub fn try_extract_from_url(url: &Url) -> Option<Self> {
        if url.domain() != Some("github.com") {
            return None;
        }

        let mut path_segments = url.path_segments()?;

        Some(Self {
            owner: path_segments.next()?.to_compact_string(),
            repo: path_segments.next()?.to_compact_string(),
        })
    }
}

/// The keys required to identify a github release.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct GhRelease {
    pub repo: GhRepo,
    pub tag: CompactString,
}

/// The Github Release and one of its artifact.
#[derive(Clone, Eq, PartialEq, Hash, Debug)]
pub struct GhReleaseArtifact {
    pub release: GhRelease,
    pub artifact_name: CompactString,
}

impl GhReleaseArtifact {
    /// Create [`GhReleaseArtifact`] from url.
    pub fn try_extract_from_url(url: &Url) -> Option<Self> {
        if url.domain() != Some("github.com") {
            return None;
        }

        let mut path_segments = url.path_segments()?;

        let owner = path_segments.next()?;
        let repo = path_segments.next()?;

        if (path_segments.next()?, path_segments.next()?) != ("releases", "download") {
            return None;
        }

        let tag = path_segments.next()?;
        let artifact_name = path_segments.next()?;

        if path_segments.next().is_some() || url.fragment().is_some() || url.query().is_some() {
            return None;
        }

        Some(Self {
            release: GhRelease {
                repo: GhRepo {
                    owner: percent_decode(owner)?,
                    repo: percent_decode(repo)?,
                },
                tag: percent_decode(tag)?,
            },
            artifact_name: percent_decode(artifact_name)?,
        })
    }
}

#[derive(Debug)]
struct Inner {
    client: Arc<dyn PostRemote>,
    retry_after: Mutex<Option<Instant>>,

    auth_token: Option<Zeroizing<Box<str>>>,
    is_auth_token_valid: AtomicBool,

    only_use_restful_api: AtomicBool,
}

/// Trim surrounding whitespace (e.g. a trailing `\n` from a CI secret), and drop
/// a token that still can't be sent in an HTTP header: it would make every
/// request fail to build, instead of falling back to unauthenticated requests.
fn sanitize_auth_token(token: Zeroizing<Box<str>>) -> Option<Zeroizing<Box<str>>> {
    let trimmed = token.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_graphic()) {
        warn!("Ignoring the GitHub token: it is empty or contains invalid characters");
        return None;
    }
    Some(Zeroizing::new(trimmed.into()))
}

/// Github API client for querying whether a release artifact exists.
/// Can only handle github.com for now.
#[derive(Clone, Debug)]
pub struct GhApiClient(Arc<Inner>);

impl GhApiClient {
    pub fn new(client: Arc<dyn PostRemote>, auth_token: Option<Zeroizing<Box<str>>>) -> Self {
        Self(Arc::new(Inner {
            client,
            retry_after: Default::default(),

            auth_token: auth_token.and_then(sanitize_auth_token),
            is_auth_token_valid: AtomicBool::new(true),

            only_use_restful_api: AtomicBool::new(false),
        }))
    }

    /// If you don't want to use GitHub GraphQL API for whatever reason, call this.
    pub fn set_only_use_restful_api(&self) {
        self.0.only_use_restful_api.store(true, Relaxed);
    }

    pub fn remote_client(&self) -> &Arc<dyn PostRemote> {
        &self.0.client
    }
}

impl GhApiClient {
    fn check_retry_after(&self) -> Result<()> {
        let mut guard = self.0.retry_after.lock().unwrap();

        if let Some(retry_after) = *guard {
            if retry_after.elapsed().is_zero() {
                bail!(GhApiError::RateLimit {
                    retry_after: Some(retry_after - Instant::now()),
                });
            } else {
                // Instant retry_after is already reached.
                *guard = None;
            }
        }

        Ok(())
    }

    fn get_auth_token(&self) -> Option<&str> {
        if self.0.is_auth_token_valid.load(Relaxed) {
            self.0.auth_token.as_deref().map(|s| &**s)
        } else {
            None
        }
    }

    /// The token, [`GhApiError::Unauthorized`] if there is none.
    #[track_caller]
    fn require_auth_token(&self) -> Result<&str> {
        self.get_auth_token()
            .ok_or_raise_else(|| GhApiError::Unauthorized)
    }

    /// [`git_refs::list_tags`] for a private repository on github.com,
    /// authenticated with the token: GitHub's git server takes it as the
    /// password of HTTP Basic authentication.
    ///
    /// Fails with [`GhApiError::Unauthorized`] without a token.
    pub async fn list_private_repo_tags(
        &self,
        GhRepo { owner, repo }: &GhRepo,
        tags: HashSet<CompactString>,
    ) -> Result<git_refs::RepoTags> {
        let token = self.require_auth_token()?;

        let mut url =
            Url::parse("https://github.com/").expect("Literal provided must be a valid url");
        url.path_segments_mut()
            .expect("https url can be a base")
            .extend([owner, repo]);

        git_refs::list_tags(&*self.0.client, &url, tags, Some(("x-access-token", token))).await
    }

    pub fn has_gh_token(&self) -> bool {
        self.get_auth_token().is_some()
    }

    async fn do_fetch<T, U, GraphQLFn, RestfulFn, GraphQLFut, RestfulFut>(
        &self,
        graphql_func: GraphQLFn,
        restful_func: RestfulFn,
        data: &T,
    ) -> Result<U>
    where
        GraphQLFn: Fn(&Arc<dyn PostRemote>, &T, &str) -> GraphQLFut,
        RestfulFn: Fn(&Arc<dyn PostRemote>, &T, Option<&str>) -> RestfulFut,
        GraphQLFut: Future<Output = Result<U>> + Send + 'static,
        RestfulFut: Future<Output = Result<U>> + Send + 'static,
    {
        self.check_retry_after()?;

        if !self.0.only_use_restful_api.load(Relaxed)
            && let Some(auth_token) = self.get_auth_token()
        {
            match graphql_func(&self.0.client, data, auth_token).await {
                Err(err) if err.is_unauthorized() => {
                    self.0.is_auth_token_valid.store(false, Relaxed);
                }
                res => return res.or_raise_simple_msg("GraphQL API"),
            }
        }

        restful_func(&self.0.client, data, self.get_auth_token())
            .await
            .or_raise_simple_msg("Restful API")
    }

    pub fn get_repo_info(&self, repo: &GhRepo) -> impl Future<Output = Result<Option<RepoInfo>>> {
        self.do_fetch(
            repo_info::fetch_repo_info_graphql_api,
            repo_info::fetch_repo_info_restful_api,
            repo,
        )
        .map(|res| {
            let ret = match res {
                Ok(repo_info) => Ok(repo_info),
                Err(err) if err.is_not_found() => Ok(None),
                Err(err) => Err(err),
            };
            debug!(return = ?ret);
            ret
        })
        .instrument(info_span!("get_repo_info", ?repo))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct GhReleaseArtifactUrl(Url);

impl ReleaseArtifacts {
    /// The API URL to download the asset `name` with, if the release has it.
    pub fn artifact_url(&self, name: &str) -> Option<GhReleaseArtifactUrl> {
        self.get_artifact_url(name).map(GhReleaseArtifactUrl)
    }
}

impl GhApiClient {
    /// Get the assets of `release`, `None` if there is no such release.
    ///
    /// Nothing is cached: the caller knows how long the answer is worth
    /// keeping.
    pub fn get_release_artifacts(
        &self,
        release: &GhRelease,
    ) -> impl Future<Output = Result<Option<ReleaseArtifacts>>> {
        self.do_fetch(
            release_artifacts::fetch_release_artifacts_graphql_api,
            release_artifacts::fetch_release_artifacts_restful_api,
            release,
        )
        .map(|res| match res {
            Ok(artifacts) => Ok(Some(artifacts)),
            Err(err) if err.is_not_found() => Ok(None),
            Err(err) => {
                self.note_error(&err);
                Err(err)
            }
        })
        .instrument(info_span!("get_release_artifacts", ?release))
    }

    /// Whether [`GhApiClient::get_releases_artifacts`] can be used: it needs
    /// a token and the GraphQL API.
    pub fn can_batch(&self) -> bool {
        !self.0.only_use_restful_api.load(Relaxed) && self.has_gh_token()
    }

    /// Get the assets of the releases `tags` of `repo` with one GraphQL
    /// query, instead of one query per release with
    /// [`GhApiClient::get_release_artifacts`]. Check
    /// [`GhApiClient::can_batch`] first.
    ///
    /// Returns what [`GhApiClient::get_release_artifacts`] would for each
    /// tag, in the order of `tags`. A release with more assets than fit in
    /// the batch has the rest fetched on its own, so only its entry fails
    /// if that does. [`GhApiError::NotFound`] if the repository doesn't
    /// exist.
    ///
    /// Nothing is cached.
    #[instrument(skip(self))]
    pub async fn get_releases_artifacts(
        &self,
        repo: &GhRepo,
        tags: &[CompactString],
    ) -> Result<Vec<Result<Option<ReleaseArtifacts>>>> {
        self.check_retry_after()?;
        let auth_token = self.require_auth_token()?;

        let releases = release_artifacts::fetch_releases_artifacts_graphql_api(
            &self.0.client,
            repo,
            tags.iter().map(CompactString::as_str),
            auth_token,
        )
        .await
        .inspect_err(|err| self.note_error(err))?;

        let mut results = Vec::with_capacity(tags.len());
        for (tag, release) in tags.iter().zip(releases) {
            results.push(match release {
                release_artifacts::BatchedRelease::Found(artifacts) => Ok(Some(artifacts)),
                release_artifacts::BatchedRelease::NotFound => Ok(None),
                release_artifacts::BatchedRelease::Incomplete {
                    artifacts,
                    end_cursor,
                } => release_artifacts::fetch_rest_of_release_artifacts(
                    &self.0.client,
                    repo,
                    tag,
                    auth_token,
                    artifacts,
                    end_cursor,
                )
                .await
                .map(Some)
                .inspect_err(|err| self.note_error(err)),
            });
        }
        Ok(results)
    }

    /// Get the [sigstore bundles] of the [artifact attestations] that `repo`
    /// has for the artifact with the hex-encoded `sha256` digest.
    /// `is_private` says whether `repo` is private, so a rejected token isn't
    /// retried without it when that can't work.
    ///
    /// Bundles GitHub only serves compressed from a separate URL are left
    /// out.
    ///
    /// [sigstore bundles]: https://docs.sigstore.dev/about/bundle/
    /// [artifact attestations]: https://docs.github.com/en/rest/repos/attestations
    #[instrument(skip(self))]
    pub async fn get_attestations<T: serde::de::DeserializeOwned>(
        &self,
        repo: &GhRepo,
        sha256: &str,
        is_private: bool,
    ) -> Result<Vec<T>> {
        // The HTTP client waits for a shorter limit itself.
        if let Err(err) = self.check_retry_after()
            && err.rate_limit().flatten() > Some(MAX_RETRY_DURATION)
        {
            return Err(err);
        }

        let fetch = |auth_token| {
            attestations::fetch_attestations_restful_api(&self.0.client, repo, sha256, auth_token)
        };
        let auth_token = self.get_auth_token();
        let mut res = fetch(auth_token).await;
        // A public repository answers without the token, as in `do_fetch`.
        if auth_token.is_some()
            && !is_private
            && res.as_ref().is_err_and(|err| err.is_unauthorized())
        {
            self.0.is_auth_token_valid.store(false, Relaxed);
            res = fetch(None).await;
        }

        match res {
            Ok(bundles) => Ok(bundles),
            Err(err) if err.is_not_found() => Ok(Vec::new()),
            Err(err) => {
                self.note_error(&err);
                Err(err).or_raise_simple_msg("Restful API")
            }
        }
    }

    /// Remember what an error says about the token and the rate limit.
    fn note_error(&self, err: &Exn) {
        match err.gh_api_error() {
            None => (),
            Some(GhApiError::Unauthorized) => self.0.is_auth_token_valid.store(false, Relaxed),
            Some(GhApiError::RateLimit { retry_after }) => {
                *self.0.retry_after.lock().unwrap() =
                    Some(Instant::now() + retry_after.unwrap_or(DEFAULT_RETRY_DURATION));
            }
            Some(_) => (),
        }
    }

    /// The artifact, left to be read.
    pub async fn download_artifact(
        &self,
        artifact_url: GhReleaseArtifactUrl,
    ) -> Result<Box<dyn Download>> {
        self.check_retry_after()?;

        let auth_token = self.require_auth_token()?;

        let authorization = bearer(auth_token);
        let headers = [
            ("accept", "application/octet-stream"),
            ("authorization", &authorization),
        ];
        let client = &*self.0.client;
        client.get(artifact_url.0, &headers).await.map_err(|err| {
            let err = classify(client, err);
            if err.is_unauthorized() {
                self.0.is_auth_token_valid.store(false, Relaxed);
            }
            err
        })
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use binstalk_types::{
        downloader::{BoxFuture, Bytes, ErrorKind, Git, Headers, Remote},
        message,
    };
    use compact_str::{CompactString, ToCompactString};
    use std::{env, mem, num::NonZeroU16, time::Duration};
    use tokio::time::sleep;
    use tracing::subscriber::set_global_default;
    use tracing_subscriber::{filter::LevelFilter, fmt::fmt};

    static DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(1);

    #[test]
    fn test_gh_repo_ignores_case() {
        use std::hash::BuildHasher;

        let repo = |owner: &str, repo: &str| GhRepo {
            owner: owner.into(),
            repo: repo.into(),
        };
        let a = repo("cargo-bins", "cargo-binstall");
        let b = repo("Cargo-Bins", "Cargo-Binstall");
        assert_eq!(a, b);
        let hasher = std::collections::hash_map::RandomState::new();
        assert_eq!(hasher.hash_one(&a), hasher.hash_one(&b));
        assert_ne!(a, repo("cargo-bins", "cargo-quickinstall"));
        // The names are kept apart.
        assert_ne!(
            hasher.hash_one(repo("ab", "c")),
            hasher.hash_one(repo("a", "bc"))
        );
    }

    #[test]
    fn test_sanitize_auth_token() {
        let sanitize =
            |s: &str| sanitize_auth_token(Zeroizing::new(s.into())).map(|t| t.to_string());
        assert_eq!(sanitize("ghp_abc123\n").as_deref(), Some("ghp_abc123"));
        assert_eq!(sanitize(" ghp_abc123\r\n").as_deref(), Some("ghp_abc123"));
        assert_eq!(sanitize("ghp_abc 123"), None);
        assert_eq!(sanitize("\n"), None);
    }

    mod cargo_binstall_v0_20_1 {
        use super::{CompactString, GhRelease, GhRepo};

        pub(super) const RELEASE: GhRelease = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("cargo-bins"),
                repo: CompactString::const_new("cargo-binstall"),
            },
            tag: CompactString::const_new("v0.20.1"),
        };

        pub(super) const ARTIFACTS: &[&str] = &[
            "cargo-binstall-aarch64-apple-darwin.full.zip",
            "cargo-binstall-aarch64-apple-darwin.zip",
            "cargo-binstall-aarch64-pc-windows-msvc.full.zip",
            "cargo-binstall-aarch64-pc-windows-msvc.zip",
            "cargo-binstall-aarch64-unknown-linux-gnu.full.tgz",
            "cargo-binstall-aarch64-unknown-linux-gnu.tgz",
            "cargo-binstall-aarch64-unknown-linux-musl.full.tgz",
            "cargo-binstall-aarch64-unknown-linux-musl.tgz",
            "cargo-binstall-armv7-unknown-linux-gnueabihf.full.tgz",
            "cargo-binstall-armv7-unknown-linux-gnueabihf.tgz",
            "cargo-binstall-armv7-unknown-linux-musleabihf.full.tgz",
            "cargo-binstall-armv7-unknown-linux-musleabihf.tgz",
            "cargo-binstall-universal-apple-darwin.full.zip",
            "cargo-binstall-universal-apple-darwin.zip",
            "cargo-binstall-x86_64-apple-darwin.full.zip",
            "cargo-binstall-x86_64-apple-darwin.zip",
            "cargo-binstall-x86_64-pc-windows-msvc.full.zip",
            "cargo-binstall-x86_64-pc-windows-msvc.zip",
            "cargo-binstall-x86_64-unknown-linux-gnu.full.tgz",
            "cargo-binstall-x86_64-unknown-linux-gnu.tgz",
            "cargo-binstall-x86_64-unknown-linux-musl.full.tgz",
            "cargo-binstall-x86_64-unknown-linux-musl.tgz",
        ];
    }

    mod cargo_audit_v_0_17_6 {
        use super::*;

        pub(super) const RELEASE: GhRelease = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("rustsec"),
                repo: CompactString::const_new("rustsec"),
            },
            tag: CompactString::const_new("cargo-audit/v0.17.6"),
        };

        #[allow(unused)]
        pub(super) const ARTIFACTS: &[&str] = &[
            "cargo-audit-aarch64-unknown-linux-gnu-v0.17.6.tgz",
            "cargo-audit-armv7-unknown-linux-gnueabihf-v0.17.6.tgz",
            "cargo-audit-x86_64-apple-darwin-v0.17.6.tgz",
            "cargo-audit-x86_64-pc-windows-msvc-v0.17.6.zip",
            "cargo-audit-x86_64-unknown-linux-gnu-v0.17.6.tgz",
            "cargo-audit-x86_64-unknown-linux-musl-v0.17.6.tgz",
        ];

        #[test]
        fn extract_with_escaped_characters() {
            let release_artifact = try_extract_artifact_from_str(
"https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/cargo-audit-aarch64-unknown-linux-gnu-v0.17.6.tgz"
                ).unwrap();

            assert_eq!(
                release_artifact,
                GhReleaseArtifact {
                    release: RELEASE,
                    artifact_name: CompactString::from(
                        "cargo-audit-aarch64-unknown-linux-gnu-v0.17.6.tgz",
                    )
                }
            );
        }
    }

    #[test]
    fn gh_repo_extract_from_and_to_url() {
        [
            "https://github.com/cargo-bins/cargo-binstall",
            "https://github.com/rustsec/rustsec",
        ]
        .into_iter()
        .for_each(|url| {
            let url = Url::parse(url).unwrap();
            assert_eq!(
                GhRepo::try_extract_from_url(&url)
                    .unwrap()
                    .repo_url()
                    .unwrap(),
                url
            );
        })
    }

    fn try_extract_artifact_from_str(s: &str) -> Option<GhReleaseArtifact> {
        GhReleaseArtifact::try_extract_from_url(&url::Url::parse(s).unwrap())
    }

    fn assert_extract_gh_release_artifacts_failures(urls: &[&str]) {
        for url in urls {
            assert_eq!(try_extract_artifact_from_str(url), None);
        }
    }

    #[test]
    fn extract_gh_release_artifacts_failure() {
        use cargo_binstall_v0_20_1::*;

        let GhRelease {
            repo: GhRepo { owner, repo },
            tag,
        } = RELEASE;

        assert_extract_gh_release_artifacts_failures(&[
            "https://example.com",
            "https://github.com",
            &format!("https://github.com/{owner}"),
            &format!("https://github.com/{owner}/{repo}"),
            &format!("https://github.com/{owner}/{repo}/123e"),
            &format!("https://github.com/{owner}/{repo}/releases/21343"),
            &format!("https://github.com/{owner}/{repo}/releases/download"),
            &format!("https://github.com/{owner}/{repo}/releases/download/{tag}"),
            &format!("https://github.com/{owner}/{repo}/releases/download/{tag}/a/23"),
            &format!("https://github.com/{owner}/{repo}/releases/download/{tag}/a#a=12"),
            &format!("https://github.com/{owner}/{repo}/releases/download/{tag}/a?page=3"),
        ]);
    }

    #[test]
    fn extract_gh_release_artifacts_success() {
        use cargo_binstall_v0_20_1::*;

        let GhRelease {
            repo: GhRepo { owner, repo },
            tag,
        } = RELEASE;

        for artifact in ARTIFACTS {
            let GhReleaseArtifact {
                release,
                artifact_name,
            } = try_extract_artifact_from_str(&format!(
                "https://github.com/{owner}/{repo}/releases/download/{tag}/{artifact}"
            ))
            .unwrap();

            assert_eq!(release, RELEASE);
            assert_eq!(artifact_name, artifact);
        }
    }

    fn init_logger() {
        // Disable time, target, file, line_num, thread name/ids to make the
        // output more readable
        let subscriber = fmt()
            .without_time()
            .with_target(false)
            .with_file(false)
            .with_line_number(false)
            .with_thread_names(false)
            .with_thread_ids(false)
            .with_test_writer()
            .with_max_level(LevelFilter::DEBUG)
            .finish();

        // Setup global subscriber
        let _ = set_global_default(subscriber);
    }

    fn create_remote_client() -> Arc<dyn PostRemote> {
        let client = binstalk_downloader::remote::Client::new(
            concat!(env!("CARGO_PKG_NAME"), "/", env!("CARGO_PKG_VERSION")),
            None,
            false,
            Default::default(),
            NonZeroU16::new(300).unwrap(),
            1.try_into().unwrap(),
            [],
        );
        Arc::new(client.unwrap())
    }

    /// Mark this as an async fn so that you won't accidentally use it in
    /// sync context.
    fn create_client() -> Vec<GhApiClient> {
        let client = create_remote_client();

        let auth_token = match env::var("CI_UNIT_TEST_GITHUB_TOKEN") {
            Ok(auth_token) if !auth_token.is_empty() => {
                Some(zeroize::Zeroizing::new(auth_token.into_boxed_str()))
            }
            _ => None,
        };

        let gh_client = GhApiClient::new(client.clone(), auth_token.clone());
        gh_client.set_only_use_restful_api();

        let mut gh_clients = vec![gh_client];

        if auth_token.is_some() {
            gh_clients.push(GhApiClient::new(client, auth_token));
        }

        gh_clients
    }

    #[tokio::test]
    async fn rate_limited_test_get_repo_info() {
        const PUBLIC_REPOS: [GhRepo; 1] = [GhRepo {
            owner: CompactString::const_new("cargo-bins"),
            repo: CompactString::const_new("cargo-binstall"),
        }];
        const PRIVATE_REPOS: [GhRepo; 1] = [GhRepo {
            owner: CompactString::const_new("cargo-bins"),
            repo: CompactString::const_new("private-repo-for-testing"),
        }];
        const NON_EXISTENT_REPOS: [GhRepo; 1] = [GhRepo {
            owner: CompactString::const_new("cargo-bins"),
            repo: CompactString::const_new("ttt"),
        }];

        init_logger();

        let mut tests: Vec<(_, _)> = Vec::new();

        for client in create_client() {
            let spawn_get_repo_info_task = |repo| {
                let client = client.clone();
                tokio::spawn(async move {
                    loop {
                        let res = client.get_repo_info(&repo).await;
                        match res.as_ref().err().and_then(|err| err.rate_limit()) {
                            Some(retry_after) => {
                                sleep(retry_after.unwrap_or(DEFAULT_RETRY_AFTER)).await
                            }
                            None => break res,
                        }
                    }
                })
            };

            for repo in PUBLIC_REPOS {
                tests.push((
                    Some(RepoInfo::new(repo.clone(), false)),
                    spawn_get_repo_info_task(repo),
                ));
            }

            for repo in NON_EXISTENT_REPOS {
                tests.push((None, spawn_get_repo_info_task(repo)));
            }

            if client.has_gh_token() {
                for repo in PRIVATE_REPOS {
                    tests.push((
                        Some(RepoInfo::new(repo.clone(), true)),
                        spawn_get_repo_info_task(repo),
                    ));
                }
            }
        }

        for (expected, task) in tests {
            assert_eq!(task.await.unwrap().unwrap(), expected);
        }
    }

    #[tokio::test]
    async fn rate_limited_test_get_releases_artifacts() {
        init_logger();

        for client in create_client() {
            // Only with a token and the GraphQL API.
            assert_eq!(
                client.can_batch(),
                client.has_gh_token() && !client.0.only_use_restful_api.load(Relaxed)
            );
            if !client.can_batch() {
                continue;
            }

            let release = cargo_binstall_v0_20_1::RELEASE;
            let releases = loop {
                let res = client
                    .get_releases_artifacts(
                        &release.repo,
                        &[release.tag.clone(), CompactString::const_new("v0.18.2")],
                    )
                    .await;
                match res.as_ref().err().and_then(|err| err.rate_limit()) {
                    Some(retry_after) => sleep(retry_after.unwrap_or(DEFAULT_RETRY_AFTER)).await,
                    None => break res.unwrap(),
                }
            };
            let [artifacts, non_existent] = <[_; 2]>::try_from(releases).unwrap();

            let artifacts = artifacts.unwrap().unwrap();
            for artifact in cargo_binstall_v0_20_1::ARTIFACTS {
                assert!(artifacts.artifact_url(artifact).is_some(), "{artifact}");
            }
            assert!(artifacts.artifact_url("123z").is_none());
            assert!(non_existent.unwrap().is_none());
        }
    }

    /// Compare the GraphQL rate limit cost of a query per candidate tag with
    /// one batched query, as reported by GitHub. Prints the costs.
    #[tokio::test]
    async fn rate_limited_test_graphql_cost() {
        #[derive(Debug, serde::Deserialize)]
        struct Cost {
            #[serde(rename = "rateLimit")]
            rate_limit: RateLimit,
        }
        #[derive(Debug, serde::Deserialize)]
        struct RateLimit {
            cost: u32,
        }

        init_logger();

        let Some(auth_token) = env::var("CI_UNIT_TEST_GITHUB_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
        else {
            return;
        };
        let client = create_remote_client();

        let cost = |query: String| {
            // Ask for the cost of the query itself in the same query.
            let query = format!(
                "{} rateLimit {{ cost }} }}",
                query.trim_end().strip_suffix('}').unwrap()
            );
            let future = common::issue_graphql_query::<Cost>(&client, query, &auth_token);
            async move { future.await.unwrap().rate_limit.cost }
        };

        // The tags GhCrateMeta tries for cargo-binstall 0.20.1 on the
        // default pkg-url templates.
        let repo = cargo_binstall_v0_20_1::RELEASE.repo;
        let tags = [
            "0.20.1",
            "v0.20.1",
            "cargo-binstall-v0.20.1",
            "cargo-binstall-0.20.1",
        ]
        .map(CompactString::const_new);

        let mut per_tag = Vec::new();
        for tag in &tags {
            let release = GhRelease {
                repo: repo.clone(),
                tag: tag.clone(),
            };
            per_tag.push(cost(release_artifacts::first_release_query(&release)).await);
        }
        let batched = cost(release_artifacts::batch_query(
            &repo,
            tags.iter().map(CompactString::as_str),
        ))
        .await;

        let per_tag_total: u32 = per_tag.iter().sum();
        println!(
            "GraphQL cost for {} tags: one query per tag {per_tag:?} = {per_tag_total}, batched = {batched}",
            tags.len()
        );
        assert!(batched < per_tag_total);
    }

    #[tokio::test]
    async fn test_list_private_repo_tags_needs_token() {
        // No token: nothing is sent.
        let client = GhApiClient::new(create_remote_client(), None);
        assert!(matches!(
            client
                .list_private_repo_tags(
                    &cargo_binstall_v0_20_1::RELEASE.repo,
                    HashSet::from([CompactString::const_new("v0.20.1")])
                )
                .await,
            Err(err) if err.is_unauthorized()
        ));
    }

    /// Needs `CI_UNIT_TEST_GITHUB_TOKEN` with access to the private repository.
    #[tokio::test]
    async fn test_list_private_repo_tags() {
        init_logger();

        let Some(auth_token) = env::var("CI_UNIT_TEST_GITHUB_TOKEN")
            .ok()
            .filter(|token| !token.is_empty())
        else {
            return;
        };

        let repo = GhRepo {
            owner: CompactString::const_new("cargo-bins"),
            repo: CompactString::const_new("private-repo-for-testing"),
        };
        let tags = || HashSet::from(["0.12.0".into(), "v0.12.0".into()]);

        // Without the token, the git server asks for credentials as if the
        // repository did not exist.
        let url = Url::parse("https://github.com/cargo-bins/private-repo-for-testing").unwrap();
        let err = git_refs::list_tags(&*create_remote_client(), &url, tags(), None)
            .await
            .unwrap_err();
        assert!(err.is_unauthorized(), "{err:?}");

        let client = GhApiClient::new(
            create_remote_client(),
            Some(Zeroizing::new(auth_token.into())),
        );
        let tags = client.list_private_repo_tags(&repo, tags()).await.unwrap();
        assert_eq!(tags.exists("0.12.0"), Some(true));
        assert_eq!(tags.exists("v0.12.0"), Some(false));
    }

    #[tokio::test]
    async fn test_release_assets_on_web() {
        init_logger();

        let client = create_remote_client();
        let lists = async |release: &GhRelease, names: &[&str]| {
            ReleaseAssetsPage::fetch(&*client, release)
                .await
                .lists(names.iter().copied())
        };
        let release = cargo_binstall_v0_20_1::RELEASE;

        let names = cargo_binstall_v0_20_1::ARTIFACTS;
        assert_eq!(
            lists(&release, names).await,
            ReleaseAssets::Listed((0..names.len()).collect())
        );
        assert_eq!(
            lists(
                &release,
                &["cargo-binstall-x86_64-unknown-linux-musl.tgz.sig", "a.tgz"]
            )
            .await,
            ReleaseAssets::Listed(vec![])
        );

        // The owner and repository name are case insensitive.
        let other_case = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("Cargo-Bins"),
                repo: CompactString::const_new("Cargo-Binstall"),
            },
            tag: release.tag.clone(),
        };
        assert_eq!(
            lists(
                &other_case,
                &["a.tgz", "cargo-binstall-x86_64-unknown-linux-musl.tgz"]
            )
            .await,
            ReleaseAssets::Listed(vec![1])
        );

        // The latest release, with `.full` builds, signatures and a key.
        let latest = GhRelease {
            repo: release.repo.clone(),
            tag: CompactString::const_new("v1.28.0"),
        };
        assert_eq!(
            lists(
                &latest,
                &[
                    "cargo-binstall-x86_64-unknown-linux-musl.tgz",
                    "cargo-binstall-x86_64-unknown-linux-musl.full.tgz",
                    "cargo-binstall-x86_64-unknown-linux-musl.tgz.sig",
                    "cargo-binstall-x86_64-unknown-linux-musl.tar.gz",
                    "cargo-binstall-universal-apple-darwin.zip",
                    "minisign.pub",
                ]
            )
            .await,
            ReleaseAssets::Listed(vec![0, 1, 2, 4, 5])
        );

        // cargo-quickinstall: a release per crate version, a tag with `+`.
        let quickinstall = GhRepo {
            owner: CompactString::const_new("cargo-bins"),
            repo: CompactString::const_new("cargo-quickinstall"),
        };
        let with_plus = GhRelease {
            repo: quickinstall.clone(),
            tag: CompactString::const_new("cargo-c-0.10.26+cargo-0.100.0"),
        };
        assert_eq!(
            lists(
                &with_plus,
                &[
                    "cargo-c-0.10.26+cargo-0.100.0-aarch64-unknown-linux-gnu.tar.gz",
                    "cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz",
                    "cargo-c-0.10.26+cargo-0.100.0-x86_64-unknown-linux-musl.tar.gz.sig",
                ]
            )
            .await,
            ReleaseAssets::Listed(vec![1, 2])
        );
        let ripgrep = GhRelease {
            repo: quickinstall,
            tag: CompactString::const_new("ripgrep-14.1.1"),
        };
        assert_eq!(
            lists(
                &ripgrep,
                &[
                    "ripgrep-14.1.1-x86_64-unknown-linux-gnu.tar.gz",
                    "ripgrep-14.1.1-x86_64-unknown-linux-gnu.tgz",
                ]
            )
            .await,
            ReleaseAssets::Listed(vec![0])
        );

        // A tag without a release.
        let tag_only = GhRelease {
            repo: release.repo.clone(),
            tag: CompactString::const_new("detect-targets-v0.1.0"),
        };
        assert_eq!(lists(&tag_only, &["a.tgz"]).await, ReleaseAssets::NoAssets);

        // A private repository is not found without the user's cookies.
        let private = GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("cargo-bins"),
                repo: CompactString::const_new("private-repo-for-testing"),
            },
            tag: CompactString::const_new("0.12.0"),
        };
        assert_eq!(lists(&private, &["a.tgz"]).await, ReleaseAssets::NotFound);

        let release = GhRelease {
            repo: release.repo,
            tag: CompactString::const_new("v0.18.2"),
        };
        assert_eq!(lists(&release, &["a.tgz"]).await, ReleaseAssets::NotFound);
    }

    #[tokio::test]
    #[ignore]
    async fn rate_limited_test_get_release_artifacts_and_download_artifacts() {
        const RELEASES: [(GhRelease, &[&str]); 1] = [(
            cargo_binstall_v0_20_1::RELEASE,
            cargo_binstall_v0_20_1::ARTIFACTS,
        )];
        const NON_EXISTENT_RELEASES: [GhRelease; 1] = [GhRelease {
            repo: GhRepo {
                owner: CompactString::const_new("cargo-bins"),
                repo: CompactString::const_new("cargo-binstall"),
            },
            // We are currently at v0.20.1 and we would never release
            // anything older than v0.20.1
            tag: CompactString::const_new("v0.18.2"),
        }];

        init_logger();

        let mut tasks = Vec::new();

        for client in create_client() {
            async fn has_release_artifact(
                client: &GhApiClient,
                artifact: &GhReleaseArtifact,
            ) -> Result<Option<GhReleaseArtifactUrl>> {
                loop {
                    match client.get_release_artifacts(&artifact.release).await {
                        Err(err) if err.rate_limit().is_some() => {
                            sleep(err.rate_limit().flatten().unwrap_or(DEFAULT_RETRY_AFTER)).await
                        }
                        res => {
                            break res
                                .map(|artifacts| artifacts?.artifact_url(&artifact.artifact_name));
                        }
                    }
                }
            }

            for (release, artifacts) in RELEASES {
                for artifact_name in artifacts {
                    let client = client.clone();
                    let release = release.clone();
                    tasks.push(tokio::spawn(async move {
                        let artifact = GhReleaseArtifact {
                            release,
                            artifact_name: artifact_name.to_compact_string(),
                        };

                        let browser_download_task = client.get_auth_token().map(|_| {
                            let url = Url::parse(&format!(
                                "https://github.com/{}/{}/releases/download/{}/{}",
                                artifact.release.repo.owner,
                                artifact.release.repo.repo,
                                artifact.release.tag,
                                artifact.artifact_name,
                            ))
                            .unwrap();
                            let client = client.remote_client().clone();
                            tokio::spawn(
                                async move { client.get(url, &[]).await?.bytes(None).await },
                            )
                        });
                        let artifact_url = has_release_artifact(&client, &artifact)
                            .await
                            .unwrap()
                            .unwrap();

                        if let Some(browser_download_task) = browser_download_task {
                            let artifact_download_data = loop {
                                match client.download_artifact(artifact_url.clone()).await {
                                    Err(err) if err.rate_limit().is_some() => {
                                        sleep(
                                            err.rate_limit()
                                                .flatten()
                                                .unwrap_or(DEFAULT_RETRY_AFTER),
                                        )
                                        .await
                                    }
                                    res => break res.unwrap(),
                                }
                            }
                            .bytes(None)
                            .await
                            .unwrap();

                            let browser_download_data =
                                browser_download_task.await.unwrap().unwrap();

                            assert_eq!(artifact_download_data, browser_download_data);
                        }
                    }));
                }

                let client = client.clone();
                tasks.push(tokio::spawn(async move {
                    assert_eq!(
                        has_release_artifact(
                            &client,
                            &GhReleaseArtifact {
                                release,
                                artifact_name: "123z".to_compact_string(),
                            }
                        )
                        .await
                        .unwrap(),
                        None
                    );
                }));
            }

            for release in NON_EXISTENT_RELEASES {
                let client = client.clone();

                tasks.push(tokio::spawn(async move {
                    assert_eq!(
                        has_release_artifact(
                            &client,
                            &GhReleaseArtifact {
                                release,
                                artifact_name: "1234".to_compact_string(),
                            }
                        )
                        .await
                        .unwrap(),
                        None
                    );
                }));
            }
        }

        for task in tasks {
            task.await.unwrap();
        }
    }

    /// Fails every request with `kind`, and keeps the `authorization` of each.
    #[derive(Debug)]
    pub(super) struct Failing {
        kind: ErrorKind,
        authorizations: Mutex<Vec<Option<String>>>,
    }

    impl Failing {
        pub(super) fn new(kind: ErrorKind) -> Arc<Self> {
            Arc::new(Self {
                kind,
                authorizations: Default::default(),
            })
        }

        /// The `authorization` of each request since the last call.
        pub(super) fn authorizations(&self) -> Vec<Option<String>> {
            mem::take(&mut self.authorizations.lock().unwrap())
        }

        fn fail<T: Send + 'static>(&self, headers: Headers<'_>) -> BoxFuture<'_, Result<T>> {
            let authorization = headers.iter().find(|(name, _)| *name == "authorization");
            self.authorizations
                .lock()
                .unwrap()
                .push(authorization.map(|(_, value)| value.to_string()));
            Box::pin(async { bail!(message!("failed")) })
        }
    }

    impl Remote for Failing {
        fn get(&self, _: Url, headers: Headers<'_>) -> BoxFuture<'_, Result<Box<dyn Download>>> {
            self.fail(headers)
        }

        fn error_kind(&self, _: &Exn) -> Option<ErrorKind> {
            Some(self.kind)
        }

        fn is_mirrored(&self, _: &Url) -> bool {
            false
        }

        fn get_redirected_final_url(&self, _: Url, _: bool) -> BoxFuture<'_, Result<Url>> {
            self.fail(&[])
        }

        fn git(&self) -> Option<Arc<dyn Git>> {
            None
        }
    }

    impl PostRemote for Failing {
        fn post(
            &self,
            _: Url,
            headers: Headers<'_>,
            _: Bytes,
        ) -> BoxFuture<'_, Result<Box<dyn Download>>> {
            self.fail(headers)
        }
    }

    #[tokio::test]
    async fn sends_the_token() {
        const BEARER: &str = "Bearer token";
        // base64("x-access-token:token")
        const BASIC: &str = "Basic eC1hY2Nlc3MtdG9rZW46dG9rZW4=";

        let remote = Failing::new(ErrorKind::NotFound);
        let client = GhApiClient::new(remote.clone(), Some(Zeroizing::new("token".into())));
        let repo = cargo_binstall_v0_20_1::RELEASE.repo;

        client.get_repo_info(&repo).await.unwrap();
        client.set_only_use_restful_api();
        client.get_repo_info(&repo).await.unwrap();
        let url = GhReleaseArtifactUrl(Url::parse("https://api.github.com/asset").unwrap());
        client.download_artifact(url).await.unwrap_err();
        let tags = HashSet::from(["v1".into()]);
        client
            .list_private_repo_tags(&repo, tags)
            .await
            .unwrap_err();

        assert_eq!(
            remote.authorizations(),
            [BEARER, BEARER, BEARER, BASIC].map(|value| Some(value.to_owned()))
        );
    }
}
