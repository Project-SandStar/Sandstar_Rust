//! REST API endpoints for the SOX component tree.
//!
//! Exposes the virtual component tree (normally only accessible via
//! the SOX/DASP UDP protocol) over HTTP for the DDC visual editor.
//!
//! Endpoints:
//! - `GET  /api/sox/tree`                — full component tree
//! - `GET  /api/sox/comp/{id}`           — single component with slots and links
//! - `POST /api/sox/comp`                — add a new component
//! - `DELETE /api/sox/comp/{id}`         — delete a component
//! - `PUT  /api/sox/comp/{id}/name`      — rename a component
//! - `PUT  /api/sox/comp/{id}/slot/{idx}` — write a slot value
//! - `POST /api/sox/comp/{id}/invoke/{slot}` — invoke an action slot
//! - `POST /api/sox/link`                — add a link
//! - `DELETE /api/sox/link`              — delete a link
//! - `PUT  /api/sox/comp/{id}/pos`       — update component position
//! - `GET  /api/sox/palette`             — available component types

use std::sync::Arc;

use axum::extract::{Json, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use crate::sox::sox_handlers::{
    ClientSave, ComponentTree, ManifestDb, SlotValue, VirtualComponent, VirtualSlot, DEFAULT_KITS,
    SLOT_FLAG_ACTION, SLOT_FLAG_CONFIG,
};
use crate::sox::sox_protocol::SoxValueType;
use crate::sox::{DynSlotStoreHandle, SharedComponentTree};

// ── State ───────────────────────────────────────────────────

/// Shared state passed to SOX API handlers.
#[derive(Clone)]
pub struct SoxApiState {
    pub tree: SharedComponentTree,
    pub manifest_db: Arc<ManifestDb>,
    /// Optional dynamic tag store for runtime metadata on components.
    pub dyn_store: Option<DynSlotStoreHandle>,
}

// ── JSON types ──────────────────────────────────────────────

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TreeComponentJson {
    comp_id: u16,
    parent_id: u16,
    name: String,
    type_name: String,
    kit_id: u8,
    type_id: u8,
    children: Vec<u16>,
    position: (u8, u8),
    is_channel: bool,
    is_system: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SlotJson {
    index: usize,
    name: String,
    type_id: u8,
    type_name: &'static str,
    flags: u8,
    /// Convenience direction: "in" (config), "out" (runtime), "action", or "property".
    direction: &'static str,
    value: serde_json::Value,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LinkJson {
    from_comp: u16,
    from_slot: u8,
    to_comp: u16,
    to_slot: u8,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompDetailJson {
    comp_id: u16,
    parent_id: u16,
    name: String,
    type_name: String,
    kit_id: u8,
    type_id: u8,
    children: Vec<u16>,
    position: (u8, u8),
    is_channel: bool,
    is_system: bool,
    slots: Vec<SlotJson>,
    links: Vec<LinkJson>,
    /// Dynamic tags from the side-car DynSlotStore (omitted when empty).
    #[serde(skip_serializing_if = "Option::is_none")]
    tags: Option<std::collections::HashMap<String, crate::sox::dyn_slots::DynValue>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddCompRequest {
    parent_id: u16,
    kit_id: u8,
    type_id: u8,
    name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AddCompResponse {
    comp_id: u16,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameRequest {
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlotWriteRequest {
    value: serde_json::Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkRequest {
    from_comp: u16,
    from_slot: u8,
    to_comp: u16,
    to_slot: u8,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PosRequest {
    x: u8,
    y: u8,
}

#[derive(Deserialize)]
pub struct ReorderRequest {
    /// New child order. Must equal (as a set) the component's current children.
    children: Vec<u16>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaletteEntry {
    kit_id: u8,
    type_id: u8,
    kit_name: String,
    type_name: String,
    category: &'static str,
    slots: Vec<PaletteSlotJson>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PaletteSlotJson {
    name: String,
    type_id: u8,
    type_name: &'static str,
    flags: u8,
    /// Convenience direction: "in" (config), "out" (runtime), "action", or "property".
    direction: &'static str,
}

// ── Helper functions ────────────────────────────────────────

/// Map a SOX value type ID to a human-readable name.
pub(crate) fn sox_type_name(type_id: u8) -> &'static str {
    match type_id {
        t if t == SoxValueType::Void as u8 => "void",
        t if t == SoxValueType::Bool as u8 => "bool",
        t if t == SoxValueType::Byte as u8 => "byte",
        t if t == SoxValueType::Short as u8 => "short",
        t if t == SoxValueType::Int as u8 => "int",
        t if t == SoxValueType::Long as u8 => "long",
        t if t == SoxValueType::Float as u8 => "float",
        t if t == SoxValueType::Double as u8 => "double",
        t if t == SoxValueType::Buf as u8 => "buf",
        _ => "unknown",
    }
}

/// Derive a convenience direction string from slot flags and name.
///
/// - Config (0x01) = "in" (user-configurable input)
/// - Action (0x02) = "action" (invocable)
/// - Runtime (0x04) — Sedona marks all linkable slots as runtime.
///   We classify them as "in" or "out" based on name conventions:
///   - **Outputs**: "out", "xgy", "xey", "xly", "div0", "status",
///     "raise", "lower" — these are computed results.
///   - **Inputs**: everything else (in, in1, in2, sel, x, y, cv,
///     up, dn, set, reset, etc.) — these are link targets.
/// - No flags (0x00) = "property" (read-only property)
pub(crate) fn slot_direction(flags: u8, name: &str) -> &'static str {
    if flags & SLOT_FLAG_ACTION != 0 {
        "action"
    } else if flags & SLOT_FLAG_CONFIG != 0 {
        "in"
    } else if flags & 0x04 != 0 {
        // SLOT_FLAG_RUNTIME — classify by known output names.
        match name {
            "out" | "xgy" | "xey" | "xly" | "div0" | "status" | "raise" | "lower" => "out",
            _ => "in",
        }
    } else {
        "property"
    }
}

/// Decode x,y position from the meta slot value.
///
/// Encoding: `0x01 | (x << 16) | (y << 24)` stored as an Int.
pub(crate) fn decode_position(meta: &SlotValue) -> (u8, u8) {
    match meta {
        SlotValue::Int(v) => {
            let bits = *v as u32;
            let x = ((bits >> 16) & 0xFF) as u8;
            let y = ((bits >> 24) & 0xFF) as u8;
            (x, y)
        }
        _ => (0, 0),
    }
}

/// Encode x,y position into a meta slot Int value.
pub(crate) fn encode_position(x: u8, y: u8) -> SlotValue {
    let bits: u32 = 0x01 | ((x as u32) << 16) | ((y as u32) << 24);
    SlotValue::Int(bits as i32)
}

/// Convert a SlotValue to a JSON value.
pub(crate) fn slot_value_to_json(value: &SlotValue) -> serde_json::Value {
    match value {
        SlotValue::Bool(v) => serde_json::Value::Bool(*v),
        SlotValue::Int(v) => serde_json::json!(*v),
        SlotValue::Long(v) => serde_json::json!(*v),
        SlotValue::Float(v) => {
            if v.is_finite() {
                serde_json::json!(*v)
            } else {
                serde_json::Value::Null
            }
        }
        SlotValue::Double(v) => {
            if v.is_finite() {
                serde_json::json!(*v)
            } else {
                serde_json::Value::Null
            }
        }
        SlotValue::Str(s) => serde_json::Value::String(s.clone()),
        SlotValue::Buf(b) => {
            let hex_str: String = b.iter().map(|byte| format!("{:02x}", byte)).collect();
            serde_json::json!(format!("0x{}", hex_str))
        }
        SlotValue::Null => serde_json::Value::Null,
    }
}

/// A JSON integer that fits `i32`; a larger one is refused, not cut down.
fn json_i32(json: &serde_json::Value) -> Option<i32> {
    json.as_i64().and_then(|v| i32::try_from(v).ok())
}

/// Coerce a JSON value to a typed SlotValue based on the slot's type_id.
pub(crate) fn json_to_slot_value(json: &serde_json::Value, type_id: u8) -> Option<SlotValue> {
    match type_id {
        t if t == SoxValueType::Bool as u8 => json.as_bool().map(SlotValue::Bool),
        t if t == SoxValueType::Int as u8 => json_i32(json).map(SlotValue::Int),
        t if t == SoxValueType::Long as u8 => json.as_i64().map(SlotValue::Long),
        // A number too large for f32 would become infinity.
        t if t == SoxValueType::Float as u8 => json
            .as_f64()
            .map(|v| v as f32)
            .filter(|v| v.is_finite())
            .map(SlotValue::Float),
        t if t == SoxValueType::Double as u8 => json.as_f64().map(SlotValue::Double),
        t if t == SoxValueType::Buf as u8 => json.as_str().map(|s| SlotValue::Str(s.to_string())),
        // Byte and short are unsigned and kept as Int. A value outside the
        // slot's range is refused, not cut: on the wire it would be cut to
        // the slot's width and read differently there than here (S-124).
        t if t == SoxValueType::Byte as u8 => json
            .as_i64()
            .and_then(|v| u8::try_from(v).ok())
            .map(|v| SlotValue::Int(i32::from(v))),
        t if t == SoxValueType::Short as u8 => json
            .as_i64()
            .and_then(|v| u16::try_from(v).ok())
            .map(|v| SlotValue::Int(i32::from(v))),
        _ => None,
    }
}

/// Map a (kit_id, type_id) to a category name for the palette.
pub(crate) fn category_for_type(kit_id: u8, type_id: u8) -> &'static str {
    match (kit_id, type_id) {
        // Arithmetic
        (2, 3) | (2, 4) | (2, 49) | (2, 50) | (2, 37) | (2, 38) | (2, 18) => "Arithmetic",
        // Math
        (2, 39) | (2, 23) | (2, 34) | (2, 35) | (2, 32) | (2, 47) => "Math",
        // Logic
        (2, 5) | (2, 6) | (2, 42) | (2, 43) | (2, 40) | (2, 59) => "Logic",
        // Comparator
        (2, 12) => "Comparator",
        // Conversion
        (2, 10) | (2, 22) | (2, 26) => "Conversion",
        // Switch
        (2, 1) | (2, 11) | (2, 28) => "Switch",
        // Hysteresis
        (2, 25) | (2, 48) | (2, 46) => "Hysteresis",
        // Constant
        (2, 14) | (2, 15) | (2, 13) => "Constant",
        // Actuator
        (2, 57) | (2, 56) | (2, 58) => "Actuator",
        // Stateful
        (2, 19) | (2, 20) | (2, 16) | (2, 44) | (2, 54) | (2, 55) => "Stateful",
        // Sequencer
        (2, 31) => "Sequencer",
        // Sensor
        (1, 100) => "Sensor",
        // Default
        _ => "Other",
    }
}

/// Check if a component is a system component (id < 7).
pub(crate) fn is_system_comp(comp_id: u16) -> bool {
    comp_id < 7
}

/// Build a TreeComponentJson from a VirtualComponent.
fn comp_to_tree_json(comp: &VirtualComponent, tree: &ComponentTree) -> TreeComponentJson {
    let position = if let Some(meta_slot) = comp.slots.first() {
        decode_position(&meta_slot.value)
    } else {
        (0, 0)
    };
    TreeComponentJson {
        comp_id: comp.comp_id,
        parent_id: comp.parent_id,
        name: comp.name.clone(),
        type_name: comp.type_name.clone(),
        kit_id: comp.kit_id,
        type_id: comp.type_id,
        children: comp.children.clone(),
        position,
        is_channel: tree.is_channel_comp(comp.comp_id),
        is_system: is_system_comp(comp.comp_id),
    }
}

/// Build a CompDetailJson from a VirtualComponent.
fn comp_to_detail_json(
    comp: &VirtualComponent,
    tree: &ComponentTree,
    dyn_store: Option<&DynSlotStoreHandle>,
) -> CompDetailJson {
    let position = if let Some(meta_slot) = comp.slots.first() {
        decode_position(&meta_slot.value)
    } else {
        (0, 0)
    };
    let slots: Vec<SlotJson> = comp
        .slots
        .iter()
        .enumerate()
        .map(|(idx, slot)| SlotJson {
            index: idx,
            name: slot.name.clone(),
            type_id: slot.type_id,
            type_name: sox_type_name(slot.type_id),
            flags: slot.flags,
            direction: slot_direction(slot.flags, &slot.name),
            value: slot_value_to_json(&slot.value),
        })
        .collect();
    let links: Vec<LinkJson> = comp
        .links
        .iter()
        .map(|l| LinkJson {
            from_comp: l.from_comp,
            from_slot: l.from_slot,
            to_comp: l.to_comp,
            to_slot: l.to_slot,
        })
        .collect();
    // Fetch dynamic tags from the side-car store if available.
    let tags = dyn_store.and_then(|ds| {
        let store = ds.read().ok()?;
        store.get_all(comp.comp_id).cloned()
    });
    CompDetailJson {
        comp_id: comp.comp_id,
        parent_id: comp.parent_id,
        name: comp.name.clone(),
        type_name: comp.type_name.clone(),
        kit_id: comp.kit_id,
        type_id: comp.type_id,
        children: comp.children.clone(),
        position,
        is_channel: tree.is_channel_comp(comp.comp_id),
        is_system: is_system_comp(comp.comp_id),
        slots,
        links,
        tags,
    }
}

// ── Handlers ────────────────────────────────────────────────

/// GET /api/sox/tree — full component tree.
///
/// Returns `{ "components": [...] }` so the editor can destructure easily.
pub async fn get_tree(State(state): State<SoxApiState>) -> Response {
    let tree = crate::lock::read_or_recover(&state.tree, "SOX component tree");
    let mut comps: Vec<TreeComponentJson> = tree
        .comp_ids()
        .into_iter()
        .filter_map(|id| tree.get(id).map(|c| comp_to_tree_json(c, &tree)))
        .collect();
    // Sort by comp_id for stable output.
    comps.sort_by_key(|c| c.comp_id);
    Json(serde_json::json!({ "components": comps })).into_response()
}

/// GET /api/sox/comp/{id} — single component detail.
///
/// Content negotiation: returns Trio text format when `Accept: text/trio` is
/// present in the request headers. Default is JSON.
pub async fn get_comp(
    headers: HeaderMap,
    State(state): State<SoxApiState>,
    Path(id): Path<u16>,
) -> Response {
    let tree = crate::lock::read_or_recover(&state.tree, "SOX component tree");
    match tree.get(id) {
        Some(comp) => {
            let detail = comp_to_detail_json(comp, &tree, state.dyn_store.as_ref());

            // Check Accept header for Trio format request
            let wants_trio = headers
                .get(axum::http::header::ACCEPT)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.contains(super::trio::TRIO_CONTENT_TYPE))
                .unwrap_or(false);

            if wants_trio {
                // Convert to tag map and encode as Trio
                let json_val = serde_json::to_value(&detail).unwrap_or_default();
                let tags = match json_val {
                    serde_json::Value::Object(map) => {
                        map.into_iter().collect::<std::collections::HashMap<_, _>>()
                    }
                    _ => std::collections::HashMap::new(),
                };
                let trio_text = super::trio::encode_trio(&tags);
                (
                    StatusCode::OK,
                    [(
                        axum::http::header::CONTENT_TYPE,
                        super::trio::TRIO_CONTENT_TYPE,
                    )],
                    trio_text,
                )
                    .into_response()
            } else {
                Json(detail).into_response()
            }
        }
        None => (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response(),
    }
}

/// POST /api/sox/comp — add a new component.
pub async fn add_comp(
    State(state): State<SoxApiState>,
    Json(req): Json<AddCompRequest>,
) -> Response {
    // Centralised Sedona-compatible name validation.
    if let Some(err) = crate::sox::name_intern::NameInternTable::validate_name(&req.name) {
        return (StatusCode::BAD_REQUEST, err).into_response();
    }

    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");

    // Validate parent exists.
    if tree.get(req.parent_id).is_none() {
        return (
            StatusCode::BAD_REQUEST,
            format!("parent {} not found", req.parent_id),
        )
            .into_response();
    }
    // Nothing hangs below a channel component (R-18).
    if let Some(refusal) = tree.add_refusal(req.parent_id, &req.name) {
        tracing::info!(parent_id = req.parent_id, reason = ?refusal, "SOX: add refused");
        return (StatusCode::FORBIDDEN, refusal.message()).into_response();
    }

    // Resolve slots from manifest_db or use empty.
    let slots = match state.manifest_db.get_slots(req.kit_id, req.type_id) {
        Some(manifest_slots) => ManifestDb::slots_to_virtual(manifest_slots),
        None => {
            // Minimal: just a meta slot.
            vec![VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            }]
        }
    };

    // Resolve type name.
    let type_name = state
        .manifest_db
        .type_name(req.kit_id, req.type_id)
        .unwrap_or_else(|| format!("Type_{}_{}", req.kit_id, req.type_id));

    let comp_id = tree.next_comp_id();
    let comp = VirtualComponent {
        comp_id,
        parent_id: req.parent_id,
        name: req.name,
        type_name,
        kit_id: req.kit_id,
        type_id: req.type_id,
        children: Vec::new(),
        slots,
        links: Vec::new(),
    };

    tree.add(comp);
    tree.mark_user_added(comp_id);
    tree.mark_dirty();

    (StatusCode::CREATED, Json(AddCompResponse { comp_id })).into_response()
}

/// DELETE /api/sox/comp/{id} — delete a component.
pub async fn delete_comp(State(state): State<SoxApiState>, Path(id): Path<u16>) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");

    // System and channel components stay (R-18).
    if let Some(refusal) = tree.delete_refusal(id) {
        tracing::info!(comp_id = id, reason = ?refusal, "SOX: delete refused");
        return (StatusCode::FORBIDDEN, refusal.message()).into_response();
    }

    // The whole subtree goes, with its links (R-61).
    match tree.remove_subtree(id) {
        Some(removed) => {
            tree.mark_dirty();
            drop(tree);
            crate::sox::sox_ops::forget_tags(state.dyn_store.as_ref(), &removed);
            tracing::info!(
                comp_id = id,
                removed = removed.len(),
                "SOX: component deleted"
            );
            StatusCode::NO_CONTENT.into_response()
        }
        None => (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response(),
    }
}

/// PUT /api/sox/comp/{id}/name — rename a component.
pub async fn rename_comp(
    State(state): State<SoxApiState>,
    Path(id): Path<u16>,
    Json(req): Json<RenameRequest>,
) -> Response {
    // Centralised Sedona-compatible name validation.
    if let Some(err) = crate::sox::name_intern::NameInternTable::validate_name(&req.name) {
        return (StatusCode::BAD_REQUEST, err).into_response();
    }
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    // System and channel components keep the name the start gave them (R-18).
    if let Some(refusal) = tree.rename_refusal(id, &req.name) {
        tracing::info!(comp_id = id, reason = ?refusal, "SOX: rename refused");
        return (StatusCode::FORBIDDEN, refusal.message()).into_response();
    }
    if tree.rename(id, req.name) {
        tree.mark_dirty();
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response()
    }
}

/// PUT /api/sox/comp/{id}/slot/{idx} — write a slot value.
pub async fn write_slot(
    State(state): State<SoxApiState>,
    Path((id, idx)): Path<(u16, usize)>,
    Json(req): Json<SlotWriteRequest>,
) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    let slot_type_id = {
        let comp = match tree.get(id) {
            Some(c) => c,
            None => {
                return (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response()
            }
        };
        match comp.slots.get(idx) {
            Some(slot) => slot.type_id,
            None => {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("slot index {idx} out of range"),
                )
                    .into_response()
            }
        }
    };

    let new_value = match json_to_slot_value(&req.value, slot_type_id) {
        Some(v) => v,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                format!("cannot coerce value to type_id {slot_type_id}"),
            )
                .into_response()
        }
    };

    if let Some(comp) = tree.get_mut(id) {
        if let Some(slot) = comp.slots.get_mut(idx) {
            slot.value = new_value;
        }
    }
    if let Ok(slot) = u8::try_from(idx) {
        tree.note_user_write(id, slot);
    }
    tree.mark_dirty();
    StatusCode::NO_CONTENT.into_response()
}

/// POST /api/sox/comp/{id}/invoke/{slot} — invoke an action slot.
///
/// For action slots like "set", "setTrue", "setFalse":
/// - setTrue: set the bool slot to true
/// - setFalse: set the bool slot to false
/// - set: set to the value from request body (or toggle bool)
pub async fn invoke_action(
    State(state): State<SoxApiState>,
    Path((id, slot_name)): Path<(u16, String)>,
    body: Option<Json<SlotWriteRequest>>,
) -> Response {
    // Saved now, and a failure is said: the periodic save would otherwise
    // be the only one, and its failure never reaches the client (S-119).
    // The snapshot is taken under the lock; the file is written once the
    // lock is let go, on a blocking thread (S-132).
    if matches!(slot_name.as_str(), "save" | "hibernate") {
        let save = {
            let tree = crate::lock::read_or_recover(&state.tree, "SOX component tree");
            tree.get(id)
                .is_some_and(|c| {
                    c.slots
                        .iter()
                        .any(|s| s.name == slot_name && s.flags & SLOT_FLAG_ACTION != 0)
                })
                .then(|| ClientSave::new(&tree, &slot_name))
        };
        if let Some(save) = save {
            return if save.written().await {
                StatusCode::NO_CONTENT.into_response()
            } else {
                (StatusCode::INTERNAL_SERVER_ERROR, "save failed").into_response()
            };
        }
    }

    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");

    let comp = match tree.get_mut(id) {
        Some(c) => c,
        None => {
            return (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response()
        }
    };

    // Find the slot by name.
    let slot_idx = comp.slots.iter().position(|s| s.name == slot_name);
    let slot_idx = match slot_idx {
        Some(i) => i,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                format!("slot '{}' not found on component {id}", slot_name),
            )
                .into_response()
        }
    };

    // A property is not invoked, and an action without a handler is not
    // answered as done (S-123). A value sent with such a call used to be
    // written to the action slot itself.
    if comp
        .slots
        .get(slot_idx)
        .is_none_or(|s| s.flags & SLOT_FLAG_ACTION == 0)
    {
        return (
            StatusCode::BAD_REQUEST,
            format!("slot '{slot_name}' on component {id} is not an action"),
        )
            .into_response();
    }
    if !crate::sox::sox_handlers::is_supported_action(&slot_name) {
        return (
            StatusCode::BAD_REQUEST,
            format!("action '{slot_name}' is not supported"),
        )
            .into_response();
    }

    // Apply action.
    let mut written: Option<usize> = None;
    match slot_name.as_str() {
        "setTrue" => {
            // Find the target bool slot (usually the first runtime bool).
            for (index, slot) in comp.slots.iter_mut().enumerate() {
                if slot.type_id == SoxValueType::Bool as u8 && slot.flags & SLOT_FLAG_ACTION == 0 {
                    slot.value = SlotValue::Bool(true);
                    written = Some(index);
                    break;
                }
            }
        }
        "setFalse" => {
            for (index, slot) in comp.slots.iter_mut().enumerate() {
                if slot.type_id == SoxValueType::Bool as u8 && slot.flags & SLOT_FLAG_ACTION == 0 {
                    slot.value = SlotValue::Bool(false);
                    written = Some(index);
                    break;
                }
            }
        }
        // The value goes to the slot the action sets (`out`, else `in`),
        // not to the action slot itself; without a value nothing is set and
        // that is said (S-119).
        "set" | "setNull"
            if comp
                .slots
                .get(slot_idx)
                .is_some_and(|s| s.flags & SLOT_FLAG_ACTION != 0) =>
        {
            let target = crate::sox::sox_handlers::action_target_index(&comp.slots);
            let Some(target_slot) = target.and_then(|index| comp.slots.get_mut(index)) else {
                return (
                    StatusCode::BAD_REQUEST,
                    format!("component {id} has no slot to set"),
                )
                    .into_response();
            };
            let value = if slot_name == "setNull" {
                // The null of the slot's own type (S-129).
                match crate::sox::sox_handlers::null_for_type(target_slot.type_id) {
                    Some(null) => null,
                    None => {
                        return (StatusCode::BAD_REQUEST, "this slot's type has no null")
                            .into_response()
                    }
                }
            } else {
                let Some(Json(req)) = body else {
                    return (StatusCode::BAD_REQUEST, "set needs a value").into_response();
                };
                let type_id = target_slot.type_id;
                match json_to_slot_value(&req.value, type_id) {
                    Some(val) => val,
                    None => {
                        return (
                            StatusCode::BAD_REQUEST,
                            format!("cannot coerce value to type_id {type_id}"),
                        )
                            .into_response()
                    }
                }
            };
            target_slot.value = value;
            written = target;
        }
        // Refused above.
        _ => {}
    }
    // Without a bool slot nothing was set, and that is said (S-123).
    if written.is_none() && matches!(slot_name.as_str(), "setTrue" | "setFalse") {
        return (
            StatusCode::BAD_REQUEST,
            format!("component {id} has no bool slot to set"),
        )
            .into_response();
    }
    // A write by the user ends the wait of a slot that kept a value from
    // an unfed input (R-69).
    if let Some(slot) = written.and_then(|index| u8::try_from(index).ok()) {
        tree.note_user_write(id, slot);
    }

    // Nothing written, nothing to save.
    if written.is_some() {
        tree.mark_dirty();
    }
    StatusCode::NO_CONTENT.into_response()
}

/// POST /api/sox/link — add a link.
pub async fn add_link(State(state): State<SoxApiState>, Json(req): Json<LinkRequest>) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    use crate::sox::sox_handlers::LinkError;
    match tree.try_add_link(req.from_comp, req.from_slot, req.to_comp, req.to_slot) {
        Ok(()) => {
            tree.mark_dirty();
            StatusCode::CREATED.into_response()
        }
        Err(e @ LinkError::NotFound) => (StatusCode::NOT_FOUND, e.to_string()).into_response(),
        Err(e @ LinkError::BadSlot) => (StatusCode::BAD_REQUEST, e.to_string()).into_response(),
        Err(LinkError::Duplicate | LinkError::Cycle) => (
            StatusCode::CONFLICT,
            "link already exists or would create a cycle",
        )
            .into_response(),
    }
}

/// DELETE /api/sox/link — delete a link.
pub async fn delete_link(
    State(state): State<SoxApiState>,
    Json(req): Json<LinkRequest>,
) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    if tree.remove_link(req.from_comp, req.from_slot, req.to_comp, req.to_slot) {
        tree.mark_dirty();
        StatusCode::NO_CONTENT.into_response()
    } else {
        (StatusCode::NOT_FOUND, "link not found").into_response()
    }
}

/// PUT /api/sox/comp/{id}/reorder — reorder a parent's children (Phase 14.0Aj).
///
/// Request body: `{"children": [child_id, child_id, ...]}`.
///
/// The new order must contain **exactly** the current set of children —
/// no additions, no removals. Returns 204 on success, 404 if the parent
/// doesn't exist, 400 if the set of child IDs doesn't match the current
/// children.
pub async fn reorder_children(
    State(state): State<SoxApiState>,
    Path(id): Path<u16>,
    Json(req): Json<ReorderRequest>,
) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    if tree.get(id).is_none() {
        return (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response();
    }
    if !tree.reorder_children(id, &req.children) {
        return (
            StatusCode::BAD_REQUEST,
            "new order must contain the exact set of current children",
        )
            .into_response();
    }
    tree.mark_dirty();
    StatusCode::NO_CONTENT.into_response()
}

/// PUT /api/sox/comp/{id}/pos — update component position.
pub async fn update_pos(
    State(state): State<SoxApiState>,
    Path(id): Path<u16>,
    Json(req): Json<PosRequest>,
) -> Response {
    let mut tree = crate::lock::write_or_recover(&state.tree, "SOX component tree");
    let comp = match tree.get_mut(id) {
        Some(c) => c,
        None => {
            return (StatusCode::NOT_FOUND, format!("component {id} not found")).into_response()
        }
    };

    // Meta slot is always slot 0.
    if comp.slots.is_empty() {
        return (StatusCode::BAD_REQUEST, "component has no meta slot").into_response();
    }
    comp.slots[0].value = encode_position(req.x, req.y);
    tree.mark_dirty();
    StatusCode::NO_CONTENT.into_response()
}

/// GET /api/sox/palette — available component types.
pub async fn get_palette(State(state): State<SoxApiState>) -> Response {
    let mut entries: Vec<PaletteEntry> = state
        .manifest_db
        .all_types()
        .map(|(&(kit_id, type_id), slots)| {
            let kit_name = DEFAULT_KITS
                .get(kit_id as usize)
                .map(|k| k.name.to_string())
                .unwrap_or_else(|| format!("kit{}", kit_id));
            let type_name = state
                .manifest_db
                .type_name(kit_id, type_id)
                .unwrap_or_else(|| format!("Type{}", type_id));
            let category = category_for_type(kit_id, type_id);
            let slot_list: Vec<PaletteSlotJson> = slots
                .iter()
                .map(|s| PaletteSlotJson {
                    name: s.name.clone(),
                    type_id: s.type_id,
                    type_name: sox_type_name(s.type_id),
                    flags: s.flags,
                    direction: slot_direction(s.flags, &s.name),
                })
                .collect();
            PaletteEntry {
                kit_id,
                type_id,
                kit_name,
                type_name,
                category,
                slots: slot_list,
            }
        })
        .collect();
    // Sort for stable output.
    entries.sort_by_key(|e| (e.kit_id, e.type_id));
    Json(entries).into_response()
}

/// GET /api/sox/names — interned name table statistics and entries.
pub async fn get_names(State(state): State<SoxApiState>) -> Response {
    let tree = crate::lock::read_or_recover(&state.tree, "SOX component tree");
    let (count, total_bytes, avg_length) = tree.name_table.stats();
    let names: Vec<serde_json::Value> = tree
        .name_table
        .all_names()
        .into_iter()
        .map(|(id, name)| {
            serde_json::json!({
                "id": id.0,
                "name": name,
            })
        })
        .collect();
    Json(serde_json::json!({
        "count": count,
        "totalBytes": total_bytes,
        "avgLength": avg_length,
        "names": names,
    }))
    .into_response()
}

/// Build the SOX API read sub-router.
///
/// The caller wraps it with `require_upgrade_auth` (bearer or session
/// cookie; R-55, S-33) and the write routes with `require_auth`.
pub fn public_router(state: SoxApiState) -> axum::Router {
    use axum::routing::get;
    axum::Router::new()
        .route("/api/sox/tree", get(get_tree))
        .route("/api/sox/comp/{id}", get(get_comp))
        .route("/api/sox/palette", get(get_palette))
        .route("/api/sox/names", get(get_names))
        .with_state(state)
}

pub fn protected_router(state: SoxApiState) -> axum::Router {
    use axum::routing::{delete, post, put};
    axum::Router::new()
        .route("/api/sox/comp", post(add_comp))
        .route("/api/sox/comp/{id}", delete(delete_comp))
        .route("/api/sox/comp/{id}/name", put(rename_comp))
        .route("/api/sox/comp/{id}/slot/{idx}", put(write_slot))
        .route("/api/sox/comp/{id}/invoke/{slot}", post(invoke_action))
        .route("/api/sox/link", post(add_link).delete(delete_link))
        .route("/api/sox/comp/{id}/pos", put(update_pos))
        .route("/api/sox/comp/{id}/reorder", put(reorder_children))
        .with_state(state)
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use super::*;
    use crate::sox::sox_handlers::{CHANNEL_COMP_BASE, NO_PARENT};

    const USER: u16 = 300;
    const BELOW_CHANNEL: u16 = 310;

    fn comp(comp_id: u16, parent_id: u16) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id,
            name: format!("c{comp_id}"),
            type_name: "Test".into(),
            kit_id: 200,
            type_id: 1,
            children: Vec::new(),
            slots: (0..3)
                .map(|i| VirtualSlot {
                    name: format!("s{i}"),
                    type_id: SoxValueType::Float as u8,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                })
                .collect(),
            links: Vec::new(),
        }
    }

    /// A channel component (id 100) that feeds a user component, with
    /// another user component below it. Nothing is waiting to be saved.
    fn state_with_a_channel_component() -> SoxApiState {
        let manifest_db = Arc::new(ManifestDb::load(""));
        let mut tree = ComponentTree::new_with_manifest(manifest_db.clone());
        tree.add(comp(0, NO_PARENT));
        tree.add(comp(USER, 0));
        tree.add(comp(CHANNEL_COMP_BASE, 0));
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;
        tree.add(comp(BELOW_CHANNEL, CHANNEL_COMP_BASE));
        tree.mark_user_added(BELOW_CHANNEL);
        assert!(tree.add_link(CHANNEL_COMP_BASE, 1, USER, 1));
        let _ = tree.take_dirty();
        SoxApiState {
            tree: Arc::new(RwLock::new(tree)),
            manifest_db,
            dyn_store: None,
        }
    }

    async fn body_text(resp: Response) -> String {
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn delete_refuses_a_channel_component() {
        let state = state_with_a_channel_component();
        let resp = delete_comp(State(state.clone()), Path(CHANNEL_COMP_BASE)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_text(resp).await, "cannot delete a channel component");

        let mut tree = state.tree.write().unwrap();
        assert!(tree.get(CHANNEL_COMP_BASE).is_some());
        assert!(tree.get(BELOW_CHANNEL).is_some());
        assert!(tree.is_user_added(BELOW_CHANNEL));
        assert_eq!(tree.get(USER).unwrap().links.len(), 1, "the link it feeds");
        assert!(!tree.take_dirty(), "nothing to save after a refused delete");
    }

    fn rename_to(name: &str) -> Json<RenameRequest> {
        Json(RenameRequest { name: name.into() })
    }

    fn add_below(parent_id: u16) -> Json<AddCompRequest> {
        Json(AddCompRequest {
            parent_id,
            kit_id: 200,
            type_id: 1,
            name: "child".into(),
        })
    }

    #[tokio::test]
    async fn rename_refuses_system_and_channel_components() {
        let state = state_with_a_channel_component();
        let before = state
            .tree
            .read()
            .unwrap()
            .get(CHANNEL_COMP_BASE)
            .unwrap()
            .name
            .clone();

        let resp = rename_comp(
            State(state.clone()),
            Path(CHANNEL_COMP_BASE),
            rename_to("renamed"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_text(resp).await, "cannot rename a channel component");
        for id in 0..7u16 {
            let resp = rename_comp(State(state.clone()), Path(id), rename_to("renamed")).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "system id {id}");
        }
        {
            let mut tree = state.tree.write().unwrap();
            assert_eq!(tree.get(CHANNEL_COMP_BASE).unwrap().name, before);
            assert_eq!(tree.lookup_by_name("renamed"), None);
            assert!(!tree.take_dirty(), "nothing to save after a refused rename");
        }

        // The other answers are the ones this route gave before.
        let resp = rename_comp(
            State(state.clone()),
            Path(CHANNEL_COMP_BASE),
            rename_to("1bad"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = rename_comp(State(state.clone()), Path(999), rename_to("renamed")).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        let resp = rename_comp(
            State(state.clone()),
            Path(BELOW_CHANNEL),
            rename_to("renamed"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            state.tree.read().unwrap().get(BELOW_CHANNEL).unwrap().name,
            "renamed"
        );
    }

    #[tokio::test]
    async fn add_refuses_a_channel_parent() {
        let state = state_with_a_channel_component();
        let before = state.tree.read().unwrap().len();

        let resp = add_comp(State(state.clone()), add_below(CHANNEL_COMP_BASE)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(
            body_text(resp).await,
            "cannot add a component below a channel component"
        );
        {
            let mut tree = state.tree.write().unwrap();
            assert_eq!(tree.len(), before);
            assert_eq!(
                tree.get(CHANNEL_COMP_BASE).unwrap().children,
                vec![BELOW_CHANNEL]
            );
            assert!(!tree.take_dirty(), "nothing to save after a refused add");
        }

        // A missing parent and a user parent answer as before.
        let resp = add_comp(State(state.clone()), add_below(999)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp = add_comp(State(state.clone()), add_below(BELOW_CHANNEL)).await;
        assert!(resp.status().is_success(), "{}", resp.status());
        assert_eq!(state.tree.read().unwrap().len(), before + 1);
    }

    #[tokio::test]
    async fn rename_and_add_refuse_a_second_output_bridge() {
        let state = state_with_a_channel_component();
        {
            let mut tree = state.tree.write().unwrap();
            tree.update_from_channels(&[sandstar_ipc::types::ChannelInfo {
                id: 360,
                label: "DO6".into(),
                channel_type: "digital".into(),
                direction: "out".into(),
                enabled: true,
                status: "Ok".into(),
                cur: 0.0,
                raw: 0.0,
            }]);
            tree.mark_user_added(USER);
            assert!(tree.rename(USER, "ch360".into()));
            let _ = tree.take_dirty();
        }
        let text = "another component is already the bridge to this output channel";
        let before = state.tree.read().unwrap().len();

        let resp = rename_comp(
            State(state.clone()),
            Path(BELOW_CHANNEL),
            rename_to("ch_360"),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_text(resp).await, text);
        let resp = add_comp(
            State(state.clone()),
            Json(AddCompRequest {
                parent_id: USER,
                kit_id: 200,
                type_id: 1,
                name: "ch360".into(),
            }),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_text(resp).await, text);
        {
            let mut tree = state.tree.write().unwrap();
            assert_eq!(tree.len(), before);
            assert_eq!(tree.lookup_by_name("ch360"), Some(USER));
            assert!(!tree.take_dirty(), "nothing to save after the refusals");
        }

        // The bridge itself takes its other name.
        let resp = rename_comp(State(state.clone()), Path(USER), rename_to("ch_360")).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
    }

    #[tokio::test]
    async fn delete_keeps_its_other_answers() {
        let state = state_with_a_channel_component();
        for id in 0..7u16 {
            let resp = delete_comp(State(state.clone()), Path(id)).await;
            assert_eq!(resp.status(), StatusCode::FORBIDDEN, "system id {id}");
        }
        let resp = delete_comp(State(state.clone()), Path(999)).await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        // The user's own components still go, also the one below a channel.
        let resp = delete_comp(State(state.clone()), Path(BELOW_CHANNEL)).await;
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);
        let tree = state.tree.read().unwrap();
        assert!(tree.get(BELOW_CHANNEL).is_none());
        assert!(tree.get(CHANNEL_COMP_BASE).is_some());
    }
}
