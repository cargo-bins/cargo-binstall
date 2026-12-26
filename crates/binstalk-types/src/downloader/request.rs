use zeroize::Zeroizing;

use super::{BoxFuture, Response};
use crate::errors::Result;

/// A request that isn't sent yet, made by [`Remote::get`](super::Remote::get) or
/// [`Remote::post`](super::Remote::post).
///
/// If one of its headers is invalid, [`Self::send`] fails.
pub trait RequestBuilder: Send {
    fn header(self: Box<Self>, name: &str, value: &str) -> Box<dyn RequestBuilder>;

    /// [`Self::header`] for a secret, such as a token, which is left out of any logs.
    fn sensitive_header(self: Box<Self>, name: &str, value: &str) -> Box<dyn RequestBuilder>;

    fn basic_auth(self: Box<Self>, user: &str, password: &str) -> Box<dyn RequestBuilder>;

    fn bearer_auth(self: Box<Self>, token: &str) -> Box<dyn RequestBuilder> {
        // Made in one go, so that no copy of the token is left.
        let value = Zeroizing::new(["Bearer ", token].concat());
        self.sensitive_header("authorization", &value)
    }

    /// Send it, following redirects. Any answer but a success is an error, see
    /// [`Remote::error_kind`](super::Remote::error_kind).
    fn send(self: Box<Self>) -> BoxFuture<'static, Result<Box<dyn Response>>>;
}
