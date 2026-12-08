use std::io;
use std::time::Duration;

use bytes::Bytes;
use futures_util::{StreamExt, TryStreamExt};
use http_body_util::{BodyExt, Empty, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{CONTENT_LENGTH, CONTENT_TYPE, LOCATION, TRANSFER_ENCODING};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use reqwest::{Client, Url};
use tokio::net::TcpListener;
use tokio::task::JoinSet;

const MAX_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CONNECTIONS: usize = 8;
pub(super) type Body = UnsyncBoxBody<Bytes, io::Error>;

#[derive(Clone)]
pub(super) struct Gateway {
    origin: Url,
    client: Client,
}

impl Gateway {
    pub(super) fn is_https(&self) -> bool {
        self.origin.scheme() == "https"
    }

    pub(super) fn new(origin: &str, scheme: &str) -> crate::Result<Self> {
        let origin = Url::parse(origin)?;
        if origin.scheme() != scheme
            || origin.host().is_none()
            || !origin.username().is_empty()
            || origin.password().is_some()
            || origin.path() != "/"
            || origin.query().is_some()
            || origin.fragment().is_some()
        {
            return Err(format!("expected a bare {scheme} origin without credentials").into());
        }
        let mut client = Client::builder()
            .https_only(scheme == "https")
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(60));
        if scheme == "http" {
            // This gateway never makes TLS requests and does not need a host trust store.
            client = client.tls_certs_only([]);
        }
        Ok(Self {
            origin,
            client: client.build()?,
        })
    }

    pub(super) async fn serve(self, listener: TcpListener) {
        serve(listener, MAX_CONNECTIONS, move |request| {
            let gateway = self.clone();
            async move { gateway.forward(request).await }
        })
        .await;
    }

    async fn forward(&self, request: Request<Incoming>) -> Response<Body> {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return empty(StatusCode::METHOD_NOT_ALLOWED);
        }
        if request.headers().contains_key(TRANSFER_ENCODING)
            || request
                .headers()
                .get(CONTENT_LENGTH)
                .is_some_and(|size| size != "0")
        {
            return empty(StatusCode::BAD_REQUEST);
        }
        let uri = request.uri();
        let path = uri.path();
        if uri.scheme().is_some()
            || uri.authority().is_some()
            || !path.starts_with('/')
            || path.starts_with("//")
            || path.contains('\\')
        {
            return empty(StatusCode::BAD_REQUEST);
        }
        let mut url = self.origin.clone();
        url.set_path(path);
        url.set_query(uri.query());
        // Build a new outbound request; no client-supplied headers or body are forwarded.
        let Ok(upstream) = self
            .client
            .request(request.method().clone(), url)
            .send()
            .await
        else {
            return empty(StatusCode::BAD_GATEWAY);
        };
        if upstream.status().is_informational()
            || upstream.status().is_redirection()
            || upstream.headers().contains_key(LOCATION)
            || (request.method() != Method::HEAD
                && upstream.content_length().is_some_and(|len| len > MAX_BYTES))
        {
            return empty(StatusCode::BAD_GATEWAY);
        }
        let mut response = Response::builder().status(upstream.status());
        if let Some(kind) = upstream.headers().get(CONTENT_TYPE) {
            response = response.header(CONTENT_TYPE, kind);
        }
        if let Some(len) = upstream.content_length() {
            response = response.header(CONTENT_LENGTH, len);
        }
        let mut remaining = MAX_BYTES;
        let stream = upstream
            .bytes_stream()
            .map_err(io::Error::other)
            .map(move |chunk| {
                let chunk = chunk?;
                remaining = remaining
                    .checked_sub(chunk.len() as u64)
                    .ok_or_else(|| io::Error::other("gateway response exceeds its byte limit"))?;
                Ok(Frame::data(chunk))
            });
        response
            .body(StreamBody::new(stream).boxed_unsync())
            .expect("valid upstream response")
    }
}

pub(super) async fn serve<F>(
    listener: TcpListener,
    limit: usize,
    handler: impl Fn(Request<Incoming>) -> F + Clone + Send + 'static,
) where
    F: std::future::Future<Output = Response<Body>> + Send + 'static,
{
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = connections.join_next(), if !connections.is_empty() => (),
            incoming = listener.accept() => {
                let Ok((stream, _)) = incoming else { break };
                if connections.len() < limit {
                    let handler = handler.clone();
                    connections.spawn(async move {
                        let connection = http1::Builder::new()
                            .keep_alive(false)
                            .timer(TokioTimer::new())
                            .header_read_timeout(Duration::from_secs(5))
                            .max_buf_size(16 * 1024)
                            .serve_connection(TokioIo::new(stream), service_fn(move |request| {
                                let response = handler(request);
                                async move { Ok::<_, std::convert::Infallible>(response.await) }
                            }));
                        let _ = tokio::time::timeout(Duration::from_secs(65), connection).await;
                    });
                }
            }
        }
    }
}

pub(super) fn empty(status: StatusCode) -> Response<Body> {
    let mut response = Response::new(Empty::new().map_err(|never| match never {}).boxed_unsync());
    *response.status_mut() = status;
    response
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Semaphore;

    use super::*;

    #[tokio::test]
    async fn gateway_rejects_a_connection_over_its_active_limit() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let release = std::sync::Arc::new(Semaphore::new(0));
        let (started, mut received) = tokio::sync::mpsc::channel(MAX_CONNECTIONS);
        let gate = release.clone();
        let broker = tokio::spawn(serve(listener, MAX_CONNECTIONS, move |_| {
            let started = started.clone();
            let gate = gate.clone();
            async move {
                started.send(()).await.unwrap();
                gate.acquire().await.unwrap().forget();
                empty(StatusCode::NO_CONTENT)
            }
        }));
        tokio::time::timeout(Duration::from_secs(4), async {
            let mut active = Vec::new();
            for _ in 0..MAX_CONNECTIONS {
                let mut stream = TcpStream::connect(address).await.unwrap();
                stream
                    .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n")
                    .await
                    .unwrap();
                received.recv().await.unwrap();
                active.push(stream);
            }
            let mut excess = TcpStream::connect(address).await.unwrap();
            match excess.read(&mut [0]).await {
                Ok(0) => (),
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => (),
                result => panic!("gateway did not close excess connection: {result:?}"),
            }
            release.add_permits(MAX_CONNECTIONS);
            for mut stream in active {
                let mut reply = Vec::new();
                stream.read_to_end(&mut reply).await.unwrap();
                assert!(reply.starts_with(b"HTTP/1.1 204"));
            }
        })
        .await
        .expect("gateway did not enforce its active connection limit");
        broker.abort();
    }

    #[tokio::test]
    async fn gateway_caps_streamed_bodies_without_a_content_length() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = origin.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            let (mut socket, _) = origin.accept().await.unwrap();
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                headers.push(socket.read_u8().await.unwrap());
            }
            let chunk_header = format!(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
                MAX_BYTES + 1
            );
            socket.write_all(chunk_header.as_bytes()).await.unwrap();
            let block = vec![b'x'; 64 * 1024];
            for _ in 0..MAX_BYTES / block.len() as u64 {
                socket.write_all(&block).await.unwrap();
            }
            socket.write_all(b"x\r\n0\r\n\r\n").await.unwrap();
        });
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = proxy.local_addr().unwrap();
        let serving = tokio::spawn(
            Gateway::new(&format!("http://{host}"), "http")
                .unwrap()
                .serve(proxy),
        );
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let response = client
            .get(format!("http://{local}/large"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let mut stream = response.bytes_stream();
        let mut received = 0;
        loop {
            match stream.try_next().await {
                Ok(Some(chunk)) => received += chunk.len() as u64,
                Ok(None) => panic!("oversized gateway stream completed"),
                Err(error) if error.is_timeout() => {
                    panic!("gateway stalled instead of ending the response")
                }
                Err(_) => break,
            }
        }
        assert!(
            (MAX_BYTES / 2..=MAX_BYTES).contains(&received),
            "{received}"
        );
        upstream.await.unwrap();
        serving.abort();
    }

    #[tokio::test]
    async fn gateway_forwards_only_reads_and_does_not_follow_redirects() {
        let origin = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = origin.local_addr().unwrap();
        let upstream = tokio::spawn(async move {
            let oversized = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                MAX_BYTES + 1
            );
            for (path, reply) in [
                (
                    "/package%2Fname?q=1",
                    "HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\npayload",
                ),
                (
                    "/redirect",
                    "HTTP/1.1 302 Found\r\nLocation: /must-not-fetch\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                ),
                ("/oversized", oversized.as_str()),
            ] {
                let (mut socket, _) = origin.accept().await.unwrap();
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    headers.push(socket.read_u8().await.unwrap());
                }
                let headers = String::from_utf8(headers).unwrap();
                assert!(
                    headers.starts_with(&format!("GET {path} HTTP/1.1\r\n")),
                    "{headers}"
                );
                assert!(!headers.to_ascii_lowercase().contains("authorization:"));
                socket.write_all(reply.as_bytes()).await.unwrap();
            }
        });
        assert!(Gateway::new(&format!("http://{host}"), "https").is_err());
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let local = format!("http://{}", proxy.local_addr().unwrap());
        let gateway = Gateway::new(&format!("http://{host}"), "http").unwrap();
        let serving = tokio::spawn(gateway.serve(proxy));
        let test = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap();
        let read = test
            .get(format!("{local}/package%2Fname?q=1"))
            .header("Authorization", "test")
            .send()
            .await
            .unwrap();
        assert_eq!(read.text().await.unwrap(), "payload");
        let post = test.post(format!("{local}/package")).send().await.unwrap();
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        let redirect = test.get(format!("{local}/redirect")).send().await.unwrap();
        assert_eq!(redirect.status(), StatusCode::BAD_GATEWAY);
        let large = test.get(format!("{local}/oversized")).send().await.unwrap();
        assert_eq!(large.status(), StatusCode::BAD_GATEWAY);
        upstream.await.unwrap();
        serving.abort();
    }
}
