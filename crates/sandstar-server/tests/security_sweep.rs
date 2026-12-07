//! Hostile-input sweep over the 8085 app (S-97).
//!
//! The release profile aborts on panic, so one panic on a request path is a
//! service outage. These tests throw malformed, oversized and random input
//! at every write route, at the query parsers and at the four WebSocket
//! endpoints, and check that:
//! - nothing panics (a panic hook records every panic in this process,
//!   including the ones tokio would swallow in a connection task);
//! - no request hangs;
//! - no handler answers 500;
//! - the server still answers `/health` afterwards.
//!
//! The random part is seeded, so a failure repeats. It is a sweep, not a
//! proof: an input shape the generator never builds is not covered.

use std::sync::{Mutex, Once};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use sandstar_server::auth::AuthStore;
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;
use tower::ServiceExt;

#[allow(dead_code)]
mod common;

const TOKEN: &str = "s97-sweep-token";

// ── Panic recording ────────────────────────────────────────

static PANICS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static HOOK: Once = Once::new();

/// Record every panic in the code under test. Tokio catches a panic in a spawned
/// task, so without this a panicking connection task would pass unseen.
fn record_panics() {
    HOOK.call_once(|| {
        let previous = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // A failed assertion in this file is the test reporting, not the
            // server panicking; only panics from the code under test count.
            let in_this_file = info
                .location()
                .is_some_and(|l| l.file().ends_with("security_sweep.rs"));
            if !in_this_file {
                if let Ok(mut list) = PANICS.lock() {
                    list.push(info.to_string());
                }
            }
            previous(info);
        }));
    });
}

fn assert_no_panics(context: &str) {
    let list = PANICS.lock().map(|l| l.clone()).unwrap_or_default();
    assert!(
        list.is_empty(),
        "{context}: panics recorded:\n{}",
        list.join("\n")
    );
}

// ── Seeded generator ───────────────────────────────────────

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len())]
    }
    fn bytes(&mut self, max: usize) -> Vec<u8> {
        let n = self.below(max + 1);
        (0..n).map(|_| self.next() as u8).collect()
    }
}

fn nested(depth: usize) -> Value {
    let mut v = json!(1);
    for _ in 0..depth {
        v = json!([v]);
    }
    v
}

/// A value a field parser is unlikely to expect.
fn hostile_value(rng: &mut Rng) -> Value {
    use base64::Engine as _;
    match rng.below(26) {
        0 => Value::Null,
        1 => json!(true),
        2 => json!(-1),
        3 => json!(0),
        4 => json!(255),
        5 => json!(256),
        6 => json!(65535),
        7 => json!(65536),
        8 => json!(u64::MAX),
        9 => json!(i64::MIN),
        10 => json!(1e308),
        11 => json!(-1e308),
        12 => json!(0.5),
        13 => json!(""),
        14 => json!("x"),
        15 => json!("NaN"),
        16 => json!("ğüş🙂\u{0}\u{7f}é"),
        17 => json!("a".repeat(70_000)),
        18 => nested(60),
        19 => json!({"a": {"b": [1, "x", null]}}),
        20 => json!((0..3000).collect::<Vec<u32>>()),
        21 => json!(base64::engine::general_purpose::STANDARD.encode(rng.bytes(64))),
        22 => json!([-1, 70_000, "x", null, 1.5]),
        23 => json!("../../../../etc/passwd"),
        24 => json!(rng.below(300)),
        _ => json!(String::from_utf8_lossy(&rng.bytes(40)).into_owned()),
    }
}

/// Field names the four WebSocket dialects read.
const FIELDS: &[&str] = &[
    "id",
    "op",
    "msgType",
    "type",
    "replyNum",
    "compId",
    "slotId",
    "slot",
    "value",
    "name",
    "parentId",
    "kitId",
    "typeId",
    "kit",
    "what",
    "argument",
    "configProps",
    "fromCompId",
    "fromSlotId",
    "toCompId",
    "toSlotId",
    "from",
    "to",
    "x",
    "y",
    "children",
    "tags",
    "key",
    "filter",
    "limit",
    "format",
    "watchId",
    "ids",
    "pollInterval",
    "close",
    "token",
    "username",
    "handshakeToken",
    "proof",
    "dis",
    "nodeId",
    "versions",
    "capabilities",
    "stringTable",
    "nameTable",
    "fromVersion",
    "toVersion",
    "points",
    "version",
    "timestamp",
    "load",
    "wantFrom",
    "address",
    "queryId",
    "results",
    "compIds",
    "comps",
    "index",
];

struct Dialect {
    path: &'static str,
    /// The field that names the operation and the values it takes.
    op_field: &'static str,
    ops: &'static [&'static str],
    /// Sent first on every connection (roxWarp expects a hello).
    opening: Option<&'static str>,
}

const DIALECTS: &[Dialect] = &[
    Dialect {
        path: "/api/ws",
        op_field: "op",
        ops: &[
            "auth",
            "hello",
            "authenticate",
            "subscribe",
            "unsubscribe",
            "refresh",
            "ping",
            "nope",
        ],
        opening: None,
    },
    Dialect {
        path: "/api/rows",
        op_field: "op",
        ops: &[
            "readTree",
            "readComp",
            "writeSlot",
            "addComp",
            "deleteComp",
            "rename",
            "addLink",
            "deleteLink",
            "updatePos",
            "invoke",
            "nameTable",
            "palette",
            "subscribe",
            "unsubscribe",
            "readTags",
            "setTags",
            "deleteTag",
            "setFormat",
            "version",
            "versionExt",
            "reorder",
            "query",
            "closeWatch",
            "nope",
        ],
        opening: None,
    },
    Dialect {
        path: "/live",
        op_field: "msgType",
        ops: &[
            "v", "y", "c", "w", "a", "d", "n", "o", "l", "i", "s", "u", "r", "f", "q", "k", "b",
            "z", "p", "e", "t", "x", "!", "P", "ğ", "vv", "",
        ],
        opening: None,
    },
    Dialect {
        path: "/roxwarp",
        op_field: "type",
        ops: &[
            "warp:hello",
            "warp:welcome",
            "warp:delta",
            "warp:fullReq",
            "warp:full",
            "warp:heartbeat",
            "warp:versions",
            "warp:deltaReq",
            "warp:join",
            "warp:leave",
            "warp:ack",
            "warp:query",
            "warp:queryResult",
            "warp:nope",
        ],
        opening: Some(r#"{"type":"warp:hello","nodeId":"sweep","versions":{}}"#),
    },
];

fn hostile_message(rng: &mut Rng, dialect: &Dialect) -> Message {
    match rng.below(12) {
        0 => return Message::Binary(rng.bytes(300).into()),
        1 => {
            return Message::Text(String::from_utf8_lossy(&rng.bytes(200)).into_owned().into());
        }
        _ => {}
    }
    let mut obj = serde_json::Map::new();
    obj.insert(dialect.op_field.to_string(), json!(*rng.pick(dialect.ops)));
    for _ in 0..rng.below(9) {
        obj.insert(rng.pick(FIELDS).to_string(), hostile_value(rng));
    }
    // Plausible small ids now and then, so handlers get past the first check.
    for key in ["compId", "slotId", "replyNum", "parentId", "id"] {
        if rng.below(3) == 0 {
            obj.insert(key.to_string(), json!(rng.below(12)));
        }
    }
    let mut text = Value::Object(obj).to_string();
    if rng.below(6) == 0 {
        // Cut the frame short, on a character boundary.
        let mut cut = rng.below(text.len() + 1);
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
    }
    if rng.below(10) == 0 {
        // The same JSON as a binary frame (roxWarp takes MessagePack there).
        return Message::Binary(text.into_bytes().into());
    }
    Message::Text(text.into())
}

// ── Server ─────────────────────────────────────────────────

async fn serve() -> (String, tokio::task::JoinHandle<()>) {
    // Auth off and the peer WebSocket mounted: this sweep is about the
    // message parsers; the gates are covered by `route_inventory.rs`.
    let (app, task) = common::full_app(AuthStore::new(), true);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("127.0.0.1:{}", addr.port()), task)
}

async fn health(host: &str) -> u16 {
    let client = reqwest::Client::new();
    let resp = tokio::time::timeout(
        Duration::from_secs(10),
        client.get(format!("http://{host}/health")).send(),
    )
    .await
    .expect("/health timed out: the server stopped answering")
    .expect("/health failed: the server is gone");
    resp.status().as_u16()
}

/// Send `count` hostile frames to one endpoint, reconnecting whenever the
/// server closes the connection. Returns (frames sent, replies read,
/// connections opened).
async fn sweep_endpoint(
    host: &str,
    dialect: &Dialect,
    seed: u64,
    count: usize,
) -> (usize, usize, usize) {
    let mut rng = Rng(seed);
    let url = format!("ws://{host}{}", dialect.path);
    let (mut sent, mut replies, mut connections) = (0, 0, 0);
    while sent < count {
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(&url),
        )
        .await
        .unwrap_or_else(|_| panic!("{}: connect timed out after {sent} frames", dialect.path))
        .unwrap_or_else(|e| panic!("{}: connect failed after {sent} frames: {e}", dialect.path));
        connections += 1;
        if let Some(opening) = dialect.opening {
            if rng.below(4) != 0 {
                let _ = ws.send(Message::Text(opening.into())).await;
            }
        }
        // A burst on one connection, then drain what came back.
        for _ in 0..(1 + rng.below(40)) {
            if sent >= count {
                break;
            }
            sent += 1;
            if ws.send(hostile_message(&mut rng, dialect)).await.is_err() {
                break;
            }
        }
        while let Ok(Some(Ok(_))) = tokio::time::timeout(Duration::from_millis(30), ws.next()).await
        {
            replies += 1;
        }
        let _ = ws.close(None).await;
    }
    (sent, replies, connections)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn websocket_endpoints_survive_hostile_frames() {
    record_panics();
    let (host, _task) = serve().await;
    assert_eq!(health(&host).await, 200);
    for (i, dialect) in DIALECTS.iter().enumerate() {
        let seed = 0x5EED_0000_0000_0001 + i as u64;
        let (sent, replies, connections) = sweep_endpoint(&host, dialect, seed, 3000).await;
        eprintln!(
            "{}: seed {seed:#x}, {sent} frames, {replies} replies, {connections} connections",
            dialect.path
        );
        assert_eq!(
            health(&host).await,
            200,
            "{} left the server unhealthy",
            dialect.path
        );
        assert_no_panics(dialect.path);
    }
}

// ── Request bodies and queries ─────────────────────────────

/// (method, path) of every state-changing route, with a concrete path.
const WRITES: &[(&str, &str)] = &[
    ("POST", "/api/pointWrite"),
    ("POST", "/api/pollNow"),
    ("POST", "/api/reload"),
    ("POST", "/api/watchSub"),
    ("POST", "/api/watchUnsub"),
    ("POST", "/api/watchPoll"),
    ("POST", "/api/hisRead"),
    ("POST", "/api/nav"),
    ("POST", "/api/invokeAction"),
    ("POST", "/api/auth"),
    ("POST", "/api/drivers"),
    ("DELETE", "/api/drivers/x"),
    ("POST", "/api/drivers/x/open"),
    ("POST", "/api/drivers/localIo/ping"),
    ("POST", "/api/drivers/localIo/message"),
    ("POST", "/api/drivers/localIo/write"),
    ("POST", "/api/syncCur"),
    ("POST", "/api/sox/comp"),
    ("DELETE", "/api/sox/comp/1"),
    ("PUT", "/api/sox/comp/1/name"),
    ("PUT", "/api/sox/comp/1/slot/0"),
    ("POST", "/api/sox/comp/1/invoke/0"),
    ("POST", "/api/sox/link"),
    ("DELETE", "/api/sox/link"),
    ("PUT", "/api/sox/comp/1/pos"),
    ("PUT", "/api/sox/comp/1/reorder"),
    ("PUT", "/file/s97-probe.txt"),
    ("PUT", "/api/tags/1"),
    ("DELETE", "/api/tags/1/k"),
    ("PUT", "/api/alerts/config"),
    ("POST", "/api/alerts/recipients"),
    ("DELETE", "/api/alerts/recipients/a%40b.c"),
    ("POST", "/api/cluster/query"),
];

fn fixed_bodies() -> Vec<Vec<u8>> {
    let mut bodies: Vec<Vec<u8>> = [
        "",
        "null",
        "[]",
        "\"x\"",
        "0",
        "{}",
        "{",
        r#"{"channel":"x","value":"y","level":"z"}"#,
        r#"{"channel":1113,"value":1e308,"level":16}"#,
        r#"{"channel":1113,"value":-1e308,"level":16,"duration":-1}"#,
        r#"{"channel":1113,"value":1e999,"level":16}"#,
        r#"{"channel":1113,"value":"NaN","level":16}"#,
        r#"{"channel":1113,"value":null,"level":16}"#,
        r#"{"channel":1113,"value":1.0,"level":0}"#,
        r#"{"channel":1113,"value":1.0,"level":18}"#,
        r#"{"channel":1113,"value":1.0,"level":255}"#,
        r#"{"channel":1113,"value":1.0,"level":-1}"#,
        r#"{"channel":1113,"value":1.0,"level":16,"duration":1e308}"#,
        r#"{"channel":1113,"value":1.0,"level":16,"duration":"1e9s"}"#,
        r#"{"channel":4294967296,"value":1.0,"level":16}"#,
        r#"{"channel":-1,"value":1.0,"level":16}"#,
        r#"{"a":1,"a":2,"a":{"a":[]}}"#,
        r#"{"name":"../../etc/passwd","path":"C:\\Windows\\win.ini"}"#,
        r#"{"filter":"((((((((((((((((((((point"}"#,
    ]
    .iter()
    .map(|s| s.as_bytes().to_vec())
    .collect();
    // The demo engine's outputs (2001 digital, 2002 PWM): these reach the
    // write path instead of stopping at "not an output".
    for channel in [2001, 2002] {
        for value in ["1e308", "-1e308", "3.5e38", "1e-320", "-0.0", "null"] {
            for level in [1, 8, 16, 17] {
                for extra in [
                    "",
                    ",\"duration\":-1",
                    ",\"duration\":1e308",
                    ",\"duration\":0.001",
                ] {
                    bodies.push(
                        format!(
                            "{{\"channel\":{channel},\"value\":{value},\"level\":{level}{extra}}}"
                        )
                        .into_bytes(),
                    );
                }
            }
        }
    }
    // Not UTF-8.
    bodies.push(b"{\"name\":\"\xff\xfe\xc3\x28\"}".to_vec());
    // Deep nesting: a parser without a depth limit overflows the stack.
    bodies.push([vec![b'['; 200_000], vec![b']'; 200_000]].concat());
    bodies.push("{\"a\":".repeat(100_000).into_bytes());
    // Just under the 1 MiB body limit, and over it.
    bodies.push(format!("{{\"name\":\"{}\"}}", "a".repeat(1_000_000)).into_bytes());
    bodies.push(vec![b'a'; 1_200_000]);
    bodies
}

async fn send_full(
    app: &Router,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> (StatusCode, String) {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {TOKEN}"));
    if let Some(ct) = content_type {
        req = req.header("content-type", ct);
    }
    let req = req.body(Body::from(body)).unwrap();
    let resp = tokio::time::timeout(Duration::from_secs(20), app.clone().oneshot(req))
        .await
        .unwrap_or_else(|_| panic!("{method} {path} did not answer in 20 s"))
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), 4096)
        .await
        .unwrap_or_default();
    let text: String = String::from_utf8_lossy(&bytes).chars().take(160).collect();
    (status, text)
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    content_type: Option<&str>,
    body: Vec<u8>,
) -> StatusCode {
    send_full(app, method, path, content_type, body).await.0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn write_routes_survive_hostile_bodies() {
    record_panics();
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let mut rng = Rng(0x5EED_0000_0000_0101);
    let mut bodies = fixed_bodies();
    for _ in 0..40 {
        let mut obj = serde_json::Map::new();
        for _ in 0..(1 + rng.below(8)) {
            let key = *rng.pick(&[
                "channel",
                "value",
                "level",
                "duration",
                "who",
                "id",
                "name",
                "type",
                "kit",
                "parent",
                "parentId",
                "from",
                "to",
                "fromSlot",
                "toSlot",
                "x",
                "y",
                "children",
                "tags",
                "email",
                "filter",
                "limit",
                "watchId",
                "ids",
                "range",
                "action",
                "config",
                "driverType",
                "address",
                "port",
                "host",
                "topic",
                "username",
                "data",
            ]);
            obj.insert(key.to_string(), hostile_value(&mut rng));
        }
        bodies.push(Value::Object(obj).to_string().into_bytes());
    }
    for _ in 0..10 {
        bodies.push(rng.bytes(400));
    }

    let mut bad = Vec::new();
    let mut seen = std::collections::BTreeMap::<u16, usize>::new();
    for (method, path) in WRITES {
        for (i, body) in bodies.iter().enumerate() {
            for ct in [Some("application/json"), Some("text/zinc"), None] {
                let (s, text) = send_full(&app, method, path, ct, body.clone()).await;
                *seen.entry(s.as_u16()).or_default() += 1;
                // 503: `PUT /file/*` with no file root, and an engine that
                // refuses; 500 is a handler that did not expect its input.
                if s == StatusCode::INTERNAL_SERVER_ERROR && !known_wrong_status(path, &text) {
                    bad.push(format!("{method} {path} body#{i} ({ct:?}) -> {s} {text}"));
                }
            }
        }
        assert_no_panics(path);
    }
    eprintln!("statuses: {seen:?}");
    assert!(
        bad.is_empty(),
        "handlers that answered 500:\n{}",
        bad.join("\n")
    );
    assert_eq!(
        send(&app, "GET", "/health", None, Vec::new()).await,
        StatusCode::OK
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn read_routes_survive_hostile_paths_and_queries() {
    record_panics();
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let deep = "(".repeat(20_000);
    let long = "a".repeat(60_000);
    let filters = [
        "",
        "point",
        "point and",
        "and",
        "not",
        "not not not",
        "a==",
        "a==\"",
        "a==\"x",
        "a<1e999",
        "a==NaN",
        "a->b->c->",
        "->",
        "a==@",
        "@",
        "a==`",
        "((point)",
        "point))",
        "a==1.2.3",
        "%C5%9F%F0%9F%99%82==1",
        "%FF%FE",
        "%00",
        "a%20or%20",
        "id==@p:demo:r:x",
        "a==-",
        "a==1e",
        "a==\"%5C",
        "channel==99999999999999999999",
        deep.as_str(),
        long.as_str(),
    ];
    let mut paths: Vec<String> = Vec::new();
    for f in filters {
        paths.push(format!("/api/read?filter={f}"));
        paths.push(format!("/api/read?id={f}"));
        paths.push(format!("/api/tags?filter={f}"));
    }
    for tail in [
        "x",
        "-1",
        "0",
        "99999999999999999999",
        "1.5",
        "%FF",
        "%00",
        "..%2f..%2fetc%2fpasswd",
        "1113?duration=-1",
        "1113?duration=1e999",
        "1113?start=x&end=y",
        "1113?limit=-1",
        "1113?limit=99999999999999999999",
        "1113?duration=NaN",
    ] {
        paths.push(format!("/api/history/{tail}"));
        paths.push(format!("/api/pointWrite?channel={tail}"));
        paths.push(format!("/api/pointWrite?id={tail}"));
        paths.push(format!("/api/sox/comp/{tail}"));
        paths.push(format!("/api/tags/{tail}"));
        paths.push(format!("/api/drivers/{tail}/status"));
        paths.push(format!("/api/drivers/{tail}/learn"));
        paths.push(format!("/file/{tail}"));
        paths.push(format!("/live/sedonaState?{tail}"));
    }
    for p in [
        "/file/..%2f..%2f..%2fetc/passwd",
        "/file/%2e%2e/%2e%2e/etc/passwd",
        "/file//etc/passwd",
        "/file/C:%5CWindows%5Cwin.ini",
        "/file/sedona/../../x",
        "/api/read?filter=point&limit=-1",
        "/api/read?limit=99999999999999999999",
        "/api/polls?x=%FF",
        "/metrics?%00",
        "/api/alerts/history?limit=-1",
        "/api/alerts/history?limit=1e999",
    ] {
        paths.push(p.to_string());
    }

    let mut bad = Vec::new();
    for path in &paths {
        // A path the URI parser refuses never reaches the router.
        if path.parse::<axum::http::Uri>().is_err() {
            continue;
        }
        let (s, text) = send_full(&app, "GET", path, None, Vec::new()).await;
        let route = path.split('?').next().unwrap_or(path);
        if s == StatusCode::INTERNAL_SERVER_ERROR && !known_wrong_status(route, &text) {
            let shown: String = path.chars().take(80).collect();
            bad.push(format!("GET {shown} -> {s} {text}"));
        }
    }
    assert_no_panics("read routes");
    assert!(
        bad.is_empty(),
        "handlers that answered 500:\n{}",
        bad.join("\n")
    );
    assert_eq!(
        send(&app, "GET", "/health", None, Vec::new()).await,
        StatusCode::OK
    );
}

/// 500 answers that are a wrong status code, not a broken handler (R-75).
/// `the_known_wrong_status_codes_are_fixed` below fails until they are fixed;
/// remove an entry here together with its fix.
fn known_wrong_status(path: &str, text: &str) -> bool {
    // No config directory in this harness; on the device reload has one.
    (path == "/api/reload" && text.contains("demo mode"))
        // A write to an input channel is the caller's mistake: 4xx.
        || (path == "/api/pointWrite" && text.contains("write not supported"))
        // An unknown driver id is 404.
        || (path.ends_with("/learn") && text.contains("not found"))
}

#[tokio::test]
#[ignore = "R-75: wrong status codes and the negative write duration, not fixed yet"]
async fn the_known_wrong_status_codes_are_fixed() {
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let json = Some("application/json");
    assert_eq!(
        send(&app, "GET", "/api/drivers/nope/learn", None, Vec::new()).await,
        StatusCode::NOT_FOUND
    );
    let to_input = br#"{"channel":1113,"value":1.0,"level":16}"#.to_vec();
    let s = send(&app, "POST", "/api/pointWrite", json, to_input).await;
    assert!(s.is_client_error(), "write to an input channel -> {s}");
    // Today a negative duration is taken as "no expiry".
    let negative = br#"{"channel":2002,"value":0.5,"level":16,"duration":-5}"#.to_vec();
    assert_eq!(
        send(&app, "POST", "/api/pointWrite", json, negative).await,
        StatusCode::BAD_REQUEST
    );
}
