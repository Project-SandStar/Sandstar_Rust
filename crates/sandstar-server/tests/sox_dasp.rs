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

/// The servers of this file run in one process, and the SOX file transfer
/// is kept once for the process: the cleanup of any server drops a transfer
/// whose session it does not know. A test that transfers a file therefore
/// runs with no other server ([`Server::start_alone`]).
static SERVERS: tokio::sync::RwLock<()> = tokio::sync::RwLock::const_new(());

/// A server's hold on [`SERVERS`], for as long as it runs.
#[allow(dead_code)]
enum Turn {
    Shared(tokio::sync::RwLockReadGuard<'static, ()>),
    Alone(tokio::sync::RwLockWriteGuard<'static, ()>),
}

struct Server {
    _turn: Turn,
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
        Self::start_in(Turn::Shared(SERVERS.read().await)).await
    }

    /// The same, started when no other server of this file runs; none
    /// starts until this one is dropped.
    async fn start_alone() -> (Server, Client) {
        Self::start_in(Turn::Alone(SERVERS.write().await)).await
    }

    async fn start_in(turn: Turn) -> (Server, Client) {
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
                _turn: turn,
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

    /// Sends a request without waiting for its reply and returns the reply
    /// number it went with.
    async fn send(&mut self, cmd: u8, body: &[u8]) -> u8 {
        self.reply_num = self.reply_num.wrapping_add(1);
        self.seq = self.seq.wrapping_add(1);
        let mut message = vec![cmd, self.reply_num];
        message.extend_from_slice(body);
        let mut out = Vec::new();
        let hdr = empty_header(DaspMsgType::Datagram, self.session, self.seq);
        encode_message(&hdr, &message, &mut out);
        self.socket.send_to(&out, self.server).await.unwrap();
        self.reply_num
    }

    /// The reply with the number `reply_num`. Events that come in before it
    /// are kept for [`Client::event`].
    async fn reply(&mut self, reply_num: u8) -> Vec<u8> {
        let deadline = Instant::now() + WAIT;
        loop {
            let Some(message) = self.next_message(deadline).await else {
                panic!("no reply with the number {reply_num}");
            };
            if message[0] == b'e' {
                self.events.push_back(message);
            } else if message[1] == reply_num {
                return message;
            }
        }
    }

    /// Sends a request and returns the reply to it.
    async fn request(&mut self, cmd: u8, body: &[u8]) -> Vec<u8> {
        let reply_num = self.send(cmd, body).await;
        self.reply(reply_num).await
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
async fn packets_that_are_not_requests_do_not_hold_a_request_up() {
    // Each packet the transport deals with itself (a handshake step, a
    // keepalive, a close) used to end the SOX loop's round, and a round ends
    // in a 10 ms wait: 120 of them kept a request waiting over a second, and
    // a client's login queued the same way behind other people's HELLOs
    // (S-166). They are taken sixteen to a round now.
    let (server, mut client) = Server::start().await;
    let other = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut keepalive = Vec::new();
    // For a session that does not exist: taken off the socket, not answered.
    encode_message(
        &empty_header(DaspMsgType::Keepalive, 0x7777, 0xFFFF),
        &[],
        &mut keepalive,
    );
    for _ in 0..120 {
        other.send_to(&keepalive, server.addr).await.unwrap();
    }

    let asked = Instant::now();
    let reply = client.request(b'v', &[]).await;
    let took = asked.elapsed();

    assert_eq!(reply[0], b'V');
    assert!(took < Duration::from_millis(600), "the reply took {took:?}");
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

/// A refused add or rename (R-18, S-168) is an error reply and nothing
/// else: no tree event follows, as one does after an add that was done.
#[tokio::test]
async fn an_add_below_a_channel_component_and_its_rename_are_refused_without_a_tree_event() {
    let (server, mut client) = Server::start().await;
    let channel_comp = sandstar_server::sox::sox_handlers::CHANNEL_COMP_BASE;
    let children = |server: &Server| {
        let tree = server.handles.tree.read().unwrap();
        assert!(
            tree.is_channel_comp(channel_comp),
            "the demo engine has channels"
        );
        let comp = tree.get(channel_comp).unwrap();
        (comp.name.clone(), comp.children.clone(), tree.len())
    };
    let before = children(&server);

    let mut add = channel_comp.to_be_bytes().to_vec();
    add.extend_from_slice(&[KIT_CONTROL, TYPE_CONST_FLOAT]);
    add.extend_from_slice(b"below\0");
    let reply = client.request(b'a', &add).await;
    assert_eq!(
        error_text(&reply),
        "cannot add a component below a channel component"
    );

    let mut rename = channel_comp.to_be_bytes().to_vec();
    rename.extend_from_slice(b"renamed\0");
    let reply = client.request(b'n', &rename).await;
    assert_eq!(error_text(&reply), "cannot rename a channel component");

    assert_eq!(children(&server), before);
    let quiet = Instant::now() + QUIET;
    assert!(client.event(channel_comp, b't', quiet).await.is_none());

    // The event the refused add must not send does come after a real one.
    let added = client.add_const_float("added").await;
    assert!(client.event(0, b't', Instant::now() + WAIT).await.is_some());
    assert!(client
        .event(added, b't', Instant::now() + WAIT)
        .await
        .is_some());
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

/// A directory of the test's own that the server takes SOX writes in. The
/// device's list has no place the tests can write to, and the temp
/// directory itself is not in it on Linux (S-162).
fn put_dir() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    sandstar_server::sox::sox_handlers::allow_writes_under(dir.path());
    dir
}

/// A SOX `fileOpen` for a put: str method, str uri, i4 size, u2 chunk
/// size, end of headers.
fn open_put(path: &std::path::Path, size: usize) -> Vec<u8> {
    let mut open = b"p\0".to_vec();
    open.extend_from_slice(&sox_str(path));
    open.extend_from_slice(&(size as u32).to_be_bytes());
    open.extend_from_slice(&256u16.to_be_bytes());
    open.push(0);
    open
}

/// The text of an error reply (`!`, reply number, str).
fn error_text(reply: &[u8]) -> String {
    assert_eq!(reply[0], b'!', "not an error reply: {reply:?}");
    let text = reply.get(2..).unwrap_or(&[]);
    let end = text.iter().position(|b| *b == 0).unwrap_or(text.len());
    String::from_utf8_lossy(&text[..end]).into_owned()
}

/// `path` and a NUL, as a SOX string.
fn sox_str(path: &std::path::Path) -> Vec<u8> {
    let mut out = path.to_string_lossy().into_owned().into_bytes();
    out.push(0);
    out
}

/// The log lines of the file transfer, each with the thread it was written
/// on. The handlers write theirs where they run, so the lines tell whether
/// a handler ran on the server's thread.
static FILE_LOG: std::sync::Mutex<Vec<(String, std::thread::ThreadId)>> =
    std::sync::Mutex::new(Vec::new());

/// Keeps the file transfer's log lines in [`FILE_LOG`] and drops the rest.
struct FileLog;

impl tracing::Subscriber for FileLog {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn enter(&self, _: &tracing::span::Id) {}
    fn exit(&self, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        struct Message(Option<String>);
        impl tracing::field::Visit for Message {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = Some(format!("{value:?}"));
                }
            }
        }
        let mut message = Message(None);
        event.record(&mut message);
        let kept = ["fileOpen", "fileClose", "fileRename", "put chunk received"];
        if let Some(text) = message.0.filter(|t| kept.iter().any(|k| t.contains(k))) {
            FILE_LOG
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((text, std::thread::current().id()));
        }
    }
}

/// The file requests that go to the disk are answered off the server's
/// thread (S-161), and each ends the packet round it comes in. The put is
/// sent without waiting for a reply: the chunks and the close that are
/// already in the socket have to be taken after the open, in their order.
#[tokio::test]
async fn a_put_sent_in_one_go_is_written_and_then_renamed() {
    // The server's loop runs on this thread: the test's runtime has no other.
    let servers_thread = std::thread::current().id();
    let _ = tracing::subscriber::set_global_default(FileLog);
    let (server, mut client) = Server::start_alone().await;
    // The lines of a file transfer another test made before this one was
    // alone are not this test's.
    FILE_LOG.lock().unwrap_or_else(|e| e.into_inner()).clear();
    let dir = put_dir();
    let (first, second) = (dir.path().join("put.bin"), dir.path().join("renamed.bin"));
    let content: Vec<u8> = (0..300u16).map(|i| (i % 251) as u8).collect();

    let opened = client.send(b'f', &open_put(&first, content.len())).await;
    for (num, chunk) in content.chunks(256).enumerate() {
        let mut body = (num as u16).to_be_bytes().to_vec();
        body.extend_from_slice(&(chunk.len() as u16).to_be_bytes());
        body.extend_from_slice(chunk);
        client.send(b'k', &body).await;
    }
    let closed = client.send(b'z', &[]).await;

    let reply = client.reply(opened).await;
    assert_eq!(reply[0], b'F', "{reply:?}");
    let reply = client.reply(closed).await;
    assert_eq!(reply[0], b'Z', "{reply:?}");
    assert_eq!(std::fs::read(&first).expect("the put file"), content);

    let mut rename = sox_str(&first);
    rename.extend_from_slice(&sox_str(&second));
    let reply = client.request(b'b', &rename).await;

    assert_eq!(reply[0], b'B', "{reply:?}");
    assert!(!first.exists(), "the old name is still there");
    assert_eq!(std::fs::read(&second).expect("the renamed file"), content);
    // Taken while this server is still the only one: another test's file
    // transfer may start as soon as it stops.
    let log = FILE_LOG.lock().unwrap_or_else(|e| e.into_inner()).clone();
    server.stop().await;

    let threads_of = |what: &str| -> Vec<std::thread::ThreadId> {
        let lines = log.iter().filter(|(text, _)| text.contains(what));
        lines.map(|(_, thread)| *thread).collect()
    };
    // A chunk only goes to the memory and stays in the packet round. Its
    // line shows that the lines of the server's thread are seen here.
    let chunks = threads_of("put chunk received");
    assert_eq!(chunks, vec![servers_thread; 2], "{log:?}");
    for what in ["fileOpen", "fileClose", "fileRename"] {
        let threads = threads_of(what);
        assert!(!threads.is_empty(), "no log line of {what}: {log:?}");
        assert!(
            !threads.contains(&servers_thread),
            "{what} ran on the server's thread: {log:?}"
        );
    }
}

/// The temp directory is not a place for SOX writes on the device (R-15,
/// S-162): every local user can write there, and a server started by hand
/// has its IPC socket there. Seen from the socket on Linux only: off Linux the server takes
/// the temp directory, for development.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_put_or_a_rename_into_the_temp_directory_is_refused() {
    let (server, mut client) = Server::start_alone().await;
    let dir = put_dir();
    let kept = dir.path().join("kept.bin");
    let refused =
        std::path::PathBuf::from(format!("/tmp/sandstar_s162_{}.bin", std::process::id()));
    let socket = std::path::Path::new("/tmp/sandstar-engine.sock");

    for target in [refused.as_path(), socket] {
        let reply = client.request(b'f', &open_put(target, 4)).await;
        assert_eq!(error_text(&reply), "invalid path", "put to {target:?}");
    }

    // A file in a directory that is taken, to have something to rename.
    let reply = client.request(b'f', &open_put(&kept, 4)).await;
    assert_eq!(reply[0], b'F', "{reply:?}");
    let mut chunk = vec![0, 0, 0, 4];
    chunk.extend_from_slice(b"kept");
    client.send(b'k', &chunk).await;
    let reply = client.request(b'z', &[]).await;
    assert_eq!(reply[0], b'Z', "{reply:?}");

    for target in [refused.as_path(), socket] {
        let mut rename = sox_str(&kept);
        rename.extend_from_slice(&sox_str(target));
        let reply = client.request(b'b', &rename).await;
        assert_eq!(error_text(&reply), "invalid path", "rename to {target:?}");
    }

    assert_eq!(
        std::fs::read(&kept).expect("the file that was put"),
        b"kept"
    );
    assert!(
        !refused.exists(),
        "a file was written into the temp directory"
    );
    server.stop().await;
}
