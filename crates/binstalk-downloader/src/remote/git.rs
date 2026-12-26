use std::{path::Path, sync::Arc};

use binstalk_types::{
    downloader::{Git, GitReference, GitRepository, parse_url},
    errors::{Error, IntoIo, IteratorExt, Result, downcast_into_exn},
};
use compact_str::{CompactString, ToCompactString};
use percent_encoding::percent_decode_str;
use simple_git::{
    GitCancellationToken, GitError, GitReference as Borrowed, GitUrl, HttpClient, HttpResponse,
    HttpResponseFuture, Repository, RepositoryBuilder,
};

use super::{Inner, StatusCode, Url, header::HeaderMap};
use crate::{download::body_stream, utils::stream_reader};

/// [`Git`], whose requests are sent by a [`Client`](super::Client).
#[derive(Debug)]
pub(super) struct ClientGit {
    client: Arc<Inner>,
    cancellation_token: GitCancellationToken,
}

impl ClientGit {
    pub(super) fn new(client: Arc<Inner>) -> Self {
        Self {
            client,
            cancellation_token: GitCancellationToken::default(),
        }
    }

    fn builder(&self) -> RepositoryBuilder {
        Repository::builder().http_client(self.client.clone())
    }
}

impl Git for ClientGit {
    fn shallow_clone(
        &self,
        url: &Url,
        reference: &GitReference,
        path: &Path,
    ) -> Result<CompactString> {
        let reference = match reference {
            GitReference::DefaultBranch => Borrowed::DefaultBranch,
            GitReference::Branch(branch) => Borrowed::Branch(branch),
            GitReference::Tag(tag) => Borrowed::Tag(tag),
            GitReference::Rev(rev) => Borrowed::Rev(rev),
        };
        let inner = || {
            self.builder()
                .cancellation_token(self.cancellation_token.clone())
                .shallow_clone_reference(git_url(url)?, path, reference)?
                .get_head_commit_hash()
                .map(|hash| hash.to_compact_string())
        };
        inner().map_err(from_git)
    }

    fn fetch_head(
        &self,
        url: &Url,
        path: &Path,
        init: bool,
    ) -> Result<(Box<dyn GitRepository>, bool)> {
        let inner = || {
            let builder = self.builder();
            let repo = if init {
                builder.init(path)?
            } else {
                builder.open(path)?
            };
            let shallow = init || repo.is_shallow()?;
            let fetched = repo.fetch_head(
                git_url(url)?,
                shallow,
                Some(self.cancellation_token.clone()),
            )?;
            Ok((Box::new(ClientRepository(repo)) as _, fetched))
        };
        inner().map_err(from_git)
    }

    fn open(&self, path: &Path) -> Result<Box<dyn GitRepository>> {
        self.builder()
            .open(path)
            .map(|repo| Box::new(ClientRepository(repo)) as _)
            .map_err(from_git)
    }

    fn cancel(&self) {
        self.cancellation_token.cancel();
    }
}

/// Git takes the path of a `file://` url as it is, while [`Url`] percent-encodes
/// it, e.g. a space.
fn git_url(url: &Url) -> Result<GitUrl, GitError> {
    let url = url.as_str();
    if url.starts_with("file:") {
        percent_decode_str(url).decode_utf8_lossy().parse()
    } else {
        url.parse()
    }
}

#[derive(Debug)]
struct ClientRepository(Repository);

impl GitRepository for ClientRepository {
    fn git_dir(&self) -> &Path {
        self.0.git_dir()
    }

    fn read(&self, reference: &str, path: &Path) -> Result<Option<Vec<u8>>> {
        self.0
            .get_entry_data_by_ref_and_path(reference, path)
            .map_err(from_git)
    }
}

/// The error of a request as it raised it if that is the cause, else the tree
/// of errors of git.
fn from_git(err: GitError) -> Error {
    downcast_into_exn(err, GitError::downcast_any_ref)
        .unwrap_or_else(|err| err.fold(|frame, children| children.into_iter().raise(frame).into()))
}

/// The requests of git use the same connections and settings as all others,
/// except the mirrors, which may not speak the protocol of git.
impl HttpClient for Inner {
    fn send(
        &self,
        url: String,
        mut headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let url = parse_url(&url).map_err(IntoIo::into_io)?;
            let builder = match body {
                Some(body) => self.client.post(url).body(body),
                None => self.client.get(url),
            };
            // A header may have a token, e.g. of git's `http.extraHeader`.
            headers
                .values_mut()
                .for_each(|value| value.set_sensitive(true));
            let request = builder.headers(headers).build().map_err(IntoIo::into_io)?;
            let response = self
                .send_request(&request, false, false)
                .await
                .map_err(IntoIo::into_io)?;
            let response = match response.status() {
                // gix asks for credentials.
                StatusCode::UNAUTHORIZED => response,
                _ => response.error_for_status().map_err(IntoIo::into_io)?,
            };

            let url = response.url().to_string();
            let status = response.status();
            let headers = response.headers().clone();
            Ok(HttpResponse {
                url,
                status,
                headers,
                // The read timeout goes on while git unpacks what it read, so a very
                // low one may expire in a big pack.
                body: Box::pin(stream_reader(body_stream(Box::new(response)))),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::{NonZeroU16, NonZeroU64},
        process::Command,
    };

    use binstalk_types::{
        downloader::{CancelGitOnDrop, FETCHED_HEAD, Remote as _},
        errors::FrameExt,
    };

    use super::*;
    use crate::remote::Client;

    fn client() -> Client {
        Client::from_builder(
            reqwest::ClientBuilder::new(),
            NonZeroU16::MIN,
            NonZeroU64::MIN,
        )
        .unwrap()
    }

    #[test]
    fn fetched_head_is_what_is_fetched_to() {
        assert_eq!(FETCHED_HEAD, Repository::FETCHED_HEAD);
    }

    #[test]
    fn cancels_only_its_own_operations() {
        let upstream = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "init",
            ],
        ] {
            let status = Command::new("git")
                .args(args)
                .current_dir(upstream.path())
                .status()
                .unwrap();
            assert!(status.success(), "git {args:?} failed: {status}");
        }
        let url = Url::from_directory_path(upstream.path()).unwrap();

        let client = client();
        let (cancelled, other) = (client.git().unwrap(), client.git().unwrap());
        drop(CancelGitOnDrop(cancelled.clone()));
        for (git, ok) in [(cancelled, false), (other, true)] {
            let dir = tempfile::tempdir().unwrap();
            let clone = git.shallow_clone(&url, &GitReference::DefaultBranch, dir.path());
            assert_eq!(clone.is_ok(), ok, "{clone:?}");
            let dir = tempfile::tempdir().unwrap();
            let fetch = git.fetch_head(&url, dir.path(), true);
            assert_eq!(fetch.is_ok(), ok, "{fetch:?}");
        }
    }

    #[test]
    fn decodes_the_path_of_a_file_url() {
        for path in ["/my repo", "/\u{fc}", "/a#b", "/100%x"] {
            let url = Url::parse(&format!("file://{path}")).unwrap();
            assert_eq!(git_url(&url).unwrap().to_string(), format!("file://{path}"));
        }
    }

    #[test]
    fn keeps_the_errors_of_git() {
        let dir = tempfile::tempdir().unwrap();
        Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let err = client().git().unwrap().open(dir.path()).unwrap_err();
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
