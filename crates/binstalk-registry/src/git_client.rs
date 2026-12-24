use binstalk_downloader::remote::{Client, parse_url};
use binstalk_types::errors::IntoIo;
use futures_util::TryStreamExt;
use simple_git::{HttpBody, HttpClient, HttpResponseFuture};

/// Sends the requests of git with a [`Client`], so that they use the same
/// connections and settings as all others, except its mirrors, which may not
/// speak the protocol of git.
pub struct GitHttpClient(Client);

impl GitHttpClient {
    pub fn new(client: Client) -> Self {
        Self(client)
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

            let url = response.url().to_string();
            let mut res = http::Response::new(());
            *res.status_mut() = response.status();
            res.headers_mut().clone_from(response.headers());
            let body = response.bytes_stream().map_err(IntoIo::into_io);
            Ok((url, res.map(|()| Box::pin(body) as HttpBody)))
        })
    }
}
