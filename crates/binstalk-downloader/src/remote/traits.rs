//! [`Client`] as the [`Remote`] and [`Downloader`] of the other crates.

use std::sync::Arc;

use binstalk_types::{
    PackageFiles,
    cargo_toml_binstall::PkgFmt,
    downloader::{
        self, ArchiveVisitor, BoxFuture, Bytes, DataVerifier, Downloader, ErrorKind, Git, Remote,
        Response,
    },
    errors::{Error, FrameExt, Result},
    fs::TempDir,
};
use futures_util::TryFutureExt;
use reqwest::header::{AUTHORIZATION, HeaderValue, InvalidHeaderValue};
use zeroize::Zeroizing;

use super::{
    Client, HttpError, MirrorUnauthorized, RequestBuilder, ReqwestError, StatusCode, Url,
    mirror::basic_auth_header, request_builder::sensitive_header,
};
use crate::download::{Download, ExtractDir};

/// The value of a sensitive header, for [`RequestBuilder`] to make it of.
struct Secret(Zeroizing<Vec<u8>>);

impl TryFrom<Secret> for HeaderValue {
    type Error = InvalidHeaderValue;

    fn try_from(Secret(value): Secret) -> Result<Self, InvalidHeaderValue> {
        sensitive_header(value)
    }
}

/// [`downloader::RequestBuilder`], sent by a [`Client`].
struct ClientRequest {
    builder: RequestBuilder,
    /// The url if it is still a plain `GET`: only that is continued if its body
    /// breaks partway.
    resume_url: Option<Url>,
}

impl ClientRequest {
    fn map(
        self,
        change: impl FnOnce(reqwest::RequestBuilder) -> reqwest::RequestBuilder,
    ) -> Box<dyn downloader::RequestBuilder> {
        let RequestBuilder { client, inner } = self.builder;
        Box::new(Self {
            builder: RequestBuilder {
                client,
                inner: change(inner),
            },
            resume_url: None,
        })
    }
}

impl downloader::RequestBuilder for ClientRequest {
    fn header(self: Box<Self>, name: &str, value: &str) -> Box<dyn downloader::RequestBuilder> {
        let value = Secret(Zeroizing::new(value.into()));
        self.map(|request| request.header(name, value))
    }

    fn basic_auth(
        self: Box<Self>,
        user: &str,
        password: &str,
    ) -> Box<dyn downloader::RequestBuilder> {
        let value = basic_auth_header(user.as_bytes(), Some(password.as_bytes()));
        self.map(|request| request.header(AUTHORIZATION, value))
    }

    fn send(self: Box<Self>) -> BoxFuture<'static, Result<Box<dyn Response>>> {
        let Self {
            builder,
            resume_url,
        } = *self;
        let repeat = resume_url.map(|url| (builder.client.clone(), url));
        Box::pin(
            builder
                .send(true)
                .map_ok(|response| response.into_remote(repeat)),
        )
    }
}

impl Remote for Client {
    fn get(&self, url: Url) -> Box<dyn downloader::RequestBuilder> {
        Box::new(ClientRequest {
            builder: self.get(url.clone()),
            resume_url: Some(url),
        })
    }

    fn post(&self, url: Url, body: Bytes) -> Box<dyn downloader::RequestBuilder> {
        Box::new(ClientRequest {
            builder: self.post(url, body),
            resume_url: None,
        })
    }

    fn error_kind(&self, err: &Error) -> Option<ErrorKind> {
        if err.contains::<MirrorUnauthorized>() {
            return Some(ErrorKind::MirrorUnauthorized);
        }
        let http = err.find::<HttpError>()?;
        let Some(status) = http.status else {
            let err = err.find::<ReqwestError>()?;
            return if err.is_connect() {
                Some(ErrorKind::Connect)
            } else if err.is_timeout() {
                Some(ErrorKind::Timeout)
            } else {
                None
            };
        };
        Some(match (status, http.retry_after) {
            (
                StatusCode::NOT_FOUND
                | StatusCode::GONE
                | StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
                _,
            ) => ErrorKind::NotFound,
            (StatusCode::UNAUTHORIZED, _) => ErrorKind::Unauthorized,
            // GitHub answers an exceeded primary or secondary rate limit with
            // 403 or 429 and rate-limit headers.
            (StatusCode::FORBIDDEN, None) => ErrorKind::Forbidden,
            (StatusCode::FORBIDDEN | StatusCode::TOO_MANY_REQUESTS, retry_after) => {
                ErrorKind::RateLimit { retry_after }
            }
            _ => ErrorKind::Other,
        })
    }

    fn is_mirrored(&self, url: &Url) -> bool {
        self.0.mirrors.is_mirrored(url)
    }

    fn get_redirected_final_url(
        &self,
        url: Url,
        get_after_not_found: bool,
    ) -> BoxFuture<'_, Result<Url>> {
        Box::pin(
            self.head_or_fallback_to_get(url, true, get_after_not_found)
                .map_ok(|response| response.url().clone()),
        )
    }

    fn git(&self) -> Option<Arc<dyn Git>> {
        #[cfg(feature = "git")]
        return Some(Arc::new(super::git::ClientGit::new(self.0.clone())));
        #[cfg(not(feature = "git"))]
        None
    }
}

impl Downloader for Client {
    fn visit<'a>(
        &'a self,
        response: Box<dyn Response>,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(Download::from_remote(response, data_verifier).and_visit(fmt, visitor))
    }

    fn extract<'a>(
        &'a self,
        response: Box<dyn Response>,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>> {
        Box::pin(async move {
            let dir = ExtractDir::new(dir, self.unpack_limit());
            let dir = Download::from_remote(response, data_verifier)
                .and_extract(fmt, dir)
                .await?;
            Ok(Arc::new(dir.into_extracted_files()) as _)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        num::{NonZeroU16, NonZeroU64},
        path::Path,
        time::{Duration, SystemTime},
    };

    use crate::{
        download::test_utils::temp_dir,
        test_server::{TestServer, client_with_mirror, empty_response},
    };

    fn client() -> Client {
        Client::from_builder(
            reqwest::ClientBuilder::new(),
            NonZeroU16::MIN,
            NonZeroU64::MIN,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn error_kinds() {
        let rate_limited = "\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 3600";
        for (status, kind) in [
            ("404 Not Found", ErrorKind::NotFound),
            ("410 Gone", ErrorKind::NotFound),
            ("401 Unauthorized", ErrorKind::Unauthorized),
            ("403 Forbidden", ErrorKind::Forbidden),
            (
                &format!("403 Forbidden{rate_limited}"),
                ErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(3600)),
                },
            ),
            (
                "429 Too Many Requests\r\nretry-after: 3600",
                ErrorKind::RateLimit {
                    retry_after: Some(Duration::from_secs(3600)),
                },
            ),
            ("400 Bad Request", ErrorKind::Other),
            ("618 Unknown", ErrorKind::Other),
        ] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            let server = server.serve(vec![empty_response(status); 2]);

            let err = Remote::get(&client(), url.clone())
                .send()
                .await
                .unwrap_err();
            assert_eq!(client().error_kind(&err), Some(kind), "{err:?}");
            assert!(
                Remote::get_if_exists(&client(), url)
                    .await
                    .unwrap()
                    .is_none()
            );
            server.requests().await;
        }

        // Not whether the server that was asked for has it.
        let server = TestServer::bind().await;
        let client_with_mirror = client_with_mirror(server.addr(), &["https://example.com/"]);
        server.serve_forever(empty_response("401 Unauthorized"));
        let url = Url::parse("https://example.com/").unwrap();
        let err = Remote::get_if_exists(&*client_with_mirror, url)
            .await
            .unwrap_err();
        assert_eq!(
            client().error_kind(&err),
            Some(ErrorKind::MirrorUnauthorized)
        );

        // Nothing listens there.
        let url = Url::parse("http://127.0.0.1:1/").unwrap();
        let err = Remote::get_if_exists(&client(), url).await.unwrap_err();
        assert_eq!(client().error_kind(&err), Some(ErrorKind::Connect));
    }

    #[tokio::test]
    async fn only_a_plain_get_is_continued() {
        type MakeRequest = fn(Url) -> Box<dyn downloader::RequestBuilder>;

        let cases: [(MakeRequest, Option<&str>); 3] = [
            (|url| Remote::get(&client(), url), Some("body")),
            (
                |url| Remote::get(&client(), url).header("accept", "*/*"),
                None,
            ),
            (|url| Remote::post(&client(), url, Bytes::new()), None),
        ];
        for (make_request, expected) in cases {
            let server = TestServer::bind().await;
            let request = make_request(server.url("/"));
            server.serve([
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbo",
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\
                 Content-Range: bytes 2-3/4\r\nConnection: close\r\n\r\ndy",
            ]);
            let response = request.send().await.unwrap();
            assert_eq!(
                response.bytes().await.ok().as_deref(),
                expected.map(str::as_bytes)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn extracts_a_response() {
        struct Chunks(SystemTime, Vec<&'static str>);

        impl Response for Chunks {
            fn last_modified(&self) -> Option<SystemTime> {
                Some(self.0)
            }

            fn retry_after(&self) -> Option<Duration> {
                None
            }

            fn chunk(&mut self) -> BoxFuture<'_, Result<Option<Bytes>>> {
                let chunk = self.1.pop().map(Bytes::from);
                Box::pin(async { Ok(chunk) })
            }
        }

        #[derive(Default)]
        struct Recorder(Option<SystemTime>, Vec<u8>);

        impl DataVerifier for Recorder {
            fn last_modified(&mut self, time: SystemTime) {
                self.0 = Some(time);
            }

            fn update(&mut self, data: &Bytes) {
                self.1.extend_from_slice(data);
            }
        }

        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        let response = Box::new(Chunks(time, vec!["dy", "bo"]));
        let mut recorder = Recorder::default();
        let files = client()
            .extract(response, PkgFmt::Bin, temp_dir(), Some(&mut recorder))
            .await
            .unwrap();
        assert_eq!((recorder.0, &*recorder.1), (Some(time), &b"body"[..]));
        let file = files
            .package_file(Path::new(PkgFmt::SINGLE_FILE_NAME))
            .unwrap();
        assert_eq!(std::fs::read(file.source.path()).unwrap(), b"body");
    }

    #[tokio::test]
    async fn sends_all_of_a_request() {
        type AddAuth =
            fn(Box<dyn downloader::RequestBuilder>) -> Box<dyn downloader::RequestBuilder>;

        let cases: [(AddAuth, &str); 3] = [
            (
                |request| request.basic_auth("user", "pass"),
                "authorization: Basic dXNlcjpwYXNz\r\n",
            ),
            (
                |request| request.bearer_auth("token"),
                "authorization: Bearer token\r\n",
            ),
            (
                |request| request.header("authorization", "token"),
                "authorization: token\r\n",
            ),
        ];
        for (auth, header) in cases {
            let server = TestServer::bind().await;
            let request = Remote::post(&client(), server.url("/"), "data".into());
            let server = server.serve([empty_response("200 OK")]);

            auth(request.header("accept", "text/plain"))
                .send()
                .await
                .unwrap();

            let request = server.requests().await.remove(0);
            assert!(request.starts_with("POST / "), "{request}");
            assert!(request.contains("accept: text/plain\r\n"), "{request}");
            assert!(request.contains("content-length: 4\r\n"), "{request}");
            assert!(request.contains(header), "{request}");
        }

        let url = Url::parse("http://127.0.0.1:1/").unwrap();
        let err = Remote::get(&client(), url)
            .bearer_auth("a\nb")
            .send()
            .await
            .unwrap_err();
        assert_eq!(client().error_kind(&err), None);
        assert!(!format!("{err:?}").contains("a\\nb"), "{err:?}");
    }

    #[tokio::test]
    async fn retry_after_of_a_success() {
        for header in [None, Some(("accept", "*/*"))] {
            let server = TestServer::bind().await;
            let mut request = Remote::get(&client(), server.url("/"));
            if let Some((name, value)) = header {
                request = request.header(name, value);
            }
            server.serve([empty_response(
                "200 OK\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 3600",
            )]);
            let response = request.send().await.unwrap();
            assert_eq!(response.retry_after(), Some(Duration::from_secs(3600)));
        }
    }

    #[test]
    fn secrets_are_sensitive() {
        assert!(
            HeaderValue::try_from(Secret(Zeroizing::new(b"token".to_vec())))
                .unwrap()
                .is_sensitive()
        );
    }
}
