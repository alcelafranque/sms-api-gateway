//! HTTP serving loop of the API and metrics listeners.
//!
//! `axum::serve` gives hyper no timer, so hyper's header read timeout never
//! applies there: a client could open connections and never finish a
//! request, each holding a file descriptor for as long as it likes. This
//! loop serves HTTP/1.1, as `axum::serve` does without axum's `http2`
//! feature, with a timer and a header read timeout. It uses hyper's HTTP/1
//! connection directly: the version detection of hyper-util's automatic
//! connection, used by `axum::serve`, reads the first bytes before any
//! timer applies, so a client sending nothing would never be timed out.

use std::time::Duration;

use axum::Router;
use axum::serve::Listener;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

/// Serves `router` on `listener` until `shutdown` is cancelled.
///
/// A connection that does not send complete request headers within
/// `header_timeout` is closed. hyper starts this timer whenever it waits
/// for a request, so it also closes a kept-alive connection that sends no
/// new request within `header_timeout` of the previous response.
///
/// Once `shutdown` is cancelled, stops accepting connections, closes the
/// idle ones, lets the requests in flight finish, and returns when every
/// connection is closed. Accept errors are handled by axum's
/// [`Listener`] implementation, as with `axum::serve`: connection errors
/// are skipped, others (such as too many open files) are logged and
/// retried after a second.
pub async fn serve(
    mut listener: TcpListener,
    router: Router,
    header_timeout: Duration,
    shutdown: CancellationToken,
) {
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    let graceful = GracefulShutdown::new();
    loop {
        let (stream, _) = tokio::select! {
            accepted = Listener::accept(&mut listener) => accepted,
            () = shutdown.cancelled() => break,
        };
        let service = TowerToHyperService::new(router.clone());
        let conn = graceful.watch(builder.serve_connection(TokioIo::new(stream), service));
        tokio::spawn(async move {
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "HTTP connection failed");
            }
        });
    }
    drop(listener);
    graceful.shutdown().await;
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Notify;
    use tokio::task::JoinHandle;

    use super::*;

    /// Upper bound for events that should happen within a few seconds.
    const PATIENCE: Duration = Duration::from_secs(30);

    fn spawn_server(
        listener: TcpListener,
        router: Router,
        header_timeout: Duration,
    ) -> (CancellationToken, JoinHandle<()>) {
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve(listener, router, header_timeout, shutdown.clone()));
        (shutdown, server)
    }

    async fn start(router: Router, header_timeout: Duration) -> (SocketAddr, CancellationToken) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, _) = spawn_server(listener, router, header_timeout);
        (addr, shutdown)
    }

    fn hello() -> Router {
        Router::new().route("/", get(|| async { "hello" }))
    }

    /// Reads one response and returns its status line. The body must have
    /// a `content-length`.
    async fn read_response(stream: &mut TcpStream) -> String {
        let mut buf = Vec::new();
        loop {
            if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = String::from_utf8_lossy(&buf[..end]).into_owned();
                let len: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .expect("content-length")
                    .parse()
                    .unwrap();
                if buf.len() >= end + 4 + len {
                    return head.lines().next().unwrap().to_owned();
                }
            }
            let n = stream.read_buf(&mut buf).await.unwrap();
            assert!(
                n > 0,
                "connection closed: {:?}",
                String::from_utf8_lossy(&buf)
            );
        }
    }

    async fn request(stream: &mut TcpStream, path: &str) -> String {
        let request = format!("GET {path} HTTP/1.1\r\nHost: test\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        read_response(stream).await
    }

    /// Waits until the server closes the connection, and returns what it
    /// sent before.
    async fn closed(mut stream: TcpStream) -> Vec<u8> {
        let mut received = Vec::new();
        let read_all = async {
            while let Ok(n) = stream.read_buf(&mut received).await
                && n > 0
            {}
        };
        tokio::time::timeout(PATIENCE, read_all)
            .await
            .expect("connection still open");
        received
    }

    #[tokio::test]
    async fn connections_without_complete_request_headers_are_closed() {
        let (addr, _shutdown) = start(hello(), Duration::from_secs(1)).await;
        let silent = TcpStream::connect(addr).await.unwrap();
        let mut partial = TcpStream::connect(addr).await.unwrap();
        partial
            .write_all(b"GET / HTTP/1.1\r\nHost: test\r\n")
            .await
            .unwrap();
        let mut idle = TcpStream::connect(addr).await.unwrap();
        assert_eq!(request(&mut idle, "/").await, "HTTP/1.1 200 OK");

        assert_eq!(closed(silent).await, b"");
        assert_eq!(closed(partial).await, b"");
        // A kept-alive connection gets the same time for its next request.
        assert_eq!(closed(idle).await, b"");
    }

    #[tokio::test]
    async fn requests_are_served_on_kept_alive_connections() {
        let (addr, _shutdown) = start(hello(), PATIENCE).await;
        let mut stream = TcpStream::connect(addr).await.unwrap();
        for _ in 0..3 {
            assert_eq!(request(&mut stream, "/").await, "HTTP/1.1 200 OK");
        }
    }

    #[tokio::test]
    async fn shutdown_lets_requests_in_flight_finish() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let slow = {
            let (started, release) = (started.clone(), release.clone());
            move || async move {
                started.notify_one();
                release.notified().await;
                "done"
            }
        };
        let router = hello().route("/slow", get(slow));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown, server) = spawn_server(listener, router, PATIENCE);

        let mut idle = TcpStream::connect(addr).await.unwrap();
        assert_eq!(request(&mut idle, "/").await, "HTTP/1.1 200 OK");
        let mut busy = TcpStream::connect(addr).await.unwrap();
        busy.write_all(b"GET /slow HTTP/1.1\r\nHost: test\r\n\r\n")
            .await
            .unwrap();
        started.notified().await;

        shutdown.cancel();
        // Idle connections are closed, and new ones refused, while the
        // request in flight goes on.
        assert_eq!(closed(idle).await, b"");
        assert!(TcpStream::connect(addr).await.is_err());
        assert!(!server.is_finished());

        release.notify_one();
        assert_eq!(read_response(&mut busy).await, "HTTP/1.1 200 OK");
        tokio::time::timeout(PATIENCE, server)
            .await
            .expect("server still running")
            .unwrap();
        assert_eq!(closed(busy).await, b"");
    }
}
