//! [`Client`] as the [`Remote`] and [`PostRemote`] of the other crates.

use std::{sync::Arc, time::Duration};

use binstalk_types::{
    PackageFiles,
    cargo_toml_binstall::PkgFmt,
    downloader::{
        self, ArchiveVisitor, BoxFuture, Bytes, DataVerifier, ErrorKind, Git, Headers, PostRemote,
        Remote,
    },
    errors::{Error, FrameExt, Result},
    fs::TempDir,
};
use futures_util::TryFutureExt;
use zeroize::Zeroizing;

use super::{
    Client, GetResponse, HttpError, MirrorUnauthorized, RequestBuilder, ReqwestError, Response,
    StatusCode, Url, rate_limit_retry_after, request_builder::sensitive_header,
};
use crate::download::{Download, ExtractDir};

fn with_headers(mut request: RequestBuilder, headers: Headers<'_>) -> Result<RequestBuilder> {
    for (name, value) in headers {
        let value = sensitive_header(Zeroizing::new(value.as_bytes().into()))?;
        request = request.sensitive_header(name, value);
    }
    Ok(request)
}

/// The [`downloader::Download`] of a [`Client`].
struct ClientDownload {
    client: Client,
    /// The url if it is the response to a plain `GET`: only that is continued if its
    /// body breaks partway.
    resume_url: Option<Url>,
    response: Response,
}

impl ClientDownload {
    fn into_download(self) -> Download<'static> {
        let Self {
            client,
            resume_url,
            response,
        } = self;
        match resume_url {
            Some(url) => Download::from(GetResponse {
                client,
                url,
                response,
            }),
            None => Download::from_response(response),
        }
    }
}

impl downloader::Download for ClientDownload {
    fn retry_after(&self) -> Option<Duration> {
        rate_limit_retry_after(self.response.headers())
    }

    fn bytes(self: Box<Self>, max_len: Option<u64>) -> BoxFuture<'static, Result<Bytes>> {
        match max_len {
            Some(max_len) => Box::pin(self.into_download().into_bytes_up_to(max_len)),
            None => Box::pin(self.into_download().into_bytes()),
        }
    }

    fn visit<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(
            self.into_download()
                .verified_by(data_verifier)
                .and_visit(fmt, visitor),
        )
    }

    fn extract<'a>(
        self: Box<Self>,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: Option<&'a mut dyn DataVerifier>,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>> {
        let dir = ExtractDir::new(dir, self.client.unpack_limit());
        Box::pin(
            self.into_download()
                .verified_by(data_verifier)
                .and_extract(fmt, dir)
                .map_ok(|dir| Arc::new(dir.into_extracted_files()) as _),
        )
    }
}

impl Client {
    /// * `resume_url` - See [`ClientDownload::resume_url`].
    fn send_for_download(
        &self,
        request: Result<RequestBuilder>,
        resume_url: Option<Url>,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        Box::pin(async move {
            Ok(Box::new(ClientDownload {
                client: self.clone(),
                resume_url,
                response: request?.send(true).await?,
            }) as _)
        })
    }
}

impl Remote for Client {
    fn get(
        &self,
        url: Url,
        headers: Headers<'_>,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        let request = with_headers(self.get(url.clone()), headers);
        let resume_url = headers.is_empty().then_some(url);
        self.send_for_download(request, resume_url)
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

impl PostRemote for Client {
    fn post(
        &self,
        url: Url,
        headers: Headers<'_>,
        body: Bytes,
    ) -> BoxFuture<'_, Result<Box<dyn downloader::Download>>> {
        self.send_for_download(with_headers(self.post(url, body), headers), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        num::{NonZeroU16, NonZeroU64},
        path::Path,
        time::SystemTime,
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

            let err = Remote::get(&client(), url.clone(), &[]).await.unwrap_err();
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

    /// Answers with "body" in two parts, the second one only to a request for the rest.
    fn serve_broken_body(server: TestServer) {
        server.serve([
            "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbo",
            "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\
             Content-Range: bytes 2-3/4\r\nConnection: close\r\n\r\ndy",
        ]);
    }

    #[tokio::test]
    async fn only_a_plain_get_is_continued() {
        for (headers, expected) in [
            (&[][..], Some(Bytes::from("body"))),
            (&[("accept", "*/*")], None),
        ] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            serve_broken_body(server);
            let download = Remote::get(&client(), url, headers).await.unwrap();
            assert_eq!(download.bytes(None).await.ok(), expected);
        }

        let server = TestServer::bind().await;
        let url = server.url("/");
        serve_broken_body(server);
        let download = PostRemote::post(&client(), url, &[], Bytes::new())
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
        let request = with_headers(client().get(url.clone()), &[("x-token", "secret")]).unwrap();
        let debug = format!("{request:?}");
        assert!(debug.contains("x-token"), "{debug}");
        assert!(!debug.contains("secret"), "{debug}");

        let err = Remote::get(&client(), url, &[("x-token", "secret\n")])
            .await
            .unwrap_err();
        assert_eq!(client().error_kind(&err), None);
        assert!(!format!("{err:?}").contains("secret"), "{err:?}");
    }
}
