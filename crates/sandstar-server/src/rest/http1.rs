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
//! Apart from refusing HTTP/2 this behaves like `axum::serve(listener, app)`
//! as it was called before: no graceful shutdown, no connection timeouts.

use std::io;
use std::time::Duration;

use axum::Router;
use hyper_util::rt::TokioIo;
use hyper_util::service::TowerToHyperService;
use tokio::net::TcpListener;

/// Accept connections on `listener` forever and serve `app` over HTTP/1.1.
///
/// Returns only if the listener itself can no longer be used; an error on
/// one connection ends that connection only.
pub async fn serve(listener: TcpListener, app: Router) {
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
            let conn = hyper::server::conn::http1::Builder::new()
                .serve_connection(TokioIo::new(stream), service)
                .with_upgrades();
            if let Err(e) = conn.await {
                // A client that hangs up, or sends something that is not
                // HTTP/1 (the HTTP/2 preface included), ends up here.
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
