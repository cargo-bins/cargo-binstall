use std::{
    fmt,
    ops::{Deref, DerefMut},
};

use bytes::Bytes;
use futures_util::{Stream, StreamExt, TryFutureExt};
use reqwest::Method;

use super::{Client, Error, HttpError, Mirror, StatusCode, Url, header, mirror};

pub use reqwest::Body;

#[cfg(feature = "json")]
pub use serde_json::Error as JsonError;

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

    /// Set a header whose value is a secret, such as a token.
    ///
    /// Unlike with [`RequestBuilder::header`], the value is left out of the
    /// `Debug` output of the request, so that it does not end up in logs.
    pub fn sensitive_header(self, key: impl AsRef<str>, value: &str) -> Self {
        fn inner(
            inner: reqwest::RequestBuilder,
            key: &str,
            value: &str,
        ) -> reqwest::RequestBuilder {
            match header::HeaderValue::from_str(value) {
                Ok(mut value) => {
                    value.set_sensitive(true);
                    inner.header(key, value)
                }
                // Let reqwest record the error, which does not hold the value.
                Err(_) => inner.header(key, value),
            }
        }

        Self {
            client: self.client,
            inner: inner(self.inner, key.as_ref(), value),
        }
    }

    pub fn body(self, body: impl Into<Body>) -> Self {
        Self {
            client: self.client,
            inner: self.inner.body(body.into()),
        }
    }

    pub fn send(self, error_for_status: bool) -> impl Future<Output = Result<Response, Error>> {
        let Self { client, inner } = self;
        // Built here, so that the future holds the request and nothing of
        // the builder it was built from.
        let mut request = inner.build();

        async move {
            match request {
                // Borrowed where it is: moving it out would keep room for
                // it in the future twice.
                Ok(ref mut request) => {
                    let mirror = client.mirror(request);
                    client.send_request(request, mirror, error_for_status).await
                }
                Err(err) => Err(err.into()),
            }
        }
    }
}

#[derive(Debug)]
pub struct Response {
    inner: reqwest::Response,
    method: Method,
    /// [`Self::url`] when the response came from a mirror: the url it
    /// mirrors. Boxed, since it is normally `None`.
    unmirrored_url: Option<Box<Url>>,
}

impl Response {
    /// * `mirror` - The mirror the request was sent to, see
    ///   [`Client::mirror`].
    pub(super) fn new(inner: reqwest::Response, method: Method, mirror: Option<&Mirror>) -> Self {
        Self {
            unmirrored_url: mirror
                .and_then(|mirror| mirror::unmirror(mirror, inner.url()))
                .map(Box::new),
            inner,
            method,
        }
    }

    pub fn bytes(self) -> impl Future<Output = Result<Bytes, Error>> {
        self.inner.bytes().map_err(Error::from)
    }

    /// The next chunk of the body, or `None` once it has all been read.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        self.inner.chunk().await.map_err(|err| {
            Error::Http(Box::new(HttpError {
                method: self.method.clone(),
                url: self.inner.url().clone(),
                err,
            }))
        })
    }

    pub fn bytes_stream(self) -> impl Stream<Item = Result<Bytes, Error>> {
        let url = Box::new(self.inner.url().clone());
        let method = self.method;

        self.inner.bytes_stream().map(move |res| {
            res.map_err(|err| {
                Error::Http(Box::new(HttpError {
                    method: method.clone(),
                    url: Url::clone(&*url),
                    err,
                }))
            })
        })
    }

    pub fn status(&self) -> StatusCode {
        self.inner.status()
    }

    /// The final url after redirects, mapped back from a mirror if the
    /// request was sent to one.
    pub fn url(&self) -> &Url {
        self.unmirrored_url.as_deref().unwrap_or(self.inner.url())
    }

    pub fn method(&self) -> &Method {
        &self.method
    }

    pub fn error_for_status_ref(&self) -> Result<&Self, Error> {
        match self.inner.error_for_status_ref() {
            Ok(_) => Ok(self),
            Err(err) => Err(Error::Http(Box::new(HttpError {
                method: self.method().clone(),
                url: self.inner.url().clone(),
                err,
            }))),
        }
    }

    pub fn error_for_status(self) -> Result<Self, Error> {
        match self.error_for_status_ref() {
            Ok(_) => Ok(self),
            Err(err) => Err(err),
        }
    }

    pub fn headers(&self) -> &header::HeaderMap {
        self.inner.headers()
    }

    #[cfg(feature = "json")]
    pub fn json<T>(self) -> impl Future<Output = Result<T, Error>>
    where
        T: serde::de::DeserializeOwned,
    {
        use futures_util::FutureExt;

        /// Not generic, so that reading the body is compiled once for
        /// every `T`.
        async fn bytes_of_success(response: Response) -> Result<Bytes, Error> {
            response.error_for_status()?.bytes().await
        }

        bytes_of_success(self).map(|bytes| Ok(serde_json::from_slice(&bytes?)?))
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
