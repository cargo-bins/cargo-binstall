use binstalk_types::errors::IntoIo;
use futures_util::{StreamExt, stream};
use simple_git::{HttpClient, HttpResponse, HttpResponseFuture};
use tokio::sync::mpsc;

use super::{Client, Method, header::HeaderMap, parse_url};
use crate::utils::stream_reader;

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
