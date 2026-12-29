//! A [`Remote`] answering from memory, for the tests of the crates using this
//! one (feature `__test-server`).

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use binstalk_types::{
    downloader::{self, BoxFuture, Bytes, ErrorKind, Git, Headers, PostRemote, Remote, Url},
    errors::{Error, Exn, FrameExt, Result},
    redact_url,
};
use futures_util::stream;
use thiserror::Error as ThisError;

use crate::download::{Download, UnpackLimit};

#[derive(Debug)]
enum Answer {
    Content(Bytes),
    Redirect(Url),
    Error(ErrorKind),
}

/// Without the url's credentials, like the errors of `Client`.
#[derive(Debug, ThisError)]
#[error("{}: {kind:?}", redact_url(url.as_str()))]
struct FakeError {
    url: Url,
    kind: ErrorKind,
}

/// Answers a get and a post of a url alike, and with [`ErrorKind::NotFound`]
/// for each url it wasn't given an answer for.
#[derive(Debug, Default)]
pub struct FakeRemote {
    answers: HashMap<String, Answer>,
    requests: Mutex<Vec<String>>,
}

impl FakeRemote {
    fn answer(mut self, url: impl Into<String>, answer: Answer) -> Self {
        self.answers.insert(url.into(), answer);
        self
    }

    /// Answer `url` with `content`.
    pub fn content(self, url: impl Into<String>, content: impl Into<Bytes>) -> Self {
        self.answer(url, Answer::Content(content.into()))
    }

    /// Redirect `url` to the url `to`.
    pub fn redirect(self, url: impl Into<String>, to: &str) -> Self {
        self.answer(url, Answer::Redirect(Url::parse(to).unwrap()))
    }

    /// Fail the requests for `url` with `kind`.
    pub fn error(self, url: impl Into<String>, kind: ErrorKind) -> Self {
        self.answer(url, Answer::Error(kind))
    }

    /// The urls asked for so far, in order, without the ones redirected to.
    pub fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    /// Where `url` redirects to in the end, and the content there.
    fn request(&self, mut url: Url) -> Result<(Url, Bytes)> {
        self.requests.lock().unwrap().push(url.to_string());
        loop {
            let kind = match self.answers.get(url.as_str()) {
                Some(Answer::Content(content)) => return Ok((url, content.clone())),
                Some(Answer::Redirect(to)) => {
                    url = to.clone();
                    continue;
                }
                Some(Answer::Error(kind)) => *kind,
                None => ErrorKind::NotFound,
            };
            return Err(Exn::from(FakeError { url, kind }));
        }
    }
}

impl Remote for FakeRemote {
    fn get(
        &self,
        url: Url,
        _: Headers<'_>,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        // Like `Client`, sent only once awaited.
        Box::pin(async move {
            let (_, content) = self.request(url)?;
            let content = stream::iter([Ok(content)]);
            Ok(Box::new(Download::new(content, UnpackLimit::DEFAULT)) as _)
        })
    }

    fn error_kind(&self, err: &Error) -> Option<ErrorKind> {
        Some(err.find::<FakeError>()?.kind)
    }

    fn is_mirrored(&self, _: &Url) -> bool {
        false
    }

    fn get_redirected_final_url(&self, url: Url, _: bool) -> BoxFuture<'_, Result<Url>> {
        Box::pin(async move { Ok(self.request(url)?.0) })
    }

    fn git(&self) -> Option<Arc<dyn Git>> {
        None
    }
}

impl PostRemote for FakeRemote {
    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        _: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        self.get(url, headers)
    }
}
