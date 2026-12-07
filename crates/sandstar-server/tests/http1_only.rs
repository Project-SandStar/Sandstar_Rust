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
