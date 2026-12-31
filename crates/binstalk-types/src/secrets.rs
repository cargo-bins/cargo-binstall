use std::{
    fmt, mem,
    ops::{Deref, DerefMut, Range},
};

use url::Url;
use zeroize::{Zeroize, Zeroizing};

#[repr(transparent)]
#[derive(Clone, Default)]
pub struct Redacted<T>(T);

impl<T> Redacted<T> {
    pub const fn new(value: T) -> Self {
        Self(value)
    }
}

impl Redacted<Zeroizing<String>> {
    pub fn from_string(value: String) -> Self {
        Self::new(Zeroizing::new(value))
    }

    pub fn from_boxed_str(value: Box<str>) -> Self {
        Self::from_string(value.into())
    }
}

impl<T> Deref for Redacted<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for Redacted<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl<T> fmt::Debug for Redacted<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

pub type SecretString = Redacted<Zeroizing<String>>;

/// A [`Url`] that implements [`Zeroize`], to be zeroed when dropped with
/// [`Zeroizing`].
#[derive(Clone)]
pub struct ZeroizableUrl(Url);

impl From<Url> for ZeroizableUrl {
    fn from(url: Url) -> Self {
        Self(url)
    }
}

impl Deref for ZeroizableUrl {
    type Target = Url;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Zeroize for ZeroizableUrl {
    /// Zeroes its serialization, the only place it keeps the url, and
    /// leaves `data:,` in its place.
    fn zeroize(&mut self) {
        let empty = Url::parse("data:,").expect("a valid url");
        String::from(mem::replace(&mut self.0, empty)).zeroize();
    }
}

/// A url with credentials, such as `https://user:password@host/`.
pub type SecretUrl = Redacted<Zeroizing<ZeroizableUrl>>;

impl Redacted<Zeroizing<ZeroizableUrl>> {
    pub fn from_url(url: Url) -> Self {
        Self::new(Zeroizing::new(url.into()))
    }
}

/// `url` with the parts that may hold a secret replaced, for logs and error
/// messages:
///
/// - the user name and password, where a token is commonly passed, e.g.
///   `https://<token>@github.com/owner/repo` or
///   `sparse+https://user:<token>@registry.example.com/index/`, also without a
///   `scheme://`, as in `user:<token>@mirror.example.com/`;
/// - the query and the fragment, e.g. `?apiKey=<token>` or
///   `#access_token=<token>`.
///
/// Takes a string (a `&str`, `Url::as_str`, `Cow<str>`, ...) and writes the
/// parts around them, without allocating.
pub fn redact_url<S: AsRef<str>>(url: S) -> RedactUrl<S> {
    RedactUrl(url)
}

/// See [`redact_url`].
#[derive(Clone, Copy)]
pub struct RedactUrl<S>(S);

impl<S: AsRef<str>> fmt::Display for RedactUrl<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let url = self.0.as_ref();
        let mut written = 0;
        if let Some(userinfo) = userinfo_range(url) {
            f.write_str(&url[..userinfo.start])?;
            f.write_str("<redacted>")?;
            written = userinfo.end;
        }
        let rest = &url[written..];
        match rest.find(['?', '#']) {
            // Keep the `?` or `#`, and an empty query or fragment.
            Some(i) if i + 1 < rest.len() => {
                f.write_str(&rest[..=i])?;
                f.write_str("<redacted>")
            }
            _ => f.write_str(rest),
        }
    }
}

/// Quoted like a string.
impl<S: AsRef<str>> fmt::Debug for RedactUrl<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{self}\"")
    }
}

/// Where the user name and password are in `url`.
///
/// After a valid `scheme://`, they end at the last `@` before the authority
/// ends at a `/`, `?` or `#`, which [`Url`] percent-encodes in them. If the
/// host is then followed by something other than a port, as in
/// `https://user:to/ken@host/`, [`Url`] refuses it, and they end at the last `@`
/// anywhere.
///
/// Without a scheme, they are kept as written, e.g. by `Url` for
/// `user:to/ken@host/` (where `user` is the scheme), so they end at the last
/// `@` anywhere too: redacting too much is better than leaking.
fn userinfo_range(url: &str) -> Option<Range<usize>> {
    match url.find("://") {
        Some(i)
            if !url[..i].is_empty()
                && url[..i]
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')) =>
        {
            let start = i + "://".len();
            let rest = &url[start..];
            let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let authority = &rest[..authority_len];
            let at = authority.rfind('@');
            let host = &authority[at.map_or(0, |at| at + 1)..];
            let at = match host.rsplit_once(':') {
                // An IPv6 address without a port also has a `:`.
                Some((_, port))
                    if port.parse::<u16>().is_err()
                        && !(host.starts_with('[') && host.ends_with(']')) =>
                {
                    rest.rfind('@')
                }
                _ => at,
            }?;
            Some(start..start + at)
        }
        _ => url.rfind('@').map(|at| 0..at),
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn zeroizable_url() {
        let url = Url::parse("https://user:secret@example.com/a/").unwrap();
        let mut url = SecretUrl::from_url(url);
        assert_eq!(url.password(), Some("secret"));
        assert_eq!(format!("{url:?}"), "<redacted>");
        url.zeroize();
        assert_eq!(url.as_str(), "data:,");
    }

    #[test]
    fn test_redact_url() {
        for (url, expected) in [
            (
                "https://ghp_token@github.com/owner/repo",
                "https://<redacted>@github.com/owner/repo",
            ),
            (
                "sparse+https://user:p%40ss@registry.example.com:8080/index/?a=b",
                "sparse+https://<redacted>@registry.example.com:8080/index/?<redacted>",
            ),
            ("https://user:pa@ss@host", "https://<redacted>@host"),
            // Refused by `Url`, so only in errors.
            ("https://user:to/ken@host:1/", "https://<redacted>@host:1/"),
            ("https://user:to?ken@host/", "https://<redacted>@host/"),
            ("https://user:to#ken@host/", "https://<redacted>@host/"),
            (
                "https://me@corp.com:to/ken@host/",
                "https://<redacted>@host/",
            ),
            ("https://user:pw@[::1]/a@b", "https://<redacted>@[::1]/a@b"),
            // Without `scheme://`, as `Url` parses `user:` as the scheme and
            // keeps the rest as written.
            (
                "user:token@mirror.example.com/github/",
                "<redacted>@mirror.example.com/github/",
            ),
            ("user:to/ken@m.example.com/", "<redacted>@m.example.com/"),
            ("user:to#ken@m.example.com/", "<redacted>@m.example.com/"),
            ("user:to?ken@m.example.com/", "<redacted>@m.example.com/"),
            ("user:pa://ss@m.example.com/", "<redacted>@m.example.com/"),
            (
                "user:token@m.example.com:1:https://x/",
                "<redacted>@m.example.com:1:https://x/",
            ),
            ("token@host/?next=https://x/", "<redacted>@host/?<redacted>"),
            (
                "https://mirror.example.com/?apiKey=key#top",
                "https://mirror.example.com/?<redacted>",
            ),
            (
                "https://mirror.example.com/#access_token=abc",
                "https://mirror.example.com/#<redacted>",
            ),
            (
                "https://example.com/a@b?c=d@e#f@g",
                "https://example.com/a@b?<redacted>",
            ),
        ] {
            assert_eq!(redact_url(url).to_string(), expected);
            assert_eq!(format!("{:?}", redact_url(url)), format!("{expected:?}"));
        }

        // Nothing to redact.
        for url in [
            "https://github.com/owner/repo",
            "https://example.com/a@b/c",
            "https://example.com:8080/a@b/c",
            "https://[::1]/a@b/c",
            "https://example.com/?",
            "https://example.com/#",
            "cargo-binstall",
            "",
        ] {
            assert_eq!(redact_url(url).to_string(), url);
        }
    }
}
