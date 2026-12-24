use binstalk_downloader::remote::{Client, StatusCode, parse_url};
use binstalk_types::errors::{Error, IntoIo, IteratorExt, from_io};
use futures_util::TryStreamExt;
use simple_git::{GitError, HttpBody, HttpClient, HttpResponseFuture};

/// Sends the requests of git with a [`Client`], so that they use the same
/// connections and settings as all others, except its mirrors, which may not
/// speak the protocol of git.
pub struct GitHttpClient(Client);

impl GitHttpClient {
    pub fn new(client: Client) -> Self {
        Self(client)
    }
}

/// The error of a [`GitHttpClient`] as [`Client`] raised it if that is the
/// cause, else the tree of errors of git.
pub fn from_git(err: GitError) -> Error {
    match err.into_http_client_error() {
        Ok(err) => from_io(err),
        Err(err) => err.fold(|frame, children| children.into_iter().raise(frame).into()),
    }
}

impl HttpClient for GitHttpClient {
    fn send(&self, request: http::Request<Vec<u8>>) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let (parts, body) = request.into_parts();
            let url = parse_url(&parts.uri.to_string()).map_err(IntoIo::into_io)?;
            let mut builder = self
                .0
                .request(parts.method, url)
                .without_mirrors()
                .body(body);
            for (name, value) in &parts.headers {
                builder = builder.sensitive_header(name, value.clone());
            }
            let response = builder.send(false).await.map_err(IntoIo::into_io)?;
            let response = match response.status() {
                // gix asks for credentials.
                StatusCode::UNAUTHORIZED => response,
                _ => response.error_for_status().map_err(IntoIo::into_io)?,
            };

            let url = response.url().to_string();
            let mut res = http::Response::new(());
            *res.status_mut() = response.status();
            res.headers_mut().clone_from(response.headers());
            let body = response.bytes_stream().map_err(IntoIo::into_io);
            Ok((url, res.map(|()| Box::pin(body) as HttpBody)))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use binstalk_types::{TempDir, errors::FrameExt};
    use simple_git::Repository;

    use super::*;

    #[test]
    fn from_git_keeps_the_errors_of_git() {
        let dir = TempDir::new().unwrap();
        Repository::init(dir.path()).unwrap();
        fs::write(dir.path().join(".git/config"), "[core").unwrap();
        let err = from_git(Repository::open(dir.path()).unwrap_err());
        let err = err.display_chain().to_string();
        assert!(err.contains("Could not parse configuration: "), "{err}");
        // `Error::from` also shows how gix classifies the error.
        assert!(!err.contains("Validation"), "{err}");
    }
}
