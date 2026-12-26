use std::fmt;

use super::{Bytes, Url};
use crate::{SecretString, redact_url};

/// A request for a [`Remote`](super::Remote) to send.
pub struct Request {
    pub url: Url,
    /// What to `POST`, or `None` to `GET`.
    pub body: Option<Bytes>,
    /// Not for secrets, see [`Self::auth`].
    pub headers: Vec<(&'static str, &'static str)>,
    pub auth: Option<Auth>,
}

/// The `Authorization` header of a [`Request`].
#[derive(Debug)]
pub enum Auth {
    Basic {
        user: SecretString,
        password: SecretString,
    },
    Bearer(SecretString),
    /// The whole header.
    Header(SecretString),
}

impl Request {
    pub fn get(url: Url) -> Self {
        Self {
            url,
            body: None,
            headers: Vec::new(),
            auth: None,
        }
    }

    pub fn post(url: Url, body: impl Into<Bytes>) -> Self {
        Self {
            body: Some(body.into()),
            ..Self::get(url)
        }
    }

    pub fn header(mut self, name: &'static str, value: &'static str) -> Self {
        self.headers.push((name, value));
        self
    }

    pub fn auth(self, auth: Option<Auth>) -> Self {
        Self { auth, ..self }
    }
}

/// Without the secrets in it.
impl fmt::Debug for Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let method = if self.body.is_some() { "POST" } else { "GET" };
        write!(f, "{method} {}", redact_url(self.url.as_str()))
    }
}
