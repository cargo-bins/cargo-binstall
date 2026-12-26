//! A local HTTP server answering with canned responses, for the tests of this
//! crate and of the crates using it (feature `__test-server`).

use std::{net::SocketAddr, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::timeout,
};
use url::Url;

/// How long [`TestServer::serve`] keeps waiting for a request that may never
/// come: longer than any delay before a client asks again.
const QUIET_FOR: Duration = Duration::from_secs(3);

/// A response with nothing in it, for the status `status`, e.g. `404 Not Found`.
pub fn empty_response(status: &str) -> Vec<u8> {
    format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").into_bytes()
}

pub struct TestServer {
    listener: TcpListener,
    addr: SocketAddr,
}

impl TestServer {
    /// Listens on a free port of 127.0.0.1.
    pub async fn bind() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        Self { listener, addr }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// `http://` and its address, followed by `path`.
    pub fn url(&self, path: &str) -> Url {
        Url::parse(&format!("http://{}{path}", self.addr)).unwrap()
    }

    /// Answers each connection with the next of `responses`, in a task.
    ///
    /// It stops once they have all been sent, or once no connection comes
    /// for a while, so that a client that asks fewer times leaves a test that
    /// can still finish.
    pub fn serve<R>(self, responses: impl IntoIterator<Item = R>) -> Served
    where
        R: AsRef<[u8]> + Send + 'static,
    {
        let responses = responses.into_iter().collect::<Vec<_>>();
        Served(tokio::spawn(async move {
            let mut requests = Vec::new();
            for response in responses {
                let Ok(Ok((mut stream, _))) = timeout(QUIET_FOR, self.listener.accept()).await
                else {
                    break;
                };
                requests.push(read_request(&mut stream).await);
                stream.write_all(response.as_ref()).await.unwrap();
                let _ = stream.shutdown().await;
            }
            requests
        }))
    }

    /// Answers every connection with `response`, in a task that ends with the
    /// test.
    pub fn serve_forever(self, response: impl AsRef<[u8]> + Send + 'static) {
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = self.listener.accept().await {
                read_request(&mut stream).await;
                let _ = stream.write_all(response.as_ref()).await;
                let _ = stream.shutdown().await;
            }
        });
    }
}

/// The task of [`TestServer::serve`].
pub struct Served(JoinHandle<Vec<String>>);

impl Served {
    /// Waits for the server to stop, and returns the requests it answered,
    /// up to the end of their headers.
    pub async fn requests(self) -> Vec<String> {
        self.0.await.unwrap()
    }
}

/// Reads one request off the wire, up to the end of its headers.
async fn read_request(stream: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut buf = [0; 1024];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => request.extend_from_slice(&buf[..n]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

/// A client sending the urls under each of `froms` to a local mirror that
/// 404s everything, as one that doesn't serve the website's pages.
pub async fn client_with_404_mirror(froms: &[&str]) -> Arc<crate::remote::Client> {
    let server = TestServer::bind().await;
    let client = client_with_mirror(server.addr(), froms);
    server.serve_forever(empty_response("404 Not Found"));
    client
}

/// A client sending the urls under each of `froms` to the server at `addr`.
pub fn client_with_mirror(addr: SocketAddr, froms: &[&str]) -> Arc<crate::remote::Client> {
    use std::num::{NonZeroU16, NonZeroU64};

    use crate::remote::Client;

    let builder = Client::default_builder(
        "cargo-binstall-test",
        None,
        true,
        Default::default(),
        &mut std::iter::empty(),
    )
    .mirrors(
        froms
            .iter()
            .map(|from| format!("{from}=http://{addr}/m/").parse().unwrap()),
    );
    let client = Client::from_builder(
        builder,
        NonZeroU16::new(1000).unwrap(),
        NonZeroU64::new(1000).unwrap(),
    );
    Arc::new(client.unwrap())
}
