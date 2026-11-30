use std::ops::{Deref, DerefMut};

use super::{Error, Mirror, proxy::ClientBuilderExt};

/// A [`reqwest::ClientBuilder`], and what [`Client`](super::Client) adds to
/// it, see [`Client::default_builder`](super::Client::default_builder).
///
/// reqwest's own settings are reached through `Deref` and `DerefMut`; its
/// methods take the builder by value, use [`ClientBuilder::map`] for those.
#[derive(Debug, Default)]
pub struct ClientBuilder {
    pub(super) inner: reqwest::ClientBuilder,
    pub(super) mirrors: Vec<Mirror>,
}

impl ClientBuilder {
    /// Apply `f` to the [`reqwest::ClientBuilder`].
    pub fn map(mut self, f: impl FnOnce(reqwest::ClientBuilder) -> reqwest::ClientBuilder) -> Self {
        self.inner = f(self.inner);
        self
    }

    /// Send the requests for urls under a [`Mirror`]'s prefix to the mirror
    /// instead, see [`Mirror`].
    ///
    /// When several mirrors match a url, the one with the longest prefix is
    /// used. Response urls under a mirror are mapped back, so callers see the
    /// urls they asked for.
    pub fn mirrors(mut self, mirrors: impl IntoIterator<Item = Mirror>) -> Self {
        self.mirrors.extend(mirrors);
        self
    }
}

impl From<reqwest::ClientBuilder> for ClientBuilder {
    fn from(inner: reqwest::ClientBuilder) -> Self {
        Self {
            inner,
            mirrors: Vec::new(),
        }
    }
}

impl Deref for ClientBuilder {
    type Target = reqwest::ClientBuilder;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl DerefMut for ClientBuilder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner
    }
}

impl ClientBuilderExt for ClientBuilder {
    fn cargo_http_proxy(mut self, proxy: &str) -> Result<Self, Error> {
        self.inner = self.inner.cargo_http_proxy(proxy)?;
        Ok(self)
    }
}
