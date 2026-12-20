//! Continuing a download whose body stopped early.
//!
//! A large artefact fetched over a slow or lossy link can lose its connection
//! after minutes of transfer. Starting again from the first byte costs as long
//! again, and on a link bad enough, longer than it stays up for. So a body that
//! stops before the end is continued with a `Range` request from the byte the
//! caller has already been given, rather than restarted.
//!
//! The continuation is spliced into the stream the caller is already reading, so
//! a download that resumed reads the same as one that never broke: every byte
//! yielded once, in order. That is what lets it stay invisible to the
//! extractors, which decode the octet stream as it arrives and cannot be
//! rewound, and to [`DataVerifier`](super::DataVerifier), which digests
//! whatever it is handed.
//!
//! A server that answers with anything other than a `206` continuing from the
//! right offset cannot be spliced from: it doesn't serve ranges, or `If-Range`
//! told it the artefact has changed since we started reading. Then the error
//! that broke the transfer stands.

use std::time::Duration;

use binstalk_types::{
    errors::{Error, Exn, FrameExt, Result},
    message,
};
use bytes::Bytes;
use futures_util::{Stream, stream::try_unfold};
use tracing::{debug, error, warn};

use crate::remote::{
    Client, Response, StatusCode, Url,
    header::{
        ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, ETAG, HeaderMap, HeaderValue, IF_RANGE,
        LAST_MODIFIED, RANGE,
    },
};

/// Continuations allowed before a broken download is given up on.
///
/// Refilled whenever a continuation delivers bytes, so this bounds how many
/// times in a row a transfer may fail without moving, not how many times a long
/// download over a lossy link may be picked up.
const MAX_RESUMES: u8 = 5;

/// Wait before re-requesting, so a link or server that has just dropped a
/// connection isn't immediately asked for another.
///
/// Short in tests, which break hundreds of downloads.
const RESUME_DELAY: Duration = Duration::from_millis(if cfg!(test) { 10 } else { 500 });

/// Read `response`'s body, continuing it with `Range` requests to `url` when it
/// stops before the end.
///
/// The stream ends after yielding its first error.
pub(super) fn resumable_stream(
    client: Client,
    url: Url,
    response: Response,
) -> impl Stream<Item = Result<Bytes>> + Send + Sync {
    let headers = response.headers();
    let len = content_length(headers);
    let validator = headers
        .get(ETAG)
        .or_else(|| headers.get(LAST_MODIFIED))
        .cloned();
    let max_budget = budget_for(headers);

    let state = Resumable {
        client,
        url,
        inner: response,
        read: 0,
        len,
        validator,
        budget: max_budget,
        max_budget,
        spent_at: 0,
    };

    try_unfold(state, |mut state| async move {
        loop {
            match state.inner.chunk().await {
                Ok(Some(bytes)) => {
                    state.read += bytes.len() as u64;
                    return Ok(Some((bytes, state)));
                }
                Err(err) => {
                    warn!(
                        err = %err.display_chain(),
                        url = %state.url,
                        offset = state.read,
                        "download broke; trying to continue it",
                    );
                    if !state.resume().await {
                        return Err(err);
                    }
                }
                // A body can also stop early without erroring, which the
                // promised length gives us away to notice. hyper errors on a
                // body shorter than its `Content-Length` itself, so this is
                // a backstop.
                Ok(None) if state.is_short() => {
                    warn!(
                        url = %state.url,
                        read = state.read,
                        expected = ?state.len,
                        "download ended early; trying to continue it",
                    );
                    if !state.resume().await {
                        return Err(state.truncated());
                    }
                }
                Ok(None) => return Ok(None),
            }
        }
    })
}

struct Resumable {
    client: Client,
    url: Url,
    /// The response whose body is currently being read.
    inner: Response,
    /// Bytes given to the caller, and so the offset a continuation starts at.
    read: u64,
    /// What the artefact measures in full, when the server said.
    len: Option<u64>,
    /// The first response's `ETag` or `Last-Modified`, handed back as
    /// `If-Range` so a server that has replaced the artefact since answers with
    /// the whole of the new one rather than a range that would splice into the
    /// old one.
    validator: Option<HeaderValue>,
    budget: u8,
    /// What progress refills the budget to, see [`budget_for`].
    max_budget: u8,
    /// `read` when the budget was last spent, to tell progress from a stall.
    spent_at: u64,
}

impl Resumable {
    /// Continue the transfer from [`Self::read`], reporting whether it can go
    /// on. When it can't, the error that broke the body stands.
    async fn resume(&mut self) -> bool {
        let made_progress = self.read > self.spent_at;
        self.spent_at = self.read;
        if !spend(&mut self.budget, self.max_budget, made_progress) {
            if self.max_budget == 0 {
                error!(url = %self.url, "download cannot be continued; the server serves no ranges");
            } else {
                error!(url = %self.url, "download cannot be continued; out of attempts");
            }
            return false;
        }

        tokio::time::sleep(RESUME_DELAY).await;

        let range = format!("bytes={}-", self.read);
        let mut request = self.client.get(self.url.clone()).header(RANGE, &range);
        if let Some(validator) = self.validator.as_ref().and_then(|v| v.to_str().ok()) {
            request = request.header(IF_RANGE, validator);
        }

        let response = match request.send(true).await {
            Ok(response) => response,
            Err(err) => {
                error!(err = %err.display_chain(), url = %self.url, "download cannot be continued");
                return false;
            }
        };

        let status = response.status();
        if !continues_from(status, response.headers().get(CONTENT_RANGE), self.read) {
            error!(
                url = %self.url,
                %status,
                offset = self.read,
                "download cannot be continued; the answer is not the rest of it",
            );
            return false;
        }

        debug!(url = %self.url, offset = self.read, "continuing download");
        self.inner = response;
        true
    }

    /// Whether the body stopped short of the length the first response promised.
    fn is_short(&self) -> bool {
        matches!(self.len, Some(len) if self.read < len)
    }

    #[track_caller]
    fn truncated(&self) -> Error {
        Exn::from(message!(
            "{} ended after {} of {} bytes",
            self.url,
            self.read,
            self.len.unwrap_or(self.read)
        ))
    }
}

/// How many continuations a server's `Accept-Ranges` earns it. One that says it
/// serves no ranges is taken at its word; anything else, including saying
/// nothing at all, is worth an ask if a body breaks.
fn budget_for(headers: &HeaderMap) -> u8 {
    match headers.get(ACCEPT_RANGES) {
        Some(value) if value.as_bytes().eq_ignore_ascii_case(b"none") => 0,
        _ => MAX_RESUMES,
    }
}

/// Take one from the budget, refilling it to `max` first if the transfer has
/// moved on since the last attempt. Returns whether there was one to take.
fn spend(budget: &mut u8, max: u8, made_progress: bool) -> bool {
    if made_progress {
        *budget = max;
    }
    if *budget == 0 {
        return false;
    }
    *budget -= 1;
    true
}

/// Whether a response carries the rest of a body already partly read, rather
/// than the start of one.
///
/// Only a `206` whose range begins exactly where the caller left off can be
/// spliced on. A server that ignores `Range`, or whose `If-Range` check found
/// the artefact changed, sends the whole thing with a `200`, which is only
/// usable when nothing has been read yet.
fn continues_from(status: StatusCode, content_range: Option<&HeaderValue>, offset: u64) -> bool {
    if status != StatusCode::PARTIAL_CONTENT {
        return offset == 0 && status.is_success();
    }

    content_range_start(content_range) == Some(offset)
}

/// The first-byte position of a `Content-Range: bytes <start>-<end>/<total>`.
fn content_range_start(header: Option<&HeaderValue>) -> Option<u64> {
    let range = header?.to_str().ok()?.trim();
    let range = range.strip_prefix("bytes ")?.trim();
    let (start, _end_and_total) = range.split_once('-')?;

    start.trim().parse().ok()
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{cell::Cell, iter, num::NonZeroU16, pin::pin};

    use futures_util::future::{self, Either};

    use crate::{download::Download, test_server::TestServer};

    fn header(value: &str) -> HeaderValue {
        HeaderValue::from_str(value).unwrap()
    }

    fn test_client() -> Client {
        Client::new(
            "cargo-binstall-test",
            None,
            true,
            Default::default(),
            NonZeroU16::new(10).unwrap(),
            1.try_into().unwrap(),
            [],
        )
        .unwrap()
    }

    /// Twenty bytes promised, ten delivered, then the connection goes away.
    const CUT_SHORT: &[u8] = b"HTTP/1.1 200 OK\r\n\
        Content-Length: 20\r\n\
        Accept-Ranges: bytes\r\n\
        ETag: \"v1\"\r\n\
        Connection: close\r\n\r\n\
        0123456789";

    /// The ten bytes that finish it.
    const THE_REST: &[u8] = b"HTTP/1.1 206 Partial Content\r\n\
        Content-Length: 10\r\n\
        Content-Range: bytes 10-19/20\r\n\
        Connection: close\r\n\r\n\
        abcdefghij";

    /// All twenty bytes again, and different ones: what a server sends when it
    /// serves no ranges, or when `If-Range` finds the artefact has changed.
    const THE_WHOLE_THING_AGAIN: &[u8] = b"HTTP/1.1 200 OK\r\n\
        Content-Length: 20\r\n\
        Connection: close\r\n\r\n\
        ABCDEFGHIJKLMNOPQRST";

    #[tokio::test]
    async fn a_body_cut_short_is_continued_from_where_it_stopped() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([CUT_SHORT, THE_REST]);

        let bytes = Download::new(test_client(), url)
            .into_bytes()
            .await
            .unwrap();

        // The caller sees one unbroken body, and each byte once.
        assert_eq!(&bytes[..], b"0123456789abcdefghij");

        let requests = server.requests().await;
        assert_eq!(requests.len(), 2);
        let asked_again = requests[1].to_ascii_lowercase();
        assert!(
            asked_again.contains("range: bytes=10-"),
            "expected the rest to be asked for, got:\n{}",
            requests[1]
        );
        assert!(
            asked_again.contains("if-range: \"v1\""),
            "expected the validator to be handed back, got:\n{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn a_whole_body_offered_mid_transfer_is_refused_rather_than_spliced() {
        // Joining that to the ten bytes already handed over would produce a
        // file that is neither the old artefact nor the new one, so the
        // transfer fails instead.
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([CUT_SHORT, THE_WHOLE_THING_AGAIN]);

        let res = Download::new(test_client(), url).into_bytes().await;

        assert!(res.is_err(), "expected a failure, got {res:?}");
        server.requests().await;
    }

    #[tokio::test]
    async fn without_resume_the_body_is_read_in_one_request() {
        // The same server that completes the download above: the difference is
        // that nothing asks it for the rest.
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([CUT_SHORT, THE_REST]);

        let res = Download::new(test_client(), url)
            .without_resume()
            .into_bytes()
            .await;

        assert!(res.is_err(), "expected a failure, got {res:?}");
        assert_eq!(server.requests().await.len(), 1);
    }

    #[tokio::test]
    async fn a_found_response_is_downloaded_without_asking_again() {
        // The check's GET is the download, and it is continued like one
        // `Download::new` issues: the only other request is for the rest.
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([CUT_SHORT, THE_REST]);

        let response = test_client().get_if_exists(url).await.unwrap().unwrap();
        let bytes = Download::from(response).into_bytes().await.unwrap();

        assert_eq!(&bytes[..], b"0123456789abcdefghij");
        let requests = server.requests().await;
        assert_eq!(requests.len(), 2);
        assert!(
            requests[1]
                .to_ascii_lowercase()
                .contains("range: bytes=10-"),
            "expected the rest to be asked for, got:\n{}",
            requests[1]
        );
    }

    #[tokio::test]
    async fn a_missing_url_has_no_response() {
        const NOT_FOUND: &[u8] = b"HTTP/1.1 404 Not Found\r\n\
            Content-Length: 0\r\n\
            Connection: close\r\n\r\n";

        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve([NOT_FOUND]);

        let response = test_client().get_if_exists(url).await.unwrap();

        assert!(response.is_none(), "expected none, got {response:?}");
        assert_eq!(server.requests().await.len(), 1);
    }

    /// What the server does with a request after the first.
    #[derive(Clone, Copy, Debug)]
    enum Answer {
        /// The rest of the artefact from the offset asked for, cut after
        /// `cut` bytes if any, or all of it with a `200` if it has changed
        /// since the `If-Range` sent.
        Rest {
            cut: Option<usize>,
        },
        /// A `206` from `by` bytes before or after the offset asked for.
        Elsewhere {
            by: isize,
        },
        /// A `206` from the start, without `Content-Range`.
        NoRange,
        /// All of it with a `200`.
        Whole,
        Status(u16),
        /// The connection closed without an answer.
        Close,
    }

    /// A download from a server that cuts the first body after `cut` bytes
    /// and then answers with `answers`, one per connection, then no more.
    #[derive(Debug)]
    struct Case {
        body: Vec<u8>,
        cut: usize,
        accept_ranges: Option<&'static str>,
        /// Whether the server sends an `ETag`, without which the client can't
        /// tell that the artefact has changed, so it doesn't.
        etag: bool,
        /// The answer before which the artefact changes to [`changed`].
        changes_at: Option<usize>,
        answers: Vec<Answer>,
        /// What the server is like.
        kind: Kind,
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    enum Kind {
        /// Sends only the rest asked for, often nothing before it breaks
        /// again, and all of it in the end.
        Good,
        /// Breaks once after the first byte, then sends nothing each time,
        /// once more than the budget allows.
        Stalls,
        /// Like `Good`, but answers one of the continuations wrong.
        Bad,
    }

    /// Every byte of `body` changed.
    fn changed(body: &[u8]) -> Vec<u8> {
        body.iter().map(|b| b ^ 0xff).collect()
    }

    /// The `Range: bytes=<offset>-` and `If-Range` of `request`.
    fn range_and_if_range(request: &str) -> (usize, Option<String>) {
        let request = request.to_ascii_lowercase();
        let header = |name| {
            request
                .lines()
                .find_map(|line| Some(line.strip_prefix(name)?.trim().to_owned()))
        };
        let offset = header("range: bytes=")
            .and_then(|range| range.strip_suffix('-')?.parse().ok())
            .unwrap_or(0);
        (offset, header("if-range:"))
    }

    /// Serve `case`, counting the requests in `requests`.
    async fn serve(listener: tokio::net::TcpListener, case: &Case, requests: &Cell<usize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let len = case.body.len();
        let changed = changed(&case.body);
        let mut extra = String::new();
        if let Some(accept_ranges) = case.accept_ranges {
            extra += &format!("Accept-Ranges: {accept_ranges}\r\n");
        }
        if case.etag {
            extra += "ETag: \"v1\"\r\n";
        }

        let first = (format!("200 OK\r\n{extra}"), &case.body[..], Some(case.cut));
        let answers = case.answers.iter().enumerate().map(Some);
        for answer in iter::once(None).chain(answers) {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            requests.set(requests.get() + 1);
            let mut request = Vec::new();
            let mut buf = [0; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => request.extend_from_slice(&buf[..n]),
                }
            }
            let (offset, if_range) = range_and_if_range(&String::from_utf8_lossy(&request));
            let offset = offset.min(len);

            let (head, body, cut) = match answer {
                None => first.clone(),
                Some((i, answer)) => {
                    let has_changed = case.changes_at.is_some_and(|at| i >= at);
                    let artefact = if has_changed { &changed } else { &case.body };
                    match answer {
                        // As RFC 9110 has it: the whole of it if `If-Range`
                        // names anything else.
                        Answer::Rest { .. }
                            if if_range.as_ref().is_some_and(|validator| {
                                validator != if has_changed { "\"v2\"" } else { "\"v1\"" }
                            }) =>
                        {
                            ("200 OK\r\n".into(), &artefact[..], None)
                        }
                        Answer::Rest { cut } => (
                            format!(
                                "206 Partial Content\r\nContent-Range: bytes {offset}-{}/{len}\r\n",
                                len - 1
                            ),
                            &artefact[offset..],
                            *cut,
                        ),
                        Answer::Elsewhere { by } => {
                            let start = offset.saturating_add_signed(*by).min(len - 1);
                            (
                                format!(
                                    "206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}\r\n",
                                    len - 1
                                ),
                                &artefact[start..],
                                None,
                            )
                        }
                        Answer::NoRange => ("206 Partial Content\r\n".into(), &artefact[..], None),
                        Answer::Whole => ("200 OK\r\n".into(), &artefact[..], None),
                        Answer::Status(status) => (format!("{status} Oops\r\n"), &[][..], None),
                        Answer::Close => continue,
                    }
                }
            };
            let head = format!(
                "HTTP/1.1 {head}Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let body = &body[..cut.unwrap_or(body.len()).min(body.len())];
            let _ = stream.write_all(head.as_bytes()).await;
            let _ = stream.write_all(body).await;
            let _ = stream.shutdown().await;
        }
    }

    /// What downloading a [`Case`] gave.
    struct Downloaded {
        read: Vec<u8>,
        ok: bool,
        requests: usize,
    }

    async fn download(case: &Case) -> Downloaded {
        use futures_util::StreamExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/", listener.local_addr().unwrap())).unwrap();
        let requests = Cell::new(0);
        let server = serve(listener, case, &requests);
        let client = async {
            let client = test_client();
            let response = client.get(url.clone()).send(true).await.unwrap();
            let mut stream = pin!(resumable_stream(client, url, response));
            let mut read = Vec::new();
            while let Some(chunk) = stream.next().await {
                match chunk {
                    Ok(chunk) => read.extend_from_slice(&chunk),
                    Err(_) => return (read, false),
                }
            }
            (read, true)
        };
        let (client, server) = (pin!(client), pin!(server));
        // The server stops once out of answers, so a client asking for more
        // is refused, and is dropped once the client stops asking.
        let (read, ok) = match future::select(client, server).await {
            Either::Left((downloaded, _)) => downloaded,
            Either::Right(((), client)) => client.await,
        };
        Downloaded {
            read,
            ok,
            requests: requests.get(),
        }
    }

    /// A xorshift generator, so that a run is the same on every platform.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }

        /// Where a body of `len` bytes is cut, often before its first byte,
        /// so that the download does not move.
        fn cut(&mut self, len: usize) -> usize {
            [0, self.below(len + 1)][self.below(2)]
        }

        fn case(&mut self) -> Case {
            let len = self.below(4096) + 2;
            let body = (0..len).map(|_| self.below(256) as u8).collect();
            let kind = [Kind::Good, Kind::Stalls, Kind::Bad][self.below(3)];
            let etag = self.below(2) == 0;
            let mut changes_at = None;
            // Each with no more breaks in a row than the budget allows.
            let answers = match kind {
                Kind::Good | Kind::Bad => {
                    let n = self.below(MAX_RESUMES as usize) + 1;
                    let mut answers: Vec<_> = (1..=n)
                        .map(|i| Answer::Rest {
                            cut: (i < n).then(|| self.cut(len)),
                        })
                        .collect();
                    if kind == Kind::Bad {
                        let at = self.below(n);
                        answers[at] = match self.below(7) {
                            0 => Answer::Elsewhere {
                                by: [-1, 1, -100, 100][self.below(4)],
                            },
                            1 => Answer::NoRange,
                            2 => Answer::Whole,
                            3 => Answer::Status([404, 416, 500][self.below(3)]),
                            4 => Answer::Close,
                            // Changed from here on, which the server can only
                            // tell with the `ETag` handed back.
                            _ if etag => {
                                changes_at = Some(at);
                                answers[at]
                            }
                            _ => Answer::Whole,
                        };
                    }
                    answers
                }
                Kind::Stalls => vec![Answer::Rest { cut: Some(0) }; MAX_RESUMES as usize + 1],
            };
            Case {
                body,
                // Past the first byte, so that a continuation is mid-body.
                cut: match kind {
                    Kind::Good => self.cut(len),
                    Kind::Stalls | Kind::Bad => self.below(len - 1) + 1,
                },
                accept_ranges: [
                    None,
                    None,
                    Some("bytes"),
                    Some("bytes"),
                    Some("none"),
                    Some("None"),
                ][self.below(6)],
                etag,
                changes_at,
                answers,
                kind,
            }
        }
    }

    /// Whatever the server answers, what is read is the artefact, as it was
    /// or as it has changed to, or the start of it followed by an error.
    /// (A `Content-Length` is needed to tell the start from all of it.)
    ///
    /// And a server that only sends the rest it is asked for, breaking no
    /// more often in a row than the budget allows, is downloaded in full,
    /// one that stalls for longer is given up on, and one that serves no
    /// ranges is asked only once.
    #[tokio::test]
    async fn a_resumed_download_is_the_body_or_an_error() {
        use futures_util::StreamExt;

        let cases: Vec<_> = (1..=500u64)
            .map(|seed| Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15)).case())
            .collect();
        // A few at once, few enough for macOS's limit of 256 open files.
        let results: Vec<_> = futures_util::stream::iter(cases.iter().map(download))
            .buffered(64)
            .collect()
            .await;

        let mut finished = 0;
        for (seed, (case, Downloaded { read, ok, requests })) in
            (1..).zip(cases.iter().zip(results))
        {
            let context = || {
                format!(
                    "seed {seed}: {case:?}, read {} bytes, ok {ok}, {requests} requests",
                    read.len()
                )
            };
            let changed = changed(&case.body);
            assert!(
                case.body.starts_with(&read) || changed.starts_with(&read),
                "{}",
                context()
            );
            assert_eq!(ok, read == case.body || read == changed, "{}", context());

            if case
                .accept_ranges
                .is_some_and(|value| value.eq_ignore_ascii_case("none"))
            {
                assert_eq!(requests, 1, "{}", context());
                continue;
            }
            match case.kind {
                Kind::Good => {
                    assert!(ok, "{}", context());
                    finished += 1;
                }
                Kind::Stalls => {
                    assert!(!ok, "{}", context());
                    assert_eq!(requests, 1 + usize::from(MAX_RESUMES), "{}", context());
                }
                Kind::Bad => (),
            }
        }
        assert!(finished >= 50, "{finished}");
    }

    #[test]
    fn partial_content_continuing_at_the_offset_splices() {
        let range = header("bytes 4096-8191/8192");
        assert!(continues_from(
            StatusCode::PARTIAL_CONTENT,
            Some(&range),
            4096
        ));
    }

    #[test]
    fn partial_content_starting_elsewhere_does_not_splice() {
        // Splicing this on would leave a hole, or repeat bytes the caller has
        // already digested.
        let range = header("bytes 0-8191/8192");
        assert!(!continues_from(
            StatusCode::PARTIAL_CONTENT,
            Some(&range),
            4096
        ));
    }

    #[test]
    fn partial_content_without_a_range_does_not_splice() {
        assert!(!continues_from(StatusCode::PARTIAL_CONTENT, None, 4096));
    }

    #[test]
    fn a_whole_body_is_usable_only_before_anything_is_read() {
        // A server that ignores Range, or whose If-Range check failed, answers
        // with all of it.
        assert!(continues_from(StatusCode::OK, None, 0));
        assert!(!continues_from(StatusCode::OK, None, 4096));
    }

    #[test]
    fn an_unsatisfiable_range_does_not_splice() {
        assert!(!continues_from(
            StatusCode::RANGE_NOT_SATISFIABLE,
            None,
            4096
        ));
        assert!(!continues_from(StatusCode::RANGE_NOT_SATISFIABLE, None, 0));
    }

    #[test]
    fn content_range_start_is_the_first_byte_position() {
        assert_eq!(
            content_range_start(Some(&header("bytes 200-1000/67589"))),
            Some(200)
        );
        assert_eq!(content_range_start(Some(&header("bytes 0-0/1"))), Some(0));
        // an unsatisfied range carries no position
        assert_eq!(content_range_start(Some(&header("bytes */67589"))), None);
        // some other unit entirely
        assert_eq!(content_range_start(Some(&header("items 1-2/3"))), None);
        assert_eq!(content_range_start(None), None);
    }

    #[test]
    fn content_length_is_read_from_the_headers() {
        let mut headers = HeaderMap::new();
        assert_eq!(content_length(&headers), None);
        headers.insert(CONTENT_LENGTH, header("8192"));
        assert_eq!(content_length(&headers), Some(8192));
    }

    #[test]
    fn consecutive_failures_exhaust_the_budget() {
        let mut budget = MAX_RESUMES;
        for _ in 0..MAX_RESUMES {
            assert!(spend(&mut budget, MAX_RESUMES, false));
        }
        assert!(!spend(&mut budget, MAX_RESUMES, false));
    }

    #[test]
    fn progress_refills_the_budget() {
        // A download over a link that drops every few megabytes keeps going, so
        // long as each continuation delivers something.
        let mut budget = MAX_RESUMES;
        for _ in 0..MAX_RESUMES * 3 {
            assert!(spend(&mut budget, MAX_RESUMES, true));
        }
        // and once it stops moving, it still runs out
        for _ in 0..MAX_RESUMES - 1 {
            assert!(spend(&mut budget, MAX_RESUMES, false));
        }
        assert!(!spend(&mut budget, MAX_RESUMES, false));
    }

    #[test]
    fn a_server_that_serves_no_ranges_is_not_asked() {
        let mut headers = HeaderMap::new();
        headers.insert(ACCEPT_RANGES, header("none"));
        assert_eq!(budget_for(&headers), 0);
        // Not even once the body has moved on.
        assert!(!spend(&mut 0, 0, true));
    }

    #[test]
    fn any_other_accept_ranges_is_worth_asking() {
        let mut headers = HeaderMap::new();
        // saying nothing is not a refusal
        assert_eq!(budget_for(&headers), MAX_RESUMES);
        headers.insert(ACCEPT_RANGES, header("bytes"));
        assert_eq!(budget_for(&headers), MAX_RESUMES);
    }
}
