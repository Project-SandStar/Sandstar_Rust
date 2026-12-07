//! Route inventory tied to the source (S-97).
//!
//! Reads every `.route("...", ...)` call under `src/` and checks that each
//! (method, path) is listed in `ROUTES` with the gate it sits behind. A new
//! route that is not classified here fails `every_route_in_the_source_is_classified`,
//! so it cannot be added outside the auth layer unnoticed.
//!
//! The classification is then checked against the running app:
//! - `Bearer`: no credential gets 401;
//! - `Editor`: no credential gets 401;
//! - `Public`: no credential does not get 401;
//! - `SelfAuth`: reachable, the handler does its own check;
//! - `NotMounted`: not part of the default 8085 app (see each entry).
//!
//! Limitation: the scan sees routes written as `.route("<literal>", ...)`.
//! A path built at run time, or a `nest`/`fallback`, is not seen;
//! `no_router_uses_nest_or_fallback_service` fails if one appears.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use sandstar_server::auth::AuthStore;
use tower::ServiceExt;

#[allow(dead_code)]
mod common;

const TOKEN: &str = "s97-test-token";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Gate {
    /// `require_auth`: bearer token or SCRAM session token in the header.
    Bearer,
    /// `require_upgrade_auth` / `require_write_auth`: bearer or session
    /// cookie, plus the Origin check.
    Editor,
    /// No gate, by decision: read-only data.
    Public,
    /// The handler authenticates by itself (SCRAM exchange, WS token).
    SelfAuth,
    /// Not in the default 8085 app; the reason is next to the entry.
    NotMounted,
}

use Gate::*;

/// Every route in the source: (method, path as written, gate).
const ROUTES: &[(&str, &str, Gate)] = &[
    // rest/mod.rs — public reads
    ("GET", "/", Public),
    ("GET", "/api/about", Public),
    ("GET", "/api/ops", Public),
    ("GET", "/api/formats", Public),
    ("GET", "/api/read", Public),
    ("GET", "/api/status", Public),
    ("GET", "/health", Public),
    ("GET", "/api/metrics", Public),
    ("GET", "/metrics", Public),
    ("GET", "/api/diagnostics", Public),
    ("GET", "/api/channels", Public),
    ("GET", "/api/polls", Public),
    ("GET", "/api/tables", Public),
    ("GET", "/api/pointWrite", Public),
    ("GET", "/api/history/{channel}", Public),
    // rest/mod.rs — SCRAM exchange and the Haystack WebSocket
    ("POST", "/api/auth", SelfAuth),
    ("GET", "/api/ws", SelfAuth),
    // rest/mod.rs — Haystack writes
    ("POST", "/api/pointWrite", Bearer),
    ("POST", "/api/pollNow", Bearer),
    ("POST", "/api/reload", Bearer),
    ("POST", "/api/watchSub", Bearer),
    ("POST", "/api/watchUnsub", Bearer),
    ("POST", "/api/watchPoll", Bearer),
    ("POST", "/api/hisRead", Bearer),
    ("POST", "/api/nav", Bearer),
    ("POST", "/api/invokeAction", Bearer),
    // rest/mod.rs — editor endpoints
    ("GET", "/api/rows", Editor),
    ("GET", "/live", Editor),
    ("GET", "/live/sedonaState", Editor),
    // rest/mod.rs — cluster
    ("GET", "/api/cluster/status", Public),
    ("POST", "/api/cluster/query", Bearer),
    // Peer WebSocket: on 8085 only with `--cluster-insecure`; otherwise on
    // the cluster port behind mTLS (`main.rs`, R-54).
    ("GET", "/roxwarp", NotMounted),
    // drivers/mod.rs
    ("GET", "/api/drivers", Public),
    ("GET", "/api/drivers/{id}/status", Public),
    ("GET", "/api/drivers/{id}/learn", Public),
    ("POST", "/api/drivers", Bearer),
    ("DELETE", "/api/drivers/{id}", Bearer),
    ("POST", "/api/drivers/{id}/open", Bearer),
    ("POST", "/api/drivers/{id}/close", Bearer),
    ("POST", "/api/drivers/{id}/ping", Bearer),
    ("POST", "/api/drivers/{id}/message", Bearer),
    ("POST", "/api/drivers/{id}/write", Bearer),
    ("POST", "/api/syncCur", Bearer),
    // rest/sox_api.rs
    ("GET", "/api/sox/tree", Editor),
    ("GET", "/api/sox/comp/{id}", Editor),
    ("GET", "/api/sox/palette", Editor),
    ("GET", "/api/sox/names", Editor),
    ("POST", "/api/sox/comp", Bearer),
    ("DELETE", "/api/sox/comp/{id}", Bearer),
    ("PUT", "/api/sox/comp/{id}/name", Bearer),
    ("PUT", "/api/sox/comp/{id}/slot/{idx}", Bearer),
    ("POST", "/api/sox/comp/{id}/invoke/{slot}", Bearer),
    ("POST", "/api/sox/link", Bearer),
    ("DELETE", "/api/sox/link", Bearer),
    ("PUT", "/api/sox/comp/{id}/pos", Bearer),
    ("PUT", "/api/sox/comp/{id}/reorder", Bearer),
    // rest/file_ops.rs
    ("GET", "/file/{*path}", Editor),
    ("PUT", "/file/{*path}", Editor),
    // rest/library.rs — read-only stubs for the editor (S-33)
    ("GET", "/library/", Public),
    ("GET", "/tags", Public),
    // rest/editor_assets.rs — static editor page
    ("GET", "/editor", Public),
    // rest/tags.rs
    ("GET", "/api/tags", Public),
    ("GET", "/api/tags/stats", Public),
    ("GET", "/api/tags/{comp_id}", Public),
    ("PUT", "/api/tags/{comp_id}", Bearer),
    ("DELETE", "/api/tags/{comp_id}/{key}", Bearer),
    // alerts.rs
    ("GET", "/api/alerts/config", Public),
    ("GET", "/api/alerts/recipients", Public),
    ("GET", "/api/alerts/active", Public),
    ("GET", "/api/alerts/history", Public),
    ("PUT", "/api/alerts/config", Bearer),
    ("POST", "/api/alerts/recipients", Bearer),
    ("DELETE", "/api/alerts/recipients/{email}", Bearer),
    ("POST", "/api/alerts/test", Bearer),
    // rest/sim.rs — only in the `simulator-hal` build, never on the device.
    ("GET", "/api/sim/state", NotMounted),
    ("GET", "/api/sim/outputs", NotMounted),
    ("POST", "/api/sim/inject", NotMounted),
    ("POST", "/api/sim/scenario", NotMounted),
];

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn src_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("src")
}

/// The text of one call's arguments: from just after `(` to its matching `)`.
fn call_args(text: &str) -> &str {
    let mut depth = 1usize;
    let mut in_str = false;
    let mut escaped = false;
    for (i, c) in text.char_indices() {
        if in_str {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '"' => in_str = false,
                _ => {}
            }
            continue;
        }
        match c {
            '"' => in_str = true,
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return &text[..i];
                }
            }
            _ => {}
        }
    }
    text
}

/// Every `(method, path)` registered with `.route("<literal>", ...)`.
fn source_routes() -> BTreeSet<(String, String)> {
    let mut files = Vec::new();
    rust_files(&src_dir(), &mut files);
    let mut found = BTreeSet::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let mut rest = text.as_str();
        while let Some(at) = rest.find(".route(") {
            rest = &rest[at + ".route(".len()..];
            let args = call_args(rest);
            let Some(after_quote) = args.trim_start().strip_prefix('"') else {
                // Not an axum route (e.g. the BACnet `inbound.route(data, ..)`).
                continue;
            };
            let Some(end) = after_quote.find('"') else {
                continue;
            };
            let path = &after_quote[..end];
            if !path.starts_with('/') {
                continue;
            }
            let handlers = &after_quote[end..];
            let mut methods = Vec::new();
            for (name, method) in [
                ("get(", "GET"),
                ("post(", "POST"),
                ("put(", "PUT"),
                ("delete(", "DELETE"),
                ("patch(", "PATCH"),
            ] {
                // `get(` must start a word: not `target(` or `.widget(`.
                let hit = handlers.match_indices(name).any(|(i, _)| {
                    handlers[..i]
                        .chars()
                        .next_back()
                        .is_none_or(|c| !c.is_alphanumeric() && c != '_')
                });
                if hit {
                    methods.push(method);
                }
            }
            if methods.is_empty() {
                // A method router held in a variable: `.route("/editor", index_route)`.
                methods.push("GET");
            }
            for m in methods {
                found.insert((m.to_string(), path.to_string()));
            }
        }
    }
    found
}

#[test]
fn every_route_in_the_source_is_classified() {
    let source = source_routes();
    assert!(
        source.len() > 60,
        "the scan found only {} routes; the scanner is broken",
        source.len()
    );
    let listed: BTreeSet<(String, String)> = ROUTES
        .iter()
        .map(|(m, p, _)| (m.to_string(), p.to_string()))
        .collect();
    assert_eq!(listed.len(), ROUTES.len(), "ROUTES has a duplicate entry");

    let unclassified: Vec<_> = source.difference(&listed).collect();
    assert!(
        unclassified.is_empty(),
        "routes in the source that ROUTES does not classify (decide the auth \
         gate, then add them): {unclassified:?}"
    );
    let gone: Vec<_> = listed.difference(&source).collect();
    assert!(
        gone.is_empty(),
        "ROUTES entries with no route in the source: {gone:?}"
    );
}

#[test]
fn no_router_uses_nest_or_fallback_service() {
    let mut files = Vec::new();
    rust_files(&src_dir(), &mut files);
    let mut hits = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for needle in [".nest(", ".nest_service(", ".fallback("] {
            // `rest/editor_assets.rs` serves the built editor's static files
            // under `/editor/` with `nest_service`, and only when
            // `SANDSTAR_WEB_DIR` is set. Public by decision, like `/editor`.
            let known = needle == ".nest_service(" && file.ends_with("rest/editor_assets.rs");
            if text.contains(needle) && !known {
                hits.push(format!("{} uses {needle}", file.display()));
            }
        }
    }
    assert!(
        hits.is_empty(),
        "routes this inventory cannot see: {hits:?}"
    );
}

/// A concrete request path for a route pattern.
fn concrete(pattern: &str) -> String {
    pattern
        .split('/')
        .map(|seg| match seg {
            "{*path}" => "s97-probe.txt",
            "{email}" => "a%40b.c",
            s if s.starts_with('{') => "9999",
            s => s,
        })
        .collect::<Vec<_>>()
        .join("/")
}

async fn status(app: &Router, method: &str, path: &str, headers: &[(&str, &str)]) -> StatusCode {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let body = if method == "GET" { "" } else { "{}" };
    let req = req.body(Body::from(body)).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn every_gated_route_refuses_a_request_without_a_credential() {
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let wrong = format!("Bearer {TOKEN}x");
    let cookie = "sandstar_session=nope";
    let mut open = Vec::new();
    for (method, pattern, gate) in ROUTES {
        if !matches!(gate, Bearer | Editor) {
            continue;
        }
        let path = concrete(pattern);
        for (what, headers) in [
            ("no credential", vec![]),
            ("wrong bearer", vec![("authorization", wrong.as_str())]),
            ("bad cookie", vec![("cookie", cookie)]),
            // A bearer-gated route must not take the token from the query.
            ("token in the query", vec![]),
        ] {
            let uri = if what == "token in the query" {
                format!("{path}?token={TOKEN}&authToken={TOKEN}")
            } else {
                path.clone()
            };
            let s = status(&app, method, &uri, &headers).await;
            if s != StatusCode::UNAUTHORIZED {
                open.push(format!("{method} {uri} ({what}) -> {s}"));
            }
        }
    }
    assert!(
        open.is_empty(),
        "gated routes that answered:\n{}",
        open.join("\n")
    );
}

#[tokio::test]
async fn bearer_routes_refuse_a_session_cookie_alone() {
    // A cookie is sent by the browser on its own; only the editor gate
    // accepts it, and only with a matching Origin (R-56).
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let cookie = format!("sandstar_session={TOKEN}");
    let mut open = Vec::new();
    for (method, pattern, gate) in ROUTES {
        if *gate != Bearer {
            continue;
        }
        let path = concrete(pattern);
        let s = status(&app, method, &path, &[("cookie", cookie.as_str())]).await;
        if s != StatusCode::UNAUTHORIZED {
            open.push(format!("{method} {path} -> {s}"));
        }
    }
    assert!(
        open.is_empty(),
        "bearer routes that took a cookie:\n{}",
        open.join("\n")
    );
}

#[tokio::test]
async fn every_gated_route_is_served_with_the_token() {
    // 404 or 405 here means the inventory names a route the app does not serve.
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    let bearer = format!("Bearer {TOKEN}");
    for (method, pattern, gate) in ROUTES {
        if !matches!(gate, Bearer | Editor) {
            continue;
        }
        let path = concrete(pattern);
        let s = status(&app, method, &path, &[("authorization", bearer.as_str())]).await;
        assert_ne!(s, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_ne!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
    }
}

#[tokio::test]
async fn public_routes_answer_without_a_credential() {
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    for (method, pattern, gate) in ROUTES {
        if *gate != Public {
            continue;
        }
        let path = concrete(pattern);
        let s = status(&app, method, &path, &[]).await;
        assert_ne!(s, StatusCode::UNAUTHORIZED, "{method} {path}");
        assert_ne!(s, StatusCode::METHOD_NOT_ALLOWED, "{method} {path}");
    }
}

#[tokio::test]
async fn the_peer_websocket_is_not_on_the_rest_port_by_default() {
    let (app, _task) = common::full_app(AuthStore::with_bearer_token(TOKEN.to_string()), false);
    assert_eq!(
        status(&app, "GET", "/roxwarp", &[]).await,
        StatusCode::NOT_FOUND
    );
}
