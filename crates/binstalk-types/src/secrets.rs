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
/// - the query, e.g. `?apiKey=<token>`.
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
        for secret in [userinfo_range(url), query_range(url)]
            .into_iter()
            .flatten()
        {
            f.write_str(&url[written..secret.start])?;
            f.write_str("<redacted>")?;
            written = secret.end;
        }
        f.write_str(&url[written..])
    }
}

/// Where the user name and password are in `url`: from after a `scheme://`,
/// or from the start without one, to the last `@` before the authority ends
/// at a `/`, `?` or `#`.
fn userinfo_range(url: &str) -> Option<Range<usize>> {
    let start = match url.find("://") {
        Some(i) if !url[..i].contains(['/', '?', '#']) => i + "://".len(),
        _ => 0,
    };
    let rest = &url[start..];
    let authority_len = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let at = rest[..authority_len].rfind('@')?;
    Some(start..start + at)
}

/// Where the query is in `url`, without its `?`, if it isn't empty.
fn query_range(url: &str) -> Option<Range<usize>> {
    let start = url
        .find(['?', '#'])
        .filter(|&i| url[i..].starts_with('?'))?
        + 1;
    let end = url[start..].find('#').map_or(url.len(), |len| start + len);
    (start < end).then_some(start..end)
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
            (
                "--index=https://token@host/",
                "--index=https://<redacted>@host/",
            ),
            // Without `scheme://`, as `Url` parses `user:` as the scheme.
            (
                "user:token@mirror.example.com/github/",
                "<redacted>@mirror.example.com/github/",
            ),
            ("token@host/?next=https://x/", "<redacted>@host/?<redacted>"),
            (
                "git@github.com:owner/repo.git",
                "<redacted>@github.com:owner/repo.git",
            ),
            (
                "https://mirror.example.com/?apiKey=key#top",
                "https://mirror.example.com/?<redacted>#top",
            ),
            (
                "https://example.com/a@b?c=d@e#f@g",
                "https://example.com/a@b?<redacted>#f@g",
            ),
        ] {
            assert_eq!(redact_url(url).to_string(), expected);
        }

        // Nothing to redact.
        for url in [
            "https://github.com/owner/repo",
            "https://example.com/a@b#f?g",
            "https://example.com/?",
            "cargo-binstall",
            "",
        ] {
            assert_eq!(redact_url(url).to_string(), url);
        }
    }
}
