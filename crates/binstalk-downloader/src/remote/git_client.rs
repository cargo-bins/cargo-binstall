use binstalk_types::errors::IntoIo;
use simple_git::{HttpClient, HttpResponse, HttpResponseFuture};

use super::{Client, Method, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

/// The requests of git use the same connections and settings as all others,
/// except the mirrors, which may not speak the protocol of git.
impl HttpClient for Client {
    fn send(
        &self,
        url: String,
        mut headers: HeaderMap,
        body: Option<Vec<u8>>,
    ) -> HttpResponseFuture<'_> {
        Box::pin(async move {
            let url = parse_url(&url).map_err(IntoIo::into_io)?;
            let mut builder = match body {
                Some(body) => self.request(Method::POST, url).body(body),
                None => self.get(url),
            };
            builder.use_mirrors = false;
            // A header may have a token, e.g. of git's `http.extraHeader`.
            headers
                .values_mut()
                .for_each(|value| value.set_sensitive(true));
            builder.inner = builder.inner.headers(headers);
            let response = builder.send(false).await.map_err(IntoIo::into_io)?;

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
