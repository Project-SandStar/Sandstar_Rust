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
//! There are no body or response timeouts.
//!
//! # Shutdown
//!
//! A listener started with [`spawn`] can be stopped (S-144). [`Server::stop`]
//! ends the accept loop, so the port is closed to new connections, and asks
//! every open connection to finish: one that is between requests, or has
//! not sent anything yet, is closed at once; one with a request in flight
//! sends its response and is closed after it (the response says
//! `Connection: close` if its head had not been written yet).
//! [`Stopping::ended`] waits for that, for a bounded time
//! ([`DRAIN_WAIT`] at process shutdown).
//!
//! A connection that was upgraded (WebSocket) is no longer hyper's. Its
//! session is told to stop through [`super::ws_sessions`]: the listener
//! puts a `WsSessions` into the extensions of every request, the session
//! closes with a close frame (1001), and [`Stopping::ended`] waits for the
//! sessions in the same bounded time (S-149).
//!
//! hyper is asked to finish a connection only while none of its bytes are
//! waiting for the socket ([`WriteWatch`]). `graceful_shutdown` on a
//! connection whose last response is encoded but not yet written closes
//! the socket without writing the rest (hyper 1.8.1: `Dispatcher::
//! disable_keep_alive` calls `close()` when the write side is `Closed`,
//! and the shutdown that follows does not wait for the flush). That is the
//! state of a response to a `Connection: close` request while the client
//! is still reading it.
//!
//! Not covered:
//! - a WebSocket session whose handler does not take the `WsSessions`
//!   extension (`/roxwarp`) is not counted and is cut when the process
//!   exits;
//! - a handler that does not return, a client that does not read its
//!   response, and a client that has sent part of the head of its first
//!   request keep their connection open until the wait runs out;
//! - a client that sends its next request without waiting for the answer
//!   to the one before (pipelining) can have that request run during the
//!   wait, as it could before there was a wait.
//!
//! [`serve`] is the same listener without a way to stop it.

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::{Extension, Router};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::ws_sessions::{self, WsSessionsStop};

/// How long a client may take to send the complete head of a request.
///
/// hyper's own default is the same 30 s, but it only takes effect when the
/// builder is given a timer; without one there is no limit at all.
pub const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(30);

/// How long process shutdown waits for the open connections to finish and
/// for the WebSocket sessions to close.
///
/// Shorter than the wait for the last SOX save (`sox::LAST_SAVE_WAIT`), with
/// which it runs at the same time, so with `--sox` it adds nothing to the
/// time a stop takes.
pub const DRAIN_WAIT: Duration = Duration::from_secs(2);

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
    // The sender lives as long as this future, and nothing is ever sent:
    // this listener is never asked to stop.
    let (_never_stopped, stop) = watch::channel(false);
    accept_loop(listener, app, header_read_timeout, stop).await;
}

/// A listener that can be stopped. See the module documentation.
#[derive(Debug)]
pub struct Server {
    stop: watch::Sender<bool>,
    ws: WsSessionsStop,
}

/// Start serving `app` on `listener` on a task of its own.
pub fn spawn(listener: TcpListener, app: Router) -> Server {
    let (stop, stopped) = watch::channel(false);
    // Every request carries the sessions' side, so a WebSocket handler can
    // have its session told when this listener stops (S-149). The layer
    // only adds a request extension; it goes on after the caller's own
    // layers and changes nothing for a handler that does not take it.
    let (ws, sessions) = ws_sessions::channel();
    let app = app.layer(Extension(sessions));
    tokio::spawn(accept_loop(listener, app, HEADER_READ_TIMEOUT, stopped));
    Server { stop, ws }
}

impl Server {
    /// Stop accepting connections, ask the open ones to finish and tell
    /// the WebSocket sessions to close.
    ///
    /// Does not wait: [`Stopping::ended`] does.
    pub fn stop(self) -> Stopping {
        // One receiver belongs to the accept loop, one to each connection
        // that hyper still drives.
        let open = self.stop.receiver_count().saturating_sub(1);
        self.stop.send_replace(true);
        let ws_open = self.ws.stop();
        Stopping {
            stop: self.stop,
            open,
            ws: self.ws,
            ws_open,
        }
    }
}

/// A listener that was told to stop.
#[derive(Debug)]
pub struct Stopping {
    stop: watch::Sender<bool>,
    /// Connections open when the stop was asked for.
    open: usize,
    ws: WsSessionsStop,
    /// WebSocket sessions open when the stop was asked for.
    ws_open: usize,
}

impl Stopping {
    /// Wait until every connection and every WebSocket session is closed,
    /// at most `wait` for both together, and log the outcome of each.
    /// `false` if some were still open when the wait ran out.
    pub async fn ended(self, wait: Duration) -> bool {
        let started = Instant::now();
        // The time spent in this wait, not the time since `stop`: the
        // caller may have done other work in between.
        let waited_ms = || u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let deadline = tokio::time::Instant::now() + wait;
        // `closed` resolves when the accept loop and every connection task
        // have dropped their receiver.
        let ended = tokio::time::timeout_at(deadline, self.stop.closed())
            .await
            .is_ok();
        let waited_ms = (ended, waited_ms());
        // The sessions after the connections, against the same deadline: a
        // connection that is still open can become a session, and a session
        // is counted before its connection stops being one. Looked at the
        // other way round, or at the same time, a session opened during
        // the wait would be missed. The sessions close meanwhile.
        let ws_ended = tokio::time::timeout_at(deadline, self.ws.all_closed())
            .await
            .is_ok();
        let ws_waited_ms = started.elapsed().as_millis();
        let ws_waited_ms = u64::try_from(ws_waited_ms).unwrap_or(u64::MAX);
        if ws_ended {
            tracing::info!(
                open = self.ws_open,
                waited_ms = ws_waited_ms,
                "REST: WebSocket sessions closed at shutdown"
            );
        } else {
            tracing::warn!(
                open = self.ws_open,
                still_open = self.ws.open_now(),
                waited_ms = ws_waited_ms,
                "REST: WebSocket sessions still open at shutdown; not waiting for them"
            );
        }
        let (ended, waited_ms) = waited_ms;
        if ended {
            tracing::info!(
                open = self.open,
                waited_ms,
                "REST: connections closed at shutdown"
            );
        } else {
            tracing::warn!(
                open = self.open,
                still_open = self.stop.receiver_count(),
                waited_ms,
                "REST: connections still open at shutdown; not waiting for them"
            );
        }
        ended && ws_ended
    }
}

/// Resolves when the listener is told to stop. If nobody can tell it any
/// more (the [`Server`] was dropped without `stop`), it never resolves: the
/// listener then serves for the life of the process, as [`serve`] does.
async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    if stop.wait_for(|stopped| *stopped).await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn accept_loop(
    listener: TcpListener,
    app: Router,
    header_read_timeout: Duration,
    mut stop: watch::Receiver<bool>,
) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            // Returning drops the listener: the port stops accepting.
            () = stop_requested(&mut stop) => return,
        };
        let stream = match accepted {
            Ok((stream, _peer)) => stream,
            Err(e) => {
                tokio::select! {
                    () = handle_accept_error(e) => continue,
                    () = stop_requested(&mut stop) => return,
                }
            }
        };
        let service = TowerToHyperService::new(app.clone());
        // A clone has seen what this receiver has seen, so a connection
        // accepted just before the stop still learns of it.
        let mut stop = stop.clone();
        tokio::spawn(async move {
            // Both calls are needed: hyper panics in `serve_connection`
            // when a header read timeout is configured on a builder that
            // has no timer.
            let write_blocked = Arc::new(AtomicBool::new(false));
            let io = WriteWatch {
                stream,
                blocked: Arc::clone(&write_blocked),
            };
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(header_read_timeout)
                .serve_connection(TokioIo::new(io), service)
                .with_upgrades();
            tokio::pin!(conn);
            let stop_asked = stop_requested(&mut stop);
            tokio::pin!(stop_asked);
            let mut stop_seen = false;
            let mut asked_to_finish = false;
            let result = std::future::poll_fn(|cx| loop {
                // The connection first: it writes what it can.
                if let Poll::Ready(result) = conn.as_mut().poll(cx) {
                    return Poll::Ready(result);
                }
                if asked_to_finish {
                    return Poll::Pending;
                }
                if !stop_seen {
                    if stop_asked.as_mut().poll(cx).is_pending() {
                        return Poll::Pending;
                    }
                    stop_seen = true;
                }
                // Bytes of a response are waiting for the socket: asking
                // now could drop them (module documentation). The socket
                // wakes this task when it takes more, and this is looked
                // at again.
                if write_blocked.load(Ordering::Relaxed) {
                    return Poll::Pending;
                }
                // Closes the connection if no request is in flight;
                // otherwise the response still goes out and the connection
                // closes after it. hyper does not wake the task for this,
                // so the loop polls the connection once more.
                conn.as_mut().graceful_shutdown();
                asked_to_finish = true;
            })
            .await;
            if let Err(e) = result {
                // A client that hangs up, takes too long to send its
                // headers, or sends something that is not HTTP/1 (the
                // HTTP/2 preface included), ends up here.
                tracing::trace!(error = %e, "REST connection closed with an error");
            }
            // `stop` is dropped here: this connection no longer counts as
            // open. After an upgrade (WebSocket) that happens as soon as the
            // socket is handed over.
        });
    }
}

/// The socket of one connection, noting whether hyper's last write to it
/// was taken or has to wait.
///
/// hyper flushes at the end of every poll of the connection (`poll_loop`:
/// read, write, flush), and its flush writes until its buffer is empty or
/// the socket says `Pending`. So between two polls "the last write was
/// `Pending`" means "bytes are waiting", and anything else means that
/// hyper's buffer is empty.
struct WriteWatch {
    stream: TcpStream,
    blocked: Arc<AtomicBool>,
}

impl WriteWatch {
    fn note<T>(&self, written: Poll<T>) -> Poll<T> {
        self.blocked.store(written.is_pending(), Ordering::Relaxed);
        written
    }
}

impl AsyncRead for WriteWatch {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for WriteWatch {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.note(written)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let written = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.note(written)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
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
