//! The SOX server driven over its UDP socket (S-148).
//!
//! A client in the test opens a DASP session the way a Sedona client does
//! (HELLO, CHALLENGE, AUTHENTICATE, WELCOME) and sends SOX requests as
//! datagrams. The handlers have their own tests; what the server's loop
//! does around a handler (which session a reply goes to, which events it
//! sends after a request) is only seen from the socket.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::time::Duration;

use sandstar_server::rest::{EngineCmd, EngineHandle};
use sandstar_server::sox::dasp::{
    compute_auth_digest, compute_credentials, empty_header, encode_message, parse_header,
    DaspErrorCode, DaspMsgType, DASP_VERSION,
};
use sandstar_server::sox::{spawn_sox_server, SoxServerHandles, LAST_SAVE_WAIT};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::{timeout_at, Instant};

#[allow(dead_code)]
mod common;

/// The account of the server under test. It exists only in this file.
const USER: &str = "sox-test-user";
const PASS: &str = "sox-test-pass";

/// `control` in the server's kit list, and `ConstFloat` in that kit.
const KIT_CONTROL: u8 = 2;
const TYPE_CONST_FLOAT: u8 = 14;

/// How long a reply or an event that has to come is waited for.
const WAIT: Duration = Duration::from_secs(3);
/// How long an event that must not come is waited for.
const QUIET: Duration = Duration::from_millis(400);

// ── The server under test ───────────────────────────────────

struct Server {
    addr: SocketAddr,
    handles: SoxServerHandles,
    /// Where the server saves at its end: the default is a file in the
    /// directory the tests run in.
    saves: tempfile::TempDir,
    _manifests: tempfile::TempDir,
    _engine: tokio::task::JoinHandle<()>,
}

impl Server {
    /// A server on a free port with the demo engine behind it, and the
    /// first session on it. That session is what shows the server is in its
    /// loop, so the place it saves to is set only after it.
    async fn start() -> (Server, Client) {
        let (cmd_tx, cmd_rx) = mpsc::channel::<EngineCmd>(64);
        let engine = common::spawn_cmd_loop(common::setup_demo_engine(), cmd_rx);
        // No manifest files: the types come from the server's built-in list.
        let manifests = tempfile::tempdir().unwrap();
        let saves = tempfile::tempdir().unwrap();

        // The server binds in its own task and does not say which port it
        // got, so a free one is picked first. A port taken in between ends
        // the task; another one is tried then.
        for _ in 0..5 {
            let addr = free_port();
            let handles = spawn_sox_server(
                addr,
                USER.into(),
                PASS.into(),
                EngineHandle::new(cmd_tx.clone()),
                Some(manifests.path().to_str().unwrap().to_string()),
                None,
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
            if handles.join_handle.is_finished() {
                continue;
            }
            let server = Server {
                addr,
                handles,
                saves,
                _manifests: manifests,
                _engine: engine,
            };
            let first = Client::connect(server.addr, USER, PASS)
                .await
                .expect("the first session");
            let file = server.saves.path().join("sox_components.json");
            server
                .handles
                .tree
                .write()
                .unwrap()
                .set_persist_path(file.to_str().unwrap().to_string());
            return (server, first);
        }
        panic!("no port for the SOX server in five tries");
    }

    /// The index of the slot `name` on the component, as the server holds it.
    fn slot(&self, comp: u16, name: &str) -> u8 {
        let tree = self.handles.tree.read().unwrap();
        let comp = tree.get(comp).expect("the component is in the tree");
        let index = comp.slots.iter().position(|s| s.name == name);
        u8::try_from(index.expect("the slot is on the component")).unwrap()
    }

    /// The server ends and writes what changed. Returns the directory it
    /// wrote into, which is removed when it is dropped.
    async fn stop(self) -> tempfile::TempDir {
        assert!(self.handles.stop().ended(LAST_SAVE_WAIT).await);
        self.saves
    }
}

fn free_port() -> SocketAddr {
    let probe = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap()
}

// ── A DASP client ───────────────────────────────────────────

struct Client {
    socket: UdpSocket,
    server: SocketAddr,
    /// The id the server gave the session; every message is sent under it.
    session: u16,
    seq: u16,
    reply_num: u8,
    /// Events that came in while a reply was waited for.
    events: VecDeque<Vec<u8>>,
}

impl Client {
    /// Opens a session. `Err` holds the code of the CLOSE the server
    /// answered with.
    async fn connect(server: SocketAddr, user: &str, pass: &str) -> Result<Client, u16> {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let credentials = compute_credentials(user, pass);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0u8; 1500];
        let mut out = Vec::new();

        loop {
            assert!(Instant::now() < deadline, "no session within five seconds");
            let mut hello = empty_header(DaspMsgType::Hello, 0xFFFF, 0);
            hello.version = Some(DASP_VERSION);
            hello.remote_id = Some(0x4242);
            encode_message(&hello, &[], &mut out);
            socket.send_to(&out, server).await.unwrap();

            // A HELLO sent before the server is in its loop is answered
            // late or not at all; it is sent again after half a second.
            let round = Instant::now() + Duration::from_millis(500);
            loop {
                let len = match timeout_at(round, socket.recv_from(&mut buf)).await {
                    Err(_) => break,
                    // Nothing listens on the port yet (seen as a reset on
                    // Windows).
                    Ok(Err(_)) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                        continue;
                    }
                    Ok(Ok((len, _))) => len,
                };
                let Some(hdr) = parse_header(&buf[..len]) else {
                    continue;
                };
                match hdr.msg_type {
                    DaspMsgType::Challenge => {
                        let session = hdr.remote_id.expect("a CHALLENGE names the session");
                        let nonce = hdr.nonce.expect("a CHALLENGE carries a nonce");
                        let mut auth = empty_header(DaspMsgType::Authenticate, session, 1);
                        auth.username = Some(user.to_string());
                        auth.digest = Some(compute_auth_digest(&credentials, &nonce).to_vec());
                        encode_message(&auth, &[], &mut out);
                        socket.send_to(&out, server).await.unwrap();
                    }
                    DaspMsgType::Welcome => {
                        return Ok(Client {
                            socket,
                            server,
                            session: hdr.remote_id.expect("a WELCOME names the session"),
                            seq: 1,
                            reply_num: 0,
                            events: VecDeque::new(),
                        });
                    }
                    DaspMsgType::Close => return Err(hdr.error_code.unwrap_or(0)),
                    _ => {}
                }
            }
        }
    }

    /// The next SOX message from the server; `None` when none comes by
    /// `deadline`. Acknowledgements carry no SOX message and are passed over.
    async fn next_message(&mut self, deadline: Instant) -> Option<Vec<u8>> {
        let mut buf = [0u8; 1500];
        loop {
            let len = match timeout_at(deadline, self.socket.recv_from(&mut buf)).await {
                Err(_) => return None,
                Ok(Err(_)) => continue,
                Ok(Ok((len, _))) => len,
            };
            let Some(hdr) = parse_header(&buf[..len]) else {
                continue;
            };
            let message = buf.get(hdr.payload_offset..len).unwrap_or(&[]);
            if hdr.msg_type == DaspMsgType::Datagram && message.len() >= 2 {
                return Some(message.to_vec());
            }
        }
    }

    /// Sends a request and returns the reply to it. Events that come in
    /// before the reply are kept for [`Client::event`].
    async fn request(&mut self, cmd: u8, body: &[u8]) -> Vec<u8> {
        self.reply_num = self.reply_num.wrapping_add(1);
        self.seq = self.seq.wrapping_add(1);
        let mut message = vec![cmd, self.reply_num];
        message.extend_from_slice(body);
        let mut out = Vec::new();
        let hdr = empty_header(DaspMsgType::Datagram, self.session, self.seq);
        encode_message(&hdr, &message, &mut out);
        self.socket.send_to(&out, self.server).await.unwrap();

        let deadline = Instant::now() + WAIT;
        loop {
            let Some(message) = self.next_message(deadline).await else {
                panic!("no reply to '{}'", cmd as char);
            };
            if message[0] == b'e' {
                self.events.push_back(message);
            } else if message[1] == self.reply_num {
                return message;
            }
        }
    }

    /// The next event of the kind `what` for the component; `None` when
    /// none comes by `deadline`.
    async fn event(&mut self, comp: u16, what: u8, deadline: Instant) -> Option<Vec<u8>> {
        let wanted = |m: &[u8]| {
            m.first() == Some(&b'e')
                && m.get(2..4) == Some(&comp.to_be_bytes())
                && m.get(4) == Some(&what)
        };
        if let Some(at) = self.events.iter().position(|m| wanted(m)) {
            return self.events.remove(at);
        }
        loop {
            let message = self.next_message(deadline).await?;
            if wanted(&message) {
                return Some(message);
            }
            if message[0] == b'e' {
                self.events.push_back(message);
            }
        }
    }

    /// Whether a config event for the component whose last slot holds
    /// `out` comes within `wait`. Config events with another value (the
    /// ones a subscribe is answered with) are passed over.
    async fn sees_out(&mut self, comp: u16, out: f32, wait: Duration) -> bool {
        let deadline = Instant::now() + wait;
        while let Some(event) = self.event(comp, b'c', deadline).await {
            if event.ends_with(&out.to_be_bytes()) {
                return true;
            }
        }
        false
    }

    /// Adds a `ConstFloat` under the app and returns its id.
    async fn add_const_float(&mut self, name: &str) -> u16 {
        let mut body = vec![0, 0, KIT_CONTROL, TYPE_CONST_FLOAT];
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        let reply = self.request(b'a', &body).await;
        assert_eq!(reply[0], b'A', "{reply:?}");
        u16::from_be_bytes([reply[2], reply[3]])
    }

    /// Subscribes to the component, all kinds of event.
    async fn subscribe(&mut self, comp: u16) {
        let mut body = vec![0xFF, 1];
        body.extend_from_slice(&comp.to_be_bytes());
        let reply = self.request(b's', &body).await;
        assert_eq!(reply[0], b'S', "{reply:?}");
    }

    /// A request that names a component, a slot and a float: an invoke of
    /// `set`, or a write.
    async fn send_float(&mut self, cmd: u8, comp: u16, slot: u8, value: f32) -> Vec<u8> {
        let mut body = comp.to_be_bytes().to_vec();
        body.push(slot);
        body.extend_from_slice(&value.to_be_bytes());
        self.request(cmd, &body).await
    }
}

// ── Tests ───────────────────────────────────────────────────

#[tokio::test]
async fn a_session_with_a_wrong_password_is_closed_as_not_authenticated() {
    let (server, _first) = Server::start().await;

    let refused = Client::connect(server.addr, USER, "not-the-password").await;

    assert_eq!(refused.err(), Some(DaspErrorCode::NotAuthenticated as u16));
    server.stop().await;
}

#[tokio::test]
async fn an_invoke_is_answered_and_its_config_event_goes_to_the_subscriber() {
    let (server, mut client) = Server::start().await;
    let comp = client.add_const_float("setpoint").await;
    let set = server.slot(comp, "set");
    client.subscribe(comp).await;

    let reply = client.send_float(b'i', comp, set, 12.5).await;

    assert_eq!(reply[0], b'I', "{reply:?}");
    assert!(
        client.sees_out(comp, 12.5, WAIT).await,
        "no config event with the value the invoke set (R-16)"
    );
    server.stop().await;
}

#[tokio::test]
async fn a_write_is_answered_and_its_config_event_goes_to_the_subscriber() {
    let (server, mut client) = Server::start().await;
    let comp = client.add_const_float("setpoint").await;
    let out = server.slot(comp, "out");
    client.subscribe(comp).await;

    let reply = client.send_float(b'w', comp, out, 7.25).await;

    assert_eq!(reply[0], b'W', "{reply:?}");
    assert!(
        client.sees_out(comp, 7.25, WAIT).await,
        "no config event with the value the write set"
    );
    server.stop().await;
}

#[tokio::test]
async fn the_config_event_goes_to_the_session_that_watches_not_to_the_one_that_invokes() {
    let (server, mut watcher) = Server::start().await;
    let comp = watcher.add_const_float("setpoint").await;
    let set = server.slot(comp, "set");
    watcher.subscribe(comp).await;
    let mut other = Client::connect(server.addr, USER, PASS)
        .await
        .expect("a second session");

    let reply = other.send_float(b'i', comp, set, 3.5).await;

    assert_eq!(reply[0], b'I', "{reply:?}");
    assert!(
        watcher.sees_out(comp, 3.5, WAIT).await,
        "the watching session was not told"
    );
    // The watcher has its event by now, so one for the other session would
    // have been sent too.
    assert!(
        !other.sees_out(comp, 3.5, QUIET).await,
        "a session that does not watch the component was sent its event"
    );
    server.stop().await;
}

#[tokio::test]
async fn an_invoke_that_is_refused_is_answered_as_an_error() {
    let (server, mut client) = Server::start().await;
    let comp = client.add_const_float("setpoint").await;
    let out = server.slot(comp, "out");

    // `out` is a property, not an action.
    let reply = client.send_float(b'i', comp, out, 1.0).await;

    assert_eq!(reply[0], b'!', "{reply:?}");
    server.stop().await;
}

#[tokio::test]
async fn what_a_client_added_is_saved_when_the_server_ends() {
    let (server, mut client) = Server::start().await;
    client.add_const_float("keptOverRestart").await;

    let saves = server.stop().await;

    let file = saves.path().join("sox_components.json");
    let saved = std::fs::read_to_string(&file).expect("the save file");
    assert!(saved.contains("keptOverRestart"), "{saved}");
}
