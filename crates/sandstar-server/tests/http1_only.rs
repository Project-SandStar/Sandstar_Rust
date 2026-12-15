//! The REST listener speaks HTTP/1.1 only (R-72, S-98).
//!
//! `rest::http1::serve` replaces `axum::serve` on the plain REST port so the
//! HTTP/2 parser is not reachable by unauthenticated clients. WebSocket
//! upgrades must keep working. The last test pins down why the change was
//! needed: `axum::serve` on the same app does answer the HTTP/2 preface.

use std::time::Duration;

use sandstar_server::auth::AuthStore;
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
