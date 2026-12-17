//! Phase 14.0Ak: HTTP round-trip integration tests for `/api/sox/*`.
//!
//! Until this file, the SOX REST API (14.0Aa–Aj, all shipped) had zero
//! end-to-end HTTP coverage — 0 tests in `rest/sox_api.rs` itself and no
//! hit in any `tests/*.rs` file. This file fixes that gap: it spins up
//! an Axum server on an ephemeral port with a fresh `SoxApiState`, then
//! drives every endpoint (tree, comp, palette, names, add, get, rename,
//! write-slot, invoke, link add/delete, pos, reorder, delete) using
//! `reqwest`-less plain `tokio-tungstenite`… wait — actually HTTP, so
//! `hyper` + `http_body_util`. Keeping dependencies light.
//!
//! Each test is independent (fresh state + fresh listener), so they're
//! safe under parallel test execution.

use std::sync::Arc;
use std::time::Duration;

use sandstar_server::rest::sox_api::{protected_router, public_router, SoxApiState};
use sandstar_server::sox::{
    dyn_slots::DynSlotStore,
    sox_handlers::{ComponentTree, ManifestDb},
};
use serde_json::{json, Value};

// ── HTTP helpers (stdlib + tokio only — no reqwest) ─────────

/// Send an HTTP request using tokio TcpStream directly, return (status, body).
/// Kept small on purpose; just enough to drive REST tests.
async fn http(method: &str, host_port: &str, path: &str, body: Option<Value>) -> (u16, String) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .expect("connect");
    let body_str = body.map(|v| v.to_string()).unwrap_or_default();
    let req = if body_str.is_empty() {
        format!("{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n")
    } else {
        format!(
            "{method} {path} HTTP/1.1\r\nHost: {host_port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            body_str.len(),
            body_str
        )
    };
    stream.write_all(req.as_bytes()).await.expect("write");
    stream.flush().await.expect("flush");

    let mut buf = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(3), stream.read_to_end(&mut buf)).await;
    let resp = String::from_utf8_lossy(&buf).to_string();

    // Parse "HTTP/1.1 <status> ..." + split headers from body on "\r\n\r\n".
    let status = resp
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    let body = resp
        .split_once("\r\n\r\n")
        .map(|(_, b)| b.to_string())
        .unwrap_or_default();
    (status, body)
}

async fn bind_ephemeral() -> (tokio::net::TcpListener, u16) {
    let lst = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind 0");
    let port = lst.local_addr().expect("local_addr").port();
    (lst, port)
}

fn fresh_state() -> SoxApiState {
    // from_channels(&[]) creates the minimal system tree (app / service /
    // sox / etc.), giving us parent_id=0 to add components under.
    let tree = ComponentTree::from_channels(&[]);
    SoxApiState {
        tree: Arc::new(std::sync::RwLock::new(tree)),
        manifest_db: Arc::new(ManifestDb::new()),
        dyn_store: Some(Arc::new(std::sync::RwLock::new(
            DynSlotStore::with_defaults(),
        ))),
    }
}

async fn start(listener: tokio::net::TcpListener, state: SoxApiState) {
    let app = public_router(state.clone()).merge(protected_router(state));
    let _ = axum::serve(listener, app).await;
}

// ── Scenario helpers ───────────────────────────────────────

struct Ctx {
    host_port: String,
}

async fn boot() -> Ctx {
    let (lst, port) = bind_ephemeral().await;
    let state = fresh_state();
    tokio::spawn(start(lst, state));
    tokio::time::sleep(Duration::from_millis(30)).await;
    Ctx {
        host_port: format!("127.0.0.1:{port}"),
    }
}

async fn add(ctx: &Ctx, parent: u16, name: &str) -> u16 {
    let (s, b) = http(
        "POST",
        &ctx.host_port,
        "/api/sox/comp",
        Some(json!({
            "parentId": parent,
            "kitId": 0,
            "typeId": 100,
            "name": name,
        })),
    )
    .await;
    assert_eq!(s, 201, "add: status={s}, body={b}");
    let v: Value = serde_json::from_str(&b).expect("add: parse JSON");
    v["compId"].as_u64().expect("compId") as u16
}

// ── Tests ──────────────────────────────────────────────────

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tree_endpoint_returns_system_components() {
    let ctx = boot().await;
    let (s, b) = http("GET", &ctx.host_port, "/api/sox/tree", None).await;
    assert_eq!(s, 200, "tree GET status={s} body={b}");
    let v: Value = serde_json::from_str(&b).expect("tree JSON");
    // The tree endpoint returns {"components": [...]}.
    let comps = v["components"]
        .as_array()
        .unwrap_or_else(|| panic!("tree.components not an array: {v}"));
    assert!(
        comps.len() >= 3,
        "expected ≥3 system components, got {} ({v})",
        comps.len()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn palette_endpoint_returns_an_array() {
    let ctx = boot().await;
    let (s, b) = http("GET", &ctx.host_port, "/api/sox/palette", None).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).expect("palette JSON");
    // Empty ManifestDb → empty palette; just validate shape.
    assert!(v.is_array(), "palette should be an array, got {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn names_endpoint_returns_stats() {
    let ctx = boot().await;
    let (s, b) = http("GET", &ctx.host_port, "/api/sox/names", None).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).expect("names JSON");
    // Actual shape: {"count": N, "totalBytes": ..., "avgLength": ..., "names": [...]}
    assert!(v.get("count").is_some(), "names body: {v}");
    assert!(v.get("names").is_some(), "names body: {v}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_get_comp_round_trip() {
    let ctx = boot().await;
    let id = add(&ctx, 0, "widget_a").await;

    let (s, b) = http("GET", &ctx.host_port, &format!("/api/sox/comp/{id}"), None).await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).expect("get_comp JSON");
    assert_eq!(v["compId"], id);
    assert_eq!(v["name"], "widget_a");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rename_comp_updates_name() {
    let ctx = boot().await;
    let id = add(&ctx, 0, "before").await;

    let (s, _) = http(
        "PUT",
        &ctx.host_port,
        &format!("/api/sox/comp/{id}/name"),
        Some(json!({"name": "after"})),
    )
    .await;
    assert_eq!(s, 204);

    let (_, b) = http("GET", &ctx.host_port, &format!("/api/sox/comp/{id}"), None).await;
    let v: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(v["name"], "after");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pos_update_round_trip() {
    let ctx = boot().await;
    let id = add(&ctx, 0, "positioned").await;

    let (s, _) = http(
        "PUT",
        &ctx.host_port,
        &format!("/api/sox/comp/{id}/pos"),
        Some(json!({"x": 42, "y": 99})),
    )
    .await;
    assert_eq!(s, 204, "pos PUT expected 204");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_comp_round_trip() {
    let ctx = boot().await;
    let id = add(&ctx, 0, "doomed").await;

    let (s, _) = http(
        "DELETE",
        &ctx.host_port,
        &format!("/api/sox/comp/{id}"),
        None,
    )
    .await;
    assert_eq!(s, 204);

    let (s_again, _) = http("GET", &ctx.host_port, &format!("/api/sox/comp/{id}"), None).await;
    assert_eq!(s_again, 404, "after delete, GET should 404");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_system_component_is_forbidden() {
    let ctx = boot().await;
    // System components have id < 7 and are protected.
    let (s, _) = http("DELETE", &ctx.host_port, "/api/sox/comp/0", None).await;
    assert_eq!(s, 403, "deleting system comp 0 must be forbidden");
}

/// Phase 14.0Aj: new PUT /api/sox/comp/{id}/reorder endpoint.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reorder_children_round_trip() {
    let ctx = boot().await;
    // Add three children under app (parent_id=0), capture their ids.
    let a = add(&ctx, 0, "alpha").await;
    let b = add(&ctx, 0, "beta").await;
    let c = add(&ctx, 0, "gamma").await;

    // GET tree — pick out parent=0 comp, confirm children include a,b,c in insertion order.
    let (_, body) = http("GET", &ctx.host_port, "/api/sox/tree", None).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let root = v["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["compId"] == 0)
        .expect("app comp");
    let mut before: Vec<u16> = root["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_u64().unwrap() as u16)
        .collect();
    for id in [a, b, c] {
        assert!(before.contains(&id), "child {id} missing from initial tree");
    }

    // Reorder: reverse the positions of our three (keep system children intact).
    // Strategy: reverse the whole children list; the system children will be
    // at new positions too, but the operation is valid as long as the SET
    // equals the current children.
    before.reverse();

    let (s, body) = http(
        "PUT",
        &ctx.host_port,
        "/api/sox/comp/0/reorder",
        Some(json!({"children": before.clone()})),
    )
    .await;
    assert_eq!(s, 204, "reorder expected 204, got {s} body={body}");

    // Verify new order.
    let (_, body) = http("GET", &ctx.host_port, "/api/sox/tree", None).await;
    let v: Value = serde_json::from_str(&body).unwrap();
    let root2 = v["components"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["compId"] == 0)
        .unwrap();
    let after: Vec<u16> = root2["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|n| n.as_u64().unwrap() as u16)
        .collect();
    assert_eq!(after, before, "children did not match reordered vector");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reorder_with_mismatched_child_set_is_rejected() {
    let ctx = boot().await;
    let a = add(&ctx, 0, "only_child").await;

    // Proposed order contains a completely foreign id.
    let (s, _) = http(
        "PUT",
        &ctx.host_port,
        "/api/sox/comp/0/reorder",
        Some(json!({"children": [a, 9999]})),
    )
    .await;
    assert_eq!(
        s, 400,
        "reorder with wrong child set should be 400 Bad Request"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reorder_unknown_parent_is_not_found() {
    let ctx = boot().await;
    let (s, _) = http(
        "PUT",
        &ctx.host_port,
        "/api/sox/comp/9999/reorder",
        Some(json!({"children": []})),
    )
    .await;
    assert_eq!(s, 404, "reorder on missing parent should be 404");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_add_and_delete_round_trip() {
    let ctx = boot().await;
    let src = add(&ctx, 0, "src").await;
    let dst = add(&ctx, 0, "dst").await;

    // Add link; slot 0 of src → slot 0 of dst.
    let link = json!({
        "fromComp": src,
        "fromSlot": 0,
        "toComp": dst,
        "toSlot": 0,
    });
    let (s, _) = http("POST", &ctx.host_port, "/api/sox/link", Some(link.clone())).await;
    assert_eq!(s, 201, "link POST expected 201 Created");

    // Delete link.
    let (s, _) = http("DELETE", &ctx.host_port, "/api/sox/link", Some(link)).await;
    assert_eq!(s, 204, "link DELETE expected 204");

    // Deleting again should be 404.
    let (s, _) = http(
        "DELETE",
        &ctx.host_port,
        "/api/sox/link",
        Some(json!({
            "fromComp": src,
            "fromSlot": 0,
            "toComp": dst,
            "toSlot": 0,
        })),
    )
    .await;
    assert_eq!(s, 404, "double-delete should 404");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn add_with_invalid_name_is_rejected() {
    let ctx = boot().await;
    // Sedona-compat name validation rejects empty + names starting with digits, etc.
    let (s, body) = http(
        "POST",
        &ctx.host_port,
        "/api/sox/comp",
        Some(json!({
            "parentId": 0,
            "kitId": 0,
            "typeId": 100,
            "name": "",
        })),
    )
    .await;
    assert_eq!(s, 400, "empty name should be 400, got {s} body={body}");
}

/// A property is not invoked: with a value that fits, one that does not,
/// or none, the call is refused (S-54, S-123).
#[tokio::test]
async fn invoke_of_a_property_is_rejected_whatever_the_value() {
    let ctx = boot().await;
    let id = add(&ctx, 0, "inv1").await;
    let path = format!("/api/sox/comp/{id}/invoke/meta");

    for value in [json!(3_000_000_000u64), json!("5"), json!(1.5), json!(5)] {
        let (s, b) = http(
            "POST",
            &ctx.host_port,
            &path,
            Some(json!({ "value": value })),
        )
        .await;
        assert_eq!(s, 400, "value {value}: status={s}, body={b}");
    }
    let (s, b) = http("POST", &ctx.host_port, &path, None).await;
    assert_eq!(s, 400, "status={s}, body={b}");
}

/// Deleting a parent takes its children with it (R-61, S-55).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn delete_comp_removes_its_children_too() {
    let ctx = boot().await;
    let parent = add(&ctx, 0, "par1").await;
    let child = add(&ctx, parent, "kid1").await;
    let grandchild = add(&ctx, child, "kid2").await;
    let other = add(&ctx, 0, "oth1").await;

    let link = json!({ "fromComp": grandchild, "fromSlot": 0, "toComp": other, "toSlot": 0 });
    let (s, b) = http("POST", &ctx.host_port, "/api/sox/link", Some(link)).await;
    assert_eq!(s, 201, "link: {b}");

    let (s, _) = http(
        "DELETE",
        &ctx.host_port,
        &format!("/api/sox/comp/{parent}"),
        None,
    )
    .await;
    assert_eq!(s, 204);

    for id in [parent, child, grandchild] {
        let (s, _) = http("GET", &ctx.host_port, &format!("/api/sox/comp/{id}"), None).await;
        assert_eq!(s, 404, "component {id} is still there");
    }
    let (s, b) = http(
        "GET",
        &ctx.host_port,
        &format!("/api/sox/comp/{other}"),
        None,
    )
    .await;
    assert_eq!(s, 200);
    let v: Value = serde_json::from_str(&b).expect("comp JSON");
    assert_eq!(v["links"].as_array().map(Vec::len), Some(0), "{b}");
}

/// A link needs two components that exist (R-60, S-55). Slot range is only
/// checked for types the manifest knows; that is covered by unit tests.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn link_to_a_missing_component_is_rejected() {
    let ctx = boot().await;
    let src = add(&ctx, 0, "src2").await;
    let dst = add(&ctx, 0, "dst2").await;
    let post = |body: Value| http("POST", &ctx.host_port, "/api/sox/link", Some(body));

    let (s, _) =
        post(json!({ "fromComp": src, "fromSlot": 0, "toComp": 60000, "toSlot": 0 })).await;
    assert_eq!(s, 404, "missing target");
    let (s, _) =
        post(json!({ "fromComp": 60000, "fromSlot": 0, "toComp": dst, "toSlot": 0 })).await;
    assert_eq!(s, 404, "missing source");

    let (s, _) = post(json!({ "fromComp": src, "fromSlot": 0, "toComp": dst, "toSlot": 0 })).await;
    assert_eq!(s, 201);
    let (s, _) = post(json!({ "fromComp": src, "fromSlot": 0, "toComp": dst, "toSlot": 0 })).await;
    assert_eq!(s, 409, "duplicate keeps its old status");
}

// ── invoke: nothing is answered as done when nothing ran (S-119) ──

use sandstar_server::sox::sox_handlers::{
    SlotValue, VirtualComponent, VirtualSlot, NO_PARENT, SLOT_FLAG_ACTION,
};

const FLOAT: u8 = 6;

/// Boots with one user component: `out` (float 42) at 1, then the actions
/// `set`, `setNull` and `save`. Returns its id and the shared tree.
async fn boot_with_actions(persist_path: Option<String>) -> (Ctx, u16, SoxApiState) {
    let state = fresh_state();
    let id = {
        let mut tree = state.tree.write().unwrap();
        if let Some(path) = persist_path {
            tree.set_persist_path(path);
        }
        let id = tree.next_comp_id();
        let slot = |name: &str, flags: u8, value: SlotValue| VirtualSlot {
            name: name.into(),
            type_id: FLOAT,
            flags,
            value,
        };
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: NO_PARENT,
            name: "constF".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                slot("meta", 0, SlotValue::Float(0.0)),
                slot("out", 0, SlotValue::Float(42.0)),
                slot("set", SLOT_FLAG_ACTION, SlotValue::Null),
                slot("setNull", SLOT_FLAG_ACTION, SlotValue::Null),
                slot("save", SLOT_FLAG_ACTION, SlotValue::Null),
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        id
    };
    let (lst, port) = bind_ephemeral().await;
    tokio::spawn(start(lst, state.clone()));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let ctx = Ctx {
        host_port: format!("127.0.0.1:{port}"),
    };
    (ctx, id, state)
}

fn slot_of(state: &SoxApiState, id: u16, index: usize) -> SlotValue {
    state.tree.read().unwrap().get(id).unwrap().slots[index]
        .value
        .clone()
}

#[tokio::test]
async fn invoke_set_writes_the_value_to_out_and_not_to_the_action_slot() {
    let (ctx, id, state) = boot_with_actions(None).await;
    let path = format!("/api/sox/comp/{id}/invoke/set");
    let (s, b) = http("POST", &ctx.host_port, &path, Some(json!({ "value": 7.5 }))).await;
    assert_eq!(s, 204, "body={b}");
    assert_eq!(slot_of(&state, id, 1), SlotValue::Float(7.5));
    assert_eq!(slot_of(&state, id, 2), SlotValue::Null);
}

#[tokio::test]
async fn invoke_set_without_a_usable_value_is_refused_and_sets_nothing() {
    let (ctx, id, state) = boot_with_actions(None).await;
    let path = format!("/api/sox/comp/{id}/invoke/set");
    // No body, a value of the wrong type, a number too large for f32.
    for body in [
        None,
        Some(json!({ "value": "x" })),
        Some(json!({ "value": 1e300 })),
    ] {
        let (s, b) = http("POST", &ctx.host_port, &path, body.clone()).await;
        assert_eq!(s, 400, "body {body:?}: status={s}, answer={b}");
        assert_eq!(slot_of(&state, id, 1), SlotValue::Float(42.0), "{body:?}");
    }
}

#[tokio::test]
async fn invoke_set_null_puts_the_null_float_in_out() {
    let (ctx, id, state) = boot_with_actions(None).await;
    let path = format!("/api/sox/comp/{id}/invoke/setNull");
    let (s, b) = http("POST", &ctx.host_port, &path, None).await;
    assert_eq!(s, 204, "body={b}");
    // `out` is a float: its null is NaN (S-129).
    assert!(matches!(slot_of(&state, id, 1), SlotValue::Float(v) if v.is_nan()));
}

#[tokio::test]
async fn invoke_save_writes_the_file_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sox_components.json");
    let (ctx, id, _state) = boot_with_actions(Some(file.to_str().unwrap().to_string())).await;
    let path = format!("/api/sox/comp/{id}/invoke/save");
    let (s, b) = http("POST", &ctx.host_port, &path, None).await;
    assert_eq!(s, 204, "body={b}");
    assert!(file.exists(), "nothing was written");
}

#[tokio::test]
async fn invoke_save_that_fails_is_answered_with_500() {
    // The file's parent is a file, so it cannot be written.
    let dir = tempfile::tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "x").unwrap();
    let file = blocker.join("sox_components.json");
    let (ctx, id, _state) = boot_with_actions(Some(file.to_str().unwrap().to_string())).await;
    let path = format!("/api/sox/comp/{id}/invoke/save");
    let (s, b) = http("POST", &ctx.host_port, &path, None).await;
    assert_eq!(s, 500, "body={b}");
}

#[tokio::test]
async fn a_slot_named_save_that_is_not_an_action_does_not_save() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("sox_components.json");
    let (ctx, id, state) = boot_with_actions(Some(file.to_str().unwrap().to_string())).await;
    state.tree.write().unwrap().get_mut(id).unwrap().slots[4].flags = 0;
    let path = format!("/api/sox/comp/{id}/invoke/save");
    let (s, b) = http("POST", &ctx.host_port, &path, Some(json!({ "value": 3.0 }))).await;
    assert_eq!(s, 400, "body={b}");
    // A property is not invoked: nothing is written and nothing is saved.
    assert_eq!(slot_of(&state, id, 4), SlotValue::Null);
    assert!(!file.exists());
}

/// An action without a handler is refused, with or without a value; the
/// value used to be written to the action slot itself (S-123).
#[tokio::test]
async fn invoke_of_an_action_without_a_handler_is_refused() {
    let (ctx, id, state) = boot_with_actions(None).await;
    for name in ["restart", "reboot", "quit", "reset"] {
        {
            let mut tree = state.tree.write().unwrap();
            let comp = tree.get_mut(id).unwrap();
            let mut action = comp.slots[4].clone();
            action.name = name.into();
            comp.slots.push(action);
        }
        let index = state.tree.read().unwrap().get(id).unwrap().slots.len() - 1;
        let path = format!("/api/sox/comp/{id}/invoke/{name}");
        for body in [None, Some(json!({ "value": 3.0 }))] {
            let (s, b) = http("POST", &ctx.host_port, &path, body.clone()).await;
            assert_eq!(s, 400, "{name} {body:?}: answer={b}");
            assert_eq!(slot_of(&state, id, index), SlotValue::Null, "{name}");
            assert_eq!(slot_of(&state, id, 1), SlotValue::Float(42.0), "{name}");
        }
    }
}

/// `setTrue` and `setFalse` on a component without a bool slot set
/// nothing, and that is said (S-123).
#[tokio::test]
async fn invoke_set_true_without_a_bool_slot_is_refused() {
    let (ctx, id, state) = boot_with_actions(None).await;
    for name in ["setTrue", "setFalse"] {
        {
            let mut tree = state.tree.write().unwrap();
            let comp = tree.get_mut(id).unwrap();
            let mut action = comp.slots[4].clone();
            action.name = name.into();
            comp.slots.push(action);
        }
        let path = format!("/api/sox/comp/{id}/invoke/{name}");
        let (s, b) = http("POST", &ctx.host_port, &path, None).await;
        assert_eq!(s, 400, "{name}: answer={b}");
        assert_eq!(slot_of(&state, id, 1), SlotValue::Float(42.0), "{name}");
    }
}

/// A byte slot takes 0 to 255 over REST; a value outside is refused and
/// the slot keeps what it had (S-124).
#[tokio::test]
async fn write_slot_refuses_a_byte_out_of_range() {
    let (ctx, id, state) = boot_with_actions(None).await;
    {
        let mut tree = state.tree.write().unwrap();
        let slot = &mut tree.get_mut(id).unwrap().slots[1];
        slot.type_id = sandstar_server::sox::SoxValueType::Byte as u8;
        slot.value = SlotValue::Int(8);
    }
    let path = format!("/api/sox/comp/{id}/slot/1");
    for bad in [json!(-1), json!(256), json!(300), json!(1.5)] {
        let (s, b) = http("PUT", &ctx.host_port, &path, Some(json!({ "value": bad }))).await;
        assert_eq!(s, 400, "value {bad}: answer={b}");
        assert_eq!(slot_of(&state, id, 1), SlotValue::Int(8), "value {bad}");
    }
    let (s, b) = http("PUT", &ctx.host_port, &path, Some(json!({ "value": 255 }))).await;
    assert_eq!(s, 204, "answer={b}");
    assert_eq!(slot_of(&state, id, 1), SlotValue::Int(255));
}
