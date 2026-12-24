use std::{
    future::Future,
    io::{self, Read},
};

use binstalk_downloader::remote::{Client, Response, StatusCode, parse_url};
use binstalk_types::errors::{Error, IntoIo, IteratorExt, Result, from_io};
use bytes::{Buf, Bytes};
use simple_git::{GitError, HttpBody, HttpClient};
use tokio::runtime::Handle;

/// Sends the requests of git with a [`Client`], so that they use the same
/// connections and settings as all others, except its mirrors, which may not
/// speak the protocol of git.
///
/// It has to be made on a tokio runtime, and used where blocking is fine.
pub struct GitHttpClient {
    client: Client,
    runtime: Handle,
}

impl GitHttpClient {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            runtime: Handle::current(),
        }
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
    fn send(
        &self,
        request: http::Request<Vec<u8>>,
    ) -> io::Result<(String, http::Response<HttpBody>)> {
        let (parts, body) = request.into_parts();
        let url = parse_url(&parts.uri.to_string()).map_err(IntoIo::into_io)?;
        let mut builder = self
            .client
            .request(parts.method, url)
            .without_mirrors()
            .body(body);
        for (name, value) in &parts.headers {
            builder = builder.sensitive_header(name, value.clone());
        }
        let response = block_on(&self.runtime, builder.send(false))?;
        let response = match response.status() {
            // gix asks for credentials.
            StatusCode::UNAUTHORIZED => response,
            _ => response.error_for_status().map_err(IntoIo::into_io)?,
        };

        let url = response.url().to_string();
        let mut res = http::Response::new(());
        *res.status_mut() = response.status();
        res.headers_mut().clone_from(response.headers());
        let body = Body {
            response: Some(response),
            chunk: Bytes::new(),
            runtime: self.runtime.clone(),
        };
        Ok((url, res.map(|()| Box::new(body) as HttpBody)))
    }
}

/// Wait for `future`, which is cancelled when the runtime shuts down.
///
/// It is run as a task, since polling a timer here once the runtime has shut
/// down panics.
fn block_on<T: Send + 'static>(
    runtime: &Handle,
    future: impl Future<Output = Result<T>> + Send + 'static,
) -> io::Result<T> {
    runtime
        .block_on(runtime.spawn(future))
        .map_err(io::Error::other)?
        .map_err(IntoIo::into_io)
}

struct Body {
    /// `None` once it has all been read, or failed.
    response: Option<Response>,
    chunk: Bytes,
    runtime: Handle,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            let Some(mut response) = self.response.take() else {
                return Ok(0);
            };
            let next = block_on(&self.runtime, async move {
                Ok(response.chunk().await?.map(|chunk| (response, chunk)))
            })?;
            if let Some((response, chunk)) = next {
                self.response = Some(response);
                self.chunk = chunk;
            }
        }
        let len = buf.len().min(self.chunk.len());
        self.chunk.copy_to_slice(&mut buf[..len]);
        Ok(len)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::{NonZeroU16, NonZeroU64},
        time::Duration,
    };

    use binstalk_downloader::test_server::TestServer;
    use binstalk_types::errors::FrameExt;
    use simple_git::Repository;
    use tokio::runtime::Runtime;

    use super::*;

    #[test]
    fn from_git_keeps_the_errors_of_git() {
        let open = || Repository::open("/does/not/exist".as_ref()).unwrap_err();
        let expected = Error::from(open()).display_chain().to_string();
        assert!(expected.contains(": "), "{expected}");
        assert_eq!(from_git(open()).display_chain().to_string(), expected);
    }

    /// Polling a timer of the client then would panic, which aborts a release
    /// build.
    #[test]
    fn reading_after_the_runtime_shut_down_is_an_error() {
        let runtime = Runtime::new().unwrap();
        let (client, url) = runtime.block_on(async {
            let builder = Client::default_builder(
                "cargo-binstall-test",
                None,
                true,
                Default::default(),
                &mut std::iter::empty(),
            )
            .map(|builder| builder.read_timeout(Duration::from_secs(30)));
            let client = Client::from_builder(builder, NonZeroU16::MIN, NonZeroU64::MIN).unwrap();

            let server = TestServer::bind().await;
            let url = server.url("/").to_string();
            server.serve_forever("HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\npart");
            (GitHttpClient::new(client), url)
        });

        let request = || http::Request::get(&url).body(Vec::new()).unwrap();
        let mut body = client.send(request()).unwrap().1.into_body();
        body.read_exact(&mut [0; 4]).unwrap();

        drop(runtime);
        body.read_exact(&mut [0; 4]).unwrap_err();
        assert!(client.send(request()).is_err());
    }
}
