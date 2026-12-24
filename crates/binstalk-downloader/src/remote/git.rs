use std::{path::Path, sync::Arc};

use binstalk_types::errors::{IntoIo, IteratorExt, Result, downcast_into_exn};
use compact_str::{CompactString, ToCompactString};
use simple_git::{
    GitCancellationToken, GitError, GitReference, GitUrl, HttpClient, HttpResponse,
    HttpResponseFuture, Repository, RepositoryBuilder,
};
use tokio::task::spawn_blocking;

use super::{Client, Method, StatusCode, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

impl Client {
    /// Run `f`, which may block, with git using this client for its requests.
    ///
    /// Git stops if the future is dropped.
    pub async fn git<T, F>(&self, f: F) -> Result<T>
    where
        T: Send + 'static,
        F: FnOnce(Git) -> Result<T> + Send + 'static,
    {
        let cancellation_token = GitCancellationToken::default();
        let cancel_on_drop = cancellation_token.clone().cancel_on_drop();
        let git = Git {
            builder: Repository::builder()
                .http_client(Arc::new(GitClient(self.clone())))
                .cancellation_token(cancellation_token.clone()),
            cancellation_token,
        };
        let ret = spawn_blocking(|| f(git)).await?;
        cancel_on_drop.disarm();
        ret
    }
}

/// The operations of git, from [`Client::git`]. All of them block.
///
/// The default one has no client, for local repositories.
#[derive(Debug, Default)]
pub struct Git {
    builder: RepositoryBuilder,
    cancellation_token: GitCancellationToken,
}

impl Git {
    pub fn open(&self, path: &Path) -> Result<GitRepository> {
        wrap(self.builder.open(path)).map(GitRepository)
    }

    pub fn init(&self, path: &Path) -> Result<GitRepository> {
        wrap(self.builder.init(path)).map(GitRepository)
    }

    pub fn shallow_clone_reference(
        &self,
        url: GitUrl,
        path: &Path,
        reference: GitReference<'_>,
    ) -> Result<GitRepository> {
        wrap(self.builder.shallow_clone_reference(url, path, reference)).map(GitRepository)
    }

    /// See [`Repository::fetch_head`].
    pub fn fetch_head(&self, repo: &GitRepository, url: GitUrl, shallow: bool) -> Result<bool> {
        let token = Some(self.cancellation_token.clone());
        wrap(repo.0.fetch_head(url, shallow, token))
    }
}

/// A [`Repository`] with our errors.
#[derive(Debug)]
pub struct GitRepository(Repository);

impl GitRepository {
    pub fn git_dir(&self) -> &Path {
        self.0.git_dir()
    }

    pub fn is_shallow(&self) -> Result<bool> {
        wrap(self.0.is_shallow())
    }

    pub fn get_head_commit_hash(&self) -> Result<CompactString> {
        wrap(self.0.get_head_commit_hash()).map(|hash| hash.to_compact_string())
    }

    /// See [`Repository::get_entry_data_by_ref_and_path`].
    pub fn get_entry_data_by_ref_and_path(
        &self,
        reference: &str,
        path: impl AsRef<Path>,
    ) -> Result<Option<Vec<u8>>> {
        wrap(self.0.get_entry_data_by_ref_and_path(reference, path))
    }
}

/// The error of a [`Client`] as it raised it if that is the cause, else the tree
/// of errors of git.
fn wrap<T>(res: Result<T, GitError>) -> Result<T> {
    res.map_err(|err| {
        downcast_into_exn(err, GitError::downcast_any_ref).unwrap_or_else(|err| {
            err.fold(|frame, children| children.into_iter().raise(frame).into())
        })
    })
}

/// The requests of git use the same connections and settings as all others,
/// except the mirrors, which may not speak the protocol of git.
struct GitClient(Client);

impl HttpClient for GitClient {
    fn send(
        &self,
        url: String,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let url = parse_url(&url).map_err(IntoIo::into_io)?;
            let mut builder = match body {
                Some(body) => self.0.request(Method::POST, url).body(body),
                None => self.0.get(url),
            };
            builder.use_mirrors = false;
            for (name, value) in &headers {
                builder = builder.sensitive_header(name, value.clone());
            }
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

    use binstalk_types::{TempDir, errors::FrameExt};

    use super::*;

    #[test]
    fn keeps_the_errors_of_git() {
        let dir = TempDir::new().unwrap();
        let git = Git::default();
        git.init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let err = git.open(dir.path()).unwrap_err();
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
