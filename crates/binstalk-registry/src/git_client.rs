use std::io::{self, Read};

use binstalk_downloader::remote::{Client, Response, parse_url};
use binstalk_types::errors::{Exn, IntoIo};
use bytes::{Buf, Bytes};
use simple_git::{HttpBody, HttpClient};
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
        let response = self
            .runtime
            .block_on(builder.send(false))
            .map_err(IntoIo::into_io)?;

        let url = response.url().to_string();
        let mut res = http::Response::new(());
        *res.status_mut() = response.status();
        res.headers_mut().clone_from(response.headers());
        let body = Body {
            response,
            chunk: Bytes::new(),
            runtime: self.runtime.clone(),
        };
        Ok((url, res.map(|()| Box::new(body) as HttpBody)))
    }
}

struct Body {
    response: Response,
    chunk: Bytes,
    runtime: Handle,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self
                .runtime
                .block_on(self.response.chunk())
                .map_err(|err: Exn| err.into_io())?
            {
                Some(chunk) => self.chunk = chunk,
                None => return Ok(0),
            }
        }
        let len = buf.len().min(self.chunk.len());
        self.chunk.copy_to_slice(&mut buf[..len]);
        Ok(len)
    }
}
