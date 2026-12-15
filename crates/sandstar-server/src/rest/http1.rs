//! HTTP/1.1-only listener for the REST port (R-72, S-98).
//!
//! `axum::serve` accepts HTTP/2 on a plain socket whenever the `http2`
//! feature of `hyper-util` is on, and `axum-server` (used for the TLS and
//! cluster listeners) turns it on for the whole build. Nothing that talks to
//! this port needs HTTP/2: browsers never use it without TLS, and SkySpark
//! and the editor speak HTTP/1.1. Serving HTTP/1.1 only keeps the HTTP/2
//! parser away from unauthenticated clients.
//!
//! `hyper-util`'s `http1_only()` does nothing on a connection that allows
//! upgrades, and the WebSocket endpoints need upgrades, so this module
//! drives hyper's HTTP/1 connection directly.
//!
//! A client has [`HEADER_READ_TIMEOUT`] to send the head of each request;
//! after that the connection is closed, so a client that never finishes its
//! headers cannot hold a socket open for ever (R-72, S-118). The limit
//! covers the request head only: it does not run while a body is read, a
//! handler works or a response is written, and it does not apply to a
//! connection once it is upgraded (WebSocket). A slow body, a client that
//! does not read its response and the number of connections are not limited.
//!
//! Apart from that and from refusing HTTP/2 this behaves like
//! `axum::serve(listener, app)` as it was called before: no graceful
//! shutdown, no body or response timeouts.

use std::io;
use std::time::Duration;

use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;

/// How long a client may take to send the complete head of a request.
///
/// hyper's own default is the same 30 s, but it only takes effect when the
/// builder is given a timer; without one there is no limit at all.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// Accept connections on `listener` forever and serve `app` over HTTP/1.1.
///
/// Returns only if the listener itself can no longer be used; an error on
/// one connection ends that connection only.
pub async fn serve(listener: TcpListener, app: Router) {
    serve_with_header_timeout(listener, app, HEADER_READ_TIMEOUT).await;
}

/// [`serve`] with a caller-chosen header read timeout (tests use a short one).
pub async fn serve_with_header_timeout(
    listener: TcpListener,
    app: Router,
    header_read_timeout: Duration,
) {
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _peer)) => stream,
            Err(e) => {
                handle_accept_error(e).await;
                continue;
            }
        };
        let service = TowerToHyperService::new(app.clone());
        tokio::spawn(async move {
            // Both calls are needed: hyper panics in `serve_connection`
            // when a header read timeout is configured on a builder that
            // has no timer.
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout)
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            if let Err(e) = conn.await {
                // A client that hangs up, takes too long to send its
                // headers, or sends something that is not HTTP/1 (the
                // HTTP/2 preface included), ends up here.
                tracing::trace!(error = %e, "REST connection closed with an error");
            }
        });
    }
}

/// Same policy as `axum::serve`: an error that belongs to the connection
/// being accepted is skipped; anything else (typically "too many open
/// files") is logged and the loop backs off so it does not spin.
async fn handle_accept_error(e: io::Error) {
    if matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    ) {
        return;
    }
    tracing::error!(error = %e, "REST listener: accept failed");
    tokio::time::sleep(Duration::from_secs(1)).await;
}
