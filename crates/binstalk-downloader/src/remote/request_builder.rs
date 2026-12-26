use std::{
    mem,
    time::{Duration, SystemTime},
};

use binstalk_types::{
    SecretString,
    downloader::{self, BoxFuture},
    errors::{Exn, Result},
};
use bytes::Bytes;
use httpdate::parse_http_date;
use reqwest::{
    Method,
    header::{HeaderValue, InvalidHeaderValue},
};
use zeroize::Zeroizing;

use super::{Client, HttpError, ReqwestErrorExt, StatusCode, Url, header, rate_limit_retry_after};

/// A header value for a secret, such as a token.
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
pub(super) struct RequestBuilder {
    pub(super) client: Client,
    pub(super) inner: reqwest::RequestBuilder,
}

impl RequestBuilder {
    pub fn header(self, key: impl AsRef<str>, value: &str) -> Self {
        Self {
            client: self.client,
            inner: self.inner.header(key.as_ref(), value),
        }
    }

    pub fn body(self, body: Bytes) -> Self {
        Self {
            client: self.client,
            inner: self.inner.body(body),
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
pub(super) struct Response {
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

    /// The next chunk of the body, or `None` once it has all been read.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>> {
        match self.inner.chunk().await {
            Ok(chunk) => Ok(chunk),
            Err(err) => Err(err.raise_http(&self.method, self.url())),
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
