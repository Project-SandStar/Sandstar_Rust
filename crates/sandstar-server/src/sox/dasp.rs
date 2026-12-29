//! DASP (Datagram Authenticated Session Protocol) transport layer.
//!
//! Implements the DASP session protocol used by Sedona Application Editor
//! and other SOX clients to communicate with Sedona devices over UDP.
//!
//! Wire format (per `DaspMsg.java`):
//! ```text
//! Byte 0-1: Session ID (u16 big-endian)
//! Byte 2-3: Sequence number (u16 big-endian)
//! Byte 4:   (msgType << 4) | numHeaderFields
//! [Header fields: id_byte, then value per type encoded in low 2 bits of id]
//! [Payload bytes]
//! ```
//!
//! Header field types (low 2 bits of field ID):
//! - 0 (NIL):  no value
//! - 1 (U2):   2-byte big-endian unsigned
//! - 2 (STR):  null-terminated UTF-8 string
//! - 3 (BYTES): 1-byte length prefix + bytes

use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::time::{Duration, Instant};
use tracing::{debug, info, trace, warn};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Default DASP/SOX UDP port.
pub const DASP_DEFAULT_PORT: u16 = 1876;

/// Maximum concurrent authenticated DASP sessions (embedded device limit).
///
/// Handshakes that have not authenticated yet are not counted here; they
/// have their own table (`MAX_PENDING_HANDSHAKES`), so that packets from
/// someone who never logs in cannot keep a client out (R-3, S-166).
pub const MAX_SESSIONS: usize = 4;

/// Session timeout in seconds — if no message received within this window
/// the session is considered dead.
pub const SESSION_TIMEOUT_SECS: u64 = 60;

/// Handshakes that got a CHALLENGE and have not sent a valid AUTHENTICATE.
/// When the table is full, a new HELLO takes the place of the oldest one.
pub const MAX_PENDING_HANDSHAKES: usize = 8;

/// How long a handshake may stay unauthenticated, counted from its HELLO.
/// A KEEPALIVE does not extend it.
pub const HANDSHAKE_TIMEOUT_SECS: u64 = 15;

/// Packets from the network that are refused (a full table, a handshake
/// pushed out, a failed login) write at most one WARN of their kind in this
/// window; the rest are counted and reported with the next line.
const REFUSAL_LOG_WINDOW: Duration = Duration::from_secs(10);

/// DASP protocol version 1.0.
pub const DASP_VERSION: u16 = 0x0100;

/// Ideal max packet size (bytes).
pub const IDEAL_MAX: u16 = 512;

/// Absolute max packet size (bytes).
pub const ABS_MAX: u16 = 512;

/// Receive window size.
pub const RECEIVE_MAX: u16 = 31;

/// Receive timeout in seconds (encoded on wire).
pub const RECEIVE_TIMEOUT_SECS: u16 = 30;

/// Platform identifier returned in discovery responses.
pub const PLATFORM_ID: &str = "sandstar-rust";

/// Max UDP receive buffer.
const RECV_BUF_SIZE: usize = 1500;

// ---------------------------------------------------------------------------
// Message Types
// ---------------------------------------------------------------------------

/// DASP message types per the specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum DaspMsgType {
    Discover = 0,
    Hello = 1,
    Challenge = 2,
    Authenticate = 3,
    Welcome = 4,
    Keepalive = 5,
    Datagram = 6,
    Close = 7,
}

impl DaspMsgType {
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Discover),
            1 => Some(Self::Hello),
            2 => Some(Self::Challenge),
            3 => Some(Self::Authenticate),
            4 => Some(Self::Welcome),
            5 => Some(Self::Keepalive),
            6 => Some(Self::Datagram),
            7 => Some(Self::Close),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Header Field IDs (from DaspConst.java)
// ---------------------------------------------------------------------------

/// The low 2 bits encode the value type: 0=NIL, 1=U2, 2=STR, 3=BYTES.
mod field_id {
    pub const VERSION: u8 = 0x05; // (1, U2)
    pub const REMOTE_ID: u8 = 0x09; // (2, U2)
    pub const DIGEST_ALGORITHM: u8 = 0x0e; // (3, STR)
    pub const NONCE: u8 = 0x13; // (4, BYTES)
    pub const USERNAME: u8 = 0x16; // (5, STR)
    pub const DIGEST: u8 = 0x1b; // (6, BYTES)
    pub const IDEAL_MAX: u8 = 0x1d; // (7, U2)
    pub const ABS_MAX: u8 = 0x21; // (8, U2)
    pub const ACK: u8 = 0x25; // (9, U2)
    pub const ACK_MORE: u8 = 0x2b; // (a, BYTES)
    pub const RECEIVE_MAX: u8 = 0x2d; // (b, U2)
    pub const RECEIVE_TIMEOUT: u8 = 0x31; // (c, U2)
    pub const ERROR_CODE: u8 = 0x35; // (d, U2)
    pub const PLATFORM_ID: u8 = 0x3a; // (e, STR)
}

/// Error codes per the DASP specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u16)]
pub enum DaspErrorCode {
    IncompatibleVersion = 0xe1,
    Busy = 0xe2,
    DigestNotSupported = 0xe3,
    NotAuthenticated = 0xe4,
    Timeout = 0xe5,
}

// ---------------------------------------------------------------------------
// Parsed DASP Header
// ---------------------------------------------------------------------------

/// Parsed DASP message with all possible header fields.
#[derive(Debug, Clone)]
pub struct DaspHeader {
    pub session_id: u16,
    pub seq_num: u16,
    pub msg_type: DaspMsgType,
    // Optional header fields
    pub version: Option<u16>,
    pub remote_id: Option<u16>,
    pub digest_algorithm: Option<String>,
    pub nonce: Option<Vec<u8>>,
    pub username: Option<String>,
    pub digest: Option<Vec<u8>>,
    pub ideal_max: Option<u16>,
    pub abs_max: Option<u16>,
    pub ack: Option<u16>,
    pub ack_more: Option<Vec<u8>>,
    pub receive_max: Option<u16>,
    pub receive_timeout_secs: Option<u16>,
    pub error_code: Option<u16>,
    pub platform_id: Option<String>,
    /// Offset in original buffer where payload begins.
    pub payload_offset: usize,
}

// ---------------------------------------------------------------------------
// Encode / Decode
// ---------------------------------------------------------------------------

/// Parse a raw UDP packet into a `DaspHeader`.
///
/// Returns `None` if the packet is too short or the message type is unknown.
pub fn parse_header(data: &[u8]) -> Option<DaspHeader> {
    if data.len() < 5 {
        return None;
    }

    let session_id = u16::from_be_bytes([data[0], data[1]]);
    let seq_num = u16::from_be_bytes([data[2], data[3]]);
    let type_fields = data[4];
    let msg_type_raw = type_fields >> 4;
    let num_fields = (type_fields & 0x0f) as usize;

    let msg_type = DaspMsgType::from_u8(msg_type_raw)?;

    let mut hdr = DaspHeader {
        session_id,
        seq_num,
        msg_type,
        version: None,
        remote_id: None,
        digest_algorithm: None,
        nonce: None,
        username: None,
        digest: None,
        ideal_max: None,
        abs_max: None,
        ack: None,
        ack_more: None,
        receive_max: None,
        receive_timeout_secs: None,
        error_code: None,
        platform_id: None,
        payload_offset: 0,
    };

    let mut pos = 5usize;
    for _ in 0..num_fields {
        if pos >= data.len() {
            return None;
        }
        let id = data[pos];
        pos += 1;
        let field_type = id & 0x03;

        match field_type {
            0 => {
                // NIL — no value
            }
            1 => {
                // U2
                if pos + 2 > data.len() {
                    return None;
                }
                let val = u16::from_be_bytes([data[pos], data[pos + 1]]);
                pos += 2;
                match id {
                    field_id::VERSION => hdr.version = Some(val),
                    field_id::REMOTE_ID => hdr.remote_id = Some(val),
                    field_id::IDEAL_MAX => hdr.ideal_max = Some(val),
                    field_id::ABS_MAX => hdr.abs_max = Some(val),
                    field_id::ACK => hdr.ack = Some(val),
                    field_id::RECEIVE_MAX => hdr.receive_max = Some(val),
                    field_id::RECEIVE_TIMEOUT => hdr.receive_timeout_secs = Some(val),
                    field_id::ERROR_CODE => hdr.error_code = Some(val),
                    _ => { /* unknown U2 field — skip */ }
                }
            }
            2 => {
                // STR (null-terminated)
                let start = pos;
                while pos < data.len() && data[pos] != 0 {
                    pos += 1;
                }
                if pos >= data.len() {
                    return None; // missing null terminator
                }
                let s = String::from_utf8_lossy(&data[start..pos]).into_owned();
                pos += 1; // skip null terminator
                match id {
                    field_id::DIGEST_ALGORITHM => hdr.digest_algorithm = Some(s),
                    field_id::USERNAME => hdr.username = Some(s),
                    field_id::PLATFORM_ID => hdr.platform_id = Some(s),
                    _ => { /* unknown STR field — skip */ }
                }
            }
            _ => {
                // 3 = BYTES (length-prefixed); field_type is two bits, so
                // this arm covers the last value.
                if pos >= data.len() {
                    return None;
                }
                let blen = data[pos] as usize;
                pos += 1;
                if pos + blen > data.len() {
                    return None;
                }
                let bytes = data[pos..pos + blen].to_vec();
                pos += blen;
                match id {
                    field_id::NONCE => hdr.nonce = Some(bytes),
                    field_id::DIGEST => hdr.digest = Some(bytes),
                    field_id::ACK_MORE => hdr.ack_more = Some(bytes),
                    _ => { /* unknown BYTES field — skip */ }
                }
            }
        }
    }

    hdr.payload_offset = pos;
    Some(hdr)
}

/// Encode a DASP message into a buffer.  Returns the number of bytes written.
///
/// The caller provides optional header fields; only non-`None` fields are
/// encoded.  `payload` is appended after the headers.
pub fn encode_message(hdr: &DaspHeader, payload: &[u8], buf: &mut Vec<u8>) {
    buf.clear();

    // Session ID
    buf.extend_from_slice(&hdr.session_id.to_be_bytes());
    // Sequence number
    buf.extend_from_slice(&hdr.seq_num.to_be_bytes());
    // Placeholder for (msgType << 4) | numFields
    buf.push(0);

    let mut num_fields: u8 = 0;

    // Helper closures replaced by inline encoding to keep borrow checker happy.

    if let Some(v) = hdr.version {
        num_fields += 1;
        buf.push(field_id::VERSION);
        buf.extend_from_slice(&v.to_be_bytes());
    }
    if let Some(v) = hdr.remote_id {
        num_fields += 1;
        buf.push(field_id::REMOTE_ID);
        buf.extend_from_slice(&v.to_be_bytes());
    }
    if let Some(ref s) = hdr.digest_algorithm {
        num_fields += 1;
        buf.push(field_id::DIGEST_ALGORITHM);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0); // null terminator
    }
    if let Some(ref b) = hdr.nonce {
        num_fields += 1;
        buf.push(field_id::NONCE);
        buf.push(b.len() as u8);
        buf.extend_from_slice(b);
    }
    if let Some(ref s) = hdr.username {
        num_fields += 1;
        buf.push(field_id::USERNAME);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }
    if let Some(ref b) = hdr.digest {
        num_fields += 1;
        buf.push(field_id::DIGEST);
        buf.push(b.len() as u8);
        buf.extend_from_slice(b);
    }
    if let Some(v) = hdr.ideal_max {
        if v != IDEAL_MAX {
            num_fields += 1;
            buf.push(field_id::IDEAL_MAX);
            buf.extend_from_slice(&v.to_be_bytes());
        }
    }
    if let Some(v) = hdr.abs_max {
        if v != ABS_MAX {
            num_fields += 1;
            buf.push(field_id::ABS_MAX);
            buf.extend_from_slice(&v.to_be_bytes());
        }
    }
    if let Some(v) = hdr.ack {
        num_fields += 1;
        buf.push(field_id::ACK);
        buf.extend_from_slice(&v.to_be_bytes());
    }
    if let Some(ref b) = hdr.ack_more {
        num_fields += 1;
        buf.push(field_id::ACK_MORE);
        buf.push(b.len() as u8);
        buf.extend_from_slice(b);
    }
    if let Some(v) = hdr.receive_max {
        if v != RECEIVE_MAX {
            num_fields += 1;
            buf.push(field_id::RECEIVE_MAX);
            buf.extend_from_slice(&v.to_be_bytes());
        }
    }
    if let Some(v) = hdr.receive_timeout_secs {
        if v != RECEIVE_TIMEOUT_SECS {
            num_fields += 1;
            buf.push(field_id::RECEIVE_TIMEOUT);
            buf.extend_from_slice(&v.to_be_bytes());
        }
    }
    if let Some(v) = hdr.error_code {
        num_fields += 1;
        buf.push(field_id::ERROR_CODE);
        buf.extend_from_slice(&v.to_be_bytes());
    }
    if let Some(ref s) = hdr.platform_id {
        num_fields += 1;
        buf.push(field_id::PLATFORM_ID);
        buf.extend_from_slice(s.as_bytes());
        buf.push(0);
    }

    // Back-patch byte 4
    buf[4] = ((hdr.msg_type as u8) << 4) | (num_fields & 0x0f);

    // Payload
    buf.extend_from_slice(payload);
}

// ---------------------------------------------------------------------------
// SHA-1 Authentication
// ---------------------------------------------------------------------------

/// Compute the server-side expected digest for DASP authentication.
///
/// The client sends: `SHA1( SHA1(username + ":" + password) + nonce )`
///
/// The server stores `credentials = SHA1(username + ":" + password)` and
/// computes `SHA1(credentials + nonce)` to compare.
///
/// Per the Java source (`DaspSession.java` lines 373-378):
/// ```java
/// byte[] cred = md.digest((user + ":" + pass).getBytes("UTF-8"));
/// md.reset();
/// md.update(cred);
/// md.update(challenge.nonce());
/// byte[] digest = md.digest();
/// ```
pub fn compute_credentials(username: &str, password: &str) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(format!("{username}:{password}").as_bytes());
    hasher.finalize().into()
}

pub fn compute_auth_digest(credentials: &[u8; 20], nonce: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(credentials);
    hasher.update(nonce);
    hasher.finalize().into()
}

// ---------------------------------------------------------------------------
// DASP Session
// ---------------------------------------------------------------------------

/// A DASP session with a connected client.
pub struct DaspSession {
    pub session_id: u16,
    pub remote_id: u16,
    pub remote_addr: SocketAddr,
    pub authenticated: bool,
    pub send_seq: u16,
    pub recv_seq: u16,
    pub last_activity: Instant,
    /// When the HELLO that opened it arrived.
    pub created: Instant,
    pub nonce: Vec<u8>,
    /// Tuned ideal max (minimum of ours and client's).
    pub ideal_max: u16,
    /// Tuned absolute max.
    pub abs_max: u16,
}

impl DaspSession {
    fn new(session_id: u16, remote_id: u16, remote_addr: SocketAddr, nonce: Vec<u8>) -> Self {
        Self {
            session_id,
            remote_id,
            remote_addr,
            authenticated: false,
            send_seq: 0,
            recv_seq: 0,
            last_activity: Instant::now(),
            created: Instant::now(),
            nonce,
            ideal_max: IDEAL_MAX,
            abs_max: ABS_MAX,
        }
    }

    fn next_seq(&mut self) -> u16 {
        let s = self.send_seq;
        self.send_seq = self.send_seq.wrapping_add(1);
        s
    }

    /// Returns true if the session has exceeded its timeout: an authenticated
    /// one when it has been quiet for `SESSION_TIMEOUT_SECS`, a handshake
    /// `HANDSHAKE_TIMEOUT_SECS` after its HELLO whatever it sent since.
    pub fn is_expired(&self) -> bool {
        if self.authenticated {
            self.last_activity.elapsed() > Duration::from_secs(SESSION_TIMEOUT_SECS)
        } else {
            self.created.elapsed() > Duration::from_secs(HANDSHAKE_TIMEOUT_SECS)
        }
    }

    fn touch(&mut self) {
        self.last_activity = Instant::now();
    }
}

/// Lets one log line of a kind through per `REFUSAL_LOG_WINDOW` and counts
/// the ones it holds back.
#[derive(Default)]
struct Throttle {
    last: Option<Instant>,
    held_back: u32,
}

impl Throttle {
    /// `Some(n)` when a line may be written now; `n` lines were held back
    /// since the last one. `None` when this one is held back too.
    fn allow(&mut self, now: Instant) -> Option<u32> {
        match self.last {
            Some(last) if now.saturating_duration_since(last) < REFUSAL_LOG_WINDOW => {
                self.held_back = self.held_back.saturating_add(1);
                None
            }
            _ => {
                self.last = Some(now);
                Some(std::mem::take(&mut self.held_back))
            }
        }
    }
}

/// What one `poll_packet` call found on the socket.
#[derive(Debug, PartialEq, Eq)]
pub enum Polled {
    /// Nothing was waiting (or the socket gave an error).
    Idle,
    /// A packet was taken and dealt with inside the transport: a handshake
    /// step, a keepalive, a close, a discovery, or one that was dropped.
    Handled,
    /// A request for the SOX layer: the session's id and the payload.
    Request(u16, Vec<u8>),
}

// ---------------------------------------------------------------------------
// DASP Transport
// ---------------------------------------------------------------------------

/// DASP transport — manages a UDP socket and sessions.
pub struct DaspTransport {
    socket: UdpSocket,
    /// Authenticated sessions and handshakes on the way; at most
    /// `MAX_SESSIONS` of the first and `MAX_PENDING_HANDSHAKES` of the second.
    sessions: HashMap<u16, DaspSession>,
    next_session_id: u16,
    credentials: [u8; 20],
    /// Scratch buffer for encoding outgoing messages.
    encode_buf: Vec<u8>,
    /// Authenticated sessions that ended since the last
    /// [`take_closed_sessions`](Self::take_closed_sessions): closed by the
    /// client or replaced by a new session from the same address. Sessions
    /// that time out are reported by `expired_session_ids` instead.
    closed: Vec<u16>,
    busy_log: Throttle,
    pushed_out_log: Throttle,
    failed_login_log: Throttle,
    /// A login refused because the table filled up after its HELLO. Its own
    /// throttle: refused HELLOs must not hide it.
    auth_busy_log: Throttle,
    version_log: Throttle,
    /// Socket errors: receiving, and replies that could not be sent.
    io_log: Throttle,
}

impl DaspTransport {
    /// Create a new DASP transport bound to the given address and port.
    ///
    /// The socket is set to non-blocking mode so `poll()` never blocks.
    pub fn bind(addr: SocketAddr, username: &str, password: &str) -> std::io::Result<Self> {
        let socket = UdpSocket::bind(addr)?;
        socket.set_nonblocking(true)?;

        let credentials = compute_credentials(username, password);

        info!(%addr, port = addr.port(), "DASP transport bound");

        Ok(Self {
            socket,
            sessions: HashMap::new(),
            next_session_id: 1,
            credentials,
            encode_buf: Vec::with_capacity(RECV_BUF_SIZE),
            closed: Vec::new(),
            busy_log: Throttle::default(),
            pushed_out_log: Throttle::default(),
            failed_login_log: Throttle::default(),
            auth_busy_log: Throttle::default(),
            version_log: Throttle::default(),
            io_log: Throttle::default(),
        })
    }

    /// Create a DASP transport from an existing `UdpSocket`.
    ///
    /// Useful for testing — the caller provides an already-bound socket.
    pub fn from_socket(socket: UdpSocket, username: &str, password: &str) -> std::io::Result<Self> {
        socket.set_nonblocking(true)?;
        let credentials = compute_credentials(username, password);
        Ok(Self {
            socket,
            sessions: HashMap::new(),
            next_session_id: 1,
            credentials,
            encode_buf: Vec::with_capacity(RECV_BUF_SIZE),
            closed: Vec::new(),
            busy_log: Throttle::default(),
            pushed_out_log: Throttle::default(),
            failed_login_log: Throttle::default(),
            auth_busy_log: Throttle::default(),
            version_log: Throttle::default(),
            io_log: Throttle::default(),
        })
    }

    /// Return the local address the socket is bound to.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.socket.local_addr()
    }

    /// Number of sessions, authenticated or still in the handshake.
    pub fn session_count(&self) -> usize {
        self.sessions.len()
    }

    /// The authenticated sessions that the client closed, or that a new
    /// session from the same address replaced, since the last call. What
    /// belongs to them outside the transport (subscriptions) ends with them.
    pub fn take_closed_sessions(&mut self) -> Vec<u16> {
        std::mem::take(&mut self.closed)
    }

    fn authenticated_count(&self) -> usize {
        self.sessions.values().filter(|s| s.authenticated).count()
    }

    fn pending_count(&self) -> usize {
        self.sessions.values().filter(|s| !s.authenticated).count()
    }

    /// The session of this address that is (`authenticated`) or is not yet
    /// authenticated. There is at most one of each.
    fn session_from(&self, addr: SocketAddr, authenticated: bool) -> Option<u16> {
        self.sessions
            .values()
            .find(|s| s.remote_addr == addr && s.authenticated == authenticated)
            .map(|s| s.session_id)
    }

    /// The handshake that has waited longest (the lower id on a tie).
    fn oldest_pending(&self) -> Option<u16> {
        self.sessions
            .values()
            .filter(|s| !s.authenticated)
            .min_by_key(|s| (s.created, s.session_id))
            .map(|s| s.session_id)
    }

    /// Get a reference to a session by ID.
    pub fn session(&self, id: u16) -> Option<&DaspSession> {
        self.sessions.get(&id)
    }

    /// Process one incoming UDP packet.
    ///
    /// Returns `Some((session_id, payload))` if the packet is an authenticated
    /// DATAGRAM containing a SOX payload.  Returns `None` for handshake
    /// messages, keepalives, errors, or if no packet is available.
    pub fn poll(&mut self) -> Option<(u16, Vec<u8>)> {
        match self.poll_packet() {
            Polled::Request(session_id, payload) => Some((session_id, payload)),
            Polled::Handled | Polled::Idle => None,
        }
    }

    /// `poll`, telling a packet the transport dealt with itself from an empty
    /// socket. A caller that takes several packets in a row goes on after
    /// `Handled`: stopping there lets handshake packets queue up in front of
    /// a client's AUTHENTICATE, one per round (S-166).
    pub fn poll_packet(&mut self) -> Polled {
        let mut took_one = false;
        match self.receive(&mut took_one) {
            Some((session_id, payload)) => Polled::Request(session_id, payload),
            None if took_one => Polled::Handled,
            None => Polled::Idle,
        }
    }

    /// Takes one packet off the socket, if there is one, and handles it.
    fn receive(&mut self, took_one: &mut bool) -> Option<(u16, Vec<u8>)> {
        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let (len, from) = match self.socket.recv_from(&mut recv_buf) {
            Ok(v) => v,
            Err(ref e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return None;
            }
            Err(e) => {
                if let Some(held_back) = self.io_log.allow(Instant::now()) {
                    warn!(held_back, "DASP recv error: {e}");
                }
                return None;
            }
        };
        *took_one = true;

        let data = &recv_buf[..len];
        let hdr = match parse_header(data) {
            Some(h) => h,
            None => {
                debug!("DASP: failed to parse header from {from}");
                return None;
            }
        };

        trace!(
            "DASP recv from {from}: type={:?} session=0x{:04x} seq={}",
            hdr.msg_type,
            hdr.session_id,
            hdr.seq_num
        );

        match hdr.msg_type {
            DaspMsgType::Discover => {
                self.handle_discover(from);
                None
            }
            DaspMsgType::Hello => {
                if let Err(e) = self.handle_hello(from, &hdr) {
                    self.log_reply_failed("HELLO", from, &e);
                }
                None
            }
            DaspMsgType::Authenticate => {
                if let Err(e) = self.handle_authenticate(from, &hdr) {
                    self.log_reply_failed("AUTHENTICATE", from, &e);
                }
                None
            }
            DaspMsgType::Keepalive => {
                self.handle_keepalive(from, hdr.session_id);
                None
            }
            DaspMsgType::Close => {
                self.handle_close(from, hdr.session_id);
                None
            }
            DaspMsgType::Datagram => {
                // Verify session exists and is authenticated
                if let Some(session) = self.sessions.get_mut(&hdr.session_id) {
                    if !session.authenticated {
                        debug!(
                            "DASP: datagram for unauthenticated session 0x{:04x}",
                            hdr.session_id
                        );
                        return None;
                    }
                    if session.remote_addr != from {
                        debug!(
                            "DASP: address mismatch for session 0x{:04x}",
                            hdr.session_id
                        );
                        return None;
                    }
                    session.touch();
                    session.recv_seq = hdr.seq_num;

                    // Send ACK
                    let _ = self.send_ack(hdr.session_id, hdr.seq_num);

                    let payload = data[hdr.payload_offset..].to_vec();
                    if payload.is_empty() {
                        return None;
                    }
                    Some((hdr.session_id, payload))
                } else {
                    debug!(
                        "DASP: datagram for unknown session 0x{:04x}",
                        hdr.session_id
                    );
                    None
                }
            }
            DaspMsgType::Challenge | DaspMsgType::Welcome => {
                // These are client-side responses; server should not receive them.
                debug!("DASP: unexpected {:?} from {from}", hdr.msg_type);
                None
            }
        }
    }

    /// Send a SOX response payload to a session as a DATAGRAM.
    pub fn send_to_session(&mut self, session_id: u16, payload: &[u8]) -> std::io::Result<()> {
        let (remote_addr, remote_id, seq, recv_seq) = {
            let session = self.sessions.get_mut(&session_id).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "session not found")
            })?;
            let seq = session.next_seq();
            (
                session.remote_addr,
                session.remote_id,
                seq,
                session.recv_seq,
            )
        };

        let hdr = DaspHeader {
            session_id: remote_id,
            seq_num: seq,
            msg_type: DaspMsgType::Datagram,
            version: None,
            remote_id: None,
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: Some(recv_seq), // piggyback ACK of last received request
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };

        encode_message(&hdr, payload, &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, remote_addr)?;
        Ok(())
    }

    /// Send a COV event to a session as an unsolicited datagram (seq=0xFFFF).
    ///
    /// Events use seq_num=0xFFFF to signal they are unsolicited pushes,
    /// not responses to client requests. This matches the Sedona DASP convention.
    pub fn send_event(&mut self, session_id: u16, payload: &[u8]) -> std::io::Result<()> {
        let (remote_addr, remote_id, recv_seq) = {
            let session = self.sessions.get(&session_id).ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::NotFound, "session not found")
            })?;
            (session.remote_addr, session.remote_id, session.recv_seq)
        };

        let hdr = DaspHeader {
            session_id: remote_id,
            seq_num: 0xFFFF, // unsolicited — no ACK expected
            msg_type: DaspMsgType::Datagram,
            version: None,
            remote_id: None,
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: Some(recv_seq),
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };

        encode_message(&hdr, payload, &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, remote_addr)?;
        Ok(())
    }

    /// Remove sessions that have not had any activity within the timeout,
    /// and handshakes that were not finished in time.
    ///
    /// Returns the authenticated sessions it removed, so the caller releases
    /// exactly those: asking `expired_session_ids` first reads the clock a
    /// second time, and a session that crosses the limit in between would
    /// keep its subscriptions for good.
    #[must_use = "the sessions that ended still hold subscriptions"]
    pub fn cleanup_expired(&mut self) -> Vec<u16> {
        let expired: Vec<u16> = self
            .sessions
            .iter()
            .filter(|(_, s)| s.is_expired())
            .map(|(id, _)| *id)
            .collect();

        let mut ended = Vec::new();
        for id in expired {
            let Some(session) = self.sessions.remove(&id) else {
                continue;
            };
            if !session.authenticated {
                // Nothing is sent: the address of a HELLO proves nothing, and
                // a reply would go to whoever it names.
                debug!("DASP: handshake 0x{id:04x} was not finished in time");
                continue;
            }
            info!("DASP: expiring session 0x{id:04x}");
            ended.push(id);
            // Send CLOSE with TIMEOUT error code
            let _ = self.send_close(
                session.remote_id,
                session.remote_addr,
                Some(DaspErrorCode::Timeout),
            );
        }
        ended
    }

    /// Return the IDs of sessions that have expired (no activity within timeout).
    ///
    /// A look at the table, for tests and diagnostics. To release what the
    /// ended sessions held, use what `cleanup_expired()` returns.
    pub fn expired_session_ids(&self) -> Vec<u16> {
        self.sessions
            .iter()
            .filter(|(_, s)| s.is_expired())
            .map(|(id, _)| *id)
            .collect()
    }

    /// Return list of authenticated session IDs.
    pub fn authenticated_sessions(&self) -> Vec<u16> {
        self.sessions
            .iter()
            .filter(|(_, s)| s.authenticated)
            .map(|(id, _)| *id)
            .collect()
    }

    // -----------------------------------------------------------------------
    // Handshake handlers
    // -----------------------------------------------------------------------

    fn handle_discover(&mut self, from: SocketAddr) {
        debug!("DASP: discover from {from}");
        // Respond with a discover message containing our platform ID.
        let hdr = DaspHeader {
            session_id: 0xffff,
            seq_num: 0,
            msg_type: DaspMsgType::Discover,
            version: None,
            remote_id: None,
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: None,
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: Some(PLATFORM_ID.to_string()),
            payload_offset: 0,
        };
        encode_message(&hdr, &[], &mut self.encode_buf);
        let _ = self.socket.send_to(&self.encode_buf, from);
    }

    fn handle_hello(&mut self, from: SocketAddr, hello: &DaspHeader) -> std::io::Result<()> {
        // Check version
        if let Some(v) = hello.version {
            if v != DASP_VERSION {
                if let Some(held_back) = self.version_log.allow(Instant::now()) {
                    warn!(
                        held_back,
                        "DASP: incompatible version 0x{v:04x} from {from}"
                    );
                }
                self.send_close(
                    hello.remote_id.unwrap_or(0xffff),
                    from,
                    Some(DaspErrorCode::IncompatibleVersion),
                )?;
                return Ok(());
            }
        }

        // Handshakes that ran out of time make room first, without a reply.
        self.sessions
            .retain(|_, s| s.authenticated || !s.is_expired());

        // The session limit counts authenticated sessions only. An address
        // that holds one of them may start again: its new session takes the
        // old one's place once it has authenticated, not before.
        if self.authenticated_count() >= MAX_SESSIONS && self.session_from(from, true).is_none() {
            if let Some(held_back) = self.busy_log.allow(Instant::now()) {
                warn!(
                    held_back,
                    "DASP: too many sessions, rejecting HELLO from {from}"
                );
            }
            self.send_close(
                hello.remote_id.unwrap_or(0xffff),
                from,
                Some(DaspErrorCode::Busy),
            )?;
            return Ok(());
        }

        // One handshake per address: a new HELLO starts it again.
        if let Some(old_id) = self.session_from(from, false) {
            self.sessions.remove(&old_id);
        }

        // A full table of handshakes: the one that has waited longest gives
        // way. It gets no reply (its address is not proven). Refusing the new
        // one instead would let a few packets keep every client out for as
        // long as a handshake may take.
        while self.pending_count() >= MAX_PENDING_HANDSHAKES {
            let Some(oldest) = self.oldest_pending() else {
                break;
            };
            self.sessions.remove(&oldest);
            if let Some(held_back) = self.pushed_out_log.allow(Instant::now()) {
                warn!(
                    held_back,
                    "DASP: more than {MAX_PENDING_HANDSHAKES} handshakes are waiting; the oldest one was dropped"
                );
            }
        }

        // Allocate session ID
        let session_id = self.alloc_session_id();
        let remote_id = hello.remote_id.unwrap_or(0);

        // Generate nonce (10 bytes like Java implementation)
        let nonce = generate_nonce();

        // Tune parameters
        let mut session = DaspSession::new(session_id, remote_id, from, nonce.clone());
        if let Some(im) = hello.ideal_max {
            session.ideal_max = session.ideal_max.min(im);
        }
        if let Some(am) = hello.abs_max {
            session.abs_max = session.abs_max.min(am);
        }
        // Record initial recv_seq from client's hello
        session.recv_seq = hello.seq_num;

        // Not at INFO: a HELLO costs the sender nothing and proves nothing.
        debug!(
            "DASP: HELLO from {from}, assigned session 0x{session_id:04x}, remote 0x{remote_id:04x}"
        );

        self.sessions.insert(session_id, session);

        // Send CHALLENGE
        let chal = DaspHeader {
            session_id: remote_id,
            seq_num: 0,
            msg_type: DaspMsgType::Challenge,
            version: None,
            remote_id: Some(session_id),
            digest_algorithm: None, // default is SHA-1
            nonce: Some(nonce),
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: None,
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };
        encode_message(&chal, &[], &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, from)?;

        Ok(())
    }

    fn handle_authenticate(&mut self, from: SocketAddr, auth: &DaspHeader) -> std::io::Result<()> {
        // The authenticate message is addressed to our session ID
        let session_id = auth.session_id;
        let session = match self.sessions.get(&session_id) {
            Some(s) => s,
            None => {
                debug!("DASP: AUTHENTICATE for unknown session 0x{session_id:04x}");
                return Ok(());
            }
        };

        if session.remote_addr != from {
            debug!("DASP: AUTHENTICATE address mismatch for session 0x{session_id:04x}");
            return Ok(());
        }

        let remote_id = session.remote_id;
        let was_authenticated = session.authenticated;

        // A handshake that ran out of time is gone, whatever it sends now.
        if !was_authenticated && session.is_expired() {
            debug!("DASP: AUTHENTICATE for handshake 0x{session_id:04x} came too late");
            self.sessions.remove(&session_id);
            return Ok(());
        }

        // Verify digest. The comparison does not stop at the first byte that
        // differs; a digest of another length (or none) is not equal.
        let expected = compute_auth_digest(&self.credentials, &session.nonce);
        let actual = auth.digest.as_deref().unwrap_or(&[]);

        if !crate::auth::constant_time_eq(actual, &expected) {
            if let Some(held_back) = self.failed_login_log.allow(Instant::now()) {
                warn!(
                    held_back,
                    "DASP: authentication failed for session 0x{session_id:04x} from {from}"
                );
            }
            // A client that sends AUTHENTICATE again (its WELCOME was lost)
            // sends the digest that opened the session. Another digest is not
            // the client's, and does not end its session.
            if was_authenticated {
                return Ok(());
            }
            self.sessions.remove(&session_id);
            self.send_close(remote_id, from, Some(DaspErrorCode::NotAuthenticated))?;
            return Ok(());
        }

        if !was_authenticated {
            // The place of an earlier session from the same address goes to
            // this one. Without such a session the limit decides: of two
            // handshakes after the last place, the first to get here has it.
            match self.session_from(from, true) {
                Some(earlier) => {
                    info!(
                        "DASP: session 0x{earlier:04x} is replaced by 0x{session_id:04x} from the same address"
                    );
                    self.sessions.remove(&earlier);
                    self.closed.push(earlier);
                }
                None if self.authenticated_count() >= MAX_SESSIONS => {
                    if let Some(held_back) = self.auth_busy_log.allow(Instant::now()) {
                        warn!(
                            held_back,
                            "DASP: too many sessions, rejecting AUTHENTICATE from {from}"
                        );
                    }
                    self.sessions.remove(&session_id);
                    self.send_close(remote_id, from, Some(DaspErrorCode::Busy))?;
                    return Ok(());
                }
                None => {}
            }
        }

        // Authentication succeeded
        // Looked up at the top of this function and not removed on this path.
        let Some(session) = self.sessions.get_mut(&session_id) else {
            warn!("DASP: session 0x{session_id:04x} vanished during authentication");
            return Ok(());
        };
        session.authenticated = true;
        session.touch();

        info!(
            "DASP: session 0x{session_id:04x} authenticated (user={:?})",
            auth.username
        );

        // Send WELCOME
        let welcome = DaspHeader {
            session_id: remote_id,
            seq_num: 0,
            msg_type: DaspMsgType::Welcome,
            version: None,
            remote_id: Some(session_id),
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: Some(session.ideal_max),
            abs_max: Some(session.abs_max),
            ack: None,
            ack_more: None,
            receive_max: Some(RECEIVE_MAX),
            receive_timeout_secs: Some(RECEIVE_TIMEOUT_SECS),
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };
        encode_message(&welcome, &[], &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, from)?;

        Ok(())
    }

    fn handle_keepalive(&mut self, from: SocketAddr, session_id: u16) {
        if let Some(session) = self.sessions.get_mut(&session_id) {
            // Only the session's own address keeps it alive (and gets an
            // answer); session ids are easy to guess.
            if session.remote_addr != from {
                debug!("DASP: keepalive address mismatch for session 0x{session_id:04x}");
                return;
            }
            // A handshake past its time is gone, even before the clean-up
            // has removed it: it gets no answer.
            if !session.authenticated && session.is_expired() {
                debug!("DASP: keepalive for handshake 0x{session_id:04x} came too late");
                return;
            }
            session.touch();
            trace!("DASP: keepalive for session 0x{session_id:04x}");

            // Send keepalive response (same message type)
            let resp = DaspHeader {
                session_id: session.remote_id,
                seq_num: 0xffff,
                msg_type: DaspMsgType::Keepalive,
                version: None,
                remote_id: None,
                digest_algorithm: None,
                nonce: None,
                username: None,
                digest: None,
                ideal_max: None,
                abs_max: None,
                ack: None,
                ack_more: None,
                receive_max: None,
                receive_timeout_secs: None,
                error_code: None,
                platform_id: None,
                payload_offset: 0,
            };
            let addr = session.remote_addr;
            encode_message(&resp, &[], &mut self.encode_buf);
            let _ = self.socket.send_to(&self.encode_buf, addr);
        } else {
            debug!("DASP: keepalive for unknown session 0x{session_id:04x}");
        }
    }

    fn handle_close(&mut self, from: SocketAddr, session_id: u16) {
        let Some(session) = self.sessions.get(&session_id) else {
            debug!("DASP: close for unknown session 0x{session_id:04x}");
            return;
        };
        // Only the session's own address may end it.
        if session.remote_addr != from {
            debug!("DASP: close address mismatch for session 0x{session_id:04x}");
            return;
        }
        if session.authenticated {
            info!("DASP: session 0x{session_id:04x} closed by client");
            self.closed.push(session_id);
        } else {
            debug!("DASP: handshake 0x{session_id:04x} closed by client");
        }
        self.sessions.remove(&session_id);
    }

    // -----------------------------------------------------------------------
    // Helpers
    // -----------------------------------------------------------------------

    /// A reply that could not be sent. The sender of a packet chooses the
    /// address its reply goes to, so these lines are throttled too.
    fn log_reply_failed(&mut self, what: &str, to: SocketAddr, e: &std::io::Error) {
        if let Some(held_back) = self.io_log.allow(Instant::now()) {
            warn!(held_back, "DASP: error handling {what} from {to}: {e}");
        }
    }

    fn send_close(
        &mut self,
        remote_id: u16,
        addr: SocketAddr,
        error_code: Option<DaspErrorCode>,
    ) -> std::io::Result<()> {
        let hdr = DaspHeader {
            session_id: remote_id,
            seq_num: 0xffff,
            msg_type: DaspMsgType::Close,
            version: None,
            remote_id: None,
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: None,
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: error_code.map(|e| e as u16),
            platform_id: None,
            payload_offset: 0,
        };
        encode_message(&hdr, &[], &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, addr)?;
        Ok(())
    }

    fn send_ack(&mut self, session_id: u16, ack_seq: u16) -> std::io::Result<()> {
        let session = match self.sessions.get(&session_id) {
            Some(s) => s,
            None => return Ok(()),
        };
        let remote_id = session.remote_id;
        let addr = session.remote_addr;

        let hdr = DaspHeader {
            session_id: remote_id,
            seq_num: 0xffff,
            msg_type: DaspMsgType::Datagram,
            version: None,
            remote_id: None,
            digest_algorithm: None,
            nonce: None,
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: Some(ack_seq),
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };
        encode_message(&hdr, &[], &mut self.encode_buf);
        self.socket.send_to(&self.encode_buf, addr)?;
        Ok(())
    }

    fn alloc_session_id(&mut self) -> u16 {
        loop {
            let id = self.next_session_id;
            self.next_session_id = self.next_session_id.wrapping_add(1);
            // 0xffff is reserved for "no session" in the DASP spec
            if id == 0xffff {
                continue;
            }
            if !self.sessions.contains_key(&id) {
                return id;
            }
        }
    }
}

/// Generate a random 10-byte nonce (matches Java implementation size).
fn generate_nonce() -> Vec<u8> {
    use rand::Rng;
    let mut rng = rand::rng();
    let mut nonce = vec![0u8; 10];
    rng.fill(&mut nonce[..]);
    nonce
}

// ---------------------------------------------------------------------------
// Helper to build a default (empty) DaspHeader for a given message type
// ---------------------------------------------------------------------------

/// Build a DaspHeader with all optional fields set to None.
pub fn empty_header(msg_type: DaspMsgType, session_id: u16, seq_num: u16) -> DaspHeader {
    DaspHeader {
        session_id,
        seq_num,
        msg_type,
        version: None,
        remote_id: None,
        digest_algorithm: None,
        nonce: None,
        username: None,
        digest: None,
        ideal_max: None,
        abs_max: None,
        ack: None,
        ack_more: None,
        receive_max: None,
        receive_timeout_secs: None,
        error_code: None,
        platform_id: None,
        payload_offset: 0,
    }
}

// ===========================================================================
// Tests
// ===========================================================================

/// A DASP client for tests: real UDP packets against a transport on the
/// loopback address.
#[cfg(test)]
pub(crate) mod test_client {
    use super::*;

    /// How long a test waits before it says that nothing was sent.
    pub(crate) const QUIET: Duration = Duration::from_millis(300);

    /// A transport on the loopback address whose `poll` waits up to two
    /// seconds for a packet, and that address.
    pub(crate) fn server(user: &str, pass: &str) -> (DaspTransport, SocketAddr) {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test socket");
        let transport = DaspTransport::from_socket(socket, user, pass).expect("from_socket");
        transport.socket.set_nonblocking(false).expect("blocking");
        transport
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .expect("read timeout");
        let addr = transport.local_addr().expect("local_addr");
        (transport, addr)
    }

    /// A client's socket, on a port of its own.
    pub(crate) fn socket() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").expect("bind client socket")
    }

    pub(crate) fn send(from: &UdpSocket, to: SocketAddr, hdr: &DaspHeader) {
        let mut buf = Vec::new();
        encode_message(hdr, &[], &mut buf);
        from.send_to(&buf, to).expect("send");
    }

    /// The next packet for this client, if one comes within `wait`.
    pub(crate) fn recv_within(client: &UdpSocket, wait: Duration) -> Option<DaspHeader> {
        client.set_read_timeout(Some(wait)).expect("read timeout");
        let mut buf = [0u8; RECV_BUF_SIZE];
        let (len, _) = client.recv_from(&mut buf).ok()?;
        Some(parse_header(&buf[..len]).expect("a DASP header"))
    }

    /// The next packet for this client; it must come.
    pub(crate) fn recv(client: &UdpSocket) -> DaspHeader {
        recv_within(client, Duration::from_secs(2)).expect("a packet for the client")
    }

    pub(crate) fn hello(remote_id: u16) -> DaspHeader {
        let mut hello = empty_header(DaspMsgType::Hello, 0xffff, 0);
        hello.remote_id = Some(remote_id);
        hello.version = Some(DASP_VERSION);
        hello
    }

    /// HELLO and its CHALLENGE: the server's session id and the nonce.
    pub(crate) fn start(
        server: &mut DaspTransport,
        addr: SocketAddr,
        client: &UdpSocket,
        remote_id: u16,
    ) -> (u16, Vec<u8>) {
        send(client, addr, &hello(remote_id));
        server.poll();
        let challenge = recv(client);
        assert_eq!(challenge.msg_type, DaspMsgType::Challenge);
        (
            challenge.remote_id.expect("the server's session id"),
            challenge.nonce.expect("a nonce"),
        )
    }

    /// AUTHENTICATE with this digest (or none); the server's reply, if any.
    pub(crate) fn authenticate_with(
        server: &mut DaspTransport,
        addr: SocketAddr,
        client: &UdpSocket,
        session_id: u16,
        digest: Option<Vec<u8>>,
    ) -> Option<DaspHeader> {
        let mut auth = empty_header(DaspMsgType::Authenticate, session_id, 0);
        auth.username = Some("admin".to_string());
        auth.digest = digest;
        send(client, addr, &auth);
        server.poll();
        recv_within(client, QUIET)
    }

    /// AUTHENTICATE as `admin` with this password; the server's reply, if any.
    pub(crate) fn authenticate(
        server: &mut DaspTransport,
        addr: SocketAddr,
        client: &UdpSocket,
        session_id: u16,
        nonce: &[u8],
        pass: &str,
    ) -> Option<DaspHeader> {
        let digest = compute_auth_digest(&compute_credentials("admin", pass), nonce);
        authenticate_with(server, addr, client, session_id, Some(digest.to_vec()))
    }

    /// Makes a session look `by` older: its HELLO and its last packet.
    pub(crate) fn age(server: &mut DaspTransport, session_id: u16, by: Duration) {
        let session = server.sessions.get_mut(&session_id).expect("the session");
        session.created -= by;
        session.last_activity -= by;
    }

    /// The whole handshake; the server's id of the session it opened.
    pub(crate) fn open(
        server: &mut DaspTransport,
        addr: SocketAddr,
        client: &UdpSocket,
        remote_id: u16,
        user: &str,
        pass: &str,
    ) -> u16 {
        assert_eq!(user, "admin", "the test client logs in as admin");
        let (session_id, nonce) = start(server, addr, client, remote_id);
        let welcome = authenticate(server, addr, client, session_id, &nonce, pass)
            .expect("a reply to AUTHENTICATE");
        assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
        session_id
    }
}

#[cfg(test)]
mod tests {
    use super::test_client as tc;
    use super::*;
    use std::net::UdpSocket;

    const USER: &str = "admin";
    const PASS: &str = "pass";

    #[test]
    fn parse_header_never_panics_on_random_input() {
        // R-4: DASP headers arrive unauthenticated over UDP.
        let mut seed = 0xDA5D_u64;
        let mut next = || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) as u8
        };
        for n in 0..40_000 {
            let len = usize::from(next()) % 40;
            let mut data: Vec<u8> = (0..len).map(|_| next()).collect();
            // Every other input gets a known message type in the high nibble so
            // parsing reaches the field loop; the low nibble is the field count.
            if n % 2 == 0 && data.len() > 4 {
                data[4] = ((next() % 8) << 4) | (next() & 0x0f);
            }
            let input = data.clone();
            let res = std::panic::catch_unwind(move || {
                let _ = parse_header(&input);
            });
            assert!(res.is_ok(), "parse_header panicked on {data:02x?}");
        }
    }

    /// Bind a DaspTransport to 127.0.0.1:0 for testing (avoids Windows
    /// issues with sending to 0.0.0.0).
    fn test_transport(user: &str, pass: &str) -> DaspTransport {
        let socket = UdpSocket::bind("127.0.0.1:0").expect("bind test socket");
        DaspTransport::from_socket(socket, user, pass).expect("from_socket")
    }

    // -----------------------------------------------------------------------
    // 1. DaspTransport::bind succeeds on available port
    // -----------------------------------------------------------------------
    #[test]
    fn test_bind_succeeds() {
        let transport = test_transport("admin", "pass");
        let addr = transport.local_addr().expect("local_addr");
        assert_ne!(addr.port(), 0);
    }

    #[test]
    fn bind_listens_on_the_address_it_is_given() {
        let loopback = SocketAddr::from(([127, 0, 0, 1], 0));
        let transport = DaspTransport::bind(loopback, "admin", "pass").expect("bind");
        let addr = transport.local_addr().expect("local_addr");
        assert_eq!(addr.ip(), loopback.ip());
        assert_ne!(addr.port(), 0);
    }

    #[test]
    fn bind_fails_on_an_address_this_host_does_not_have() {
        // TEST-NET-1 (RFC 5737): never assigned to a host.
        let foreign = SocketAddr::from(([192, 0, 2, 1], 0));
        assert!(DaspTransport::bind(foreign, "admin", "pass").is_err());
    }

    // -----------------------------------------------------------------------
    // 2. parse_header — valid HELLO
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_hello() {
        // Build a HELLO message manually
        let mut hdr = empty_header(DaspMsgType::Hello, 0xffff, 0x0000);
        hdr.remote_id = Some(0x1234);
        hdr.version = Some(DASP_VERSION);

        let mut buf = Vec::new();
        encode_message(&hdr, &[], &mut buf);

        let parsed = parse_header(&buf).expect("parse should succeed");
        assert_eq!(parsed.msg_type, DaspMsgType::Hello);
        assert_eq!(parsed.session_id, 0xffff);
        assert_eq!(parsed.seq_num, 0x0000);
        assert_eq!(parsed.version, Some(DASP_VERSION));
        assert_eq!(parsed.remote_id, Some(0x1234));
    }

    // -----------------------------------------------------------------------
    // 3. parse_header — valid DATAGRAM with ack
    // -----------------------------------------------------------------------
    #[test]
    fn test_parse_datagram_with_ack() {
        let mut hdr = empty_header(DaspMsgType::Datagram, 0x0042, 0x0007);
        hdr.ack = Some(0x0005);

        let payload = b"hello sox";
        let mut buf = Vec::new();
        encode_message(&hdr, payload, &mut buf);

        let parsed = parse_header(&buf).expect("parse should succeed");
        assert_eq!(parsed.msg_type, DaspMsgType::Datagram);
        assert_eq!(parsed.session_id, 0x0042);
        assert_eq!(parsed.seq_num, 0x0007);
        assert_eq!(parsed.ack, Some(0x0005));
        assert_eq!(&buf[parsed.payload_offset..], b"hello sox");
    }

    // -----------------------------------------------------------------------
    // 4. build_header roundtrip (encode → parse)
    // -----------------------------------------------------------------------
    #[test]
    fn test_encode_decode_roundtrip() {
        let hdr = DaspHeader {
            session_id: 0x1234,
            seq_num: 0x00ab,
            msg_type: DaspMsgType::Challenge,
            version: None,
            remote_id: Some(0x5678),
            digest_algorithm: None,
            nonce: Some(vec![0xde, 0xad, 0xbe, 0xef]),
            username: None,
            digest: None,
            ideal_max: None,
            abs_max: None,
            ack: None,
            ack_more: None,
            receive_max: None,
            receive_timeout_secs: None,
            error_code: None,
            platform_id: None,
            payload_offset: 0,
        };

        let mut buf = Vec::new();
        encode_message(&hdr, &[], &mut buf);

        let parsed = parse_header(&buf).expect("roundtrip parse");
        assert_eq!(parsed.msg_type, DaspMsgType::Challenge);
        assert_eq!(parsed.session_id, 0x1234);
        assert_eq!(parsed.seq_num, 0x00ab);
        assert_eq!(parsed.remote_id, Some(0x5678));
        assert_eq!(parsed.nonce, Some(vec![0xde, 0xad, 0xbe, 0xef]));
    }

    // -----------------------------------------------------------------------
    // 5. compute_auth_digest matches known test vector
    // -----------------------------------------------------------------------
    #[test]
    fn test_auth_digest_known_vector() {
        // SHA1("admin:pass") is a known value we can compute independently.
        let cred = compute_credentials("admin", "pass");
        let nonce = [0x01, 0x02, 0x03, 0x04];
        let digest = compute_auth_digest(&cred, &nonce);

        // Verify by recomputing manually
        let mut h1 = Sha1::new();
        h1.update(b"admin:pass");
        let cred_check: [u8; 20] = h1.finalize().into();
        assert_eq!(cred, cred_check);

        let mut h2 = Sha1::new();
        h2.update(&cred_check);
        h2.update(&[0x01, 0x02, 0x03, 0x04]);
        let expected: [u8; 20] = h2.finalize().into();
        assert_eq!(digest, expected);
    }

    // -----------------------------------------------------------------------
    // 6. Full handshake: HELLO → CHALLENGE → AUTHENTICATE → WELCOME
    // -----------------------------------------------------------------------
    #[test]
    fn test_full_handshake() {
        // Create server transport
        let mut server = test_transport("admin", "password");
        let server_addr = server.local_addr().unwrap();

        // Create client socket
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_nonblocking(false).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // --- Step 1: Client sends HELLO ---
        let mut hello = empty_header(DaspMsgType::Hello, 0xffff, 0);
        hello.remote_id = Some(0xaaaa);
        hello.version = Some(DASP_VERSION);
        let mut buf = Vec::new();
        encode_message(&hello, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        // Server processes HELLO
        // Set socket to blocking briefly to receive
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let result = server.poll();
        assert!(result.is_none(), "HELLO should not return data");
        assert_eq!(server.session_count(), 1, "session should be created");

        // --- Step 2: Client receives CHALLENGE ---
        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let (len, _) = client.recv_from(&mut recv_buf).expect("receive challenge");
        let challenge = parse_header(&recv_buf[..len]).expect("parse challenge");
        assert_eq!(challenge.msg_type, DaspMsgType::Challenge);
        let server_session_id = challenge.remote_id.expect("should have remote_id");
        let nonce = challenge.nonce.expect("should have nonce");

        // --- Step 3: Client sends AUTHENTICATE ---
        let cred = compute_credentials("admin", "password");
        let digest = compute_auth_digest(&cred, &nonce);

        let mut auth = empty_header(DaspMsgType::Authenticate, server_session_id, 0);
        auth.username = Some("admin".to_string());
        auth.digest = Some(digest.to_vec());
        encode_message(&auth, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        // Server processes AUTHENTICATE
        let result = server.poll();
        assert!(result.is_none(), "AUTHENTICATE should not return data");

        // Verify session is authenticated
        let session = server
            .session(server_session_id)
            .expect("session should exist");
        assert!(session.authenticated, "session should be authenticated");

        // --- Step 4: Client receives WELCOME ---
        let (len, _) = client.recv_from(&mut recv_buf).expect("receive welcome");
        let welcome = parse_header(&recv_buf[..len]).expect("parse welcome");
        assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
        assert!(welcome.remote_id.is_some());

        // Restore non-blocking
        server.socket.set_nonblocking(true).unwrap();
    }

    // -----------------------------------------------------------------------
    // 7. Session expiry after timeout
    // -----------------------------------------------------------------------
    #[test]
    fn test_session_expiry() {
        let mut session = DaspSession::new(1, 2, "127.0.0.1:5000".parse().unwrap(), vec![]);
        session.authenticated = true;
        assert!(!session.is_expired());

        // Manually set last_activity to the past
        session.last_activity = Instant::now() - Duration::from_secs(SESSION_TIMEOUT_SECS + 1);
        assert!(session.is_expired());
    }

    // -----------------------------------------------------------------------
    // 8. MAX_SESSIONS counts authenticated sessions
    // -----------------------------------------------------------------------
    #[test]
    fn a_full_table_of_authenticated_sessions_answers_busy() {
        let (mut server, addr) = tc::server(USER, PASS);
        let clients: Vec<UdpSocket> = (0..MAX_SESSIONS).map(|_| tc::socket()).collect();
        for (i, client) in clients.iter().enumerate() {
            tc::open(&mut server, addr, client, 0x100 + i as u16, USER, PASS);
        }

        let late = tc::socket();
        tc::send(&late, addr, &tc::hello(0x9999));
        server.poll();

        let close = tc::recv(&late);
        assert_eq!(close.msg_type, DaspMsgType::Close);
        assert_eq!(close.error_code, Some(DaspErrorCode::Busy as u16));
        assert_eq!(server.session_count(), MAX_SESSIONS);
    }

    #[test]
    fn hellos_that_never_log_in_do_not_keep_a_client_out() {
        // R-3: four HELLOs used to fill the session table for a minute.
        let (mut server, addr) = tc::server(USER, PASS);
        let idle: Vec<UdpSocket> = (0..MAX_SESSIONS).map(|_| tc::socket()).collect();
        for (i, client) in idle.iter().enumerate() {
            tc::start(&mut server, addr, client, 0x100 + i as u16);
        }

        let client = tc::socket();
        let id = tc::open(&mut server, addr, &client, 0x200, USER, PASS);
        assert!(server.session(id).is_some_and(|s| s.authenticated));
    }

    #[test]
    fn the_handshake_that_waited_longest_gives_way_to_a_new_one() {
        let (mut server, addr) = tc::server(USER, PASS);
        let waiting: Vec<(UdpSocket, u16, Vec<u8>)> = (0..MAX_PENDING_HANDSHAKES)
            .map(|i| {
                let client = tc::socket();
                let (id, nonce) = tc::start(&mut server, addr, &client, 0x100 + i as u16);
                (client, id, nonce)
            })
            .collect();
        // The first one has waited longest, whatever the clock's resolution.
        let (oldest, oldest_id, oldest_nonce) = &waiting[0];
        server.sessions.get_mut(oldest_id).unwrap().created -= Duration::from_secs(1);

        let newcomer = tc::socket();
        let (new_id, nonce) = tc::start(&mut server, addr, &newcomer, 0x200);

        assert_eq!(server.pending_count(), MAX_PENDING_HANDSHAKES);
        assert!(server.session(*oldest_id).is_none(), "the oldest gave way");
        for (_, id, _) in &waiting[1..] {
            assert!(server.session(*id).is_some(), "the others stay");
        }
        // The one that gave way is told nothing, and its login opens nothing.
        assert!(tc::recv_within(oldest, tc::QUIET).is_none());
        let reply = tc::authenticate(&mut server, addr, oldest, *oldest_id, oldest_nonce, PASS);
        assert!(reply.is_none());
        assert_eq!(server.authenticated_count(), 0);
        // The newcomer logs in.
        let welcome = tc::authenticate(&mut server, addr, &newcomer, new_id, &nonce, PASS)
            .expect("a reply to the newcomer");
        assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
    }

    #[test]
    fn a_new_hello_first_drops_the_handshakes_that_ran_out_of_time() {
        let (mut server, addr) = tc::server(USER, PASS);
        let stale: Vec<UdpSocket> = (0..MAX_PENDING_HANDSHAKES).map(|_| tc::socket()).collect();
        for (i, client) in stale.iter().enumerate() {
            tc::start(&mut server, addr, client, 0x100 + i as u16);
        }
        // The table is full, and every handshake in it has run out of time.
        assert_eq!(server.pending_count(), MAX_PENDING_HANDSHAKES);
        for session in server.sessions.values_mut() {
            session.created -= Duration::from_secs(HANDSHAKE_TIMEOUT_SECS + 1);
        }

        let client = tc::socket();
        let (id, _) = tc::start(&mut server, addr, &client, 0x200);

        assert_eq!(server.pending_count(), 1);
        assert!(server.session(id).is_some());
    }

    #[test]
    fn a_handshake_that_is_not_finished_in_time_is_dropped_without_a_reply() {
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();
        let (id, nonce) = tc::start(&mut server, addr, &client, 0x100);

        // A keepalive from its own address is answered but buys no time.
        tc::send(
            &client,
            addr,
            &empty_header(DaspMsgType::Keepalive, id, 0xffff),
        );
        server.poll();
        assert_eq!(tc::recv(&client).msg_type, DaspMsgType::Keepalive);
        server.sessions.get_mut(&id).unwrap().created -=
            Duration::from_secs(HANDSHAKE_TIMEOUT_SECS + 1);
        assert_eq!(server.expired_session_ids(), vec![id]);

        // Too late: a keepalive is not answered any more,
        tc::send(
            &client,
            addr,
            &empty_header(DaspMsgType::Keepalive, id, 0xffff),
        );
        server.poll();
        assert!(tc::recv_within(&client, tc::QUIET).is_none());
        // and the right digest opens nothing and is not answered.
        assert!(tc::authenticate(&mut server, addr, &client, id, &nonce, PASS).is_none());
        assert_eq!(server.session_count(), 0);
    }

    #[test]
    fn cleaning_up_drops_a_late_handshake_silently_and_tells_an_idle_session() {
        let (mut server, addr) = tc::server(USER, PASS);
        let idle = tc::socket();
        let session = tc::open(&mut server, addr, &idle, 0x200, USER, PASS);
        server.sessions.get_mut(&session).unwrap().last_activity -=
            Duration::from_secs(SESSION_TIMEOUT_SECS + 1);
        // Started last: a later HELLO would drop a late handshake by itself.
        let slow = tc::socket();
        let (handshake, _) = tc::start(&mut server, addr, &slow, 0x100);
        server.sessions.get_mut(&handshake).unwrap().created -=
            Duration::from_secs(HANDSHAKE_TIMEOUT_SECS + 1);
        assert_eq!(server.session_count(), 2);

        // Only the session that was open is reported: it held subscriptions.
        assert_eq!(server.cleanup_expired(), vec![session]);

        assert_eq!(server.session_count(), 0);
        assert!(tc::recv_within(&slow, tc::QUIET).is_none());
        let close = tc::recv(&idle);
        assert_eq!(close.msg_type, DaspMsgType::Close);
        assert_eq!(close.error_code, Some(DaspErrorCode::Timeout as u16));
        // Expiry is reported by `expired_session_ids`, not as a close.
        assert!(server.take_closed_sessions().is_empty());
    }

    #[test]
    fn a_keepalive_from_another_address_is_not_answered_and_keeps_nothing_alive() {
        let (mut server, addr) = tc::server(USER, PASS);
        let owner = tc::socket();
        let id = tc::open(&mut server, addr, &owner, 0x100, USER, PASS);
        let quiet_for = Duration::from_secs(30);
        server.sessions.get_mut(&id).unwrap().last_activity -= quiet_for;
        let keepalive = empty_header(DaspMsgType::Keepalive, id, 0xffff);

        let other = tc::socket();
        tc::send(&other, addr, &keepalive);
        server.poll();
        assert!(tc::recv_within(&other, tc::QUIET).is_none());
        assert!(server.session(id).unwrap().last_activity.elapsed() >= quiet_for);

        tc::send(&owner, addr, &keepalive);
        server.poll();
        assert_eq!(tc::recv(&owner).msg_type, DaspMsgType::Keepalive);
        assert!(server.session(id).unwrap().last_activity.elapsed() < quiet_for);
    }

    #[test]
    fn only_a_sessions_own_address_can_close_it() {
        let (mut server, addr) = tc::server(USER, PASS);
        let owner = tc::socket();
        let id = tc::open(&mut server, addr, &owner, 0x100, USER, PASS);
        let close = empty_header(DaspMsgType::Close, id, 0xffff);

        let other = tc::socket();
        tc::send(&other, addr, &close);
        server.poll();
        assert!(server.session(id).is_some_and(|s| s.authenticated));
        assert!(server.take_closed_sessions().is_empty());

        tc::send(&owner, addr, &close);
        server.poll();
        assert!(server.session(id).is_none());
        assert_eq!(server.take_closed_sessions(), vec![id]);
        assert!(server.take_closed_sessions().is_empty(), "reported once");
    }

    #[test]
    fn a_hello_from_a_sessions_address_ends_it_only_when_the_new_one_logs_in() {
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();
        let first = tc::open(&mut server, addr, &client, 0x100, USER, PASS);

        // A HELLO alone, and a login that fails, leave the session open.
        let (second, nonce) = tc::start(&mut server, addr, &client, 0x200);
        assert!(server.session(first).is_some_and(|s| s.authenticated));
        let close = tc::authenticate(&mut server, addr, &client, second, &nonce, "wrong")
            .expect("a reply to the failed login");
        assert_eq!(
            close.error_code,
            Some(DaspErrorCode::NotAuthenticated as u16)
        );
        assert!(server.session(first).is_some_and(|s| s.authenticated));
        assert!(server.take_closed_sessions().is_empty());

        // A login that succeeds takes its place.
        let (third, nonce) = tc::start(&mut server, addr, &client, 0x300);
        let welcome = tc::authenticate(&mut server, addr, &client, third, &nonce, PASS)
            .expect("a reply to the login");
        assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
        assert!(server.session(first).is_none());
        assert!(server.session(third).is_some_and(|s| s.authenticated));
        assert_eq!(server.authenticated_count(), 1);
        assert_eq!(server.take_closed_sessions(), vec![first]);
    }

    #[test]
    fn an_address_that_holds_a_session_can_start_again_when_the_table_is_full() {
        let (mut server, addr) = tc::server(USER, PASS);
        let clients: Vec<UdpSocket> = (0..MAX_SESSIONS).map(|_| tc::socket()).collect();
        for (i, client) in clients.iter().enumerate() {
            tc::open(&mut server, addr, client, 0x100 + i as u16, USER, PASS);
        }

        tc::open(&mut server, addr, &clients[0], 0x200, USER, PASS);

        assert_eq!(server.authenticated_count(), MAX_SESSIONS);
        assert_eq!(server.pending_count(), 0);
    }

    #[test]
    fn of_two_handshakes_after_the_last_place_the_second_is_answered_busy() {
        let (mut server, addr) = tc::server(USER, PASS);
        let clients: Vec<UdpSocket> = (1..MAX_SESSIONS).map(|_| tc::socket()).collect();
        for (i, client) in clients.iter().enumerate() {
            tc::open(&mut server, addr, client, 0x100 + i as u16, USER, PASS);
        }
        let (a, b, c) = (tc::socket(), tc::socket(), tc::socket());
        let (a_id, a_nonce) = tc::start(&mut server, addr, &a, 0x200);
        let (b_id, b_nonce) = tc::start(&mut server, addr, &b, 0x300);
        let (c_id, c_nonce) = tc::start(&mut server, addr, &c, 0x400);

        let welcome = tc::authenticate(&mut server, addr, &a, a_id, &a_nonce, PASS)
            .expect("a reply to the first");
        assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
        let close = tc::authenticate(&mut server, addr, &b, b_id, &b_nonce, PASS)
            .expect("a reply to the second");
        assert_eq!(close.msg_type, DaspMsgType::Close);
        assert_eq!(close.error_code, Some(DaspErrorCode::Busy as u16));

        assert_eq!(server.authenticated_count(), MAX_SESSIONS);
        assert!(server.session(b_id).is_none());

        // A third one is refused too; the two refusals write one line, and
        // it is not the line of refused HELLOs (none was refused here).
        let close = tc::authenticate(&mut server, addr, &c, c_id, &c_nonce, PASS)
            .expect("a reply to the third");
        assert_eq!(close.error_code, Some(DaspErrorCode::Busy as u16));
        assert_eq!(server.auth_busy_log.held_back, 1);
        assert!(server.busy_log.last.is_none());
    }

    #[test]
    fn an_authenticate_sent_again_is_answered_with_welcome_again() {
        // The client's WELCOME was lost; it sends AUTHENTICATE once more.
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();
        let (id, nonce) = tc::start(&mut server, addr, &client, 0x100);
        for _ in 0..2 {
            let welcome = tc::authenticate(&mut server, addr, &client, id, &nonce, PASS)
                .expect("a reply to AUTHENTICATE");
            assert_eq!(welcome.msg_type, DaspMsgType::Welcome);
            assert_eq!(welcome.remote_id, Some(id));
        }
        assert!(server.session(id).is_some_and(|s| s.authenticated));
        assert_eq!(server.authenticated_count(), 1);
        assert!(server.take_closed_sessions().is_empty());
    }

    #[test]
    fn a_wrong_digest_does_not_end_a_session_that_is_open() {
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();
        let (id, nonce) = tc::start(&mut server, addr, &client, 0x100);
        tc::authenticate(&mut server, addr, &client, id, &nonce, PASS).expect("WELCOME");

        let reply = tc::authenticate(&mut server, addr, &client, id, &nonce, "wrong");

        assert!(reply.is_none(), "nothing is sent");
        assert!(server.session(id).is_some_and(|s| s.authenticated));
        assert!(server.take_closed_sessions().is_empty());
    }

    #[test]
    fn handshakes_pushed_out_write_one_warning() {
        let (mut server, addr) = tc::server(USER, PASS);
        let clients: Vec<UdpSocket> = (0..MAX_PENDING_HANDSHAKES + 3)
            .map(|_| tc::socket())
            .collect();
        for (i, client) in clients.iter().enumerate() {
            tc::start(&mut server, addr, client, 0x100 + i as u16);
        }
        assert_eq!(server.pending_count(), MAX_PENDING_HANDSHAKES);
        assert_eq!(server.pushed_out_log.held_back, 2);
    }

    #[test]
    fn hellos_of_another_version_write_one_warning_and_open_nothing() {
        let (mut server, addr) = tc::server(USER, PASS);
        for i in 0..3 {
            let client = tc::socket();
            let mut hello = tc::hello(0x100 + i);
            hello.version = Some(0x0200);
            tc::send(&client, addr, &hello);
            server.poll();
            let close = tc::recv(&client);
            assert_eq!(close.msg_type, DaspMsgType::Close);
            assert_eq!(
                close.error_code,
                Some(DaspErrorCode::IncompatibleVersion as u16)
            );
        }
        assert_eq!(server.session_count(), 0);
        assert_eq!(server.version_log.held_back, 2);
    }

    #[test]
    fn poll_packet_tells_a_packet_it_handled_from_an_empty_socket() {
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();

        // A handshake step, and a packet that is not DASP at all.
        tc::send(&client, addr, &tc::hello(0x100));
        assert_eq!(server.poll_packet(), Polled::Handled);
        let challenge = tc::recv(&client);
        client.send_to(&[0xff], addr).unwrap();
        assert_eq!(server.poll_packet(), Polled::Handled);

        // A request of an open session.
        let id = challenge.remote_id.unwrap();
        let nonce = challenge.nonce.unwrap();
        tc::authenticate(&mut server, addr, &client, id, &nonce, PASS).expect("WELCOME");
        let mut buf = Vec::new();
        encode_message(
            &empty_header(DaspMsgType::Datagram, id, 1),
            b"v\x01",
            &mut buf,
        );
        client.send_to(&buf, addr).unwrap();
        assert_eq!(server.poll_packet(), Polled::Request(id, b"v\x01".to_vec()));

        // Nothing left.
        server
            .socket
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        assert_eq!(server.poll_packet(), Polled::Idle);
    }

    #[test]
    fn a_digest_that_is_missing_short_long_or_wrong_is_not_authenticated() {
        let (mut server, addr) = tc::server(USER, PASS);
        let credentials = compute_credentials(USER, PASS);
        let not_the_digest: [fn(&[u8; 20]) -> Option<Vec<u8>>; 6] = [
            |_| None,
            |_| Some(Vec::new()),
            |right| Some(right[..19].to_vec()),
            |right| Some([right.as_slice(), &[0]].concat()),
            |right| {
                let mut d = right.to_vec();
                d[0] ^= 1;
                Some(d)
            },
            |right| {
                let mut d = right.to_vec();
                d[19] ^= 1;
                Some(d)
            },
        ];
        for (i, wrong) in not_the_digest.iter().enumerate() {
            let client = tc::socket();
            let (id, nonce) = tc::start(&mut server, addr, &client, 0x100 + i as u16);
            let right = compute_auth_digest(&credentials, &nonce);

            let close = tc::authenticate_with(&mut server, addr, &client, id, wrong(&right))
                .unwrap_or_else(|| panic!("case {i}: a reply"));

            assert_eq!(close.msg_type, DaspMsgType::Close, "case {i}");
            assert_eq!(
                close.error_code,
                Some(DaspErrorCode::NotAuthenticated as u16),
                "case {i}"
            );
            assert!(server.session(id).is_none(), "case {i}");
        }
        assert_eq!(server.authenticated_count(), 0);
        // Six failed logins: one line, five held back.
        assert_eq!(server.failed_login_log.held_back, 5);
    }

    #[test]
    fn a_throttle_lets_one_line_through_per_window_and_counts_the_rest() {
        let mut throttle = Throttle::default();
        let start = Instant::now();
        assert_eq!(throttle.allow(start), Some(0));
        assert_eq!(throttle.allow(start + Duration::from_secs(1)), None);
        assert_eq!(
            throttle.allow(start + REFUSAL_LOG_WINDOW - Duration::from_millis(1)),
            None
        );
        assert_eq!(throttle.allow(start + REFUSAL_LOG_WINDOW), Some(2));
        assert_eq!(
            throttle.allow(start + REFUSAL_LOG_WINDOW + Duration::from_secs(1)),
            None
        );
    }

    #[test]
    fn refused_hellos_write_one_warning_not_one_each() {
        let (mut server, addr) = tc::server(USER, PASS);
        let clients: Vec<UdpSocket> = (0..MAX_SESSIONS).map(|_| tc::socket()).collect();
        for (i, client) in clients.iter().enumerate() {
            tc::open(&mut server, addr, client, 0x100 + i as u16, USER, PASS);
        }

        let log = crate::test_log::capture();
        for i in 0..5 {
            let late = tc::socket();
            tc::send(&late, addr, &tc::hello(0x200 + i));
            server.poll();
            assert_eq!(tc::recv(&late).msg_type, DaspMsgType::Close);
        }
        let text = log.finish();

        // One line was let through and four were counted. The count is the
        // transport's own; the captured text only confirms it.
        assert_eq!(server.busy_log.held_back, 4);
        assert!(text.matches("too many sessions").count() <= 1, "{text}");
    }

    #[test]
    fn a_hello_is_logged_at_debug_and_a_login_at_info() {
        let (mut server, addr) = tc::server(USER, PASS);
        let client = tc::socket();

        let log = crate::test_log::capture();
        tc::open(&mut server, addr, &client, 0x100, USER, PASS);
        let text = log.finish();

        // Every line of a kind is at its level. (Not "there is such a line":
        // a callsite another test thread reached while the capture was being
        // installed can stay switched off for the whole run.)
        let at = |what: &str, level: &str| {
            text.lines()
                .filter(|l| l.contains(what))
                .all(|l| l.contains(level))
        };
        assert!(at("HELLO from", "DEBUG"), "{text}");
        assert!(at("authenticated (user", "INFO"), "{text}");
    }

    // -----------------------------------------------------------------------
    // 9. KEEPALIVE response
    // -----------------------------------------------------------------------
    #[test]
    fn test_keepalive_response() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Create a session manually for testing keepalive
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let client_addr = client.local_addr().unwrap();

        let session_id = server.alloc_session_id();
        server.sessions.insert(
            session_id,
            DaspSession::new(session_id, 0x42, client_addr, vec![]),
        );

        // Send keepalive
        let ka = empty_header(DaspMsgType::Keepalive, session_id, 0xffff);
        let mut buf = Vec::new();
        encode_message(&ka, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        server.poll();

        // Client should receive keepalive back
        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let (len, _) = client
            .recv_from(&mut recv_buf)
            .expect("receive keepalive response");
        let resp = parse_header(&recv_buf[..len]).expect("parse keepalive");
        assert_eq!(resp.msg_type, DaspMsgType::Keepalive);
    }

    // -----------------------------------------------------------------------
    // 10. CLOSE removes session
    // -----------------------------------------------------------------------
    #[test]
    fn test_close_removes_session() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_addr = client.local_addr().unwrap();

        let session_id = server.alloc_session_id();
        server.sessions.insert(
            session_id,
            DaspSession::new(session_id, 0x42, client_addr, vec![]),
        );

        assert_eq!(server.session_count(), 1);

        let close = empty_header(DaspMsgType::Close, session_id, 0xffff);
        let mut buf = Vec::new();
        encode_message(&close, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        server.poll();
        assert_eq!(server.session_count(), 0);
    }

    // -----------------------------------------------------------------------
    // 11. Invalid message type handling
    // -----------------------------------------------------------------------
    #[test]
    fn test_invalid_message_type() {
        // Craft a packet with invalid message type 0x0F
        let buf = [0x00, 0x01, 0x00, 0x02, 0xF0]; // type=15, 0 fields
        let result = parse_header(&buf);
        assert!(result.is_none(), "invalid message type should return None");
    }

    // -----------------------------------------------------------------------
    // 12. Packet too short
    // -----------------------------------------------------------------------
    #[test]
    fn test_packet_too_short() {
        assert!(parse_header(&[]).is_none());
        assert!(parse_header(&[0x00]).is_none());
        assert!(parse_header(&[0x00, 0x01, 0x02, 0x03]).is_none());
    }

    // -----------------------------------------------------------------------
    // 13. Authentication failure — wrong password
    // -----------------------------------------------------------------------
    #[test]
    fn test_auth_failure_wrong_password() {
        let mut server = test_transport("admin", "correct");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // Send HELLO
        let mut hello = empty_header(DaspMsgType::Hello, 0xffff, 0);
        hello.remote_id = Some(0xbbbb);
        hello.version = Some(DASP_VERSION);
        let mut buf = Vec::new();
        encode_message(&hello, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();
        server.poll();

        // Receive CHALLENGE
        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let (len, _) = client.recv_from(&mut recv_buf).unwrap();
        let challenge = parse_header(&recv_buf[..len]).unwrap();
        let server_session_id = challenge.remote_id.unwrap();
        let nonce = challenge.nonce.unwrap();

        // Send AUTHENTICATE with WRONG credentials
        let bad_cred = compute_credentials("admin", "wrong");
        let bad_digest = compute_auth_digest(&bad_cred, &nonce);

        let mut auth = empty_header(DaspMsgType::Authenticate, server_session_id, 0);
        auth.username = Some("admin".to_string());
        auth.digest = Some(bad_digest.to_vec());
        encode_message(&auth, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();
        server.poll();

        // Session should be removed
        assert_eq!(server.session_count(), 0);

        // Client should receive CLOSE with NOT_AUTHENTICATED
        let (len, _) = client.recv_from(&mut recv_buf).unwrap();
        let close = parse_header(&recv_buf[..len]).unwrap();
        assert_eq!(close.msg_type, DaspMsgType::Close);
        assert_eq!(
            close.error_code,
            Some(DaspErrorCode::NotAuthenticated as u16)
        );
    }

    // -----------------------------------------------------------------------
    // 14. Datagram delivery after authentication
    // -----------------------------------------------------------------------
    #[test]
    fn test_datagram_delivery() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let client_addr = client.local_addr().unwrap();

        // Create an already-authenticated session
        let session_id = server.alloc_session_id();
        let mut session = DaspSession::new(session_id, 0x42, client_addr, vec![]);
        session.authenticated = true;
        server.sessions.insert(session_id, session);

        // Send a DATAGRAM with SOX payload
        let sox_payload = vec![b'v', 0x01]; // SOX readVersion request
        let dg = empty_header(DaspMsgType::Datagram, session_id, 1);
        let mut buf = Vec::new();
        encode_message(&dg, &sox_payload, &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        let result = server.poll();
        assert!(result.is_some(), "should receive datagram");
        let (sid, payload) = result.unwrap();
        assert_eq!(sid, session_id);
        assert_eq!(payload, sox_payload);
    }

    // -----------------------------------------------------------------------
    // 15. Datagram rejected from unauthenticated session
    // -----------------------------------------------------------------------
    #[test]
    fn test_datagram_rejected_unauthenticated() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        let client_addr = client.local_addr().unwrap();

        let session_id = server.alloc_session_id();
        let session = DaspSession::new(session_id, 0x42, client_addr, vec![]);
        // NOT authenticated
        server.sessions.insert(session_id, session);

        let dg = empty_header(DaspMsgType::Datagram, session_id, 1);
        let mut buf = Vec::new();
        encode_message(&dg, &[0x01, 0x02], &mut buf);
        client.send_to(&buf, server_addr).unwrap();

        let result = server.poll();
        assert!(
            result.is_none(),
            "unauthenticated datagram should be rejected"
        );
    }

    // -----------------------------------------------------------------------
    // 16. send_to_session delivers to correct client
    // -----------------------------------------------------------------------
    #[test]
    fn test_send_to_session() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let client_addr = client.local_addr().unwrap();

        let session_id = server.alloc_session_id();
        let mut session = DaspSession::new(session_id, 0x42, client_addr, vec![]);
        session.authenticated = true;
        server.sessions.insert(session_id, session);

        let payload = b"response data";
        server
            .send_to_session(session_id, payload)
            .expect("send should succeed");

        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let (len, from) = client
            .recv_from(&mut recv_buf)
            .expect("client should receive");
        assert_eq!(from, server_addr);
        let hdr = parse_header(&recv_buf[..len]).unwrap();
        assert_eq!(hdr.msg_type, DaspMsgType::Datagram);
        assert_eq!(hdr.session_id, 0x42); // addressed to client's remote_id
        assert_eq!(&recv_buf[hdr.payload_offset..len], payload);
    }

    // -----------------------------------------------------------------------
    // 17. cleanup_expired removes old sessions
    // -----------------------------------------------------------------------
    #[test]
    fn test_cleanup_expired() {
        let mut server = test_transport("admin", "pass");

        let session_id = server.alloc_session_id();
        let addr: SocketAddr = "127.0.0.1:5555".parse().unwrap();
        let mut session = DaspSession::new(session_id, 0x42, addr, vec![]);
        session.authenticated = true;
        session.last_activity = Instant::now() - Duration::from_secs(SESSION_TIMEOUT_SECS + 10);
        server.sessions.insert(session_id, session);

        assert_eq!(server.session_count(), 1);
        assert_eq!(server.cleanup_expired(), vec![session_id]);
        assert_eq!(server.session_count(), 0);
    }

    // -----------------------------------------------------------------------
    // 18. Encode/parse with string fields (platform_id, username)
    // -----------------------------------------------------------------------
    #[test]
    fn test_string_fields_roundtrip() {
        let mut hdr = empty_header(DaspMsgType::Discover, 0xffff, 0);
        hdr.platform_id = Some("sandstar-rust-1.0".to_string());

        let mut buf = Vec::new();
        encode_message(&hdr, &[], &mut buf);

        let parsed = parse_header(&buf).unwrap();
        assert_eq!(parsed.platform_id.as_deref(), Some("sandstar-rust-1.0"));
    }

    // -----------------------------------------------------------------------
    // 19. Encode/parse with error_code field
    // -----------------------------------------------------------------------
    #[test]
    fn test_error_code_field() {
        let mut hdr = empty_header(DaspMsgType::Close, 0x1234, 0xffff);
        hdr.error_code = Some(DaspErrorCode::NotAuthenticated as u16);

        let mut buf = Vec::new();
        encode_message(&hdr, &[], &mut buf);

        let parsed = parse_header(&buf).unwrap();
        assert_eq!(parsed.msg_type, DaspMsgType::Close);
        assert_eq!(parsed.error_code, Some(0xe4));
    }

    // -----------------------------------------------------------------------
    // 20. Duplicate HELLO from same address replaces pending session
    // -----------------------------------------------------------------------
    #[test]
    fn test_duplicate_hello_replaces_session() {
        let mut server = test_transport("admin", "pass");
        let server_addr = server.local_addr().unwrap();
        server.socket.set_nonblocking(false).unwrap();
        server
            .socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();

        // First HELLO
        let mut hello = empty_header(DaspMsgType::Hello, 0xffff, 0);
        hello.remote_id = Some(0x1111);
        hello.version = Some(DASP_VERSION);
        let mut buf = Vec::new();
        encode_message(&hello, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();
        server.poll();
        let mut recv_buf = [0u8; RECV_BUF_SIZE];
        let _ = client.recv_from(&mut recv_buf); // consume challenge

        assert_eq!(server.session_count(), 1);

        // Second HELLO from same address
        hello.remote_id = Some(0x2222);
        encode_message(&hello, &[], &mut buf);
        client.send_to(&buf, server_addr).unwrap();
        server.poll();

        // Should still be only 1 session (old one replaced)
        assert_eq!(server.session_count(), 1);
    }
}
