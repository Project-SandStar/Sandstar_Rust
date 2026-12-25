//! WebSocket sessions when the REST listener stops (S-149).
//!
//! A session used to be cut with the process, which a client sees as close
//! code 1006. A listener started with `rest::http1::spawn` now tells its
//! sessions to stop: each sends a close frame (1001, "server shutting
//! down") and `Stopping::ended` waits for them in its bounded time.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use sandstar_server::auth::AuthStore;
use sandstar_server::rest::http1::{self, Server, DRAIN_WAIT};
use sandstar_server::rest::live::{live_ws_handler, LiveState};
use sandstar_server::rest::ws_sessions::{CLOSE_REASON, CLOSE_WAIT};
use sandstar_server::rest::{EngineCmd, EngineHandle, WatchResponse};
use sandstar_server::sox::sox_handlers::{ComponentTree, ManifestDb};
use sandstar_server::sox::SharedComponentTree;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};

#[allow(dead_code)]
mod common;

type Client = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// How long a frame that has to come is waited for.
const WAIT: Duration = Duration::from_secs(3);

/// The whole application, as the server builds it, on a listener that can
/// be stopped.
async fn full_server() -> (SocketAddr, Server, tokio::task::JoinHandle<()>) {
    let (app, engine) = common::full_app(AuthStore::new(), false);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (addr, http1::spawn(listener, app), engine)
}

/// `/live` alone, with the tree it works on at hand.
fn live_app() -> (Router, SharedComponentTree) {
    let tree: SharedComponentTree = Arc::new(std::sync::RwLock::new(ComponentTree::new()));
    let state = LiveState {
        tree: Arc::clone(&tree),
        manifest_db: Arc::new(ManifestDb::new()),
        dyn_store: None,
    };
    let app = Router::new()
        .route("/live", get(live_ws_handler))
        .with_state(state);
    (app, tree)
}

async fn connect(addr: SocketAddr, path: &str) -> Client {
    let (client, _response) = connect_async(format!("ws://{addr}{path}"))
        .await
        .unwrap_or_else(|e| panic!("upgrade of {path}: {e}"));
    client
}

/// The code and the reason of the close frame the server sends; `None` if
/// the connection ends without one, or nothing comes in time.
async fn close_frame(client: &mut Client) -> Option<(u16, String)> {
    let deadline = tokio::time::Instant::now() + WAIT;
    loop {
        match tokio::time::timeout_at(deadline, client.next()).await {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                return Some((u16::from(frame.code), frame.reason.to_string()));
            }
            Ok(Some(Ok(_))) => {}
            _ => return None,
        }
    }
}

/// Reads until the connection has ended: the client's answer to the close
/// frame goes out while it reads.
async fn read_to_the_end(client: &mut Client) {
    let deadline = tokio::time::Instant::now() + WAIT;
    while let Ok(Some(Ok(_))) = tokio::time::timeout_at(deadline, client.next()).await {}
}

async fn is_closed_as_going_away(path: &str) {
    let (addr, server, _engine) = full_server().await;
    let mut client = connect(addr, path).await;

    let stopping = server.stop();

    assert_eq!(
        close_frame(&mut client).await,
        Some((1001, CLOSE_REASON.to_string())),
        "{path}"
    );
    read_to_the_end(&mut client).await;
    assert!(stopping.ended(DRAIN_WAIT).await, "{path}");
}

#[tokio::test]
async fn a_live_session_is_closed_as_going_away_when_the_listener_stops() {
    is_closed_as_going_away("/live").await;
}

#[tokio::test]
async fn a_rows_session_is_closed_as_going_away_when_the_listener_stops() {
    is_closed_as_going_away("/api/rows").await;
}

#[tokio::test]
async fn an_api_ws_session_is_closed_as_going_away_when_the_listener_stops() {
    is_closed_as_going_away("/api/ws").await;
}

#[tokio::test]
async fn every_open_session_is_closed_not_only_the_first() {
    let (addr, server, _engine) = full_server().await;
    let mut first = connect(addr, "/live").await;
    let mut second = connect(addr, "/api/rows").await;
    let mut third = connect(addr, "/api/ws").await;

    let stopping = server.stop();

    for client in [&mut first, &mut second, &mut third] {
        assert_eq!(
            close_frame(client).await,
            Some((1001, CLOSE_REASON.to_string()))
        );
        read_to_the_end(client).await;
    }
    assert!(stopping.ended(DRAIN_WAIT).await);
}

/// The only test in this file that sends a text message to `/live` or
/// `/api/rows`: it waits on the counter of messages read, which the two
/// endpoints share for the whole process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_being_worked_on_is_answered_before_the_close() {
    let (app, tree) = live_app();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = http1::spawn(listener, app);
    let mut client = connect(addr, "/live").await;

    // Another thread holds the tree, so the session stays in the handler
    // of the message that follows. That blocks a worker thread of the
    // runtime, and the runtime's timers can stand still with it: until the
    // tree is let go this test waits with the thread's own sleep.
    let (held, is_held) = std::sync::mpsc::channel::<()>();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _tree = tree.write().unwrap();
        held.send(()).unwrap();
        let _ = released.recv();
    });
    is_held.recv().unwrap();

    let read_before = sandstar_server::metrics::metrics()
        .rows_messages_in
        .load(Ordering::Relaxed);
    let subscribe = r#"{"msgType":"s","replyNum":7,"whatMask":15,"compIds":[]}"#;
    client.send(Message::Text(subscribe.into())).await.unwrap();
    let read_by = Instant::now() + WAIT;
    while sandstar_server::metrics::metrics()
        .rows_messages_in
        .load(Ordering::Relaxed)
        == read_before
    {
        assert!(
            Instant::now() < read_by,
            "the session did not read the message"
        );
        std::thread::sleep(Duration::from_millis(10));
    }

    // The stop comes while the handler waits for the tree.
    let stopping = server.stop();
    std::thread::sleep(Duration::from_millis(50));
    release.send(()).unwrap();
    holder.join().unwrap();

    let reply = match tokio::time::timeout(WAIT, client.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
        other => panic!("the reply was to come first, got {other:?}"),
    };
    let reply: serde_json::Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["replyNum"], 7, "{reply}");
    assert_eq!(
        close_frame(&mut client).await,
        Some((1001, CLOSE_REASON.to_string()))
    );
    read_to_the_end(&mut client).await;
    assert!(stopping.ended(DRAIN_WAIT).await);
}

#[tokio::test]
async fn a_client_that_does_not_answer_the_close_frame_is_waited_for_no_longer_than_the_close_wait()
{
    let (addr, server, _engine) = full_server().await;
    // Never read: the close frame is not answered.
    let _silent = connect(addr, "/live").await;

    let started = Instant::now();
    let ended = server.stop().ended(DRAIN_WAIT).await;
    let waited = started.elapsed();

    assert!(ended, "the session was given up after {waited:?}");
    assert!(
        waited >= CLOSE_WAIT - Duration::from_millis(100) && waited < DRAIN_WAIT,
        "{waited:?}"
    );
}

#[tokio::test]
async fn with_no_session_open_the_stop_does_not_wait() {
    let (_addr, server, _engine) = full_server().await;

    let started = Instant::now();
    let ended = server.stop().ended(DRAIN_WAIT).await;

    assert!(ended);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn a_session_that_ended_before_the_stop_is_not_waited_for() {
    let (addr, server, _engine) = full_server().await;
    let mut client = connect(addr, "/live").await;
    client.close(None).await.unwrap();
    read_to_the_end(&mut client).await;
    // The session's task ends on its own schedule; give it a moment.
    tokio::time::sleep(Duration::from_millis(100)).await;

    let started = Instant::now();
    let ended = server.stop().ended(DRAIN_WAIT).await;

    assert!(ended);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn a_session_on_a_listener_that_cannot_be_stopped_is_served_as_before() {
    let (app, _tree) = live_app();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(http1::serve(listener, app));
    let mut client = connect(addr, "/live").await;

    // A WebSocket ping, not a `/live` message: see the note on the test
    // that counts messages.
    client
        .send(Message::Ping(b"still-there".to_vec().into()))
        .await
        .unwrap();

    let answered = tokio::time::timeout(WAIT, async {
        while let Some(Ok(message)) = client.next().await {
            if let Message::Pong(data) = message {
                return data.to_vec();
            }
        }
        Vec::new()
    })
    .await;
    assert_eq!(answered.ok(), Some(b"still-there".to_vec()));
}

#[tokio::test]
async fn a_client_that_does_not_read_what_it_is_sent_keeps_its_session_for_the_close_wait_only() {
    let (addr, server, _engine) = full_server().await;
    let mut client = connect(addr, "/api/ws").await;

    // Pings whose answers are never read. Once the answers no longer fit
    // into the socket the session is held in a send and stops reading, and
    // then the pings no longer fit either.
    let ping = Message::Ping(vec![0u8; 125].into());
    let mut held = false;
    for _ in 0..4_000_000 {
        match tokio::time::timeout(Duration::from_millis(300), client.send(ping.clone())).await {
            Ok(sent) => sent.expect("the ping is sent"),
            Err(_) => {
                held = true;
                break;
            }
        }
    }
    assert!(held, "the session took every ping");

    let started = Instant::now();
    let ended = server.stop().ended(DRAIN_WAIT).await;
    let waited = started.elapsed();

    assert!(ended, "the session was still open after {waited:?}");
    assert!(waited < DRAIN_WAIT, "{waited:?}");
    // Kept open until here: a client that goes away ends its session, and
    // that is not what is tested.
    drop(client);
}

#[tokio::test]
async fn a_session_opened_while_the_stop_is_waited_for_is_closed_and_waited_for_too() {
    let (addr, server, _engine) = full_server().await;
    // Half of the head of an upgrade request: the connection is not idle,
    // so the stop does not close it.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream
        .write_all(b"GET /api/ws HTTP/1.1\r\nHost: x\r\nConnection: Upgrade\r\n")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let started = Instant::now();
    let stopping = server.stop();
    let ended = tokio::spawn(stopping.ended(DRAIN_WAIT));
    tokio::time::sleep(Duration::from_millis(100)).await;
    stream
        .write_all(
            b"Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n",
        )
        .await
        .unwrap();

    // The answer to the upgrade, then the close frame: 0x88, its length,
    // the code 1001 and the reason. This client does not answer it.
    let mut close = vec![
        0x88,
        u8::try_from(2 + CLOSE_REASON.len()).unwrap(),
        0x03,
        0xE9,
    ];
    close.extend_from_slice(CLOSE_REASON.as_bytes());
    let mut received = Vec::new();
    let mut buf = [0u8; 1024];
    let read_by = tokio::time::Instant::now() + WAIT;
    while !received.ends_with(&close) {
        match tokio::time::timeout_at(read_by, stream.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => received.extend_from_slice(&buf[..n]),
            _ => break,
        }
    }
    let text = String::from_utf8_lossy(&received);
    assert!(text.starts_with("HTTP/1.1 101"), "{text}");
    assert!(received.ends_with(&close), "no close frame: {text}");

    // The session is open until its deadline, because its close frame is
    // not answered; a wait that had missed it would have ended long before.
    assert!(ended.await.unwrap());
    let waited = started.elapsed();
    assert!(
        waited >= CLOSE_WAIT - Duration::from_millis(100) && waited < DRAIN_WAIT,
        "{waited:?}"
    );
}

#[tokio::test]
async fn a_request_the_engine_has_is_answered_on_api_ws_before_the_close() {
    // An engine the test answers for.
    let (tx, mut commands) = tokio::sync::mpsc::channel::<EngineCmd>(64);
    let app = sandstar_server::rest::router(EngineHandle::new(tx), None, 0);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = http1::spawn(listener, app);
    let mut client = connect(addr, "/api/ws").await;

    let subscribe = r#"{"op":"subscribe","id":"s","ids":[1],"pollInterval":200}"#;
    client.send(Message::Text(subscribe.into())).await.unwrap();
    let reply = tokio::time::timeout(WAIT, async {
        loop {
            match commands.recv().await {
                Some(EngineCmd::WatchSub { reply, .. }) => return reply,
                Some(_) => {}
                None => panic!("the engine's channel closed"),
            }
        }
    })
    .await
    .expect("the subscribe reaches the engine");

    // The stop comes while the engine has the request.
    let stopping = server.stop();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let answered = reply.send(Ok(WatchResponse {
        watch_id: "w-1".into(),
        lease: 3600,
        rows: vec![],
    }));
    assert!(
        answered.is_ok(),
        "the session no longer waited for the engine"
    );

    let first = match tokio::time::timeout(WAIT, client.next()).await {
        Ok(Some(Ok(Message::Text(text)))) => text.to_string(),
        other => panic!("the reply was to come first, got {other:?}"),
    };
    let first: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!(first["id"], "s", "{first}");
    assert_eq!(
        close_frame(&mut client).await,
        Some((1001, CLOSE_REASON.to_string()))
    );
    read_to_the_end(&mut client).await;
    assert!(stopping.ended(DRAIN_WAIT).await);
}
