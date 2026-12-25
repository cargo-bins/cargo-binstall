use std::{path::Path, sync::Arc};

use binstalk_types::{
    TempDir,
    errors::{Error, IntoIo, IteratorExt, Result, downcast_into_exn},
};
use compact_str::{CompactString, ToCompactString};
use simple_git::{
    GitCancellationToken, GitError, GitReference as Borrowed, GitUrl, HttpClient, HttpResponse,
    HttpResponseFuture, Repository, RepositoryBuilder,
};
use tokio::task::spawn_blocking;

use super::{Client, Method, StatusCode, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

/// Which commit to check out: the owned version of [`simple_git::GitReference`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum GitReference {
    /// The commit the remote `HEAD` points to.
    #[default]
    DefaultBranch,
    /// `--branch`
    Branch(CompactString),
    /// `--tag`
    Tag(CompactString),
    /// `--rev`
    Rev(CompactString),
}

impl GitReference {
    fn as_borrowed(&self) -> Borrowed<'_> {
        match self {
            Self::DefaultBranch => Borrowed::DefaultBranch,
            Self::Branch(branch) => Borrowed::Branch(branch),
            Self::Tag(tag) => Borrowed::Tag(tag),
            Self::Rev(rev) => Borrowed::Rev(rev),
        }
    }
}

/// The operations of git we use. Their requests are sent by this client.
impl Client {
    /// Clone only the commit of `reference` and check it out in a new directory.
    ///
    /// Also returns its hash. Git stops if the future is dropped.
    pub async fn git_shallow_clone(
        &self,
        url: GitUrl,
        reference: GitReference,
    ) -> Result<(TempDir, CompactString)> {
        let cancellation_token = GitCancellationToken::default();
        let _cancel_on_drop = cancellation_token.clone().cancel_on_drop();
        let builder = self.git_builder().cancellation_token(cancellation_token);

        spawn_blocking(move || {
            let dir = TempDir::new()?;
            let inner = || {
                builder
                    .shallow_clone_reference(url, dir.path(), reference.as_borrowed())?
                    .get_head_commit_hash()
                    .map(|hash| hash.to_compact_string())
            };
            let hash = inner().map_err(from_git)?;
            Ok((dir, hash))
        })
        .await?
    }

    /// Fetch the `HEAD` of `url` as [`Repository::FETCHED_HEAD`] into the clone at
    /// `path`, which stays shallow or full, or into a new shallow one if `init`.
    ///
    /// Also returns whether a pack was received.
    ///
    /// It blocks, as the caller may have to hold a lock until git has stopped: call
    /// it in [`spawn_blocking`].
    pub fn git_fetch_head(
        &self,
        url: GitUrl,
        path: &Path,
        init: bool,
        cancellation_token: GitCancellationToken,
    ) -> Result<(Repository, bool)> {
        let inner = || {
            let builder = self.git_builder();
            let repo = if init {
                builder.init(path)?
            } else {
                builder.open(path)?
            };
            let shallow = init || repo.is_shallow()?;
            let fetched = repo.fetch_head(url, shallow, Some(cancellation_token))?;
            Ok((repo, fetched))
        };
        inner().map_err(from_git)
    }

    fn git_builder(&self) -> RepositoryBuilder {
        Repository::builder().http_client(Arc::new(GitClient(self.clone())))
    }
}

/// [`Repository::open`] with our error.
pub fn git_open(path: &Path) -> Result<Repository> {
    Repository::open(path).map_err(from_git)
}

/// [`Repository::get_entry_data_by_ref_and_path`] with our error.
pub fn git_read(repo: &Repository, reference: &str, path: &Path) -> Result<Option<Vec<u8>>> {
    repo.get_entry_data_by_ref_and_path(reference, path)
        .map_err(from_git)
}

/// The error of a [`Client`] as it raised it if that is the cause, else the tree
/// of errors of git.
fn from_git(err: GitError) -> Error {
    downcast_into_exn(err, GitError::downcast_any_ref)
        .unwrap_or_else(|err| err.fold(|frame, children| children.into_iter().raise(frame).into()))
}

/// The requests of git use the same connections and settings as all others,
/// except the mirrors, which may not speak the protocol of git.
struct GitClient(Client);

impl HttpClient for GitClient {
    fn send(
        &self,
        url: String,
        mut headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let url = parse_url(&url).map_err(IntoIo::into_io)?;
            let mut builder = match body {
                Some(body) => self.0.request(Method::POST, url).body(body),
                None => self.0.get(url),
            };
            builder.use_mirrors = false;
            // A header may have a token, e.g. of git's `http.extraHeader`.
            headers
                .values_mut()
                .for_each(|value| value.set_sensitive(true));
            builder.inner = builder.inner.headers(headers);
            let response = builder.send(false).await.map_err(IntoIo::into_io)?;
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
                body: Box::pin(stream_reader(response.bytes_stream())),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use binstalk_types::errors::FrameExt;

    use super::*;

    #[test]
    fn keeps_the_errors_of_git() {
        let dir = TempDir::new().unwrap();
        Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let err = git_open(dir.path()).unwrap_err();
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
