use std::{
    fmt, mem,
    ops::{Deref, DerefMut},
    time::{Duration, SystemTime},
};

#[cfg(feature = "json")]
use binstalk_types::errors::ResultExt;
use binstalk_types::{
    SecretString,
    downloader::{self, BoxFuture},
    errors::{Exn, Result},
};
use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryFutureExt};
use httpdate::parse_http_date;
use reqwest::{
    Method,
    header::{HeaderValue, InvalidHeaderValue},
};
use zeroize::Zeroizing;

use super::{Client, HttpError, ReqwestErrorExt, StatusCode, Url, header, rate_limit_retry_after};
use crate::download::resumable::Resumable;

pub use reqwest::Body;

#[cfg(feature = "json")]
pub use serde_json::Error as JsonError;

/// A header value for a secret, such as a token, to pass to
/// [`RequestBuilder::sensitive_header`] for each request.
///
/// It isn't copied: its clones share the buffer of `value`, which is zeroed
/// once the last one is dropped. It is also left out of `Debug` output.
pub fn sensitive_header_value(mut value: SecretString) -> Result<HeaderValue, InvalidHeaderValue> {
    sensitive_header(Zeroizing::new(mem::take(&mut **value).into_bytes()))
}

/// A sensitive header value, which keeps `value` without copying it and
/// zeroes it once its last clone is dropped.
pub(super) fn sensitive_header(
    value: Zeroizing<Vec<u8>>,
) -> Result<HeaderValue, InvalidHeaderValue> {
    let mut value = HeaderValue::from_maybe_shared(Bytes::from_owner(value))?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Debug)]
pub struct RequestBuilder {
    pub(super) client: Client,
    pub(super) inner: reqwest::RequestBuilder,
}

impl RequestBuilder {
    pub fn bearer_auth(self, token: &dyn fmt::Display) -> Self {
        Self {
            client: self.client,
            inner: self.inner.bearer_auth(token),
        }
    }

    pub fn basic_auth(self, username: &dyn fmt::Display, password: &dyn fmt::Display) -> Self {
        Self {
            client: self.client,
            inner: self.inner.basic_auth(username, Some(password)),
        }
    }

    pub fn header(self, key: impl AsRef<str>, value: &str) -> Self {
        Self {
            client: self.client,
            inner: self.inner.header(key.as_ref(), value),
        }
    }

    /// Set a header whose value is a secret, such as a token, best made
    /// with [`sensitive_header_value`].
    ///
    /// Unlike with [`RequestBuilder::header`], the value is marked
    /// [sensitive](HeaderValue::set_sensitive), so it is left out of the
    /// `Debug` output of the request and does not end up in logs, and it
    /// isn't copied.
    pub fn sensitive_header(self, key: impl AsRef<str>, mut value: HeaderValue) -> Self {
        value.set_sensitive(true);
        Self {
            client: self.client,
            inner: self.inner.header(key.as_ref(), value),
        }
    }

    pub fn body(self, body: impl Into<Body>) -> Self {
        Self {
            client: self.client,
            inner: self.inner.body(body.into()),
        }
    }

    pub fn send(self, error_for_status: bool) -> impl Future<Output = Result<Response>> {
        let Self { client, inner } = self;
        // Built here, so that the future holds the request and nothing of
        // the builder it was built from.
        let request = inner.build();

        async move {
            match request {
                // Borrowed where it is: moving it out would keep room for
                // it in the future twice.
                Ok(ref request) => client.0.send_request(request, true, error_for_status).await,
                Err(err) => Err(Exn::from(err.without_url())),
            }
        }
    }
}

#[derive(Debug)]
pub struct Response {
    inner: reqwest::Response,
    method: Method,
    /// The url asked for, if the request was sent to a mirror instead: the
    /// url of `inner` is then the mirror's.
    asked_url: Option<Box<Url>>,
}

impl Response {
    pub(super) fn new(inner: reqwest::Response, method: Method, asked_url: Option<Url>) -> Self {
        Self {
            inner,
            method,
            asked_url: asked_url.map(Box::new),
        }
    }

    pub fn bytes(self) -> impl Future<Output = Result<Bytes>> {
        let url = Box::new(self.url().clone());
        let method = self.method;

        self.inner
            .bytes()
            .map_err(move |err| err.raise_http(&method, &url))
    }

    /// The next chunk of the body, or `None` once it has all been read.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        match self.inner.chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(err) => Err(err.raise_http(&self.method, self.url())),
        }
    }

    pub fn bytes_stream(self) -> impl Stream<Item = Result<Bytes>> {
        let url = Box::new(self.url().clone());
        let method = self.method;

        self.inner
            .bytes_stream()
            .map(move |res| res.map_err(|err| err.raise_http(&method, &url)))
    }

    /// As the response of a [`Remote`](binstalk_types::downloader::Remote).
    ///
    /// Its body is continued with `Range` requests if it breaks partway, if
    /// `repeat` has the client and url of the plain `GET` it is the response to.
    pub(crate) fn into_remote(
        self,
        repeat: Option<(Client, Url)>,
    ) -> Box<dyn downloader::Response> {
        match repeat {
            Some((client, url)) => Box::new(Resumable::new(client, url, self)),
            None => Box::new(self),
        }
    }

    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    /// The url asked for, after the redirects followed, or as it was asked
    /// for if it was sent to a mirror, whatever redirects it passed on.
    pub fn url(&self) -> &Url {
        self.asked_url.as_deref().unwrap_or(self.inner.url())
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn error_for_status_ref(&self) -> Result<&Self> {
        HttpError::check_status(self.method(), self.url(), &self.inner)?;
        Ok(self)
    }

    pub fn error_for_status(self) -> Result<Self> {
        match self.error_for_status_ref() {
            Ok(_) => Ok(self),
            Err(err) => Err(err),
        }
    }

    pub fn headers(&self) -> &header::HeaderMap {
        self.inner.headers()
    }

    #[cfg(feature = "json")]
    pub fn json<T>(self) -> impl Future<Output = Result<T>>
    where
        T: serde::de::DeserializeOwned,
    {
        use futures_util::{FutureExt, future};

        /// Not generic, so that reading the body is compiled once for
        /// every `T`.
        fn bytes_of_success(response: Response) -> impl Future<Output = Result<Bytes>> {
            future::ready(response.error_for_status()).and_then(Response::bytes)
        }

        bytes_of_success(self).map(|bytes| {
            serde_json::from_slice(&bytes?)
                .or_raise_simple_msg("Failed to parse http response body as Json")
        })
    }
}

impl downloader::Response for Response {
    fn last_modified(&self) -> Option<SystemTime> {
        let value = self.headers().get(header::LAST_MODIFIED)?;
        parse_http_date(value.to_str().ok()?).ok()
    }

    fn retry_after(&self) -> Option<Duration> {
        rate_limit_retry_after(self.headers())
    }

    fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
        Box::pin(self.chunk())
    }
}

/// The response to a plain `GET` of a URL, with the [`Client`] that sent it,
/// so that the request can be repeated.
///
/// Converts into a [`Download`](crate::download::Download) of its body,
/// continued with `Range` requests to the URL if it breaks partway, like
/// [`Download::new`](crate::download::Download::new).
#[derive(Debug)]
pub struct GetResponse {
    pub(crate) client: Client,
    pub(crate) url: Url,
    pub(crate) response: Response,
}

impl GetResponse {
    pub fn into_response(self) -> Response {
        self.response
    }
}

impl Deref for GetResponse {
    type Target = Response;

    fn deref(&self) -> &Response {
        &self.response
    }
}

impl DerefMut for GetResponse {
    fn deref_mut(&mut self) -> &mut Response {
        &mut self.response
    }
}
