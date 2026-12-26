//! [`Client`] as the [`Remote`] and [`Downloader`] of the other crates.

use std::sync::Arc;

use binstalk_types::{
    PackageFiles,
    cargo_toml_binstall::PkgFmt,
    downloader::{
        ArchiveVisitor, Auth, BoxFuture, DataVerifier, Downloader, ErrorKind, Git, Remote, Request,
        Response,
    },
    errors::{Error, FrameExt, Result},
    fs::TempDir,
};
use futures_util::TryFutureExt;
use httpdate::parse_http_date;
use reqwest::header::{AUTHORIZATION, HeaderValue, LAST_MODIFIED};
use zeroize::Zeroizing;

use super::{
    Client, HttpError, MirrorUnauthorized, ReqwestError, StatusCode, Url,
    mirror::basic_auth_header, rate_limit_retry_after, request_builder::sensitive_header,
    resumable::resumable_stream, sensitive_header_value,
};
use crate::download::{ExtractDir, extract, visit};

fn auth_header(auth: Auth) -> Result<HeaderValue> {
    Ok(match auth {
        Auth::Basic { user, password } => {
            basic_auth_header(user.as_bytes(), Some(password.as_bytes()))
        }
        // Made in one go, so that no copy of the token is left.
        Auth::Bearer(token) => sensitive_header(Zeroizing::new(
            ["Bearer ", token.as_str()].concat().into_bytes(),
        ))?,
        Auth::Header(value) => sensitive_header_value(value)?,
    })
}

impl Remote for Client {
    fn send(&self, request: Request) -> BoxFuture<'_, Result<Response>> {
        Box::pin(async {
            let Request {
                url,
                body,
                headers,
                auth,
            } = request;
            // Only a plain `GET` is continued if its body breaks partway.
            let is_plain_get = body.is_none() && headers.is_empty() && auth.is_none();
            let resume_url = is_plain_get.then(|| url.clone());

            let mut builder = match body {
                Some(body) => self.post(url, body),
                None => self.get(url),
            };
            for (name, value) in headers {
                builder = builder.header(name, value);
            }
            if let Some(auth) = auth {
                builder = builder.sensitive_header(AUTHORIZATION, auth_header(auth)?);
            }
            let response = builder.send(true).await?;

            let headers = response.headers();
            Ok(Response {
                last_modified: headers
                    .get(LAST_MODIFIED)
                    .and_then(|value| parse_http_date(value.to_str().ok()?).ok()),
                retry_after: rate_limit_retry_after(headers),
                body: match resume_url {
                    Some(url) => Box::pin(resumable_stream(self.clone(), url, response)),
                    None => Box::pin(response.bytes_stream()),
                },
            })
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
        response: Response,
        fmt: PkgFmt,
        visitor: &'a mut dyn ArchiveVisitor,
        data_verifier: &'a mut dyn DataVerifier,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(visit(response, fmt, visitor, data_verifier))
    }

    fn extract<'a>(
        &'a self,
        response: Response,
        fmt: PkgFmt,
        dir: Arc<dyn TempDir>,
        data_verifier: &'a mut dyn DataVerifier,
    ) -> BoxFuture<'a, Result<Arc<dyn PackageFiles>>> {
        Box::pin(async move {
            let dir = ExtractDir::new(dir, self.unpack_limit());
            let dir = extract(response, fmt, dir, data_verifier).await?;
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

    use binstalk_types::{SecretString, downloader::Bytes};
    use futures_util::stream;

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

            let err = client().send(Request::get(url.clone())).await.unwrap_err();
            assert_eq!(client().error_kind(&err), Some(kind), "{err:?}");
            assert!(client().get_if_exists(url).await.unwrap().is_none());
            server.requests().await;
        }

        // Not whether the server that was asked for has it.
        let server = TestServer::bind().await;
        let client_with_mirror = client_with_mirror(server.addr(), &["https://example.com/"]);
        server.serve_forever(empty_response("401 Unauthorized"));
        let url = Url::parse("https://example.com/").unwrap();
        let err = client_with_mirror.get_if_exists(url).await.unwrap_err();
        assert_eq!(
            client().error_kind(&err),
            Some(ErrorKind::MirrorUnauthorized)
        );

        // Nothing listens there.
        let url = Url::parse("http://127.0.0.1:1/").unwrap();
        let err = client().get_if_exists(url).await.unwrap_err();
        assert_eq!(client().error_kind(&err), Some(ErrorKind::Connect));
    }

    #[tokio::test]
    async fn only_a_plain_get_is_continued() {
        for (header, expected) in [(None, Some("body")), (Some(("accept", "*/*")), None)] {
            let server = TestServer::bind().await;
            let mut request = Request::get(server.url("/"));
            request.headers.extend(header);
            server.serve([
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbo",
                "HTTP/1.1 206 Partial Content\r\nContent-Length: 2\r\n\
                 Content-Range: bytes 2-3/4\r\nConnection: close\r\n\r\ndy",
            ]);
            let response = client().send(request).await.unwrap();
            assert_eq!(
                response.bytes().await.ok().as_deref(),
                expected.map(str::as_bytes)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn extracts_a_response() {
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
        let response = Response {
            last_modified: Some(time),
            retry_after: None,
            body: Box::pin(stream::iter([Ok("bo".into()), Ok("dy".into())])),
        };
        let mut recorder = Recorder::default();
        let files = client()
            .extract(response, PkgFmt::Bin, temp_dir(), &mut recorder)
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
        let secret = |s: &str| SecretString::from_string(s.into());
        for (auth, header) in [
            (
                Auth::Basic {
                    user: secret("user"),
                    password: secret("pass"),
                },
                "authorization: Basic dXNlcjpwYXNz\r\n",
            ),
            (
                Auth::Bearer(secret("token")),
                "authorization: Bearer token\r\n",
            ),
            (Auth::Header(secret("token")), "authorization: token\r\n"),
        ] {
            let server = TestServer::bind().await;
            let url = server.url("/");
            let server = server.serve([empty_response("200 OK")]);

            let request = Request::post(url, "")
                .header("accept", "text/plain")
                .auth(Some(auth));
            assert!(!format!("{request:?} {:?}", request.auth).contains("token"));
            client().send(request).await.unwrap();

            let request = server.requests().await.remove(0);
            assert!(request.starts_with("POST / "), "{request}");
            assert!(request.contains("accept: text/plain\r\n"), "{request}");
            assert!(request.contains(header), "{request}");
        }
        let request = Request::get(Url::parse("http://127.0.0.1:1/").unwrap())
            .auth(Some(Auth::Bearer(secret("a\nb"))));
        let err = client().send(request).await.unwrap_err();
        assert_eq!(client().error_kind(&err), None);
    }
}
