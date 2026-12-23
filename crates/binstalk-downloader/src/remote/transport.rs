use std::fmt;

use futures_util::future::BoxFuture;
use reqwest::{Request, Response};

use super::ReqwestError;

/// Sends the requests of a [`Client`](super::Client), see
/// [`ClientBuilder::transport`](super::ClientBuilder::transport).
///
/// A [`Response`] can be made from an `http::Response`, with its url set by
/// [`reqwest::ResponseBuilderExt::url`]: without it, the request looks
/// redirected.
pub trait Transport: fmt::Debug + Send + Sync {
    /// Send the [`reqwest::Request`], as [`reqwest::Client::execute`] does.
    fn execute(&self, request: Request) -> BoxFuture<'_, Result<Response, ReqwestError>>;
}

impl Transport for reqwest::Client {
    fn execute(&self, request: Request) -> BoxFuture<'_, Result<Response, ReqwestError>> {
        Box::pin(reqwest::Client::execute(self, request))
    }
}
