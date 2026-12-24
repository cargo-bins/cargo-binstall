use std::{path::Path, sync::Arc};

use binstalk_types::errors::{Error, IntoIo, IteratorExt, Result, downcast_into_exn};
use compact_str::{CompactString, ToCompactString};
use simple_git::{
    GitCancellationToken, GitError, GitReference, GitUrl, HttpClient, HttpResponse,
    HttpResponseFuture, Repository, RepositoryBuilder,
};

use super::{Client, Method, StatusCode, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

/// The operations of git we use, all of them block. Their requests are sent by
/// this client.
impl Client {
    /// Clone only the commit of `reference` and check it out in `path`.
    ///
    /// Returns its hash.
    pub fn git_shallow_clone(
        &self,
        url: GitUrl,
        path: &Path,
        reference: GitReference<'_>,
        cancellation_token: GitCancellationToken,
    ) -> Result<CompactString> {
        let repo = self
            .git_builder()
            .cancellation_token(cancellation_token)
            .shallow_clone_reference(url, path, reference)
            .map_err(from_git)?;
        let hash = repo.get_head_commit_hash().map_err(from_git)?;
        Ok(hash.to_compact_string())
    }

    /// Fetch the `HEAD` of `url` as [`Repository::FETCHED_HEAD`] into the clone at
    /// `path`, which stays shallow or full, or into a new shallow one if `init`.
    ///
    /// Also returns what [`Repository::fetch_head`] does.
    pub fn git_fetch_head(
        &self,
        url: GitUrl,
        path: &Path,
        init: bool,
        cancellation_token: GitCancellationToken,
    ) -> Result<(GitRepository, bool)> {
        let builder = self.git_builder();
        let repo = if init {
            builder.init(path)
        } else {
            builder.open(path)
        }
        .map_err(from_git)?;
        let shallow = init || repo.is_shallow().map_err(from_git)?;
        let fetched = repo
            .fetch_head(url, shallow, Some(cancellation_token))
            .map_err(from_git)?;
        Ok((GitRepository(repo), fetched))
    }

    fn git_builder(&self) -> RepositoryBuilder {
        Repository::builder().http_client(Arc::new(GitClient(self.clone())))
    }
}

/// A [`Repository`] to read from, with our errors.
#[derive(Debug)]
pub struct GitRepository(Repository);

impl GitRepository {
    pub fn open(path: &Path) -> Result<Self> {
        Repository::open(path).map(Self).map_err(from_git)
    }

    pub fn git_dir(&self) -> &Path {
        self.0.git_dir()
    }

    /// See [`Repository::get_entry_data_by_ref_and_path`].
    pub fn get_entry_data_by_ref_and_path(
        &self,
        reference: &str,
        path: impl AsRef<Path>,
    ) -> Result<Option<Vec<u8>>> {
        self.0
            .get_entry_data_by_ref_and_path(reference, path)
            .map_err(from_git)
    }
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
        Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let err = GitRepository::open(dir.path()).unwrap_err();
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
