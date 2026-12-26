use std::{fmt, future::Future, ops::Deref, str::FromStr};

use base64::{Engine, prelude::BASE64_STANDARD};
use binstalk_types::{
    SecretString, SecretUrl,
    errors::{Exn, Result},
    redact_url,
};
use futures_util::FutureExt;
use percent_encoding::percent_decode_str;
use reqwest::{
    Request,
    header::{AUTHORIZATION, HeaderValue},
};
use thiserror::Error as ThisError;
use tracing::debug;
use url::{Position, Url};
use zeroize::Zeroizing;

use super::{MirrorUnauthorized, Response, StatusCode, request_builder::sensitive_header};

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
///
/// The credentials are kept as secrets, zeroed when dropped (best effort:
/// not the strings it was parsed from, nor copies made while sending) and
/// left out of its `Debug` and `Display` output.
#[derive(Clone)]
pub struct Mirror {
    from: Url,
    /// `TO` without its credentials.
    to: Url,
    /// `TO` as given, if it has credentials, see
    /// [`Mirror::to_with_credentials`].
    to_with_credentials: Option<SecretUrl>,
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
}

impl Mirror {
    pub fn new(mut from: Url, to: Url) -> Result<Self, MirrorError> {
        for url in [&from, &to] {
            if !matches!(url.scheme(), "http" | "https")
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(MirrorError::NotAPrefix(redact(url)));
            }
        }
        if !from.username().is_empty() || from.password().is_some() {
            return Err(MirrorError::CredentialsInFrom(redact(&from)));
        }

        let auth = basic_auth(&to);
        // `TO` with credentials is kept as given: changing it in place could
        // leave a copy of them in a buffer it outgrew, or in its spare
        // capacity. The one requests go to is parsed again without them.
        let (mut to, to_with_credentials) = if auth.is_some() {
            let without = Url::parse(&format!(
                "{}://{}",
                to.scheme(),
                &to[Position::BeforeHost..]
            ))
            .expect("the same url without credentials");
            (without, Some(SecretUrl::from_url(to)))
        } else {
            (to, None)
        };
        for url in [&mut from, &mut to] {
            // So that the prefix ends at a path segment.
            if !url.path().ends_with('/') {
                url.set_path(&format!("{}/", url.path()));
            }
        }

        Ok(Self {
            from,
            to,
            to_with_credentials,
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

    /// The prefix they are sent to instead, without its credentials.
    pub fn to(&self) -> &Url {
        &self.to
    }

    /// `TO` as given, if it has credentials, e.g. to write it back to where
    /// it was read from.
    pub fn to_with_credentials(&self) -> Option<&SecretUrl> {
        self.to_with_credentials.as_ref()
    }

    /// Whether requests to the mirror carry credentials, from `TO` or set
    /// with [`Mirror::with_authorization`] or [`Mirror::with_basic_auth`].
    pub fn has_credentials(&self) -> bool {
        self.auth.is_some()
    }

    /// Sends `value` as the `Authorization` header to the mirror, e.g. a
    /// cargo registry token, which cargo sends as is, made with
    /// [`sensitive_header_value`](super::sensitive_header_value). It is
    /// marked [sensitive](HeaderValue::set_sensitive).
    pub fn with_authorization(mut self, mut value: HeaderValue) -> Self {
        value.set_sensitive(true);
        self.auth = Some(value);
        self
    }

    /// Sends `user` and `password` to the mirror as basic auth.
    ///
    /// Both are secrets: a token is commonly passed as either of them.
    pub fn with_basic_auth(mut self, user: &SecretString, password: Option<&SecretString>) -> Self {
        self.auth = Some(basic_auth_header(
            user.as_bytes(),
            password.map(|password| password.as_bytes()),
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

    /// `url`, whose path matched `from` up to `matched`, under `to` instead.
    fn mirrored_url(&self, url: &Url, matched: usize) -> Url {
        let mut new = self.to.clone();
        new.set_path(&format!("{}{}", self.to.path(), &url.path()[matched..]));
        new.set_query(url.query());
        new.set_fragment(url.fragment());
        new
    }
}

/// From binstall.toml's `[mirrors]` `FROM = TO`.
impl TryFrom<(String, SecretString)> for Mirror {
    type Error = MirrorError;

    fn try_from((from, to): (String, SecretString)) -> Result<Self, Self::Error> {
        Self::parse(&from, &to)
    }
}

/// Back to binstall.toml's `FROM = TO`, `TO` with its credentials.
impl<'a> From<&'a Mirror> for (&'a str, &'a str) {
    fn from(mirror: &'a Mirror) -> Self {
        let to = mirror
            .to_with_credentials()
            .map_or(mirror.to.as_str(), |to| to.as_str());
        (mirror.from.as_str(), to)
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
    redact_url(url.as_str()).to_string().into()
}

/// The basic auth header for the credentials in `url`, if it has any.
fn basic_auth(url: &Url) -> Option<HeaderValue> {
    if url.username().is_empty() && url.password().is_none() {
        return None;
    }
    let decode = |s: &str| {
        // Large enough not to grow, which would leave a copy behind.
        let mut decoded = Zeroizing::new(Vec::with_capacity(s.len()));
        decoded.extend(percent_decode_str(s));
        decoded
    };
    let user = decode(url.username());
    let password = url.password().map(decode);
    Some(basic_auth_header(
        &user,
        password.as_deref().map(Vec::as_slice),
    ))
}

pub(super) fn basic_auth_header(user: &[u8], password: Option<&[u8]>) -> HeaderValue {
    let mut credentials = Zeroizing::new(Vec::with_capacity(
        user.len() + 1 + password.map_or(0, <[u8]>::len),
    ));
    credentials.extend_from_slice(user);
    credentials.push(b':');
    credentials.extend_from_slice(password.unwrap_or_default());

    // Encoded in place: growing would leave a copy behind.
    const BASIC: &[u8] = b"Basic ";
    let len = base64::encoded_len(credentials.len(), true).expect("not too long");
    let mut header = Zeroizing::new(vec![0; BASIC.len() + len]);
    let (basic, encoded) = header.split_at_mut(BASIC.len());
    basic.copy_from_slice(BASIC);
    BASE64_STANDARD
        .encode_slice(&*credentials, encoded)
        .expect("sized for it");
    sensitive_header(header).expect("base64 is a valid header value")
}

impl fmt::Display for Mirror {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.to_with_credentials {
            Some(to) => write!(f, "{}={}", self.from, redact_url(to.as_str())),
            None => write!(f, "{}={}", self.from, self.to),
        }
    }
}

impl fmt::Debug for Mirror {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// The [`Mirror`]s of a [`Client`](super::Client): a layer between it and
/// the requests it sends, which sends each request to its mirror.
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
    /// there is one, whose response keeps the url of `request`, so that
    /// callers see the urls they asked for.
    ///
    /// A 401 from the mirror itself is an error, rather than a response that
    /// reads as missing: every other request to it would be refused too.
    ///
    /// * `request` - `Request::try_clone` must always return `Some`.
    /// * `use_mirrors` - `false` to send `request` itself in any case.
    pub(super) fn send<'a, Fut>(
        &'a self,
        request: &'a Request,
        use_mirrors: bool,
        send: impl FnOnce(ToSend<'a>) -> Fut,
    ) -> impl Future<Output = Result<Response>> + 'a
    where
        Fut: Future<Output = Result<reqwest::Response>> + 'a,
    {
        // The mirror, with the url `request` is sent to there.
        let mut mirrored = None;
        let to_send = match self.find(request.url()).filter(|_| use_mirrors) {
            Some((mirror, matched)) => {
                // Boxed as the error takes it, which keeps the future small.
                let url = Box::new(mirror.mirrored_url(request.url(), matched));
                debug!("Sending it to the mirror: '{}'", redact_url(url.as_str()));

                let mut request = request
                    .try_clone()
                    .expect("the requests a client sends can be cloned");
                *request.url_mut() = Url::clone(&url);
                let headers = request.headers_mut();
                headers.remove(AUTHORIZATION);
                if let Some(auth) = &mirror.auth {
                    headers.insert(AUTHORIZATION, auth.clone());
                }

                mirrored = Some((mirror, url));
                ToSend::Mirrored(Box::new(request))
            }
            None => ToSend::Asked(request),
        };

        send(to_send).map(move |response| {
            let response = response?;
            let asked_url = match mirrored {
                // Not one from where the mirror redirected to.
                Some((mirror, url))
                    if response.status() == StatusCode::UNAUTHORIZED
                        && response.url().origin() == mirror.to.origin() =>
                {
                    return Err(Exn::from(MirrorUnauthorized {
                        // Where it was sent, rather than the url that
                        // answered, which the mirror may have redirected to.
                        url,
                        sent_credentials: mirror.has_credentials(),
                    }));
                }
                Some(_) => Some(request.url().clone()),
                None => None,
            };
            Ok(Response::new(response, request.method().clone(), asked_url))
        })
    }
}

/// The request [`Mirrors::send`] sends: the one asked for, or a copy of it
/// sent to its mirror, boxed so that a request that is not mirrored has no
/// room for it.
pub(super) enum ToSend<'a> {
    Asked(&'a Request),
    Mirrored(Box<Request>),
}

impl Deref for ToSend<'_> {
    type Target = Request;

    fn deref(&self) -> &Request {
        match self {
            Self::Asked(request) => request,
            Self::Mirrored(request) => request,
        }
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
        let mut sent = None;
        let _ = mirrors
            .send(request, true, |to_send| {
                if let ToSend::Mirrored(request) = to_send {
                    sent = Some(*request);
                }
                // Never sent: only the request is wanted.
                std::future::pending()
            })
            .now_or_never();
        sent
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

        // `TO` with credentials is kept as given, only the url requests are
        // sent to gets the `/`.
        let mirror: Mirror = "https://github.com/=https://u:p@mirror.example.com/github"
            .parse()
            .unwrap();
        assert_eq!(mirror.to().as_str(), "https://mirror.example.com/github/");
        assert_eq!(
            mirror.to_with_credentials().unwrap().as_str(),
            "https://u:p@mirror.example.com/github"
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

        // The error shows which url is wrong, without the credentials, even
        // where there is no `scheme://` to find them after.
        for (invalid, expected, secret) in [
            (
                "https://github.com/=user:token@mirror.example.com/github/",
                "`<redacted>@mirror.example.com/github/`",
                "token",
            ),
            (
                "https://github.com/=user:to/ken@mirror.example.com/",
                "`<redacted>@mirror.example.com/`",
                "ken",
            ),
            (
                "https://github.com/=https://mirror.example.com/#access_token=abc",
                "`https://mirror.example.com/#<redacted>`",
                "abc",
            ),
            (
                "https://github.com/=user:pa://ss@mirror.example.com/",
                "`<redacted>@mirror.example.com/`",
                "ss",
            ),
            (
                "https://github.com/=user:token@m.example.com:1:https://x/",
                "`<redacted>@m.example.com:1:https://x/`",
                "token",
            ),
            (
                "user:token@github.com/=https://mirror.example.com/",
                "`<redacted>@github.com/`",
                "token",
            ),
            (
                "https://github.com/=https://mirror.example.com/?apiKey=key",
                "`https://mirror.example.com/?<redacted>`",
                "key",
            ),
            (
                "https://u:pass@github.com/=https://mirror.example.com/",
                "`https://<redacted>@github.com/`",
                "pass",
            ),
        ] {
            let err = invalid.parse::<Mirror>().unwrap_err().to_string();
            assert!(err.contains(expected), "{err}");
            assert!(!err.contains(secret), "{err}");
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
            rewrite(&vec![mirror.clone()].into(), &request)
                .unwrap()
                .headers()[AUTHORIZATION]
                .clone()
        };

        let secret = |s: &str| SecretString::from_string(s.into());
        let token = mirror
            .clone()
            .with_authorization(HeaderValue::from_static("Bearer secret"));
        assert!(token.has_credentials());
        assert_eq!(header(&token), "Bearer secret");
        assert!(header(&token).is_sensitive());
        assert!(!format!("{token:?}").contains("secret"));

        let basic = mirror
            .clone()
            .with_basic_auth(&secret("us:er"), Some(&secret("p@ss")));
        // base64("us:er:p@ss")
        assert_eq!(header(&basic), "Basic dXM6ZXI6cEBzcw==");
    }
}
