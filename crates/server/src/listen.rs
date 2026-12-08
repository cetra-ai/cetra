//! The accept loop of the HTTP listeners (D-RL-1). `axum::serve` sets no timer, so hyper's
//! header read timeout never runs there, and a client that never finishes its headers keeps
//! its connection for ever. This loop serves each connection with hyper's HTTP/1 builder, a
//! Tokio timer and that timeout, and inserts the peer address that `ClientIp` reads.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::extract::ConnectInfo;
use axum::http::Request;
use hyper::body::Incoming;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::server::graceful::GracefulShutdown;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

/// How long a connection may go without a complete request header, on every HTTP listener
/// (D-RL-1). hyper restarts this timer whenever a connection goes idle, so it is also the idle
/// keep-alive timeout: it stays above the upstream idle timeouts of common proxies and load
/// balancers (the longest, Google Cloud's, is 600 s), which would otherwise reuse a connection
/// that is being closed.
pub(crate) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(620);

/// The pause after an accept error that is not about one connection (no file descriptors
/// left, for example), so the loop does not spin.
const ACCEPT_ERROR_PAUSE: Duration = Duration::from_secs(1);

/// Serves `app` on `listener` until `shutdown` resolves, then stops accepting and waits for
/// the open connections to finish (the caller bounds that wait). Each request carries
/// `ConnectInfo<SocketAddr>` with its peer address.
///
/// # Errors
///
/// None today: accept errors are logged and retried. The `io::Result` matches the other
/// listeners' tasks.
pub(crate) async fn serve_http(
    listener: TcpListener,
    app: Router,
    header_read_timeout: Duration,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    let graceful = GracefulShutdown::new();
    let mut shutdown = std::pin::pin!(shutdown);
    loop {
        let (stream, peer) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(pair) => pair,
                Err(error) if is_connection_error(&error) => continue,
                Err(error) => {
                    tracing::error!(error = %error, "accepting a connection failed");
                    tokio::time::sleep(ACCEPT_ERROR_PAUSE).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let service = app
            .clone()
            .map_request(move |mut request: Request<Incoming>| {
                request
                    .extensions_mut()
                    .insert(ConnectInfo::<SocketAddr>(peer));
                request.map(axum::body::Body::new)
            });
        let connection = hyper::server::conn::http1::Builder::new()
            .timer(TokioTimer::new())
            .header_read_timeout(header_read_timeout)
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(service));
        let connection = graceful.watch(connection);
        tokio::spawn(async move {
            if let Err(error) = connection.await {
                // An idle connection closed by the header timeout is routine.
                if error.is_timeout() {
                    tracing::trace!("an idle HTTP connection timed out");
                } else {
                    tracing::debug!(error = %error, "an HTTP connection ended with an error");
                }
            }
        });
    }
    drop(listener);
    graceful.shutdown().await;
    Ok(())
}

/// Errors about one connection that went away before it was accepted.
fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

#[cfg(test)]
mod tests {
    use std::net::SocketAddr;
    use std::time::Duration;

    use axum::Router;
    use axum::extract::ConnectInfo;
    use axum::routing::get;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::oneshot;
    use tokio::task::JoinHandle;

    use super::serve_http;

    async fn peer(ConnectInfo(addr): ConnectInfo<SocketAddr>) -> String {
        addr.ip().to_string()
    }

    /// Serves a one-route router on a loopback port with `header_timeout`. Returns the
    /// address, the shutdown sender and the serve task.
    async fn start(
        header_timeout: Duration,
    ) -> (
        SocketAddr,
        oneshot::Sender<()>,
        JoinHandle<std::io::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback");
        let addr = listener.local_addr().expect("local address");
        let app = Router::new().route("/", get(peer));
        let (tx, rx) = oneshot::channel::<()>();
        let task = tokio::spawn(serve_http(listener, app, header_timeout, async move {
            let _ = rx.await;
        }));
        (addr, tx, task)
    }

    #[tokio::test]
    async fn a_client_that_never_finishes_its_headers_is_disconnected() {
        let (addr, shutdown, task) = start(Duration::from_millis(200)).await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n")
            .await
            .expect("write the partial request");
        let mut buf = Vec::new();
        // EOF or a reset both mean the server closed the connection; only a timeout fails.
        let closed =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf)).await;
        assert!(closed.is_ok(), "the connection stayed open");
        let _ = shutdown.send(());
        assert!(matches!(task.await, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn a_complete_request_is_served_with_the_peer_address() {
        let (addr, shutdown, task) = start(Duration::from_secs(30)).await;
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .expect("write the request");
        let mut response = Vec::new();
        tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response))
            .await
            .expect("the response arrived in time")
            .expect("read the response");
        let text = String::from_utf8_lossy(&response);
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");
        assert!(text.contains("127.0.0.1"), "{text}");
        let _ = shutdown.send(());
        assert!(matches!(task.await, Ok(Ok(()))));
    }

    #[tokio::test]
    async fn shutdown_stops_accepting() {
        let (addr, shutdown, task) = start(Duration::from_secs(30)).await;
        let _ = shutdown.send(());
        assert!(matches!(task.await, Ok(Ok(()))));
        assert!(TcpStream::connect(addr).await.is_err());
    }
}
