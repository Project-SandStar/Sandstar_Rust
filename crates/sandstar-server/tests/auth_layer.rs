//! Route inventory for the auth layer (R-2, S-31).
//!
//! Builds the REST app the way `main.rs` does (core router + SOX + tags +
//! alerts + roxWarp) and checks every state-changing route:
//! - with auth configured, no token or a wrong token gets 401;
//! - with the right token the request reaches the handler (not 401);
//! - with no auth configured nothing gets 401 (field behavior unchanged).
//!
//! The SOX tree and `/file/*` reads sit behind the editor gate (R-55, S-33).
//!
//! The route lists are maintained by hand, but `tests/route_inventory.rs`
//! reads the `.route(...)` calls from the source and fails when a route is
//! missing from them.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use sandstar_server::auth::AuthStore;
use tower::ServiceExt;

#[allow(dead_code)]
mod common;

const TOKEN: &str = "s31-test-token";

/// Every state-changing route on the 8085 app: (method, path, body).
const WRITE_ROUTES: &[(&str, &str, &str)] = &[
    // Haystack core
    (
        "POST",
        "/api/pointWrite",
        r#"{"channel":1113,"value":1.0,"level":16}"#,
    ),
    ("POST", "/api/pollNow", "{}"),
    ("POST", "/api/reload", "{}"),
    ("POST", "/api/watchSub", "{}"),
    ("POST", "/api/watchUnsub", "{}"),
    ("POST", "/api/watchPoll", "{}"),
    ("POST", "/api/hisRead", "{}"),
    ("POST", "/api/nav", "{}"),
    ("POST", "/api/invokeAction", "{}"),
    // Drivers
    ("POST", "/api/drivers/x/open", "{}"),
    ("POST", "/api/drivers/x/close", "{}"),
    ("POST", "/api/drivers/x/ping", "{}"),
    ("POST", "/api/drivers/x/message", "{}"),
    ("POST", "/api/drivers/x/write", "{}"),
    ("POST", "/api/syncCur", "{}"),
    // SOX component tree
    ("POST", "/api/sox/comp", "{}"),
    ("DELETE", "/api/sox/comp/9999", ""),
    ("PUT", "/api/sox/comp/9999/name", "{}"),
    ("PUT", "/api/sox/comp/9999/slot/0", "{}"),
    ("POST", "/api/sox/comp/9999/invoke/0", "{}"),
    ("POST", "/api/sox/link", "{}"),
    ("DELETE", "/api/sox/link", "{}"),
    ("PUT", "/api/sox/comp/9999/pos", "{}"),
    ("PUT", "/api/sox/comp/9999/reorder", "{}"),
    // File transfer
    ("PUT", "/file/s31-probe.txt", "x"),
    // Dynamic tags
    ("PUT", "/api/tags/9999", "{}"),
    ("DELETE", "/api/tags/9999/k", ""),
    // Alerts (SMTP config, recipients, test e-mail)
    ("PUT", "/api/alerts/config", "{}"),
    ("POST", "/api/alerts/recipients", "{}"),
    ("DELETE", "/api/alerts/recipients/a%40b.c", ""),
    ("POST", "/api/alerts/test", "{}"),
    // Reads that name a mail server, an account or e-mail addresses, and
    // the driver discovery (R-76)
    ("GET", "/api/alerts/config", ""),
    ("GET", "/api/alerts/recipients", ""),
    ("GET", "/api/drivers/bacnet-local/learn", ""),
    // Cluster
    ("POST", "/api/cluster/query", "{}"),
];

/// Read routes that must stay public even with auth configured.
const READ_ROUTES: &[&str] = &[
    "/api/about",
    "/api/read?filter=point",
    "/api/drivers",
    "/api/tags",
    "/api/alerts/active",
    "/api/alerts/history",
    "/api/cluster/status",
];

fn build_app(auth: AuthStore) -> (Router, tokio::task::JoinHandle<()>) {
    common::full_app(auth, false)
}

async fn status(
    app: &Router,
    method: &str,
    path: &str,
    body: &str,
    token: Option<&str>,
) -> StatusCode {
    let mut req = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json");
    if let Some(t) = token {
        req = req.header("authorization", format!("Bearer {t}"));
    }
    let req = req.body(Body::from(body.to_string())).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn write_routes_require_a_token_when_auth_is_configured() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    let mut open = Vec::new();
    for (m, p, b) in WRITE_ROUTES {
        for token in [None, Some("wrong-token")] {
            let s = status(&app, m, p, b, token).await;
            if s != StatusCode::UNAUTHORIZED {
                open.push(format!("{m} {p} token={token:?} -> {s}"));
            }
        }
    }
    assert!(
        open.is_empty(),
        "write routes reachable without a valid token:\n{}",
        open.join("\n")
    );
}

#[tokio::test]
async fn write_routes_accept_the_configured_token() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    for (m, p, b) in WRITE_ROUTES {
        let s = status(&app, m, p, b, Some(TOKEN)).await;
        assert_ne!(
            s,
            StatusCode::UNAUTHORIZED,
            "{m} {p} rejected a valid token"
        );
        // 405 would mean the inventory names a method the router does not serve.
        assert_ne!(
            s,
            StatusCode::METHOD_NOT_ALLOWED,
            "{m} {p} is not a served route"
        );
    }
}

#[tokio::test]
async fn no_route_requires_a_token_when_auth_is_not_configured() {
    let (app, _task) = build_app(AuthStore::new());
    for (m, p, b) in WRITE_ROUTES {
        let s = status(&app, m, p, b, None).await;
        assert_ne!(
            s,
            StatusCode::UNAUTHORIZED,
            "{m} {p} needs a token with auth off"
        );
    }
}

/// The driver list as the public route reports it.
async fn driver_ids(app: &Router) -> Vec<String> {
    let req = Request::builder()
        .uri("/api/drivers")
        .body(Body::empty())
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let list: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let mut ids: Vec<String> = list
        .as_array()
        .expect("driver list is an array")
        .iter()
        .filter_map(|d| d["id"].as_str().map(str::to_string))
        .collect();
    ids.sort();
    ids
}

/// Drivers come from the startup configuration only (R-26). A driver made
/// over REST got no poll tick and was lost at restart, and its target was
/// not checked; the routes are gone, with or without a credential.
#[tokio::test]
async fn drivers_cannot_be_created_or_removed_over_rest() {
    let create = r#"{"driver_type":"mqtt","config":{"id":"made-over-rest","host":"127.0.0.1","port":1883,"client_id":"t","objects":[]}}"#;
    for (auth, token) in [
        (AuthStore::new(), None),
        (AuthStore::with_bearer_token(TOKEN.to_string()), Some(TOKEN)),
        (AuthStore::with_bearer_token(TOKEN.to_string()), None),
        (
            AuthStore::with_bearer_token(TOKEN.to_string()),
            Some("wrong-token"),
        ),
    ] {
        let (app, _task) = build_app(auth);
        // The built-in `localIo` driver is registered by a task the router
        // spawns; wait for it so that there is a driver to try to remove.
        let mut before = driver_ids(&app).await;
        for _ in 0..100 {
            if !before.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            before = driver_ids(&app).await;
        }
        assert_eq!(before, ["localIo"], "the test app's built-in driver");

        assert_eq!(
            status(&app, "POST", "/api/drivers", create, token).await,
            StatusCode::METHOD_NOT_ALLOWED,
            "POST /api/drivers, token={token:?}"
        );
        for id in &before {
            let path = format!("/api/drivers/{id}");
            assert_eq!(
                status(&app, "DELETE", &path, "", token).await,
                StatusCode::NOT_FOUND,
                "DELETE {path}, token={token:?}"
            );
        }
        assert_eq!(
            driver_ids(&app).await,
            before,
            "the driver list did not change, token={token:?}"
        );
    }
}

#[tokio::test]
async fn read_routes_stay_public_when_auth_is_configured() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    for p in READ_ROUTES {
        let s = status(&app, "GET", p, "", None).await;
        assert_ne!(s, StatusCode::UNAUTHORIZED, "GET {p} needs a token");
    }
}

#[test]
fn bearer_comparison_rejects_prefixes_and_longer_tokens() {
    let store = AuthStore::with_bearer_token(TOKEN.to_string());
    assert!(store.check_bearer(TOKEN));
    assert!(!store.check_bearer(""));
    assert!(!store.check_bearer("s31-test-toke"));
    assert!(!store.check_bearer("s31-test-tokenX"));
    assert!(!store.check_bearer("s31-test-tokeN"));
    assert!(!AuthStore::new().check_bearer(""));
}

#[tokio::test]
async fn an_empty_configured_token_does_not_open_write_routes() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(String::new()));
    for (m, p, b) in WRITE_ROUTES {
        for token in [None, Some("")] {
            let s = status(&app, m, p, b, token).await;
            assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {p} token={token:?}");
        }
    }
}

// ── SOX tree and file reads (R-55, S-33) ────────────────────

/// Reads that carry the component tree or device files: behind the editor
/// gate (bearer or session cookie, plus Origin).
/// Each entry is (path, status once the gate lets the request through);
/// exact so a route that is not mounted (404) cannot pass. `build_app`
/// unsets the file root, so `/file/*` answers 503 behind the gate.
const GATED_READS: &[(&str, StatusCode)] = &[
    ("/api/sox/tree", StatusCode::OK),
    // The test tree is empty: the handler answers 404 for comp 0.
    ("/api/sox/comp/0", StatusCode::NOT_FOUND),
    ("/api/sox/palette", StatusCode::OK),
    ("/api/sox/names", StatusCode::OK),
    (
        "/file/sedona/manifests/x/x.xml",
        StatusCode::SERVICE_UNAVAILABLE,
    ),
];

async fn head_with(app: &Router, path: &str, headers: &[(&str, String)]) -> StatusCode {
    let mut req = Request::builder().method("HEAD").uri(path);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    let req = req.body(Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

async fn get_with(app: &Router, path: &str, headers: &[(&str, String)]) -> StatusCode {
    let mut req = Request::builder().method("GET").uri(path);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    let req = req.body(Body::empty()).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn tree_and_file_reads_need_a_credential_when_auth_is_configured() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    let cookie = || ("cookie", format!("a=b; sandstar_session={TOKEN}"));
    for &(p, want) in GATED_READS {
        assert_eq!(
            head_with(&app, p, &[]).await,
            StatusCode::UNAUTHORIZED,
            "HEAD {p} none"
        );
        assert_eq!(
            get_with(&app, p, &[]).await,
            StatusCode::UNAUTHORIZED,
            "{p} none"
        );
        let bad = [("cookie", "sandstar_session=nope".to_string())];
        assert_eq!(
            get_with(&app, p, &bad).await,
            StatusCode::UNAUTHORIZED,
            "{p} bad cookie"
        );
        let wrong = [("authorization", "Bearer nope".to_string())];
        assert_eq!(
            get_with(&app, p, &wrong).await,
            StatusCode::UNAUTHORIZED,
            "{p} wrong"
        );
        // Same-origin editor fetch: the browser may send an Origin equal to Host.
        let same = vec![
            cookie(),
            ("host", "dev.local:8091".to_string()),
            ("origin", "http://dev.local:8091".to_string()),
        ];
        for ok in [vec![cookie()], vec![bearer()], same] {
            assert_eq!(get_with(&app, p, &ok).await, want, "{p} {ok:?}");
        }
        for cred in [bearer(), cookie()] {
            let evil = [cred, ("origin", "http://evil.example".to_string())];
            assert_eq!(
                get_with(&app, p, &evil).await,
                StatusCode::FORBIDDEN,
                "{p} {evil:?}"
            );
        }
    }
}

#[tokio::test]
async fn file_upload_accepts_a_cookie_only_with_an_allowed_origin() {
    // R-56, S-37: the editor uploads kits with its session cookie. A cookie
    // write needs an Origin header that matches the Host or the allowlist.
    let mut store = AuthStore::with_bearer_token(TOKEN.to_string());
    store.set_allowed_origins(vec!["http://localhost:8091".to_string()]);
    let (app, _task) = build_app(store);
    let host = || ("host", "device.local".to_string());
    let cookie = || ("cookie", format!("a=b; sandstar_session={TOKEN}"));
    let bad_cookie = || ("cookie", "sandstar_session=forged".to_string());
    let origin = |o: &str| ("origin", o.to_string());
    let bearer = || ("authorization", format!("Bearer {TOKEN}"));
    // No file root in tests: a request that passes the gate gets 503.
    let passed = StatusCode::SERVICE_UNAVAILABLE;
    let cases: Vec<(&str, Vec<(&str, String)>, StatusCode)> = vec![
        ("none", vec![host()], StatusCode::UNAUTHORIZED),
        (
            "forged cookie, same-host origin",
            vec![host(), bad_cookie(), origin("http://device.local")],
            StatusCode::UNAUTHORIZED,
        ),
        (
            "cookie, same-host origin",
            vec![host(), cookie(), origin("http://device.local")],
            passed,
        ),
        (
            "cookie, allowlisted origin",
            vec![host(), cookie(), origin("http://localhost:8091")],
            passed,
        ),
        (
            "cookie, no origin",
            vec![host(), cookie()],
            StatusCode::FORBIDDEN,
        ),
        (
            "cookie, foreign origin",
            vec![host(), cookie(), origin("http://evil.example")],
            StatusCode::FORBIDDEN,
        ),
        (
            "cookie, opaque origin",
            vec![host(), cookie(), origin("null")],
            StatusCode::FORBIDDEN,
        ),
        (
            "forged cookie before the valid one",
            vec![
                host(),
                (
                    "cookie",
                    format!("sandstar_session=forged; sandstar_session={TOKEN}"),
                ),
                origin("http://device.local"),
            ],
            passed,
        ),
        (
            "valid cookie in a second Cookie header",
            vec![
                host(),
                bad_cookie(),
                cookie(),
                origin("http://device.local"),
            ],
            passed,
        ),
        (
            "cookie, same host other port",
            vec![host(), cookie(), origin("http://device.local:8091")],
            StatusCode::FORBIDDEN,
        ),
        (
            "cookie, subdomain origin",
            vec![host(), cookie(), origin("http://a.device.local")],
            StatusCode::FORBIDDEN,
        ),
        (
            "cookie, non-http scheme",
            vec![host(), cookie(), origin("ftp://device.local")],
            StatusCode::FORBIDDEN,
        ),
        (
            "cookie, origin differs only in case",
            vec![host(), cookie(), origin("http://DEVICE.local")],
            passed,
        ),
        ("bearer, no origin", vec![host(), bearer()], passed),
        (
            "bearer, foreign origin",
            vec![host(), bearer(), origin("http://evil.example")],
            passed,
        ),
    ];
    for (name, headers, want) in cases {
        let s = put_with(&app, "/file/s37-probe.txt", &headers).await;
        assert_eq!(s, want, "{name}");
    }
}

#[tokio::test]
async fn other_write_routes_still_reject_the_cookie() {
    // Only `PUT /file/*` accepts the cookie; the rest stay bearer-only.
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    for (m, p, b) in WRITE_ROUTES {
        if p.starts_with("/file/") {
            continue;
        }
        let req = Request::builder()
            .method(*m)
            .uri(*p)
            .header("host", "device.local")
            .header("origin", "http://device.local")
            .header("cookie", format!("sandstar_session={TOKEN}"))
            .header("content-type", "application/json")
            .body(Body::from(b.to_string()))
            .unwrap();
        let s = app.clone().oneshot(req).await.unwrap().status();
        assert_eq!(s, StatusCode::UNAUTHORIZED, "{m} {p}");
    }
}

#[tokio::test]
async fn file_upload_stays_open_when_auth_is_not_configured() {
    let (app, _task) = build_app(AuthStore::new());
    let headers = [("origin", "http://evil.example".to_string())];
    let s = put_with(&app, "/file/s37-probe.txt", &headers).await;
    assert_eq!(s, StatusCode::SERVICE_UNAVAILABLE);
}

async fn put_with(app: &Router, path: &str, headers: &[(&str, String)]) -> StatusCode {
    let mut req = Request::builder().method("PUT").uri(path);
    for (k, v) in headers {
        req = req.header(*k, v.as_str());
    }
    let req = req.body(Body::from("x")).unwrap();
    app.clone().oneshot(req).await.unwrap().status()
}

#[tokio::test]
async fn library_stubs_stay_open_when_auth_is_configured() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    for p in ["/library/", "/tags"] {
        assert_eq!(get_with(&app, p, &[]).await, StatusCode::OK, "{p}");
    }
}

#[tokio::test]
async fn tree_and_file_reads_stay_open_when_auth_is_not_configured() {
    let (app, _task) = build_app(AuthStore::new());
    for &(p, want) in GATED_READS {
        let evil = [("origin", "http://evil.example".to_string())];
        assert_eq!(get_with(&app, p, &evil).await, want, "{p}");
    }
}

// ── WebSocket and editor endpoints (R-52, S-32) ─────────────

/// Editor endpoints gated before the WebSocket upgrade.
const UPGRADE_ROUTES: &[&str] = &["/live", "/api/rows", "/api/ws"];

async fn serve(auth: AuthStore) -> (String, tokio::task::JoinHandle<()>) {
    let (app, task) = build_app(auth);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("127.0.0.1:{}", addr.port()), task)
}

/// Try a WebSocket handshake; returns the HTTP status (101 on success).
async fn ws_status(host: &str, path: &str, headers: &[(&str, String)]) -> u16 {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://{host}{path}").into_client_request().unwrap();
    for (k, v) in headers {
        req.headers_mut().insert(
            axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
            v.parse().unwrap(),
        );
    }
    match tokio_tungstenite::connect_async(req).await {
        Ok((_ws, resp)) => resp.status().as_u16(),
        Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => resp.status().as_u16(),
        Err(e) => panic!("{path}: unexpected handshake error {e}"),
    }
}

fn bearer() -> (&'static str, String) {
    ("authorization", format!("Bearer {TOKEN}"))
}

#[tokio::test]
async fn editor_websockets_need_a_credential_when_auth_is_configured() {
    let (host, _t) = serve(AuthStore::with_bearer_token(TOKEN.to_string())).await;
    for p in ["/live", "/api/rows"] {
        assert_eq!(ws_status(&host, p, &[]).await, 401, "{p} without token");
        let wrong = [("authorization", "Bearer nope".to_string())];
        assert_eq!(ws_status(&host, p, &wrong).await, 401, "{p} wrong token");
        let cookie = [("cookie", "sandstar_session=nope".to_string())];
        assert_eq!(ws_status(&host, p, &cookie).await, 401, "{p} bad cookie");
    }
    for p in UPGRADE_ROUTES {
        assert_eq!(ws_status(&host, p, &[bearer()]).await, 101, "{p} bearer");
        let cookie = [("cookie", format!("a=b; sandstar_session={TOKEN}"))];
        assert_eq!(ws_status(&host, p, &cookie).await, 101, "{p} cookie");
    }
}

#[tokio::test]
async fn editor_websockets_refuse_a_foreign_origin() {
    let (host, _t) = serve(AuthStore::with_bearer_token(TOKEN.to_string())).await;
    for p in UPGRADE_ROUTES {
        let evil = [bearer(), ("origin", "http://evil.example".to_string())];
        assert_eq!(ws_status(&host, p, &evil).await, 403, "{p} foreign origin");
        let same = [bearer(), ("origin", format!("http://{host}"))];
        assert_eq!(ws_status(&host, p, &same).await, 101, "{p} same origin");
    }
}

#[tokio::test]
async fn null_origin_and_a_planted_cookie_are_handled() {
    let (host, _t) = serve(AuthStore::with_bearer_token(TOKEN.to_string())).await;
    let null = [bearer(), ("origin", "null".to_string())];
    assert_eq!(ws_status(&host, "/live", &null).await, 403);
    // A bad cookie with the same name must not hide the valid one.
    let two = [(
        "cookie",
        format!("sandstar_session=planted; sandstar_session={TOKEN}"),
    )];
    assert_eq!(ws_status(&host, "/live", &two).await, 101);
    let basic = [("authorization", format!("Basic {TOKEN}"))];
    assert_eq!(ws_status(&host, "/live", &basic).await, 401);
}

#[tokio::test]
async fn allowlisted_origin_is_accepted() {
    let mut store = AuthStore::with_bearer_token(TOKEN.to_string());
    store.set_allowed_origins(vec!["http://Editor.local:8080/".to_string()]);
    let (host, _t) = serve(store).await;
    let h = [bearer(), ("origin", "http://editor.local:8080".to_string())];
    assert_eq!(ws_status(&host, "/live", &h).await, 101);
}

#[tokio::test]
async fn editor_websockets_stay_open_when_auth_is_not_configured() {
    let (host, _t) = serve(AuthStore::new()).await;
    for p in UPGRADE_ROUTES {
        let evil = [("origin", "http://evil.example".to_string())];
        assert_eq!(ws_status(&host, p, &evil).await, 101, "{p}");
    }
}

#[tokio::test]
async fn sedona_state_needs_a_credential_when_auth_is_configured() {
    let (app, _task) = build_app(AuthStore::with_bearer_token(TOKEN.to_string()));
    let p = "/live/sedonaState";
    assert_eq!(
        status(&app, "GET", p, "", None).await,
        StatusCode::UNAUTHORIZED
    );
    assert_ne!(
        status(&app, "GET", p, "", Some(TOKEN)).await,
        StatusCode::UNAUTHORIZED
    );
}

async fn post_json(
    app: &Router,
    path: &str,
    body: &serde_json::Value,
) -> (StatusCode, serde_json::Value, Option<String>) {
    let req = Request::builder()
        .method("POST")
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let cookie = resp
        .headers()
        .get("set-cookie")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, serde_json::from_slice(&bytes).unwrap(), cookie)
}

#[tokio::test]
async fn scram_login_sets_an_httponly_strict_session_cookie() {
    use base64::Engine as _;
    let b64 = base64::engine::general_purpose::STANDARD;
    let mut store = AuthStore::new();
    store.add_user("s32user", "s32-pass");
    let (app, _task) = build_app(store);

    let (client_first, nonce) = sandstar_server::auth::scram_client_first("s32user");
    let bare = client_first.strip_prefix("n,,").unwrap().to_string();
    let body = serde_json::json!({"action": "scramFirst", "data": b64.encode(&client_first)});
    let (_, v, cookie) = post_json(&app, "/api/auth", &body).await;
    assert!(cookie.is_none(), "no cookie before the handshake completes");
    let hs = v["handshakeToken"].as_str().unwrap().to_string();
    let server_first = String::from_utf8(b64.decode(v["data"].as_str().unwrap()).unwrap()).unwrap();

    let client_final =
        sandstar_server::auth::scram_client_final("s32-pass", &nonce, &bare, &server_first)
            .unwrap();
    let body = serde_json::json!({
        "action": "scramFinal", "handshakeToken": hs, "data": b64.encode(&client_final)
    });
    let (status, v, cookie) = post_json(&app, "/api/auth", &body).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = cookie.expect("Set-Cookie on SCRAM success");
    let token = v["authToken"].as_str().unwrap();
    assert!(
        cookie.starts_with(&format!("sandstar_session={token};")),
        "{cookie}"
    );
    assert!(cookie.contains("HttpOnly"), "{cookie}");
    assert!(cookie.contains("SameSite=Strict"), "{cookie}");

    // The cookie opens /live/sedonaState; a SCRAM-only setup is auth-on.
    let req = Request::builder()
        .uri("/live/sedonaState")
        .header("cookie", format!("sandstar_session={token}"))
        .body(Body::empty())
        .unwrap();
    let s = app.clone().oneshot(req).await.unwrap().status();
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        status_of(&app, "/live/sedonaState").await,
        StatusCode::UNAUTHORIZED
    );
}

async fn status_of(app: &Router, path: &str) -> StatusCode {
    status(app, "GET", path, "", None).await
}

#[tokio::test]
async fn api_ws_is_not_pre_authenticated_with_scram_only() {
    // Before S-32 a SCRAM-only setup marked every /api/ws connection as
    // authenticated (`ws.rs` `(None, _) => true`).
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut store = AuthStore::new();
    store.add_user("s32user", "s32-pass");
    let (host, _t) = serve(store).await;

    let evil = [("origin", "http://evil.example".to_string())];
    assert_eq!(ws_status(&host, "/api/ws", &evil).await, 403);

    let (mut ws, _) = tokio_tungstenite::connect_async(format!("ws://{host}/api/ws"))
        .await
        .unwrap();
    let sub = r#"{"op":"subscribe","id":"s32","ids":[1113]}"#;
    ws.send(Message::Text(sub.into())).await.unwrap();
    let reply = tokio::time::timeout(std::time::Duration::from_secs(5), ws.next())
        .await
        .expect("reply in time")
        .expect("open socket")
        .unwrap();
    let text = reply.into_text().unwrap();
    assert!(text.contains("AUTH_REQUIRED"), "{text}");
}
