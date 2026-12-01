use std::{fmt, str::FromStr};

use base64::{Engine, prelude::BASE64_STANDARD};
use binstalk_types::redact_url_userinfo;
use percent_encoding::percent_decode_str;
use reqwest::{
    Request, ResponseBuilderExt,
    header::{AUTHORIZATION, HeaderValue},
};
use thiserror::Error as ThisError;
use tracing::debug;
use url::{Position, Url};

/// Sends the requests for urls under one prefix to another prefix instead,
/// e.g. `https://github.com/` to an Artifactory remote repository that
/// proxies it.
///
/// It is written as `FROM=TO`, e.g.
/// `https://github.com/=https://artifactory.example.com/artifactory/github/`.
/// `FROM` matches whole path segments, so `https://github.com/foo` matches
/// `https://github.com/foo/bar` but not `https://github.com/foobar`.
///
/// The `Authorization` header of a request sent to `TO` is dropped, since
/// it is meant for `FROM` (the same as reqwest does when it follows a
/// redirect to another host); credentials in `TO`
/// (`https://user:password@host/`) are sent to it as basic auth instead.
#[derive(Clone)]
pub struct Mirror {
    from: Url,
    /// As given, with its credentials, see [`Mirror::to`].
    to: Url,
    /// `to` without its credentials, which are in `auth`.
    base: Url,
    auth: Option<HeaderValue>,
}

#[derive(Debug, ThisError)]
#[non_exhaustive]
pub enum MirrorError {
    #[error("expected `FROM=TO`, e.g. `https://github.com/=https://mirror.example.com/github/`")]
    MissingEquals,

    /// The url is left out: `TO` may hold credentials.
    #[error("invalid `{which}` url: {err}")]
    InvalidUrl {
        which: &'static str,
        #[source]
        err: url::ParseError,
    },

    #[error("`{0}` must be an http(s) url without query or fragment")]
    NotAPrefix(Box<str>),

    #[error("`{0}` must not contain credentials, only the mirror may")]
    CredentialsInFrom(Box<str>),

    /// The value is left out: it is a credential.
    #[error("the mirror's credentials are not a valid `Authorization` header")]
    InvalidAuthorization,
}

impl Mirror {
    pub fn new(mut from: Url, mut to: Url) -> Result<Self, MirrorError> {
        for url in [&mut from, &mut to] {
            if !matches!(url.scheme(), "http" | "https")
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(MirrorError::NotAPrefix(redact(url)));
            }
            // So that the prefix ends at a path segment.
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
        }
        if !from.username().is_empty() || from.password().is_some() {
            return Err(MirrorError::CredentialsInFrom(redact(&from)));
        }

        let auth = basic_auth(&to);
        let mut base = to.clone();
        let _ = base.set_username("");
        let _ = base.set_password(None);

        Ok(Self {
            from,
            to,
            base,
            auth,
        })
    }

    /// [`Mirror::new`] with the urls parsed.
    pub fn parse(from: &str, to: &str) -> Result<Self, MirrorError> {
        let parse = |url: &str, which| {
            Url::parse(url).map_err(|err| MirrorError::InvalidUrl { which, err })
        };
        Self::new(parse(from, "FROM")?, parse(to, "TO")?)
    }

    /// The prefix of the urls sent to the mirror.
    pub fn from(&self) -> &Url {
        &self.from
    }

    /// The prefix they are sent to instead, with its credentials, if any.
    pub fn to(&self) -> &Url {
        &self.to
    }

    /// Whether requests to the mirror carry credentials, from `TO` or set
    /// with [`Mirror::with_authorization`] or [`Mirror::with_basic_auth`].
    pub fn has_credentials(&self) -> bool {
        self.auth.is_some()
    }

    /// Sends `value` as the `Authorization` header to the mirror, e.g. a
    /// cargo registry token, which cargo sends as is.
    pub fn with_authorization(mut self, value: &str) -> Result<Self, MirrorError> {
        let mut value =
            HeaderValue::from_str(value).map_err(|_| MirrorError::InvalidAuthorization)?;
        value.set_sensitive(true);
        self.auth = Some(value);
        Ok(self)
    }

    /// Sends `user` and `password` to the mirror as basic auth.
    pub fn with_basic_auth(mut self, user: &str, password: Option<&str>) -> Self {
        self.auth = Some(basic_auth_header(
            user.as_bytes(),
            password.map(str::as_bytes),
        ));
        self
    }

    /// The path of `url` after the prefix `prefix`, if it is under it.
    fn strip_prefix<'u>(prefix: &Url, url: &'u Url) -> Option<&'u str> {
        // Scheme, credentials, host and port must be the same.
        if prefix[..Position::BeforePath] != url[..Position::BeforePath] {
            return None;
        }
        url.path().strip_prefix(prefix.path())
    }

    fn replace_prefix(url: &Url, rest: &str, new_prefix: &Url) -> Url {
        let mut new = new_prefix.clone();
        new.set_path(&format!("{}{rest}", new_prefix.path()));
        new.set_query(url.query());
        new.set_fragment(url.fragment());
        new
    }
}

impl FromStr for Mirror {
    type Err = MirrorError;

    /// Parses `FROM=TO`, see [`Mirror::parse`].
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (from, to) = s.split_once('=').ok_or(MirrorError::MissingEquals)?;
        Self::parse(from, to)
    }
}

fn redact(url: &Url) -> Box<str> {
    redact_url_userinfo(url.as_str()).to_string().into()
}

/// The basic auth header for the credentials in `url`, if it has any.
fn basic_auth(url: &Url) -> Option<HeaderValue> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let user = percent_decode_str(url.username()).collect::<Vec<u8>>();
    let password = url
        .password()
        .map(|password| percent_decode_str(password).collect::<Vec<u8>>());
    Some(basic_auth_header(&user, password.as_deref()))
}

fn basic_auth_header(user: &[u8], password: Option<&[u8]>) -> HeaderValue {
    let mut credentials = user.to_vec();
    credentials.push(b':');
    credentials.extend_from_slice(password.unwrap_or_default());

    let mut header =
        HeaderValue::try_from(format!("Basic {}", BASE64_STANDARD.encode(credentials)))
            .expect("base64 is a valid header value");
    header.set_sensitive(true);
    header
}

impl fmt::Display for Mirror {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.from, redact_url_userinfo(self.to.as_str()))
    }
}

impl fmt::Debug for Mirror {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The [`Mirror`]s of a [`Client`](super::Client): a layer between it and
/// the requests it sends, which sends each request to its mirror and maps
/// the url of the response back.
#[derive(Debug, Default)]
pub(super) struct Mirrors(Box<[Mirror]>);

impl From<Vec<Mirror>> for Mirrors {
    fn from(mirrors: Vec<Mirror>) -> Self {
        Self(mirrors.into())
    }
}

impl Mirrors {
    /// Finds the mirror with the longest `from` prefix of `url`, with the
    /// length of the path it matched.
    fn find(&self, url: &Url) -> Option<(&Mirror, usize)> {
        self.0
            .iter()
            .filter_map(|mirror| {
                Mirror::strip_prefix(&mirror.from, url)
                    .map(|rest| (mirror, url.path().len() - rest.len()))
            })
            .max_by_key(|(_, matched)| *matched)
    }

    /// Whether `url` is sent to a mirror.
    pub(super) fn is_mirrored(&self, url: &Url) -> bool {
        self.find(url).is_some()
    }

    /// Sends `request` with `send`, or a copy of it sent to its mirror if
    /// there is one, whose response then has its url mapped back, so that
    /// callers see the urls they asked for, e.g. when following redirects.
    ///
    /// * `request` - `Request::try_clone` must always return `Some`.
    pub(super) async fn send<E>(
        &self,
        request: &Request,
        send: impl AsyncFnOnce(&Request) -> Result<reqwest::Response, E>,
    ) -> Result<reqwest::Response, E> {
        let Some((mirror, matched)) = self.find(request.url()) else {
            return send(request).await;
        };
        // Boxed, so that the future of a request that is not mirrored has
        // no room for it.
        let mirrored = Box::new(mirror.rewrite(request, matched));
        debug!("Sending it to the mirror: '{}'", mirrored.url());

        send(&mirrored)
            .await
            .map(|response| mirror.unmirror(response))
    }
}

impl Mirror {
    /// A copy of `request`, whose path matched `from` up to `matched`, sent
    /// to `to` instead.
    fn rewrite(&self, request: &Request, matched: usize) -> Request {
        let mut request = request
            .try_clone()
            .expect("the requests a client sends can be cloned");
        let url = request.url();
        *request.url_mut() = Self::replace_prefix(url, &url.path()[matched..], &self.base);

        let headers = request.headers_mut();
        headers.remove(AUTHORIZATION);
        if let Some(auth) = &self.auth {
            headers.insert(AUTHORIZATION, auth.clone());
        }

        request
    }

    /// `url` under `to` mapped back to the url under `from` it mirrors.
    fn unmirror_url(&self, url: &Url) -> Option<Url> {
        let rest = Self::strip_prefix(&self.base, url)?;
        Some(Self::replace_prefix(url, rest, &self.from))
    }

    /// `response` from the mirror, with its url mapped back.
    ///
    /// reqwest can only set the url of a response built from an
    /// [`http::Response`], so it is converted to one and back.
    fn unmirror(&self, response: reqwest::Response) -> reqwest::Response {
        let Some(url) = self.unmirror_url(response.url()) else {
            return response;
        };
        let (mut parts, body) = http::Response::from(response).into_parts();
        let (url_parts, ()) = http::Response::builder()
            .url(url)
            .body(())
            .expect("a response without a status or headers set is valid")
            .into_parts();
        parts.extensions.extend(url_parts.extensions);
        http::Response::from_parts(parts, body).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use reqwest::Method;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn mirrors(specs: &[&str]) -> Mirrors {
        specs
            .iter()
            .map(|spec| spec.parse().unwrap())
            .collect::<Vec<Mirror>>()
            .into()
    }

    /// `request` as it is sent, if it is sent to a mirror.
    fn rewrite(mirrors: &Mirrors, request: &Request) -> Option<Request> {
        let (mirror, matched) = mirrors.find(request.url())?;
        Some(mirror.rewrite(request, matched))
    }

    fn rewritten(mirrors: &Mirrors, from: &str) -> Option<String> {
        rewrite(mirrors, &Request::new(Method::GET, url(from)))
            .map(|request| request.url().to_string())
    }

    #[test]
    fn parse() {
        let mirror: Mirror = "https://github.com=https://mirror.example.com/github"
            .parse()
            .unwrap();
        assert_eq!(
            mirror.to_string(),
            "https://github.com/=https://mirror.example.com/github/"
        );

        for invalid in [
            "https://github.com/",
            "github.com=https://mirror.example.com/",
            "https://github.com/=mirror.example.com",
            "https://github.com/?a=1=https://mirror.example.com/",
            "https://github.com/=https://mirror.example.com/?a=1",
            "https://github.com/=https://mirror.example.com/#a",
            "ftp://github.com/=https://mirror.example.com/",
            "https://u:p@github.com/=https://mirror.example.com/",
        ] {
            assert!(invalid.parse::<Mirror>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn rewrites_urls_under_from() {
        let mirrors = mirrors(&[
            "https://github.com/=https://mirror.example.com/artifactory/github/",
            "https://api.github.com/=https://mirror.example.com/artifactory/github-api/",
        ]);

        assert_eq!(
            rewritten(
                &mirrors,
                "https://github.com/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/a.tgz"
            )
            .as_deref(),
            Some(
                "https://mirror.example.com/artifactory/github/rustsec/rustsec/releases/download/cargo-audit%2Fv0.17.6/a.tgz"
            )
        );
        assert_eq!(
            rewritten(&mirrors, "https://api.github.com/repos/o/r?per_page=100").as_deref(),
            Some("https://mirror.example.com/artifactory/github-api/repos/o/r?per_page=100")
        );
        assert_eq!(
            rewritten(&mirrors, "https://GitHub.com:443").as_deref(),
            Some("https://mirror.example.com/artifactory/github/")
        );

        for untouched in [
            "http://github.com/o/r",
            "https://github.com.evil.com/o/r",
            "https://github.com:8443/o/r",
            "https://user@github.com/o/r",
            "https://static.crates.io/crates/a/a-1.0.0.crate",
        ] {
            assert_eq!(rewritten(&mirrors, untouched), None, "{untouched}");
        }
    }

    #[test]
    fn longest_prefix_wins_at_segment_boundaries() {
        let mirrors = mirrors(&[
            "https://github.com/=https://all.example.com/",
            "https://github.com/cargo-bins=https://bins.example.com/",
        ]);

        assert_eq!(
            rewritten(&mirrors, "https://github.com/cargo-bins/cargo-binstall").as_deref(),
            Some("https://bins.example.com/cargo-binstall")
        );
        assert_eq!(
            rewritten(&mirrors, "https://github.com/cargo-binsx/cargo-binstall").as_deref(),
            Some("https://all.example.com/cargo-binsx/cargo-binstall")
        );
    }

    #[test]
    fn replaces_authorization() {
        let mirrors = mirrors(&[
            "https://github.com/=https://mirror.example.com/",
            "https://api.github.com/=https://us%3Aer:p%40ss@api-mirror.example.com/",
        ]);

        let request = |from: &str| {
            let mut request = Request::new(Method::GET, url(from));
            request
                .headers_mut()
                .insert(AUTHORIZATION, HeaderValue::from_static("Bearer gh-token"));
            rewrite(&mirrors, &request).unwrap_or(request)
        };

        // The GitHub token is not sent to the mirror.
        let to_mirror = request("https://github.com/o/r");
        assert_eq!(to_mirror.headers().get(AUTHORIZATION), None);

        // The mirror's own credentials are, without staying in the url.
        let to_api_mirror = request("https://api.github.com/graphql");
        assert_eq!(
            to_api_mirror.url().as_str(),
            "https://api-mirror.example.com/graphql"
        );
        assert_eq!(
            to_api_mirror.headers()[AUTHORIZATION],
            // base64("us:er:p@ss")
            "Basic dXM6ZXI6cEBzcw=="
        );
        assert!(!mirrors.0[1].to_string().contains("p%40ss"));
        assert!(!mirrors.0[1].to_string().contains("us%3Aer"));
        let token_as_user: Mirror = "https://github.com/=https://TOKEN@mirror.example.com/"
            .parse()
            .unwrap();
        assert_eq!(
            token_as_user.to_string(),
            "https://github.com/=https://<redacted>@mirror.example.com/"
        );

        // Requests that are not mirrored keep their headers.
        let other = request("https://gitlab.com/o/r");
        assert_eq!(other.headers()[AUTHORIZATION], "Bearer gh-token");
    }

    #[test]
    fn credentials_set_on_a_mirror() {
        let mirror: Mirror = "https://github.com/=https://mirror.example.com/"
            .parse()
            .unwrap();
        assert!(!mirror.has_credentials());
        let header = |mirror: &Mirror| {
            let request = Request::new(Method::GET, url("https://github.com/o/r"));
            mirror.rewrite(&request, 1).headers()[AUTHORIZATION].clone()
        };

        let token = mirror.clone().with_authorization("Bearer secret").unwrap();
        assert!(token.has_credentials());
        assert_eq!(header(&token), "Bearer secret");
        assert!(header(&token).is_sensitive());
        assert!(!format!("{token:?}").contains("secret"));

        let basic = mirror.clone().with_basic_auth("us:er", Some("p@ss"));
        // base64("us:er:p@ss")
        assert_eq!(header(&basic), "Basic dXM6ZXI6cEBzcw==");

        assert!(mirror.with_authorization("a\nb").is_err());
    }

    #[test]
    fn unmirror_maps_back() {
        let mirrors = mirrors(&["https://github.com/=https://mirror.example.com/github/"]);

        assert_eq!(
            mirrors.0[0]
                .unmirror_url(&url("https://mirror.example.com/github/Cargo-Bins/x?a#b"))
                .unwrap()
                .as_str(),
            "https://github.com/Cargo-Bins/x?a#b"
        );
        assert_eq!(
            mirrors.0[0].unmirror_url(&url("https://mirror.example.com/gitlab/a")),
            None
        );
    }
}
