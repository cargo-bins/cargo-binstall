//! [`Client`] as the [`Remote`] and [`PostRemote`] of the other crates.

use std::{sync::Arc, time::SystemTime};

use binstalk_types::{
    downloader::{self, BoxFuture, Bytes, ErrorKind, Git, Headers, PostRemote, Remote},
    errors::{Error, FrameExt, Result},
};
use futures_util::TryFutureExt;
use httpdate::parse_http_date;
use zeroize::Zeroizing;

use super::{
    Client, HttpError, Method, MirrorUnauthorized, RequestBuilder, ReqwestError, Response,
    StatusCode, Url,
    header::{self, HeaderMap, HeaderName},
    rate_limit_retry_after,
    request_builder::sensitive_header,
    resumable::resumable_stream,
};
use crate::download::Download;

/// `headers`, with their values marked as secrets.
fn header_map(headers: Headers<'_>) -> Result<HeaderMap> {
    headers
        .iter()
        .map(|(name, value)| {
            let value = sensitive_header(Zeroizing::new(value.as_bytes().into()))?;
            Ok((HeaderName::try_from(*name)?, value))
        })
        .collect()
}

/// When the content of `response` was last modified, if it says.
fn last_modified(response: &Response) -> Option<SystemTime> {
    let value = response.headers().get(header::LAST_MODIFIED)?;
    parse_http_date(value.to_str().ok()?).ok()
}

impl Client {
    fn send_for_download(
        &self,
        request: RequestBuilder,
        headers: Headers<'_>,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        let request = header_map(headers).and_then(|headers| request.headers(headers).build());
        Box::pin(async move {
            let request = request?;
            let response = self.0.send_request(&request, true, true).await?;
            let last_modified = last_modified(&response);
            let retry_after = rate_limit_retry_after(response.headers());
            let unpack_limit = self.unpack_limit();
            // A part, which `headers` asked for, starts elsewhere than its continuation would.
            let download = if request.method() == Method::GET
                && response.status() != StatusCode::PARTIAL_CONTENT
            {
                let stream = resumable_stream(self.clone(), request, response);
                Download::new(stream, unpack_limit)
            } else {
                Download::new(response.bytes_stream(), unpack_limit)
            };
            let download = download
                .with_last_modified(last_modified)
                .with_retry_after(retry_after);
            Ok(Box::new(download) as Box<dyn downloader::Download>)
        })
    }
}

impl Remote for Client {
    fn get(
        &self,
        url: Url,
        headers: Headers<'_>,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        self.send_for_download(self.get(url), headers)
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
            self.head_or_fallback_to_get(url, get_after_not_found)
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

impl PostRemote for Client {
    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        self.send_for_download(self.post(url, body), headers)
    }
}

#[cfg(test)]
mod tests {
    use binstalk_types::{cargo_toml_binstall::PkgFmt, downloader::DataVerifier};

    use super::*;

    use std::{
        num::{NonZeroU16, NonZeroU64},
        path::Path,
        time::Duration,
    };

    use crate::{
        download::test_utils::temp_dir,
        remote::ClientBuilder,
        test_server::{Served, TestServer, client_with_mirror, empty_response},
    };

    fn client() -> Client {
        ClientBuilder::new("binstall-test")
            .allow_insecure_http(true)
            .rate_limit(NonZeroU16::MIN, NonZeroU64::MIN)
            .build()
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

            let err = Remote::get(&client(), url.clone(), &[]).await.unwrap_err();
            assert_eq!(client().error_kind(&err), Some(kind), "{err:?}");
            // Whether it is an error, or else `None`.
            let is_err = !matches!(
                kind,
                ErrorKind::NotFound | ErrorKind::Unauthorized | ErrorKind::Forbidden
            );
            let res = Remote::get_if_exists(&client(), url).await;
            assert_eq!(res.as_ref().is_err(), is_err);
            assert!(!res.is_ok_and(|download| download.is_some()));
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

    /// Answers with "body" in two parts, the second one only to a request for the rest.
    fn serve_broken_body(server: TestServer) -> Served {
        server.serve([
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbo",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\
             Content-Range: bytes 2-3/4\r\nConnection: close\r\n\r\ndy",
        ])
    }

    #[tokio::test]
    async fn a_get_is_continued_with_its_headers() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = serve_broken_body(server);
        let download = Remote::get(&client(), url, &[("authorization", "Bearer token")])
            .await
            .unwrap();
        assert_eq!(download.bytes(None).await.unwrap(), "body");

        let requests = server.requests().await;
        assert!(requests[1].contains("range: bytes=2-\r\n"), "{requests:?}");
        for request in requests {
            assert!(
                request.contains("authorization: Bearer token\r\n"),
                "{request}"
            );
        }
    }

    #[tokio::test]
    async fn a_post_is_not_continued() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        serve_broken_body(server);
        let download = PostRemote::post(&client(), url, &[], Bytes::new())
            .await
            .unwrap();
        download.bytes(None).await.unwrap_err();
    }

    /// The rest of a part isn't the rest of the whole.
    #[tokio::test]
    async fn a_get_of_a_part_is_not_continued() {
        let server = TestServer::bind().await;
        let url = server.url("/");
        server.serve([
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\n\
             Content-Range: bytes 2-5/6\r\nConnection: close\r\n\r\nbo",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 4\r\n\
             Content-Range: bytes 2-5/6\r\nConnection: close\r\n\r\nbody",
        ]);
        let download = Remote::get(&client(), url, &[("range", "bytes=2-")])
            .await
            .unwrap();
        download.bytes(None).await.unwrap_err();
    }

    #[tokio::test]
    async fn bytes_up_to_a_length() {
        for (max_len, expected) in [(3, None), (4, Some(Bytes::from("body")))] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            serve_broken_body(server);
            let download = Remote::get(&client(), url, &[]).await.unwrap();
            assert_eq!(download.bytes(Some(max_len)).await.ok(), expected);
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn extracts_a_download() {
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

        let server = TestServer::bind().await;
        let url = server.url("/");
        server.serve(["HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\
             Last-Modified: Thu, 01 Jan 1970 01:00:00 GMT\r\nConnection: close\r\n\r\nbody"]);
        let mut recorder = Recorder::default();
        let files = Remote::get(&client(), url, &[])
            .await
            .unwrap()
            .extract(PkgFmt::Bin, temp_dir(), Some(&mut recorder))
            .await
            .unwrap();
        let time = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        assert_eq!((recorder.0, &*recorder.1), (Some(time), &b"body"[..]));
        let file = files
            .package_file(Path::new(PkgFmt::SINGLE_FILE_NAME))
            .unwrap();
        assert_eq!(std::fs::read(file.source.path()).unwrap(), b"body");
    }

    #[tokio::test]
    async fn sends_all_of_a_request() {
        let headers = [("accept", "text/plain"), ("authorization", "Bearer token")];
        let server = TestServer::bind().await;
        let url = server.url("/");
        let server = server.serve(vec![empty_response("200 OK"); 2]);
        Remote::get(&client(), url.clone(), &headers).await.unwrap();
        PostRemote::post(&client(), url, &headers, "data".into())
            .await
            .unwrap();

        let requests = server.requests().await;
        assert!(requests[0].starts_with("GET / "), "{requests:?}");
        assert!(requests[1].starts_with("POST / "), "{requests:?}");
        assert!(
            requests[1].contains("content-length: 4\r\n"),
            "{requests:?}"
        );
        for request in &requests {
            for (name, value) in headers {
                let header = format!("{name}: {value}\r\n");
                assert!(request.contains(&header), "{request}");
            }
        }
    }

    #[tokio::test]
    async fn retry_after_of_a_success() {
        for (headers, expected) in [
            ("", None),
            (
                "\r\nx-ratelimit-remaining: 0\r\nx-ratelimit-reset: 3600",
                Some(Duration::from_secs(3600)),
            ),
        ] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            server.serve([empty_response(&format!("200 OK{headers}"))]);
            let download = PostRemote::post(&client(), url, &[], Bytes::new())
                .await
                .unwrap();
            assert_eq!(download.retry_after(), expected);
        }
    }

    #[tokio::test]
    async fn header_values_are_secrets() {
        let url = Url::parse("http://127.0.0.1:1/").unwrap();
        let debug = format!("{:?}", header_map(&[("x-token", "secret")]).unwrap());
        assert!(debug.contains("x-token"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");

        let err = Remote::get(&client(), url, &[("x-token", "secret\n")])
            .await
            .unwrap_err();
        assert_eq!(client().error_kind(&err), None);
        assert!(!format!("{err:?}").contains("secret"), "{err:?}");
    }
}
