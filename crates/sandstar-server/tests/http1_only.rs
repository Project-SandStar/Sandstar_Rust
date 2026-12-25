//! The REST listener speaks HTTP/1.1 only (R-72, S-98).
//!
//! `rest::http1::serve` replaces `axum::serve` on the plain REST port so the
//! HTTP/2 parser is not reachable by unauthenticated clients. WebSocket
//! upgrades must keep working. The last test pins down why the change was
//! needed: `axum::serve` on the same app does answer the HTTP/2 preface.

use std::time::Duration;

use sandstar_server::auth::AuthStore;
use sandstar_server::rest::ws_sessions::CLOSE_WAIT;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[allow(dead_code)]
mod common;

/// The client preface plus an empty SETTINGS frame (RFC 9113 §3.4).
const H2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00";

async fn serve_http1() -> (String, tokio::task::JoinHandle<()>) {
    let (app, task) = common::full_app(AuthStore::new(), false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(sandstar_server::rest::http1::serve(listener, app));
    (addr.to_string(), task)
}

/// Send `request` and read until the server closes or goes quiet.
async fn exchange(host: &str, request: &[u8]) -> Vec<u8> {
    let mut stream = TcpStream::connect(host).await.unwrap();
    stream.write_all(request).await.unwrap();
    let mut reply = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => reply.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    reply
}

/// A server SETTINGS frame: 3-byte length, type 0x04, flags, stream 0.
fn starts_with_h2_settings(reply: &[u8]) -> bool {
    reply.len() >= 9 && reply[3] == 0x04 && reply[5..9] == [0, 0, 0, 0]
}

#[tokio::test]
async fn an_http1_request_is_answered() {
    let (host, _t) = serve_http1().await;
    let reply = exchange(
        &host,
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    let text = String::from_utf8_lossy(&reply);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
}

#[tokio::test]
async fn keep_alive_serves_two_requests_on_one_connection() {
    let (host, _t) = serve_http1().await;
    let two = b"GET /health HTTP/1.1\r\nHost: x\r\n\r\nGET /api/about HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n";
    let reply = exchange(&host, two).await;
    let text = String::from_utf8_lossy(&reply);
    assert_eq!(text.matches("HTTP/1.1 200").count(), 2, "{text}");
}

#[tokio::test]
async fn a_websocket_upgrade_still_works() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    // A 101 alone proves nothing: axum sends it before hyper hands the
    // socket over, so the test also needs an answer over the upgraded stream.
    let (host, _t) = serve_http1().await;
    for path in ["/api/ws", "/live", "/api/rows"] {
        let (mut ws, resp) = tokio_tungstenite::connect_async(format!("ws://{host}{path}"))
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        assert_eq!(resp.status().as_u16(), 101, "{path}");
        ws.send(Message::Ping(b"s98".to_vec().into()))
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut ponged = false;
        while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(5), ws.next()).await
        {
            if let Message::Pong(data) = msg {
                assert_eq!(&data[..], b"s98", "{path}");
                ponged = true;
                break;
            }
        }
        assert!(ponged, "{path}: no pong over the upgraded connection");
        let _ = ws.close(None).await;
    }
}

#[tokio::test]
async fn the_http2_preface_is_not_answered_with_http2() {
    let (host, _t) = serve_http1().await;
    let reply = exchange(&host, H2_PREFACE).await;
    assert!(
        !starts_with_h2_settings(&reply),
        "the server answered with an HTTP/2 SETTINGS frame: {reply:?}"
    );
    // hyper's HTTP/1 parser rejects the preface as a bad request.
    assert!(
        reply.is_empty() || reply.starts_with(b"HTTP/1.1 400"),
        "{reply:?}"
    );
    // Still serving afterwards.
    let again = exchange(
        &host,
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(String::from_utf8_lossy(&again).starts_with("HTTP/1.1 200"));
}

#[tokio::test]
async fn an_h2c_upgrade_header_does_not_switch_protocols() {
    let (host, _t) = serve_http1().await;
    let reply = exchange(
        &host,
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: Upgrade, HTTP2-Settings\r\nUpgrade: h2c\r\nHTTP2-Settings: AAMAAABkAAQAAP__\r\n\r\n",
    )
    .await;
    let text = String::from_utf8_lossy(&reply);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert!(!starts_with_h2_settings(&reply), "{reply:?}");
}

#[tokio::test]
async fn broken_and_half_sent_requests_do_not_stop_the_listener() {
    let (host, _t) = serve_http1().await;
    for junk in [
        &b""[..],
        b"\x00",
        b"GET",
        b"GET /health HTTP/1.1\r\nHost",
        b"\xff\xfe\x00 / HTTP/1.1\r\n\r\n",
        b"POST /api/auth HTTP/1.1\r\nHost: x\r\nContent-Length: -5\r\n\r\n",
        b"GET /health HTTP/9.9\r\n\r\n",
    ] {
        let _ = exchange(&host, junk).await;
    }
    let reply = exchange(
        &host,
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 200"));
}

#[tokio::test]
async fn axum_serve_on_the_same_app_does_answer_the_http2_preface() {
    // Why `rest::http1::serve` exists. If this starts failing, HTTP/2 is no
    // longer compiled in and the custom listener can be reconsidered.
    let (app, _t) = common::full_app(AuthStore::new(), false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let reply = exchange(&host, H2_PREFACE).await;
    assert!(starts_with_h2_settings(&reply), "{reply:?}");
}

// ── Header read timeout (R-72, S-118) ───────────────────────

const SHORT: Duration = Duration::from_millis(400);

async fn serve_http1_with(timeout: Duration) -> (String, tokio::task::JoinHandle<()>) {
    let (app, task) = common::full_app(AuthStore::new(), false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(sandstar_server::rest::http1::serve_with_header_timeout(
        listener, app, timeout,
    ));
    (addr.to_string(), task)
}

/// Read until the server closes the connection. `None` when it is still
/// open after `wait`.
async fn read_until_closed(stream: &mut TcpStream, wait: Duration) -> Option<Vec<u8>> {
    let mut got = Vec::new();
    let mut buf = [0u8; 4096];
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, stream.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) => return Some(got),
            Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
            Err(_) => return None,
        }
    }
}

#[tokio::test]
async fn a_request_whose_headers_never_finish_is_closed_after_the_timeout() {
    let (host, _t) = serve_http1_with(SHORT).await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    // No blank line: the head of the request is never complete.
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n")
        .await
        .unwrap();
    let started = tokio::time::Instant::now();
    let got = read_until_closed(&mut stream, Duration::from_secs(5))
        .await
        .expect("the connection was still open 5 s later");
    assert!(started.elapsed() >= SHORT, "closed before the timeout");
    // hyper 1.8 closes without an answer; a 408 would be fine too.
    let text = String::from_utf8_lossy(&got);
    assert!(
        text.is_empty() || text.starts_with("HTTP/1.1 408"),
        "{text}"
    );
}

#[tokio::test]
async fn a_connection_that_sends_nothing_is_closed_after_the_timeout() {
    let (host, _t) = serve_http1_with(SHORT).await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    let got = read_until_closed(&mut stream, Duration::from_secs(5)).await;
    assert_eq!(got, Some(Vec::new()), "open, or answered without a request");
}

#[tokio::test]
async fn a_request_sent_in_time_is_answered_and_the_idle_connection_is_then_closed() {
    // The timeout also bounds the wait for the next request on a keep-alive
    // connection, so an idle connection is closed after it. Pinned here
    // because clients see it: they reconnect for the next request.
    let (host, _t) = serve_http1_with(SHORT).await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream
        .write_all(b"GET /health HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let got = read_until_closed(&mut stream, Duration::from_secs(5))
        .await
        .expect("the idle keep-alive connection was still open 5 s later");
    let text = String::from_utf8_lossy(&got);
    assert!(text.starts_with("HTTP/1.1 200"), "{text}");
    assert_eq!(text.matches("HTTP/1.1 ").count(), 1, "{text}");
}

#[tokio::test]
async fn headers_sent_in_small_pieces_are_still_closed_at_the_deadline() {
    // The limit is for the whole head, not per byte: trickling does not
    // extend it.
    let (host, _t) = serve_http1_with(SHORT).await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream.write_all(b"GET /health HTTP/1.1\r\n").await.unwrap();
    let mut closed = false;
    for i in 0..20 {
        tokio::time::sleep(Duration::from_millis(150)).await;
        let line = format!("X-Slow-{i}: 1\r\n");
        if stream.write_all(line.as_bytes()).await.is_err() {
            closed = true;
            break;
        }
    }
    let got = read_until_closed(&mut stream, Duration::from_secs(5)).await;
    assert!(
        closed || got.is_some(),
        "a trickled head kept the connection open past the deadline"
    );
    let text = String::from_utf8_lossy(got.as_deref().unwrap_or_default()).to_string();
    assert!(!text.starts_with("HTTP/1.1 200"), "{text}");
}

#[tokio::test]
async fn a_body_that_arrives_after_the_timeout_is_still_accepted() {
    // The timer stops when the head is complete, so a slow upload is not
    // cut off by it.
    let (host, _t) = serve_http1_with(SHORT).await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    let body = b"{}";
    let head = format!(
        "POST /api/pointWrite HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    tokio::time::sleep(SHORT * 3).await;
    stream
        .write_all(body)
        .await
        .expect("the connection was closed while the body was awaited");
    let got = read_until_closed(&mut stream, Duration::from_secs(5))
        .await
        .expect("no close after the answer");
    let text = String::from_utf8_lossy(&got);
    // Any HTTP answer will do (this body is not a valid write): what matters
    // is that the request was read to the end and answered.
    assert!(text.starts_with("HTTP/1.1 "), "{text}");
}

#[tokio::test]
async fn an_upgraded_websocket_outlives_the_header_timeout() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let (host, _t) = serve_http1_with(SHORT).await;
    for path in ["/api/ws", "/live", "/api/rows"] {
        let (mut ws, _resp) = tokio_tungstenite::connect_async(format!("ws://{host}{path}"))
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        // Silent for several timeouts, then the connection must still work.
        tokio::time::sleep(SHORT * 4).await;
        ws.send(Message::Ping(b"s118".to_vec().into()))
            .await
            .unwrap_or_else(|e| panic!("{path}: {e}"));
        let mut ponged = false;
        while let Ok(Some(Ok(msg))) = tokio::time::timeout(Duration::from_secs(5), ws.next()).await
        {
            if let Message::Pong(data) = msg {
                assert_eq!(&data[..], b"s118", "{path}");
                ponged = true;
                break;
            }
        }
        assert!(
            ponged,
            "{path}: no pong after the header timeout had passed"
        );
        let _ = ws.close(None).await;
    }
}

#[tokio::test]
async fn the_production_timeout_is_thirty_seconds_and_serve_starts_with_it() {
    // hyper panics when a header read timeout is set on a builder without a
    // timer, and a panic aborts the release binary. `serve` (the production
    // entry point) must therefore accept a connection and answer.
    assert_eq!(
        sandstar_server::rest::http1::HEADER_READ_TIMEOUT,
        Duration::from_secs(30)
    );
    let (host, _t) = serve_http1().await;
    let reply = exchange(
        &host,
        b"GET /health HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 200"));
}

// ── Stopping the listener (S-144) ───────────────────────────

/// Size of the `/big` body: more than the socket buffers of a loopback
/// connection hold, so a client that does not read keeps the server writing.
const BIG: usize = 16 * 1024 * 1024;

/// `count` pieces of `size` bytes, with the length announced.
///
/// How much of a response is still in hyper when the client does not read
/// depends on the platform: Windows takes a write of any size into the
/// socket at once (two of them, measured), Linux takes part of it. One
/// body in one piece (`/big`) ends up encoded and unwritten on Linux; a
/// body in several pieces does on Windows, where the last piece waits.
async fn in_pieces(
    axum::extract::Path((count, size)): axum::extract::Path<(usize, usize)>,
) -> axum::response::Response {
    use axum::body::{Body, Bytes};
    let pieces =
        (0..count).map(move |_| Ok::<_, std::convert::Infallible>(Bytes::from(vec![b'x'; size])));
    axum::response::Response::builder()
        .header("content-length", count * size)
        .body(Body::from_stream(futures_util::stream::iter(pieces)))
        .unwrap()
}

/// Bodies that do not fit into the socket: (path, length).
const BIG_BODIES: [(&str, usize); 4] = [
    ("/big", BIG),
    ("/pieces/3/4194304", 3 * 4_194_304),
    ("/pieces/4/4194304", 4 * 4_194_304),
    ("/pieces/14/65536", 14 * 65_536),
];

/// A small app: `/slow` answers after 300 ms, `/never` does not answer,
/// `/big` and `/pieces/{count}/{size}` answer with a big body.
fn stop_test_app() -> axum::Router {
    use axum::routing::get;
    axum::Router::new()
        .route("/quick", get(|| async { "quick" }))
        .route("/big", get(|| async { vec![b'x'; BIG] }))
        .route("/pieces/{count}/{size}", get(in_pieces))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "slow answer"
            }),
        )
        .route(
            "/never",
            get(|| async {
                std::future::pending::<()>().await;
                "unreachable"
            }),
        )
}

async fn spawn_stoppable() -> (String, sandstar_server::rest::http1::Server) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let server = sandstar_server::rest::http1::spawn(listener, stop_test_app());
    (host, server)
}

/// Long enough for the server task to have read what was just sent.
async fn let_the_server_run() {
    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[tokio::test]
async fn a_request_in_flight_at_the_stop_still_gets_its_whole_response() {
    let (host, server) = spawn_stoppable().await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    // No `Connection: close`: the client would keep the connection.
    stream
        .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let_the_server_run().await;

    let started = tokio::time::Instant::now();
    let stopping = server.stop();
    assert!(stopping.ended(Duration::from_secs(5)).await, "not drained");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "waited {:?} for a 300 ms handler",
        started.elapsed()
    );

    let got = read_until_closed(&mut stream, Duration::from_secs(2))
        .await
        .expect("the server kept the connection after the last response");
    let text = String::from_utf8_lossy(&got).to_ascii_lowercase();
    assert!(text.starts_with("http/1.1 200"), "{text}");
    assert!(text.ends_with("slow answer"), "{text}");
    assert!(text.contains("connection: close"), "{text}");
}

#[tokio::test]
async fn a_stopped_listener_takes_no_new_connection() {
    let (host, server) = spawn_stoppable().await;
    // It does serve before the stop.
    let reply = exchange(
        &host,
        b"GET /quick HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 200"));

    assert!(server.stop().ended(Duration::from_secs(5)).await);

    // Refused, or (on Windows) no answer within the wait: not connected.
    let connected = tokio::time::timeout(Duration::from_secs(4), TcpStream::connect(&host)).await;
    assert!(
        !matches!(connected, Ok(Ok(_))),
        "the port still accepts connections"
    );
}

#[tokio::test]
async fn idle_and_unused_connections_are_closed_at_once() {
    let (host, server) = spawn_stoppable().await;

    // One connection between two requests (keep-alive) ...
    let mut idle = TcpStream::connect(&host).await.unwrap();
    idle.write_all(b"GET /quick HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    // Read the whole answer, so that nothing of it is left for later.
    let mut answer = Vec::new();
    let mut buf = [0u8; 1024];
    while !answer.ends_with(b"quick") {
        let n = idle.read(&mut buf).await.unwrap();
        assert!(n > 0, "closed before the answer was complete");
        answer.extend_from_slice(&buf[..n]);
    }
    assert!(String::from_utf8_lossy(&answer).starts_with("HTTP/1.1 200"));
    // ... and one that has not sent anything.
    let mut unused = TcpStream::connect(&host).await.unwrap();
    let_the_server_run().await;

    let started = tokio::time::Instant::now();
    assert!(server.stop().ended(Duration::from_secs(5)).await);
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "idle connections held the stop for {:?}",
        started.elapsed()
    );

    for stream in [&mut idle, &mut unused] {
        let got = read_until_closed(stream, Duration::from_secs(2))
            .await
            .expect("still open after the stop");
        assert!(got.is_empty(), "{:?}", String::from_utf8_lossy(&got));
    }
}

/// Send `request` for a big body, let the server fill the socket, stop it,
/// and only then read. Returns the length of the body that arrived.
async fn big_body_read_after_the_stop(request: &str, length: usize) -> usize {
    let request = request.as_bytes();
    let (host, server) = spawn_stoppable().await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream.write_all(request).await.unwrap();
    // The handler has answered; the server is waiting for the client to read.
    tokio::time::sleep(Duration::from_millis(300)).await;

    let stopping = server.stop();
    let (drained, got) = tokio::join!(stopping.ended(Duration::from_secs(20)), async {
        // After the stop was asked for.
        tokio::time::sleep(Duration::from_millis(200)).await;
        read_until_closed(&mut stream, Duration::from_secs(20)).await
    });
    assert!(drained, "not drained although the client read everything");
    let got = got.expect("the connection was still open 20 s later");
    let head_end = got
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("no end of the response head");
    let head = String::from_utf8_lossy(&got[..head_end]).to_ascii_lowercase();
    assert!(head.starts_with("http/1.1 200"), "{head}");
    assert!(
        head.contains(&format!("content-length: {length}")),
        "{head}"
    );
    got.len() - head_end - 4
}

#[tokio::test]
async fn a_response_still_being_written_at_the_stop_arrives_whole() {
    // The connection would close after this response anyway, and its bytes
    // are waiting for the client: hyper must not be asked to finish it now.
    for (path, length) in BIG_BODIES {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
        let body = big_body_read_after_the_stop(&request, length).await;
        assert_eq!(body, length, "{path}: the response was cut");
    }
}

#[tokio::test]
async fn a_keep_alive_response_still_being_written_at_the_stop_arrives_whole() {
    for (path, length) in BIG_BODIES {
        let request = format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n");
        let body = big_body_read_after_the_stop(&request, length).await;
        assert_eq!(body, length, "{path}: the response was cut");
    }
}

#[tokio::test]
async fn a_client_that_does_not_read_its_response_does_not_hold_the_stop_past_the_wait() {
    let (host, server) = spawn_stoppable().await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream
        .write_all(b"GET /pieces/4/4194304 HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let wait = Duration::from_millis(300);
    let started = tokio::time::Instant::now();
    assert!(!server.stop().ended(wait).await, "reported as drained");
    let waited = started.elapsed();
    assert!(
        waited >= wait && waited < wait + Duration::from_secs(1),
        "waited {waited:?}"
    );
    drop(stream);
}

#[tokio::test]
async fn a_handler_that_never_returns_does_not_hold_the_stop_past_the_wait() {
    let (host, server) = spawn_stoppable().await;
    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream
        .write_all(b"GET /never HTTP/1.1\r\nHost: x\r\n\r\n")
        .await
        .unwrap();
    let_the_server_run().await;

    let wait = Duration::from_millis(300);
    let started = tokio::time::Instant::now();
    assert!(
        !server.stop().ended(wait).await,
        "reported as drained with a request still running"
    );
    let waited = started.elapsed();
    assert!(
        waited >= wait && waited < wait + Duration::from_secs(1),
        "waited {waited:?}"
    );
}

#[tokio::test]
async fn an_upgraded_connection_does_not_hold_the_stop_for_the_whole_bound() {
    // An upgraded connection is a WebSocket session: it is sent a close
    // frame and waited for (S-149). This client never answers it, so the
    // session gives up after `ws_sessions::CLOSE_WAIT`; the stop must not
    // wait for the whole bound.
    let (app, _t) = common::full_app(AuthStore::new(), false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let host = listener.local_addr().unwrap().to_string();
    let server = sandstar_server::rest::http1::spawn(listener, app);

    let mut stream = TcpStream::connect(&host).await.unwrap();
    stream
        .write_all(
            b"GET /api/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
              Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();
    let mut buf = [0u8; 1024];
    let n = stream.read(&mut buf).await.unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 101"),
        "{}",
        String::from_utf8_lossy(&buf[..n])
    );
    let_the_server_run().await;

    let started = tokio::time::Instant::now();
    assert!(server.stop().ended(Duration::from_secs(5)).await);
    assert!(
        started.elapsed() < CLOSE_WAIT + Duration::from_secs(1),
        "the upgraded connection held the stop for {:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn a_server_dropped_without_stop_keeps_serving() {
    let (host, server) = spawn_stoppable().await;
    drop(server);
    let_the_server_run().await;
    let reply = exchange(
        &host,
        b"GET /quick HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert!(String::from_utf8_lossy(&reply).starts_with("HTTP/1.1 200"));
}
