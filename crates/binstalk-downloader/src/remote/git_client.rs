use binstalk_types::errors::{Error, IntoIo, IteratorExt, from_io};
use futures_util::{StreamExt, stream};
use simple_git::{GitError, HttpClient, HttpResponse, HttpResponseFuture};
use tokio::sync::mpsc;

use super::{Client, Method, StatusCode, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

/// The error of a [`Client`] as it raised it if that is the cause, else the tree
/// of errors of git.
pub fn from_git(err: GitError) -> Error {
    match err.into_http_client_error() {
        Ok(err) => from_io(err),
        Err(err) => err.fold(|frame, children| children.into_iter().raise(frame).into()),
    }
}

/// The requests of git use the same connections and settings as all others,
/// except the mirrors, which may not speak the protocol of git.
impl HttpClient for Client {
    fn send(
        &self,
        url: String,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let url = parse_url(&url).map_err(IntoIo::into_io)?;
            let mut builder = match body {
                Some(body) => self.request(Method::POST, url).body(body),
                None => self.get(url),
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
            // Received in a task, as the read timeout would panic on git's thread once
            // the runtime has shut down.
            let mut body = Box::pin(response.bytes_stream());
            let (tx, mut rx) = mpsc::channel(1);
            tokio::spawn(async move {
                while let Some(chunk) = body.next().await {
                    if tx.send(chunk).await.is_err() {
                        break;
                    }
                }
            });
            Ok(HttpResponse {
                url,
                status,
                headers,
                body: Box::pin(stream_reader(stream::poll_fn(move |cx| rx.poll_recv(cx)))),
            })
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
