use std::{env, ffi::OsStr, path::Path};

use binstalk_types::{
    TempDir,
    errors::{Error, IntoIo, IteratorExt, Result, downcast_into_exn},
    fs::Fs,
};
use compact_str::{CompactString, ToCompactString};
use percent_encoding::percent_decode_str;
use simple_git::{
    GitCancellationToken, GitError, GitReference as Borrowed, GitUrl, HttpClient, HttpResponse,
    HttpResponseFuture, Repository, RepositoryBuilder,
};

use super::{Client, Inner, StatusCode, Url, header::HeaderMap, parse_url};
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

/// The operations of git we use, all of them block. Their requests are sent by
/// this client.
impl Client {
    /// Clone only the commit of `reference` and check it out in a new temporary
    /// directory made with `fs`, which git itself doesn't use.
    ///
    /// Also returns its hash.
    pub fn git_shallow_clone(
        &self,
        fs: &dyn Fs,
        url: &Url,
        reference: &GitReference,
        cancellation_token: GitCancellationToken,
    ) -> Result<(TempDir, CompactString)> {
        let dir = fs.create_temp_dir(OsStr::new(".tmp"), &env::temp_dir())?;
        let inner = || {
            self.git_builder()
                .cancellation_token(cancellation_token)
                .shallow_clone_reference(git_url(url)?, dir.path(), reference.as_borrowed())?
                .get_head_commit_hash()
                .map(|hash| hash.to_compact_string())
        };
        let hash = inner().map_err(from_git)?;
        Ok((dir, hash))
    }

    /// Fetch the `HEAD` of `url` as [`GitRepository::FETCHED_HEAD`] into the clone
    /// at `path`, which stays shallow or full, or into a new shallow one if `init`.
    ///
    /// Also returns what [`Repository::fetch_head`] does.
    pub fn git_fetch_head(
        &self,
        url: &Url,
        path: &Path,
        init: bool,
        cancellation_token: GitCancellationToken,
    ) -> Result<(GitRepository, bool)> {
        let inner = || {
            let builder = self.git_builder();
            let repo = if init {
                builder.init(path)?
            } else {
                builder.open(path)?
            };
            let shallow = init || repo.is_shallow()?;
            let fetched = repo.fetch_head(git_url(url)?, shallow, Some(cancellation_token))?;
            Ok((GitRepository(repo), fetched))
        };
        inner().map_err(from_git)
    }

    /// [`Repository::open`]
    pub fn git_open(&self, path: &Path) -> Result<GitRepository> {
        self.git_builder()
            .open(path)
            .map(GitRepository)
            .map_err(from_git)
    }

    fn git_builder(&self) -> RepositoryBuilder {
        Repository::builder().http_client(self.0.clone())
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

/// A [`Repository`] whose methods return our error.
#[derive(Debug)]
pub struct GitRepository(Repository);

impl GitRepository {
    /// [`Repository::FETCHED_HEAD`]
    pub const FETCHED_HEAD: &'static str = Repository::FETCHED_HEAD;

    /// [`Repository::git_dir`]
    pub fn git_dir(&self) -> &Path {
        self.0.git_dir()
    }

    /// [`Repository::get_entry_data_by_ref_and_path`]
    pub fn read(&self, reference: &str, path: impl AsRef<Path>) -> Result<Option<Vec<u8>>> {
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
                body: Box::pin(stream_reader(response.bytes_stream())),
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        num::{NonZeroU16, NonZeroU64},
    };

    use binstalk_types::errors::FrameExt;

    use super::*;

    #[test]
    fn decodes_the_path_of_a_file_url() {
        for path in ["/my repo", "/\u{fc}", "/a#b", "/100%x"] {
            let url = Url::parse(&format!("file://{path}")).unwrap();
            assert_eq!(git_url(&url).unwrap().to_string(), format!("file://{path}"));
        }
    }

    #[test]
    fn keeps_the_errors_of_git() {
        let dir = TempDir::new().unwrap();
        Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let client = Client::from_builder(
            reqwest::ClientBuilder::new(),
            NonZeroU16::MIN,
            NonZeroU64::MIN,
        )
        .unwrap();
        let err = client.git_open(dir.path()).unwrap_err();
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
