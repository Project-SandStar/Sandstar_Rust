//! SOX command handlers and virtual component tree.
//!
//! The Sandstar engine uses flat channels, but Sedona Application Editor
//! expects a hierarchical component tree. This module presents a virtual tree:
//!
//! ```text
//! App (compId=0)
//! +-- service (1)
//! |   +-- sox (2)
//! |   +-- users (3)
//! |   +-- plat (4)
//! +-- io (5)
//! |   +-- ch_1113 (100) -> maps to engine channel 1113
//! |   +-- ch_1713 (101) -> maps to engine channel 1713
//! |   +-- ...
//! +-- control (6)
//!     +-- (reserved for future PID/sequencer mapping)
//! ```
//!
//! SOX commands are handled synchronously against the tree. Write commands
//! are forwarded to the engine via the `EngineHandle` command channel.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use sandstar_ipc::types::ChannelInfo;
use serde::{Deserialize, Serialize};

use super::sox_protocol::{SoxCmd, SoxReader, SoxRequest, SoxResponse, SoxValueType};

/// Batch of component slot updates: (comp_id, slot_updates, optional_state_update).
type ComponentUpdates = Vec<(u16, Vec<(usize, SlotValue)>, Option<ComponentState>)>;

// ---- Slot values ----

/// A slot value in the virtual component tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SlotValue {
    Bool(bool),
    Int(i32),
    Long(i64),
    /// A float that is not a number is Sedona's null float. JSON has no
    /// such number and writes it as `null`; read back, that is NaN again.
    /// Without this a saved file holding one could not be loaded at all
    /// (S-129).
    Float(#[serde(deserialize_with = "f32_or_nan")] f32),
    Double(#[serde(deserialize_with = "f64_or_nan")] f64),
    Str(String),
    Buf(Vec<u8>),
    Null,
}

fn f32_or_nan<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f32, D::Error> {
    Ok(Option::<f32>::deserialize(deserializer)?.unwrap_or(f32::NAN))
}

fn f64_or_nan<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<f64, D::Error> {
    Ok(Option::<f64>::deserialize(deserializer)?.unwrap_or(f64::NAN))
}

/// The null value of a slot type, as Sedona has it: NaN for `float` and
/// `double`, a null `bool` (2 on the wire); the integer types and `Buf`
/// have none (S-129).
pub fn null_for_type(type_id: u8) -> Option<SlotValue> {
    match SoxValueType::from_byte(type_id)? {
        SoxValueType::Float => Some(SlotValue::Float(f32::NAN)),
        SoxValueType::Double => Some(SlotValue::Double(f64::NAN)),
        SoxValueType::Bool | SoxValueType::Void => Some(SlotValue::Null),
        _ => None,
    }
}

impl SlotValue {
    /// Return the SOX type ID for this value.
    pub fn type_id(&self) -> u8 {
        match self {
            SlotValue::Bool(_) => SoxValueType::Bool as u8,
            SlotValue::Int(_) => SoxValueType::Int as u8,
            SlotValue::Long(_) => SoxValueType::Long as u8,
            SlotValue::Float(_) => SoxValueType::Float as u8,
            SlotValue::Double(_) => SoxValueType::Double as u8,
            SlotValue::Str(_) => SoxValueType::Double as u8 + 1, // Str = 7 (after Buf=8 in protocol)
            SlotValue::Buf(_) => SoxValueType::Buf as u8,
            SlotValue::Null => SoxValueType::Void as u8,
        }
    }
}

// ---- Slot flags ----

/// Slot property flags (matches Sedona slot flag definitions).
pub const SLOT_FLAG_PROPERTY: u8 = 0x00;
pub const SLOT_FLAG_CONFIG: u8 = 0x01;
#[allow(dead_code)]
pub const SLOT_FLAG_ACTION: u8 = 0x02;
#[allow(dead_code)]
pub const SLOT_FLAG_RUNTIME: u8 = 0x04;
#[allow(dead_code)]
pub const SLOT_FLAG_OPERATOR: u8 = 0x08;

// ---- Links ----

/// A Sedona component link (wiring an output slot to an input slot).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Link {
    pub from_comp: u16,
    pub from_slot: u8,
    pub to_comp: u16,
    pub to_slot: u8,
}

/// Why a link was not added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    /// The source or the target component does not exist.
    NotFound,
    /// A slot index is past the end of its component's slots.
    BadSlot,
    /// The same link is already there.
    Duplicate,
    /// The link would close a loop in the dataflow graph.
    Cycle,
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            LinkError::NotFound => "link component not found",
            LinkError::BadSlot => "link slot out of range",
            LinkError::Duplicate => "link already exists",
            LinkError::Cycle => "link would create a cycle",
        })
    }
}

/// What a tree holds that should not be there (see
/// [`ComponentTree::integrity_report`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct IntegrityReport {
    /// Components whose parent does not exist.
    pub orphans: usize,
    /// Links with a missing end or a slot index out of range.
    pub bad_links: usize,
}

// ---- Virtual component ----

/// A virtual Sedona component mapped from engine data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualComponent {
    pub comp_id: u16,
    pub parent_id: u16,
    pub name: String,
    pub type_name: String,
    pub kit_id: u8,
    pub type_id: u8,
    pub children: Vec<u16>,
    pub slots: Vec<VirtualSlot>,
    pub links: Vec<Link>,
}

/// A single slot on a virtual component.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualSlot {
    pub name: String,
    pub type_id: u8,
    pub flags: u8,
    pub value: SlotValue,
}

// ---- Component state (for stateful execution types) ----

/// Per-component execution state for stateful components (timers, counters, ramps).
///
/// Stored in a HashMap on ComponentTree, keyed by comp_id.
/// Initialized lazily on first execution tick.
#[derive(Debug, Clone, Default)]
pub struct ComponentState {
    /// Tick counter (used by DlyOn/DlyOff for delay counting).
    pub counter: i32,
    /// Direction flag (used by Ramp: 1=up, -1=down).
    pub direction: i32,
    /// Previous boolean input value (used by Count for edge detection).
    pub prev_bool: bool,
    /// When the component last took a step (DlyOn, DlyOff, Ramp, UpDn).
    /// These count seconds, not evaluations: a pass that comes less than
    /// a second after the last step moves them nothing (R-70). `None`
    /// before the first evaluation; moved along while the component
    /// waits for an input, so that time is not counted.
    pub last_step: Option<std::time::Instant>,
}

// ---- Component tree ----

/// No parent sentinel (root component).
pub const NO_PARENT: u16 = 0xFFFF;

/// Ids below this are the system components (app and services). They are
/// never deleted, neither by request nor as part of a subtree.
pub const FIRST_USER_COMP_ID: u16 = 7;

/// The `control` folder every tree has; user logic lives under it.
pub const CONTROL_FOLDER_COMP_ID: u16 = 6;

/// Base comp_id for channel-mapped components.
pub const CHANNEL_COMP_BASE: u16 = 100;

/// Why a component cannot be deleted ([`ComponentTree::delete_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeleteRefusal {
    /// One of the system components (`id < FIRST_USER_COMP_ID`).
    System,
    /// A component that stands for an engine channel.
    Channel,
    /// A channel component sits somewhere below it.
    HoldsChannel,
}

impl DeleteRefusal {
    /// The reason as the client reads it.
    pub fn message(self) -> &'static str {
        match self {
            Self::System => "cannot delete system components (id < 7)",
            Self::Channel => "cannot delete a channel component",
            Self::HoldsChannel => "cannot delete a component that holds a channel component",
        }
    }
}

/// The channel a user component of this name is bridged to: exactly `ch`,
/// one optional `_`, then digits only. `chch12` and `ch+12` are names, not
/// bridges (R-69).
fn bridge_channel_of_name(name: &str) -> Option<i32> {
    let rest = name.strip_prefix("ch")?;
    let digits = rest.strip_prefix('_').unwrap_or(rest);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<i32>().ok().filter(|id| *id > 0)
}

/// Whether a component of this kind can be the bridge to an output: not a
/// `ChannelRead` (kit 1 type 100, which reads by its type), and with the
/// slot a bridge sends (slot 1).
fn can_be_output_bridge(comp: &VirtualComponent) -> bool {
    !(comp.kit_id == 1 && comp.type_id == 100) && comp.slots.len() > 1
}

/// What a client reads when a name would give an output channel a second
/// bridge (S-169).
const OUTPUT_BRIDGE_TAKEN: &str = "another component is already the bridge to this output channel";

/// Why a component cannot be renamed ([`ComponentTree::rename_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenameRefusal {
    /// One of the system components (`id < FIRST_USER_COMP_ID`).
    System,
    /// A component that stands for an engine channel.
    Channel,
    /// The name would make it a second bridge to an output channel.
    OutputBridgeTaken,
}

impl RenameRefusal {
    /// The reason as the client reads it.
    pub fn message(self) -> &'static str {
        match self {
            Self::System => "cannot rename system components (id < 7)",
            Self::Channel => "cannot rename a channel component",
            Self::OutputBridgeTaken => OUTPUT_BRIDGE_TAKEN,
        }
    }
}

/// Why nothing can be added below a component
/// ([`ComponentTree::add_refusal`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AddRefusal {
    /// The parent stands for an engine channel.
    ChannelParent,
    /// The name would make it a second bridge to an output channel.
    OutputBridgeTaken,
}

impl AddRefusal {
    /// The reason as the client reads it.
    pub fn message(self) -> &'static str {
        match self {
            Self::ChannelParent => "cannot add a component below a channel component",
            Self::OutputBridgeTaken => OUTPUT_BRIDGE_TAKEN,
        }
    }
}

/// The virtual component tree builder.
pub struct ComponentTree {
    components: HashMap<u16, VirtualComponent>,
    next_id: u16,
    /// Upper bound (exclusive) of channel-mapped component IDs.
    /// Components in [CHANNEL_COMP_BASE, channel_comp_end) are channels with valid schemas.
    /// Components >= channel_comp_end are dynamically added (no manifest schema).
    pub channel_comp_end: u16,
    /// Manifest-based slot schema database (shared reference).
    /// Loaded at startup from kit manifest XML files.
    pub manifest_db: Arc<ManifestDb>,
    /// Component IDs that were added by the editor (not from channel config).
    /// These are persisted to disk so they survive restarts.
    user_added_ids: HashSet<u16>,
    /// Whether the tree has unsaved changes to user-added components.
    dirty: bool,
    /// File path for persisting user-added components.
    /// Defaults to `sox_components.json` in the config directory.
    persist_path: Option<String>,
    /// Keeps the saves of this tree in order and one at a time, outside
    /// the tree's own lock (S-132).
    save_gate: Arc<SaveGate>,
    /// Per-component execution state for stateful components (timers, counters, ramps).
    component_state: HashMap<u16, ComponentState>,
    /// Channel IDs that are output channels (direction = "out"/"AO"/"DO"/"do"/"ao").
    /// Taken from ChannelInfo.direction at tree build time and on every
    /// refresh (`update_from_channels`).
    output_channel_ids: HashSet<i32>,
    /// Channel id → the component that stands for it (R-66). The engine
    /// lists channels in no particular order and a reload can add or remove
    /// one, so a channel is found by its id, never by its place in the list.
    channel_comp_by_id: HashMap<u32, u16>,
    /// Channels that have a component but were absent from the last
    /// refresh (removed by a reload). Their component reads `Unknown` and a
    /// write that reaches it is not sent. Also the "warned once" record.
    missing_channels: HashSet<u32>,
    /// Channels seen in a refresh that have no component (added by a
    /// reload after the tree was built); logged once each.
    unmapped_channels: HashSet<u32>,
    /// Links to channel components that came from a file which did not
    /// record channels (R-66). They are kept as saved and their copy on
    /// the channel component is not put back; drawing one again clears it.
    unverified_links: HashSet<Link>,
    /// Saved links whose channel the engine did not have at load. Not in
    /// any component; written back to the file as they are.
    parked_links: Vec<ParkedLink>,
    /// What the last `load_user_components` changed.
    last_load: LoadReconcile,
    /// Bridged components (`ChannelRead`, `ch<NNNN>`) whose channel has no
    /// usable value right now, with that channel. They keep their last value
    /// (R-64). Kept only to log the change once, not on every tick.
    held_bridges: HashSet<(u16, i32)>,
    /// Links from a channel component's `out` slot that carry nothing right
    /// now, for the same reason: (from_comp, to_comp, to_slot). The target
    /// slot keeps its last value. Kept only to log the change once.
    held_links: HashSet<(u16, u16, u8)>,
    /// Set while the engine has not answered the refresh for too long
    /// (`mark_channels_stale`), cleared by the next refresh. Bridges and
    /// links hold on every channel while it is set, whatever a status
    /// slot says: a client can write to that slot (R-65).
    channels_stale: bool,
    /// Bridges and channel links that carried a usable value at least once
    /// since this start. What a component holds before that is a saved or
    /// default value, not a reading (R-65).
    fed_bridges: HashSet<(u16, i32)>,
    fed_links: HashSet<(u16, u16, u8)>,
    /// Components that rest, directly or through links, on an input that
    /// has carried nothing since this start. Worked out anew at each pass.
    unfed_now: HashSet<u16>,
    /// Passes a slot / a component still has to wait after its sources
    /// were fed, while the values computed before that move through the
    /// links (one link per pass). Absent means none.
    ///
    /// A chain of links clears by itself: the count of a source that has
    /// none reaches its target at the next pass. The count also goes down
    /// by one a pass, which only matters where links form a loop, which
    /// never clears by itself. It starts at `settle_budget`, more than the
    /// longest chain there can be, so no chain is let go early.
    slot_settle: HashMap<(u16, u8), u16>,
    comp_settle: HashMap<u16, u16>,
    /// Components that are not channel components, plus one.
    settle_budget: u16,
    /// Values kept from a channel because they come from an unfed input:
    /// (source component, channel component). Kept to log the change once.
    withheld_links: HashMap<(u16, u16), Withheld>,
    withheld_bridges: HashMap<(u16, u16), Withheld>,
    /// Slots that took a value from an unfed or still settling source
    /// whose link or source component then went away, with that value.
    /// The value stays what it was, so what is computed from it stays
    /// away from channels until the slot holds another value or is
    /// linked again (R-69).
    tainted_slots: HashMap<(u16, u8), SlotValue>,
    /// Links into a channel component and output bridges that carry
    /// nothing because of what they are: a slot the engine owns, or a
    /// value that is not a number. Kept only to log each once (R-69).
    refused_links: HashSet<LinkKey>,
    refused_bridges: HashSet<(u16, u16)>,
    /// (component, channel) of output bridges that do not write because a
    /// bridge with a lower id goes to the same channel. Kept to log each
    /// once (S-169).
    shadowed_bridges: HashMap<(u16, i32), u16>,
    /// Links between two components whose source value is, at the last
    /// pass, not one the target slot's type can hold. They carry nothing;
    /// the target keeps its value (S-127).
    mismatched_links: HashSet<LinkKey>,
    /// Links that were warned about for the above. A link stays here for
    /// as long as it exists, so a value that moves in and out of a
    /// `byte` range every pass is logged once, not every pass.
    mismatch_warned: HashSet<LinkKey>,
    /// Components that keep state and were not evaluated at the last pass
    /// because an input they rest on has had no reading yet. Kept only to
    /// log each once (R-65).
    frozen_comps: HashSet<u16>,
    /// Ramp and UpDn components that did not step at the last pass because
    /// a slot they compute from is not a number. Kept only to log each
    /// once (R-74).
    nonfinite_comps: HashSet<u16>,
    /// Output channels a bridge has handed a value to since this start, so
    /// level 17 there may be held as "sox-logic". When nothing in the tree
    /// feeds such a channel any more (its bridge was deleted or renamed)
    /// the level is released (R-81).
    owned_levels: HashSet<u32>,
    /// The time the timed components see; `None` is the system's
    /// monotonic clock. Set only by tests.
    clock_override: Option<std::time::Instant>,
    /// Where channel writes go when dataflow runs outside the SOX loop
    /// (`/live`). `None` when no SOX server runs: nothing is written then.
    channel_write_queue: Option<super::write_queue::SoxWriteQueue>,
    /// Reverse index: component name → comp_id for O(1) name lookups.
    /// Updated on add, rename, and remove. Used by the channel bridge
    /// ("chXXXX" ConstFloat matching) to avoid O(n) scans.
    name_to_comp: HashMap<String, u16>,
    /// Name intern table for deduplication and fast ID-based comparison.
    pub name_table: super::name_intern::NameInternTable,
}

/// Which channel a channel component stood for when the file was saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedChannelComp {
    pub comp_id: u16,
    pub channel: u32,
}

/// What loading the saved components changed to fit them to the channels
/// of this start (R-66, R-67). See [`ComponentTree::load_user_components`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadReconcile {
    /// User components whose saved id is a channel component's id now:
    /// (saved id, id given).
    pub moved: Vec<(u16, u16)>,
    /// Link ends and parents that named a channel component whose id is
    /// another one now.
    pub channel_refs_renumbered: usize,
    /// Links dropped because they named an id that was nothing when the
    /// file was saved, or a component that is not there.
    pub links_dropped: usize,
    /// Links set aside at this load because the engine does not have their
    /// channel. They stay in the file and come back with the channel.
    pub links_parked: usize,
    /// Links that had been set aside and are back, their channel being there.
    pub links_unparked: usize,
    /// Every link set aside after this load.
    pub parked_total: usize,
    /// The channels the set-aside links wait for.
    pub channels_missing: Vec<u32>,
    /// Entries of the file's channel record that were not believed: an id
    /// outside the channel range or a user component's, an id or a channel
    /// listed twice.
    pub record_entries_ignored: usize,
    /// Link copies put back on channel components.
    pub links_restored: usize,
    /// Links to channel components that the file cannot vouch for.
    pub links_unverified: usize,
    /// Saved components left out: a second one with the same id, or one
    /// for which no id was free.
    pub components_dropped: usize,
    /// Components put under the control folder because their saved parent
    /// is gone.
    pub reparented: usize,
}

impl LoadReconcile {
    /// Whether what is in the tree now differs from what the file holds.
    pub fn differs_from_file(&self) -> bool {
        !self.moved.is_empty()
            || self.channel_refs_renumbered > 0
            || self.links_dropped > 0
            || self.components_dropped > 0
            || self.reparented > 0
            || self.links_parked > 0
            || self.links_unparked > 0
            || self.record_entries_ignored > 0
    }
}

/// Where a saved component id points after a restart.
enum SavedRef {
    /// The same id.
    Same(u16),
    /// Another id: a moved user component or a renumbered channel component.
    Now(u16),
    /// A channel component by today's numbering, but the file does not say
    /// which channel it meant.
    Unverified(u16),
    /// A channel component whose channel the engine does not have now.
    Missing(u32),
    /// Nothing, and nothing when the file was saved.
    Nothing,
}

/// Keep the saved file as it is in `<path>.bak`, and the copy that was
/// there in `<path>.bak.1`. The new copy is complete before an older one is
/// touched: a copy that fails (disk full, power) leaves both as they were.
fn keep_copy_of(path: &str) -> std::io::Result<()> {
    let backup = format!("{path}.bak");
    let fresh = format!("{backup}.tmp");
    let placed = (|| {
        std::fs::copy(path, &fresh)?;
        // On the disk before it takes the place of the older copy.
        super::durable::sync_file(Path::new(&fresh))?;
        if Path::new(&backup).exists() {
            std::fs::rename(&backup, format!("{backup}.1"))?;
        }
        std::fs::rename(&fresh, &backup)
    })();
    match placed {
        Ok(()) => super::durable::sync_dir_of(Path::new(&backup)),
        Err(_) => {
            let _ = std::fs::remove_file(&fresh);
        }
    }
    placed
}

/// What `reconcile_loaded` hands to the load.
struct Reconciled {
    outcome: LoadReconcile,
    /// Links the file cannot vouch for, with the ids of this start.
    unverified: HashSet<Link>,
    /// Links still waiting for their channel.
    parked: Vec<ParkedLink>,
    /// Links whose channel is back, and whether each was unverified. Not
    /// in any component yet.
    returning: Vec<(Link, bool)>,
}

/// A saved link with an end on a channel the engine does not have. It is
/// kept in the file by channel id and put back when the channel is there:
/// a start with channels missing must not cost the wiring.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ParkedLink {
    /// Component id of the source; not used when `from_channel` is set.
    pub from_comp: u16,
    pub from_slot: u8,
    /// Component id of the target; not used when `to_channel` is set.
    pub to_comp: u16,
    pub to_slot: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_channel: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_channel: Option<u32>,
    /// It came from a file that did not record channels (see
    /// `PersistData::unverified_links`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unverified: bool,
}

/// JSON persistence format for user-added SOX components.
#[derive(Debug, Serialize, Deserialize)]
pub struct PersistData {
    /// User-added components (not channel-mapped or system).
    pub components: Vec<VirtualComponent>,
    /// The set of component IDs that are user-added.
    pub user_added_ids: Vec<u16>,
    /// The next available component ID counter.
    pub next_comp_id: u16,
    /// Optional: interned name table for fast startup.
    /// Old JSON files without this field work fine (defaults to empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub name_table: Vec<String>,
    /// The channel each channel component stood for at save time, so that
    /// links to channel components can follow their channel when the ids
    /// change (R-66). `None` in a file written before this was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_comps: Option<Vec<SavedChannelComp>>,
    /// Links to channel components carried over from a file without
    /// `channel_comps`: which channel they meant is not known.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified_links: Vec<Link>,
    /// Links waiting for a channel the engine did not have at the last load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked_links: Vec<ParkedLink>,
}

/// Keeps the saves of one tree in order and one at a time.
///
/// The file is written after the tree's lock is let go (S-132), so the lock
/// no longer does either. Without the gate two writers would share the one
/// `.tmp` file, and a snapshot taken earlier could be written after a later
/// one and put older components back on disk.
#[derive(Debug, Default)]
pub struct SaveGate {
    /// The number the last snapshot took; the next takes one more.
    next: std::sync::atomic::AtomicU64,
    /// The number of the newest snapshot on disk. Held for the whole write.
    written: std::sync::Mutex<u64>,
    /// Set when the saved file could not be read at load and could not be
    /// kept beside itself either: nothing is written for the rest of the
    /// run, so that the file stays as it is (R-86).
    closed: std::sync::atomic::AtomicBool,
}

/// What a save answers when the saves of its tree are off (R-86).
pub const SAVES_OFF: &str =
    "saving is off for this run: the saved file could not be read and could not be kept";

/// What a save writes: the user's components as they were at one moment.
///
/// Taken under the tree's lock ([`ComponentTree::save_snapshot`]) and
/// written without it ([`SaveSnapshot::write`]).
pub struct SaveSnapshot {
    data: PersistData,
    /// The tree's own path, if it was given one.
    path: Option<String>,
    gate: Arc<SaveGate>,
    /// The place of this snapshot among those of its tree.
    seq: u64,
}

/// How a save that did not fail ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOutcome {
    /// The file now holds this snapshot.
    Written,
    /// A snapshot taken later is on disk already; the file was left alone.
    Superseded,
}

impl SaveSnapshot {
    /// How many components the snapshot holds.
    pub fn components(&self) -> usize {
        self.data.components.len()
    }

    /// Write the snapshot to the tree's file.
    ///
    /// This is file I/O: on the runtime thread it is run through
    /// [`write_snapshot`]. It needs no lock of the tree.
    pub fn write(self) -> Result<SaveOutcome, String> {
        // One writer at a time, in the order the snapshots were taken.
        let mut written = self
            .gate
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The saves are turned off at load, before any snapshot of this
        // tree is taken; from then on nothing gets past this line.
        if self.gate.closed.load(std::sync::atomic::Ordering::Acquire) {
            return Err(SAVES_OFF.to_string());
        }
        if *written > self.seq {
            tracing::debug!(
                seq = self.seq,
                on_disk = *written,
                "SOX: save skipped, a later snapshot is on disk"
            );
            return Ok(SaveOutcome::Superseded);
        }
        let path = persist_path_for(self.path.as_deref());
        let json = serde_json::to_string_pretty(&self.data)
            .map_err(|e| format!("serialize error: {e}"))?;

        // Write atomically: the new file is whole on the disk before it
        // takes the name, so a power cut leaves the old file or the new one.
        let tmp_path = format!("{path}.tmp");
        let started = std::time::Instant::now();
        super::durable::write_synced_or_remove(Path::new(&tmp_path), json.as_bytes())
            .map_err(|e| format!("write error ({tmp_path}): {e}"))?;
        std::fs::rename(&tmp_path, &path)
            .map_err(|e| format!("rename error ({tmp_path} -> {path}): {e}"))?;
        super::durable::sync_dir_of(Path::new(&path));
        *written = self.seq;

        tracing::info!(
            path,
            components = self.data.components.len(),
            elapsed_ms = super::durable::elapsed_ms(started),
            "SOX: saved user components to disk"
        );
        Ok(SaveOutcome::Written)
    }
}

/// How long a save is waited for. After it a client is told that its save
/// failed, and the log says that a periodic save has not ended. Writing
/// the file takes milliseconds; this is for a disk that does not answer.
pub const SAVE_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// Start writing a snapshot on a blocking thread; the future gives the
/// result.
///
/// The runtime has one thread: file I/O on it stops REST, SOX, the drivers
/// and the poll loop together. The write is started by this call, not by
/// the first poll of the future, and it goes on if the future is dropped:
/// a snapshot that took the dirty flag with it is on its way to the disk
/// from here on. Call it inside the runtime, with no lock held.
pub fn write_snapshot(
    snapshot: SaveSnapshot,
) -> impl std::future::Future<Output = Result<SaveOutcome, String>> + Send + 'static {
    let task = tokio::task::spawn_blocking(move || snapshot.write());
    async move {
        match task.await {
            Ok(result) => result,
            Err(e) => Err(format!("the save task ended early: {e}")),
        }
    }
}

/// A save a client asked for: the snapshot is taken, the file is not
/// written yet.
///
/// A client is told how its save ended (R-74, S-119), so the one who takes
/// this waits for the write: with the tree's lock let go, and off the
/// runtime thread ([`ClientSave::written`], S-132).
pub struct ClientSave {
    /// Boxed: the outcome of an op carries this beside a plain response.
    snapshot: Box<SaveSnapshot>,
    /// `save` or `hibernate`, for the log.
    action: String,
}

impl ClientSave {
    /// Take the snapshot. The caller holds the tree's lock.
    pub fn new(tree: &ComponentTree, action: &str) -> Self {
        Self {
            snapshot: Box::new(tree.save_snapshot()),
            action: action.to_string(),
        }
    }

    /// Write the file on a blocking thread and say whether the components
    /// are on disk. Call with no lock held.
    ///
    /// The wait ends after [`SAVE_WAIT`]: the client is then told that its
    /// save failed. The write itself is not stopped by that and may still
    /// reach the disk.
    pub async fn written(self) -> bool {
        self.written_within(SAVE_WAIT).await
    }

    async fn written_within(self, wait: std::time::Duration) -> bool {
        let Self { snapshot, action } = self;
        let in_task = action.clone();
        // A write that fails is logged where it happens, on its own
        // thread: it is in the log even when the one who waits has gone.
        let task = tokio::task::spawn_blocking(move || Self::said(&in_task, snapshot.write()));
        match tokio::time::timeout(wait, task).await {
            Ok(Ok(written)) => written,
            Ok(Err(e)) => Self::said(&action, Err(format!("the save task ended early: {e}"))),
            Err(_) => Self::said(
                &action,
                Err(format!(
                    "the write has not ended in {} s and is not waited for any longer",
                    wait.as_secs()
                )),
            ),
        }
    }

    /// The same on the calling thread: for tests, and for a caller that is
    /// not on the runtime thread.
    pub fn written_now(self) -> bool {
        let Self { snapshot, action } = self;
        Self::said(&action, snapshot.write())
    }

    /// A failure goes to the log here; the caller tells the client.
    fn said(action: &str, result: Result<SaveOutcome, String>) -> bool {
        match result {
            // On disk: this snapshot, or one taken after it.
            Ok(SaveOutcome::Written | SaveOutcome::Superseded) => true,
            Err(e) => {
                tracing::error!(action = %action, error = %e, "SOX: saving user components failed");
                false
            }
        }
    }
}

/// The file the user's components are kept in.
///
/// Priority: environment variable > explicit path > default Linux path > current dir fallback.
fn persist_path_for(explicit: Option<&str>) -> String {
    if let Ok(env_path) = std::env::var("SANDSTAR_SOX_PERSIST_PATH") {
        return env_path;
    }
    if let Some(path) = explicit {
        return path.to_string();
    }
    // Default: Linux config dir, or current dir fallback
    let default_linux = "/home/eacio/sandstar/etc/config/sox_components.json";
    if Path::new("/home/eacio/sandstar/etc/config").exists() {
        default_linux.to_string()
    } else {
        "sox_components.json".to_string()
    }
}

impl ComponentTree {
    /// Create an empty tree (with no manifest database).
    pub fn new() -> Self {
        Self {
            components: HashMap::new(),
            next_id: 0,
            channel_comp_end: CHANNEL_COMP_BASE,
            manifest_db: Arc::new(ManifestDb::new()),
            user_added_ids: HashSet::new(),
            dirty: false,
            persist_path: None,
            save_gate: Arc::new(SaveGate::default()),
            component_state: HashMap::new(),
            output_channel_ids: HashSet::new(),
            channel_comp_by_id: HashMap::new(),
            missing_channels: HashSet::new(),
            unmapped_channels: HashSet::new(),
            unverified_links: HashSet::new(),
            parked_links: Vec::new(),
            last_load: LoadReconcile::default(),
            held_bridges: HashSet::new(),
            held_links: HashSet::new(),
            channels_stale: false,
            fed_bridges: HashSet::new(),
            fed_links: HashSet::new(),
            unfed_now: HashSet::new(),
            slot_settle: HashMap::new(),
            comp_settle: HashMap::new(),
            settle_budget: 1,
            withheld_links: HashMap::new(),
            withheld_bridges: HashMap::new(),
            tainted_slots: HashMap::new(),
            refused_links: HashSet::new(),
            mismatched_links: HashSet::new(),
            mismatch_warned: HashSet::new(),
            refused_bridges: HashSet::new(),
            shadowed_bridges: HashMap::new(),
            frozen_comps: HashSet::new(),
            nonfinite_comps: HashSet::new(),
            owned_levels: HashSet::new(),
            clock_override: None,
            channel_write_queue: None,
            name_to_comp: HashMap::new(),
            name_table: super::name_intern::NameInternTable::new(),
        }
    }

    /// Create an empty tree with a pre-loaded manifest database.
    pub fn new_with_manifest(manifest_db: Arc<ManifestDb>) -> Self {
        Self {
            components: HashMap::new(),
            next_id: 0,
            channel_comp_end: CHANNEL_COMP_BASE,
            output_channel_ids: HashSet::new(),
            channel_comp_by_id: HashMap::new(),
            missing_channels: HashSet::new(),
            unmapped_channels: HashSet::new(),
            unverified_links: HashSet::new(),
            parked_links: Vec::new(),
            last_load: LoadReconcile::default(),
            held_bridges: HashSet::new(),
            held_links: HashSet::new(),
            channels_stale: false,
            fed_bridges: HashSet::new(),
            fed_links: HashSet::new(),
            unfed_now: HashSet::new(),
            slot_settle: HashMap::new(),
            comp_settle: HashMap::new(),
            settle_budget: 1,
            withheld_links: HashMap::new(),
            withheld_bridges: HashMap::new(),
            tainted_slots: HashMap::new(),
            refused_links: HashSet::new(),
            mismatched_links: HashSet::new(),
            mismatch_warned: HashSet::new(),
            refused_bridges: HashSet::new(),
            shadowed_bridges: HashMap::new(),
            frozen_comps: HashSet::new(),
            nonfinite_comps: HashSet::new(),
            owned_levels: HashSet::new(),
            clock_override: None,
            channel_write_queue: None,
            manifest_db,
            user_added_ids: HashSet::new(),
            dirty: false,
            persist_path: None,
            save_gate: Arc::new(SaveGate::default()),
            component_state: HashMap::new(),
            name_to_comp: HashMap::new(),
            name_table: super::name_intern::NameInternTable::new(),
        }
    }

    /// Add a component to the tree. Also registers it as a child of its parent.
    ///
    /// The component's name is interned in the name table and indexed in the
    /// name-to-comp reverse map for O(1) lookups.
    pub fn add(&mut self, comp: VirtualComponent) {
        let comp_id = comp.comp_id;
        let parent_id = comp.parent_id;
        if comp_id >= self.next_id {
            self.next_id = comp_id + 1;
        }
        // Update name index and intern table.
        if !comp.name.is_empty() {
            self.name_to_comp.insert(comp.name.clone(), comp_id);
            self.intern_name(&comp.name);
        }
        self.components.insert(comp_id, comp);
        // Register as child of parent (if parent exists and is not self).
        if parent_id != NO_PARENT && parent_id != comp_id {
            if let Some(parent) = self.components.get_mut(&parent_id) {
                if !parent.children.contains(&comp_id) {
                    parent.children.push(comp_id);
                }
            }
        }
    }

    /// Retrieve a component by ID.
    pub fn get(&self, comp_id: u16) -> Option<&VirtualComponent> {
        self.components.get(&comp_id)
    }

    /// Retrieve a mutable component by ID.
    #[allow(dead_code)]
    pub fn get_mut(&mut self, comp_id: u16) -> Option<&mut VirtualComponent> {
        self.components.get_mut(&comp_id)
    }

    /// Total number of components in the tree.
    pub fn len(&self) -> usize {
        self.components.len()
    }

    /// Whether the tree is empty.
    pub fn is_empty(&self) -> bool {
        self.components.is_empty()
    }

    /// All component IDs in the tree (unordered).
    pub fn comp_ids(&self) -> Vec<u16> {
        self.components.keys().copied().collect()
    }

    /// Allocate the next available component ID.
    pub fn next_comp_id(&self) -> u16 {
        self.components.keys().copied().max().unwrap_or(0) + 1
    }

    /// Remove a component and unlink it from its parent's children list.
    /// Returns the removed component, or None if not found.
    pub fn remove(&mut self, comp_id: u16) -> Option<VirtualComponent> {
        let comp = self.components.remove(&comp_id)?;
        // Remove from parent's children list
        if let Some(parent) = self.components.get_mut(&comp.parent_id) {
            parent.children.retain(|&id| id != comp_id);
        }
        // Remove from name index (only if this comp still owns the name mapping).
        if let Some(&mapped_id) = self.name_to_comp.get(&comp.name) {
            if mapped_id == comp_id {
                self.name_to_comp.remove(&comp.name);
            }
        }
        // The id can be given to a new component before the next pass.
        self.fed_bridges.retain(|(fed, _)| *fed != comp_id);
        self.fed_links.retain(|(_, to, _)| *to != comp_id);
        self.slot_settle.retain(|(id, _), _| *id != comp_id);
        self.tainted_slots.retain(|(id, _), _| *id != comp_id);
        self.frozen_comps.remove(&comp_id);
        self.nonfinite_comps.remove(&comp_id);
        self.component_state.remove(&comp_id);
        Some(comp)
    }

    /// A component and everything below it, the component first. Empty if
    /// it does not exist.
    ///
    /// Only `parent_id` decides what is below: a `children` list can name
    /// a component that belongs elsewhere (a saved file from before reorder
    /// was checked), and following it would take that component along.
    /// System components are never a descendant. Each id is visited once,
    /// so a loop in the data ends.
    pub fn subtree_ids(&self, comp_id: u16) -> Vec<u16> {
        if !self.components.contains_key(&comp_id) {
            return Vec::new();
        }
        let mut by_parent: HashMap<u16, Vec<u16>> = HashMap::new();
        for comp in self.components.values() {
            if comp.parent_id != NO_PARENT && comp.parent_id != comp.comp_id {
                by_parent
                    .entry(comp.parent_id)
                    .or_default()
                    .push(comp.comp_id);
            }
        }
        let mut seen: HashSet<u16> = HashSet::from([comp_id]);
        let mut order = vec![comp_id];
        let mut next = 0;
        while let Some(&id) = order.get(next) {
            next += 1;
            for &child in by_parent.get(&id).map(Vec::as_slice).unwrap_or_default() {
                if child >= FIRST_USER_COMP_ID && seen.insert(child) {
                    order.push(child);
                }
            }
        }
        order
    }

    /// Remove a component together with everything below it. The links of
    /// every removed component go from the other end too, and the removed
    /// ids leave the user-added set. Returns the removed ids (the component
    /// first), or `None` if it does not exist.
    ///
    /// A child left behind would keep running and keep being saved while
    /// pointing at a parent that is gone (R-61).
    pub fn remove_subtree(&mut self, comp_id: u16) -> Option<Vec<u16>> {
        let ids = self.subtree_ids(comp_id);
        let top_parent = self.components.get(&comp_id)?.parent_id;
        let gone: HashSet<u16> = ids.iter().copied().collect();

        // One pass over what goes, then one `retain` per surviving peer:
        // the work grows with the size of the subtree, not with its square.
        let mut peers: HashSet<u16> = HashSet::new();
        for id in &ids {
            if let Some(comp) = self.components.remove(id) {
                for l in &comp.links {
                    for end in [l.from_comp, l.to_comp] {
                        if !gone.contains(&end) {
                            peers.insert(end);
                        }
                    }
                }
                if self.name_to_comp.get(&comp.name) == Some(id) {
                    self.name_to_comp.remove(&comp.name);
                }
            }
            self.user_added_ids.remove(id);
            self.component_state.remove(id);
            self.held_bridges.retain(|(held, _)| held != id);
            // The id can be given to a new component before the next pass.
            self.fed_bridges.retain(|(fed, _)| fed != id);
            self.fed_links.retain(|(_, to, _)| to != id);
            self.slot_settle.retain(|(held, _), _| held != id);
            self.tainted_slots.retain(|(held, _), _| held != id);
            self.frozen_comps.remove(id);
            self.nonfinite_comps.remove(id);
        }
        for peer in peers {
            if let Some(comp) = self.components.get_mut(&peer) {
                comp.links
                    .retain(|l| !gone.contains(&l.from_comp) && !gone.contains(&l.to_comp));
            }
        }
        if let Some(parent) = self.components.get_mut(&top_parent) {
            parent.children.retain(|id| !gone.contains(id));
        }
        Some(ids)
    }

    /// Whether `slot` can be a slot of `comp`. A type the manifest knows
    /// has exactly its manifest slots. A type it does not know starts with
    /// `meta` only and gets its slots as they are written, so any index is
    /// possible there and none is refused.
    fn slot_can_exist(&self, comp: &VirtualComponent, slot: u8) -> bool {
        usize::from(slot) < comp.slots.len()
            || self
                .manifest_db
                .get_slots(comp.kit_id, comp.type_id)
                .is_none()
    }

    /// Count what should not be in the tree: components whose parent is
    /// missing, and links with a missing end or a slot its type does not
    /// have. A link is stored on both ends and counted once.
    pub fn integrity_report(&self) -> IntegrityReport {
        let orphans = self
            .components
            .values()
            .filter(|c| {
                c.parent_id != NO_PARENT
                    && c.parent_id != c.comp_id
                    && !self.components.contains_key(&c.parent_id)
            })
            .count();
        let end_ok = |id: u16, slot: u8| {
            self.components
                .get(&id)
                .is_some_and(|c| self.slot_can_exist(c, slot))
        };
        let mut bad: HashSet<(u16, u8, u16, u8)> = HashSet::new();
        for comp in self.components.values() {
            for l in &comp.links {
                let ok = end_ok(l.from_comp, l.from_slot) && end_ok(l.to_comp, l.to_slot);
                if !ok {
                    bad.insert((l.from_comp, l.from_slot, l.to_comp, l.to_slot));
                }
            }
        }
        IntegrityReport {
            orphans,
            bad_links: bad.len(),
        }
    }

    /// Names some component in the tree still carries.
    fn live_names(&self) -> HashSet<&str> {
        self.components
            .values()
            .map(|c| c.name.as_str())
            .filter(|n| !n.is_empty())
            .collect()
    }

    /// Intern a component name. Renames and removals leave old names in the
    /// table, so a full table first drops names no component carries (R-47);
    /// only a table full of names in use refuses the new one.
    fn intern_name(&self, name: &str) {
        if self.name_table.intern(name).is_valid() {
            return;
        }
        let live = self.live_names();
        self.name_table.retain(|n| live.contains(n));
        if !self.name_table.intern(name).is_valid() {
            self.name_table.warn_full_once();
        }
    }

    /// Rename a component. Returns true if found and renamed.
    ///
    /// Updates the name-to-comp reverse index and interns the new name.
    pub fn rename(&mut self, comp_id: u16, new_name: String) -> bool {
        if let Some(comp) = self.components.get_mut(&comp_id) {
            // Remove old name from index (only if this comp owns it).
            if let Some(&mapped_id) = self.name_to_comp.get(&comp.name) {
                if mapped_id == comp_id {
                    self.name_to_comp.remove(&comp.name);
                }
            }
            comp.name = new_name.clone();
            // Index and intern the new name.
            if !new_name.is_empty() {
                self.name_to_comp.insert(new_name.clone(), comp_id);
                self.intern_name(&new_name);
            }
            true
        } else {
            false
        }
    }

    /// Look up a component ID by name in O(1) via the reverse index.
    ///
    /// Where two components carry one name, the one named last. The
    /// channel bridge does not go by this index (S-169).
    pub fn lookup_by_name(&self, name: &str) -> Option<u16> {
        self.name_to_comp.get(name).copied()
    }

    /// Check if adding a link from `from_comp` to `to_comp` would create a cycle.
    /// Uses DFS from `to_comp` following existing links to see if we can reach `from_comp`.
    /// Self-loops (from_comp == to_comp) are allowed — the editor uses these.
    pub(crate) fn would_create_cycle(&self, from_comp: u16, to_comp: u16) -> bool {
        // Self-loops are allowed (editor uses them for internal wiring).
        if from_comp == to_comp {
            return false;
        }
        // DFS from to_comp: follow outgoing links (where to_comp is the source)
        // to see if we ever reach from_comp.
        let mut stack = vec![to_comp];
        let mut visited = std::collections::HashSet::new();
        let mut depth = 0u32;
        const MAX_DEPTH: u32 = 100;
        while let Some(current) = stack.pop() {
            if current == from_comp {
                return true;
            }
            if depth >= MAX_DEPTH {
                // Bail out on pathologically deep graphs — treat as cycle.
                return true;
            }
            if !visited.insert(current) {
                continue;
            }
            depth += 1;
            // Follow all outgoing links from `current` (where current is from_comp of the link).
            if let Some(comp) = self.components.get(&current) {
                for link in &comp.links {
                    if link.from_comp == current && !visited.contains(&link.to_comp) {
                        stack.push(link.to_comp);
                    }
                }
            }
        }
        false
    }

    /// Add a link to the tree. Returns true if the link was added (not a duplicate).
    pub fn add_link(&mut self, from_comp: u16, from_slot: u8, to_comp: u16, to_slot: u8) -> bool {
        self.try_add_link(from_comp, from_slot, to_comp, to_slot)
            .is_ok()
    }

    /// Add a link, or say why not. Both components must exist, and a slot
    /// index must be one the component's type has (see `slot_can_exist`); a
    /// link to nothing would stay in the tree and in the saved file without
    /// ever carrying a value.
    pub fn try_add_link(
        &mut self,
        from_comp: u16,
        from_slot: u8,
        to_comp: u16,
        to_slot: u8,
    ) -> Result<(), LinkError> {
        let link = Link {
            from_comp,
            from_slot,
            to_comp,
            to_slot,
        };
        let (Some(from), Some(to)) = (
            self.components.get(&from_comp),
            self.components.get(&to_comp),
        ) else {
            return Err(LinkError::NotFound);
        };
        if !self.slot_can_exist(from, from_slot) || !self.slot_can_exist(to, to_slot) {
            return Err(LinkError::BadSlot);
        }
        // The link is stored on BOTH components so the editor can render
        // wires from both the source and target sides.
        if to.links.contains(&link) {
            return Err(LinkError::Duplicate);
        }
        // Reject if the link would create a cycle in the dataflow graph.
        if self.would_create_cycle(from_comp, to_comp) {
            tracing::warn!(
                from_comp,
                to_comp,
                "SOX: link rejected — would create cycle"
            );
            return Err(LinkError::Cycle);
        }

        // DDC semantics: a single input slot has at most one incoming link.
        // If the editor wires a new source onto a target slot that already
        // has an incoming link from a different source, replace the old
        // link rather than letting both linger and have execute_links
        // pick a winner by insertion order. The editor's drag-drop UX
        // expects the latest wire to be authoritative.
        let preexisting: Option<(u16, u8)> = self.components.get(&to_comp).and_then(|c| {
            c.links
                .iter()
                .find(|l| l.to_comp == to_comp && l.to_slot == to_slot)
                .map(|l| (l.from_comp, l.from_slot))
        });
        if let Some((old_from_comp, old_from_slot)) = preexisting {
            tracing::info!(
                old_from = old_from_comp,
                old_slot = old_from_slot,
                new_from = from_comp,
                new_slot = from_slot,
                to_comp,
                to_slot,
                "SOX: replacing pre-existing incoming link on target slot"
            );
            self.remove_link(old_from_comp, old_from_slot, to_comp, to_slot);
        }

        // Drawn now, between the components as they are now.
        self.unverified_links.remove(&link);
        if let Some(comp) = self.components.get_mut(&to_comp) {
            comp.links.push(link.clone());
        }
        if from_comp != to_comp {
            if let Some(comp) = self.components.get_mut(&from_comp) {
                if !comp.links.contains(&link) {
                    comp.links.push(link);
                }
            }
        }
        Ok(())
    }

    /// Remove a link from the tree. Returns true if the link was found and removed.
    pub fn remove_link(
        &mut self,
        from_comp: u16,
        from_slot: u8,
        to_comp: u16,
        to_slot: u8,
    ) -> bool {
        let link = Link {
            from_comp,
            from_slot,
            to_comp,
            to_slot,
        };
        self.unverified_links.remove(&link);
        let mut removed = false;
        // Remove from both components
        if let Some(comp) = self.components.get_mut(&to_comp) {
            let before = comp.links.len();
            comp.links.retain(|l| l != &link);
            if comp.links.len() < before {
                removed = true;
            }
        }
        if from_comp != to_comp {
            if let Some(comp) = self.components.get_mut(&from_comp) {
                // A link can live on its source alone: one saved into a
                // channel, loaded from a file that could not vouch for it.
                let before = comp.links.len();
                comp.links.retain(|l| l != &link);
                if comp.links.len() < before {
                    removed = true;
                }
            }
        }
        removed
    }

    /// Get all links where comp_id is involved (as source or destination).
    ///
    /// Since `add_link` stores each link on both the source and target components,
    /// the comp's own `.links` list already contains all relevant links.
    pub fn get_links(&self, comp_id: u16) -> Vec<&Link> {
        if let Some(comp) = self.components.get(&comp_id) {
            comp.links.iter().collect()
        } else {
            Vec::new()
        }
    }

    /// Reorder a parent's children to match the given order.
    /// Returns true if the parent exists and the reorder succeeded.
    /// All child IDs in the new order must be current children of the parent.
    pub fn reorder_children(&mut self, parent_id: u16, child_ids: &[u16]) -> bool {
        if let Some(parent) = self.components.get_mut(&parent_id) {
            // Validate: new order must contain exactly the same children
            let mut existing: Vec<u16> = parent.children.clone();
            let mut proposed: Vec<u16> = child_ids.to_vec();
            existing.sort();
            proposed.sort();
            if existing != proposed {
                return false;
            }
            parent.children = child_ids.to_vec();
            true
        } else {
            false
        }
    }

    /// Build a virtual component tree from engine channel data.
    ///
    /// Creates the standard Sedona tree structure with service nodes
    /// and maps each channel to a `control::NumericPoint` component.
    /// Optionally accepts a pre-loaded manifest database.
    pub fn from_channels(channels: &[ChannelInfo]) -> Self {
        Self::from_channels_with_manifest(channels, Arc::new(ManifestDb::new()))
    }

    /// Replace a component's slots with the slot list its type has in the
    /// kit manifest, keeping the value of every slot it already had (by
    /// name). Nothing changes when the manifest does not know the type.
    fn adopt_manifest_slots(&mut self, comp_id: u16) {
        let Some(comp) = self.components.get(&comp_id) else {
            return;
        };
        let Some(manifest_slots) = self.manifest_db.get_slots(comp.kit_id, comp.type_id) else {
            return;
        };
        let mut slots = ManifestDb::slots_to_virtual(manifest_slots);
        for known in &comp.slots {
            if let Some(slot) = slots.iter_mut().find(|s| s.name == known.name) {
                slot.value = known.value.clone();
            }
        }
        if let Some(comp) = self.components.get_mut(&comp_id) {
            comp.slots = slots;
        }
    }

    /// Build a virtual component tree with a manifest database.
    pub fn from_channels_with_manifest(
        channels: &[ChannelInfo],
        manifest_db: Arc<ManifestDb>,
    ) -> Self {
        let mut tree = Self::new_with_manifest(manifest_db);

        // Root: App (compId=0)
        tree.add(VirtualComponent {
            comp_id: 0,
            parent_id: NO_PARENT,
            name: "app".into(),
            type_name: "sys::App".into(),
            kit_id: 0,   // sys
            type_id: 10, // App
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "appName".into(),
                // Text is a Buf on the wire. It was declared a float and written
                // as text all the same; the encoder now goes by the type (S-131).
                type_id: SoxValueType::Buf as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Str("sandstar".into()),
            }],
            links: Vec::new(),
        });

        // Service folder (compId=1)
        tree.add(VirtualComponent {
            comp_id: 1,
            parent_id: 0,
            name: "service".into(),
            type_name: "sys::Folder".into(),
            kit_id: 0,   // sys
            type_id: 11, // Folder
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // SOX service (compId=2)
        tree.add(VirtualComponent {
            comp_id: 2,
            parent_id: 1,
            name: "sox".into(),
            type_name: "sox::SoxService".into(),
            kit_id: 12, // sox
            type_id: 1, // SoxService
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "port".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1876),
            }],
            links: Vec::new(),
        });

        // Users service (compId=3)
        tree.add(VirtualComponent {
            comp_id: 3,
            parent_id: 1,
            name: "users".into(),
            type_name: "sys::UserService".into(),
            kit_id: 0,   // sys
            type_id: 16, // UserService
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // Platform service (compId=4)
        tree.add(VirtualComponent {
            comp_id: 4,
            parent_id: 1,
            name: "plat".into(),
            type_name: "sys::PlatformService".into(),
            kit_id: 0,   // sys
            type_id: 13, // PlatformService
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "platformId".into(),
                type_id: SoxValueType::Buf as u8, // text (S-131)
                flags: SLOT_FLAG_PROPERTY,
                value: SlotValue::Str("sandstar-rust".into()),
            }],
            links: Vec::new(),
        });

        // IO folder (compId=5)
        tree.add(VirtualComponent {
            comp_id: 5,
            parent_id: 0,
            name: "io".into(),
            type_name: "sys::Folder".into(),
            kit_id: 0,   // sys
            type_id: 11, // Folder
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // Control folder (compId=6)
        tree.add(VirtualComponent {
            comp_id: 6,
            parent_id: 0,
            name: "control".into(),
            type_name: "sys::Folder".into(),
            kit_id: 0,   // sys
            type_id: 11, // Folder
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // The system components above name only the slots this server has
        // a value for. A client decodes a component's values in the order of
        // the kit manifest, so each one takes the manifest's full slot list
        // and keeps the values set above (R-83).
        for comp_id in 0..=6 {
            tree.adopt_manifest_slots(comp_id);
        }

        // Map each channel to a component under io (compId = 100 + index).
        // The list is put in channel id order first: the engine's order is
        // that of a hash map and differs from one process to the next, and
        // links are saved by component id (R-66).
        let mut ordered: Vec<&ChannelInfo> = channels.iter().collect();
        ordered.sort_by_key(|ch| ch.id);
        ordered.dedup_by_key(|ch| ch.id);
        // Auto-layout: grid of 6 columns, spaced 30 units apart
        for (i, ch) in ordered.iter().copied().enumerate() {
            let comp_id = CHANNEL_COMP_BASE + i as u16;
            tree.channel_comp_by_id.insert(ch.id, comp_id);
            let col = (i % 6) as u8;
            let row = (i / 6) as u8;
            let x = 2 + col * 30; // grid x position
            let y = 2 + row * 12; // grid y position
            tree.add(VirtualComponent {
                comp_id,
                parent_id: 5, // io folder
                name: format!("ch_{}", ch.id),
                type_name: channel_type_name(&ch.direction),
                kit_id: 1,  // EacIo kit (index 1 in DEFAULT_KITS)
                type_id: 0, // AnalogInput
                children: Vec::new(),
                slots: channel_slots_with_pos(ch, x, y),
                links: Vec::new(),
            });
        }

        // Record the upper bound of channel comp_ids
        tree.channel_comp_end = CHANNEL_COMP_BASE + ordered.len() as u16;

        // Record which channel IDs are outputs so the bridge can detect them at runtime.
        tree.output_channel_ids = output_channel_ids_of(channels);

        tree
    }

    /// Check if a comp_id is a channel-mapped component with a valid manifest schema.
    /// Channel id → the component that stands for it in this tree.
    pub fn channel_comps(&self) -> &HashMap<u32, u16> {
        &self.channel_comp_by_id
    }

    /// The user wrote this slot (editor, SOX write or action). A slot that
    /// kept a value from an input with no reading stops waiting, also when
    /// the value written is the one it held: a value set by hand is meant.
    /// A slot that is still linked is not released, its link will write it
    /// again; a channel component's slots are the engine's.
    pub fn note_user_write(&mut self, comp_id: u16, slot: u8) {
        if self.is_channel_comp(comp_id) {
            return;
        }
        // As in `execute_links`: a link whose source is gone feeds nothing.
        let linked = self.components.get(&comp_id).is_some_and(|comp| {
            comp.links.iter().any(|link| {
                link.to_comp == comp_id
                    && link.to_slot == slot
                    && self.components.contains_key(&link.from_comp)
            })
        });
        if linked {
            return;
        }
        let key = (comp_id, slot);
        let kept = self.tainted_slots.remove(&key).is_some();
        let waiting = self.slot_settle.remove(&key).is_some();
        if kept || waiting {
            tracing::info!(
                comp_id,
                slot,
                "SOX: slot written by the user; it no longer keeps a value from an unfed input"
            );
        }
    }

    /// Marks the slot as keeping its present value from an unfed input,
    /// for tests of the write paths in other modules.
    #[cfg(test)]
    pub(crate) fn keep_slot_for_test(&mut self, comp_id: u16, slot: u8) {
        let value = self.components[&comp_id].slots[slot as usize].value.clone();
        self.tainted_slots.insert((comp_id, slot), value);
        self.slot_settle.insert((comp_id, slot), self.settle_budget);
    }

    /// Moves the clock the timed components see forward, for tests. The
    /// first call takes the clock off the system's.
    #[cfg(test)]
    pub(crate) fn advance_clock_for_test(&mut self, by: std::time::Duration) {
        let now = self.clock_override.unwrap_or_else(std::time::Instant::now);
        self.clock_override = Some(now + by);
    }

    /// Whether the slot keeps a value from an input that had no reading.
    #[cfg(test)]
    pub(crate) fn keeps_unfed_value(&self, comp_id: u16, slot: u8) -> bool {
        self.tainted_slots.contains_key(&(comp_id, slot))
    }

    pub fn is_channel_comp(&self, comp_id: u16) -> bool {
        comp_id >= CHANNEL_COMP_BASE && comp_id < self.channel_comp_end
    }

    /// Whether a delete request for `comp_id` has to be refused, and why.
    /// Every delete path asks here before [`Self::remove_subtree`].
    ///
    /// A channel component is built from the engine's channel list and comes
    /// back at the next start, but the links that went with it do not: they
    /// are removed from the other end and the tree is saved without them.
    /// So a channel component is not deleted, alone or as part of a subtree
    /// (R-18). The range is the one of the start that built the tree: the
    /// component of a channel that a reload removed stays in it, and is
    /// refused too, until the next start. A component that does not exist
    /// is not refused here; the caller reports it as not found.
    pub fn delete_refusal(&self, comp_id: u16) -> Option<DeleteRefusal> {
        if comp_id < FIRST_USER_COMP_ID {
            return Some(DeleteRefusal::System);
        }
        if !self.components.contains_key(&comp_id) {
            return None;
        }
        if self.is_channel_comp(comp_id) {
            return Some(DeleteRefusal::Channel);
        }
        self.subtree_ids(comp_id)
            .iter()
            .any(|id| self.is_channel_comp(*id))
            .then_some(DeleteRefusal::HoldsChannel)
    }

    /// Whether a rename request for `comp_id` has to be refused, and why.
    /// Every rename path asks here before [`Self::rename`].
    ///
    /// A save holds the user's components only. A system component and a
    /// channel component are built again at every start under the name the
    /// start gives them, so a new name would be answered as done and be
    /// gone after the next start. A channel component named like an output
    /// bridge (`ch<N>`) took the bridge's place in the name index, which
    /// was where the engine's value found the bridge (R-18).
    /// A component that does not exist is not refused here, a system id
    /// apart; the caller reports it as not found.
    ///
    /// A user component whose new name is a bridge name (`ch<N>`, `ch_<N>`)
    /// of an output channel that another user component is the bridge to
    /// is refused as well: an output has one bridge (S-169).
    pub fn rename_refusal(&self, comp_id: u16, new_name: &str) -> Option<RenameRefusal> {
        if comp_id < FIRST_USER_COMP_ID {
            return Some(RenameRefusal::System);
        }
        if !self.components.contains_key(&comp_id) {
            return None;
        }
        if self.is_channel_comp(comp_id) {
            return Some(RenameRefusal::Channel);
        }
        let comp = self.components.get(&comp_id)?;
        // A component that cannot be an output bridge, or that is one to
        // this channel already (its other name, or the same name sent
        // again), makes no new bridge.
        (self.user_added_ids.contains(&comp_id)
            && can_be_output_bridge(comp)
            && bridge_channel_of_name(&comp.name) != bridge_channel_of_name(new_name)
            && self.output_bridge_taken(new_name, Some(comp_id)))
        .then_some(RenameRefusal::OutputBridgeTaken)
    }

    /// Whether `name` is a bridge name of an output channel that a user
    /// component other than `except` is already the bridge to.
    fn output_bridge_taken(&self, name: &str, except: Option<u16>) -> bool {
        bridge_channel_of_name(name).is_some_and(|channel| {
            self.output_channel_ids.contains(&channel)
                && self.output_bridge_of_channel(channel, except).is_some()
        })
    }

    /// The user component that is the bridge to the output `channel`: of
    /// several, the one with the lowest id, which is the one that writes
    /// (S-169). `except` is left out of the search.
    fn output_bridge_of_channel(&self, channel: i32, except: Option<u16>) -> Option<u16> {
        self.user_added_ids
            .iter()
            .filter(|id| Some(**id) != except)
            .filter_map(|id| self.components.get(id))
            .filter(|comp| {
                matches!(
                    self.channel_bridge_of(comp),
                    Some(ChannelBridge::Out { channel: to, .. }) if to == channel
                )
            })
            .map(|comp| comp.comp_id)
            .min()
    }

    /// Whether a request to add a component below `parent_id` has to be
    /// refused, and why. Every add path asks here.
    ///
    /// A channel component is a leaf the start builds from the engine's
    /// channel list: what hangs below it moves with the channel's id at a
    /// later start and goes to the control folder when the channel is gone
    /// (R-18). A file that already holds such a component is still loaded
    /// that way. A parent that does not exist is the caller's "not found".
    ///
    /// A component whose name would make it a second bridge to an output
    /// channel is refused whatever its parent is (S-169).
    pub fn add_refusal(&self, parent_id: u16, name: &str) -> Option<AddRefusal> {
        if self.components.contains_key(&parent_id) && self.is_channel_comp(parent_id) {
            return Some(AddRefusal::ChannelParent);
        }
        self.output_bridge_taken(name, None)
            .then_some(AddRefusal::OutputBridgeTaken)
    }

    /// Check if a comp_id was added by the editor (user-added, not from channel config).
    pub fn is_user_added(&self, comp_id: u16) -> bool {
        self.user_added_ids.contains(&comp_id)
    }

    /// Mark a component as user-added (persisted across restarts).
    pub fn mark_user_added(&mut self, comp_id: u16) {
        self.user_added_ids.insert(comp_id);
        self.dirty = true;
    }

    /// Mark the tree as dirty (needs saving).
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Check and clear the dirty flag. Returns true if the tree had unsaved changes.
    pub fn take_dirty(&mut self) -> bool {
        let was_dirty = self.dirty;
        self.dirty = false;
        was_dirty
    }

    /// Set the file path for persistence.
    pub fn set_persist_path(&mut self, path: String) {
        self.persist_path = Some(path);
    }

    /// Resolve the persistence file path.
    ///
    /// Priority: environment variable > explicit path > default Linux path > current dir fallback.
    pub fn resolve_persist_path(&self) -> String {
        persist_path_for(self.persist_path.as_deref())
    }

    /// Save user-added components to disk as JSON, on the calling thread.
    ///
    /// For tests and for a caller that is not on the runtime thread. On the
    /// runtime thread, take a [`save_snapshot`](Self::save_snapshot) under
    /// the lock and hand it to [`write_snapshot`] once the lock is let go.
    pub fn save_user_components(&self) -> Result<(), String> {
        self.save_snapshot().write().map(|_| ())
    }

    /// What a save would write now: the user's components, and what is kept
    /// with them, as they are at this moment.
    ///
    /// Only components tracked in `user_added_ids` are taken; channel-mapped
    /// and system components are not. Nothing is written here. The caller
    /// holds the tree's lock, which is what puts the snapshots of a tree in
    /// order; the file is written from the snapshot after the lock is let
    /// go ([`SaveSnapshot::write`], S-132).
    pub fn save_snapshot(&self) -> SaveSnapshot {
        // In id order: the set has no order of its own, and a file whose
        // order changed on every save could not be compared with its last
        // copy (S-126).
        let mut user_ids: Vec<u16> = self.user_added_ids.iter().copied().collect();
        user_ids.sort_unstable();
        let user_comps: Vec<&VirtualComponent> = user_ids
            .iter()
            .filter_map(|id| self.components.get(id))
            .collect();

        // Also collect all links that involve user-added components
        // (already stored on the components themselves, so they serialize with the comp)

        // Serialize the name table for fast restore on startup. Only names a
        // component still carries are written: the table keeps every name
        // ever used (renames add, nothing removes), and persisting all of it
        // carried a full table across restarts (R-47).
        let live_names = self.live_names();
        let name_entries: Vec<String> = self
            .name_table
            .all_names()
            .into_iter()
            .map(|(_, name)| name)
            .filter(|name| live_names.contains(name.as_str()))
            .collect();

        let mut channel_comps: Vec<SavedChannelComp> = self
            .channel_comp_by_id
            .iter()
            .map(|(channel, comp_id)| SavedChannelComp {
                comp_id: *comp_id,
                channel: *channel,
            })
            .collect();
        channel_comps.sort_by_key(|c| c.comp_id);
        // Only what a saved component still carries.
        let mut unverified_links: Vec<Link> = self
            .unverified_links
            .iter()
            .filter(|link| user_comps.iter().any(|c| c.links.contains(link)))
            .cloned()
            .collect();
        unverified_links.sort_by_key(|l| (l.from_comp, l.from_slot, l.to_comp, l.to_slot));

        let data = PersistData {
            components: user_comps.into_iter().cloned().collect(),
            user_added_ids: user_ids,
            next_comp_id: self.next_id,
            name_table: name_entries,
            channel_comps: Some(channel_comps),
            unverified_links,
            // Only those whose component ends are still there.
            parked_links: self
                .parked_links
                .iter()
                .filter(|p| {
                    (p.from_channel.is_some() || self.components.contains_key(&p.from_comp))
                        && (p.to_channel.is_some() || self.components.contains_key(&p.to_comp))
                })
                .cloned()
                .collect(),
        };

        SaveSnapshot {
            data,
            path: self.persist_path.clone(),
            seq: self
                .save_gate
                .next
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1,
            gate: self.save_gate.clone(),
        }
    }

    /// Whether the saves of this tree are off for the rest of the run: the
    /// saved file could not be read at load and could not be kept beside
    /// itself, so it is left as it is (R-86). A save then fails with
    /// [`SAVES_OFF`].
    pub fn saves_off(&self) -> bool {
        self.save_gate
            .closed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Keep a saved file that could not be read as `<path>.unreadable`, so
    /// that it can be repaired: the tree starts without the user's
    /// components, and the next save would write the file anew.
    ///
    /// A file whose bytes could not be read is moved (a copy would have to
    /// read it); one that was read and not understood is copied (S-129). An
    /// earlier kept file is not replaced. When the file cannot be kept, the
    /// saves of this tree are turned off instead (R-86).
    fn keep_unreadable(&self, path: &str, by_move: bool) {
        let kept = format!("{path}.unreadable");
        // An earlier copy that cannot be looked at counts as being there.
        let result = if Path::new(&kept).try_exists().unwrap_or(true) {
            Err("an earlier unreadable file is already kept there".to_string())
        } else if by_move {
            std::fs::rename(path, &kept).map_err(|e| e.to_string())
        } else {
            // The copy is on the disk before it counts as kept: the next
            // save writes over the file it was made from.
            std::fs::copy(path, &kept)
                .and_then(|_| super::durable::sync_file(Path::new(&kept)))
                .map_err(|e| {
                    // It was not there before this call: a part of a copy
                    // must not pass for the kept file.
                    let _ = std::fs::remove_file(&kept);
                    e.to_string()
                })
        };
        if result.is_ok() {
            super::durable::sync_dir_of(Path::new(&kept));
        }
        match result {
            Ok(()) if by_move => tracing::error!(
                path,
                kept,
                "SOX: saved components cannot be read; the file is kept under another name"
            ),
            Ok(()) => tracing::error!(
                path,
                kept,
                "SOX: saved components cannot be read; a copy is kept"
            ),
            Err(why) => {
                self.save_gate
                    .closed
                    .store(true, std::sync::atomic::Ordering::Release);
                tracing::error!(
                    path,
                    kept,
                    why,
                    "SOX: saved components cannot be read and could not be kept; the user's components are not saved in this run, so that the file stays as it is"
                );
            }
        }
    }

    /// Load user-added components from disk.
    ///
    /// Restores components, user_added_ids, and next_comp_id counter.
    /// If the file doesn't exist, this is a no-op (fresh start). A file
    /// that is there and cannot be read or understood is kept
    /// ([`keep_unreadable`](Self::keep_unreadable)) and is an error.
    ///
    /// The saved ids are first fitted to the channels of this start
    /// (`reconcile_loaded`); what that changed is in `last_load`.
    pub fn load_user_components(&mut self) -> Result<usize, String> {
        let path = self.resolve_persist_path();
        // Said at every start: once a file was moved aside, the start after
        // it finds no file and would otherwise run without the user's
        // components and without a word.
        let kept = format!("{path}.unreadable");
        if Path::new(&kept).try_exists().unwrap_or(true) {
            tracing::warn!(
                kept,
                "SOX: a saved component file that could not be read is kept from an earlier start; the components it held are not loaded"
            );
        }

        // Read without asking first whether the file is there: a file that
        // cannot be looked at is not a fresh start (R-86).
        let json = match std::fs::read_to_string(&path) {
            Ok(json) => json,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::debug!(path, "SOX: no persistence file found, starting fresh");
                return Ok(0);
            }
            Err(e) => {
                self.keep_unreadable(&path, true);
                return Err(format!("read error ({path}): {e}"));
            }
        };

        let mut data: PersistData = match serde_json::from_str(&json) {
            Ok(data) => data,
            Err(e) => {
                self.keep_unreadable(&path, false);
                return Err(format!("deserialize error ({path}): {e}"));
            }
        };
        // A file from before S-129 can hold `Null` in a float slot (from
        // `setNull`); it is that type's null now.
        for slot in data.components.iter_mut().flat_map(|c| c.slots.iter_mut()) {
            let is_real = slot.type_id == SoxValueType::Float as u8
                || slot.type_id == SoxValueType::Double as u8;
            if is_real && slot.value == SlotValue::Null {
                if let Some(null) = null_for_type(slot.type_id) {
                    slot.value = null;
                }
            }
        }

        let records_channels = data.channel_comps.is_some();
        let Reconciled {
            mut outcome,
            unverified,
            parked,
            returning,
        } = self.reconcile_loaded(&mut data);
        let count = data.components.len();
        let loaded_ids: Vec<u16> = data.components.iter().map(|c| c.comp_id).collect();

        // Restore interned name table entries (from persistence). A full
        // table is fine here: component names below go through intern_name,
        // which drops whatever the file listed but nothing uses.
        for name in &data.name_table {
            self.name_table.intern(name);
        }

        // Restore user_added_ids
        for &id in &data.user_added_ids {
            self.user_added_ids.insert(id);
        }

        // Restore components into the tree
        for comp in data.components {
            let comp_id = comp.comp_id;
            let parent_id = comp.parent_id;
            // Update name index and intern table.
            if !comp.name.is_empty() {
                self.name_to_comp.insert(comp.name.clone(), comp_id);
                self.intern_name(&comp.name);
            }
            // Insert the component
            self.components.insert(comp_id, comp);
            // Register as child of parent
            if parent_id != NO_PARENT && parent_id != comp_id {
                if let Some(parent) = self.components.get_mut(&parent_id) {
                    if !parent.children.contains(&comp_id) {
                        parent.children.push(comp_id);
                    }
                }
            }
        }

        // Restore next_comp_id (ensure it's at least as high as loaded value)
        if data.next_comp_id > self.next_id {
            self.next_id = data.next_comp_id;
        }
        // Also check against max existing comp_id
        if let Some(&max_id) = self.components.keys().max() {
            if max_id >= self.next_id {
                self.next_id = max_id.saturating_add(1);
            }
        }

        // A link is worked from the copy on its target, and channel
        // components are not saved: put the copy back on the channel end,
        // or a saved link into a channel does nothing after a restart.
        // Not for a link the file cannot vouch for.
        let mut to_restore: Vec<(u16, Link)> = Vec::new();
        for id in &loaded_ids {
            let Some(comp) = self.components.get(id) else {
                continue;
            };
            for link in &comp.links {
                if unverified.contains(link) {
                    continue;
                }
                for end in [link.from_comp, link.to_comp] {
                    if self.is_channel_comp(end) {
                        to_restore.push((end, link.clone()));
                    }
                }
            }
        }
        for (channel_comp, link) in to_restore {
            if let Some(comp) = self.components.get_mut(&channel_comp) {
                // One incoming link per slot, as `add_link` keeps it: a
                // file that names two is not given the second.
                let slot_taken = link.to_comp == channel_comp
                    && comp.links.iter().any(|l| {
                        l.to_comp == channel_comp && l.to_slot == link.to_slot && l != &link
                    });
                if !slot_taken && !comp.links.contains(&link) {
                    comp.links.push(link);
                    outcome.links_restored += 1;
                }
            }
        }
        self.unverified_links = unverified;
        outcome.parked_total = parked.len();
        self.parked_links = parked;

        // Links that waited for a channel which is back. What was drawn
        // while one waited stands: a returning link whose target slot has
        // a source by now is dropped, as is one that would close a loop or
        // name a slot that is not there.
        for (link, was_unverified) in returning {
            let slots_exist = match (
                self.components.get(&link.from_comp),
                self.components.get(&link.to_comp),
            ) {
                (Some(from), Some(to)) => {
                    self.slot_can_exist(from, link.from_slot)
                        && self.slot_can_exist(to, link.to_slot)
                }
                _ => false,
            };
            // Any component's copy counts: a link the file cannot vouch
            // for has none on its channel end.
            let slot_taken = self.components.values().any(|comp| {
                comp.links
                    .iter()
                    .any(|l| l.to_comp == link.to_comp && l.to_slot == link.to_slot && l != &link)
            });
            if !slots_exist || slot_taken {
                outcome.links_dropped += 1;
                continue;
            }
            let on_target = self
                .components
                .get(&link.to_comp)
                .is_some_and(|target| target.links.contains(&link));
            if was_unverified && !on_target {
                if self.would_create_cycle(link.from_comp, link.to_comp) {
                    outcome.links_dropped += 1;
                    continue;
                }
                // As it was before it waited: on its user component only.
                let on_user: Vec<u16> = [link.from_comp, link.to_comp]
                    .into_iter()
                    .filter(|end| self.user_added_ids.contains(end))
                    .collect();
                for end in on_user {
                    if let Some(comp) = self.components.get_mut(&end) {
                        if !comp.links.contains(&link) {
                            comp.links.push(link.clone());
                        }
                    }
                }
                self.unverified_links.insert(link);
                outcome.links_unparked += 1;
                continue;
            }
            match self.try_add_link(link.from_comp, link.from_slot, link.to_comp, link.to_slot) {
                Ok(()) | Err(LinkError::Duplicate) => outcome.links_unparked += 1,
                Err(_) => outcome.links_dropped += 1,
            }
        }
        outcome.links_unverified = self.unverified_links.len();

        tracing::info!(
            path,
            count,
            next_id = self.next_id,
            links_restored = outcome.links_restored,
            "SOX: loaded user components from disk"
        );
        if outcome.differs_from_file() {
            // The file is rewritten with the ids of this start at the next
            // save; what it held stays beside it.
            // Without the copy the file is left alone: it is rewritten
            // only when something else changes the tree.
            // The copy before this one is kept too (`.bak.1`): two such
            // starts in a row must not leave only the later file.
            let copy_kept = match keep_copy_of(&path) {
                Ok(()) => true,
                Err(e) => {
                    tracing::warn!(
                        path,
                        error = %e,
                        "SOX: could not keep a copy of the saved components; the file is not rewritten now"
                    );
                    false
                }
            };
            self.dirty |= copy_kept;
            tracing::warn!(
                path,
                moved = ?outcome.moved,
                channel_refs_renumbered = outcome.channel_refs_renumbered,
                links_dropped = outcome.links_dropped,
                links_parked = outcome.links_parked,
                links_unparked = outcome.links_unparked,
                record_entries_ignored = outcome.record_entries_ignored,
                components_dropped = outcome.components_dropped,
                reparented = outcome.reparented,
                copy_kept,
                "SOX: saved components were fitted to the channels of this start"
            );
        }
        if outcome.parked_total > 0 {
            tracing::warn!(
                path,
                links = outcome.parked_total,
                channels = ?outcome.channels_missing,
                "SOX: saved links wait for channels the engine does not have; they are kept in the file and come back with the channel"
            );
        }
        if outcome.links_unverified > 0 {
            tracing::warn!(
                path,
                links = outcome.links_unverified,
                records_channels,
                "SOX: saved links to channel components come from a file that did not record their channels; check them and draw them again"
            );
        }
        self.last_load = outcome;
        // Report only: nothing is dropped from what the file held.
        let report = self.integrity_report();
        if report != IntegrityReport::default() {
            tracing::warn!(
                path,
                orphans = report.orphans,
                bad_links = report.bad_links,
                "SOX: saved components hold orphans or links to nothing"
            );
        }
        Ok(count)
    }

    /// What the last `load_user_components` changed.
    pub fn last_load(&self) -> &LoadReconcile {
        &self.last_load
    }

    /// Fit saved components to the channels of this start, before any of
    /// them is put in the tree (R-66, R-67).
    ///
    /// - A reference to a channel component follows its channel: the file
    ///   records which channel each channel component stood for.
    /// - A user component whose id is a channel component's id now gets a
    ///   free id; every reference to it follows.
    /// - A link whose channel the engine does not have is set aside
    ///   (`ParkedLink`) and comes back when the channel does. A link that
    ///   names an id which was nothing at save time is dropped.
    /// - A file without the channel record cannot vouch for its links to
    ///   channel components; they are returned as unverified and left as
    ///   they are.
    fn reconcile_loaded(&self, data: &mut PersistData) -> Reconciled {
        let mut out = LoadReconcile::default();

        // One component per id. `NO_PARENT` is not an id a component can have.
        let mut ids: HashSet<u16> = HashSet::new();
        let before = data.components.len();
        data.components
            .retain(|c| c.comp_id != NO_PARENT && ids.insert(c.comp_id));
        out.components_dropped = before - data.components.len();

        // The channel record, entry by entry: an id that cannot have been a
        // channel component, or an id or a channel listed twice, would send
        // a link to a channel nobody wired it to.
        let saved_channels: Option<HashMap<u16, u32>> =
            data.channel_comps.as_ref().map(|entries| {
                let mut by_comp: HashMap<u16, u32> = HashMap::new();
                let mut channels: HashSet<u32> = HashSet::new();
                for entry in entries {
                    let believable = entry.comp_id >= CHANNEL_COMP_BASE
                        && entry.comp_id != NO_PARENT
                        && !ids.contains(&entry.comp_id)
                        && !by_comp.contains_key(&entry.comp_id)
                        && channels.insert(entry.channel);
                    if believable {
                        by_comp.insert(entry.comp_id, entry.channel);
                    } else {
                        out.record_entries_ignored += 1;
                    }
                }
                by_comp
            });

        // Ids taken by a channel component now: move the user component to
        // the first id past the channel components that nothing has.
        let mut colliding: Vec<u16> = ids
            .iter()
            .copied()
            .filter(|id| self.is_channel_comp(*id))
            .collect();
        colliding.sort_unstable();
        let mut user_map: HashMap<u16, u16> = HashMap::new();
        let mut unplaced: HashSet<u16> = HashSet::new();
        let mut given: HashSet<u16> = HashSet::new();
        let mut candidate = self.channel_comp_end;
        for old in colliding {
            let mut found = None;
            while candidate < NO_PARENT {
                let id = candidate;
                candidate += 1;
                if !ids.contains(&id) && !self.components.contains_key(&id) && given.insert(id) {
                    found = Some(id);
                    break;
                }
            }
            match found {
                Some(new) => {
                    user_map.insert(old, new);
                    out.moved.push((old, new));
                }
                None => {
                    unplaced.insert(old);
                }
            }
        }
        if !unplaced.is_empty() {
            data.components.retain(|c| !unplaced.contains(&c.comp_id));
            ids.retain(|id| !unplaced.contains(id));
            out.components_dropped += unplaced.len();
        }

        let resolve = |r: u16| -> SavedRef {
            if ids.contains(&r) {
                return match user_map.get(&r) {
                    Some(new) => SavedRef::Now(*new),
                    None => SavedRef::Same(r),
                };
            }
            if unplaced.contains(&r) {
                return SavedRef::Nothing;
            }
            match &saved_channels {
                Some(map) => match map.get(&r) {
                    Some(channel) => match self.channel_comp_by_id.get(channel) {
                        Some(now) if *now == r => SavedRef::Same(r),
                        Some(now) => SavedRef::Now(*now),
                        None => SavedRef::Missing(*channel),
                    },
                    // Nothing when the file was saved; it must not turn
                    // into whatever channel has that id now.
                    None if self.is_channel_comp(r) => SavedRef::Nothing,
                    None => SavedRef::Same(r),
                },
                None if self.is_channel_comp(r) => SavedRef::Unverified(r),
                None => SavedRef::Same(r),
            }
        };

        let mut unverified: HashSet<Link> = HashSet::new();
        let mut parked: HashSet<ParkedLink> = HashSet::new();
        let mut dropped: HashSet<Link> = HashSet::new();
        let mut renumbered: HashSet<(u16, u16)> = HashSet::new();
        let mut newly_parked: HashSet<ParkedLink> = HashSet::new();
        // `None`: the link leaves the component (dropped or set aside).
        let mut fit_link = |link: &Link, was_unverified: bool| -> Option<Link> {
            let mut ends = [link.from_comp, link.to_comp];
            let mut waits_for: [Option<u32>; 2] = [None, None];
            let mut doubtful = was_unverified;
            for (end, waits) in ends.iter_mut().zip(waits_for.iter_mut()) {
                let moved_user = user_map.contains_key(end);
                match resolve(*end) {
                    SavedRef::Same(_) => {}
                    SavedRef::Now(now) => {
                        if !moved_user {
                            renumbered.insert((*end, now));
                        }
                        *end = now;
                    }
                    SavedRef::Unverified(_) => doubtful = true,
                    SavedRef::Missing(channel) => *waits = Some(channel),
                    SavedRef::Nothing => {
                        dropped.insert(link.clone());
                        return None;
                    }
                }
            }
            if waits_for.iter().any(Option::is_some) {
                newly_parked.insert(ParkedLink {
                    from_comp: if waits_for[0].is_some() { 0 } else { ends[0] },
                    from_slot: link.from_slot,
                    to_comp: if waits_for[1].is_some() { 0 } else { ends[1] },
                    to_slot: link.to_slot,
                    from_channel: waits_for[0],
                    to_channel: waits_for[1],
                    unverified: doubtful,
                });
                return None;
            }
            let fitted = Link {
                from_comp: ends[0],
                from_slot: link.from_slot,
                to_comp: ends[1],
                to_slot: link.to_slot,
            };
            if doubtful {
                unverified.insert(fitted.clone());
            }
            Some(fitted)
        };

        let mut reparented = 0usize;
        let mut returning: Vec<(Link, bool)> = Vec::new();
        let carried: HashSet<Link> = data.unverified_links.drain(..).collect();
        for comp in &mut data.components {
            if let Some(new) = user_map.get(&comp.comp_id) {
                comp.comp_id = *new;
            }
            if comp.parent_id != NO_PARENT {
                match resolve(comp.parent_id) {
                    SavedRef::Now(now) => comp.parent_id = now,
                    SavedRef::Same(_) | SavedRef::Unverified(_) => {}
                    // Its parent was a channel component that is gone, or
                    // nothing at all: left where it is it would hang under
                    // whatever has that id now. The control folder takes it.
                    SavedRef::Missing(_) | SavedRef::Nothing => {
                        comp.parent_id = CONTROL_FOLDER_COMP_ID;
                        reparented += 1;
                    }
                }
            }
            comp.children = comp
                .children
                .iter()
                .filter_map(|child| match resolve(*child) {
                    SavedRef::Same(id) | SavedRef::Now(id) | SavedRef::Unverified(id) => Some(id),
                    SavedRef::Missing(_) | SavedRef::Nothing => None,
                })
                .collect();
            let mut links: Vec<Link> = Vec::with_capacity(comp.links.len());
            for link in &comp.links {
                if let Some(fitted) = fit_link(link, carried.contains(link)) {
                    if !links.contains(&fitted) {
                        links.push(fitted);
                    }
                }
            }
            comp.links = links;
        }
        out.links_parked = newly_parked.len();
        parked.extend(newly_parked);

        // Links set aside at an earlier load: back if their channel is.
        for waiting in std::mem::take(&mut data.parked_links) {
            // What a save writes: one end on a channel, the other on a
            // component of the file. Anything else is not a link that was
            // set aside, whether its channel is there or not.
            let one_channel_end = waiting.from_channel.is_some() != waiting.to_channel.is_some();
            let other_end = if waiting.from_channel.is_some() {
                waiting.to_comp
            } else {
                waiting.from_comp
            };
            if !one_channel_end || !ids.contains(&other_end) {
                out.links_dropped += 1;
                continue;
            }
            // `Ok(Some)`: the end is there. `Ok(None)`: its channel is
            // still missing. `Err`: its component is not in the file.
            let end = |comp: u16, channel: Option<u32>| -> Result<Option<u16>, ()> {
                match channel {
                    Some(channel) => Ok(self.channel_comp_by_id.get(&channel).copied()),
                    None if ids.contains(&comp) => {
                        Ok(Some(user_map.get(&comp).copied().unwrap_or(comp)))
                    }
                    None if self.components.contains_key(&comp) && !self.is_channel_comp(comp) => {
                        Ok(Some(comp))
                    }
                    None => Err(()),
                }
            };
            let (Ok(from), Ok(to)) = (
                end(waiting.from_comp, waiting.from_channel),
                end(waiting.to_comp, waiting.to_channel),
            ) else {
                out.links_dropped += 1;
                continue;
            };
            match (from, to) {
                (Some(from_comp), Some(to_comp)) => {
                    // Put back by the caller, once the components are in
                    // the tree, under the rules a drawn link meets.
                    returning.push((
                        Link {
                            from_comp,
                            from_slot: waiting.from_slot,
                            to_comp,
                            to_slot: waiting.to_slot,
                        },
                        waiting.unverified,
                    ));
                }
                _ => {
                    parked.insert(ParkedLink {
                        from_comp: from.filter(|_| waiting.from_channel.is_none()).unwrap_or(0),
                        to_comp: to.filter(|_| waiting.to_channel.is_none()).unwrap_or(0),
                        ..waiting
                    });
                }
            }
        }

        // Only ids of components that are in the file.
        data.user_added_ids = data
            .user_added_ids
            .iter()
            .filter(|id| ids.contains(id))
            .map(|id| user_map.get(id).copied().unwrap_or(*id))
            .collect();

        out.reparented = reparented;
        out.channel_refs_renumbered = renumbered.len();
        out.links_dropped += dropped.len();
        let mut parked: Vec<ParkedLink> = parked.into_iter().collect();
        parked.sort_by_key(|p| {
            (
                p.from_channel,
                p.from_comp,
                p.from_slot,
                p.to_channel,
                p.to_comp,
                p.to_slot,
            )
        });
        let mut missing: Vec<u32> = parked
            .iter()
            .flat_map(|p| [p.from_channel, p.to_channel])
            .flatten()
            .collect();
        missing.sort_unstable();
        missing.dedup();
        out.channels_missing = missing;
        Reconciled {
            outcome: out,
            unverified,
            parked,
            returning,
        }
    }

    /// Update slot values for channel-mapped components from fresh channel data.
    ///
    /// Returns the list of comp_ids that had value changes (for COV events).
    pub fn update_from_channels(&mut self, channels: &[ChannelInfo]) -> Vec<u16> {
        let mut changed = Vec::new();
        // The engine answered: the statuses below are its own again.
        self.channels_stale = false;
        // Track output channel value changes so we can sync them to ConstFloat bridges.
        // (channel, the engine's new `out`, the `out` the tree had).
        let mut output_ch_values: Vec<(i32, SlotValue, Option<SlotValue>)> = Vec::new();

        // Directions can change with a reload; a channel that left the list
        // is no output either.
        self.output_channel_ids = output_channel_ids_of(channels);

        // Logged once per refresh, not once per channel: an engine that
        // answers with an empty list would otherwise write a line for each.
        let (mut new_unmapped, mut back, mut left): (Vec<u32>, Vec<u32>, Vec<u32>) =
            (Vec::new(), Vec::new(), Vec::new());
        let mut seen: HashSet<u32> = HashSet::with_capacity(channels.len());
        for ch in channels {
            seen.insert(ch.id);
            // By channel id, never by place in the list (R-66).
            let Some(&comp_id) = self.channel_comp_by_id.get(&ch.id) else {
                if self.unmapped_channels.insert(ch.id) {
                    new_unmapped.push(ch.id);
                }
                continue;
            };
            if self.missing_channels.remove(&ch.id) {
                back.push(ch.id);
            }
            if let Some(comp) = self.components.get_mut(&comp_id) {
                let mut new_slots = channel_slots(ch);
                // Preserve existing meta value (contains canvas position coordinates)
                if let (Some(existing_meta), Some(new_meta)) =
                    (comp.slots.first(), new_slots.first_mut())
                {
                    if existing_meta.name == "meta" && new_meta.name == "meta" {
                        new_meta.value = existing_meta.value.clone();
                    }
                }
                if slots_differ(&comp.slots, &new_slots) {
                    // If this is an output channel, capture its new "out" value (slot 6)
                    // so we can propagate it to the linked ConstFloat bridge.
                    // Only when the value itself moved: a status change
                    // alone (a stall ending, say) must not take back a
                    // value the bridge is still holding for the channel
                    // (R-69).
                    let out_moved =
                        comp.slots.get(6).map(|s| &s.value) != new_slots.get(6).map(|s| &s.value);
                    if out_moved && self.output_channel_ids.contains(&(ch.id as i32)) {
                        if let Some(out_slot) = new_slots.get(6) {
                            output_ch_values.push((
                                ch.id as i32,
                                out_slot.value.clone(),
                                comp.slots.get(6).map(|s| s.value.clone()),
                            ));
                        }
                    }
                    comp.slots = new_slots;
                    changed.push(comp_id);
                }
            }
        }

        self.unmapped_channels.retain(|id| seen.contains(id));

        // A channel that left the list (removed by a reload) keeps its
        // component, so links to it stay, but the component no longer
        // vouches for a value: it reads `Unknown`, which the bridges and
        // links hold on (R-64), and nothing is written through it.
        let gone: Vec<(u32, u16)> = self
            .channel_comp_by_id
            .iter()
            .filter(|(id, _)| !seen.contains(id))
            .map(|(id, comp_id)| (*id, *comp_id))
            .collect();
        for (channel_id, comp_id) in gone {
            if self.missing_channels.insert(channel_id) {
                left.push(channel_id);
            }
            if let Some(status) = self
                .components
                .get_mut(&comp_id)
                .and_then(|comp| comp.slots.get_mut(7))
            {
                let unknown = SlotValue::Str("Unknown".into());
                if status.value != unknown {
                    status.value = unknown;
                    changed.push(comp_id);
                }
            }
        }

        if !left.is_empty() {
            tracing::warn!(
                count = left.len(),
                channels = %id_sample(&mut left),
                "SOX: channels are no longer in the engine; their components read Unknown and are not written"
            );
        }
        if !back.is_empty() {
            tracing::info!(
                count = back.len(),
                channels = %id_sample(&mut back),
                "SOX: channels are back in the engine"
            );
        }
        if !new_unmapped.is_empty() {
            tracing::info!(
                count = new_unmapped.len(),
                channels = %id_sample(&mut new_unmapped),
                "SOX: channels have no component; they get one at the next start"
            );
        }

        // Sync output channel values → ConstFloat bridges ("chXXXX" components).
        // When the browser writes to an output channel via the engine, the ConstFloat
        // must pick up the new value so Sedona sees it and the bridge stays consistent.
        for (ch_id, value, tree_out) in output_ch_values {
            // The bridge that writes to the channel, whichever of the two
            // bridge names it carries (S-169).
            let cf_id = self.output_bridge_of_channel(ch_id, None);
            if let Some(cf_id) = cf_id {
                if let Some(comp) = self.components.get_mut(&cf_id) {
                    if let Some(out_slot) = comp.slots.get_mut(1) {
                        // slot 1 = "out" for ConstFloat
                        if !same_value(&out_slot.value, &value) {
                            // The bridge held a value that never went to
                            // the channel component (a stall, an unfed
                            // input): the engine's newer value wins, and
                            // the log says what was dropped (R-69).
                            if tree_out.as_ref() != Some(&out_slot.value) {
                                tracing::warn!(
                                    comp_id = cf_id,
                                    channel_id = ch_id,
                                    "SOX: output bridge takes the channel's new value; the value it held was not written"
                                );
                            }
                            out_slot.value = value;
                            changed.push(cf_id);
                        }
                    }
                }
            }
        }

        changed
    }

    /// Execute all links in the component tree: propagate values from source slots to target slots.
    ///
    /// Collects all link transfers first (to avoid borrow conflicts), then applies them.
    /// Returns the list of comp_ids whose slot values changed.
    pub fn execute_links(&mut self) -> Vec<u16> {
        self.refresh_unfed();
        // Phase 1: collect all transfers (source_value, target_comp, target_slot)
        let mut transfers: Vec<(SlotValue, u16, u8)> = Vec::new();
        // For the unfed-input watch (R-65): every linked slot, every link
        // from a channel's `out`, what each transfer leaves on its target
        // slot, and the values kept from a channel.
        let mut linked: HashSet<(u16, u8)> = HashSet::new();
        let mut channel_links: HashSet<(u16, u16, u8)> = HashSet::new();
        let mut settle_marks: Vec<((u16, u8), u16)> = Vec::new();
        let mut withheld_now: HashSet<(u16, u16)> = HashSet::new();
        let mut refused: Vec<(LinkKey, &'static str)> = Vec::new();
        let mut mismatched: Vec<(LinkKey, u8, u8)> = Vec::new();
        // Every link between two components that has both ends this pass.
        let mut present: HashSet<LinkKey> = HashSet::new();
        // Links from a channel's `out` slot: carrying a value / held, this call.
        let mut carrying: HashSet<(u16, u16, u8)> = HashSet::new();
        let mut held: Vec<((u16, u16, u8), String)> = Vec::new();
        for comp in self.components.values() {
            for link in &comp.links {
                // Only process each link once: use the copy stored on the target component
                if comp.comp_id != link.to_comp {
                    continue;
                }
                let to_channel = self.is_channel_comp(link.to_comp);
                // Read source slot value. A link whose source is gone feeds
                // nothing, so it does not keep its target waiting either.
                if let Some(src_comp) = self.components.get(&link.from_comp) {
                    // A value the target slot's type cannot hold is not
                    // copied into it (S-127): the link carries nothing this
                    // pass and the target keeps its value. Nothing below
                    // counts it as a link that fed its target, so a link
                    // from a channel's `out` that never fits leaves its
                    // target unfed (R-65) and what rests on it away from
                    // channels. Links into a channel have their own rule
                    // below.
                    if !to_channel {
                        present.insert((
                            link.from_comp,
                            link.from_slot,
                            link.to_comp,
                            link.to_slot,
                        ));
                        let ends = src_comp
                            .slots
                            .get(link.from_slot as usize)
                            .zip(comp.slots.get(link.to_slot as usize));
                        if let Some((src, dst)) = ends {
                            if !link_value_fits(dst.type_id, &src.value) {
                                mismatched.push((
                                    (link.from_comp, link.from_slot, link.to_comp, link.to_slot),
                                    src.value.type_id(),
                                    dst.type_id,
                                ));
                                continue;
                            }
                        }
                    }
                    if !to_channel {
                        linked.insert((link.to_comp, link.to_slot));
                    } else if link.to_slot != 6 {
                        // Every other slot of a channel component is the
                        // engine's: a link there carries nothing, and so
                        // cannot start a write either (R-69).
                        refused.push((
                            (link.from_comp, link.from_slot, link.to_comp, link.to_slot),
                            "the slot belongs to the engine",
                        ));
                        continue;
                    }
                    // A channel's `out` (slot 6) is a measurement only while
                    // the channel is `ok`. Otherwise the link carries nothing
                    // and the target keeps the value it has (R-64).
                    if self.is_channel_comp(link.from_comp) && link.from_slot == 6 {
                        let key = (link.from_comp, link.to_comp, link.to_slot);
                        channel_links.insert(key);
                        match self.vouched_channel_value(src_comp) {
                            Ok(value) => {
                                carrying.insert(key);
                                transfers.push((value, link.to_comp, link.to_slot));
                                if !to_channel {
                                    settle_marks.push(((link.to_comp, link.to_slot), 0));
                                }
                            }
                            Err(reason) => held.push((key, reason)),
                        }
                        continue;
                    }
                    // A value that rests on an input that has had nothing
                    // since this start does not go to a channel (R-65): the
                    // channel component keeps what it has, so no write is
                    // made. It goes once the input is fed.
                    let unfed = self.unfed_now.contains(&link.from_comp);
                    let settle = if unfed {
                        self.settle_budget
                    } else {
                        self.comp_settle.get(&link.from_comp).copied().unwrap_or(0)
                    };
                    if to_channel {
                        // While the engine does not answer, nothing goes
                        // to a channel; it goes when the refresh is back.
                        if self.channels_stale {
                            continue;
                        }
                        if settle > 0 {
                            withheld_now.insert((link.from_comp, link.to_comp));
                            continue;
                        }
                        let numeric = src_comp
                            .slots
                            .get(link.from_slot as usize)
                            .is_some_and(|slot| is_channel_number(&slot.value));
                        if !numeric {
                            refused.push((
                                (link.from_comp, link.from_slot, link.to_comp, link.to_slot),
                                "the value is not a finite number",
                            ));
                            continue;
                        }
                    } else {
                        // The target slot takes the value now; what computes
                        // from it is one pass behind the source.
                        let left = if unfed {
                            settle
                        } else {
                            settle.saturating_sub(1)
                        };
                        settle_marks.push(((link.to_comp, link.to_slot), left));
                    }
                    if let Some(slot) = src_comp.slots.get(link.from_slot as usize) {
                        transfers.push((slot.value.clone(), link.to_comp, link.to_slot));
                    }
                }
            }
        }
        // Log each change once. A link that is gone is dropped silently.
        let mut held_now: HashSet<(u16, u16, u8)> = HashSet::new();
        for (key, reason) in held {
            if !self.held_links.contains(&key) {
                tracing::warn!(
                    from_comp = key.0,
                    to_comp = key.1,
                    to_slot = key.2,
                    reason = %reason,
                    "SOX: channel link held: the channel has no usable value, the target keeps its last one"
                );
            }
            held_now.insert(key);
        }
        for key in self.held_links.intersection(&carrying) {
            tracing::info!(
                from_comp = key.0,
                to_comp = key.1,
                to_slot = key.2,
                "SOX: channel link resumed"
            );
        }
        self.held_links = held_now;

        let mut mismatched_now: HashSet<LinkKey> = HashSet::new();
        for (key, value_type, slot_type) in mismatched {
            if self.mismatch_warned.insert(key) {
                tracing::warn!(
                    from_comp = key.0,
                    from_slot = key.1,
                    to_comp = key.2,
                    to_slot = key.3,
                    value_type,
                    slot_type,
                    "SOX: link carries nothing: the value is not one the target slot's type can hold; the target keeps its value"
                );
            }
            mismatched_now.insert(key);
        }
        self.mismatched_links = mismatched_now;
        self.mismatch_warned.retain(|key| present.contains(key));

        // A link counts as fed from the pass after it first carried: what
        // was computed before that is still on its way through the links.
        self.fed_links.extend(carrying.iter().copied());
        self.fed_links.retain(|key| channel_links.contains(key));
        // A slot that was still waiting when its link or its source went
        // keeps the value it took, so it keeps waiting: until it holds
        // another value or is linked again (R-69).
        for (key, left) in &self.slot_settle {
            if *left == 0 || linked.contains(key) {
                continue;
            }
            let value = self
                .components
                .get(&key.0)
                .and_then(|comp| comp.slots.get(key.1 as usize))
                .map(|slot| slot.value.clone());
            if let Some(value) = value {
                if !self.tainted_slots.contains_key(key) {
                    tracing::warn!(
                        comp_id = key.0,
                        slot = key.1,
                        "SOX: slot keeps a value from an input that had no reading; what rests on it stays away from channels until the slot is written or linked again"
                    );
                }
                self.tainted_slots.entry(*key).or_insert(value);
            }
        }
        let components = &self.components;
        self.tainted_slots.retain(|key, kept| {
            !linked.contains(key)
                && components
                    .get(&key.0)
                    .and_then(|comp| comp.slots.get(key.1 as usize))
                    .is_some_and(|slot| same_value(&slot.value, kept))
        });
        self.slot_settle.retain(|key, _| linked.contains(key));
        for (key, left) in settle_marks {
            if left == 0 {
                self.slot_settle.remove(&key);
            } else {
                self.slot_settle.insert(key, left);
            }
        }
        for key in self.tainted_slots.keys() {
            self.slot_settle.insert(*key, self.settle_budget);
        }
        // During a stall links into channels are skipped before they are
        // looked at, so the records stay as they were: the stall must not
        // end a hold in the log, nor repeat a warning after it.
        if !self.channels_stale {
            note_withheld(&mut self.withheld_links, &withheld_now, "link");
            let mut refused_now: HashSet<LinkKey> = HashSet::new();
            for (key, reason) in refused {
                if !self.refused_links.contains(&key) {
                    tracing::warn!(
                        from_comp = key.0,
                        from_slot = key.1,
                        channel_comp = key.2,
                        to_slot = key.3,
                        reason,
                        "SOX: link into a channel component carries nothing"
                    );
                }
                refused_now.insert(key);
            }
            self.refused_links = refused_now;
        }

        // Phase 2: apply transfers, track which comp_ids changed
        let mut changed_set: HashSet<u16> = HashSet::new();
        for (value, to_comp, to_slot) in transfers {
            if let Some(comp) = self.components.get_mut(&to_comp) {
                if let Some(slot) = comp.slots.get_mut(to_slot as usize) {
                    // NaN is a float's null and equal to itself here: a
                    // slot that keeps holding it has not changed (S-129).
                    if !same_value(&slot.value, &value) {
                        slot.value = value;
                        changed_set.insert(to_comp);
                    }
                }
            }
        }
        changed_set.into_iter().collect()
    }

    /// Execute component-specific logic (math operations) after link propagation.
    ///
    /// Evaluates arithmetic, boolean, comparator, conversion, and multiplexer components.
    /// Returns the list of comp_ids whose output slot values changed.
    pub fn execute_components(&mut self) -> Vec<u16> {
        self.refresh_unfed();
        // One reading per pass: every component sees the same moment.
        let now = self.clock_override.unwrap_or_else(std::time::Instant::now);
        // Phase 1: collect comp_ids that need evaluation and their current inputs
        let mut evaluations: Vec<(u16, u8, u8)> = Vec::new(); // (comp_id, kit_id, type_id)
        for comp in self.components.values() {
            match (comp.kit_id, comp.type_id) {
                // Arithmetic
                (2, 3) | (2, 49) | (2, 37) | (2, 18) |
                (2, 4) | (2, 50) | (2, 38) |
                // Unary Math
                (2, 39) | (2, 23) | (2, 34) | (2, 35) | (2, 32) | (2, 47) |
                // Boolean Logic
                (2, 5) | (2, 6) | (2, 42) | (2, 43) | (2, 40) | (2, 59) |
                // Comparator
                (2, 12) |
                // Type Conversion
                (2, 10) | (2, 22) | (2, 26) |
                // Multiplexers
                (2, 1) | (2, 11) | (2, 28) |
                // Hysteresis, SRLatch, Reset
                (2, 25) | (2, 48) | (2, 46) |
                // WriteFloat/WriteBool/WriteInt passthrough
                (2, 57) | (2, 56) | (2, 58) |
                // LSeq (linear sequencer)
                (2, 31) |
                // Stateful: DlyOff, DlyOn, Count, Ramp, Tstat, UpDn
                (2, 19) | (2, 20) | (2, 16) | (2, 44) | (2, 54) | (2, 55) |
                // ChannelRead: reads sensor value from a channel component
                (1, 100) => {
                    evaluations.push((comp.comp_id, comp.kit_id, comp.type_id));
                }
                _ => {}
            }
        }

        // What each component computes in this pass rests on what its
        // linked slots hold (R-65).
        let mut comp_settle: HashMap<u16, u16> = HashMap::new();
        for (&(comp_id, _), &left) in &self.slot_settle {
            let entry = comp_settle.entry(comp_id).or_insert(0);
            if left > *entry {
                *entry = left;
            }
        }
        self.comp_settle = comp_settle;

        // A component that keeps state is not evaluated while an input it
        // rests on has had no reading: what it would latch, count or time
        // from a saved or default value would still be in its output after
        // the input is fed. Its outputs and its state stay as they are.
        // Components without state compute as always; they right
        // themselves in one pass.
        //
        // A stall does not lift this: a component that was fed before it
        // keeps running on the last readings, one that never was stays as
        // it is.
        let mut frozen: HashSet<u16> = HashSet::new();
        evaluations.retain(|(comp_id, kit_id, type_id)| {
            let waits = keeps_state(*kit_id, *type_id)
                && (self.unfed_now.contains(comp_id)
                    || self.comp_settle.get(comp_id).is_some_and(|left| *left > 0));
            if waits {
                frozen.insert(*comp_id);
            }
            !waits
        });
        for comp_id in frozen.difference(&self.frozen_comps) {
            tracing::info!(
                comp_id,
                "SOX: component keeps its state until its inputs have a reading"
            );
        }
        // The time a component waits is not counted: its clock is held
        // at the present, so it goes on from when it runs again. (Not
        // cleared: a component that waits and runs by turns would then
        // take a step at every turn, whatever the time.)
        for comp_id in &frozen {
            if let Some(st) = self.component_state.get_mut(comp_id) {
                st.last_step = Some(now);
            }
        }
        self.frozen_comps = frozen;

        // Phase 2: compute outputs
        // state_update: optional new ComponentState to write back after computation
        let mut updates: ComponentUpdates = Vec::new();
        // Ramp and UpDn components that cannot step at this pass (with the
        // slot that is not a number), and those that can.
        let mut stalled: Vec<(u16, &'static str)> = Vec::new();
        let mut stepping: Vec<u16> = Vec::new();
        for (comp_id, _kit_id, type_id) in &evaluations {
            if let Some(comp) = self.components.get(comp_id) {
                let mut slot_updates: Vec<(usize, SlotValue)> = Vec::new();
                let mut state_update: Option<ComponentState> = None;

                match type_id {
                    // --- Original Arithmetic (2-input) ---
                    3 => {
                        // Add2: out = in1 + in2
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(in1 + in2)));
                    }
                    49 => {
                        // Sub2: out = in1 - in2
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(in1 - in2)));
                    }
                    37 => {
                        // Mul2: out = in1 * in2
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(in1 * in2)));
                    }
                    18 => {
                        // Div2: out = in1 / in2, div0 flag
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        let div0 = in2 == 0.0;
                        let out = if div0 { 0.0 } else { in1 / in2 };
                        slot_updates.push((1, SlotValue::Float(out)));
                        slot_updates.push((4, SlotValue::Bool(div0)));
                    }

                    // --- New Arithmetic (4-input) ---
                    4 => {
                        // Add4: out = in1 + in2 + in3 + in4
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        let in3 = get_float(&comp.slots, 4);
                        let in4 = get_float(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Float(in1 + in2 + in3 + in4)));
                    }
                    50 => {
                        // Sub4: out = in1 - in2 - in3 - in4
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        let in3 = get_float(&comp.slots, 4);
                        let in4 = get_float(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Float(in1 - in2 - in3 - in4)));
                    }
                    38 => {
                        // Mul4: out = in1 * in2 * in3 * in4
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        let in3 = get_float(&comp.slots, 4);
                        let in4 = get_float(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Float(in1 * in2 * in3 * in4)));
                    }

                    // --- Unary Math ---
                    39 => {
                        // Neg: out = -in
                        let inv = get_float(&comp.slots, 2);
                        slot_updates.push((1, SlotValue::Float(-inv)));
                    }
                    23 => {
                        // FloatOffset: out = in + offset
                        let inv = get_float(&comp.slots, 2);
                        let offset = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(inv + offset)));
                    }
                    34 => {
                        // Max: out = max(in1, in2)
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(if in1 > in2 { in1 } else { in2 })));
                    }
                    35 => {
                        // Min: out = min(in1, in2)
                        let in1 = get_float(&comp.slots, 2);
                        let in2 = get_float(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Float(if in1 < in2 { in1 } else { in2 })));
                    }
                    32 => {
                        // Limiter: out = clamp(in, lowLmt, highLmt)
                        let inv = get_float(&comp.slots, 2);
                        let low = get_float(&comp.slots, 3);
                        let high = get_float(&comp.slots, 4);
                        let clamped = if inv < low {
                            low
                        } else if inv > high {
                            high
                        } else {
                            inv
                        };
                        slot_updates.push((1, SlotValue::Float(clamped)));
                    }
                    47 => {
                        // Round: out = round(in, decimalPlaces)
                        let inv = get_float(&comp.slots, 2);
                        let dp = get_int(&comp.slots, 3);
                        let factor = 10.0_f32.powi(dp);
                        let rounded = (inv * factor).round() / factor;
                        slot_updates.push((1, SlotValue::Float(rounded)));
                    }

                    // --- Boolean Logic ---
                    5 => {
                        // And2: out = in1 && in2
                        let in1 = get_bool(&comp.slots, 2);
                        let in2 = get_bool(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Bool(in1 && in2)));
                    }
                    6 => {
                        // And4: out = in1 && in2 && in3 && in4
                        let in1 = get_bool(&comp.slots, 2);
                        let in2 = get_bool(&comp.slots, 3);
                        let in3 = get_bool(&comp.slots, 4);
                        let in4 = get_bool(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Bool(in1 && in2 && in3 && in4)));
                    }
                    42 => {
                        // Or2: out = in1 || in2
                        let in1 = get_bool(&comp.slots, 2);
                        let in2 = get_bool(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Bool(in1 || in2)));
                    }
                    43 => {
                        // Or4: out = in1 || in2 || in3 || in4
                        let in1 = get_bool(&comp.slots, 2);
                        let in2 = get_bool(&comp.slots, 3);
                        let in3 = get_bool(&comp.slots, 4);
                        let in4 = get_bool(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Bool(in1 || in2 || in3 || in4)));
                    }
                    40 => {
                        // Not: out = !in
                        let inv = get_bool(&comp.slots, 2);
                        slot_updates.push((1, SlotValue::Bool(!inv)));
                    }
                    59 => {
                        // Xor: out = in1 ^ in2
                        let in1 = get_bool(&comp.slots, 2);
                        let in2 = get_bool(&comp.slots, 3);
                        slot_updates.push((1, SlotValue::Bool(in1 ^ in2)));
                    }

                    // --- Comparator ---
                    12 => {
                        // Cmpr: xgy = (x > y), xey = (x == y), xly = (x < y)
                        // slots: meta=0, xgy=1, xey=2, xly=3, x=4, y=5
                        let x = get_float(&comp.slots, 4);
                        let y = get_float(&comp.slots, 5);
                        slot_updates.push((1, SlotValue::Bool(x > y)));
                        slot_updates.push((2, SlotValue::Bool(x == y)));
                        slot_updates.push((3, SlotValue::Bool(x < y)));
                    }

                    // --- Type Conversion ---
                    10 => {
                        // B2P: out(bool) = in(bool) — pass-through
                        let inv = get_bool(&comp.slots, 2);
                        slot_updates.push((1, SlotValue::Bool(inv)));
                    }
                    22 => {
                        // F2I: out(int) = in(float) as i32
                        let inv = get_float(&comp.slots, 2);
                        slot_updates.push((1, SlotValue::Int(inv as i32)));
                    }
                    26 => {
                        // I2F: out(float) = in(int) as f64
                        let inv = get_int(&comp.slots, 2);
                        slot_updates.push((1, SlotValue::Float(inv as f32)));
                    }

                    // --- Multiplexers ---
                    1 => {
                        // ASW: out = if sel then in2 else in1
                        // slots: meta=0, out=1, sel=2(bool), in1=3, in2=4
                        let sel = get_bool(&comp.slots, 2);
                        let in1 = get_float(&comp.slots, 3);
                        let in2 = get_float(&comp.slots, 4);
                        slot_updates.push((1, SlotValue::Float(if sel { in2 } else { in1 })));
                    }
                    11 => {
                        // BSW: out(bool) = if sel then in2 else in1
                        let sel = get_bool(&comp.slots, 2);
                        let in1 = get_bool(&comp.slots, 3);
                        let in2 = get_bool(&comp.slots, 4);
                        slot_updates.push((1, SlotValue::Bool(if sel { in2 } else { in1 })));
                    }
                    28 => {
                        // ISW: out(int) = if sel then in2 else in1
                        let sel = get_bool(&comp.slots, 2);
                        let in1 = get_int(&comp.slots, 3);
                        let in2 = get_int(&comp.slots, 4);
                        slot_updates.push((1, SlotValue::Int(if sel { in2 } else { in1 })));
                    }

                    // --- Hysteresis ---
                    25 => {
                        // Hysteresis: out(bool) based on in vs rising/falling thresholds
                        // slots: meta=0, out=1, in=2, rising=3(config), falling=4(config)
                        let inv = get_float(&comp.slots, 2);
                        let rising = get_float(&comp.slots, 3);
                        let falling = get_float(&comp.slots, 4);
                        let current_out = get_bool(&comp.slots, 1);
                        let new_out = if current_out {
                            inv >= falling // stay true until below falling
                        } else {
                            inv >= rising // switch to true when above rising
                        };
                        slot_updates.push((1, SlotValue::Bool(new_out)));
                    }

                    // --- SRLatch ---
                    48 => {
                        // SRLatch: set/reset latch
                        // slots: meta=0, out=1, set=2(bool), reset=3(bool)
                        let set = get_bool(&comp.slots, 2);
                        let reset = get_bool(&comp.slots, 3);
                        let current = get_bool(&comp.slots, 1);
                        let new_out = if reset {
                            false
                        } else if set {
                            true
                        } else {
                            current
                        };
                        slot_updates.push((1, SlotValue::Bool(new_out)));
                    }

                    // --- Reset (range remapping) ---
                    46 => {
                        // Reset: remap input from one range to another
                        // slots: meta=0, out=1, in=2, inLow=3(config), inHigh=4(config),
                        //        outLow=5(config), outHigh=6(config)
                        let inv = get_float(&comp.slots, 2);
                        let in_low = get_float(&comp.slots, 3);
                        let in_high = get_float(&comp.slots, 4);
                        let out_low = get_float(&comp.slots, 5);
                        let out_high = get_float(&comp.slots, 6);
                        let range = in_high - in_low;
                        let out = if range == 0.0 {
                            out_low
                        } else {
                            let pct = (inv - in_low) / range;
                            out_low + pct * (out_high - out_low)
                        };
                        slot_updates.push((1, SlotValue::Float(out)));
                    }

                    // --- WriteFloat passthrough ---
                    57 => {
                        // WriteFloat: out = in (runtime passthrough).
                        // Look slots up by name — manifest order varies (the
                        // editor's manifest emits `meta=0, in=1, out=2`, the
                        // Sedona "stock" slot order is `meta=0, out=1, in=2`).
                        // Hardcoded indexes used to silently swap reads/writes
                        // and cancel link propagation in a per-tick loop.
                        let in_idx = slot_index_by_name(&comp.slots, "in").unwrap_or(2);
                        let out_idx = slot_index_by_name(&comp.slots, "out").unwrap_or(1);
                        let inv = get_float(&comp.slots, in_idx);
                        slot_updates.push((out_idx, SlotValue::Float(inv)));
                    }

                    // --- WriteBool passthrough ---
                    56 => {
                        // WriteBool: out = in (see WriteFloat note above).
                        let in_idx = slot_index_by_name(&comp.slots, "in").unwrap_or(2);
                        let out_idx = slot_index_by_name(&comp.slots, "out").unwrap_or(1);
                        let inv = get_bool(&comp.slots, in_idx);
                        slot_updates.push((out_idx, SlotValue::Bool(inv)));
                    }

                    // --- WriteInt passthrough ---
                    58 => {
                        // WriteInt: out = in (see WriteFloat note above).
                        let in_idx = slot_index_by_name(&comp.slots, "in").unwrap_or(2);
                        let out_idx = slot_index_by_name(&comp.slots, "out").unwrap_or(1);
                        let inv = get_int(&comp.slots, in_idx);
                        slot_updates.push((out_idx, SlotValue::Int(inv)));
                    }

                    // --- ChannelRead (kit 1, type 100): reads sensor value from channel ---
                    // Handled separately below (needs cross-component lookup)
                    _ if comp.kit_id == 1 && *type_id == 100 => {}

                    // --- LSeq (Linear Sequencer) ---
                    31 => {
                        // LSeq: divides input range into N stages
                        // slots: meta=0, out=1, in=2, numStages=3(config), rampTime=4(config)
                        let inv = get_float(&comp.slots, 2);
                        let num_stages = get_int(&comp.slots, 3);
                        if num_stages > 0 {
                            let stage = (inv * num_stages as f32).floor() as i32;
                            let clamped = stage.max(0).min(num_stages);
                            slot_updates.push((1, SlotValue::Int(clamped)));
                        }
                    }

                    // --- DlyOn (Delay-on timer, type 20) ---
                    20 => {
                        // slots: meta=0, out=1(bool), in=2(bool), delay=3(float, seconds)
                        // When in=true, count ticks. After delay seconds (1 tick/s), set out=true.
                        // When in=false, reset counter, out=false immediately.
                        let input = get_bool(&comp.slots, 2);
                        let delay = get_float(&comp.slots, 3);
                        let mut st = self
                            .component_state
                            .get(comp_id)
                            .cloned()
                            .unwrap_or_default();
                        let steps = steps_due(&mut st, now, *comp_id);
                        if input {
                            st.counter = st.counter.saturating_add(steps);
                            let out = st.counter >= delay as i32;
                            slot_updates.push((1, SlotValue::Bool(out)));
                        } else {
                            st.counter = 0;
                            slot_updates.push((1, SlotValue::Bool(false)));
                        }
                        state_update = Some(st);
                    }

                    // --- DlyOff (Delay-off timer, type 19) ---
                    19 => {
                        // slots: meta=0, out=1(bool), in=2(bool), delay=3(float, seconds)
                        // When in=false, count ticks. After delay seconds, set out=false.
                        // When in=true, reset counter, out=true immediately.
                        let input = get_bool(&comp.slots, 2);
                        let delay = get_float(&comp.slots, 3);
                        let mut st = self
                            .component_state
                            .get(comp_id)
                            .cloned()
                            .unwrap_or_default();
                        let steps = steps_due(&mut st, now, *comp_id);
                        if !input {
                            st.counter = st.counter.saturating_add(steps);
                            let out = st.counter < delay as i32;
                            slot_updates.push((1, SlotValue::Bool(out)));
                        } else {
                            st.counter = 0;
                            slot_updates.push((1, SlotValue::Bool(true)));
                        }
                        state_update = Some(st);
                    }

                    // --- Count (Edge-triggered counter, type 16) ---
                    16 => {
                        // slots: meta=0, out=1(int), in=2(bool), preset=3(int, config)
                        // Count rising edges of in. If preset>0, reset to 0 at preset.
                        let input = get_bool(&comp.slots, 2);
                        let preset = get_int(&comp.slots, 3);
                        let mut st = self
                            .component_state
                            .get(comp_id)
                            .cloned()
                            .unwrap_or_default();
                        let current_out = get_int(&comp.slots, 1);
                        let mut new_out = current_out;
                        // Detect rising edge: prev=false, current=true
                        if input && !st.prev_bool {
                            // A counter at the top of its range stays there.
                            new_out = new_out.saturating_add(1);
                            if preset > 0 && new_out >= preset {
                                new_out = 0;
                            }
                        }
                        st.prev_bool = input;
                        slot_updates.push((1, SlotValue::Int(new_out)));
                        state_update = Some(st);
                    }

                    // --- Ramp (Triangle wave, type 44) ---
                    44 => {
                        // slots: meta=0, out=1(float), min=2(float), max=3(float), step=4(float)
                        // Each tick, increment/decrement out by step. Reverse at boundaries.
                        let min_val = get_float(&comp.slots, 2);
                        let max_val = get_float(&comp.slots, 3);
                        let step = get_float(&comp.slots, 4);
                        let current_out = get_float(&comp.slots, 1);
                        let mut st = self
                            .component_state
                            .get(comp_id)
                            .cloned()
                            .unwrap_or_default();
                        // Initialize direction if not set (0 means uninitialized)
                        if st.direction == 0 {
                            st.direction = 1; // start going up
                        }
                        // The clock moves on either way: the time a ramp
                        // cannot step is not owed as steps afterwards.
                        let steps = steps_due(&mut st, now, *comp_id);
                        // A slot that is not a number (a float NaN is a
                        // Sedona null, and a user can write one) would
                        // leave `out` at NaN for good. The ramp holds
                        // what it has instead (R-74).
                        if let Some(slot) = first_non_finite(&[
                            ("out", current_out),
                            ("min", min_val),
                            ("max", max_val),
                            ("step", step),
                        ]) {
                            stalled.push((*comp_id, slot));
                        } else {
                            stepping.push(*comp_id);
                            let mut new_out = current_out;
                            for _ in 0..steps {
                                new_out += step * st.direction as f32;
                                if new_out >= max_val {
                                    new_out = max_val;
                                    st.direction = -1;
                                } else if new_out <= min_val {
                                    new_out = min_val;
                                    st.direction = 1;
                                }
                            }
                            slot_updates.push((1, SlotValue::Float(new_out)));
                        }
                        state_update = Some(st);
                    }

                    // --- Tstat (Thermostat with deadband, type 54) ---
                    54 => {
                        // Real manifest slots:
                        //   meta=0, diff=1(float,config=deadband), isHeating=2(bool,config),
                        //   sp=3(float,config), cv=4(float,runtime=process variable),
                        //   out=5(bool,readonly), raise=6(bool,readonly), lower=7(bool,readonly)
                        let diff = get_float(&comp.slots, 1); // deadband
                        let is_heating = get_bool(&comp.slots, 2); // heating mode
                        let sp = get_float(&comp.slots, 3); // setpoint
                        let cv = get_float(&comp.slots, 4); // current value (PV)
                        let current_out = get_bool(&comp.slots, 5);
                        let half_db = diff / 2.0;

                        let (out, raise, lower) = if is_heating {
                            // Heating mode: turn on when cold, off when warm
                            if cv < sp - half_db {
                                (true, true, false) // need heat
                            } else if cv > sp + half_db {
                                (false, false, true) // warm enough
                            } else {
                                (current_out, false, false) // deadband
                            }
                        } else {
                            // Cooling mode: turn on when hot, off when cool
                            if cv > sp + half_db {
                                (true, false, true) // need cooling
                            } else if cv < sp - half_db {
                                (false, true, false) // cool enough
                            } else {
                                (current_out, false, false) // deadband
                            }
                        };
                        slot_updates.push((5, SlotValue::Bool(out)));
                        slot_updates.push((6, SlotValue::Bool(raise)));
                        slot_updates.push((7, SlotValue::Bool(lower)));
                    }

                    // --- UpDn (Up/down accumulator, type 55) ---
                    55 => {
                        // slots: meta=0, out=1(float), up=2(bool), dn=3(bool),
                        //        step=4(float, config), min=5(float, config), max=6(float, config)
                        let up = get_bool(&comp.slots, 2);
                        let dn = get_bool(&comp.slots, 3);
                        let step = get_float(&comp.slots, 4);
                        let min_val = get_float(&comp.slots, 5);
                        let max_val = get_float(&comp.slots, 6);
                        let mut out = get_float(&comp.slots, 1);
                        let mut st = self
                            .component_state
                            .get(comp_id)
                            .cloned()
                            .unwrap_or_default();
                        let steps = steps_due(&mut st, now, *comp_id);
                        // As for Ramp: no step from a slot that is not a
                        // number (R-74).
                        if let Some(slot) = first_non_finite(&[
                            ("out", out),
                            ("step", step),
                            ("min", min_val),
                            ("max", max_val),
                        ]) {
                            stalled.push((*comp_id, slot));
                        } else {
                            stepping.push(*comp_id);
                            for _ in 0..steps {
                                if up {
                                    out += step;
                                    if out > max_val {
                                        out = max_val;
                                    }
                                }
                                if dn {
                                    out -= step;
                                    if out < min_val {
                                        out = min_val;
                                    }
                                }
                            }
                            slot_updates.push((1, SlotValue::Float(out)));
                        }
                        state_update = Some(st);
                    }

                    _ => {}
                }
                if !slot_updates.is_empty() || state_update.is_some() {
                    updates.push((*comp_id, slot_updates, state_update));
                }
            }
        }

        for (comp_id, slot) in stalled {
            if self.nonfinite_comps.insert(comp_id) {
                tracing::warn!(
                    comp_id,
                    slot,
                    "SOX: timed component does not step: a slot it computes from is not a number; it steps again when the slot is written"
                );
            }
        }
        for comp_id in stepping {
            if self.nonfinite_comps.remove(&comp_id) {
                tracing::info!(comp_id, "SOX: timed component steps again");
            }
        }

        // Phase 3: apply updates, track changes
        let mut changed: Vec<u16> = Vec::new();
        for (comp_id, slot_updates, state_update) in updates {
            if let Some(comp) = self.components.get_mut(&comp_id) {
                let mut comp_changed = false;
                for (slot_idx, new_value) in slot_updates {
                    if let Some(slot) = comp.slots.get_mut(slot_idx) {
                        if !same_value(&slot.value, &new_value) {
                            slot.value = new_value;
                            comp_changed = true;
                        }
                    }
                }
                if comp_changed {
                    changed.push(comp_id);
                }
            }
            // Apply component state updates (timers, counters, ramp direction)
            if let Some(st) = state_update {
                self.component_state.insert(comp_id, st);
            }
        }

        // Phase 4: Sensor bridge — read sensor value from channel components.
        // Supports two mechanisms:
        // A) ChannelRead (kit 1, type 100): channelId in slot 1
        // B) Any ConstFloat/WriteFloat whose "out" slot (index 1) has a channel link:
        //    if the component NAME is "ch_XXXX" (e.g., "ch_1713"), auto-pull from channel XXXX
        // Collect channel bridge info: (user_comp_id, channel_id, out_slot_idx, is_output_channel)
        let mut channel_bridges: Vec<(u16, i32, usize)> = Vec::new();
        let mut channel_writes: Vec<(u16, i32, usize)> = Vec::new(); // for output channels

        for comp in self.components.values() {
            match self.channel_bridge_of(comp) {
                // Input channel: read FROM channel TO the component
                Some(ChannelBridge::In { channel, out_slot }) => {
                    channel_bridges.push((comp.comp_id, channel, out_slot));
                }
                // Output channel: write FROM the component TO channel
                Some(ChannelBridge::Out { channel, slot }) => {
                    channel_writes.push((comp.comp_id, channel, slot));
                }
                None => {}
            }
        }

        // One writer per output: of several bridges to a channel the one
        // with the lowest id writes, whatever order the map gave them in.
        // A rename or an add no longer makes a second one; a file saved
        // before that can still hold one (S-169).
        channel_writes.sort_unstable_by_key(|(comp_id, channel, _)| (*channel, *comp_id));
        let mut shadowed_now: HashMap<(u16, i32), u16> = HashMap::new();
        let mut writer: Option<(u16, i32)> = None;
        channel_writes.retain(|(comp_id, channel, _)| match writer {
            Some((first, of)) if of == *channel => {
                // Logged once, and again when the writer is another one.
                if shadowed_now.insert((*comp_id, *channel), first).is_none()
                    && self.shadowed_bridges.get(&(*comp_id, *channel)) != Some(&first)
                {
                    tracing::warn!(
                        comp_id = *comp_id,
                        channel_id = *channel,
                        writer = first,
                        "SOX: output channel has more than one bridge; only the one with the lowest id writes"
                    );
                }
                false
            }
            _ => {
                // The value it sends now is the one it held while the
                // other wrote: it did not follow the engine meanwhile.
                if self.shadowed_bridges.contains_key(&(*comp_id, *channel)) {
                    tracing::warn!(
                        comp_id = *comp_id,
                        channel_id = *channel,
                        "SOX: output bridge that was held back writes now: the bridge with the lower id is gone"
                    );
                }
                writer = Some((*comp_id, *channel));
                true
            }
        });
        self.shadowed_bridges = shadowed_now;

        // INPUT channels: copy sensor value → ConstFloat.
        //
        // Only a value the channel vouches for is copied (R-64). A channel
        // that is not `ok` (fault, down, disabled, stale, unknown) carries
        // 0.0 or an old reading in `out`; copying it would hand the logic a
        // measurement that does not exist. The component keeps the value it
        // has until the channel is `ok` again.
        let mut live_bridges: HashSet<(u16, i32)> = HashSet::new();
        for (comp_id, channel_id, out_slot_idx) in channel_bridges {
            let key = (comp_id, channel_id);
            live_bridges.insert(key);
            let ch_comp = self.components.values().find(|c| {
                self.is_channel_comp(c.comp_id)
                    && c.slots
                        .get(2)
                        .map(|s| s.value == SlotValue::Int(channel_id))
                        .unwrap_or(false)
            });
            // `Ok(value)` to copy, `Err(why)` to hold. A channel that does
            // not exist is not `ok` either.
            let usable: Result<SlotValue, String> = match ch_comp {
                None => Err("no such channel".to_string()),
                Some(c) => self.vouched_channel_value(c),
            };
            let value = match usable {
                Ok(value) => value,
                Err(reason) => {
                    if self.held_bridges.insert(key) {
                        tracing::warn!(
                            comp_id,
                            channel_id,
                            reason = %reason,
                            "SOX: channel bridge held: the channel has no usable value, the component keeps its last one"
                        );
                    }
                    continue;
                }
            };
            if self.held_bridges.remove(&key) {
                tracing::info!(comp_id, channel_id, "SOX: channel bridge resumed");
            }
            self.fed_bridges.insert(key);

            if let Some(comp) = self.components.get_mut(&comp_id) {
                if let Some(out_slot) = comp.slots.get_mut(out_slot_idx) {
                    if !same_value(&out_slot.value, &value) {
                        out_slot.value = value;
                        changed.push(comp_id);
                    }
                }
            }
        }
        // A component that is no longer a bridge (renamed, removed) is not held.
        self.held_bridges.retain(|key| live_bridges.contains(key));
        self.fed_bridges.retain(|key| live_bridges.contains(key));

        // OUTPUT channels: copy ConstFloat value → channel component's out slot
        // (The actual hardware write happens in collect_channel_writes via the engine)
        let mut withheld_now: HashSet<(u16, u16)> = HashSet::new();
        let mut refused_now: HashSet<(u16, u16)> = HashSet::new();
        for (comp_id, channel_id, slot_idx) in channel_writes {
            let user_value = self
                .components
                .get(&comp_id)
                .and_then(|c| c.slots.get(slot_idx))
                .map(|s| s.value.clone());

            if let Some(value) = user_value {
                // Find the channel component and update its out slot (6)
                let ch_comp_id = self
                    .components
                    .values()
                    .find(|c| {
                        self.is_channel_comp(c.comp_id)
                            && c.slots
                                .get(2)
                                .map(|s| s.value == SlotValue::Int(channel_id))
                                .unwrap_or(false)
                    })
                    .map(|c| c.comp_id);

                if let Some(cid) = ch_comp_id {
                    // While the engine does not answer, nothing goes to a
                    // channel; it goes when the refresh is back (R-69).
                    if self.channels_stale {
                        continue;
                    }
                    if !is_channel_number(&value) {
                        if !self.refused_bridges.contains(&(comp_id, cid)) {
                            tracing::warn!(
                                comp_id,
                                channel_id,
                                "SOX: channel bridge carries nothing: the value is not a finite number"
                            );
                        }
                        refused_now.insert((comp_id, cid));
                        continue;
                    }
                    // A value that rests on an unfed input stays in the
                    // bridge component (R-65).
                    if self.unfed_now.contains(&comp_id)
                        || self.comp_settle.get(&comp_id).is_some_and(|left| *left > 0)
                    {
                        withheld_now.insert((comp_id, cid));
                        continue;
                    }
                    // From here on the channel may hold a bridge's value.
                    if let Ok(channel) = u32::try_from(channel_id) {
                        self.owned_levels.insert(channel);
                    }
                    if let Some(comp) = self.components.get_mut(&cid) {
                        if let Some(out_slot) = comp.slots.get_mut(6) {
                            if !same_value(&out_slot.value, &value) {
                                out_slot.value = value;
                                changed.push(cid);
                            }
                        }
                    }
                }
            }
        }
        // As for links: a stall leaves the records as they were.
        if !self.channels_stale {
            note_withheld(&mut self.withheld_bridges, &withheld_now, "bridge");
            self.refused_bridges = refused_now;
        }

        changed
    }

    /// The channel a component is bridged to by its type (`ChannelRead`,
    /// kit 1 type 100, channel id in slot 1) or by its name (`ch<NNNN>` or
    /// `ch_<NNNN>` on a user component), and which way the value goes.
    fn channel_bridge_of(&self, comp: &VirtualComponent) -> Option<ChannelBridge> {
        if comp.kit_id == 1 && comp.type_id == 100 {
            let channel = get_int(&comp.slots, 1);
            return (channel > 0).then_some(ChannelBridge::In {
                channel,
                out_slot: 2,
            });
        }
        if !self.user_added_ids.contains(&comp.comp_id) {
            return None;
        }
        let channel = bridge_channel_of_name(&comp.name)?;
        // The direction set comes from ChannelInfo.direction.
        Some(if self.output_channel_ids.contains(&channel) {
            // A component with no value to send (a folder) is not a bridge
            // to an output: it would hold back the one that has (S-169).
            if !can_be_output_bridge(comp) {
                return None;
            }
            ChannelBridge::Out { channel, slot: 1 }
        } else {
            ChannelBridge::In {
                channel,
                out_slot: 1,
            }
        })
    }

    /// Work out which components rest on an input that has carried nothing
    /// since this start (R-65): a bridge that never copied, a link from a
    /// channel's `out` that never carried, and everything links lead to
    /// from there. Channel components are not followed: their values come
    /// from the engine.
    fn refresh_unfed(&mut self) {
        let mut unfed: HashSet<u16> = HashSet::new();
        let mut targets: HashMap<u16, Vec<u16>> = HashMap::new();
        let mut logic_comps: u16 = 0;
        for comp in self.components.values() {
            if self.is_channel_comp(comp.comp_id) {
                continue;
            }
            logic_comps = logic_comps.saturating_add(1);
            if let Some(ChannelBridge::In { channel, .. }) = self.channel_bridge_of(comp) {
                if !self.fed_bridges.contains(&(comp.comp_id, channel)) {
                    unfed.insert(comp.comp_id);
                }
            }
            for link in &comp.links {
                if link.to_comp != comp.comp_id {
                    continue;
                }
                if self.is_channel_comp(link.from_comp) {
                    let key = (link.from_comp, link.to_comp, link.to_slot);
                    if link.from_slot == 6 && !self.fed_links.contains(&key) {
                        unfed.insert(comp.comp_id);
                    }
                } else {
                    targets
                        .entry(link.from_comp)
                        .or_default()
                        .push(comp.comp_id);
                }
            }
        }
        let mut work: Vec<u16> = unfed.iter().copied().collect();
        while let Some(comp_id) = work.pop() {
            for &target in targets.get(&comp_id).map(Vec::as_slice).unwrap_or(&[]) {
                if unfed.insert(target) {
                    work.push(target);
                }
            }
        }
        self.unfed_now = unfed;
        self.settle_budget = logic_comps.saturating_add(1);
    }

    /// Mark every channel component `Stale`: the engine has not answered
    /// for a while, so what the tree holds is no longer what the channels
    /// read (R-65).
    ///
    /// Only the status changes. The value stays for display, and nothing
    /// that feeds logic or an output takes it while the status is not `ok`
    /// (R-64): bridges and links hold. The next refresh that succeeds
    /// writes the engine's own status back. A channel the engine no longer
    /// has stays `Unknown`.
    ///
    /// Returns the components whose status changed.
    pub fn mark_channels_stale(&mut self) -> Vec<u16> {
        self.channels_stale = true;
        let stale = SlotValue::Str("Stale".into());
        let mut ids: Vec<u16> = self
            .channel_comp_by_id
            .iter()
            .filter(|(channel_id, _)| !self.missing_channels.contains(channel_id))
            .map(|(_, comp_id)| *comp_id)
            .collect();
        ids.sort_unstable();
        let mut changed = Vec::new();
        for comp_id in ids {
            let Some(status) = self
                .components
                .get_mut(&comp_id)
                .and_then(|comp| comp.slots.get_mut(7))
            else {
                continue;
            };
            if status.value != stale {
                status.value = stale.clone();
                changed.push(comp_id);
            }
        }
        changed
    }

    /// `usable_channel_value`, and nothing at all while the engine has not
    /// answered the refresh: then no channel component vouches for a value.
    fn vouched_channel_value(&self, ch: &VirtualComponent) -> Result<SlotValue, String> {
        if self.channels_stale {
            return Err("no refresh from the engine".to_string());
        }
        usable_channel_value(ch)
    }

    /// Whether a link carries a value into the `out` slot of the channel's
    /// component.
    fn channel_out_is_linked(&self, channel: u32) -> bool {
        let Some(&cid) = self.channel_comp_by_id.get(&channel) else {
            return false;
        };
        self.components
            .values()
            .any(|c| c.links.iter().any(|l| l.to_comp == cid && l.to_slot == 6))
    }

    /// Release level 17 of the output channels a bridge wrote that nothing
    /// in the tree feeds any more: no `ch<N>` output bridge for the channel
    /// (whether it carries or not) and no link into its `out`. Without
    /// this the level stays, with the last value of a component that is
    /// gone, until the next start (R-81).
    ///
    /// Decided when it is sent, not earlier: a bridge or a link that is
    /// back by then keeps the level. A channel that is not an output in
    /// the last refresh is left for later. Nothing goes while the engine
    /// does not answer the refresh (R-69). A release the queue does not
    /// take, or the engine did not answer, is due again at the next pass.
    /// Returns the number queued.
    pub fn forward_channel_releases(&mut self, queue: &super::write_queue::SoxWriteQueue) -> usize {
        if self.channels_stale {
            return 0;
        }
        self.owned_levels.extend(queue.take_lost_releases());
        if self.owned_levels.is_empty() {
            return 0;
        }
        let bridged: HashSet<i32> = self
            .components
            .values()
            .filter_map(|comp| match self.channel_bridge_of(comp) {
                Some(ChannelBridge::Out { channel, .. }) => Some(channel),
                _ => None,
            })
            .collect();
        let mut due: Vec<u32> = self
            .owned_levels
            .iter()
            .copied()
            .filter(|channel| {
                i32::try_from(*channel)
                    .is_ok_and(|id| self.output_channel_ids.contains(&id) && !bridged.contains(&id))
                    && !self.channel_out_is_linked(*channel)
            })
            .collect();
        due.sort_unstable();
        let mut queued = 0;
        for channel in due {
            if queue.submit_release(channel, 17, "sox-logic") {
                self.owned_levels.remove(&channel);
                tracing::info!(
                    channel,
                    "SOX: nothing feeds the channel any more; the level its bridge wrote is to be released"
                );
                queued += 1;
            }
        }
        queued
    }

    /// Give the tree the queue that takes channel writes to the engine.
    pub fn set_channel_write_queue(&mut self, queue: super::write_queue::SoxWriteQueue) {
        self.channel_write_queue = Some(queue);
    }

    /// Run links and components once, and hand the channel writes that
    /// result to the engine queue. For callers outside the SOX loop.
    ///
    /// The SOX loop does the same every second, but only for changes made
    /// in its own pass. A change made here and not forwarded is lost: the
    /// next refresh sees the channel component differ from the engine and
    /// copies the engine's old value back over the bridged component
    /// (R-65). Writes go at level 17 as "sox-logic", as in the loop.
    ///
    /// Returns the number of writes queued.
    pub fn execute_dataflow_and_forward(&mut self) -> usize {
        let mut changed = self.execute_links();
        changed.extend(self.execute_components());
        let writes = self.collect_channel_writes(&changed);
        let Some(queue) = self.channel_write_queue.clone() else {
            return 0;
        };
        self.forward_channel_releases(&queue);
        let mut queued = 0;
        for (channel_id, value) in writes {
            if queue.submit(super::write_queue::WriteJob {
                channel: channel_id,
                value: Some(value),
                level: 17,
                who: "sox-logic",
            }) {
                // Per client message, so not at info: a client could fill
                // the log. The queue counts and reports what it drops.
                tracing::debug!(channel_id, value, "SOX: logic→channel write queued (live)");
                queued += 1;
            }
        }
        queued
    }

    /// Collect channel write commands produced by logic→channel dataflow.
    ///
    /// After `execute_links` and `execute_components`, some link targets may be
    /// channel components (comp_id in [CHANNEL_COMP_BASE, channel_comp_end)).
    /// When a logic component output is wired to a channel component's writable
    /// slot (slot 6 = "out"), the value should be forwarded to the engine as a
    /// channel write so it reaches real hardware.
    ///
    /// `changed_ids` is the union of comp_ids changed by execute_links and
    /// execute_components.
    ///
    /// Returns a list of (channel_id, value) pairs to send to the engine.
    pub fn collect_channel_writes(&self, changed_ids: &[u16]) -> Vec<(u32, f64)> {
        let mut writes: Vec<(u32, f64)> = Vec::new();
        // While the engine does not answer the refresh, nothing is written
        // to a channel from the tree, whoever runs the pass (R-69).
        if self.channels_stale {
            return writes;
        }
        for &comp_id in changed_ids {
            if !self.is_channel_comp(comp_id) {
                continue;
            }
            let comp = match self.components.get(&comp_id) {
                Some(c) => c,
                None => continue,
            };
            // Extract the engine channel_id from slot 2 ("channel").
            let channel_id = match comp.slots.get(2) {
                Some(slot) => match &slot.value {
                    SlotValue::Int(id) => *id as u32,
                    _ => continue,
                },
                None => continue,
            };
            // Allow forwarding if:
            // A) A link targets slot 6 (wire from logic component), OR
            // B) This is an output channel (bridge from ConstFloat "chXXXX")
            let has_link_to_out = comp
                .links
                .iter()
                .any(|link| link.to_comp == comp_id && link.to_slot == 6);
            let is_output = self.output_channel_ids.contains(&(channel_id as i32));
            if !has_link_to_out && !is_output {
                continue;
            }
            // The engine no longer has this channel (R-66).
            if self.missing_channels.contains(&channel_id) {
                continue;
            }
            // Read the current "out" slot value (slot 6).
            let value = match comp.slots.get(6) {
                Some(slot) => match &slot.value {
                    SlotValue::Float(v) => *v as f64,
                    SlotValue::Double(v) => *v,
                    SlotValue::Int(v) => *v as f64,
                    _ => continue,
                },
                None => continue,
            };
            // Not a number: nothing is sent to an output (S-131). It is
            // logged once per change; the slot is not "changed" again
            // while it keeps the value.
            if !value.is_finite() {
                tracing::warn!(
                    comp_id,
                    channel_id,
                    "SOX: channel write not sent: the value is not a finite number"
                );
                continue;
            }
            writes.push((channel_id, value));
        }
        writes
    }
}

/// Extract a float value from a slot, coercing Int to f32 if needed.
/// Find a slot's index by its name. Use this instead of hardcoded
/// indexes for components whose `executable` Rust handler talks to
/// slots by semantic role (`in`, `out`, `in1`, ...). The manifest the
/// editor consumes can emit slots in a different order than the
/// historical Sedona "stock" ordering, so an integer index is unsafe.
fn slot_index_by_name(slots: &[VirtualSlot], name: &str) -> Option<usize> {
    slots.iter().position(|s| s.name == name)
}

fn get_float(slots: &[VirtualSlot], idx: usize) -> f32 {
    slots
        .get(idx)
        .and_then(|s| match &s.value {
            SlotValue::Float(v) => Some(*v),
            SlotValue::Int(v) => Some(*v as f32),
            _ => None,
        })
        .unwrap_or(0.0)
}

/// Extract a bool value from a slot.
fn get_bool(slots: &[VirtualSlot], idx: usize) -> bool {
    slots
        .get(idx)
        .and_then(|s| match &s.value {
            SlotValue::Bool(v) => Some(*v),
            _ => None,
        })
        .unwrap_or(false)
}

/// Extract an int value from a slot, coercing Float to i32 if needed.
fn get_int(slots: &[VirtualSlot], idx: usize) -> i32 {
    slots
        .get(idx)
        .and_then(|s| match &s.value {
            SlotValue::Int(v) => Some(*v),
            SlotValue::Float(v) => Some(*v as i32),
            _ => None,
        })
        .unwrap_or(0)
}

impl Default for ComponentTree {
    fn default() -> Self {
        Self::new()
    }
}

/// Recursively collect a component and all its descendants.
fn collect_subtree(tree: &ComponentTree, comp_id: u16, out: &mut Vec<u16>) {
    if out.contains(&comp_id) {
        return;
    }
    out.push(comp_id);
    if let Some(comp) = tree.get(comp_id) {
        for &child_id in &comp.children {
            collect_subtree(tree, child_id, out);
        }
    }
}

/// Determine the Sedona type name from channel direction.
fn channel_type_name(direction: &str) -> String {
    match direction {
        "AI" | "ao" | "AO" => "control::NumericPoint".into(),
        "DI" | "do" | "DO" => "control::BooleanPoint".into(),
        _ => "control::NumericPoint".into(),
    }
}

/// Build the slot list for a channel-mapped component.
///
/// Must match EacIo::AnalogInput manifest slot order exactly.
/// The editor reads slot values by iterating the schema's slot array — no type bytes on wire.
///
/// From EacIo-6f9da65b.xml type id="0" (AnalogInput):
///   Inherited: meta (int, config)
///   0: channelName (Buf, runtime)
///   1: channel     (int, runtime)
///   2: pointQuery  (Buf, config)
///   3: pointQuerySize (int, runtime)
///   4: pointQueryStatus (bool, runtime)
///   5: out         (float, runtime)
///   6: curStatus   (Buf, runtime)
///   7: enabled     (bool, runtime)
///   8: query       (void, action — not serialized)
/// Encode canvas position into meta slot value.
/// Meta bit layout: bits 0-3 = security, bits 16-23 = x, bits 24-31 = y
fn encode_meta_with_pos(x: u8, y: u8) -> i32 {
    0x01 | ((x as i32) << 16) | ((y as i32) << 24)
}

/// The first few ids of a list, in order, for a log line.
fn id_sample(ids: &mut [u32]) -> String {
    const SHOWN: usize = 8;
    ids.sort_unstable();
    let mut text = ids
        .iter()
        .take(SHOWN)
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    if ids.len() > SHOWN {
        text.push_str(",...");
    }
    text
}

/// The component id each channel gets in a tree built from `channels`:
/// channel id order, from `CHANNEL_COMP_BASE` (R-66). For callers that have
/// the channel list but not the tree. It matches the tree only while the
/// engine has the channels the tree was built from.
pub fn channel_comp_ids(channels: &[ChannelInfo]) -> HashMap<u32, u16> {
    let mut ids: Vec<u32> = channels.iter().map(|ch| ch.id).collect();
    ids.sort_unstable();
    ids.dedup();
    ids.into_iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let offset = u16::try_from(i).ok()?;
            Some((id, CHANNEL_COMP_BASE.checked_add(offset)?))
        })
        .collect()
}

/// Ids of the channels whose direction makes them outputs.
fn output_channel_ids_of(channels: &[ChannelInfo]) -> HashSet<i32> {
    channels
        .iter()
        .filter(|ch| {
            let d = ch.direction.to_lowercase();
            d == "out" || d == "ao" || d == "do"
        })
        .map(|ch| ch.id as i32)
        .collect()
}

fn channel_slots_with_pos(ch: &ChannelInfo, x: u8, y: u8) -> Vec<VirtualSlot> {
    let mut slots = channel_slots(ch);
    // Set canvas position in meta slot
    if let Some(meta) = slots.first_mut() {
        meta.value = SlotValue::Int(encode_meta_with_pos(x, y));
    }
    slots
}

fn channel_slots(ch: &ChannelInfo) -> Vec<VirtualSlot> {
    vec![
        // Inherited from sys::Component
        VirtualSlot {
            name: "meta".into(),
            type_id: SoxValueType::Int as u8,
            flags: SLOT_FLAG_CONFIG,
            value: SlotValue::Int(1), // default meta value (no position)
        },
        // EacIo::AnalogInput slots in manifest order
        VirtualSlot {
            name: "channelName".into(),
            type_id: SoxValueType::Buf as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Str(ch.label.clone()),
        },
        VirtualSlot {
            name: "channel".into(),
            type_id: SoxValueType::Int as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Int(ch.id as i32),
        },
        VirtualSlot {
            name: "pointQuery".into(),
            type_id: SoxValueType::Buf as u8,
            flags: SLOT_FLAG_CONFIG,
            value: SlotValue::Str(String::new()),
        },
        VirtualSlot {
            name: "pointQuerySize".into(),
            type_id: SoxValueType::Int as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Int(0),
        },
        VirtualSlot {
            name: "pointQueryStatus".into(),
            type_id: SoxValueType::Bool as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Bool(false),
        },
        VirtualSlot {
            name: "out".into(),
            type_id: SoxValueType::Float as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Float(ch.cur as f32),
        },
        VirtualSlot {
            name: "curStatus".into(),
            type_id: SoxValueType::Buf as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Str(ch.status.clone()),
        },
        VirtualSlot {
            name: "enabled".into(),
            type_id: SoxValueType::Bool as u8,
            flags: SLOT_FLAG_RUNTIME,
            value: SlotValue::Bool(ch.enabled),
        },
        // query (void, action) — not included, never serialized
    ]
}

/// How long a value is kept from a channel before the log says so. Longer
/// than a chain of links takes to settle after a start, so a healthy
/// start logs nothing.
const WITHHELD_WARN_AFTER: std::time::Duration = std::time::Duration::from_secs(15);

/// The name of the first value that is not a number, if there is one.
fn first_non_finite(values: &[(&'static str, f32)]) -> Option<&'static str> {
    values
        .iter()
        .find(|(_, value)| !value.is_finite())
        .map(|(name, _)| *name)
}

/// The most steps a timed component takes in one pass, an hour's worth.
/// A longer gap (the SOX loop did not run) is cut to this.
const MAX_CATCH_UP_STEPS: i32 = 3600;

/// How many one-second steps a timed component (DlyOn, DlyOff, Ramp,
/// UpDn) is due at `now`, and moves its `last_step` on by that many
/// seconds, so the part of a second left over counts toward the next.
///
/// These components measure seconds. Counting evaluations instead made
/// them run fast whenever a pass came early: every `/live` operation runs
/// one (R-70). The first evaluation is one step.
fn steps_due(st: &mut ComponentState, now: std::time::Instant, comp_id: u16) -> i32 {
    let Some(last) = st.last_step else {
        st.last_step = Some(now);
        return 1;
    };
    let secs = now.saturating_duration_since(last).as_secs();
    if secs == 0 {
        return 0;
    }
    if secs > MAX_CATCH_UP_STEPS as u64 {
        tracing::warn!(
            comp_id,
            gap_secs = secs,
            max_steps = MAX_CATCH_UP_STEPS,
            "SOX: timed component was not evaluated for a long time; it takes the most steps allowed, not the whole gap"
        );
        st.last_step = Some(now);
        return MAX_CATCH_UP_STEPS;
    }
    st.last_step = Some(last + std::time::Duration::from_secs(secs));
    secs as i32
}

/// Whether a component's output depends on what it held before, in its
/// own output slot or in `ComponentState`: Count (16), DlyOff (19), DlyOn
/// (20), Hysteresis (25), Ramp (44), SRLatch (48), Tstat (54), UpDn (55).
/// A new type that keeps state belongs here.
fn keeps_state(kit_id: u8, type_id: u8) -> bool {
    kit_id == 2 && matches!(type_id, 16 | 19 | 20 | 25 | 44 | 48 | 54 | 55)
}

/// A link by its ends: (from_comp, from_slot, to_comp, to_slot).
type LinkKey = (u16, u8, u16, u8);

/// Whether a slot value can be written to a channel.
/// Only a finite number: NaN and infinity never go towards an output.
fn is_channel_number(value: &SlotValue) -> bool {
    match value {
        SlotValue::Float(v) => v.is_finite(),
        SlotValue::Double(v) => v.is_finite(),
        SlotValue::Int(_) => true,
        _ => false,
    }
}

/// Whether a link may copy `value` into a slot of SOX type `type_id`.
///
/// The value has to be of the slot's own type; nothing is converted. A
/// `byte` or `short` slot holds an integer and takes one only inside its
/// range (0 to 255, 0 to 65535; both are unsigned). `Null` goes anywhere,
/// as it did before. A slot whose type id is not a SOX value type is not
/// checked.
fn link_value_fits(type_id: u8, value: &SlotValue) -> bool {
    let Some(slot_type) = SoxValueType::from_byte(type_id) else {
        return true;
    };
    match (slot_type, value) {
        // A null `bool` goes into a `bool` slot. The null of a `float` is
        // NaN and goes as a float; the integer types have no null.
        (SoxValueType::Void, _) | (SoxValueType::Bool, SlotValue::Null) => true,
        (SoxValueType::Bool, SlotValue::Bool(_)) => true,
        (SoxValueType::Byte, SlotValue::Int(v)) => u8::try_from(*v).is_ok(),
        (SoxValueType::Short, SlotValue::Int(v)) => u16::try_from(*v).is_ok(),
        (SoxValueType::Int, SlotValue::Int(_)) => true,
        (SoxValueType::Long, SlotValue::Long(_)) => true,
        (SoxValueType::Float, SlotValue::Float(_)) => true,
        (SoxValueType::Double, SlotValue::Double(_)) => true,
        (SoxValueType::Buf, SlotValue::Str(_) | SlotValue::Buf(_)) => true,
        _ => false,
    }
}

/// Equal, with NaN equal to NaN: a kept NaN is still the kept value.
fn same_value(a: &SlotValue, b: &SlotValue) -> bool {
    match (a, b) {
        (SlotValue::Float(x), SlotValue::Float(y)) if x.is_nan() && y.is_nan() => true,
        (SlotValue::Double(x), SlotValue::Double(y)) if x.is_nan() && y.is_nan() => true,
        _ => a == b,
    }
}

/// A component bridged to a channel, and which way the value goes.
#[derive(Debug, Clone, Copy)]
enum ChannelBridge {
    /// The channel's value is copied to the component's slot.
    In { channel: i32, out_slot: usize },
    /// The component's slot is copied to the channel component's `out`.
    Out { channel: i32, slot: usize },
}

/// A value kept from a channel: since when, and whether the log said so.
#[derive(Debug)]
struct Withheld {
    since: std::time::Instant,
    warned: bool,
}

/// Keep the record of values kept from channels, and log each change once:
/// a warning when one has been kept for a while, a line when it goes again.
fn note_withheld(
    record: &mut HashMap<(u16, u16), Withheld>,
    now: &HashSet<(u16, u16)>,
    what: &str,
) {
    record.retain(|key, entry| {
        if now.contains(key) {
            return true;
        }
        if entry.warned {
            tracing::info!(
                from_comp = key.0,
                channel_comp = key.1,
                what,
                "SOX: channel write is no longer withheld"
            );
        }
        false
    });
    for key in now {
        let entry = record.entry(*key).or_insert_with(|| Withheld {
            since: std::time::Instant::now(),
            warned: false,
        });
        if !entry.warned && entry.since.elapsed() >= WITHHELD_WARN_AFTER {
            entry.warned = true;
            tracing::warn!(
                from_comp = key.0,
                channel_comp = key.1,
                what,
                "SOX: channel write withheld: the value rests on an input that has had no reading since this start"
            );
        }
    }
}

/// The `out` value of a channel component, if the channel vouches for it.
///
/// A channel that is not `ok` (fault, down, disabled, stale, unknown)
/// carries 0.0 or an old reading in `out`. That is not a measurement, so
/// nothing that feeds logic or an output may take it (R-64). A missing or
/// non-text status is not `ok`. `Err` says why, for the log.
fn usable_channel_value(ch: &VirtualComponent) -> Result<SlotValue, String> {
    let status = match ch.slots.get(7).map(|s| &s.value) {
        Some(SlotValue::Str(s)) => s.as_str(),
        _ => "",
    };
    match ch.slots.get(6).map(|s| &s.value) {
        None => Err("no value slot".to_string()),
        Some(_) if status_to_int(status) != 0 => Err(format!("status {status:?}")),
        Some(SlotValue::Float(v)) if !v.is_finite() => Err("value is not finite".to_string()),
        Some(SlotValue::Double(v)) if !v.is_finite() => Err("value is not finite".to_string()),
        Some(v) => Ok(v.clone()),
    }
}

/// Compare two slot vectors for value equality.
fn slots_differ(a: &[VirtualSlot], b: &[VirtualSlot]) -> bool {
    if a.len() != b.len() {
        return true;
    }
    for (sa, sb) in a.iter().zip(b.iter()) {
        if sa.value != sb.value {
            return true;
        }
    }
    false
}

/// Convert a channel status string to an integer code.
///
/// Sedona uses integer status codes: 0=ok, 1=fault, 2=down, 3=disabled, 4=stale.
pub fn status_to_int(status: &str) -> i32 {
    match status {
        "ok" | "Ok" | "OK" => 0,
        "fault" | "Fault" | "FAULT" => 1,
        "down" | "Down" | "DOWN" => 2,
        "disabled" | "Disabled" | "DISABLED" => 3,
        "stale" | "Stale" | "STALE" => 4,
        _ => 1, // unknown -> fault
    }
}

/// Convert an integer status code back to a string.
#[allow(dead_code)]
pub fn int_to_status(code: i32) -> &'static str {
    match code {
        0 => "ok",
        1 => "fault",
        2 => "down",
        3 => "disabled",
        4 => "stale",
        _ => "fault",
    }
}

// ---- Encode a slot in the width its type has on the wire ----

/// The most bytes a Buf can say it has: its length is two bytes.
const MAX_BUF_ON_WIRE: usize = u16::MAX as usize;

/// The whole number in a value; 0 when it holds none.
fn whole_number(value: &SlotValue) -> i64 {
    match value {
        SlotValue::Int(v) => i64::from(*v),
        SlotValue::Long(v) => *v,
        SlotValue::Bool(v) => i64::from(*v),
        // `as` saturates and maps NaN to 0.
        SlotValue::Float(v) => *v as i64,
        SlotValue::Double(v) => *v as i64,
        SlotValue::Str(_) | SlotValue::Buf(_) | SlotValue::Null => 0,
    }
}

/// The number in a value as a double; NaN, Sedona's null, when it holds none.
fn real_number(value: &SlotValue) -> f64 {
    match value {
        SlotValue::Float(v) => f64::from(*v),
        SlotValue::Double(v) => *v,
        SlotValue::Int(v) => f64::from(*v),
        SlotValue::Long(v) => *v as f64,
        SlotValue::Bool(v) => f64::from(u8::from(*v)),
        SlotValue::Str(_) | SlotValue::Buf(_) | SlotValue::Null => f64::NAN,
    }
}

/// The bytes of a slot's value in the form of the slot's type; `None` for a
/// type with no form of its own (`void`, unknown).
///
/// A client decodes a frame by the types of the slots, not by what they
/// hold. A value written in its own form (a float in a `double` slot, a
/// number in a `bool` slot, a null as no bytes) made the client read every
/// later slot from the wrong place (R-83, S-129, S-131). So the width and
/// the form are always those of the slot's type and the value is turned
/// into it:
/// - `bool`: 0 or 1; 2, Sedona's null bool, for a null or a number that is
///   not one;
/// - `byte`, `short`: the whole number cut to the width (they are held as
///   `SlotValue::Int`);
/// - `int`: the whole number, held at the ends of the range;
/// - `long`: the whole number;
/// - `float`, `double`: the number; NaN, Sedona's null, when there is none;
/// - `Buf`: the bytes or the text, cut to what its two-byte length can say;
///   empty for anything else.
///
/// A value with no number in it is written as 0 in the whole-number types.
fn typed_bytes(slot: &VirtualSlot) -> Option<Vec<u8>> {
    let value = &slot.value;
    Some(match SoxValueType::from_byte(slot.type_id)? {
        SoxValueType::Void => return None,
        SoxValueType::Bool => vec![match value {
            SlotValue::Bool(v) => u8::from(*v),
            SlotValue::Int(v) => u8::from(*v != 0),
            SlotValue::Long(v) => u8::from(*v != 0),
            SlotValue::Float(v) if !v.is_nan() => u8::from(*v != 0.0),
            SlotValue::Double(v) if !v.is_nan() => u8::from(*v != 0.0),
            // Not a number at all: the null bool.
            SlotValue::Float(_)
            | SlotValue::Double(_)
            | SlotValue::Null
            | SlotValue::Str(_)
            | SlotValue::Buf(_) => 2,
        }],
        SoxValueType::Byte => vec![whole_number(value) as u8],
        SoxValueType::Short => (whole_number(value) as u16).to_be_bytes().to_vec(),
        SoxValueType::Int => {
            let number = whole_number(value);
            i32::try_from(number)
                .unwrap_or(if number < 0 { i32::MIN } else { i32::MAX })
                .to_be_bytes()
                .to_vec()
        }
        SoxValueType::Long => whole_number(value).to_be_bytes().to_vec(),
        SoxValueType::Float => match value {
            SlotValue::Float(v) => v.to_be_bytes().to_vec(),
            other => (real_number(other) as f32).to_be_bytes().to_vec(),
        },
        SoxValueType::Double => real_number(value).to_be_bytes().to_vec(),
        // The length is two bytes. Longer content is cut to what the length
        // can say: written whole under a length that had wrapped, it made
        // the client read every later slot from the wrong place.
        SoxValueType::Buf => match value {
            // Text: u2 size (with the terminator) + bytes + 0x00.
            SlotValue::Str(text) => {
                let content = text.as_bytes();
                let content = content.get(..MAX_BUF_ON_WIRE - 1).unwrap_or(content);
                let mut bytes = Vec::with_capacity(content.len() + 3);
                bytes.extend_from_slice(&((content.len() + 1) as u16).to_be_bytes());
                bytes.extend_from_slice(content);
                bytes.push(0);
                bytes
            }
            SlotValue::Buf(content) => {
                let content = content.get(..MAX_BUF_ON_WIRE).unwrap_or(content);
                let mut bytes = Vec::with_capacity(content.len() + 2);
                bytes.extend_from_slice(&(content.len() as u16).to_be_bytes());
                bytes.extend_from_slice(content);
                bytes
            }
            // An empty Buf: its two-byte length.
            _ => vec![0; 2],
        },
    })
}

/// Encode a slot's value into the response payload, by the slot's type.
pub fn encode_slot(resp: &mut SoxResponse, slot: &VirtualSlot) {
    match typed_bytes(slot) {
        Some(bytes) => {
            resp.write_bytes(&bytes);
        }
        None => encode_slot_value(resp, &slot.value),
    }
}

/// Encode a slot's value into a raw byte vector, by the slot's type.
pub fn encode_slot_raw(buf: &mut Vec<u8>, slot: &VirtualSlot) {
    match typed_bytes(slot) {
        Some(bytes) => buf.extend_from_slice(&bytes),
        None => encode_slot_value_raw(buf, &slot.value),
    }
}

// ---- Encode slot value into a SoxResponse ----

/// Encode a slot value into the response payload.
pub fn encode_slot_value(resp: &mut SoxResponse, value: &SlotValue) {
    match value {
        SlotValue::Bool(v) => {
            resp.write_u8(if *v { 1 } else { 0 });
        }
        SlotValue::Int(v) => {
            resp.write_i32(*v);
        }
        SlotValue::Long(v) => {
            resp.payload.extend_from_slice(&v.to_be_bytes());
        }
        SlotValue::Float(v) => {
            resp.write_f32(*v);
        }
        SlotValue::Double(v) => {
            resp.write_f64(*v);
        }
        SlotValue::Str(v) => {
            // Sedona Str binary format: u2 size (including null) + chars + 0x00
            let bytes = v.as_bytes();
            resp.write_u16((bytes.len() + 1) as u16); // size includes null terminator
            resp.write_bytes(bytes);
            resp.write_u8(0x00); // null terminator
        }
        SlotValue::Buf(v) => {
            resp.write_u16(v.len() as u16);
            resp.write_bytes(v);
        }
        SlotValue::Null => {
            // No payload for void/null.
        }
    }
}

/// Encode a slot value directly into a raw byte vector (for COV events).
///
/// Sedona property values on the wire: no type prefix, just the value bytes.
/// Buf/Str properties use u2 length + bytes (NOT null-terminated).
pub fn encode_slot_value_raw(buf: &mut Vec<u8>, value: &SlotValue) {
    match value {
        SlotValue::Bool(v) => buf.push(if *v { 1 } else { 0 }),
        SlotValue::Int(v) => buf.extend_from_slice(&v.to_be_bytes()),
        SlotValue::Long(v) => buf.extend_from_slice(&v.to_be_bytes()),
        SlotValue::Float(v) => buf.extend_from_slice(&v.to_be_bytes()),
        SlotValue::Double(v) => buf.extend_from_slice(&v.to_be_bytes()),
        SlotValue::Str(s) => {
            // Sedona Str binary format: u2 size (including null) + chars + 0x00
            let bytes = s.as_bytes();
            buf.extend_from_slice(&((bytes.len() + 1) as u16).to_be_bytes());
            buf.extend_from_slice(bytes);
            buf.push(0x00); // null terminator
        }
        SlotValue::Buf(v) => {
            buf.extend_from_slice(&(v.len() as u16).to_be_bytes());
            buf.extend_from_slice(v);
        }
        SlotValue::Null => {} // void — no bytes
    }
}

/// Decode a slot value from a SoxReader given a type ID.
pub fn decode_slot_value(reader: &mut SoxReader<'_>, type_id: u8) -> Option<SlotValue> {
    match type_id {
        // 2 is Sedona's null bool; it was read as `true` (S-129).
        t if t == SoxValueType::Bool as u8 => reader.read_u8().map(|v| match v {
            2 => SlotValue::Null,
            v => SlotValue::Bool(v != 0),
        }),
        t if t == SoxValueType::Int as u8 => reader.read_i32().map(SlotValue::Int),
        t if t == SoxValueType::Long as u8 => {
            // Read 8 bytes for i64
            if reader.remaining() >= 8 {
                let bytes = reader.read_bytes(8)?;
                let v = i64::from_be_bytes(bytes.try_into().ok()?);
                Some(SlotValue::Long(v))
            } else {
                None
            }
        }
        t if t == SoxValueType::Float as u8 => reader.read_f32().map(SlotValue::Float),
        t if t == SoxValueType::Double as u8 => reader.read_f64().map(SlotValue::Double),
        t if t == SoxValueType::Buf as u8 => {
            let len = reader.read_u16()? as usize;
            let bytes = reader.read_bytes(len)?;
            Some(SlotValue::Buf(bytes.to_vec()))
        }
        // Treat Byte/Short as Int for simplicity
        t if t == SoxValueType::Byte as u8 => reader.read_u8().map(|v| SlotValue::Int(v as i32)),
        t if t == SoxValueType::Short as u8 => reader.read_u16().map(|v| SlotValue::Int(v as i32)),
        _ => Some(SlotValue::Null),
    }
}

// ---- Kit definitions ----

/// Kit info for readSchema/readVersion responses.
#[derive(Debug, Clone)]
pub struct KitInfo {
    pub name: &'static str,
    pub checksum: u32,
    pub version: &'static str,
}

/// Default kit list matching the EacIo Sedona application (from shaystack/app/app.sax).
/// Checksums extracted from kit filenames on device (name-CHECKSUM-version.kit).
pub const DEFAULT_KITS: &[KitInfo] = &[
    KitInfo {
        name: "sys",
        checksum: 0xd3984c51,
        version: "1.2.28",
    },
    KitInfo {
        name: "EacIo",
        checksum: 0x6f9da65b,
        version: "1.2.30",
    },
    KitInfo {
        name: "control",
        checksum: 0x808b7db3,
        version: "1.2.28",
    },
    KitInfo {
        name: "driver",
        checksum: 0xb4cc82ce,
        version: "1.2.28",
    },
    KitInfo {
        name: "func",
        checksum: 0x821b7396,
        version: "1.2.28",
    },
    KitInfo {
        name: "hvac",
        checksum: 0x7264c67c,
        version: "1.2.28",
    },
    KitInfo {
        name: "inet",
        checksum: 0x25648ba7,
        version: "1.2.28",
    },
    KitInfo {
        name: "logic",
        checksum: 0x9fe95ce1,
        version: "1.2.28",
    },
    KitInfo {
        name: "math",
        checksum: 0xc22b255c,
        version: "1.2.28",
    },
    KitInfo {
        name: "platUnix",
        checksum: 0x751711ab,
        version: "1.2.28",
    },
    KitInfo {
        name: "pricomp",
        checksum: 0xb5cd6698,
        version: "1.2.28",
    },
    KitInfo {
        name: "shaystack",
        checksum: 0xedf7a27c,
        version: "1.2",
    },
    KitInfo {
        name: "sox",
        checksum: 0x397a84dd,
        version: "1.2.28",
    },
    KitInfo {
        name: "types",
        checksum: 0x10936551,
        version: "1.2.28",
    },
    KitInfo {
        name: "web",
        checksum: 0x0d0dd007,
        version: "1.2.29",
    },
];

// ---- Manifest database ----

/// A slot definition parsed from a kit manifest XML.
#[derive(Debug, Clone)]
pub struct ManifestSlot {
    pub name: String,
    pub type_id: u8,
    pub flags: u8,
    pub default_value: SlotValue,
}

/// Database of all component types and their slots, parsed from kit manifest XML files.
///
/// Maps `(kit_index, type_id)` to the full slot list (including inherited `meta` slot).
/// This replaces the hardcoded `default_slots_for_type` function.
#[derive(Debug, Clone, Default)]
pub struct ManifestDb {
    /// (kit_index, type_id) -> ordered list of slots for that component type.
    types: HashMap<(u8, u8), Vec<ManifestSlot>>,
    /// (kit_index, type_name) -> type_id for resolving base type inheritance.
    type_name_lookup: HashMap<(u8, String), u8>,
}

impl ManifestDb {
    /// Create an empty manifest database.
    pub fn new() -> Self {
        Self {
            types: HashMap::new(),
            type_name_lookup: HashMap::new(),
        }
    }

    /// Load manifest XML files from a directory.
    ///
    /// For each kit in `DEFAULT_KITS`, looks for `{manifests_dir}/{kit_name}/{kit_name}-{checksum}.xml`
    /// or `{manifests_dir}/{kit_name}.xml` (flat layout). Missing files are silently skipped
    /// (the hardcoded fallback in `default_slots_for_type` will be used instead).
    ///
    /// On the BeagleBone: `/home/eacio/sandstar/etc/manifests/`
    /// In the repo:       `SedonaRepo/.../manifests/`
    pub fn load(manifests_dir: &str) -> Self {
        let mut db = Self::new();
        let dir = Path::new(manifests_dir);

        for (kit_index, kit) in DEFAULT_KITS.iter().enumerate() {
            let kit_index = kit_index as u8;
            // Try subdirectory layout first: {dir}/{kitName}/{kitName}-{checksum}.xml
            let subdir_path = dir
                .join(kit.name)
                .join(format!("{}-{:08x}.xml", kit.name, kit.checksum));
            // Then flat layout: {dir}/{kitName}.xml
            let flat_path = dir.join(format!("{}.xml", kit.name));
            // Also try flat with checksum: {dir}/{kitName}-{checksum}.xml
            let flat_checksum_path = dir.join(format!("{}-{:08x}.xml", kit.name, kit.checksum));

            let xml_path = if subdir_path.exists() {
                subdir_path
            } else if flat_path.exists() {
                flat_path
            } else if flat_checksum_path.exists() {
                flat_checksum_path
            } else {
                tracing::debug!(
                    kit = kit.name,
                    "manifest XML not found, using hardcoded fallback"
                );
                continue;
            };

            match std::fs::read_to_string(&xml_path) {
                Ok(xml) => {
                    let count = db.parse_kit_manifest(&xml, kit_index);
                    tracing::info!(
                        kit = kit.name,
                        kit_index,
                        types = count,
                        path = %xml_path.display(),
                        "loaded manifest"
                    );
                }
                Err(e) => {
                    tracing::warn!(
                        kit = kit.name,
                        path = %xml_path.display(),
                        err = %e,
                        "failed to read manifest XML"
                    );
                }
            }
        }

        // Register custom ChannelRead type (EacIo kit, type 100)
        // This allows users to bridge real sensor values into control logic
        db.types.insert(
            (1, 100),
            vec![
                ManifestSlot {
                    name: "meta".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: SLOT_FLAG_CONFIG,
                    default_value: SlotValue::Int(1),
                },
                ManifestSlot {
                    name: "channelId".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: SLOT_FLAG_CONFIG,
                    default_value: SlotValue::Int(0),
                },
                ManifestSlot {
                    name: "out".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_RUNTIME,
                    default_value: SlotValue::Float(0.0),
                },
                ManifestSlot {
                    name: "status".into(),
                    type_id: SoxValueType::Buf as u8,
                    flags: SLOT_FLAG_RUNTIME,
                    default_value: SlotValue::Str(String::new()),
                },
            ],
        );
        db.type_name_lookup
            .insert((1, "ChannelRead".to_string()), 100);

        // Register hardcoded control types so the palette works even without manifest XMLs.
        // Only insert if not already loaded from a manifest file (manifests take priority).
        let hardcoded_types: Vec<(u8, u8, &str, Vec<ManifestSlot>)> = vec![
            (
                2,
                14,
                "ConstFloat",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "set".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "setNull".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                ],
            ),
            (
                2,
                15,
                "ConstInt",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "set".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Int(0),
                    },
                ],
            ),
            (
                2,
                13,
                "ConstBool",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "setTrue".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                    ManifestSlot {
                        name: "setFalse".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                    ManifestSlot {
                        name: "setNull".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                ],
            ),
            (
                2,
                3,
                "Add2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                49,
                "Sub2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                37,
                "Mul2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                18,
                "Div2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "div0".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                56,
                "WriteBool",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "setTrue".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                    ManifestSlot {
                        name: "setFalse".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                    ManifestSlot {
                        name: "setNull".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                ],
            ),
            (
                2,
                57,
                "WriteFloat",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "set".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "setNull".into(),
                        type_id: SoxValueType::Void as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Null,
                    },
                ],
            ),
            (
                2,
                58,
                "WriteInt",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "set".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_ACTION,
                        default_value: SlotValue::Int(0),
                    },
                ],
            ),
            // --- 4-input Arithmetic ---
            (
                2,
                4,
                "Add4",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in3".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in4".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                50,
                "Sub4",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in3".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in4".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                38,
                "Mul4",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in3".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in4".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            // --- Unary Math ---
            (
                2,
                39,
                "Neg",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                23,
                "FloatOffset",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "offset".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                34,
                "Max",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                35,
                "Min",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                32,
                "Limiter",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "lowLmt".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "highLmt".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(100.0),
                    },
                ],
            ),
            (
                2,
                47,
                "Round",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "decimalPlaces".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(2),
                    },
                ],
            ),
            // --- Boolean Logic ---
            (
                2,
                5,
                "And2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                6,
                "And4",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in3".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in4".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                42,
                "Or2",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                43,
                "Or4",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in3".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in4".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                40,
                "Not",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                59,
                "Xor",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            // --- Comparator ---
            (
                2,
                12,
                "Cmpr",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "xgy".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "xey".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "xly".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "x".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "y".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            // --- Type Conversion ---
            (
                2,
                10,
                "B2P",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                22,
                "F2I",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                26,
                "I2F",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                ],
            ),
            // --- Multiplexers / Switches ---
            (
                2,
                1,
                "ASW",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "sel".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            (
                2,
                11,
                "BSW",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "sel".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                28,
                "ISW",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "sel".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in1".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "in2".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                ],
            ),
            // --- Hysteresis / Latches ---
            (
                2,
                25,
                "Hysteresis",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "rising".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(75.0),
                    },
                    ManifestSlot {
                        name: "falling".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(70.0),
                    },
                ],
            ),
            (
                2,
                48,
                "SRLatch",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "set".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "reset".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            (
                2,
                46,
                "Reset",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "inLow".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "inHigh".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(100.0),
                    },
                    ManifestSlot {
                        name: "outLow".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "outHigh".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(100.0),
                    },
                ],
            ),
            // --- Sequencer ---
            (
                2,
                31,
                "LSeq",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "numStages".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(4),
                    },
                    ManifestSlot {
                        name: "rampTime".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                ],
            ),
            // --- Stateful: Timers ---
            (
                2,
                20,
                "DlyOn",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "delay".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(5.0),
                    },
                ],
            ),
            (
                2,
                19,
                "DlyOff",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "delay".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(5.0),
                    },
                ],
            ),
            (
                2,
                16,
                "Count",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Int(0),
                    },
                    ManifestSlot {
                        name: "in".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "preset".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(0),
                    },
                ],
            ),
            (
                2,
                44,
                "Ramp",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "min".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "max".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(100.0),
                    },
                    ManifestSlot {
                        name: "step".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(1.0),
                    },
                ],
            ),
            // --- Tstat (Thermostat with deadband) ---
            (
                2,
                54,
                "Tstat",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "diff".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(2.0),
                    },
                    ManifestSlot {
                        name: "isHeating".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Bool(true),
                    },
                    ManifestSlot {
                        name: "sp".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(72.0),
                    },
                    ManifestSlot {
                        name: "cv".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "raise".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "lower".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                ],
            ),
            // --- UpDn (Up/down accumulator) ---
            (
                2,
                55,
                "UpDn",
                vec![
                    ManifestSlot {
                        name: "meta".into(),
                        type_id: SoxValueType::Int as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Int(1),
                    },
                    ManifestSlot {
                        name: "out".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "up".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "dn".into(),
                        type_id: SoxValueType::Bool as u8,
                        flags: SLOT_FLAG_RUNTIME,
                        default_value: SlotValue::Bool(false),
                    },
                    ManifestSlot {
                        name: "step".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(1.0),
                    },
                    ManifestSlot {
                        name: "min".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(0.0),
                    },
                    ManifestSlot {
                        name: "max".into(),
                        type_id: SoxValueType::Float as u8,
                        flags: SLOT_FLAG_CONFIG,
                        default_value: SlotValue::Float(100.0),
                    },
                ],
            ),
        ];
        for (kit_id, type_id, type_name, slots) in hardcoded_types {
            if let std::collections::hash_map::Entry::Vacant(e) = db.types.entry((kit_id, type_id))
            {
                e.insert(slots);
                db.type_name_lookup
                    .insert((kit_id, type_name.to_string()), type_id);
            }
        }

        tracing::info!(total_types = db.types.len(), "ManifestDb loaded");
        db
    }

    /// Parse a single kit manifest XML and insert types into the database.
    /// Returns the number of types parsed.
    fn parse_kit_manifest(&mut self, xml: &str, kit_index: u8) -> usize {
        use quick_xml::events::Event;
        use quick_xml::Reader;

        let mut reader = Reader::from_str(xml);
        // Text is not read here; a `&` in it that starts no reference is
        // skipped with the rest of the text, as before quick-xml 0.38.
        // Refused, it would end the manifest and lose the types after it.
        reader.config_mut().allow_dangling_amp = true;
        let mut count = 0;

        // Track current type being parsed
        let mut current_type_id: Option<u8> = None;
        let mut current_base: Option<String> = None;
        let mut current_slots: Vec<ManifestSlot> = Vec::new();

        loop {
            let event = reader.read_event();
            // Determine if this is a self-closing element (no End event will follow)
            let is_empty = matches!(&event, Ok(Event::Empty(_)));

            match event {
                Ok(Event::Start(ref e)) | Ok(Event::Empty(ref e)) => {
                    let local_name = e.local_name();
                    let tag = std::str::from_utf8(local_name.as_ref()).unwrap_or("");

                    if tag == "type" {
                        // Starting a new type definition
                        let mut id: Option<u8> = None;
                        let mut base: Option<String> = None;
                        let mut type_name = String::new();

                        for attr in e.attributes().flatten() {
                            let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
                            let val = std::str::from_utf8(&attr.value).unwrap_or("");
                            match key {
                                "id" => id = val.parse().ok(),
                                "base" => base = Some(val.to_string()),
                                "name" => type_name = val.to_string(),
                                _ => {}
                            }
                        }

                        if let Some(type_id) = id {
                            // Register name → type_id for base type resolution
                            if !type_name.is_empty() {
                                self.type_name_lookup
                                    .insert((kit_index, type_name), type_id);
                            }
                            // Flush previous type if any
                            if let Some(prev_type_id) = current_type_id.take() {
                                self.insert_type(
                                    kit_index,
                                    prev_type_id,
                                    &current_base,
                                    &current_slots,
                                );
                                count += 1;
                            }
                            current_type_id = Some(type_id);
                            current_base = base;
                            current_slots.clear();

                            // Self-closing <type .../> has no slots, flush immediately
                            if is_empty {
                                self.insert_type(kit_index, type_id, &current_base, &current_slots);
                                count += 1;
                                current_type_id = None;
                                current_base = None;
                            }
                        }
                    }

                    if tag == "slot" && current_type_id.is_some() {
                        // Parse slot attributes
                        let mut name = String::new();
                        let mut slot_type = String::new();
                        let mut flags_str = String::new();
                        let mut default_str: Option<String> = None;

                        for attr in e.attributes().flatten() {
                            let key = std::str::from_utf8(attr.key.as_ref()).unwrap_or("");
                            let val = std::str::from_utf8(&attr.value).unwrap_or("");
                            match key {
                                "name" => name = val.to_string(),
                                "type" => slot_type = val.to_string(),
                                "flags" => flags_str = val.to_string(),
                                "default" => default_str = Some(val.to_string()),
                                _ => {}
                            }
                        }

                        let type_id = sedona_type_to_sox(&slot_type);
                        let flags = sedona_flags_to_slot_flags(&flags_str);
                        let default_value = parse_default_value(type_id, default_str.as_deref());

                        current_slots.push(ManifestSlot {
                            name,
                            type_id,
                            flags,
                            default_value,
                        });
                    }
                }
                Ok(Event::End(ref e)) => {
                    let local_name = e.local_name();
                    let tag = std::str::from_utf8(local_name.as_ref()).unwrap_or("");
                    if tag == "type" {
                        // Flush current type
                        if let Some(type_id) = current_type_id.take() {
                            self.insert_type(kit_index, type_id, &current_base, &current_slots);
                            count += 1;
                        }
                        current_base = None;
                        current_slots.clear();
                    }
                }
                Ok(Event::Eof) => break,
                Err(e) => {
                    tracing::warn!(kit_index, err = %e, "XML parse error in manifest");
                    break;
                }
                _ => {}
            }
        }

        // Flush any remaining type
        if let Some(type_id) = current_type_id {
            self.insert_type(kit_index, type_id, &current_base, &current_slots);
            count += 1;
        }

        count
    }

    /// Insert a parsed type into the database, prepending inherited `meta` slot
    /// for types that extend `sys::Component`.
    fn insert_type(
        &mut self,
        kit_index: u8,
        type_id: u8,
        base: &Option<String>,
        own_slots: &[ManifestSlot],
    ) {
        let mut slots = Vec::new();

        let has_base = base.as_ref().is_some_and(|b| !b.is_empty());
        if has_base {
            // Resolve parent type slots by looking up the base type in the manifest DB.
            // e.g., Add4 base="control::Add2" → inherit Add2's slots (meta, out, in1, in2)
            if let Some(base_str) = base.as_ref() {
                if let Some(parent_slots) = self.resolve_base_slots(base_str, kit_index) {
                    slots.extend(parent_slots);
                } else {
                    // Fallback: just prepend meta if parent not found
                    let has_meta = own_slots.iter().any(|s| s.name == "meta");
                    if !has_meta {
                        slots.push(ManifestSlot {
                            name: "meta".into(),
                            type_id: SoxValueType::Int as u8,
                            flags: SLOT_FLAG_CONFIG,
                            default_value: SlotValue::Int(1),
                        });
                    }
                }
            }
        }

        // Append own slots, skipping any that were already inherited from parent
        for slot in own_slots {
            if !slots.iter().any(|s| s.name == slot.name) {
                slots.push(slot.clone());
            }
        }
        self.types.insert((kit_index, type_id), slots);
    }

    /// Resolve base type slots from a "kit::Type" string like "control::Add2".
    fn resolve_base_slots(&self, base: &str, _current_kit: u8) -> Option<Vec<ManifestSlot>> {
        let parts: Vec<&str> = base.split("::").collect();
        if parts.len() != 2 {
            return None;
        }
        let kit_name = parts[0];
        let type_name = parts[1];

        let kit_idx = DEFAULT_KITS.iter().position(|k| k.name == kit_name)? as u8;
        let tid = self
            .type_name_lookup
            .get(&(kit_idx, type_name.to_string()))?;
        self.types.get(&(kit_idx, *tid)).cloned()
    }

    /// Look up the slot schema for a component type.
    ///
    /// Returns `None` if no manifest was loaded for this (kit_id, type_id).
    /// Make a type known to the manifest, with no slot details (tests).
    #[cfg(test)]
    pub(crate) fn know_type_for_test(&mut self, kit_id: u8, type_id: u8) {
        self.types.entry((kit_id, type_id)).or_default();
    }

    pub fn get_slots(&self, kit_id: u8, type_id: u8) -> Option<&Vec<ManifestSlot>> {
        self.types.get(&(kit_id, type_id))
    }

    /// Get the total number of types in the database.
    pub fn type_count(&self) -> usize {
        self.types.len()
    }

    /// Iterate over all (kit_id, type_id) -> slots entries.
    pub fn all_types(&self) -> impl Iterator<Item = (&(u8, u8), &Vec<ManifestSlot>)> {
        self.types.iter()
    }

    /// Look up a type name by (kit_index, type_id).
    ///
    /// Reverse lookup through `type_name_lookup`.
    pub fn type_name(&self, kit_id: u8, type_id: u8) -> Option<String> {
        for ((k, name), &tid) in &self.type_name_lookup {
            if *k == kit_id && tid == type_id {
                return Some(name.clone());
            }
        }
        None
    }

    /// Convert manifest slots to virtual slots (with default values).
    pub fn slots_to_virtual(slots: &[ManifestSlot]) -> Vec<VirtualSlot> {
        slots
            .iter()
            .map(|ms| VirtualSlot {
                name: ms.name.clone(),
                type_id: ms.type_id,
                flags: ms.flags,
                value: ms.default_value.clone(),
            })
            .collect()
    }
}

/// Map a Sedona type string from manifest XML to a SOX value type ID.
fn sedona_type_to_sox(sedona_type: &str) -> u8 {
    match sedona_type {
        "int" => SoxValueType::Int as u8,
        "float" => SoxValueType::Float as u8,
        "bool" => SoxValueType::Bool as u8,
        "void" => SoxValueType::Void as u8,
        "sys::Buf" => SoxValueType::Buf as u8,
        "byte" => SoxValueType::Byte as u8,
        "short" => SoxValueType::Short as u8,
        "long" => SoxValueType::Long as u8,
        "double" => SoxValueType::Double as u8,
        // Unknown types default to Int (safest for unknown wire format)
        _ => SoxValueType::Int as u8,
    }
}

/// Map Sedona flag characters from manifest XML to slot flag bitmask.
///
/// - 'c' = config (0x01)
/// - 'a' = action (0x02)
/// - 's' = string display hint (affects Buf rendering, not flag bits)
/// - 'o' = operator
/// - no 'c' or 'a' = runtime (0x04)
fn sedona_flags_to_slot_flags(flags_str: &str) -> u8 {
    let mut flags: u8 = 0;
    if flags_str.contains('c') {
        flags |= SLOT_FLAG_CONFIG;
    }
    if flags_str.contains('a') {
        flags |= SLOT_FLAG_ACTION;
    }
    if flags_str.contains('o') {
        flags |= SLOT_FLAG_OPERATOR;
    }
    // If neither config nor action, it's a runtime slot
    if flags & (SLOT_FLAG_CONFIG | SLOT_FLAG_ACTION) == 0 {
        flags |= SLOT_FLAG_RUNTIME;
    }
    flags
}

/// Parse a default value string from manifest XML into a `SlotValue`.
fn parse_default_value(type_id: u8, default_str: Option<&str>) -> SlotValue {
    match default_str {
        None => default_for_type(type_id),
        Some("") => {
            // Empty default: for Buf/Str types means empty string, otherwise zero
            if type_id == SoxValueType::Buf as u8 {
                SlotValue::Str(String::new())
            } else {
                default_for_type(type_id)
            }
        }
        Some(s) => match type_id {
            t if t == SoxValueType::Bool as u8 => SlotValue::Bool(s == "true" || s == "1"),
            t if t == SoxValueType::Int as u8 => SlotValue::Int(s.parse().unwrap_or(0)),
            t if t == SoxValueType::Float as u8 => SlotValue::Float(s.parse().unwrap_or(0.0)),
            t if t == SoxValueType::Double as u8 => SlotValue::Double(s.parse().unwrap_or(0.0)),
            t if t == SoxValueType::Long as u8 => SlotValue::Long(s.parse().unwrap_or(0)),
            t if t == SoxValueType::Byte as u8 || t == SoxValueType::Short as u8 => {
                SlotValue::Int(s.parse().unwrap_or(0))
            }
            t if t == SoxValueType::Buf as u8 => SlotValue::Str(s.to_string()),
            t if t == SoxValueType::Void as u8 => SlotValue::Null,
            _ => default_for_type(type_id),
        },
    }
}

/// Return the zero/default value for a given SOX type.
fn default_for_type(type_id: u8) -> SlotValue {
    match type_id {
        t if t == SoxValueType::Bool as u8 => SlotValue::Bool(false),
        t if t == SoxValueType::Int as u8 => SlotValue::Int(0),
        t if t == SoxValueType::Float as u8 => SlotValue::Float(0.0),
        t if t == SoxValueType::Double as u8 => SlotValue::Double(0.0),
        t if t == SoxValueType::Long as u8 => SlotValue::Long(0),
        t if t == SoxValueType::Byte as u8 => SlotValue::Int(0),
        t if t == SoxValueType::Short as u8 => SlotValue::Int(0),
        t if t == SoxValueType::Buf as u8 => SlotValue::Str(String::new()),
        _ => SlotValue::Null,
    }
}

// ---- Subscription manager ----

/// Manages SOX COV (change-of-value) subscriptions.
///
/// Maps component IDs to the set of sessions watching them.
pub struct SubscriptionManager {
    /// comp_id -> set of session_ids watching this component.
    subscriptions: HashMap<u16, HashSet<u16>>,
    /// session_id -> set of comp_ids this session is watching.
    by_session: HashMap<u16, HashSet<u16>>,
}

impl SubscriptionManager {
    pub fn new() -> Self {
        Self {
            subscriptions: HashMap::new(),
            by_session: HashMap::new(),
        }
    }

    /// Drop every subscription to a component that no longer exists, so a
    /// later component that gets the same id does not inherit its watchers.
    pub fn forget_component(&mut self, comp_id: u16) {
        if let Some(sessions) = self.subscriptions.remove(&comp_id) {
            for session_id in sessions {
                if let Some(comps) = self.by_session.get_mut(&session_id) {
                    comps.remove(&comp_id);
                }
            }
        }
    }

    /// Subscribe a session to a component's COV events.
    pub fn subscribe(&mut self, session_id: u16, comp_id: u16) {
        self.subscriptions
            .entry(comp_id)
            .or_default()
            .insert(session_id);
        self.by_session
            .entry(session_id)
            .or_default()
            .insert(comp_id);
    }

    /// Unsubscribe a session from a component.
    pub fn unsubscribe(&mut self, session_id: u16, comp_id: u16) {
        if let Some(sessions) = self.subscriptions.get_mut(&comp_id) {
            sessions.remove(&session_id);
            if sessions.is_empty() {
                self.subscriptions.remove(&comp_id);
            }
        }
        if let Some(comps) = self.by_session.get_mut(&session_id) {
            comps.remove(&comp_id);
            if comps.is_empty() {
                self.by_session.remove(&session_id);
            }
        }
    }

    /// Unsubscribe a session from all components (session teardown).
    pub fn unsubscribe_all(&mut self, session_id: u16) {
        if let Some(comps) = self.by_session.remove(&session_id) {
            for comp_id in comps {
                if let Some(sessions) = self.subscriptions.get_mut(&comp_id) {
                    sessions.remove(&session_id);
                    if sessions.is_empty() {
                        self.subscriptions.remove(&comp_id);
                    }
                }
            }
        }
    }

    /// Get the set of session IDs watching a given component.
    pub fn get_watchers(&self, comp_id: u16) -> Option<&HashSet<u16>> {
        self.subscriptions.get(&comp_id)
    }

    /// Check if a session is subscribed to a component.
    pub fn is_subscribed(&self, session_id: u16, comp_id: u16) -> bool {
        self.subscriptions
            .get(&comp_id)
            .is_some_and(|s| s.contains(&session_id))
    }

    /// Get the total number of active subscriptions.
    pub fn total_subscriptions(&self) -> usize {
        self.subscriptions.values().map(|s| s.len()).sum()
    }

    /// Get the components a session is subscribed to.
    #[allow(dead_code)]
    pub fn session_components(&self, session_id: u16) -> Option<&HashSet<u16>> {
        self.by_session.get(&session_id)
    }

    /// Build COV event payloads for changed components.
    ///
    /// Returns `(session_id, event_bytes)` pairs for each subscriber
    /// that needs to be notified.
    ///
    /// Sedona event wire format (unsolicited push):
    ///   byte 0:   'e' (lowercase — unsolicited event, NOT a response)
    ///   byte 1:   0xFF (replyNum — no reply expected)
    ///   byte 2-3: comp_id (u16 big-endian)
    ///   byte 4:   what ('r' for runtime)
    ///   bytes 5+: slot values in schema order (NO type bytes, NO count)
    pub fn build_events(&self, changed_comps: &[u16], tree: &ComponentTree) -> Vec<(u16, Vec<u8>)> {
        let mut events = Vec::new();
        for &comp_id in changed_comps {
            // Only push COV events for channel-mapped components with valid manifest schemas.
            // Added components (comp_id >= channel_comp_end) have auto-extended slots.
            if !tree.is_channel_comp(comp_id) {
                continue;
            }
            let Some(comp) = tree.get(comp_id) else {
                continue;
            };
            let Some(watchers) = self.subscriptions.get(&comp_id) else {
                continue;
            };
            // Build raw event bytes: ['e', 0xFF, comp_id, 'r', slot_values...]
            let mut payload = Vec::with_capacity(64);
            payload.push(b'e'); // lowercase — unsolicited event
            payload.push(0xFF); // replyNum (unused for events)
            payload.extend_from_slice(&comp_id.to_be_bytes());
            payload.push(b'r'); // what = runtime

            // Write slot values in schema order (NO type_id prefix, NO count)
            for slot in &comp.slots {
                if slot.flags & SLOT_FLAG_ACTION != 0 {
                    continue; // skip action slots
                }
                if slot.flags & SLOT_FLAG_CONFIG != 0 {
                    continue; // skip config slots — this is a runtime event
                }
                encode_slot_raw(&mut payload, slot);
            }

            for &session_id in watchers {
                events.push((session_id, payload.clone()));
            }
        }
        events
    }

    /// Build a CONFIG COV event for a single component.
    ///
    /// Returns `(session_id, event_bytes)` pairs for each subscriber.
    /// The event contains only config-flagged slot values (what='c').
    /// Action slots are never serialized.
    pub fn build_config_events(&self, comp_id: u16, tree: &ComponentTree) -> Vec<(u16, Vec<u8>)> {
        let mut events = Vec::new();
        let Some(comp) = tree.get(comp_id) else {
            return events;
        };
        let Some(watchers) = self.subscriptions.get(&comp_id) else {
            return events;
        };

        // Build raw event bytes: ['e', 0xFF, comp_id, 'c', config_slot_values...]
        let mut payload = Vec::with_capacity(64);
        payload.push(b'e');
        payload.push(0xFF);
        payload.extend_from_slice(&comp_id.to_be_bytes());
        payload.push(b'c'); // what = config

        // Write only config-flagged slot values in schema order
        for slot in &comp.slots {
            if slot.flags & SLOT_FLAG_ACTION != 0 {
                continue;
            }
            if slot.flags & SLOT_FLAG_CONFIG == 0 {
                continue;
            }
            encode_slot_raw(&mut payload, slot);
        }

        for &session_id in watchers {
            events.push((session_id, payload.clone()));
        }
        events
    }
}

impl Default for SubscriptionManager {
    fn default() -> Self {
        Self::new()
    }
}

// ---- SOX command handlers ----

/// Handle a SOX request and produce a response.
pub fn handle_sox_request(
    request: &SoxRequest,
    tree: &mut ComponentTree,
    subscriptions: &mut SubscriptionManager,
    session_id: u16,
) -> SoxResponse {
    handle_sox_request_with_dyn(request, tree, subscriptions, session_id, None)
}

/// Handle a SOX request with optional access to the dynamic slot store.
///
/// When `dyn_store` is provided, `readComp(what='d')` returns dynamic tags.
pub fn handle_sox_request_with_dyn(
    request: &SoxRequest,
    tree: &mut ComponentTree,
    subscriptions: &mut SubscriptionManager,
    session_id: u16,
    dyn_store: Option<&super::DynSlotStoreHandle>,
) -> SoxResponse {
    match request.cmd {
        SoxCmd::ReadSchema => handle_read_schema(request),
        SoxCmd::ReadVersion => handle_read_version(request),
        SoxCmd::ReadComp => handle_read_comp(request, tree, dyn_store),
        SoxCmd::ReadProp => handle_read_prop(request, tree),
        SoxCmd::Subscribe => handle_subscribe(request, subscriptions, session_id, tree),
        SoxCmd::Unsubscribe => handle_unsubscribe(request, subscriptions, session_id),
        SoxCmd::Write => handle_write(request, tree),
        SoxCmd::Add => handle_add(request, tree),
        SoxCmd::Delete => handle_delete(request, tree),
        SoxCmd::Rename => handle_rename(request, tree),
        SoxCmd::Link => handle_link(request, tree),
        SoxCmd::Reorder => handle_reorder(request, tree),
        SoxCmd::Invoke => handle_invoke(request, tree),
        SoxCmd::FileOpen => handle_file_open(request, session_id),
        SoxCmd::FileRead => handle_file_read(request, session_id),
        SoxCmd::FileWrite => handle_file_write(request, session_id),
        SoxCmd::FileClose => handle_file_close(request, session_id),
        SoxCmd::FileRename => handle_file_rename(request),
        _ => error_msg(request.cmd, request.req_id, "unsupported command"),
    }
}

// ---- SOX File Transfer ----

use std::path::{Component, PathBuf};

use crate::safe_fs::{resolve_existing, under_any, write_atomic};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The one active SOX file transfer (get or put). It belongs to the DASP
/// session that opened it; other sessions get "busy" (R-15, S-45).
static SOX_FILE_XFER: Mutex<Option<SoxFileXfer>> = Mutex::new(None);

/// Session whose open put was dropped by `release_stale_file_xfer`; its next
/// fileClose gets "transfer expired" instead of a success (nothing was written).
static SOX_FILE_XFER_DROPPED: Mutex<Option<u16>> = Mutex::new(None);

/// A transfer whose owner sends nothing for this long is dropped.
pub const SOX_FILE_XFER_IDLE: Duration = Duration::from_secs(60);

/// Largest file a put may announce.
const SOX_PUT_MAX_SIZE: usize = 10 * 1024 * 1024;

/// Transfer mode: reading (get) or writing (put).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SoxFileXferMode {
    Get,
    Put,
}

struct SoxFileXfer {
    /// DASP session that opened the transfer.
    owner: u16,
    /// Last accepted request from the owner; see `SOX_FILE_XFER_IDLE`.
    last_activity: Instant,
    /// For GET: the full file data. For PUT: a pre-allocated buffer filled by chunks.
    data: Vec<u8>,
    chunk_size: usize,
    mode: SoxFileXferMode,
    /// PUT only: the requested path, validated again (and its directories
    /// created) at fileClose, just before the write.
    write_path: Option<String>,
    /// GET: bytes served from `offset`. PUT: total expected file size.
    file_size: usize,
    /// PUT only: total number of expected chunks.
    num_chunks: usize,
    /// PUT only: count of distinct chunks received so far.
    chunks_received: usize,
    /// PUT only: one bit per chunk, set when that chunk arrived.
    received: Vec<u64>,
    /// PUT only: chunks refused (bad size, number or payload). The first is
    /// logged at warn, the rest at debug; the count is logged at the end.
    rejected: usize,
    /// GET only: byte offset in the file (from fileOpen headers).
    offset: usize,
}

impl SoxFileXfer {
    fn get(owner: u16, data: Vec<u8>, chunk_size: usize, file_size: usize, offset: usize) -> Self {
        Self {
            owner,
            last_activity: Instant::now(),
            data,
            chunk_size,
            mode: SoxFileXferMode::Get,
            write_path: None,
            file_size,
            num_chunks: 0,
            chunks_received: 0,
            received: Vec::new(),
            rejected: 0,
            offset,
        }
    }

    /// `chunk_size` must be > 0.
    fn put(owner: u16, file_size: usize, chunk_size: usize, write_path: Option<String>) -> Self {
        // Sedona: even a zero-byte file has one (empty) chunk.
        let num_chunks = file_size.div_ceil(chunk_size).max(1);
        Self {
            owner,
            last_activity: Instant::now(),
            data: vec![0u8; file_size],
            chunk_size,
            mode: SoxFileXferMode::Put,
            write_path,
            file_size,
            num_chunks,
            chunks_received: 0,
            received: vec![0u64; num_chunks.div_ceil(64)],
            rejected: 0,
            offset: 0,
        }
    }

    /// Every chunk arrived (a zero-byte put needs none).
    fn put_complete(&self) -> bool {
        self.file_size == 0 || self.chunks_received == self.num_chunks
    }

    /// Copy one put chunk into the buffer. The chunk must have exactly the
    /// length its position calls for, so a complete set of chunks fills the
    /// whole buffer. A repeated chunk overwrites and is not counted twice.
    fn store_chunk(&mut self, chunk_num: usize, chunk: &[u8]) -> Result<(), &'static str> {
        if self.mode != SoxFileXferMode::Put {
            return Err("not in put mode");
        }
        if chunk_num >= self.num_chunks {
            return Err("chunk out of range");
        }
        let start = chunk_num
            .checked_mul(self.chunk_size)
            .ok_or("chunk out of range")?;
        let expected = self.file_size.saturating_sub(start).min(self.chunk_size);
        if chunk.len() != expected {
            return Err("bad chunk size");
        }
        let end = start.checked_add(expected).ok_or("chunk out of range")?;
        let dst = self.data.get_mut(start..end).ok_or("chunk out of range")?;
        dst.copy_from_slice(chunk);
        // INVARIANT: chunk_num < num_chunks, received has num_chunks bits.
        let (word, bit) = (chunk_num / 64, 1u64 << (chunk_num % 64));
        if let Some(w) = self.received.get_mut(word) {
            if *w & bit == 0 {
                *w |= bit;
                self.chunks_received += 1;
            }
        }
        self.last_activity = Instant::now();
        Ok(())
    }

    /// Count a refused chunk; only the first per transfer is a warning, so
    /// a client sending bad chunks cannot flood the log.
    fn note_rejected(&mut self, chunk_num: Option<usize>, len: usize, msg: &str) {
        self.rejected += 1;
        if self.rejected == 1 {
            tracing::warn!(
                session = self.owner,
                chunk_num,
                len,
                msg,
                "SOX: put chunk rejected (further rejections at debug)"
            );
        } else {
            tracing::debug!(
                session = self.owner,
                chunk_num,
                len,
                msg,
                "SOX: put chunk rejected"
            );
        }
    }

    /// Bytes of GET chunk `chunk_num`, or `None` past the end.
    fn get_chunk(&self, chunk_num: usize) -> Option<&[u8]> {
        let start = chunk_num
            .checked_mul(self.chunk_size)?
            .checked_add(self.offset)?;
        let limit = self
            .offset
            .checked_add(self.file_size)?
            .min(self.data.len());
        let end = start.saturating_add(self.chunk_size).min(limit);
        if start >= end {
            return None;
        }
        self.data.get(start..end)
    }
}

/// The transfer, only when `session` owns it.
fn owned_xfer<'a>(
    guard: &'a mut std::sync::MutexGuard<'static, Option<SoxFileXfer>>,
    session: u16,
) -> Option<&'a mut SoxFileXfer> {
    guard.as_mut().filter(|x| x.owner == session)
}

/// Drop the transfer when its session is no longer in `live_sessions`
/// (expired or closed) or it has been idle for `idle`. Called from the SOX
/// loop's cleanup tick. A dropped put leaves a mark so the owner's later
/// fileClose reports it instead of a success.
pub fn release_stale_file_xfer(live_sessions: &[u16], idle: Duration) {
    let mut xfer = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    let reason = match xfer.as_ref() {
        Some(x) if !live_sessions.contains(&x.owner) => "session ended",
        Some(x) if x.last_activity.elapsed() >= idle => "idle",
        _ => return,
    };
    let Some(x) = xfer.take() else { return };
    drop(xfer);
    tracing::warn!(
        session = x.owner,
        mode = ?x.mode,
        chunks = x.chunks_received,
        expected = x.num_chunks,
        rejected = x.rejected,
        reason,
        "SOX: file transfer dropped without fileClose (nothing written)"
    );
    if x.mode == SoxFileXferMode::Put {
        *crate::lock::lock_or_recover(&SOX_FILE_XFER_DROPPED, "SOX dropped transfer") =
            Some(x.owner);
    }
}

const SOX_CHUNK_SIZE: usize = 256;
const KITS_BASE_DIR: &str = "/home/eacio/sandstar/etc/kits";
const MANIFESTS_DIR: &str = "/home/eacio/sandstar/etc/manifests";
/// The directories a put or a rename may write into on the device.
///
/// `/tmp` is not one of them (R-15, S-162): every local user can write
/// there, which is what a link placed between the check of a path and its
/// use needs, and the engine's own IPC socket is there by default. A
/// directory that other users can write into does not belong in this list.
const WRITE_ALLOWED_DIRS: &[&str] = &[MANIFESTS_DIR, "/home/eacio/sandstar/etc/config"];

/// Directories added with [`allow_writes_under`].
static EXTRA_WRITE_DIRS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Let SOX puts and renames write under `dir` as well, for the rest of the
/// process.
///
/// The service does not call this: on the device the list is
/// [`WRITE_ALLOWED_DIRS`] and nothing widens it. It is for a caller that
/// runs the server outside the device's layout and has a directory of its
/// own to write into, as the tests that drive the server over its socket.
#[doc(hidden)]
pub fn allow_writes_under(dir: &Path) {
    let mut extra = crate::lock::lock_or_recover(&EXTRA_WRITE_DIRS, "SOX extra write dirs");
    if !extra.iter().any(|d| d == dir) {
        extra.push(dir.to_path_buf());
    }
}

fn device_write_dirs() -> Vec<PathBuf> {
    WRITE_ALLOWED_DIRS.iter().map(PathBuf::from).collect()
}

/// Allowed write directories: the device's, and what was added with
/// [`allow_writes_under`]. Off Linux (Windows dev) and in this crate's own
/// tests the OS temp directory is added; on the device `TMPDIR` must not
/// widen the list.
fn allowed_write_dirs() -> Vec<PathBuf> {
    let mut dirs = device_write_dirs();
    if cfg!(any(test, not(target_os = "linux"))) {
        dirs.push(std::env::temp_dir());
    }
    dirs.extend(
        crate::lock::lock_or_recover(&EXTRA_WRITE_DIRS, "SOX extra write dirs")
            .iter()
            .cloned(),
    );
    dirs
}

fn read_allowed_dirs() -> Vec<PathBuf> {
    [KITS_BASE_DIR, MANIFESTS_DIR]
        .iter()
        .map(PathBuf::from)
        .collect()
}

/// Resolve a SOX file URI to a local filesystem path.
///
/// Supports URI schemes:
///   - `m:kitname.xml` — kit manifest
///   - `m:m.zip` — bundled manifests (not supported)
///   - `/kits/...` — kit binary
///   - absolute paths — used directly
fn resolve_sox_uri(uri: &str) -> Result<String, &'static str> {
    if let Some(manifest_name) = uri.strip_prefix("m:") {
        if manifest_name == "m.zip" {
            return Err("m.zip not supported");
        }
        Ok(format!("{}/{}", MANIFESTS_DIR, manifest_name))
    } else if let Some(kit_path) = uri.strip_prefix("/kits/") {
        Ok(format!("{}/{}", KITS_BASE_DIR, kit_path))
    } else if uri.starts_with('/') || (cfg!(windows) && uri.len() >= 2 && uri.as_bytes()[1] == b':')
    {
        // Absolute path — used directly (validated later against allowed dirs)
        Ok(uri.to_string())
    } else {
        Ok(format!("{}/{}", KITS_BASE_DIR, uri))
    }
}

/// What a validated path is used for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathUse {
    /// Read an existing file under the kits or manifests directory.
    Read,
    /// Check a write target without touching the disk (fileOpen put).
    WriteCheck,
    /// Write target: missing directories are created after the checks pass
    /// (fileClose, rename destination).
    Write,
    /// The source of a rename: must exist, not be a link, and lie in an
    /// allowed write directory; nothing is created.
    RenameSource,
}

/// `dirs` with links resolved, as far as they exist: the existing part is
/// canonicalized and the missing rest appended.
fn canonical_dirs(dirs: &[PathBuf]) -> Result<Vec<PathBuf>, &'static str> {
    dirs.iter().map(|d| resolve_existing(d)).collect()
}

/// Check a resolved path before any file system change (R-15).
fn validate_path(local_path: &str, use_: PathUse) -> Result<PathBuf, &'static str> {
    validate_path_in(
        local_path,
        use_,
        &allowed_write_dirs(),
        &read_allowed_dirs(),
    )
}

/// Order: syntax (NUL, `..` component, absolute) → allow-list on the path
/// as written → allow-list on the real location (existing part resolved,
/// links followed) → only for `Write`: create missing directories and check
/// the canonical parent again. The final component must not be a link.
/// Every comparison is by path component.
fn validate_path_in(
    local_path: &str,
    use_: PathUse,
    write_dirs: &[PathBuf],
    read_dirs: &[PathBuf],
) -> Result<PathBuf, &'static str> {
    let path = Path::new(local_path);
    if local_path.contains('\0')
        || !path.is_absolute()
        || path.components().any(|c| c == Component::ParentDir)
    {
        return Err("invalid path");
    }

    if use_ == PathUse::Read {
        let canonical = std::fs::canonicalize(path).map_err(|_| "file not found")?;
        if !under_any(&canonical, &canonical_dirs(read_dirs)?) {
            return Err("invalid path");
        }
        return Ok(canonical);
    }

    let parent = path.parent().ok_or("invalid path")?;
    let filename = path.file_name().ok_or("invalid path")?;
    if !under_any(parent, write_dirs) {
        return Err("invalid path");
    }
    let canonical_write_dirs = canonical_dirs(write_dirs)?;

    // Where the file really lands, links in existing ancestors followed.
    let real_parent = resolve_existing(parent)?;
    if !under_any(&real_parent, &canonical_write_dirs) {
        return Err("invalid path");
    }

    let parent_exists = parent.try_exists().map_err(|e| {
        tracing::warn!(dir = ?parent, err = %e, "SOX: cannot stat directory");
        "invalid path"
    })?;
    let final_parent = match (use_, parent_exists) {
        (PathUse::RenameSource, false) => return Err("not found"),
        (PathUse::WriteCheck, false) => real_parent,
        (PathUse::Write, false) => {
            std::fs::create_dir_all(parent).map_err(|e| {
                tracing::warn!(dir = ?parent, err = %e, "SOX: cannot create directory");
                "cannot create directory"
            })?;
            let canonical = std::fs::canonicalize(parent).map_err(|e| {
                tracing::warn!(dir = ?parent, err = %e, "SOX: cannot resolve directory");
                "invalid path"
            })?;
            if !under_any(&canonical, &canonical_write_dirs) {
                return Err("invalid path");
            }
            canonical
        }
        _ => real_parent,
    };

    let full = final_parent.join(filename);
    match std::fs::symlink_metadata(&full) {
        Ok(meta) if meta.file_type().is_symlink() => {
            tracing::warn!(path = ?full, "SOX: refusing a symbolic link as file target");
            Err("invalid path")
        }
        Ok(_) => Ok(full),
        Err(_) if use_ == PathUse::RenameSource => Err("not found"),
        Err(_) => Ok(full),
    }
}

/// fileOpen ('f') — open a file for get (reading) or put (writing).
///
/// Request: str method, str uri, i4 fileSize, u2 chunkSize, headers[]
/// Response: u4 fileSize, u2 chunkSize, u1 end-of-headers(0x00)
fn handle_file_open(req: &SoxRequest, session: u16) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let (Some(method), Some(uri), Some(file_size), Some(chunk_size)) = (
        reader.read_str(),
        reader.read_str(),
        reader.read_u32(),
        reader.read_u16(),
    ) else {
        tracing::warn!(session, len = req.payload.len(), "SOX: fileOpen truncated");
        return error_msg(SoxCmd::FileOpen, req.req_id, "bad request");
    };
    let file_size = file_size as usize;
    let mut chunk_size = chunk_size as usize;

    tracing::info!(session, method = %method, uri = %uri, file_size, chunk_size, "SOX: fileOpen");

    // Parse optional headers (key-value pairs terminated by empty string)
    let mut offset: usize = 0;
    let mut _mode = String::from("w");
    loop {
        match reader.read_str() {
            Some(key) if key.is_empty() => break,
            Some(key) => {
                let val = reader.read_str().unwrap_or_default();
                match key.as_str() {
                    "offset" => match val.parse() {
                        Ok(v) => offset = v,
                        Err(_) => return error_msg(SoxCmd::FileOpen, req.req_id, "bad offset"),
                    },
                    "mode" => _mode = val,
                    _ => {} // ignore unknown headers
                }
            }
            None => break,
        }
    }

    // Cap chunk size
    if chunk_size == 0 {
        chunk_size = SOX_CHUNK_SIZE;
    }

    // Another session's transfer: busy, before anything else is done.
    {
        let xfer = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
        if matches!(xfer.as_ref(), Some(x) if x.owner != session) {
            return error_msg(SoxCmd::FileOpen, req.req_id, "busy");
        }
    }

    let local_path = match resolve_sox_uri(&uri) {
        Ok(p) => p,
        Err(msg) => return error_msg(SoxCmd::FileOpen, req.req_id, msg),
    };

    let (file, size_u32) = match method.as_str() {
        "g" => {
            // --- GET: read file from disk ---
            let canonical = match validate_path(&local_path, PathUse::Read) {
                Ok(p) => p,
                Err(msg) => {
                    tracing::warn!(path = %local_path, msg, "SOX: fileOpen get rejected");
                    return error_msg(SoxCmd::FileOpen, req.req_id, msg);
                }
            };
            let data = match std::fs::read(&canonical) {
                Ok(d) => d,
                Err(e) => {
                    tracing::warn!(path = ?canonical, err = %e, "SOX: fileOpen read failed");
                    return error_msg(SoxCmd::FileOpen, req.req_id, "file not found");
                }
            };
            let actual_size = data.len();
            // If the client requested a specific size with offset, cap accordingly
            let effective_size = if file_size == 0 {
                actual_size.saturating_sub(offset)
            } else {
                file_size.min(actual_size.saturating_sub(offset))
            };
            let Ok(size_u32) = u32::try_from(effective_size) else {
                return error_msg(SoxCmd::FileOpen, req.req_id, "too big");
            };
            tracing::info!(path = ?canonical, size = effective_size, "SOX: fileOpen GET OK");
            (
                SoxFileXfer::get(session, data, chunk_size, effective_size, offset),
                size_u32,
            )
        }
        "p" => {
            // --- PUT: prepare to receive file data from client ---
            if file_size > SOX_PUT_MAX_SIZE {
                return error_msg(SoxCmd::FileOpen, req.req_id, "too big");
            }
            // The buffer is written whole at fileClose; a put at an offset
            // was never written where asked (S-45).
            if offset != 0 {
                return error_msg(SoxCmd::FileOpen, req.req_id, "offset not supported");
            }
            // Checked now, touched nothing: directories are created and the
            // path checked again at fileClose, right before the write.
            if let Err(msg) = validate_path(&local_path, PathUse::WriteCheck) {
                tracing::warn!(path = %local_path, msg, "SOX: fileOpen put rejected");
                return error_msg(SoxCmd::FileOpen, req.req_id, msg);
            }
            let file = SoxFileXfer::put(session, file_size, chunk_size, Some(local_path));
            tracing::info!(
                path = file.write_path.as_deref().unwrap_or_default(),
                file_size,
                num_chunks = file.num_chunks,
                chunk_size,
                "SOX: fileOpen PUT OK"
            );
            // INVARIANT: file_size <= SOX_PUT_MAX_SIZE fits in u32.
            (file, file_size as u32)
        }
        _ => return error_msg(SoxCmd::FileOpen, req.req_id, "bad method"),
    };

    // Install. The owner's previous transfer is replaced only now, so a
    // refused fileOpen leaves it as it was.
    let mut xfer = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    match xfer.as_ref() {
        Some(x) if x.owner != session => {
            return error_msg(SoxCmd::FileOpen, req.req_id, "busy");
        }
        Some(x) => tracing::warn!(
            session,
            mode = ?x.mode,
            chunks = x.chunks_received,
            expected = x.num_chunks,
            "SOX: fileOpen replaces this session's open transfer (nothing written)"
        ),
        None => {}
    }
    *xfer = Some(file);
    drop(xfer);
    let mut dropped = crate::lock::lock_or_recover(&SOX_FILE_XFER_DROPPED, "SOX dropped transfer");
    if *dropped == Some(session) {
        *dropped = None;
    }

    let mut resp = SoxResponse::success(SoxCmd::FileOpen, req.req_id);
    resp.write_u32(size_u32);
    resp.write_u16(chunk_size as u16);
    resp.write_u8(0x00); // end of headers
    resp
}

/// fileRead ('g') — read a chunk of the open file.
/// Request: u2 chunkNum
/// Response: raw chunk bytes
fn handle_file_read(req: &SoxRequest, session: u16) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let Some(chunk_num) = reader.read_u16() else {
        return error_msg(SoxCmd::FileRead, req.req_id, "bad chunk");
    };

    let mut guard = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    let Some(file) = owned_xfer(&mut guard, session) else {
        return error_msg(SoxCmd::FileRead, req.req_id, "no file open");
    };
    if file.mode != SoxFileXferMode::Get {
        return error_msg(SoxCmd::FileRead, req.req_id, "not in get mode");
    }
    file.last_activity = Instant::now();
    match file.get_chunk(chunk_num as usize) {
        Some(bytes) => {
            let mut resp = SoxResponse::success(SoxCmd::FileRead, req.req_id);
            resp.write_bytes(bytes);
            resp
        }
        None => error_msg(SoxCmd::FileRead, req.req_id, "chunk out of range"),
    }
}

/// fileClose ('z'/'q') — close the current file transfer.
///
/// For GET: simply releases the file data.
/// For PUT: writes the received data to disk (atomically) if every chunk
/// arrived; otherwise nothing is written and "incomplete" is returned
/// (S-45). The transfer is released in every case. A put that was dropped
/// as stale answers "transfer expired".
fn handle_file_close(req: &SoxRequest, session: u16) -> SoxResponse {
    let mut guard = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    if owned_xfer(&mut guard, session).is_none() {
        let others = guard.is_some();
        drop(guard);
        let mut dropped =
            crate::lock::lock_or_recover(&SOX_FILE_XFER_DROPPED, "SOX dropped transfer");
        if *dropped == Some(session) {
            *dropped = None;
            tracing::warn!(
                session,
                "SOX: fileClose after the put was dropped (nothing written)"
            );
            return error_msg(SoxCmd::FileClose, req.req_id, "transfer expired");
        }
        if others {
            // Another session's transfer: leave it alone.
            return error_msg(SoxCmd::FileClose, req.req_id, "no file open");
        }
        tracing::info!(session, "SOX: fileClose (no transfer)");
        return SoxResponse::success(SoxCmd::FileClose, req.req_id);
    }
    let Some(file) = guard.take() else {
        return SoxResponse::success(SoxCmd::FileClose, req.req_id);
    };
    drop(guard);

    if file.mode == SoxFileXferMode::Put {
        let requested = file.write_path.as_deref().unwrap_or_default();
        if !file.put_complete() {
            tracing::warn!(
                session,
                path = requested,
                chunks = file.chunks_received,
                expected = file.num_chunks,
                rejected = file.rejected,
                "SOX: fileClose — put incomplete, nothing written"
            );
            return error_msg(SoxCmd::FileClose, req.req_id, "incomplete");
        }
        if file.write_path.is_some() {
            // Checked again: the tree may have changed since fileOpen.
            let path = match validate_path(requested, PathUse::Write) {
                Ok(p) => p,
                Err(msg) => {
                    tracing::warn!(
                        path = requested,
                        msg,
                        "SOX: fileClose — put target rejected"
                    );
                    return error_msg(SoxCmd::FileClose, req.req_id, msg);
                }
            };
            tracing::info!(
                path = ?path,
                chunks = file.chunks_received,
                size = file.data.len(),
                "SOX: fileClose — flushing PUT to disk"
            );
            if let Err(e) = write_atomic(&path, &file.data) {
                tracing::error!(path = ?path, err = %e, "SOX: fileClose — failed to write file");
                return error_msg(SoxCmd::FileClose, req.req_id, "write failed");
            }
        }
    }
    tracing::info!(session, "SOX: fileClose");
    SoxResponse::success(SoxCmd::FileClose, req.req_id)
}

/// fileWrite ('h') — receive a chunk of file data during a PUT transfer.
///
/// This is the Sandstar extension for receiving file chunks. The original
/// Sedona protocol uses 'k' for both invoke and chunk transfer, but we use
/// 'h' (FileWrite) as a dedicated command for clarity.
///
/// Request: u2 chunkNum, u2 chunkSize, u1[chunkSize] data
/// Response: 'H' + replyNum (success) or '!' + replyNum (error)
fn handle_file_write(req: &SoxRequest, session: u16) -> SoxResponse {
    let mut guard = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    let Some(file) = owned_xfer(&mut guard, session) else {
        return error_msg(SoxCmd::FileWrite, req.req_id, "no file open");
    };
    let result = parse_put_chunk(&req.payload).and_then(|(n, chunk)| {
        file.store_chunk(n, chunk)
            .map(|()| n)
            .map_err(|msg| (Some(n), chunk.len(), msg))
    });
    match result {
        Ok(chunk_num) => {
            tracing::debug!(
                chunk_num,
                received = file.chunks_received,
                expected = file.num_chunks,
                "SOX: fileWrite chunk received"
            );
            SoxResponse::success(SoxCmd::FileWrite, req.req_id)
        }
        Err((chunk_num, len, msg)) => {
            file.note_rejected(chunk_num, len, msg);
            error_msg(SoxCmd::FileWrite, req.req_id, msg)
        }
    }
}

/// A refused put chunk: chunk number (if it could be read), payload length, message.
type ChunkError = (Option<usize>, usize, &'static str);

/// Parse a put chunk: u2(chunkNum) + u2(chunkSize) + u1[chunkSize](data).
/// On error: (chunk number if read, payload length, message).
fn parse_put_chunk(payload: &[u8]) -> Result<(usize, &[u8]), ChunkError> {
    let mut reader = SoxReader::new(payload);
    let bad = |n, msg| (n, payload.len(), msg);
    let chunk_num = reader.read_u16().ok_or(bad(None, "bad chunk"))? as usize;
    let len = reader.read_u16().ok_or(bad(Some(chunk_num), "bad chunk"))? as usize;
    let data = reader
        .read_bytes(len)
        .ok_or(bad(Some(chunk_num), "truncated chunk"))?;
    Ok((chunk_num, data))
}

/// True when `session` has a PUT transfer open.
///
/// The dispatch loop routes that session's 'k' messages to the chunk
/// handler instead of the invoke handler; other sessions' 'k' stay invokes.
pub fn is_put_transfer_active(session: u16) -> bool {
    let xfer = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    matches!(&*xfer, Some(f) if f.mode == SoxFileXferMode::Put && f.owner == session)
}

/// Handle a raw 'k' chunk message during a PUT transfer.
///
/// Called from the dispatch loop when `is_put_transfer_active(session)` is true.
/// The payload is everything after the 2-byte SOX header (cmd + replyNum).
///
/// Returns `None`: chunk receipts are silent, as in Sedona. A rejected
/// chunk is counted (first one logged at warn); fileClose then reports the
/// put as incomplete.
pub fn handle_put_chunk(session: u16, payload: &[u8]) -> Option<SoxResponse> {
    let mut guard = crate::lock::lock_or_recover(&SOX_FILE_XFER, "SOX file transfer");
    let Some(file) = owned_xfer(&mut guard, session) else {
        // Only after the transfer was dropped between routing and here.
        tracing::debug!(session, "SOX: put chunk without an open transfer");
        return None;
    };
    let result = parse_put_chunk(payload).and_then(|(n, chunk)| {
        file.store_chunk(n, chunk)
            .map(|()| n)
            .map_err(|msg| (Some(n), chunk.len(), msg))
    });
    match result {
        Ok(chunk_num) => tracing::debug!(
            chunk_num,
            received = file.chunks_received,
            expected = file.num_chunks,
            "SOX: put chunk received"
        ),
        Err((chunk_num, len, msg)) => file.note_rejected(chunk_num, len, msg),
    }
    None
}

/// fileRename ('b') — rename a file on the device.
///
/// Request: str from, str to
/// Response: 'B' + replyNum (success) or '!' + replyNum (error)
///
/// Both paths must be within allowed write directories.
fn handle_file_rename(req: &SoxRequest) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let from_uri = reader.read_str().unwrap_or_default();
    let to_uri = reader.read_str().unwrap_or_default();

    tracing::info!(from = %from_uri, to = %to_uri, "SOX: fileRename");

    if from_uri.is_empty() || to_uri.is_empty() {
        return error_msg(SoxCmd::FileRename, req.req_id, "empty path");
    }

    // Resolve URIs to local paths
    let from_path = match resolve_sox_uri(&from_uri) {
        Ok(p) => p,
        Err(msg) => return error_msg(SoxCmd::FileRename, req.req_id, msg),
    };
    let to_path = match resolve_sox_uri(&to_uri) {
        Ok(p) => p,
        Err(msg) => return error_msg(SoxCmd::FileRename, req.req_id, msg),
    };

    // The source must exist within the allowed write dirs; nothing is created for it.
    let canonical_from = match validate_path(&from_path, PathUse::RenameSource) {
        Ok(p) => p,
        Err(msg) => {
            tracing::warn!(from = %from_path, msg, "SOX: fileRename source rejected");
            return error_msg(SoxCmd::FileRename, req.req_id, msg);
        }
    };

    // Validate destination path is within allowed write dirs
    let canonical_to = match validate_path(&to_path, PathUse::Write) {
        Ok(p) => p,
        Err(msg) => {
            tracing::warn!(to = %to_path, msg, "SOX: fileRename dest rejected");
            return error_msg(SoxCmd::FileRename, req.req_id, msg);
        }
    };

    match std::fs::rename(&canonical_from, &canonical_to) {
        Ok(()) => {
            tracing::info!(from = ?canonical_from, to = ?canonical_to, "SOX: fileRename OK");
            SoxResponse::success(SoxCmd::FileRename, req.req_id)
        }
        Err(e) => {
            tracing::error!(from = ?canonical_from, to = ?canonical_to, err = %e, "SOX: fileRename failed");
            error_msg(SoxCmd::FileRename, req.req_id, "rename failed")
        }
    }
}

/// Create an error response with a message.
/// How long the handler of a SOX file request that goes to the disk is
/// waited for. The SOX loop takes no packet while it waits, so a disk that
/// does not answer must not hold it for good; a client's `save` is waited
/// for as long ([`SAVE_WAIT`]).
pub const FILE_REQUEST_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// A SOX file request whose handler goes to the disk, taken out of the
/// packet round before its handler runs (R-15, S-161).
pub struct DiskFileRequest {
    request: SoxRequest,
    session: u16,
}

impl DiskFileRequest {
    /// Run the handler and give its answer. The handler runs on a blocking
    /// thread; call with the tree's lock let go. The answer is an error
    /// when the handler has not ended in [`FILE_REQUEST_WAIT`].
    pub async fn answer(self) -> SoxResponse {
        answer_off_thread(
            self.request,
            self.session,
            handle_disk_file_request,
            FILE_REQUEST_WAIT,
        )
        .await
    }
}

/// The file request that goes to the disk: `fileOpen` (path checks, and
/// the whole file read for a get), `fileClose` (a put is written and
/// flushed) and `fileRename`. `None` for any other request: `fileRead`,
/// `fileWrite` and the `k` chunks of a put only touch the transfer kept in
/// memory.
///
/// The loop that owns the socket calls this, ends its packet round, lets
/// the tree's lock go and waits for [`DiskFileRequest::answer`], so the
/// file work runs neither under the lock nor on the runtime thread.
pub fn disk_file_request(req: &SoxRequest, session: u16) -> Option<DiskFileRequest> {
    matches!(
        req.cmd,
        SoxCmd::FileOpen | SoxCmd::FileClose | SoxCmd::FileRename
    )
    .then(|| DiskFileRequest {
        request: req.clone(),
        session,
    })
}

fn handle_disk_file_request(req: &SoxRequest, session: u16) -> SoxResponse {
    match req.cmd {
        SoxCmd::FileOpen => handle_file_open(req, session),
        SoxCmd::FileClose => handle_file_close(req, session),
        SoxCmd::FileRename => handle_file_rename(req),
        // INVARIANT: `disk_file_request` takes the three commands above only.
        _ => error_msg(req.cmd, req.req_id, "unsupported command"),
    }
}

/// `handler` run on a blocking thread, waited for up to `wait`. The client
/// is answered as an error, and not left waiting, when the handler ended
/// early (its task was cancelled, or it panicked in a build that unwinds)
/// or has not ended in `wait`.
///
/// A handler that is not waited for any longer cannot be stopped: it goes
/// on, and what it does when the disk answers (a put written, a file
/// renamed, a transfer opened) happens after the client was told
/// `timed out`. Its end is logged; a transfer it opens is dropped by the
/// idle check.
async fn answer_off_thread(
    request: SoxRequest,
    session: u16,
    handler: fn(&SoxRequest, u16) -> SoxResponse,
    wait: std::time::Duration,
) -> SoxResponse {
    use std::sync::atomic::{AtomicBool, Ordering};

    let (cmd, req_id) = (request.cmd, request.req_id);
    let given_up = std::sync::Arc::new(AtomicBool::new(false));
    let seen = std::sync::Arc::clone(&given_up);
    let task = tokio::task::spawn_blocking(move || {
        let response = handler(&request, session);
        if seen.load(Ordering::SeqCst) {
            tracing::warn!(
                session,
                cmd = cmd as u8,
                refused = response.cmd == b'!',
                "SOX: file request ended after its wait; the client was told it timed out"
            );
        }
        response
    });
    match tokio::time::timeout(wait, task).await {
        Ok(Ok(response)) => response,
        Ok(Err(e)) => {
            tracing::error!(session, cmd = cmd as u8, err = %e, "SOX: file request did not finish");
            error_msg(cmd, req_id, "internal error")
        }
        Err(_) => {
            given_up.store(true, Ordering::SeqCst);
            tracing::error!(
                session,
                cmd = cmd as u8,
                waited_ms = u64::try_from(wait.as_millis()).unwrap_or(u64::MAX),
                "SOX: file request has not ended and is not waited for any longer"
            );
            error_msg(cmd, req_id, "timed out")
        }
    }
}

fn error_msg(cmd: SoxCmd, req_id: u8, msg: &str) -> SoxResponse {
    let mut resp = SoxResponse::error(cmd, req_id);
    resp.write_str(msg);
    resp
}

/// readSchema ('v') — return kit names + checksums.
///
/// Sedona SOX spec: u1 kitCount, then per kit: str name, i4 checksum
fn handle_read_schema(req: &SoxRequest) -> SoxResponse {
    let mut resp = SoxResponse::success(SoxCmd::ReadSchema, req.req_id);
    resp.write_u8(DEFAULT_KITS.len() as u8);
    for kit in DEFAULT_KITS {
        resp.write_str(kit.name);
        resp.write_u32(kit.checksum);
    }
    resp
}

/// readVersion ('y') — return platform ID, scode flags, kit versions, and properties.
///
/// Sedona SOX spec:
///   str platformId, u1 scodeFlags,
///   kits[kitCount] { str version },
///   u1 numProps, props[numProps] { str key, str value }
fn handle_read_version(req: &SoxRequest) -> SoxResponse {
    let mut resp = SoxResponse::success(SoxCmd::ReadVersion, req.req_id);
    resp.write_str("EacIo"); // platformId
    resp.write_u8(0x00); // scodeFlags
                         // Kit version strings (same order as readSchema)
    for kit in DEFAULT_KITS {
        resp.write_str(kit.version);
    }
    // Properties
    resp.write_u8(1);
    resp.write_str("soxVer");
    resp.write_str("1.1");
    resp
}

/// readComp ('c') -- read a component tree node.
///
/// Request payload: u2 compId, u1 what ('t'=tree, 'c'=config, 'r'=runtime, 'l'=links, 'd'=dynamic tags).
///
/// The `what='d'` mode is a Sandstar extension (not part of standard Sedona SOX).
/// It returns dynamic tags from the side-car DynSlotStore encoded as:
/// `u16 tag_count`, then for each tag: `null-terminated key + u8 type_code + value bytes`.
fn handle_read_comp(
    req: &SoxRequest,
    tree: &ComponentTree,
    dyn_store: Option<&super::DynSlotStoreHandle>,
) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };
    let what = reader.read_u8().unwrap_or(b't');

    let Some(comp) = tree.get(comp_id) else {
        return error_msg(req.cmd, req.req_id, "unknown comp");
    };

    let mut resp = SoxResponse::success(SoxCmd::ReadComp, req.req_id);
    resp.write_u16(comp.comp_id);
    resp.write_u8(what); // echo the 'what' byte back

    match what {
        b't' => {
            // Tree: kitId, typeId, name, parentId, permissions, children
            resp.write_u8(comp.kit_id);
            resp.write_u8(comp.type_id);
            resp.write_str(&comp.name);
            resp.write_u16(comp.parent_id);
            resp.write_u8(0xFF); // permissions (operator level)
            resp.write_u8(comp.children.len() as u8);
            for &child_id in &comp.children {
                resp.write_u16(child_id);
            }
            // Note: tree mode only includes structure, not property values.
            // Property values come from COV events or readComp what='c'/'r'.
        }
        b'c' => {
            // Config: only slots with CONFIG flag, in schema order.
            for slot in &comp.slots {
                if slot.flags & SLOT_FLAG_ACTION != 0 {
                    continue;
                }
                if slot.flags & SLOT_FLAG_CONFIG == 0 {
                    continue;
                } // skip non-config
                encode_slot(&mut resp, slot);
            }
        }
        b'r' => {
            // Runtime: only slots WITHOUT CONFIG flag, in schema order.
            for slot in &comp.slots {
                if slot.flags & SLOT_FLAG_ACTION != 0 {
                    continue;
                }
                if slot.flags & SLOT_FLAG_CONFIG != 0 {
                    continue;
                } // skip config
                encode_slot(&mut resp, slot);
            }
        }
        b'l' => {
            // Links: repeating [u2 fromComp, u1 fromSlot, u2 toComp, u1 toSlot] + u2 0xFFFF terminator
            for link in &comp.links {
                resp.write_u16(link.from_comp);
                resp.write_u8(link.from_slot);
                resp.write_u16(link.to_comp);
                resp.write_u8(link.to_slot);
            }
            resp.write_u16(0xFFFF); // terminator
        }
        b'd' => {
            // Dynamic tags (Sandstar extension — not part of standard Sedona SOX).
            // Encodes the component's dynamic tags from the side-car DynSlotStore.
            handle_read_comp_dynamic(comp_id, dyn_store, &mut resp);
        }
        _ => {
            // Unknown what — return empty
        }
    }

    resp
}

/// Encode dynamic tags from the DynSlotStore into a readComp response.
///
/// Wire format: `u16 tag_count`, then for each tag:
///   - Null-terminated key string
///   - `u8` type code (0=Null, 1=Marker, 2=Bool, 3=Int, 4=Float, 5=Str, 6=Ref)
///   - Type-specific value bytes
fn handle_read_comp_dynamic(
    comp_id: u16,
    dyn_store: Option<&super::DynSlotStoreHandle>,
    response: &mut SoxResponse,
) {
    if let Some(store_handle) = dyn_store {
        let store = crate::lock::read_or_recover(store_handle, "dyn slot store");
        let tags = store.get_all_with_computed(comp_id);
        response.write_u16(tags.len() as u16);
        // Sort by key for deterministic wire order (important for tests and debugging).
        let mut sorted: Vec<_> = tags.iter().collect();
        sorted.sort_by_key(|(k, _)| k.as_str());
        for (key, value) in sorted {
            response.write_str(key);
            encode_dyn_value(response, value);
        }
    } else {
        response.write_u16(0); // no dynamic slot store — zero tags
    }
}

/// Encode a single `DynValue` onto a SOX response payload.
///
/// Type codes:
/// - 0 = Null
/// - 1 = Marker (no value bytes)
/// - 2 = Bool (`u8`: 0 or 1)
/// - 3 = Int (`i32` big-endian, truncated from i64)
/// - 4 = Float (`f32` big-endian, truncated from f64)
/// - 5 = Str (null-terminated)
/// - 6 = Ref (null-terminated)
fn encode_dyn_value(response: &mut SoxResponse, value: &super::dyn_slots::DynValue) {
    use super::dyn_slots::DynValue;
    match value {
        DynValue::Null => {
            response.write_u8(0);
        }
        DynValue::Marker => {
            response.write_u8(1);
        }
        DynValue::Bool(b) => {
            response.write_u8(2);
            response.write_u8(if *b { 1 } else { 0 });
        }
        DynValue::Int(i) => {
            response.write_u8(3);
            response.write_i32(*i as i32);
        }
        DynValue::Float(f) => {
            response.write_u8(4);
            response.write_f32(*f as f32);
        }
        DynValue::Str(s) => {
            response.write_u8(5);
            response.write_str(s);
        }
        DynValue::Ref(r) => {
            response.write_u8(6);
            response.write_str(r);
        }
    }
}

/// readProp ('r') — read a single property value.
///
/// Request: u2 compId, u1 slotId
/// Response: 'R' + u2 compId + u1 slotId + u1 typeId + encoded value
fn handle_read_prop(req: &SoxRequest, tree: &ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };
    let slot_id = match reader.read_u8() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing slotId"),
    };

    let Some(comp) = tree.get(comp_id) else {
        return error_msg(req.cmd, req.req_id, "unknown comp");
    };

    let Some(slot) = comp.slots.get(slot_id as usize) else {
        // For added components, return a default float 0.0
        let mut resp = SoxResponse::success(SoxCmd::ReadProp, req.req_id);
        resp.write_u16(comp_id);
        resp.write_u8(slot_id);
        resp.write_u8(SoxValueType::Float as u8);
        resp.write_f32(0.0);
        return resp;
    };

    let mut resp = SoxResponse::success(SoxCmd::ReadProp, req.req_id);
    resp.write_u16(comp_id);
    resp.write_u8(slot_id);
    resp.write_u8(slot.type_id);
    encode_slot(&mut resp, slot);
    resp
}

/// subscribe ('s') — register for COV events.
///
/// Old protocol (doSubscribe): u2 compId, u1 what (e.g. 't', 'c', 'r', 'l')
///   Response: 'S' + replyNum + compId + what + component data
///
/// New protocol (batchSubscribe): u1 mask, u1 count, [u2 compId...]
///   Response: 'S' + replyNum + remaining(u1)
fn handle_subscribe(
    req: &SoxRequest,
    subs: &mut SubscriptionManager,
    session_id: u16,
    tree: &ComponentTree,
) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);

    // Detect old vs new format by payload length:
    // Old: 3 bytes (u2 compId + u1 what)
    // New: 2+ bytes (u1 mask + u1 count + optional u2 compId[])
    if req.payload.len() == 3 {
        // Old protocol (doSubscribe): u2 compId, u1 what
        let comp_id = reader.read_u16().unwrap_or(0);
        let what = reader.read_u8().unwrap_or(b't');

        subs.subscribe(session_id, comp_id);
        // Also subscribe descendants
        let mut all_ids = Vec::new();
        collect_subtree(tree, comp_id, &mut all_ids);
        for &id in &all_ids {
            subs.subscribe(session_id, id);
        }

        tracing::info!(
            session = session_id,
            comp_id,
            what_byte = what,
            "SOX: doSubscribe (old protocol)"
        );

        // Response includes component data (same as readComp)
        let mut resp = SoxResponse::success(SoxCmd::Subscribe, req.req_id);
        if let Some(comp) = tree.get(comp_id) {
            resp.write_u16(comp_id);
            resp.write_u8(what);
            match what {
                b't' => {
                    resp.write_u8(comp.kit_id);
                    resp.write_u8(comp.type_id);
                    resp.write_str(&comp.name);
                    resp.write_u16(comp.parent_id);
                    resp.write_u8(0xFF);
                    resp.write_u8(comp.children.len() as u8);
                    for &child_id in &comp.children {
                        resp.write_u16(child_id);
                    }
                }
                b'c' => {
                    for slot in &comp.slots {
                        if slot.flags & SLOT_FLAG_ACTION != 0 {
                            continue;
                        }
                        if slot.flags & SLOT_FLAG_CONFIG == 0 {
                            continue;
                        }
                        encode_slot(&mut resp, slot);
                    }
                }
                b'r' => {
                    for slot in &comp.slots {
                        if slot.flags & SLOT_FLAG_ACTION != 0 {
                            continue;
                        }
                        if slot.flags & SLOT_FLAG_CONFIG != 0 {
                            continue;
                        }
                        encode_slot(&mut resp, slot);
                    }
                }
                b'l' => {
                    for link in &comp.links {
                        resp.write_u16(link.from_comp);
                        resp.write_u8(link.from_slot);
                        resp.write_u16(link.to_comp);
                        resp.write_u8(link.to_slot);
                    }
                    resp.write_u16(0xFFFF);
                }
                _ => {}
            }
        }
        resp
    } else {
        // New protocol (batchSubscribe): u1 mask, u1 count, [u2 compId...]
        let mask = reader.read_u8().unwrap_or(0xFF);
        let count = reader.read_u8().unwrap_or(0);

        let mut comp_ids: Vec<u16> = Vec::new();
        if count == 0 {
            comp_ids = tree.comp_ids();
        } else {
            for _ in 0..count {
                if let Some(comp_id) = reader.read_u16() {
                    comp_ids.push(comp_id);
                }
            }
        }

        let mut all_ids: Vec<u16> = Vec::new();
        for &id in &comp_ids {
            collect_subtree(tree, id, &mut all_ids);
        }
        for &id in &all_ids {
            subs.subscribe(session_id, id);
        }
        tracing::info!(
            session = session_id,
            mask,
            requested = comp_ids.len(),
            total = all_ids.len(),
            "SOX: batchSubscribe"
        );

        let mut resp = SoxResponse::success(SoxCmd::Subscribe, req.req_id);
        // remaining: number of pending events the client should wait for.
        // Set to min(total, 255) so the client blocks and processes initial COV events.
        resp.write_u8(all_ids.len().min(255) as u8);
        resp
    }
}

/// unsubscribe ('u') -- remove COV registration for a component.
///
/// Request payload: u2 compId, u1 whatMask.
fn handle_unsubscribe(
    req: &SoxRequest,
    subs: &mut SubscriptionManager,
    session_id: u16,
) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };
    let _what_mask = reader.read_u8().unwrap_or(0xFF);

    subs.unsubscribe(session_id, comp_id);
    SoxResponse::success(SoxCmd::Unsubscribe, req.req_id)
}

/// Build default slots for a component based on its kit_id and type_id.
///
/// Known types get their full slot schema from the kit manifest.
/// Unknown types get a minimal [meta] slot and can be auto-extended on write.
fn default_slots_for_type(kit_id: u8, type_id: u8) -> Vec<VirtualSlot> {
    match (kit_id, type_id) {
        // control::ConstFloat (kit 2, type 14)
        // Manifest slots: meta(Int,config), out(Float,config), set(Float,action), setNull(Void,action)
        (2, 14) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "set".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "setNull".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
        ],
        // control::ConstInt (kit 2, type 15)
        // Manifest: meta(Int,config), out(Int,config), set(Int,action)
        (2, 15) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "set".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Int(0),
            },
        ],
        // control::Add2 (kit 2, type 3), Sub2 (49), Mul2 (37)
        // Manifest: meta(Int,config), out(Float,runtime), in1(Float,runtime), in2(Float,runtime)
        (2, 3) | (2, 49) | (2, 37) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "in1".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "in2".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
        ],
        // control::Div2 (kit 2, type 18)
        // Manifest: meta(Int,config), out(Float,runtime), in1(Float,runtime), in2(Float,runtime), div0(Bool,runtime)
        (2, 18) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "in1".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "in2".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "div0".into(),
                type_id: SoxValueType::Bool as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Bool(false),
            },
        ],
        // control::ConstBool (kit 2, type 13)
        // Manifest: meta, out(Bool,config), setTrue(Void,action), setFalse(Void,action), setNull(Void,action)
        (2, 13) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Bool as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Bool(false),
            },
            VirtualSlot {
                name: "setTrue".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
            VirtualSlot {
                name: "setFalse".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
            VirtualSlot {
                name: "setNull".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
        ],
        // control::WriteBool (kit 2, type 56)
        // Manifest: meta, in(Bool,config), out(Bool,runtime), setTrue/setFalse/setNull(actions)
        (2, 56) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "in".into(),
                type_id: SoxValueType::Bool as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Bool(false),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Bool as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Bool(false),
            },
            VirtualSlot {
                name: "setTrue".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
            VirtualSlot {
                name: "setFalse".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
            VirtualSlot {
                name: "setNull".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
        ],
        // control::WriteFloat (kit 2, type 57)
        // Manifest: meta, in(Float,config), out(Float,runtime), set(Float,action), setNull(Void,action)
        (2, 57) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "in".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "set".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "setNull".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            },
        ],
        // control::WriteInt (kit 2, type 58)
        // Manifest: meta, in(Int,config), out(Int,runtime), set(Int,action)
        (2, 58) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "in".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "set".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Int(0),
            },
        ],
        // EacIo::ChannelRead (kit 1, type 100) — bridge sensor values to control logic
        // User sets channelId (config), out auto-updates with live sensor value every tick
        (1, 100) => vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(1),
            },
            VirtualSlot {
                name: "channelId".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Float(0.0),
            },
            VirtualSlot {
                name: "status".into(),
                type_id: SoxValueType::Buf as u8,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Str(String::new()),
            },
        ],
        // Default: meta slot + auto-extend on write for unknown types
        _ => vec![VirtualSlot {
            name: "meta".into(),
            type_id: SoxValueType::Int as u8,
            flags: SLOT_FLAG_CONFIG,
            value: SlotValue::Int(1),
        }],
    }
}

/// add ('a') — add a new component to the tree.
///
/// Request: u2 parentId, u1 kitId, u1 typeId, str name, [configValues...]
/// Response: 'A' + u2 newCompId
fn handle_add(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let parent_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing parentId"),
    };
    let kit_id = reader.read_u8().unwrap_or(0);
    let type_id = reader.read_u8().unwrap_or(0);
    let name = reader.read_str().unwrap_or_default();

    if let Some(err) = validate_sox_name(&name) {
        return error_msg(req.cmd, req.req_id, err);
    }

    // Verify parent exists
    if tree.get(parent_id).is_none() {
        return error_msg(req.cmd, req.req_id, "bad compId");
    }
    // Nothing hangs below a channel component (R-18); an output has one
    // bridge (S-169).
    if let Some(refusal) = tree.add_refusal(parent_id, &name) {
        tracing::info!(parent_id, reason = ?refusal, "SOX: add refused");
        return error_msg(req.cmd, req.req_id, refusal.message());
    }

    let new_id = tree.next_comp_id();
    // Try manifest database first, fall back to hardcoded defaults
    let slots = if let Some(manifest_slots) = tree.manifest_db.get_slots(kit_id, type_id) {
        ManifestDb::slots_to_virtual(manifest_slots)
    } else {
        default_slots_for_type(kit_id, type_id)
    };
    let comp = VirtualComponent {
        comp_id: new_id,
        parent_id,
        name,
        type_name: format!("kit{}::type{}", kit_id, type_id),
        kit_id,
        type_id,
        children: Vec::new(),
        slots,
        links: Vec::new(),
    };
    tree.add(comp);
    tree.mark_user_added(new_id);

    tracing::info!(new_id, parent_id, kit_id, type_id, "SOX: component added");

    let mut resp = SoxResponse::success(SoxCmd::Add, req.req_id);
    resp.write_u16(new_id);
    resp
}

/// delete ('d') — remove a component from the tree.
///
/// Request: u2 compId
/// Response: 'D'
fn handle_delete(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };

    // The root app, the service nodes and the channel components stay.
    if let Some(refusal) = tree.delete_refusal(comp_id) {
        tracing::info!(comp_id, reason = ?refusal, "SOX: delete refused");
        let msg = match refusal {
            // The text this path has always sent.
            DeleteRefusal::System => "cannot delete system component",
            other => other.message(),
        };
        return error_msg(req.cmd, req.req_id, msg);
    }

    if let Some(removed) = tree.remove_subtree(comp_id) {
        tree.mark_dirty();
        tracing::info!(comp_id, removed = removed.len(), "SOX: component deleted");
        SoxResponse::success(SoxCmd::Delete, req.req_id)
    } else {
        error_msg(req.cmd, req.req_id, "bad compId")
    }
}

/// Max component name length for Sedona compatibility (31 chars).
const MAX_NAME_LEN: usize = 31;

/// Validate a component name: non-empty, max 31 chars, starts with letter,
/// only letters/digits/underscores. Returns error message or None if valid.
fn validate_sox_name(name: &str) -> Option<&'static str> {
    if name.is_empty() {
        return Some("name cannot be empty");
    }
    if name.len() > MAX_NAME_LEN {
        return Some("name too long (max 31 chars)");
    }
    if !name.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return Some("name must start with a letter");
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Some("name can only contain letters, numbers, and underscores");
    }
    None
}

/// rename ('r') — rename a component.
///
/// Request: u2 compId, str newName
/// Response: 'R'
fn handle_rename(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };
    let new_name = reader.read_str().unwrap_or_default();

    if let Some(err) = validate_sox_name(&new_name) {
        return error_msg(req.cmd, req.req_id, err);
    }
    // System and channel components keep the name the start gave them (R-18).
    if let Some(refusal) = tree.rename_refusal(comp_id, &new_name) {
        tracing::info!(comp_id, reason = ?refusal, "SOX: rename refused");
        return error_msg(req.cmd, req.req_id, refusal.message());
    }

    if tree.rename(comp_id, new_name.clone()) {
        if tree.is_user_added(comp_id) {
            tree.mark_dirty();
        }
        tracing::info!(comp_id, name = %new_name, "SOX: component renamed");
        SoxResponse::success(SoxCmd::Rename, req.req_id)
    } else {
        error_msg(req.cmd, req.req_id, "bad compId")
    }
}

/// link ('l') — add or delete a component link.
///
/// Request: u1 subcmd ('a'=add, 'd'=delete), u2 fromCompId, u1 fromSlotId, u2 toCompId, u1 toSlotId
/// Response: 'L' + replyNum
pub fn handle_link(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let subcmd = match reader.read_u8() {
        Some(b) => b,
        None => return error_msg(req.cmd, req.req_id, "missing subcmd"),
    };
    let from_comp = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing fromCompId"),
    };
    let from_slot = match reader.read_u8() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing fromSlotId"),
    };
    let to_comp = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing toCompId"),
    };
    let to_slot = match reader.read_u8() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing toSlotId"),
    };

    match subcmd {
        b'a' => {
            // Check for cycles before attempting to add.
            if tree.would_create_cycle(from_comp, to_comp) {
                return error_msg(req.cmd, req.req_id, "link rejected: would create cycle");
            }
            match tree.try_add_link(from_comp, from_slot, to_comp, to_slot) {
                Ok(()) => {
                    if tree.is_user_added(from_comp) || tree.is_user_added(to_comp) {
                        tree.mark_dirty();
                    }
                    tracing::info!(from_comp, from_slot, to_comp, to_slot, "SOX: link added");
                    SoxResponse::success(SoxCmd::Link, req.req_id)
                }
                Err(e) => {
                    tracing::warn!(from_comp, from_slot, to_comp, to_slot, reason = %e, "SOX: link refused");
                    error_msg(req.cmd, req.req_id, "link add failed")
                }
            }
        }
        b'd' => {
            if tree.remove_link(from_comp, from_slot, to_comp, to_slot) {
                if tree.is_user_added(from_comp) || tree.is_user_added(to_comp) {
                    tree.mark_dirty();
                }
                tracing::info!(from_comp, from_slot, to_comp, to_slot, "SOX: link removed");
                SoxResponse::success(SoxCmd::Link, req.req_id)
            } else {
                error_msg(req.cmd, req.req_id, "link not found")
            }
        }
        _ => error_msg(req.cmd, req.req_id, "unknown link subcmd"),
    }
}

/// reorder ('o') — reorder a parent component's children.
///
/// Request: u2 parentCompId, u1 childCount, u2[] childIds
/// Response: 'O' + replyNum
pub fn handle_reorder(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let parent_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing parentId"),
    };
    let count = match reader.read_u8() {
        Some(c) => c,
        None => return error_msg(req.cmd, req.req_id, "missing childCount"),
    };
    let mut child_ids = Vec::with_capacity(count as usize);
    for _ in 0..count {
        match reader.read_u16() {
            Some(id) => child_ids.push(id),
            None => return error_msg(req.cmd, req.req_id, "missing childId"),
        }
    }

    if tree.reorder_children(parent_id, &child_ids) {
        tracing::info!(parent_id, count, "SOX: children reordered");
        SoxResponse::success(SoxCmd::Reorder, req.req_id)
    } else {
        error_msg(req.cmd, req.req_id, "reorder failed")
    }
}

/// Index of the slot a `set` / `setNull` action writes: the component's
/// `out`, or its `in` when it has no `out` (the `Write*` types). Action
/// slots are never a target.
/// The actions this server carries out. Every other action a kit declares
/// (`restart`, `reboot`, `quit`, `reset`, `query` …) has no handler here:
/// invoking one is refused on every path instead of being answered as done
/// with nothing run (R-74, S-123).
pub(crate) fn is_supported_action(name: &str) -> bool {
    matches!(
        name,
        "set" | "setNull" | "setTrue" | "setFalse" | "save" | "hibernate"
    )
}

pub(crate) fn action_target_index(slots: &[VirtualSlot]) -> Option<usize> {
    let named = |name: &str| {
        slots
            .iter()
            .position(|s| s.name == name && s.flags & SLOT_FLAG_ACTION == 0)
    };
    named("out").or_else(|| named("in"))
}

/// The slot `setTrue` and `setFalse` write: the first bool property. The
/// same on every path, so a component without one is refused instead of
/// getting a bool stored in a slot of another type (S-123).
pub(crate) fn bool_target_index(slots: &[VirtualSlot]) -> Option<usize> {
    slots
        .iter()
        .position(|s| s.type_id == SoxValueType::Bool as u8 && s.flags & SLOT_FLAG_ACTION == 0)
}

/// A binary SOX `save` / `hibernate` invoke, taken out of the packet
/// round before its handler runs (S-132).
pub struct SaveInvoke {
    /// The request the answer goes to.
    req_id: u8,
    save: ClientSave,
}

impl SaveInvoke {
    /// Write the file and build the answer. The write is on a blocking
    /// thread; call with the tree's lock let go.
    pub async fn answer(self) -> SoxResponse {
        save_invoke_response(self.req_id, self.save.written().await)
    }
}

/// The save a binary SOX request asks for, with its snapshot taken; `None`
/// for any other request, which its handler answers as before (a `save`
/// that cannot be run included: the handler refuses it).
///
/// The loop that owns the socket calls this under the tree's lock, ends its
/// packet round, lets the lock go and waits for [`SaveInvoke::answer`]: the
/// file is written neither under the lock nor on the runtime thread.
pub fn save_invoke(req: &SoxRequest, tree: &ComponentTree) -> Option<SaveInvoke> {
    if req.cmd != SoxCmd::Invoke {
        return None;
    }
    let mut reader = SoxReader::new(&req.payload);
    let (Some(comp_id), Some(slot_id)) = (reader.read_u16(), reader.read_u8()) else {
        return None;
    };
    let comp = tree.get(comp_id)?;
    let action = comp.slots.get(usize::from(slot_id))?;
    if action.flags & SLOT_FLAG_ACTION == 0
        || !is_supported_action(&action.name)
        || !matches!(action.name.as_str(), "save" | "hibernate")
    {
        return None;
    }
    let target = action_target_index(&comp.slots)
        .and_then(|i| comp.slots.get(i))
        .map(|s| s.name.as_str())
        .unwrap_or_default();
    tracing::info!(comp_id, slot_id, action = %action.name, target = %target, "SOX: invoke");
    tracing::info!(action = %action.name, "SOX: saving user components");
    Some(SaveInvoke {
        req_id: req.req_id,
        save: ClientSave::new(tree, &action.name),
    })
}

/// The answer to a binary SOX `save` / `hibernate` invoke. A save that
/// fails is said to the client: the user would otherwise take the
/// components for saved (R-74).
fn save_invoke_response(req_id: u8, written: bool) -> SoxResponse {
    if written {
        SoxResponse::success(SoxCmd::Invoke, req_id)
    } else {
        error_msg(SoxCmd::Invoke, req_id, "save failed")
    }
}

/// invoke ('k') — invoke an action on a component.
///
/// Request: u2 compId, u1 slotId, [argValue]
/// Response: 'K'
///
/// For "set" actions (like ConstFloat.set), parse the float argument
/// and update the component's "out" slot value in the tree.
fn handle_invoke(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    // A request too short to name a component and a slot is refused: read
    // as component 0, slot 0 it would be run on the app component (R-74).
    let (Some(comp_id), Some(slot_id)) = (reader.read_u16(), reader.read_u8()) else {
        return error_msg(req.cmd, req.req_id, "invoke: short request");
    };

    // Look up the action slot name and the "out" (or "in") slot type.
    // A component or a slot that does not exist is refused: it used to be
    // answered as done with nothing run (S-119).
    let (action_name, target_slot, target_type) = {
        let Some(comp) = tree.get(comp_id) else {
            return error_msg(req.cmd, req.req_id, "invoke: component not found");
        };
        let Some(action) = comp.slots.get(slot_id as usize) else {
            return error_msg(req.cmd, req.req_id, "invoke: slot not found");
        };
        // A property is not invoked, and an action without a handler is
        // not answered as done (S-123).
        if action.flags & SLOT_FLAG_ACTION == 0 {
            return error_msg(req.cmd, req.req_id, "invoke: not an action");
        }
        if !is_supported_action(&action.name) {
            return error_msg(req.cmd, req.req_id, "invoke: action not supported");
        }
        // Find the writable output: "out" for Const*, "in" for Write*
        let target_index = if matches!(action.name.as_str(), "setTrue" | "setFalse") {
            bool_target_index(&comp.slots)
        } else {
            action_target_index(&comp.slots)
        };
        let target = target_index.and_then(|i| comp.slots.get(i));
        let tname = target.map(|s| s.name.clone()).unwrap_or_default();
        let ttype = target
            .map(|s| s.type_id)
            .unwrap_or(SoxValueType::Float as u8);
        (action.name.clone(), tname, ttype)
    };

    tracing::info!(comp_id, slot_id, action = %action_name, target = %target_slot, "SOX: invoke");

    // Nothing to set on a component with neither `out` nor `in` (S-119).
    if matches!(
        action_name.as_str(),
        "set" | "setNull" | "setTrue" | "setFalse"
    ) && target_slot.is_empty()
    {
        return error_msg(req.cmd, req.req_id, "invoke: component has no slot to set");
    }

    // Handle action based on name
    let new_value = match action_name.as_str() {
        "set" => {
            // The argument is read as a write to the slot is, by the
            // slot's type: 2 is the null bool (S-129). Every type but int
            // and bool was read as a float, which left a `double` or a
            // `long` slot holding a value of the wrong width (S-131).
            if matches!(
                SoxValueType::from_byte(target_type),
                None | Some(SoxValueType::Void)
            ) {
                return error_msg(req.cmd, req.req_id, "invoke: this slot cannot be set");
            }
            let arg = decode_slot_value(&mut reader, target_type);
            // `set` without its value sets nothing; said to the client
            // instead of being answered as done (S-119).
            if arg.is_none() {
                return error_msg(req.cmd, req.req_id, "invoke: set needs a value");
            }
            arg
        }
        "setTrue" => Some(SlotValue::Bool(true)),
        "setFalse" => Some(SlotValue::Bool(false)),
        // The null of the slot's own type; a type without one is refused
        // instead of being left holding a value it cannot hold (S-129).
        "setNull" => match null_for_type(target_type) {
            Some(null) => Some(null),
            None => {
                return error_msg(req.cmd, req.req_id, "invoke: this slot's type has no null");
            }
        },
        "save" | "hibernate" => {
            // Save/Hibernate: explicitly persist all user components to disk.
            // The loop that owns the socket takes a save before this
            // handler ([`save_invoke`]) and writes it with the tree's lock
            // let go (S-132). For any other caller it is written here, on
            // the calling thread.
            tracing::info!(action = %action_name, "SOX: saving user components");
            return save_invoke_response(
                req.req_id,
                ClientSave::new(tree, &action_name).written_now(),
            );
        }
        // Refused above; an unknown action used to write its argument to
        // the output as a float (S-123).
        _ => None,
    };

    if let Some(val) = new_value {
        let mut written: Option<usize> = None;
        if let Some(comp) = tree.get_mut(comp_id) {
            for (index, slot) in comp.slots.iter_mut().enumerate() {
                if slot.name == target_slot {
                    slot.value = val.clone();
                    // A Buf can be 64 KB of a client's bytes: only its
                    // length goes to the log.
                    match &val {
                        SlotValue::Buf(bytes) => {
                            tracing::info!(comp_id, slot = %slot.name, buf_len = bytes.len(), "SOX: action applied");
                        }
                        _ => {
                            tracing::info!(comp_id, slot = %slot.name, ?val, "SOX: action applied");
                        }
                    }
                    written = Some(index);
                    break;
                }
            }
        }
        if let Some(slot) = written.and_then(|index| u8::try_from(index).ok()) {
            tree.note_user_write(comp_id, slot);
        }
        if tree.is_user_added(comp_id) {
            tree.mark_dirty();
        }
    }

    SoxResponse::success(SoxCmd::Invoke, req.req_id)
}

/// write ('w') -- write a slot value on a component.
///
/// Request payload: u2 compId, u1 slotId, value (NO typeId prefix).
/// The Java editor's `val.encodeBinary(req)` writes the value directly
/// without a type discriminator. We determine the type from the existing slot.
fn handle_write(req: &SoxRequest, tree: &mut ComponentTree) -> SoxResponse {
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = match reader.read_u16() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing compId"),
    };
    let slot_id = match reader.read_u8() {
        Some(id) => id,
        None => return error_msg(req.cmd, req.req_id, "missing slotId"),
    };

    // Determine the slot type from the existing component schema.
    // If the slot doesn't exist yet, try to decode as float (most common).
    let type_id = tree
        .get(comp_id)
        .and_then(|c| c.slots.get(slot_id as usize))
        .map(|s| s.type_id)
        .unwrap_or(SoxValueType::Float as u8);

    let value = match decode_slot_value(&mut reader, type_id) {
        Some(v) => v,
        None => return error_msg(req.cmd, req.req_id, "bad value"),
    };

    // Verify the component exists.
    let Some(comp) = tree.get(comp_id) else {
        return error_msg(req.cmd, req.req_id, "unknown comp");
    };
    let _ = comp; // drop immutable borrow

    // Update or create the slot value in the tree.
    if let Some(comp) = tree.get_mut(comp_id) {
        // Auto-extend slots if needed (for dynamically added components)
        while comp.slots.len() <= slot_id as usize {
            comp.slots.push(VirtualSlot {
                name: format!("slot{}", comp.slots.len()),
                type_id,
                flags: SLOT_FLAG_RUNTIME,
                value: SlotValue::Null,
            });
        }
        let slot = &mut comp.slots[slot_id as usize];
        slot.type_id = type_id;
        tracing::info!(comp_id, slot_id, name = %slot.name, ?value, "SOX: slot value updated");
        slot.value = value;
    }
    tree.note_user_write(comp_id, slot_id);

    // Mark dirty if this is a user-added component
    if tree.is_user_added(comp_id) {
        tree.mark_dirty();
    }

    // Response: just 'W' + replyNum (no extra data — Java client only reads these 2 bytes)
    SoxResponse::success(SoxCmd::Write, req.req_id)
}

/// Extract write request details from a SOX write command.
///
/// Returns a `WriteRequest` if the request is a valid write.
/// The tree is needed to determine the slot's type (no typeId on the wire).
pub fn parse_write_request(req: &SoxRequest, tree: &ComponentTree) -> Option<WriteRequest> {
    if req.cmd != SoxCmd::Write {
        return None;
    }
    let mut reader = SoxReader::new(&req.payload);
    let comp_id = reader.read_u16()?;
    let slot_id = reader.read_u8()?;
    let type_id = tree
        .get(comp_id)
        .and_then(|c| c.slots.get(slot_id as usize))
        .map(|s| s.type_id)
        .unwrap_or(SoxValueType::Float as u8);
    let value = decode_slot_value(&mut reader, type_id)?;
    Some(WriteRequest {
        comp_id,
        slot_id,
        value,
    })
}

/// A parsed write request that can be forwarded to the engine.
#[derive(Debug, Clone)]
pub struct WriteRequest {
    pub comp_id: u16,
    pub slot_id: u8,
    pub value: SlotValue,
}

impl WriteRequest {
    /// If this write targets a channel-mapped component, return the
    /// engine channel ID and the float value to write.
    ///
    /// Only a channel component counts, and only while the engine has its
    /// channel. Slot 6 ("out") is the primary writable output.
    pub fn to_channel_write(&self, tree: &ComponentTree) -> Option<(u32, f64)> {
        if !tree.is_channel_comp(self.comp_id) {
            return None;
        }
        // Only slot 6 ("out") is writable for channel components.
        if self.slot_id != 6 {
            return None;
        }
        let comp = tree.get(self.comp_id)?;
        // Extract channel ID from the "channel" slot (index 2).
        let channel_id = match &comp.slots.get(2)?.value {
            SlotValue::Int(id) => *id as u32,
            _ => return None,
        };
        // Removed by a reload (R-66): the write would wait for a channel
        // of that id to come back.
        if tree.missing_channels.contains(&channel_id) {
            tracing::warn!(
                comp_id = self.comp_id,
                channel_id,
                "SOX: write to a channel that is no longer in the engine; not sent"
            );
            return None;
        }
        let value = match &self.value {
            SlotValue::Float(v) => *v as f64,
            SlotValue::Double(v) => *v,
            SlotValue::Int(v) => *v as f64,
            _ => return None,
        };
        // Not a number: nothing is sent to an output (S-131).
        if !value.is_finite() {
            tracing::warn!(
                comp_id = self.comp_id,
                channel_id,
                "SOX: channel write not sent: the value is not a finite number"
            );
            return None;
        }
        Some((channel_id, value))
    }
}

// ---- Tests ----

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_channels() -> Vec<ChannelInfo> {
        vec![
            ChannelInfo {
                id: 1113,
                label: "AI1 10K Therm".into(),
                channel_type: "analog".into(),
                direction: "AI".into(),
                enabled: true,
                status: "ok".into(),
                cur: 72.5,
                raw: 2048.0,
            },
            ChannelInfo {
                id: 1713,
                label: "AI7 Wall Temp".into(),
                channel_type: "analog".into(),
                direction: "AI".into(),
                enabled: true,
                status: "ok".into(),
                cur: 78.0,
                raw: 1900.0,
            },
            ChannelInfo {
                id: 2100,
                label: "DI1 Status".into(),
                channel_type: "digital".into(),
                direction: "DI".into(),
                enabled: true,
                status: "ok".into(),
                cur: 1.0,
                raw: 1.0,
            },
        ]
    }

    // ---- ComponentTree tests ----

    #[test]
    fn tree_new_is_empty() {
        let tree = ComponentTree::new();
        assert!(tree.is_empty());
        assert_eq!(tree.len(), 0);
    }

    #[test]
    fn tree_add_and_get() {
        let mut tree = ComponentTree::new();
        tree.add(VirtualComponent {
            comp_id: 0,
            parent_id: NO_PARENT,
            name: "app".into(),
            type_name: "sys::App".into(),
            kit_id: 0,
            type_id: 0,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        assert_eq!(tree.len(), 1);
        assert!(!tree.is_empty());
        let comp = tree.get(0).unwrap();
        assert_eq!(comp.name, "app");
        assert_eq!(comp.parent_id, NO_PARENT);
    }

    #[test]
    fn tree_parent_child_registration() {
        let mut tree = ComponentTree::new();
        tree.add(VirtualComponent {
            comp_id: 0,
            parent_id: NO_PARENT,
            name: "app".into(),
            type_name: "sys::App".into(),
            kit_id: 0,
            type_id: 0,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.add(VirtualComponent {
            comp_id: 1,
            parent_id: 0,
            name: "service".into(),
            type_name: "sys::Folder".into(),
            kit_id: 0,
            type_id: 1,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        let root = tree.get(0).unwrap();
        assert_eq!(root.children, vec![1]);
    }

    #[test]
    fn from_channels_creates_root() {
        let tree = ComponentTree::from_channels(&[]);
        let root = tree.get(0).unwrap();
        assert_eq!(root.name, "app");
        assert_eq!(root.type_name, "sys::App");
        assert_eq!(root.parent_id, NO_PARENT);
    }

    #[test]
    fn from_channels_creates_service_folder() {
        let tree = ComponentTree::from_channels(&[]);
        let svc = tree.get(1).unwrap();
        assert_eq!(svc.name, "service");
        assert_eq!(svc.parent_id, 0);
        assert!(svc.children.contains(&2));
        assert!(svc.children.contains(&3));
        assert!(svc.children.contains(&4));
    }

    #[test]
    fn from_channels_creates_io_folder() {
        let tree = ComponentTree::from_channels(&[]);
        let io = tree.get(5).unwrap();
        assert_eq!(io.name, "io");
        assert_eq!(io.parent_id, 0);
    }

    #[test]
    fn from_channels_creates_control_folder() {
        let tree = ComponentTree::from_channels(&[]);
        let ctrl = tree.get(6).unwrap();
        assert_eq!(ctrl.name, "control");
        assert_eq!(ctrl.parent_id, 0);
    }

    #[test]
    fn from_channels_builds_correct_tree_structure() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);

        // 7 fixed nodes + 3 channel nodes = 10
        assert_eq!(tree.len(), 10);

        // Root children: service(1), io(5), control(6)
        let root = tree.get(0).unwrap();
        assert!(root.children.contains(&1));
        assert!(root.children.contains(&5));
        assert!(root.children.contains(&6));
    }

    #[test]
    fn from_channels_maps_channels_to_components() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);

        let ch1 = tree.get(100).unwrap();
        assert_eq!(ch1.name, "ch_1113");
        assert_eq!(ch1.parent_id, 5);
        assert_eq!(ch1.type_name, "control::NumericPoint");

        let ch2 = tree.get(101).unwrap();
        assert_eq!(ch2.name, "ch_1713");

        let ch3 = tree.get(102).unwrap();
        assert_eq!(ch3.name, "ch_2100");
        assert_eq!(ch3.type_name, "control::BooleanPoint");
    }

    #[test]
    fn channel_component_has_correct_slots() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);

        let ch = tree.get(100).unwrap();
        // 9 slots: meta, channelName, channel, pointQuery, pointQuerySize,
        //          pointQueryStatus, out, curStatus, enabled
        assert_eq!(ch.slots.len(), 9);
        assert_eq!(ch.slots[0].name, "meta");
        assert_eq!(ch.slots[1].name, "channelName");
        assert_eq!(ch.slots[2].name, "channel");
        assert_eq!(ch.slots[3].name, "pointQuery");
        assert_eq!(ch.slots[4].name, "pointQuerySize");
        assert_eq!(ch.slots[5].name, "pointQueryStatus");
        assert_eq!(ch.slots[6].name, "out");
        assert_eq!(ch.slots[7].name, "curStatus");
        assert_eq!(ch.slots[8].name, "enabled");

        // meta encodes canvas position: x=2, y=2 for first channel (index 0)
        assert_eq!(
            ch.slots[0].value,
            SlotValue::Int(encode_meta_with_pos(2, 2))
        ); // meta with position
        assert_eq!(ch.slots[2].value, SlotValue::Int(1113)); // channel
        assert_eq!(ch.slots[6].value, SlotValue::Float(72.5)); // out
        assert_eq!(ch.slots[8].value, SlotValue::Bool(true)); // enabled
    }

    #[test]
    fn io_folder_has_channel_children() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);
        let io = tree.get(5).unwrap();
        assert_eq!(io.children.len(), 3);
        assert!(io.children.contains(&100));
        assert!(io.children.contains(&101));
        assert!(io.children.contains(&102));
    }

    #[test]
    fn tree_with_10_channels_has_correct_count() {
        let channels: Vec<ChannelInfo> = (0..10)
            .map(|i| ChannelInfo {
                id: 1000 + i,
                label: format!("ch_{}", 1000 + i),
                channel_type: "analog".into(),
                direction: "AI".into(),
                enabled: true,
                status: "ok".into(),
                cur: i as f64,
                raw: i as f64,
            })
            .collect();
        let tree = ComponentTree::from_channels(&channels);
        // 7 fixed + 10 channel = 17
        assert_eq!(tree.len(), 17);
    }

    #[test]
    fn update_from_channels_detects_changes() {
        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);

        let mut updated = sample_channels();
        updated[0].cur = 75.0;
        let changed = tree.update_from_channels(&updated);
        assert!(changed.contains(&100));
        assert!(!changed.contains(&101));
    }

    #[test]
    fn update_from_channels_no_changes() {
        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        let changed = tree.update_from_channels(&channels);
        assert!(changed.is_empty());
    }

    // ---- Status conversion tests ----

    #[test]
    fn status_to_int_converts_correctly() {
        assert_eq!(status_to_int("ok"), 0);
        assert_eq!(status_to_int("OK"), 0);
        assert_eq!(status_to_int("fault"), 1);
        assert_eq!(status_to_int("down"), 2);
        assert_eq!(status_to_int("disabled"), 3);
        assert_eq!(status_to_int("stale"), 4);
        assert_eq!(status_to_int("unknown"), 1);
    }

    #[test]
    fn int_to_status_converts_correctly() {
        assert_eq!(int_to_status(0), "ok");
        assert_eq!(int_to_status(1), "fault");
        assert_eq!(int_to_status(2), "down");
        assert_eq!(int_to_status(3), "disabled");
        assert_eq!(int_to_status(4), "stale");
        assert_eq!(int_to_status(99), "fault");
    }

    // ---- Slot value encoding tests ----

    #[test]
    fn encode_bool_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Bool(true));
        assert_eq!(resp.payload, vec![1]);
    }

    #[test]
    fn encode_int_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Int(256));
        assert_eq!(resp.payload, 256i32.to_be_bytes().to_vec());
    }

    #[test]
    fn encode_float_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Float(1.5));
        assert_eq!(resp.payload, 1.5f32.to_be_bytes().to_vec());
    }

    #[test]
    fn encode_str_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Str("hi".into()));
        // Sedona Str format: u2(len+1) + bytes + 0x00
        assert_eq!(resp.payload, vec![0, 3, b'h', b'i', 0x00]);
    }

    #[test]
    fn encode_null_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Null);
        assert!(resp.payload.is_empty());
    }

    #[test]
    fn encode_buf_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Buf(vec![0xAA, 0xBB]));
        assert_eq!(resp.payload, vec![0, 2, 0xAA, 0xBB]);
    }

    #[test]
    fn encode_long_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Long(0x0102030405060708));
        assert_eq!(resp.payload, 0x0102030405060708i64.to_be_bytes().to_vec());
    }

    #[test]
    fn encode_double_value() {
        let mut resp = SoxResponse::success(SoxCmd::Event, 0);
        encode_slot_value(&mut resp, &SlotValue::Double(3.14));
        assert_eq!(resp.payload, 3.14f64.to_be_bytes().to_vec());
    }

    // ---- Decode slot value tests ----

    #[test]
    fn decode_bool_value() {
        let data = [1u8];
        let mut r = SoxReader::new(&data);
        assert_eq!(
            decode_slot_value(&mut r, SoxValueType::Bool as u8),
            Some(SlotValue::Bool(true))
        );
    }

    #[test]
    fn decode_int_value() {
        let data = 42i32.to_be_bytes();
        let mut r = SoxReader::new(&data);
        assert_eq!(
            decode_slot_value(&mut r, SoxValueType::Int as u8),
            Some(SlotValue::Int(42))
        );
    }

    #[test]
    fn decode_float_value() {
        let data = 72.5f32.to_be_bytes();
        let mut r = SoxReader::new(&data);
        let val = decode_slot_value(&mut r, SoxValueType::Float as u8).unwrap();
        match val {
            SlotValue::Float(v) => assert!((v - 72.5).abs() < 0.001),
            _ => panic!("expected Float"),
        }
    }

    #[test]
    fn decode_buf_value() {
        let mut data = Vec::new();
        data.extend_from_slice(&3u16.to_be_bytes());
        data.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        let mut r = SoxReader::new(&data);
        assert_eq!(
            decode_slot_value(&mut r, SoxValueType::Buf as u8),
            Some(SlotValue::Buf(vec![0xAA, 0xBB, 0xCC]))
        );
    }

    // ---- Handler tests ----

    #[test]
    fn handle_read_schema_response_format() {
        let req = SoxRequest {
            cmd: SoxCmd::ReadSchema,
            req_id: 10,
            payload: Vec::new(),
        };
        let resp = handle_read_schema(&req);
        let bytes = resp.to_bytes();
        assert_eq!(bytes[0], b'V');
        assert_eq!(bytes[1], 10);
        assert_eq!(bytes[2], DEFAULT_KITS.len() as u8);
    }

    #[test]
    fn handle_read_version_response() {
        let req = SoxRequest {
            cmd: SoxCmd::ReadVersion,
            req_id: 5,
            payload: Vec::new(),
        };
        let resp = handle_read_version(&req);
        assert_eq!(resp.cmd, b'Y');
        assert_eq!(resp.req_id, 5);
        // Payload starts with null-terminated platformId "EacIo"
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_str(), Some("EacIo".into())); // platformId
        assert_eq!(r.read_u8(), Some(0x00)); // scodeFlags
    }

    #[test]
    fn handle_read_comp_root() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.push(b't');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 1,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'C');
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(0)); // comp_id
        assert_eq!(r.read_u8(), Some(b't')); // what byte echoed back
        assert_eq!(r.read_u8(), Some(0)); // kit_id (sys)
        assert_eq!(r.read_u8(), Some(10)); // type_id (App)
        assert_eq!(r.read_str(), Some("app".into()));
        assert_eq!(r.read_u16(), Some(NO_PARENT));
        assert_eq!(r.read_u8(), Some(0xFF)); // permissions
        let child_count = r.read_u8().unwrap();
        assert_eq!(child_count, 3); // service, io, control
    }

    #[test]
    fn handle_read_comp_channel() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(b'c');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 2,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'C');
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(100));
    }

    #[test]
    fn handle_read_comp_nonexistent() {
        let tree = ComponentTree::from_channels(&[]);
        let mut payload = Vec::new();
        payload.extend_from_slice(&999u16.to_be_bytes());
        payload.push(b't');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 3,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn handle_read_comp_links_mode() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u16.to_be_bytes());
        payload.push(b'l');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 4,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'C');
        // No links — payload should contain compId(0) + what('l') + 0xFFFF terminator
        // Payload: [0x00, 0x00, b'l', 0xFF, 0xFF]
        let payload = &resp.payload;
        assert_eq!(payload.len(), 5); // u2 compId + u1 what + u2 terminator
        assert_eq!(payload[3], 0xFF);
        assert_eq!(payload[4], 0xFF);
    }

    // ---- Subscription tests ----

    #[test]
    fn subscribe_adds_watcher() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        assert!(subs.is_subscribed(1, 100));
        assert_eq!(subs.total_subscriptions(), 1);
    }

    #[test]
    fn subscribe_multiple_sessions() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        subs.subscribe(2, 100);
        let watchers = subs.get_watchers(100).unwrap();
        assert_eq!(watchers.len(), 2);
        assert!(watchers.contains(&1));
        assert!(watchers.contains(&2));
    }

    #[test]
    fn unsubscribe_removes_watcher() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        subs.subscribe(1, 101);
        subs.unsubscribe(1, 100);
        assert!(!subs.is_subscribed(1, 100));
        assert!(subs.is_subscribed(1, 101));
    }

    #[test]
    fn unsubscribe_all_cleans_session() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        subs.subscribe(1, 101);
        subs.subscribe(1, 102);
        subs.subscribe(2, 100);
        subs.unsubscribe_all(1);
        assert!(!subs.is_subscribed(1, 100));
        assert!(!subs.is_subscribed(1, 101));
        assert!(!subs.is_subscribed(1, 102));
        assert!(subs.is_subscribed(2, 100));
    }

    #[test]
    fn unsubscribe_nonexistent_is_noop() {
        let mut subs = SubscriptionManager::new();
        subs.unsubscribe(99, 100);
        subs.unsubscribe_all(99);
        assert_eq!(subs.total_subscriptions(), 0);
    }

    #[test]
    fn session_components_returns_comps() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        subs.subscribe(1, 200);
        let comps = subs.session_components(1).unwrap();
        assert_eq!(comps.len(), 2);
        assert!(comps.contains(&100));
        assert!(comps.contains(&200));
    }

    // ---- COV event tests ----

    #[test]
    fn build_events_for_subscribed_components() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);

        let events = subs.build_events(&[100], &tree);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].0, 1); // session_id
                                    // Event payload starts with 'e' (lowercase unsolicited event), 0xFF
        assert_eq!(events[0].1[0], b'e');
        assert_eq!(events[0].1[1], 0xFF);
    }

    #[test]
    fn build_events_no_watchers() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);
        let subs = SubscriptionManager::new();
        let events = subs.build_events(&[100], &tree);
        assert!(events.is_empty());
    }

    #[test]
    fn build_events_multiple_watchers() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        subs.subscribe(2, 100);
        let events = subs.build_events(&[100], &tree);
        assert_eq!(events.len(), 2);
        let session_ids: HashSet<u16> = events.iter().map(|(s, _)| *s).collect();
        assert!(session_ids.contains(&1));
        assert!(session_ids.contains(&2));
    }

    // ---- Handler integration tests ----

    #[test]
    fn handle_subscribe_via_request() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(0xFF);
        let req = SoxRequest {
            cmd: SoxCmd::Subscribe,
            req_id: 20,
            payload,
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'S');
        assert!(subs.is_subscribed(1, 100));
    }

    #[test]
    fn handle_unsubscribe_via_request() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 100);
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(0xFF);
        let req = SoxRequest {
            cmd: SoxCmd::Unsubscribe,
            req_id: 21,
            payload,
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'U');
        assert!(!subs.is_subscribed(1, 100));
    }

    #[test]
    fn handle_write_valid_slot() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6); // slot_id (out)
        payload.extend_from_slice(&75.0f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Write,
            req_id: 30,
            payload,
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'W');
    }

    #[test]
    fn handle_write_auto_extends_slots() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(99); // slot beyond current len → auto-extended
        payload.extend_from_slice(&42.0f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Write,
            req_id: 31,
            payload,
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'W'); // success — slot auto-created
                                    // Verify the slot was created with the written value
        let comp = tree.get(100).unwrap();
        assert!(comp.slots.len() > 99);
        assert_eq!(comp.slots[99].value, SlotValue::Float(42.0));
    }

    #[test]
    fn handle_write_unknown_comp() {
        let mut tree = ComponentTree::from_channels(&[]);
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&999u16.to_be_bytes());
        payload.push(0);
        payload.extend_from_slice(&0.0f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Write,
            req_id: 32,
            payload,
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn handle_unsupported_command() {
        let mut tree = ComponentTree::from_channels(&[]);
        let mut subs = SubscriptionManager::new();
        let req = SoxRequest {
            cmd: SoxCmd::Add,
            req_id: 40,
            payload: Vec::new(),
        };
        let resp = handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(resp.cmd, b'!');
    }

    // ---- WriteRequest tests ----

    #[test]
    fn parse_write_request_valid() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6); // slot_id=6 ("out", Float type)
        payload.extend_from_slice(&72.5f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Write,
            req_id: 0,
            payload,
        };
        let wr = parse_write_request(&req, &tree).unwrap();
        assert_eq!(wr.comp_id, 100);
        assert_eq!(wr.slot_id, 6);
        assert_eq!(wr.value, SlotValue::Float(72.5));
    }

    #[test]
    fn parse_write_request_non_write_cmd() {
        let tree = ComponentTree::from_channels(&[]);
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 0,
            payload: Vec::new(),
        };
        assert!(parse_write_request(&req, &tree).is_none());
    }

    #[test]
    fn write_request_to_channel_write() {
        let channels = sample_channels();
        let tree = ComponentTree::from_channels(&channels);
        let wr = WriteRequest {
            comp_id: 100,
            slot_id: 6, // "out" slot (index 6 in new layout)
            value: SlotValue::Float(80.0),
        };
        let (ch_id, val) = wr.to_channel_write(&tree).unwrap();
        assert_eq!(ch_id, 1113);
        assert!((val - 80.0).abs() < 0.001);
    }

    #[test]
    fn write_request_non_channel_comp() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let wr = WriteRequest {
            comp_id: 0,
            slot_id: 1,
            value: SlotValue::Float(0.0),
        };
        assert!(wr.to_channel_write(&tree).is_none());
    }

    #[test]
    fn write_request_wrong_slot() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let wr = WriteRequest {
            comp_id: 100,
            slot_id: 0, // "meta" slot, not the writable "out" slot
            value: SlotValue::Float(0.0),
        };
        assert!(wr.to_channel_write(&tree).is_none());
    }

    // ---- SlotValue type_id tests ----

    #[test]
    fn slot_value_type_ids() {
        assert_eq!(SlotValue::Bool(true).type_id(), SoxValueType::Bool as u8);
        assert_eq!(SlotValue::Int(0).type_id(), SoxValueType::Int as u8);
        assert_eq!(SlotValue::Long(0).type_id(), SoxValueType::Long as u8);
        assert_eq!(SlotValue::Float(0.0).type_id(), SoxValueType::Float as u8);
        assert_eq!(SlotValue::Double(0.0).type_id(), SoxValueType::Double as u8);
        assert_eq!(SlotValue::Buf(vec![]).type_id(), SoxValueType::Buf as u8);
        assert_eq!(SlotValue::Null.type_id(), SoxValueType::Void as u8);
    }

    // ---- Channel ID preservation test ----

    #[test]
    fn channel_to_component_preserves_ids() {
        let channels = vec![ChannelInfo {
            id: 5555,
            label: "special".into(),
            channel_type: "analog".into(),
            direction: "AI".into(),
            enabled: true,
            status: "ok".into(),
            cur: 42.0,
            raw: 2000.0,
        }];
        let tree = ComponentTree::from_channels(&channels);
        let comp = tree.get(100).unwrap();
        // channel ID is now at slot index 2 ("channel")
        assert_eq!(comp.slots[2].value, SlotValue::Int(5555));
    }

    // ---- Error response tests ----

    #[test]
    fn error_msg_includes_text() {
        let resp = error_msg(SoxCmd::Write, 7, "bad slot");
        let bytes = resp.to_bytes();
        assert_eq!(bytes[0], b'!');
        assert_eq!(bytes[1], 7);
        // write_str is null-terminated: "bad slot" + 0x00
        assert_eq!(bytes[2], b'b'); // first char of "bad slot"
        assert_eq!(bytes[bytes.len() - 1], 0x00); // null terminator
        assert_eq!(bytes.len(), 2 + 8 + 1); // header + "bad slot" + NUL
    }

    #[test]
    fn handle_read_comp_missing_comp_id() {
        let tree = ComponentTree::from_channels(&[]);
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 50,
            payload: Vec::new(), // no comp_id
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn handle_read_comp_config_mode_includes_slots() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(b'c'); // config mode
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 60,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'C');
        // Config mode: comp_id + what + config slot values (no tree structure)
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(100)); // comp_id
        assert_eq!(r.read_u8(), Some(b'c')); // what byte echoed back
                                             // Config slots: meta (Int with position encoding) and pointQuery (Str="")
                                             // meta: i4(encode_meta_with_pos(2, 2)) for first channel (index 0)
        assert_eq!(r.read_i32(), Some(encode_meta_with_pos(2, 2)));
        // pointQuery: u2(1) + 0x00 (empty string with null terminator)
        assert_eq!(r.read_u16(), Some(1)); // size=1 (just the null)
        assert_eq!(r.read_u8(), Some(0x00)); // null terminator
    }

    // ---- ManifestDb tests ----

    #[test]
    fn manifest_db_new_is_empty() {
        let db = ManifestDb::new();
        assert_eq!(db.type_count(), 0);
        assert!(db.get_slots(0, 0).is_none());
    }

    #[test]
    fn manifest_db_parse_sys_component() {
        // Minimal sys manifest with Component type (id=9, has meta slot)
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="sys" checksum="d3984c51" version="1.2.28">
<type id="9" name="Component" sizeof="60">
  <slot id="0" name="meta" type="int" flags="c" default="1"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        let count = db.parse_kit_manifest(xml, 0); // kit_index=0 for sys
        assert_eq!(count, 1);
        let slots = db.get_slots(0, 9).unwrap();
        // Component has no base, so no inherited meta — just its own meta slot
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].name, "meta");
        assert_eq!(slots[0].type_id, SoxValueType::Int as u8);
        assert_eq!(slots[0].flags, SLOT_FLAG_CONFIG);
        assert_eq!(slots[0].default_value, SlotValue::Int(1));
    }

    #[test]
    fn manifest_db_parse_type_with_base() {
        // Type with base="sys::Component" should get inherited meta slot prepended
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="14" name="ConstFloat" sizeof="64" base="sys::Component">
  <slot id="0" name="out" type="float" flags="c"/>
  <slot id="1" name="set" type="float" flags="a"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        let count = db.parse_kit_manifest(xml, 2); // kit_index=2 for control
        assert_eq!(count, 1);
        let slots = db.get_slots(2, 14).unwrap();
        // Should have: meta (inherited) + out + set = 3 slots
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[0].name, "meta");
        assert_eq!(slots[0].flags, SLOT_FLAG_CONFIG);
        assert_eq!(slots[1].name, "out");
        assert_eq!(slots[1].type_id, SoxValueType::Float as u8);
        assert_eq!(slots[1].flags, SLOT_FLAG_CONFIG);
        assert_eq!(slots[2].name, "set");
        assert_eq!(slots[2].type_id, SoxValueType::Float as u8);
        assert_eq!(slots[2].flags, SLOT_FLAG_ACTION);
    }

    #[test]
    fn manifest_db_parse_self_closing_type() {
        // Self-closing type (no slots, like sys::void)
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="sys" checksum="d3984c51" version="1.2.28">
<type id="0" name="void" sizeof="0"/>
<type id="1" name="bool" sizeof="1"/>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        let count = db.parse_kit_manifest(xml, 0);
        assert_eq!(count, 2);
        // void (no base, no slots)
        let slots = db.get_slots(0, 0).unwrap();
        assert_eq!(slots.len(), 0);
        // bool (no base, no slots)
        let slots = db.get_slots(0, 1).unwrap();
        assert_eq!(slots.len(), 0);
    }

    /// quick-xml 0.38 and later refuse a `&` in text that does not start a
    /// reference unless told otherwise; 0.37 passed it as text. Stopping
    /// there would lose every type after it (S-146).
    #[test]
    fn a_bare_ampersand_in_text_does_not_end_the_manifest() {
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="sys" checksum="d3984c51" version="1.2.28"> R&D
<type id="0" name="void" sizeof="0"/> a & b
<type id="1" name="bool" sizeof="1"/> &
<type id="2" name="byte" sizeof="1"/>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        assert_eq!(db.parse_kit_manifest(xml, 0), 3);
        assert!(db.get_slots(0, 2).is_some());
    }

    #[test]
    fn manifest_db_parse_eacio_analog_input() {
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="EacIo" checksum="6f9da65b" version="1.2.30">
<type id="0" name="AnalogInput" sizeof="368" base="sys::Component">
  <slot id="0" name="channelName" type="sys::Buf" flags="s" default=""/>
  <slot id="1" name="channel" type="int"/>
  <slot id="2" name="pointQuery" type="sys::Buf" flags="cs"/>
  <slot id="3" name="pointQuerySize" type="int"/>
  <slot id="4" name="pointQueryStatus" type="bool"/>
  <slot id="5" name="out" type="float" default="0.0"/>
  <slot id="6" name="curStatus" type="sys::Buf" flags="s" default="na"/>
  <slot id="7" name="enabled" type="bool"/>
  <slot id="8" name="query" type="void" flags="a"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        let count = db.parse_kit_manifest(xml, 1); // kit_index=1 for EacIo
        assert_eq!(count, 1);
        let slots = db.get_slots(1, 0).unwrap();
        // meta (inherited) + 9 own slots = 10
        assert_eq!(slots.len(), 10);
        assert_eq!(slots[0].name, "meta");
        assert_eq!(slots[1].name, "channelName");
        assert_eq!(slots[1].type_id, SoxValueType::Buf as u8);
        assert_eq!(slots[1].flags, SLOT_FLAG_RUNTIME); // 's' flag alone = runtime
        assert_eq!(slots[6].name, "out");
        assert_eq!(slots[6].type_id, SoxValueType::Float as u8);
        assert_eq!(slots[6].default_value, SlotValue::Float(0.0));
        assert_eq!(slots[7].name, "curStatus");
        assert_eq!(slots[7].default_value, SlotValue::Str("na".into()));
        assert_eq!(slots[9].name, "query");
        assert_eq!(slots[9].flags, SLOT_FLAG_ACTION);
    }

    #[test]
    fn manifest_db_sedona_type_mapping() {
        assert_eq!(sedona_type_to_sox("int"), SoxValueType::Int as u8);
        assert_eq!(sedona_type_to_sox("float"), SoxValueType::Float as u8);
        assert_eq!(sedona_type_to_sox("bool"), SoxValueType::Bool as u8);
        assert_eq!(sedona_type_to_sox("void"), SoxValueType::Void as u8);
        assert_eq!(sedona_type_to_sox("sys::Buf"), SoxValueType::Buf as u8);
        assert_eq!(sedona_type_to_sox("byte"), SoxValueType::Byte as u8);
        assert_eq!(sedona_type_to_sox("short"), SoxValueType::Short as u8);
        assert_eq!(sedona_type_to_sox("long"), SoxValueType::Long as u8);
        assert_eq!(sedona_type_to_sox("double"), SoxValueType::Double as u8);
        // Unknown type defaults to Int
        assert_eq!(sedona_type_to_sox("somethingElse"), SoxValueType::Int as u8);
    }

    #[test]
    fn manifest_db_sedona_flags_mapping() {
        assert_eq!(sedona_flags_to_slot_flags("c"), SLOT_FLAG_CONFIG);
        assert_eq!(sedona_flags_to_slot_flags("a"), SLOT_FLAG_ACTION);
        assert_eq!(sedona_flags_to_slot_flags("cs"), SLOT_FLAG_CONFIG); // config + string hint
        assert_eq!(sedona_flags_to_slot_flags("s"), SLOT_FLAG_RUNTIME); // string hint alone = runtime
        assert_eq!(sedona_flags_to_slot_flags(""), SLOT_FLAG_RUNTIME); // no flags = runtime
        assert_eq!(
            sedona_flags_to_slot_flags("o"),
            SLOT_FLAG_OPERATOR | SLOT_FLAG_RUNTIME
        );
    }

    #[test]
    fn manifest_db_default_value_parsing() {
        let int_type = SoxValueType::Int as u8;
        let float_type = SoxValueType::Float as u8;
        let bool_type = SoxValueType::Bool as u8;
        let buf_type = SoxValueType::Buf as u8;

        assert_eq!(
            parse_default_value(int_type, Some("42")),
            SlotValue::Int(42)
        );
        assert_eq!(
            parse_default_value(float_type, Some("3.14")),
            SlotValue::Float(3.14)
        );
        assert_eq!(
            parse_default_value(bool_type, Some("true")),
            SlotValue::Bool(true)
        );
        assert_eq!(
            parse_default_value(bool_type, Some("false")),
            SlotValue::Bool(false)
        );
        assert_eq!(
            parse_default_value(buf_type, Some("hello")),
            SlotValue::Str("hello".into())
        );
        assert_eq!(
            parse_default_value(buf_type, Some("")),
            SlotValue::Str(String::new())
        );
        assert_eq!(parse_default_value(int_type, None), SlotValue::Int(0));
        assert_eq!(parse_default_value(float_type, None), SlotValue::Float(0.0));
    }

    #[test]
    fn manifest_db_slots_to_virtual() {
        let manifest_slots = vec![
            ManifestSlot {
                name: "meta".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                default_value: SlotValue::Int(1),
            },
            ManifestSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_CONFIG,
                default_value: SlotValue::Float(0.0),
            },
        ];
        let virtual_slots = ManifestDb::slots_to_virtual(&manifest_slots);
        assert_eq!(virtual_slots.len(), 2);
        assert_eq!(virtual_slots[0].name, "meta");
        assert_eq!(virtual_slots[0].value, SlotValue::Int(1));
        assert_eq!(virtual_slots[1].name, "out");
        assert_eq!(virtual_slots[1].value, SlotValue::Float(0.0));
    }

    #[test]
    fn manifest_db_handle_add_uses_manifest() {
        // Load a manifest with ConstFloat, then verify handle_add uses it
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="14" name="ConstFloat" sizeof="64" base="sys::Component">
  <slot id="0" name="out" type="float" flags="c"/>
  <slot id="1" name="set" type="float" flags="a"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        db.parse_kit_manifest(xml, 2);
        let manifest_db = Arc::new(db);

        let mut tree = ComponentTree::new_with_manifest(manifest_db);
        // Add root and a parent folder
        tree.add(VirtualComponent {
            comp_id: 0,
            parent_id: NO_PARENT,
            name: "app".into(),
            type_name: "sys::App".into(),
            kit_id: 0,
            type_id: 10,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.add(VirtualComponent {
            comp_id: 6,
            parent_id: 0,
            name: "control".into(),
            type_name: "sys::Folder".into(),
            kit_id: 0,
            type_id: 11,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // Add a ConstFloat (kit=2, type=14) under control folder
        let mut payload = Vec::new();
        payload.extend_from_slice(&6u16.to_be_bytes()); // parentId=6
        payload.push(2); // kitId=2 (control)
        payload.push(14); // typeId=14 (ConstFloat)
                          // name (null-terminated)
        payload.extend_from_slice(b"myConst\0");

        let req = SoxRequest {
            cmd: SoxCmd::Add,
            req_id: 1,
            payload,
        };
        let resp = handle_add(&req, &mut tree);
        assert_eq!(resp.cmd, b'A');

        // Check the new component has manifest-derived slots
        let new_id = u16::from_be_bytes([resp.payload[0], resp.payload[1]]);
        let comp = tree.get(new_id).unwrap();
        assert_eq!(comp.slots.len(), 3); // meta + out + set
        assert_eq!(comp.slots[0].name, "meta");
        assert_eq!(comp.slots[1].name, "out");
        assert_eq!(comp.slots[1].type_id, SoxValueType::Float as u8);
        assert_eq!(comp.slots[2].name, "set");
        assert_eq!(comp.slots[2].flags, SLOT_FLAG_ACTION);
    }

    #[test]
    fn manifest_db_handle_add_falls_back_to_hardcoded() {
        // With empty manifest db, handle_add should use hardcoded defaults
        let mut tree = ComponentTree::new(); // no manifest
        tree.add(VirtualComponent {
            comp_id: 0,
            parent_id: NO_PARENT,
            name: "app".into(),
            type_name: "sys::App".into(),
            kit_id: 0,
            type_id: 10,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });

        // Add a ConstFloat without manifest — should use hardcoded fallback
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u16.to_be_bytes()); // parentId=0
        payload.push(2); // kitId=2 (control)
        payload.push(14); // typeId=14 (ConstFloat)
        payload.extend_from_slice(b"c\0");

        let req = SoxRequest {
            cmd: SoxCmd::Add,
            req_id: 1,
            payload,
        };
        let resp = handle_add(&req, &mut tree);
        assert_eq!(resp.cmd, b'A');

        let new_id = u16::from_be_bytes([resp.payload[0], resp.payload[1]]);
        let comp = tree.get(new_id).unwrap();
        // Hardcoded ConstFloat has 4 slots: meta, out, set, setNull
        assert_eq!(comp.slots.len(), 4);
        assert_eq!(comp.slots[0].name, "meta");
        assert_eq!(comp.slots[1].name, "out");
    }

    #[test]
    fn manifest_db_load_from_repo_manifests() {
        // Test loading from the actual SedonaRepo manifests in the workspace
        let manifests_dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../SedonaRepo/2026-03-11_21-56-18/manifests"
        );
        let path = std::path::Path::new(manifests_dir);
        if !path.exists() {
            // Skip test if manifests not available (CI, etc.)
            return;
        }
        let db = ManifestDb::load(manifests_dir);
        // Should have loaded types from multiple kits
        assert!(
            db.type_count() > 20,
            "Expected >20 types, got {}",
            db.type_count()
        );

        // Verify specific types we know exist
        // sys::Component (kit=0, type=9)
        let sys_comp = db.get_slots(0, 9);
        assert!(sys_comp.is_some(), "sys::Component not found");
        assert_eq!(sys_comp.unwrap()[0].name, "meta");

        // control::ConstFloat (kit=2, type=14)
        let const_float = db.get_slots(2, 14);
        assert!(const_float.is_some(), "control::ConstFloat not found");
        let cf_slots = const_float.unwrap();
        assert_eq!(cf_slots[0].name, "meta"); // inherited
        assert_eq!(cf_slots[1].name, "out");
        assert_eq!(cf_slots[2].name, "set");

        // EacIo::AnalogInput (kit=1, type=0)
        let ai = db.get_slots(1, 0);
        assert!(ai.is_some(), "EacIo::AnalogInput not found");
        let ai_slots = ai.unwrap();
        assert_eq!(ai_slots[0].name, "meta"); // inherited
        assert_eq!(ai_slots[1].name, "channelName");

        // control::Add2 (kit=2, type=3)
        let add2 = db.get_slots(2, 3);
        assert!(add2.is_some(), "control::Add2 not found");
    }

    #[test]
    fn manifest_db_multiple_types_per_kit() {
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="3" name="Add2" sizeof="72" base="sys::Component">
  <slot id="0" name="out" type="float"/>
  <slot id="1" name="in1" type="float"/>
  <slot id="2" name="in2" type="float"/>
</type>
<type id="14" name="ConstFloat" sizeof="64" base="sys::Component">
  <slot id="0" name="out" type="float" flags="c"/>
  <slot id="1" name="set" type="float" flags="a"/>
</type>
<type id="18" name="Div2" sizeof="76" base="sys::Component">
  <slot id="0" name="out" type="float"/>
  <slot id="1" name="in1" type="float"/>
  <slot id="2" name="in2" type="float"/>
  <slot id="3" name="div0" type="bool"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        let count = db.parse_kit_manifest(xml, 2);
        assert_eq!(count, 3);

        // Add2: meta + 3 slots = 4
        let add2 = db.get_slots(2, 3).unwrap();
        assert_eq!(add2.len(), 4);
        assert_eq!(add2[0].name, "meta");
        assert_eq!(add2[1].name, "out");

        // ConstFloat: meta + 2 slots = 3
        let cf = db.get_slots(2, 14).unwrap();
        assert_eq!(cf.len(), 3);

        // Div2: meta + 4 slots = 5
        let div2 = db.get_slots(2, 18).unwrap();
        assert_eq!(div2.len(), 5);
        assert_eq!(div2[4].name, "div0");
        assert_eq!(div2[4].type_id, SoxValueType::Bool as u8);
    }

    // ---- Link tests ----

    #[test]
    fn handle_link_add() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // Add a link: from comp 100 slot 6 -> to comp 101 slot 1
        let mut payload = Vec::new();
        payload.push(b'a'); // subcmd = add
        payload.extend_from_slice(&100u16.to_be_bytes()); // fromCompId
        payload.push(6); // fromSlotId
        payload.extend_from_slice(&101u16.to_be_bytes()); // toCompId
        payload.push(1); // toSlotId
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 10,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'L');
        assert_eq!(resp.req_id, 10);
        // Verify link is stored on the destination component
        let comp = tree.get(101).unwrap();
        assert_eq!(comp.links.len(), 1);
        assert_eq!(comp.links[0].from_comp, 100);
        assert_eq!(comp.links[0].from_slot, 6);
        assert_eq!(comp.links[0].to_comp, 101);
        assert_eq!(comp.links[0].to_slot, 1);
    }

    #[test]
    fn handle_link_delete() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // First add a link
        tree.add_link(100, 6, 101, 1);
        assert_eq!(tree.get(101).unwrap().links.len(), 1);
        // Now delete it via handler
        let mut payload = Vec::new();
        payload.push(b'd'); // subcmd = delete
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6);
        payload.extend_from_slice(&101u16.to_be_bytes());
        payload.push(1);
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 11,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'L');
        assert_eq!(tree.get(101).unwrap().links.len(), 0);
    }

    #[test]
    fn handle_link_add_duplicate_fails() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        tree.add_link(100, 6, 101, 1);
        // Try adding the same link again — should fail
        let mut payload = Vec::new();
        payload.push(b'a');
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6);
        payload.extend_from_slice(&101u16.to_be_bytes());
        payload.push(1);
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 12,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'!'); // error
    }

    /// Regression: when a target slot already has an incoming link, a new
    /// link from a different source onto the same slot should REPLACE the
    /// old one (DDC single-source semantics). Previously both links
    /// stayed in the tree and the last-inserted source won via insertion
    /// order; deleting it would let the older link's value resurface
    /// in a way that surprised editor users.
    #[test]
    fn add_link_replaces_existing_link_on_same_target_slot() {
        let mut tree = ComponentTree::new();
        // Three components, parents=NO_PARENT for simplicity.
        tree.add(make_source_comp(200, NO_PARENT, "srcA", 70.0));
        tree.add(make_source_comp(201, NO_PARENT, "srcB", 50.0));
        tree.add(make_math_comp(202, NO_PARENT, "tgt", 2, 3));

        // First link: A.out (slot 1) → tgt.in1 (slot 2).
        assert!(tree.add_link(200, 1, 202, 2));
        assert_eq!(tree.get(202).unwrap().links.len(), 1);
        assert_eq!(tree.get(200).unwrap().links.len(), 1);

        // Second link to the SAME target slot from a different source
        // should replace the first link, not coexist.
        assert!(tree.add_link(201, 1, 202, 2));

        let tgt = tree.get(202).unwrap();
        assert_eq!(
            tgt.links.len(),
            1,
            "target should have exactly one incoming link"
        );
        assert_eq!(tgt.links[0].from_comp, 201, "new link should win");

        // The old source must no longer carry a stale outgoing link
        // record either (links live on both endpoints).
        let old_src = tree.get(200).unwrap();
        assert_eq!(
            old_src.links.len(),
            0,
            "old source's outgoing link must be cleaned"
        );
    }

    /// Adding a link from the SAME source twice (truly duplicate) is
    /// still rejected — it's a no-op idempotency guard, not a replace.
    #[test]
    fn add_link_idempotent_when_exact_same_link_exists() {
        let mut tree = ComponentTree::new();
        tree.add(make_source_comp(200, NO_PARENT, "src", 10.0));
        tree.add(make_math_comp(201, NO_PARENT, "tgt", 2, 3));

        assert!(tree.add_link(200, 1, 201, 2));
        // Same exact link → false (no-op).
        assert!(!tree.add_link(200, 1, 201, 2));
        assert_eq!(tree.get(201).unwrap().links.len(), 1);
    }

    #[test]
    fn handle_link_delete_nonexistent_fails() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.push(b'd');
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6);
        payload.extend_from_slice(&101u16.to_be_bytes());
        payload.push(1);
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 13,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'!'); // error — link not found
    }

    #[test]
    fn handle_link_unknown_subcmd_fails() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.push(b'x'); // unknown subcmd
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(6);
        payload.extend_from_slice(&101u16.to_be_bytes());
        payload.push(1);
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 14,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn read_comp_links_with_data() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // Add two links to component 101
        tree.add_link(100, 6, 101, 1);
        tree.add_link(100, 7, 101, 2);
        // Read links for comp 101
        let mut payload = Vec::new();
        payload.extend_from_slice(&101u16.to_be_bytes());
        payload.push(b'l');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 15,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);
        assert_eq!(resp.cmd, b'C');
        // Payload: u2 compId(101) + u1 what('l') + 2 links + u2 terminator
        // Each link: u2 fromComp + u1 fromSlot + u2 toComp + u1 toSlot = 6 bytes
        // Total: 3 + 12 + 2 = 17 bytes
        let p = &resp.payload;
        assert_eq!(p.len(), 17);
        // First link: from=100, slot=6, to=101, slot=1
        assert_eq!(u16::from_be_bytes([p[3], p[4]]), 100); // fromComp
        assert_eq!(p[5], 6); // fromSlot
        assert_eq!(u16::from_be_bytes([p[6], p[7]]), 101); // toComp
        assert_eq!(p[8], 1); // toSlot
                             // Second link
        assert_eq!(u16::from_be_bytes([p[9], p[10]]), 100);
        assert_eq!(p[11], 7);
        assert_eq!(u16::from_be_bytes([p[12], p[13]]), 101);
        assert_eq!(p[14], 2);
        // Terminator
        assert_eq!(u16::from_be_bytes([p[15], p[16]]), 0xFFFF);
    }

    // ---- Reorder tests ----

    #[test]
    fn handle_reorder_success() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // The io folder (comp 5) has children from sample_channels
        let io = tree.get(5).unwrap();
        let original_children = io.children.clone();
        assert!(
            original_children.len() >= 2,
            "need at least 2 children to reorder"
        );
        // Reverse the children order
        let mut reversed = original_children.clone();
        reversed.reverse();
        let mut payload = Vec::new();
        payload.extend_from_slice(&5u16.to_be_bytes()); // parentId
        payload.push(reversed.len() as u8); // count
        for &id in &reversed {
            payload.extend_from_slice(&id.to_be_bytes());
        }
        let req = SoxRequest {
            cmd: SoxCmd::Reorder,
            req_id: 20,
            payload,
        };
        let resp = handle_reorder(&req, &mut tree);
        assert_eq!(resp.cmd, b'O');
        assert_eq!(tree.get(5).unwrap().children, reversed);
    }

    #[test]
    fn handle_reorder_wrong_children_fails() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // Try reordering with a child that doesn't belong
        let mut payload = Vec::new();
        payload.extend_from_slice(&5u16.to_be_bytes()); // parentId = io folder
        payload.push(1); // count
        payload.extend_from_slice(&999u16.to_be_bytes()); // bogus child
        let req = SoxRequest {
            cmd: SoxCmd::Reorder,
            req_id: 21,
            payload,
        };
        let resp = handle_reorder(&req, &mut tree);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn handle_reorder_nonexistent_parent_fails() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let mut payload = Vec::new();
        payload.extend_from_slice(&999u16.to_be_bytes()); // nonexistent parent
        payload.push(0); // count=0
        let req = SoxRequest {
            cmd: SoxCmd::Reorder,
            req_id: 22,
            payload,
        };
        let resp = handle_reorder(&req, &mut tree);
        assert_eq!(resp.cmd, b'!');
    }

    #[test]
    fn get_links_returns_both_directions() {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // Use non-cyclic links: 100→101 and 102→100
        // (102 has no path to 100 via outgoing links, so 102→100 is not a cycle)
        tree.add_link(100, 6, 101, 1);
        tree.add_link(102, 6, 100, 2);
        // Links for comp 100: one as source (from=100→101), one as destination (102→to=100)
        let links = tree.get_links(100);
        assert_eq!(links.len(), 2);
        // Links for comp 101: one as destination (to=101)
        let links = tree.get_links(101);
        assert_eq!(links.len(), 1);
        // Links for comp 102: one as source (from=102→100)
        let links = tree.get_links(102);
        assert_eq!(links.len(), 1);
    }

    // ---- execute_links tests ----

    /// Helper: create an Add2 component (kit_id=2, type_id=3) with standard slots:
    /// slot 0 = meta (Int), slot 1 = out (Float), slot 2 = in1 (Float), slot 3 = in2 (Float)
    fn make_math_comp(
        comp_id: u16,
        parent_id: u16,
        name: &str,
        kit_id: u8,
        type_id: u8,
    ) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id,
            name: name.into(),
            type_name: format!("math::{name}"),
            kit_id,
            type_id,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
            ],
            links: Vec::new(),
        }
    }

    /// Helper: create a simple component with a single float output slot at index 1
    fn make_source_comp(
        comp_id: u16,
        parent_id: u16,
        name: &str,
        out_value: f32,
    ) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id,
            name: name.into(),
            type_name: "func::ConstFloat".into(),
            kit_id: 2,
            type_id: 255, // arbitrary non-executable type
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(out_value),
                },
            ],
            links: Vec::new(),
        }
    }

    #[test]
    fn execute_links_propagates_value() {
        let mut tree = ComponentTree::new();
        // Source component with out=42.0 at slot 1
        tree.add(make_source_comp(200, NO_PARENT, "src", 42.0));
        // Target Add2 component with in1 at slot 2
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        // Link: src.out(slot 1) -> add.in1(slot 2)
        tree.add_link(200, 1, 201, 2);

        let changed = tree.execute_links();
        assert!(changed.contains(&201), "target should be in changed list");

        let target = tree.get(201).unwrap();
        match &target.slots[2].value {
            SlotValue::Float(v) => assert_eq!(*v, 42.0),
            other => panic!("expected Float, got {:?}", other),
        }
    }

    #[test]
    fn execute_links_no_change_returns_empty() {
        let mut tree = ComponentTree::new();
        tree.add(make_source_comp(200, NO_PARENT, "src", 0.0));
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        // Link src.out(0.0) -> add.in1 (already 0.0)
        tree.add_link(200, 1, 201, 2);

        let changed = tree.execute_links();
        assert!(changed.is_empty(), "no value change should mean empty list");
    }

    #[test]
    fn execute_links_chain_propagation() {
        // Test: src(42.0) -> add1.in1, then add1.out -> add2.in1
        // After one execute_links call, add1.in1=42.0 but add1.out is still 0.0
        // (execute_components hasn't run yet), so add2.in1 should get 0.0
        let mut tree = ComponentTree::new();
        tree.add(make_source_comp(200, NO_PARENT, "src", 42.0));
        tree.add(make_math_comp(201, NO_PARENT, "add1", 2, 3));
        tree.add(make_math_comp(202, NO_PARENT, "add2", 2, 3));
        tree.add_link(200, 1, 201, 2); // src.out -> add1.in1
        tree.add_link(201, 1, 202, 2); // add1.out -> add2.in1

        let changed = tree.execute_links();
        // add1.in1 changed from 0.0 to 42.0
        assert!(changed.contains(&201));
        // add1.out is still 0.0 so add2.in1 stays 0.0 — no change
        let add2 = tree.get(202).unwrap();
        match &add2.slots[2].value {
            SlotValue::Float(v) => assert_eq!(*v, 0.0),
            other => panic!("expected Float, got {:?}", other),
        }
    }

    // ---- execute_components tests ----

    #[test]
    fn execute_components_add2() {
        let mut tree = ComponentTree::new();
        let mut add = make_math_comp(200, NO_PARENT, "add", 2, 3);
        add.slots[2].value = SlotValue::Float(10.0); // in1
        add.slots[3].value = SlotValue::Float(20.0); // in2
        tree.add(add);

        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 30.0),
            other => panic!("expected Float(30.0), got {:?}", other),
        }
    }

    #[test]
    fn execute_components_sub2() {
        let mut tree = ComponentTree::new();
        let mut sub = make_math_comp(200, NO_PARENT, "sub", 2, 49);
        sub.slots[2].value = SlotValue::Float(50.0);
        sub.slots[3].value = SlotValue::Float(20.0);
        tree.add(sub);

        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 30.0),
            other => panic!("expected Float(30.0), got {:?}", other),
        }
    }

    #[test]
    fn execute_components_mul2() {
        let mut tree = ComponentTree::new();
        let mut mul = make_math_comp(200, NO_PARENT, "mul", 2, 37);
        mul.slots[2].value = SlotValue::Float(6.0);
        mul.slots[3].value = SlotValue::Float(7.0);
        tree.add(mul);

        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 42.0),
            other => panic!("expected Float(42.0), got {:?}", other),
        }
    }

    #[test]
    fn execute_components_div2_normal() {
        let mut tree = ComponentTree::new();
        let mut div = make_math_comp(200, NO_PARENT, "div", 2, 18);
        // Add div0 slot at index 4
        div.slots.push(VirtualSlot {
            name: "div0".into(),
            type_id: 0,
            flags: 0,
            value: SlotValue::Bool(false),
        });
        div.slots[2].value = SlotValue::Float(100.0);
        div.slots[3].value = SlotValue::Float(4.0);
        tree.add(div);

        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 25.0),
            other => panic!("expected Float(25.0), got {:?}", other),
        }
        match &comp.slots[4].value {
            SlotValue::Bool(v) => assert!(!v, "div0 should be false"),
            other => panic!("expected Bool(false), got {:?}", other),
        }
    }

    #[test]
    fn execute_components_div2_by_zero() {
        let mut tree = ComponentTree::new();
        let mut div = make_math_comp(200, NO_PARENT, "div", 2, 18);
        div.slots.push(VirtualSlot {
            name: "div0".into(),
            type_id: 0,
            flags: 0,
            value: SlotValue::Bool(false),
        });
        div.slots[2].value = SlotValue::Float(100.0);
        div.slots[3].value = SlotValue::Float(0.0); // divide by zero
        tree.add(div);

        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 0.0, "div by zero should produce 0.0"),
            other => panic!("expected Float(0.0), got {:?}", other),
        }
        match &comp.slots[4].value {
            SlotValue::Bool(v) => assert!(v, "div0 flag should be true"),
            other => panic!("expected Bool(true), got {:?}", other),
        }
    }

    /// Regression: production tree had WriteFloat slot order
    /// `meta=0, in=1, out=2` (from the editor's manifest), while the
    /// hardcoded handler expected `meta=0, out=1, in=2`. The handler
    /// would read from index 2 (interpreting it as `in`, but it was
    /// actually `out=0`) and write that 0 back to index 1 (`in`).
    /// Combined with `execute_links` setting index 1 from a linked
    /// source on every tick, this collapsed into a per-tick reset
    /// loop where the linked input never landed at the target.
    /// Now slots are looked up by name.
    #[test]
    fn write_float_passthrough_works_with_inverted_slot_order() {
        let mut tree = ComponentTree::new();
        // Slot order matching production manifest: meta=0, in=1, out=2.
        let comp = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "wf".into(),
            type_name: "control::WriteFloat".into(),
            kit_id: 2,
            type_id: 57,
            children: vec![],
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(17.5),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: 4,
                    value: SlotValue::Float(0.0),
                },
            ],
            links: vec![],
        };
        tree.add(comp);

        let changed = tree.execute_components();
        assert!(
            changed.contains(&200),
            "WriteFloat passthrough must mark out as changed"
        );

        let comp = tree.get(200).unwrap();
        // out (slot 2 in this layout) should now equal in (17.5).
        match &comp.slots[2].value {
            SlotValue::Float(v) => assert_eq!(*v, 17.5, "out should pick up in"),
            other => panic!("expected Float, got {:?}", other),
        }
        // in (slot 1) must NOT be clobbered by the handler reading the
        // wrong index and writing 0 back. This was the production bug.
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 17.5, "in must not be reset"),
            other => panic!("expected Float, got {:?}", other),
        }
    }

    #[test]
    fn execute_components_no_change_when_already_computed() {
        let mut tree = ComponentTree::new();
        let mut add = make_math_comp(200, NO_PARENT, "add", 2, 3);
        add.slots[2].value = SlotValue::Float(10.0);
        add.slots[3].value = SlotValue::Float(20.0);
        add.slots[1].value = SlotValue::Float(30.0); // already correct
        tree.add(add);

        let changed = tree.execute_components();
        assert!(changed.is_empty(), "no change when output already correct");
    }

    #[test]
    fn execute_components_ignores_unknown_types() {
        let mut tree = ComponentTree::new();
        // kit_id=2, type_id=255 is not an executable component — should be ignored
        tree.add(make_source_comp(200, NO_PARENT, "const", 99.0));

        let changed = tree.execute_components();
        assert!(changed.is_empty());
    }

    // ---- Helper: create a math component with N float input slots ----
    fn make_math_comp_n(
        comp_id: u16,
        parent_id: u16,
        name: &str,
        kit_id: u8,
        type_id: u8,
        num_inputs: usize,
    ) -> VirtualComponent {
        let mut slots = vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: 1,
                flags: 0,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: 6,
                flags: 0,
                value: SlotValue::Float(0.0),
            },
        ];
        for i in 0..num_inputs {
            slots.push(VirtualSlot {
                name: format!("in{}", i + 1),
                type_id: 6,
                flags: 0,
                value: SlotValue::Float(0.0),
            });
        }
        VirtualComponent {
            comp_id,
            parent_id,
            name: name.into(),
            type_name: format!("math::{name}"),
            kit_id,
            type_id,
            children: Vec::new(),
            slots,
            links: Vec::new(),
        }
    }

    /// Helper: create a bool-logic component with N bool input slots
    fn make_bool_comp(
        comp_id: u16,
        name: &str,
        kit_id: u8,
        type_id: u8,
        num_inputs: usize,
    ) -> VirtualComponent {
        let mut slots = vec![
            VirtualSlot {
                name: "meta".into(),
                type_id: 1,
                flags: 0,
                value: SlotValue::Int(0),
            },
            VirtualSlot {
                name: "out".into(),
                type_id: 0,
                flags: 0,
                value: SlotValue::Bool(false),
            },
        ];
        for i in 0..num_inputs {
            slots.push(VirtualSlot {
                name: format!("in{}", i + 1),
                type_id: 0,
                flags: 0,
                value: SlotValue::Bool(false),
            });
        }
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: name.into(),
            type_name: format!("logic::{name}"),
            kit_id,
            type_id,
            children: Vec::new(),
            slots,
            links: Vec::new(),
        }
    }

    // ---- Arithmetic (4-input) tests ----

    #[test]
    fn execute_add4() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "add4", 2, 4, 4);
        c.slots[2].value = SlotValue::Float(1.0);
        c.slots[3].value = SlotValue::Float(2.0);
        c.slots[4].value = SlotValue::Float(3.0);
        c.slots[5].value = SlotValue::Float(4.0);
        tree.add(c);
        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(10.0)
        );
    }

    #[test]
    fn execute_sub4() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "sub4", 2, 50, 4);
        c.slots[2].value = SlotValue::Float(100.0);
        c.slots[3].value = SlotValue::Float(10.0);
        c.slots[4].value = SlotValue::Float(20.0);
        c.slots[5].value = SlotValue::Float(30.0);
        tree.add(c);
        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(40.0)
        );
    }

    #[test]
    fn execute_mul4() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "mul4", 2, 38, 4);
        c.slots[2].value = SlotValue::Float(2.0);
        c.slots[3].value = SlotValue::Float(3.0);
        c.slots[4].value = SlotValue::Float(4.0);
        c.slots[5].value = SlotValue::Float(5.0);
        tree.add(c);
        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(120.0)
        );
    }

    // ---- Unary Math tests ----

    #[test]
    fn execute_neg() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "neg", 2, 39, 1);
        c.slots[2].value = SlotValue::Float(42.5);
        tree.add(c);
        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(-42.5)
        );
    }

    #[test]
    fn execute_float_offset() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "foff", 2, 23, 2);
        c.slots[2].value = SlotValue::Float(10.0);
        c.slots[3].value = SlotValue::Float(5.5);
        tree.add(c);
        let changed = tree.execute_components();
        assert!(changed.contains(&200));
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(15.5)
        );
    }

    #[test]
    fn execute_max() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "max", 2, 34, 2);
        c.slots[2].value = SlotValue::Float(3.0);
        c.slots[3].value = SlotValue::Float(7.0);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(7.0));
    }

    #[test]
    fn execute_min() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "min", 2, 35, 2);
        c.slots[2].value = SlotValue::Float(3.0);
        c.slots[3].value = SlotValue::Float(7.0);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(3.0));
    }

    #[test]
    fn execute_limiter_clamps_low() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "lim", 2, 32, 3);
        c.slots[2].value = SlotValue::Float(-5.0); // in
        c.slots[3].value = SlotValue::Float(0.0); // lowLmt
        c.slots[4].value = SlotValue::Float(100.0); // highLmt
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(0.0));
    }

    #[test]
    fn execute_limiter_clamps_high() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "lim", 2, 32, 3);
        c.slots[2].value = SlotValue::Float(150.0);
        c.slots[3].value = SlotValue::Float(0.0);
        c.slots[4].value = SlotValue::Float(100.0);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(100.0)
        );
    }

    #[test]
    fn execute_limiter_passthrough() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "lim", 2, 32, 3);
        c.slots[2].value = SlotValue::Float(50.0);
        c.slots[3].value = SlotValue::Float(0.0);
        c.slots[4].value = SlotValue::Float(100.0);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(50.0)
        );
    }

    #[test]
    fn execute_round() {
        let mut tree = ComponentTree::new();
        let mut c = make_math_comp_n(200, NO_PARENT, "rnd", 2, 47, 1);
        // Add decimalPlaces config slot at index 3
        c.slots.push(VirtualSlot {
            name: "decimalPlaces".into(),
            type_id: 1,
            flags: 0,
            value: SlotValue::Int(2),
        });
        c.slots[2].value = SlotValue::Float(3.14159);
        tree.add(c);
        tree.execute_components();
        let out = match tree.get(200).unwrap().slots[1].value {
            SlotValue::Float(v) => v,
            _ => panic!("expected Float"),
        };
        assert!((out - 3.14).abs() < 0.005, "expected ~3.14, got {out}");
    }

    // ---- Boolean Logic tests ----

    #[test]
    fn execute_and2_true() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "and2", 2, 5, 2);
        c.slots[2].value = SlotValue::Bool(true);
        c.slots[3].value = SlotValue::Bool(true);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_and2_false() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "and2", 2, 5, 2);
        c.slots[2].value = SlotValue::Bool(true);
        c.slots[3].value = SlotValue::Bool(false);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn execute_and4() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "and4", 2, 6, 4);
        c.slots[2].value = SlotValue::Bool(true);
        c.slots[3].value = SlotValue::Bool(true);
        c.slots[4].value = SlotValue::Bool(true);
        c.slots[5].value = SlotValue::Bool(false);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn execute_or2() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "or2", 2, 42, 2);
        c.slots[2].value = SlotValue::Bool(false);
        c.slots[3].value = SlotValue::Bool(true);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_or4_all_false() {
        let mut tree = ComponentTree::new();
        let c = make_bool_comp(200, "or4", 2, 43, 4);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn execute_not() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "not", 2, 40, 1);
        c.slots[2].value = SlotValue::Bool(false);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_xor_diff() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "xor", 2, 59, 2);
        c.slots[2].value = SlotValue::Bool(true);
        c.slots[3].value = SlotValue::Bool(false);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_xor_same() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "xor", 2, 59, 2);
        c.slots[2].value = SlotValue::Bool(true);
        c.slots[3].value = SlotValue::Bool(true);
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    // ---- Comparator test ----

    #[test]
    fn execute_cmpr() {
        let mut tree = ComponentTree::new();
        // Cmpr: meta=0, xgy=1, xey=2, xly=3, x=4, y=5
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "cmpr".into(),
            type_name: "math::Cmpr".into(),
            kit_id: 2,
            type_id: 12,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "xgy".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "xey".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "xly".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "x".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(10.0),
                },
                VirtualSlot {
                    name: "y".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(5.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        let comp = tree.get(200).unwrap();
        assert_eq!(comp.slots[1].value, SlotValue::Bool(true), "x > y");
        assert_eq!(comp.slots[2].value, SlotValue::Bool(false), "x == y");
        assert_eq!(comp.slots[3].value, SlotValue::Bool(false), "x < y");
    }

    #[test]
    fn execute_cmpr_equal() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "cmpr".into(),
            type_name: "math::Cmpr".into(),
            kit_id: 2,
            type_id: 12,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "xgy".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "xey".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "xly".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "x".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(7.0),
                },
                VirtualSlot {
                    name: "y".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(7.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        let comp = tree.get(200).unwrap();
        assert_eq!(comp.slots[1].value, SlotValue::Bool(false), "x > y");
        assert_eq!(comp.slots[2].value, SlotValue::Bool(true), "x == y");
        assert_eq!(comp.slots[3].value, SlotValue::Bool(false), "x < y");
    }

    // ---- Type Conversion tests ----

    #[test]
    fn execute_b2p() {
        let mut tree = ComponentTree::new();
        let mut c = make_bool_comp(200, "b2p", 2, 10, 1);
        c.slots[2].value = SlotValue::Bool(true);
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_f2i() {
        let mut tree = ComponentTree::new();
        let mut c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "f2i".into(),
            type_name: "math::F2I".into(),
            kit_id: 2,
            type_id: 22,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(42.7),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(42));
    }

    #[test]
    fn execute_i2f() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "i2f".into(),
            type_name: "math::I2F".into(),
            kit_id: 2,
            type_id: 26,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(99),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(99.0)
        );
    }

    // ---- Multiplexer tests ----

    #[test]
    fn execute_asw_sel_false() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "asw".into(),
            type_name: "math::ASW".into(),
            kit_id: 2,
            type_id: 1,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "sel".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(10.0),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(20.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(10.0)
        );
    }

    #[test]
    fn execute_asw_sel_true() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "asw".into(),
            type_name: "math::ASW".into(),
            kit_id: 2,
            type_id: 1,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "sel".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(10.0),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(20.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(20.0)
        );
    }

    #[test]
    fn execute_bsw() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "bsw".into(),
            type_name: "logic::BSW".into(),
            kit_id: 2,
            type_id: 11,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "sel".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_isw() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "isw".into(),
            type_name: "math::ISW".into(),
            kit_id: 2,
            type_id: 28,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "sel".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(42),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(99),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(42));
    }

    // ---- Hysteresis, SRLatch, Reset, Write*, LSeq tests ----

    #[test]
    fn execute_hysteresis_rising() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "hyst".into(),
            type_name: "control::Hysteresis".into(),
            kit_id: 2,
            type_id: 25,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(75.0),
                },
                VirtualSlot {
                    name: "rising".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(72.0),
                },
                VirtualSlot {
                    name: "falling".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(68.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // in=75 > rising=72, out was false → switches to true
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_hysteresis_deadband() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "hyst".into(),
            type_name: "control::Hysteresis".into(),
            kit_id: 2,
            type_id: 25,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(70.0),
                },
                VirtualSlot {
                    name: "rising".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(72.0),
                },
                VirtualSlot {
                    name: "falling".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(68.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // in=70, out=true, 70 >= falling(68) → stays true (in deadband)
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_hysteresis_falling() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "hyst".into(),
            type_name: "control::Hysteresis".into(),
            kit_id: 2,
            type_id: 25,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(65.0),
                },
                VirtualSlot {
                    name: "rising".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(72.0),
                },
                VirtualSlot {
                    name: "falling".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(68.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // in=65, out=true, 65 < falling(68) → switches to false
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn execute_sr_latch_set() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "sr".into(),
            type_name: "control::SRLatch".into(),
            kit_id: 2,
            type_id: 48,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "set".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "reset".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_sr_latch_reset_wins() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "sr".into(),
            type_name: "control::SRLatch".into(),
            kit_id: 2,
            type_id: 48,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "set".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "reset".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // reset wins over set
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn execute_reset_remap() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "rst".into(),
            type_name: "control::Reset".into(),
            kit_id: 2,
            type_id: 46,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(50.0),
                },
                VirtualSlot {
                    name: "inLow".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "inHigh".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(100.0),
                },
                VirtualSlot {
                    name: "outLow".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(55.0),
                },
                VirtualSlot {
                    name: "outHigh".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(85.0),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // 50% of [0,100] → 50% of [55,85] = 70.0
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(70.0)
        );
    }

    #[test]
    fn execute_write_float_passthrough() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "wf".into(),
            type_name: "control::WriteFloat".into(),
            kit_id: 2,
            type_id: 57,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(42.5),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(42.5)
        );
    }

    #[test]
    fn execute_write_bool_passthrough() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "wb".into(),
            type_name: "control::WriteBool".into(),
            kit_id: 2,
            type_id: 56,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn execute_lseq() {
        let mut tree = ComponentTree::new();
        let c = VirtualComponent {
            comp_id: 200,
            parent_id: NO_PARENT,
            name: "seq".into(),
            type_name: "control::LSeq".into(),
            kit_id: 2,
            type_id: 31,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.6),
                },
                VirtualSlot {
                    name: "numStages".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(4),
                },
            ],
        };
        tree.add(c);
        tree.execute_components();
        // 0.6 * 4 = 2.4, floor = 2
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(2));
    }

    // ---- Stateful component tests ----

    /// Helper: create a DlyOn component (kit_id=2, type_id=20)
    /// One pass of the components, one second after the last.
    fn tick(tree: &mut ComponentTree) -> Vec<u16> {
        tree.advance_clock_for_test(std::time::Duration::from_secs(1));
        tree.execute_components()
    }

    fn make_dlyon(comp_id: u16, input: bool, delay: f32) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "dlyon".into(),
            type_name: "control::DlyOn".into(),
            kit_id: 2,
            type_id: 20,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(input),
                },
                VirtualSlot {
                    name: "delay".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(delay),
                },
            ],
        }
    }

    /// Helper: create a DlyOff component (kit_id=2, type_id=19)
    fn make_dlyoff(comp_id: u16, input: bool, delay: f32) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "dlyoff".into(),
            type_name: "control::DlyOff".into(),
            kit_id: 2,
            type_id: 19,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(input),
                },
                VirtualSlot {
                    name: "delay".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(delay),
                },
            ],
        }
    }

    /// Helper: create a Count component (kit_id=2, type_id=16)
    fn make_count(comp_id: u16, input: bool, preset: i32) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "count".into(),
            type_name: "control::Count".into(),
            kit_id: 2,
            type_id: 16,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "in".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(input),
                },
                VirtualSlot {
                    name: "preset".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(preset),
                },
            ],
        }
    }

    /// Helper: create a Ramp component (kit_id=2, type_id=44)
    fn make_ramp(comp_id: u16, min: f32, max: f32, step: f32) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "ramp".into(),
            type_name: "control::Ramp".into(),
            kit_id: 2,
            type_id: 44,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(min),
                },
                VirtualSlot {
                    name: "min".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(min),
                },
                VirtualSlot {
                    name: "max".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(max),
                },
                VirtualSlot {
                    name: "step".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(step),
                },
            ],
        }
    }

    /// Helper: create a Tstat component (kit_id=2, type_id=54)
    /// Real manifest: meta=0, diff=1(deadband), isHeating=2, sp=3, cv=4, out=5, raise=6, lower=7
    fn make_tstat(comp_id: u16, sp: f32, cv: f32, diff: f32) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "tstat".into(),
            type_name: "control::Tstat".into(),
            kit_id: 2,
            type_id: 54,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "diff".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(diff),
                },
                VirtualSlot {
                    name: "isHeating".into(),
                    type_id: 0,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "sp".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(sp),
                },
                VirtualSlot {
                    name: "cv".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(cv),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "raise".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "lower".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(false),
                },
            ],
        }
    }

    /// Helper: create an UpDn component (kit_id=2, type_id=55)
    fn make_updn(
        comp_id: u16,
        out: f32,
        up: bool,
        dn: bool,
        step: f32,
        min: f32,
        max: f32,
    ) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: "updn".into(),
            type_name: "control::UpDn".into(),
            kit_id: 2,
            type_id: 55,
            children: Vec::new(),
            links: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(out),
                },
                VirtualSlot {
                    name: "up".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(up),
                },
                VirtualSlot {
                    name: "dn".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Bool(dn),
                },
                VirtualSlot {
                    name: "step".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(step),
                },
                VirtualSlot {
                    name: "min".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(min),
                },
                VirtualSlot {
                    name: "max".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Float(max),
                },
            ],
        }
    }

    // --- DlyOn tests ---

    // ---- timed components count seconds, not passes (R-70) ----

    /// The components run once, `ms` after the last time.
    fn after_ms(tree: &mut ComponentTree, ms: u64) {
        tree.advance_clock_for_test(std::time::Duration::from_millis(ms));
        tree.execute_components();
    }

    fn float_out(tree: &ComponentTree, comp_id: u16) -> f32 {
        match &tree.get(comp_id).unwrap().slots[1].value {
            SlotValue::Float(v) => *v,
            other => panic!("expected Float, got {other:?}"),
        }
    }

    fn bool_out(tree: &ComponentTree, comp_id: u16) -> bool {
        tree.get(comp_id).unwrap().slots[1].value == SlotValue::Bool(true)
    }

    /// DlyOn 200 (in true, 3 s), Ramp 201 (0..10 by 1), UpDn 202 (4.0, up,
    /// by 1, 0..10), DlyOff 203 (in false, 3 s), after their first step.
    fn timed_tree() -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, true, 3.0));
        tree.add(make_ramp(201, 0.0, 10.0, 1.0));
        tree.add(make_updn(202, 4.0, true, false, 1.0, 0.0, 10.0));
        tree.add(make_dlyoff(203, false, 3.0));
        tick(&mut tree);
        assert_eq!(tree.component_state[&200].counter, 1);
        assert_eq!(float_out(&tree, 201), 1.0);
        assert_eq!(float_out(&tree, 202), 5.0);
        assert_eq!(tree.component_state[&203].counter, 1);
        tree
    }

    #[test]
    fn passes_within_the_same_second_move_no_timed_component() {
        let mut tree = timed_tree();
        for _ in 0..10 {
            tree.execute_components();
        }
        after_ms(&mut tree, 900);
        assert_eq!(tree.component_state[&200].counter, 1);
        assert!(!bool_out(&tree, 200));
        assert_eq!(float_out(&tree, 201), 1.0);
        assert_eq!(float_out(&tree, 202), 5.0);
        assert_eq!(tree.component_state[&203].counter, 1);
        assert!(bool_out(&tree, 203));
    }

    #[test]
    fn the_passes_a_live_operation_runs_do_not_run_a_timer_out() {
        let mut tree = timed_tree();
        for _ in 0..50 {
            tree.execute_dataflow_and_forward();
        }
        assert!(!bool_out(&tree, 200));
        assert!(bool_out(&tree, 203));
        assert_eq!(float_out(&tree, 201), 1.0);
    }

    #[test]
    fn parts_of_a_second_add_up_to_a_step() {
        let mut tree = timed_tree();
        after_ms(&mut tree, 400);
        after_ms(&mut tree, 400);
        assert_eq!(float_out(&tree, 201), 1.0);
        after_ms(&mut tree, 400);
        assert_eq!(float_out(&tree, 201), 2.0);
        // 0.2 s is left over: 0.8 s more makes the next step.
        after_ms(&mut tree, 800);
        assert_eq!(float_out(&tree, 201), 3.0);
        assert_eq!(tree.component_state[&200].counter, 3);
        assert!(bool_out(&tree, 200));
    }

    #[test]
    fn a_pass_after_a_gap_takes_the_steps_of_the_whole_gap() {
        let mut tree = timed_tree();
        after_ms(&mut tree, 5_000);
        assert_eq!(float_out(&tree, 201), 6.0);
        assert_eq!(float_out(&tree, 202), 10.0); // 5 + 5, held at max
        assert!(bool_out(&tree, 200)); // 1 + 5 >= 3
        assert!(!bool_out(&tree, 203)); // 1 + 5 >= 3: off

        // The ramp turns at its bound inside the gap: 7, 8, 9, 10, 9, 8.
        after_ms(&mut tree, 6_000);
        assert_eq!(float_out(&tree, 201), 8.0);
        assert_eq!(tree.component_state[&201].direction, -1);
    }

    #[test]
    fn a_very_long_gap_is_cut_to_the_most_steps_allowed() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, true, 5000.0));
        tick(&mut tree);
        after_ms(&mut tree, 100_000_000);
        assert_eq!(tree.component_state[&200].counter, 1 + MAX_CATCH_UP_STEPS);
        assert!(!bool_out(&tree, 200));
        // The rest of the gap is dropped, not kept for later.
        after_ms(&mut tree, 1_000);
        assert_eq!(tree.component_state[&200].counter, 2 + MAX_CATCH_UP_STEPS);
    }

    #[test]
    fn an_input_resets_a_delay_at_once_also_between_steps() {
        let mut tree = timed_tree();
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(false);
        tree.get_mut(203).unwrap().slots[2].value = SlotValue::Bool(true);
        tree.execute_components(); // no time has passed
        assert_eq!(tree.component_state[&200].counter, 0);
        assert!(!bool_out(&tree, 200));
        assert_eq!(tree.component_state[&203].counter, 0);
        assert!(bool_out(&tree, 203));
    }

    #[test]
    fn the_time_a_component_waits_for_an_input_is_not_counted() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        tree.add(make_dlyon(220, false, 30.0));
        tree.user_added_ids.insert(220);
        assert!(tree.add_link(200, 1, 220, 2));
        tree.advance_clock_for_test(std::time::Duration::ZERO);
        tree.component_state.insert(
            220,
            ComponentState {
                counter: 2,
                last_step: tree.clock_override,
                ..Default::default()
            },
        );
        tree.advance_clock_for_test(std::time::Duration::from_secs(100));
        passes(&mut tree, 3);
        assert!(tree.frozen_comps.contains(&220));
        assert_eq!(tree.component_state[&220].counter, 2);
        // Its clock was moved along: the 100 s are not owed as steps, and
        // a pass right after the wait is not a step either.
        let now = tree.clock_override.unwrap();
        assert_eq!(tree.component_state[&220].last_step, Some(now));
        let mut st = tree.component_state[&220].clone();
        assert_eq!(steps_due(&mut st, now, 220), 0);
        assert_eq!(
            steps_due(&mut st, now + std::time::Duration::from_secs(1), 220),
            1
        );
    }

    #[test]
    fn waiting_and_running_by_turns_does_not_step_a_timer_at_every_turn() {
        // The bridge 200 is unfed; taking its link away and putting it
        // back makes the timer run and wait by turns within one second.
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_dlyon(220, true, 30.0));
        tree.user_added_ids.insert(220);
        tick(&mut tree);
        assert_eq!(tree.component_state[&220].counter, 1);
        unfed_true(&mut tree);
        for _ in 0..20 {
            // Two seconds go by while it waits, none before it runs again.
            assert!(tree.add_link(200, 1, 220, 2));
            tree.advance_clock_for_test(std::time::Duration::from_secs(2));
            pass(&mut tree);
            assert!(tree.frozen_comps.contains(&220));
            assert!(tree.remove_link(200, 1, 220, 2));
            tree.note_user_write(220, 2);
            pass(&mut tree);
            assert!(!tree.frozen_comps.contains(&220));
        }
        // Not 41 (the waits counted) and not 21 (a step at every turn).
        assert_eq!(tree.component_state[&220].counter, 1);
    }

    // ---- R-74: slots that are not a number, a full counter ----

    const NOT_NUMBERS: [f32; 3] = [f32::NAN, f32::INFINITY, f32::NEG_INFINITY];

    #[test]
    fn a_ramp_does_not_step_from_a_slot_that_is_not_a_number() {
        // Ramp slots: out=1, min=2, max=3, step=4.
        for slot in [2usize, 3, 4] {
            for bad in NOT_NUMBERS {
                let mut tree = timed_tree();
                tree.get_mut(201).unwrap().slots[slot].value = SlotValue::Float(bad);
                after_ms(&mut tree, 3_000);
                assert_eq!(float_out(&tree, 201), 1.0, "slot {slot} {bad}");
                assert!(tree.nonfinite_comps.contains(&201), "slot {slot} {bad}");
            }
        }
    }

    #[test]
    fn an_updn_does_not_step_from_a_slot_that_is_not_a_number() {
        // UpDn slots: out=1, up=2, dn=3, step=4, min=5, max=6.
        for slot in [4usize, 5, 6] {
            for bad in NOT_NUMBERS {
                let mut tree = timed_tree();
                tree.get_mut(202).unwrap().slots[slot].value = SlotValue::Float(bad);
                after_ms(&mut tree, 3_000);
                assert_eq!(float_out(&tree, 202), 5.0, "slot {slot} {bad}");
                assert!(tree.nonfinite_comps.contains(&202), "slot {slot} {bad}");
            }
        }
    }

    #[test]
    fn a_timed_component_steps_again_when_the_slot_is_a_number_again() {
        let mut tree = timed_tree();
        tree.get_mut(201).unwrap().slots[4].value = SlotValue::Float(f32::NAN);
        tree.get_mut(202).unwrap().slots[4].value = SlotValue::Float(f32::NAN);
        after_ms(&mut tree, 60_000);
        tree.get_mut(201).unwrap().slots[4].value = SlotValue::Float(1.0);
        tree.get_mut(202).unwrap().slots[4].value = SlotValue::Float(1.0);
        // The minute it could not step is not owed: one second, one step.
        after_ms(&mut tree, 1_000);
        assert_eq!(float_out(&tree, 201), 2.0);
        assert_eq!(float_out(&tree, 202), 6.0);
        assert!(tree.nonfinite_comps.is_empty());
    }

    #[test]
    fn an_output_written_as_not_a_number_is_left_as_written() {
        // A float NaN is a Sedona null: the write is kept, the component
        // waits for a number.
        let mut tree = timed_tree();
        tree.get_mut(201).unwrap().slots[1].value = SlotValue::Float(f32::NAN);
        tree.get_mut(202).unwrap().slots[1].value = SlotValue::Float(f32::NAN);
        after_ms(&mut tree, 3_000);
        assert!(float_out(&tree, 201).is_nan());
        assert!(float_out(&tree, 202).is_nan());
        assert!(tree.nonfinite_comps.contains(&201));
        assert!(tree.nonfinite_comps.contains(&202));
        tree.get_mut(201).unwrap().slots[1].value = SlotValue::Float(3.0);
        tree.get_mut(202).unwrap().slots[1].value = SlotValue::Float(3.0);
        after_ms(&mut tree, 1_000);
        assert_eq!(float_out(&tree, 201), 4.0);
        assert_eq!(float_out(&tree, 202), 4.0);
        assert!(tree.nonfinite_comps.is_empty());
    }

    #[test]
    fn a_deleted_component_is_not_kept_as_one_that_cannot_step() {
        let mut tree = timed_tree();
        tree.get_mut(201).unwrap().slots[4].value = SlotValue::Float(f32::NAN);
        after_ms(&mut tree, 1_000);
        assert!(tree.nonfinite_comps.contains(&201));
        tree.remove(201);
        assert!(!tree.nonfinite_comps.contains(&201));
        // Deleted with what is below it, too.
        tree.get_mut(202).unwrap().slots[4].value = SlotValue::Float(f32::NAN);
        after_ms(&mut tree, 1_000);
        assert!(tree.nonfinite_comps.contains(&202));
        assert!(tree.remove_subtree(202).is_some());
        assert!(tree.nonfinite_comps.is_empty());
    }

    #[test]
    fn a_counter_at_the_top_of_its_range_stays_there() {
        let mut tree = ComponentTree::new();
        tree.add(make_count(210, true, 0));
        tree.get_mut(210).unwrap().slots[1].value = SlotValue::Int(i32::MAX);
        tick(&mut tree);
        assert_eq!(
            tree.get(210).unwrap().slots[1].value,
            SlotValue::Int(i32::MAX)
        );
    }

    #[test]
    fn an_invoke_too_short_to_name_a_slot_is_refused() {
        let mut tree = ComponentTree::new();
        for payload in [vec![], vec![0u8], vec![0u8, 1]] {
            let req = SoxRequest {
                cmd: SoxCmd::Invoke,
                req_id: 7,
                payload,
            };
            let resp = handle_invoke(&req, &mut tree);
            assert_eq!(resp.cmd, b'!');
        }
    }

    #[test]
    fn a_save_that_fails_is_answered_with_an_error() {
        // The file's parent is a file, so it cannot be written.
        let dir = tempfile::tempdir().unwrap();
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        let mut tree = ComponentTree::new();
        tree.set_persist_path(
            blocker
                .join("sox_components.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: NO_PARENT,
            name: "saveFails".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "save".into(),
                    type_id: 4,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(1);
        let req = SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 9,
            payload,
        };
        // Skipped when the path comes from the environment, not the tree.
        if std::env::var("SANDSTAR_SOX_PERSIST_PATH").is_err() {
            assert_eq!(handle_invoke(&req, &mut tree).cmd, b'!');
        }
    }

    #[test]
    fn steps_due_counts_whole_seconds_and_keeps_the_rest() {
        let t0 = std::time::Instant::now();
        let at = |ms: u64| t0 + std::time::Duration::from_millis(ms);
        let mut st = ComponentState::default();
        assert_eq!(steps_due(&mut st, at(0), 1), 1); // first evaluation
        assert_eq!(steps_due(&mut st, at(999), 1), 0);
        assert_eq!(st.last_step, Some(at(0)));
        assert_eq!(steps_due(&mut st, at(2_500), 1), 2);
        assert_eq!(st.last_step, Some(at(2_000)));
        assert_eq!(steps_due(&mut st, at(3_000), 1), 1);
        // A clock reading before the last step is no step, and no panic.
        assert_eq!(steps_due(&mut st, at(1_000), 1), 0);
        assert_eq!(st.last_step, Some(at(3_000)));
    }

    #[test]
    fn dlyon_stays_false_before_delay() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, true, 3.0)); // delay=3 seconds
                                              // Tick 1: counter=1, delay=3 -> out=false
        tick(&mut tree);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
        // Tick 2: counter=2 -> still false
        tick(&mut tree);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn dlyon_goes_true_after_delay() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, true, 3.0));
        tick(&mut tree); // tick 1
        tick(&mut tree); // tick 2
        tick(&mut tree); // tick 3: counter=3 >= delay=3 -> out=true
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn dlyon_resets_when_input_goes_false() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, true, 3.0));
        tick(&mut tree); // tick 1
        tick(&mut tree); // tick 2
                         // Now set input to false
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(false);
        tick(&mut tree);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
        // Set back to true — counter should have reset, so need 3 more ticks
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(true);
        tick(&mut tree); // tick 1 after reset
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn dlyon_input_false_means_out_false() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(200, false, 1.0));
        tick(&mut tree);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    // --- DlyOff tests ---

    #[test]
    fn dlyoff_stays_true_during_delay() {
        let mut tree = ComponentTree::new();
        // Start with input=true, then switch to false
        tree.add(make_dlyoff(200, true, 3.0));
        tick(&mut tree); // in=true -> out=true, counter reset
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
        // Switch input to false
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(false);
        tick(&mut tree); // tick 1: counter=1 < 3 -> out=true still
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
        tick(&mut tree); // tick 2: counter=2 < 3 -> out=true still
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    #[test]
    fn dlyoff_goes_false_after_delay() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyoff(200, false, 3.0));
        tick(&mut tree); // tick 1
        tick(&mut tree); // tick 2
        tick(&mut tree); // tick 3: counter=3 >= 3 -> out=false
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn dlyoff_resets_when_input_goes_true() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyoff(200, false, 3.0));
        tick(&mut tree); // tick 1 with in=false
        tick(&mut tree); // tick 2
                         // Set input back to true
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(true);
        tick(&mut tree); // in=true -> out=true, counter reset
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Bool(true));
    }

    // --- Count tests ---

    #[test]
    fn count_increments_on_rising_edge() {
        let mut tree = ComponentTree::new();
        tree.add(make_count(200, false, 0)); // start with in=false, no preset
        tree.execute_components(); // no edge yet
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(0));
        // Rising edge: false -> true
        tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(true);
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(1));
        // Staying true: no edge, no increment
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(1));
    }

    #[test]
    fn count_multiple_edges() {
        let mut tree = ComponentTree::new();
        tree.add(make_count(200, false, 0));
        for _ in 0..5 {
            tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(true);
            tree.execute_components(); // rising edge
            tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(false);
            tree.execute_components(); // falling edge (no count)
        }
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(5));
    }

    #[test]
    fn count_resets_at_preset() {
        let mut tree = ComponentTree::new();
        tree.add(make_count(200, false, 3)); // preset=3
        for _ in 0..3 {
            tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(true);
            tree.execute_components();
            tree.get_mut(200).unwrap().slots[2].value = SlotValue::Bool(false);
            tree.execute_components();
        }
        // After 3 rising edges with preset=3, should reset to 0
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Int(0));
    }

    // --- Ramp tests ---

    #[test]
    fn ramp_goes_up_then_reverses() {
        let mut tree = ComponentTree::new();
        tree.add(make_ramp(200, 0.0, 10.0, 3.0)); // min=0, max=10, step=3
                                                  // Start at 0.0, direction=up
        tick(&mut tree); // 0 + 3 = 3.0
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(3.0));
        tick(&mut tree); // 3 + 3 = 6.0
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(6.0));
        tick(&mut tree); // 6 + 3 = 9.0
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(9.0));
        tick(&mut tree); // 9 + 3 = 12.0 >= 10 -> clamped to 10.0, direction reverses
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(10.0)
        );
        tick(&mut tree); // 10 - 3 = 7.0 (now going down)
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(7.0));
    }

    #[test]
    fn ramp_reverses_at_min() {
        let mut tree = ComponentTree::new();
        // Start at min, going down initially won't happen since direction defaults to up
        // Let's set it up already going down by first reaching the top
        tree.add(make_ramp(200, 0.0, 5.0, 6.0)); // step=6, overshoots max immediately
        tick(&mut tree); // 0 + 6 = 6 >= 5 -> clamp to 5, reverse to down
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(5.0));
        tick(&mut tree); // 5 - 6 = -1 <= 0 -> clamp to 0, reverse to up
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(0.0));
        tick(&mut tree); // 0 + 6 = 6 >= 5 -> clamp to 5, reverse
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(5.0));
    }

    // --- Tstat tests ---
    // Real manifest: meta=0, diff=1(deadband), isHeating=2, sp=3, cv=4, out=5, raise=6, lower=7

    #[test]
    fn tstat_heating_when_cold() {
        let mut tree = ComponentTree::new();
        // isHeating=true, sp=72, cv=65, diff=4 -> half=2 -> cv < 72-2=70 -> out=true (need heat)
        tree.add(make_tstat(200, 72.0, 65.0, 4.0));
        tree.execute_components();
        assert_eq!(tree.get(200).unwrap().slots[5].value, SlotValue::Bool(true)); // out=on
        assert_eq!(tree.get(200).unwrap().slots[6].value, SlotValue::Bool(true)); // raise
        assert_eq!(
            tree.get(200).unwrap().slots[7].value,
            SlotValue::Bool(false)
        ); // not lower
    }

    #[test]
    fn tstat_cooling_when_hot() {
        let mut tree = ComponentTree::new();
        // isHeating=true, sp=72, cv=80, diff=4 -> half=2 -> cv > 72+2=74 -> out=false (warm enough)
        tree.add(make_tstat(200, 72.0, 80.0, 4.0));
        tree.execute_components();
        assert_eq!(
            tree.get(200).unwrap().slots[5].value,
            SlotValue::Bool(false)
        ); // out=off
        assert_eq!(tree.get(200).unwrap().slots[7].value, SlotValue::Bool(true));
        // lower
    }

    #[test]
    fn tstat_deadband_holds_state() {
        let mut tree = ComponentTree::new();
        // isHeating=true, sp=72, cv=71, diff=4 -> half=2 -> 70 <= cv <= 74 -> deadband
        tree.add(make_tstat(200, 72.0, 71.0, 4.0));
        tree.execute_components();
        // Within deadband, keeps initial state (out=false)
        assert_eq!(
            tree.get(200).unwrap().slots[5].value,
            SlotValue::Bool(false)
        );
    }

    #[test]
    fn tstat_heating_stays_in_deadband() {
        let mut tree = ComponentTree::new();
        // Start cold to trigger heating
        tree.add(make_tstat(200, 72.0, 65.0, 4.0));
        tree.execute_components(); // out=true
        assert_eq!(tree.get(200).unwrap().slots[5].value, SlotValue::Bool(true));
        // Now warm up into deadband zone: pv=71 (within 70-74)
        tree.get_mut(200).unwrap().slots[4].value = SlotValue::Float(71.0);
        tree.execute_components();
        // Should keep out=true (deadband holds)
        assert_eq!(tree.get(200).unwrap().slots[5].value, SlotValue::Bool(true));
    }

    // --- UpDn tests ---

    #[test]
    fn updn_increments_on_up() {
        let mut tree = ComponentTree::new();
        tree.add(make_updn(200, 5.0, true, false, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(6.0));
    }

    #[test]
    fn updn_decrements_on_dn() {
        let mut tree = ComponentTree::new();
        tree.add(make_updn(200, 5.0, false, true, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(4.0));
    }

    #[test]
    fn updn_clamps_to_max() {
        let mut tree = ComponentTree::new();
        tree.add(make_updn(200, 9.5, true, false, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(10.0)
        );
    }

    #[test]
    fn updn_clamps_to_min() {
        let mut tree = ComponentTree::new();
        tree.add(make_updn(200, 0.5, false, true, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(0.0));
    }

    #[test]
    fn updn_both_up_and_dn_cancel_out() {
        let mut tree = ComponentTree::new();
        // up and dn both true with same step -> net zero change
        tree.add(make_updn(200, 5.0, true, true, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(5.0));
    }

    #[test]
    fn updn_no_change_when_neither() {
        let mut tree = ComponentTree::new();
        tree.add(make_updn(200, 5.0, false, false, 1.0, 0.0, 10.0));
        tick(&mut tree);
        assert_eq!(tree.get(200).unwrap().slots[1].value, SlotValue::Float(5.0));
    }

    // ---- Combined link + component execution ----

    #[test]
    fn links_then_components_end_to_end() {
        let mut tree = ComponentTree::new();
        // Two ConstFloat sources
        tree.add(make_source_comp(200, NO_PARENT, "a", 10.0));
        tree.add(make_source_comp(201, NO_PARENT, "b", 20.0));
        // Add2 component
        tree.add(make_math_comp(202, NO_PARENT, "add", 2, 3));
        // Wire: a.out -> add.in1, b.out -> add.in2
        tree.add_link(200, 1, 202, 2);
        tree.add_link(201, 1, 202, 3);

        // Step 1: propagate links
        let link_changed = tree.execute_links();
        assert!(link_changed.contains(&202));

        // Step 2: execute components
        let comp_changed = tree.execute_components();
        assert!(comp_changed.contains(&202));

        // Verify output: 10.0 + 20.0 = 30.0
        let add = tree.get(202).unwrap();
        match &add.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 30.0),
            other => panic!("expected Float(30.0), got {:?}", other),
        }
    }

    #[test]
    fn two_cycle_chain_propagation() {
        // src(5.0) -> mul.in1, const(3.0) -> mul.in2, mul.out -> add.in1, const2(7.0) -> add.in2
        // After cycle 1: mul computes 5*3=15, but add gets stale mul.out
        // After cycle 2: add gets 15 and computes 15+7=22
        let mut tree = ComponentTree::new();
        tree.add(make_source_comp(200, NO_PARENT, "src", 5.0));
        tree.add(make_source_comp(201, NO_PARENT, "c3", 3.0));
        tree.add(make_source_comp(203, NO_PARENT, "c7", 7.0));
        tree.add(make_math_comp(202, NO_PARENT, "mul", 2, 37)); // Mul2
        tree.add(make_math_comp(204, NO_PARENT, "add", 2, 3)); // Add2

        tree.add_link(200, 1, 202, 2); // src -> mul.in1
        tree.add_link(201, 1, 202, 3); // c3 -> mul.in2
        tree.add_link(202, 1, 204, 2); // mul.out -> add.in1
        tree.add_link(203, 1, 204, 3); // c7 -> add.in2

        // Cycle 1
        tree.execute_links();
        tree.execute_components();

        // Cycle 2
        tree.execute_links();
        tree.execute_components();

        // mul.out = 5*3 = 15
        let mul = tree.get(202).unwrap();
        match &mul.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 15.0),
            other => panic!("expected 15.0, got {:?}", other),
        }
        // add.out = 15 + 7 = 22
        let add = tree.get(204).unwrap();
        match &add.slots[1].value {
            SlotValue::Float(v) => assert_eq!(*v, 22.0),
            other => panic!("expected 22.0, got {:?}", other),
        }
    }

    // ---- File transfer tests ----

    /// Helper: build a fileOpen request payload with given method, uri, fileSize, chunkSize
    fn build_file_open_payload(
        method: &str,
        uri: &str,
        file_size: u32,
        chunk_size: u16,
    ) -> Vec<u8> {
        let mut payload = Vec::new();
        // str method (null-terminated)
        payload.extend_from_slice(method.as_bytes());
        payload.push(0x00);
        // str uri (null-terminated)
        payload.extend_from_slice(uri.as_bytes());
        payload.push(0x00);
        // i4 fileSize
        payload.extend_from_slice(&file_size.to_be_bytes());
        // u2 chunkSize
        payload.extend_from_slice(&chunk_size.to_be_bytes());
        // end of headers
        payload.push(0x00);
        payload
    }

    /// Helper: build a fileWrite chunk payload: u2(chunkNum) + u2(chunkSize) + data
    fn build_file_write_chunk_payload(chunk_num: u16, data: &[u8]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&chunk_num.to_be_bytes());
        payload.extend_from_slice(&(data.len() as u16).to_be_bytes());
        payload.extend_from_slice(data);
        payload
    }

    /// Serialization lock for file transfer tests that share global SOX_FILE_XFER state.
    static FILE_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// Session that owns the transfers in these tests; `OTHER` is a second client.
    const OWNER: u16 = 1;
    const OTHER: u16 = 2;

    /// Helper: acquire the serialization lock and clear file transfer state.
    /// Hold the returned guard for the duration of the test.
    fn lock_file_xfer() -> std::sync::MutexGuard<'static, ()> {
        let guard = FILE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        clear_file_xfer();
        guard
    }

    /// Helper: clear the global file transfer state (use within a locked test).
    fn clear_file_xfer() {
        let mut xfer = SOX_FILE_XFER.lock().unwrap_or_else(|e| e.into_inner());
        *xfer = None;
    }

    fn set_xfer(x: SoxFileXfer) {
        *SOX_FILE_XFER.lock().unwrap_or_else(|e| e.into_inner()) = Some(x);
    }

    fn with_xfer<R>(f: impl FnOnce(Option<&SoxFileXfer>) -> R) -> R {
        let xfer = SOX_FILE_XFER.lock().unwrap_or_else(|e| e.into_inner());
        f(xfer.as_ref())
    }

    fn req(cmd: SoxCmd, payload: Vec<u8>) -> SoxRequest {
        SoxRequest {
            cmd,
            req_id: 7,
            payload,
        }
    }

    /// Error text of a `!` response.
    fn err_text(resp: &SoxResponse) -> String {
        assert_eq!(resp.cmd, b'!', "expected an error response");
        let end = resp
            .payload
            .iter()
            .position(|b| *b == 0)
            .unwrap_or(resp.payload.len());
        String::from_utf8_lossy(&resp.payload[..end]).into_owned()
    }

    /// A unique path in the OS temp dir (allowed for writes on every platform).
    fn temp_path(name: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("sandstar_s45_{}_{name}", std::process::id()))
    }

    fn close(session: u16) -> SoxResponse {
        handle_file_close(&req(SoxCmd::FileClose, vec![]), session)
    }

    fn write(session: u16, chunk_num: u16, data: &[u8]) -> SoxResponse {
        let payload = build_file_write_chunk_payload(chunk_num, data);
        handle_file_write(&req(SoxCmd::FileWrite, payload), session)
    }

    /// A runtime with one thread, as the server's.
    fn on_one_thread<R>(work: impl std::future::Future<Output = R>) -> R {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(work)
    }

    /// Longer than any handler of these tests takes.
    const LONG: Duration = Duration::from_secs(30);

    #[test]
    fn only_the_file_requests_that_go_to_the_disk_are_taken_off_the_thread() {
        let taken = |cmd| disk_file_request(&req(cmd, vec![]), OWNER).is_some();
        for cmd in [SoxCmd::FileOpen, SoxCmd::FileClose, SoxCmd::FileRename] {
            assert!(taken(cmd), "{cmd:?} goes to the disk");
        }
        for cmd in [
            SoxCmd::FileRead,
            SoxCmd::FileWrite,
            SoxCmd::Invoke,
            SoxCmd::Write,
            SoxCmd::ReadComp,
            SoxCmd::ReadProp,
            SoxCmd::Add,
            SoxCmd::Delete,
            SoxCmd::Rename,
            SoxCmd::Subscribe,
        ] {
            assert!(!taken(cmd), "{cmd:?} is answered in the packet round");
        }
    }

    #[test]
    fn a_disk_file_request_is_handled_off_the_runtime_thread() {
        fn names_its_thread(req: &SoxRequest, _session: u16) -> SoxResponse {
            let mut resp = SoxResponse::success(req.cmd, req.req_id);
            resp.write_str(&format!("{:?}", std::thread::current().id()));
            resp
        }
        let here = format!("{:?}", std::thread::current().id());

        let resp = on_one_thread(answer_off_thread(
            req(SoxCmd::FileClose, vec![]),
            OWNER,
            names_its_thread,
            LONG,
        ));

        assert_eq!((resp.cmd, resp.req_id), (b'Z', 7));
        let there = String::from_utf8_lossy(&resp.payload);
        assert_ne!(there.trim_end_matches('\0'), here);
    }

    #[test]
    fn a_file_handler_that_does_not_finish_is_answered_as_an_error() {
        fn dies(_req: &SoxRequest, _session: u16) -> SoxResponse {
            panic!("the handler dies: expected in this test")
        }

        let resp = on_one_thread(answer_off_thread(
            req(SoxCmd::FileOpen, vec![]),
            OWNER,
            dies,
            LONG,
        ));

        assert_eq!(resp.req_id, 7);
        assert_eq!(err_text(&resp), "internal error");
    }

    #[test]
    fn a_file_handler_that_hangs_is_answered_as_timed_out_after_the_wait() {
        fn hangs(req: &SoxRequest, _session: u16) -> SoxResponse {
            std::thread::sleep(Duration::from_secs(1));
            SoxResponse::success(req.cmd, req.req_id)
        }
        let wait = Duration::from_millis(40);
        let asked = std::time::Instant::now();

        // The answer is taken inside the runtime: its end waits for the
        // handler, which goes on.
        let (resp, answered_in) = on_one_thread(async {
            let resp = answer_off_thread(req(SoxCmd::FileClose, vec![]), OWNER, hangs, wait).await;
            (resp, asked.elapsed())
        });

        assert_eq!(resp.req_id, 7);
        assert_eq!(err_text(&resp), "timed out");
        assert!(
            answered_in >= wait && answered_in < Duration::from_secs(1),
            "answered in {answered_in:?}"
        );
    }

    #[test]
    fn a_put_closed_off_the_thread_is_on_the_disk_when_it_is_answered() {
        let _guard = lock_file_xfer();
        let path = temp_path("s161_off_thread.bin");
        let _ = std::fs::remove_file(&path);
        let answer = |cmd, payload| {
            let asked = disk_file_request(&req(cmd, payload), OWNER).expect("a disk request");
            asked.answer()
        };
        let open = build_file_open_payload("p", &path.to_string_lossy(), 5, 256);

        // The file is read inside the runtime: the end of the runtime waits
        // for a write that is still going, and would hide an answer that
        // came before the file.
        let on_disk = on_one_thread(async {
            assert_eq!(answer(SoxCmd::FileOpen, open).await.cmd, b'F');
            assert_eq!(write(OWNER, 0, b"hello").cmd, b'H');
            assert_eq!(answer(SoxCmd::FileClose, vec![]).await.cmd, b'Z');
            std::fs::read(&path)
        });

        assert_eq!(on_disk.expect("the put file"), b"hello");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_open_put_bad_method() {
        let _guard = lock_file_xfer();
        let payload = build_file_open_payload("x", "/tmp/test.txt", 10, 256);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(resp.cmd, b'!', "expected error for bad method");
    }

    #[test]
    fn file_open_put_path_traversal_rejected() {
        let _guard = lock_file_xfer();
        let payload = build_file_open_payload("p", "/tmp/../etc/passwd", 10, 256);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(resp.cmd, b'!', "expected error for path traversal");
    }

    #[test]
    fn file_open_put_null_byte_is_a_string_end() {
        let _guard = lock_file_xfer();
        // read_str stops at the NUL: "evil" becomes the next field and the
        // size bytes no longer line up, so the request is refused.
        let payload = build_file_open_payload("p", "/tmp/test\0evil", 10, 256);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(resp.cmd, b'!');
        with_xfer(|x| assert!(x.is_none()));
        assert!(validate_path("/tmp/a\0b", PathUse::Write).is_err());
    }

    #[test]
    fn file_open_put_too_big_rejected() {
        let _guard = lock_file_xfer();
        // 11MB exceeds the 10MB limit
        let payload = build_file_open_payload("p", "/tmp/bigfile", 11 * 1024 * 1024, 256);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(err_text(&resp), "too big");
    }

    #[test]
    fn file_open_put_with_offset_rejected() {
        let _guard = lock_file_xfer();
        let path = temp_path("offset.bin");
        let mut payload = build_file_open_payload("p", &path.to_string_lossy(), 4, 4);
        payload.pop(); // drop end of headers
        payload.extend_from_slice(b"offset\0");
        payload.extend_from_slice(format!("{}\0", usize::MAX).as_bytes());
        payload.push(0x00);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(err_text(&resp), "offset not supported");
        with_xfer(|x| assert!(x.is_none()));
    }

    #[test]
    fn file_open_bad_offset_rejected() {
        let _guard = lock_file_xfer();
        let mut payload = build_file_open_payload("g", "m:sys.xml", 0, 64);
        payload.pop();
        payload.extend_from_slice(b"offset\0-1\0\0");
        let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
        assert_eq!(err_text(&resp), "bad offset");
    }

    #[test]
    fn file_write_chunk_no_transfer() {
        let _guard = lock_file_xfer();
        let resp = write(OWNER, 0, &[1, 2, 3]);
        assert_eq!(err_text(&resp), "no file open");
    }

    #[test]
    fn file_write_chunk_accepts_data() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 10, 10, None));
        let resp = write(OWNER, 0, &[0xAA; 10]);
        assert_eq!(resp.cmd, b'H', "expected success response 'H'");
        with_xfer(|x| {
            let file = x.expect("transfer");
            assert_eq!(file.data, vec![0xAA; 10]);
            assert_eq!(file.chunks_received, 1);
        });
    }

    #[test]
    fn file_write_chunk_out_of_range() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 10, 10, None));
        // Chunk 1 does not exist in a one-chunk file.
        assert_eq!(err_text(&write(OWNER, 1, &[0xBB; 5])), "chunk out of range");
        // The largest chunk number and size do not overflow or panic.
        set_xfer(SoxFileXfer::put(OWNER, 10, usize::from(u16::MAX), None));
        assert_eq!(
            err_text(&write(OWNER, u16::MAX, &[1])),
            "chunk out of range"
        );
    }

    #[test]
    fn file_write_chunk_of_the_wrong_size_rejected() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 12, 8, None));
        // Chunk 0 must be 8 bytes, the last chunk the 4 that remain.
        assert_eq!(err_text(&write(OWNER, 0, &[1; 5])), "bad chunk size");
        assert_eq!(err_text(&write(OWNER, 1, &[1; 8])), "bad chunk size");
        assert_eq!(write(OWNER, 1, &[1; 4]).cmd, b'H');
        with_xfer(|x| assert_eq!(x.expect("transfer").chunks_received, 1));
    }

    #[test]
    fn file_write_short_and_corrupt_payloads() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 8, None));
        for payload in [vec![], vec![0], vec![0, 0, 0], vec![0, 0, 0, 9, 1, 2]] {
            let resp = handle_file_write(&req(SoxCmd::FileWrite, payload), OWNER);
            assert_eq!(resp.cmd, b'!');
            assert!(handle_put_chunk(OWNER, &[0, 0, 0, 9, 1]).is_none());
        }
        with_xfer(|x| assert_eq!(x.expect("transfer").chunks_received, 0));
    }

    #[test]
    fn file_write_multiple_chunks() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 20, 10, None));
        assert_eq!(write(OWNER, 0, &[1, 2, 3, 4, 5, 6, 7, 8, 9, 10]).cmd, b'H');
        assert_eq!(
            write(OWNER, 1, &[11, 12, 13, 14, 15, 16, 17, 18, 19, 20]).cmd,
            b'H'
        );
        with_xfer(|x| {
            let file = x.expect("transfer");
            let expected: Vec<u8> = (1..=20).collect();
            assert_eq!(file.data, expected);
            assert_eq!(file.chunks_received, 2);
            assert!(file.put_complete());
        });
    }

    #[test]
    fn a_repeated_chunk_is_counted_once() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        assert_eq!(write(OWNER, 0, &[1; 4]).cmd, b'H');
        assert_eq!(write(OWNER, 0, &[2; 4]).cmd, b'H');
        with_xfer(|x| {
            let file = x.expect("transfer");
            assert_eq!(file.chunks_received, 1);
            assert!(!file.put_complete());
        });
    }

    #[test]
    fn file_close_clears_state() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::get(OWNER, vec![0u8; 10], 10, 10, 0));
        assert_eq!(close(OWNER).cmd, b'Z');
        assert!(!is_put_transfer_active(OWNER));
        with_xfer(|x| assert!(x.is_none()));
    }

    #[test]
    fn file_close_put_writes_to_disk() {
        let _guard = lock_file_xfer();
        let test_path = temp_path("close_write.bin");
        let _ = std::fs::remove_file(&test_path);
        set_xfer(SoxFileXfer::put(
            OWNER,
            4,
            4,
            Some(test_path.to_string_lossy().into_owned()),
        ));
        assert_eq!(write(OWNER, 0, &[0xDE, 0xAD, 0xBE, 0xEF]).cmd, b'H');
        assert_eq!(close(OWNER).cmd, b'Z');
        let contents = std::fs::read(&test_path).expect("file should exist");
        assert_eq!(contents, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let _ = std::fs::remove_file(&test_path);
    }

    #[test]
    fn file_close_with_missing_chunks_writes_nothing() {
        let _guard = lock_file_xfer();
        let test_path = temp_path("incomplete.bin");
        let _ = std::fs::remove_file(&test_path);
        set_xfer(SoxFileXfer::put(
            OWNER,
            8,
            4,
            Some(test_path.to_string_lossy().into_owned()),
        ));
        assert_eq!(write(OWNER, 1, &[9; 4]).cmd, b'H');
        assert_eq!(err_text(&close(OWNER)), "incomplete");
        assert!(
            !test_path.exists(),
            "an incomplete put must not reach the disk"
        );
        // The transfer is released either way.
        with_xfer(|x| assert!(x.is_none()));
    }

    #[test]
    fn file_close_zero_byte_put_writes_an_empty_file() {
        let _guard = lock_file_xfer();
        let test_path = temp_path("empty.bin");
        let _ = std::fs::remove_file(&test_path);
        set_xfer(SoxFileXfer::put(
            OWNER,
            0,
            256,
            Some(test_path.to_string_lossy().into_owned()),
        ));
        assert_eq!(close(OWNER).cmd, b'Z');
        assert_eq!(std::fs::read(&test_path).expect("file").len(), 0);
        let _ = std::fs::remove_file(&test_path);
    }

    #[test]
    fn is_put_transfer_active_only_for_the_owner() {
        let _guard = lock_file_xfer();
        assert!(!is_put_transfer_active(OWNER));
        set_xfer(SoxFileXfer::put(OWNER, 0, 256, None));
        assert!(is_put_transfer_active(OWNER));
        assert!(!is_put_transfer_active(OTHER));
        clear_file_xfer();
        assert!(!is_put_transfer_active(OWNER));
    }

    #[test]
    fn handle_put_chunk_silent() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        let chunk = build_file_write_chunk_payload(0, &[0xCA, 0xFE, 0xBA, 0xBE]);
        assert!(
            handle_put_chunk(OWNER, &chunk).is_none(),
            "put chunk should be silent"
        );
        with_xfer(|x| {
            let file = x.expect("transfer");
            assert_eq!(&file.data[0..4], &[0xCA, 0xFE, 0xBA, 0xBE]);
            assert_eq!(file.chunks_received, 1);
        });
    }

    #[test]
    fn another_session_cannot_touch_the_transfer() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        let chunk = build_file_write_chunk_payload(0, &[1; 4]);
        assert!(handle_put_chunk(OTHER, &chunk).is_none());
        assert_eq!(err_text(&write(OTHER, 0, &[1; 4])), "no file open");
        let read = handle_file_read(&req(SoxCmd::FileRead, vec![0, 0]), OTHER);
        assert_eq!(err_text(&read), "no file open");
        let open = build_file_open_payload("p", "/tmp/other.bin", 4, 4);
        assert_eq!(
            err_text(&handle_file_open(&req(SoxCmd::FileOpen, open), OTHER)),
            "busy"
        );
        assert_eq!(err_text(&close(OTHER)), "no file open");
        with_xfer(|x| {
            let file = x.expect("the owner's transfer is still open");
            assert_eq!(file.owner, OWNER);
            assert_eq!(file.chunks_received, 0);
        });
    }

    #[test]
    fn the_owner_reopening_replaces_its_transfer() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        let path = temp_path("reopen.bin");
        let open = build_file_open_payload("p", &path.to_string_lossy(), 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, open), OWNER).cmd,
            b'F'
        );
        with_xfer(|x| assert_eq!(x.expect("transfer").file_size, 4));
        clear_file_xfer();
    }

    #[test]
    fn a_transfer_of_a_gone_or_idle_session_is_released() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        release_stale_file_xfer(&[OWNER, OTHER], SOX_FILE_XFER_IDLE);
        with_xfer(|x| assert!(x.is_some(), "live and active: kept"));
        release_stale_file_xfer(&[OTHER], SOX_FILE_XFER_IDLE);
        with_xfer(|x| assert!(x.is_none(), "owner session gone: released"));

        set_xfer(SoxFileXfer::get(OWNER, vec![1; 4], 4, 4, 0));
        release_stale_file_xfer(&[OWNER], Duration::ZERO);
        with_xfer(|x| assert!(x.is_none(), "idle: released"));
    }

    #[test]
    fn file_read_never_panics_on_large_offsets_or_chunks() {
        let _guard = lock_file_xfer();
        for offset in [0, 9, 10, usize::MAX - 5, usize::MAX] {
            set_xfer(SoxFileXfer::get(
                OWNER,
                vec![7u8; 10],
                4,
                10usize.saturating_sub(offset),
                offset,
            ));
            for chunk in [0u16, 1, 2, 3, u16::MAX] {
                let payload = chunk.to_be_bytes().to_vec();
                let resp = handle_file_read(&req(SoxCmd::FileRead, payload), OWNER);
                assert!(resp.cmd == b'G' || resp.cmd == b'!');
            }
        }
        set_xfer(SoxFileXfer::get(OWNER, (0u8..10).collect(), 4, 10, 0));
        let last = handle_file_read(&req(SoxCmd::FileRead, vec![0, 2]), OWNER);
        assert_eq!(last.payload, vec![8, 9]);
        let short = handle_file_read(&req(SoxCmd::FileRead, vec![0]), OWNER);
        assert_eq!(err_text(&short), "bad chunk");
    }

    // ---- validate_path (R-15) ----

    /// The temp dir as a string with no trailing separator.
    fn temp_str() -> String {
        std::env::temp_dir()
            .to_string_lossy()
            .trim_end_matches(['/', '\\'])
            .to_string()
    }

    #[test]
    fn the_devices_write_list_has_no_directory_every_user_can_write_into() {
        let dirs = device_write_dirs();
        // The temp directory, and with it the IPC socket of a server started by hand.
        for refused in [
            "/tmp",
            "/tmp/x.bin",
            "/tmp/sandstar-engine.sock",
            "/var/tmp/x",
        ] {
            assert!(!under_any(Path::new(refused), &dirs), "{refused}");
        }
        for taken in [
            "/home/eacio/sandstar/etc/config/points.csv",
            "/home/eacio/sandstar/etc/manifests/control.xml",
        ] {
            assert!(under_any(Path::new(taken), &dirs), "{taken}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_write_into_the_temp_directory_is_refused_with_the_devices_list() {
        let (write, read) = (device_write_dirs(), read_allowed_dirs());
        let sub = format!("/tmp/sandstar_s162_{}", std::process::id());
        let in_sub = format!("{sub}/f.bin");
        for path in ["/tmp/s162.bin", "/tmp/sandstar-engine.sock", &in_sub] {
            for use_ in [PathUse::WriteCheck, PathUse::Write, PathUse::RenameSource] {
                let res = validate_path_in(path, use_, &write, &read);
                assert_eq!(res.err(), Some("invalid path"), "{path} as {use_:?}");
            }
        }
        assert!(
            !Path::new(&sub).exists(),
            "no directory is created for a refused write"
        );
    }

    #[test]
    fn a_directory_added_for_writes_is_in_the_list_once_beside_the_devices() {
        let _guard = lock_file_xfer();
        let added = temp_path("s162_added");
        allow_writes_under(&added);
        allow_writes_under(&added);

        let dirs = allowed_write_dirs();

        assert_eq!(dirs.iter().filter(|d| **d == added).count(), 1);
        assert!(under_any(&added.join("f.bin"), &dirs));
        for kept in device_write_dirs() {
            assert!(dirs.contains(&kept), "{kept:?} is still in the list");
        }
    }

    #[test]
    fn validate_path_rejects_a_sibling_with_the_same_prefix() {
        // "/tmp" must not admit "/tmpX"; no directory may appear there.
        let sibling = format!("{}S45x{}", temp_str(), std::process::id());
        let _ = std::fs::remove_dir_all(&sibling);
        let file = Path::new(&sibling).join("sub").join("f.bin");
        let res = validate_path(&file.to_string_lossy(), PathUse::Write);
        assert_eq!(res.err(), Some("invalid path"));
        assert!(
            !Path::new(&sibling).exists(),
            "nothing is created before the check"
        );
        assert!(validate_path("/home/eacio/sandstar/etc/config2/f", PathUse::Write).is_err());
    }

    #[test]
    fn validate_path_creates_missing_dirs_only_inside_the_allowed_tree() {
        let dir = temp_path("newdir");
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("a").join("f.bin");
        let ok = validate_path(&file.to_string_lossy(), PathUse::Write).expect("allowed");
        assert!(dir.join("a").is_dir());
        assert_eq!(ok.file_name(), file.file_name());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_path_rename_source_creates_nothing() {
        let dir = temp_path("missing_src");
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("f.bin");
        let res = validate_path(&file.to_string_lossy(), PathUse::RenameSource);
        assert_eq!(res.err(), Some("not found"));
        assert!(!dir.exists());
    }

    #[test]
    fn validate_path_rejects_relative_and_dotdot() {
        assert!(validate_path("tmp/f", PathUse::Write).is_err());
        assert!(validate_path("/tmp/../etc/f", PathUse::Write).is_err());
        assert!(validate_path("/tmp/../etc/f", PathUse::Read).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn validate_path_rejects_a_link_out_of_the_allowed_tree() {
        let outside = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("s45_outside_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&outside);
        std::fs::create_dir_all(&outside).expect("outside dir");
        let link = temp_path("link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");

        // Existing parent behind the link.
        let direct = link.join("f.bin");
        assert!(validate_path(&direct.to_string_lossy(), PathUse::Write).is_err());
        // New directories behind the link must not be created.
        let deep = link.join("made").join("f.bin");
        assert!(validate_path(&deep.to_string_lossy(), PathUse::Write).is_err());
        assert!(
            !outside.join("made").exists(),
            "no directory outside the allowed tree"
        );

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_dir_all(&outside);
    }

    #[test]
    fn file_rename_empty_paths_rejected() {
        let payload = vec![0x00, 0x00]; // empty "from" and "to"
        let resp = handle_file_rename(&req(SoxCmd::FileRename, payload));
        assert_eq!(resp.cmd, b'!', "expected error for empty paths");
    }

    #[test]
    fn file_rename_path_traversal_rejected() {
        let mut payload = Vec::new();
        payload.extend_from_slice(b"/tmp/../etc/shadow\0");
        payload.extend_from_slice(b"/tmp/renamed\0");
        let resp = handle_file_rename(&req(SoxCmd::FileRename, payload));
        assert_eq!(resp.cmd, b'!', "expected error for path traversal");
    }

    fn rename_payload(from: &Path, to: &Path) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(from.to_string_lossy().as_bytes());
        payload.push(0x00);
        payload.extend_from_slice(to.to_string_lossy().as_bytes());
        payload.push(0x00);
        payload
    }

    #[test]
    fn file_rename_success() {
        let from = temp_path("rename_from.txt");
        let to = temp_path("rename_to.txt");
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
        std::fs::write(&from, b"test content").expect("write source file");

        let resp = handle_file_rename(&req(SoxCmd::FileRename, rename_payload(&from, &to)));
        assert_eq!(resp.cmd, b'B', "expected success response 'B'");
        assert!(!from.exists(), "source should not exist after rename");
        assert_eq!(std::fs::read(&to).expect("read dest file"), b"test content");
        let _ = std::fs::remove_file(&to);
    }

    #[test]
    fn file_rename_source_not_found() {
        let from = temp_path("nonexistent.txt");
        let to = temp_path("rename_dest.txt");
        let _ = std::fs::remove_file(&from);
        let _ = std::fs::remove_file(&to);
        let resp = handle_file_rename(&req(SoxCmd::FileRename, rename_payload(&from, &to)));
        assert_eq!(err_text(&resp), "not found");
    }

    #[test]
    fn file_write_not_in_put_mode() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::get(OWNER, vec![0u8; 10], 10, 10, 0));
        assert_eq!(err_text(&write(OWNER, 0, &[1, 2, 3])), "not in put mode");
    }

    #[test]
    fn full_put_flow_open_write_close() {
        let _guard = lock_file_xfer();
        let test_path = temp_path("full_put.bin");
        let _ = std::fs::remove_file(&test_path);
        let file_data = b"Hello, Sandstar!";

        let open = build_file_open_payload("p", &test_path.to_string_lossy(), 16, 8);
        let resp = handle_file_open(&req(SoxCmd::FileOpen, open), OWNER);
        assert_eq!(resp.cmd, b'F', "fileOpen put: {:?}", resp.payload);
        assert!(is_put_transfer_active(OWNER));

        assert_eq!(write(OWNER, 0, &file_data[0..8]).cmd, b'H');
        // The second chunk arrives as a raw 'k' message, as Sedona sends it.
        let chunk = build_file_write_chunk_payload(1, &file_data[8..16]);
        assert!(handle_put_chunk(OWNER, &chunk).is_none());
        assert_eq!(close(OWNER).cmd, b'Z');

        assert_eq!(
            std::fs::read(&test_path).expect("file should exist"),
            file_data
        );
        let _ = std::fs::remove_file(&test_path);
    }

    #[test]
    fn file_open_short_or_odd_payloads_are_refused_without_panic() {
        let _guard = lock_file_xfer();
        let cases: Vec<Vec<u8>> = vec![
            vec![],
            vec![b'p'],
            b"p\0".to_vec(),
            b"p\0/tmp/x\0".to_vec(),
            b"p\0/tmp/x\0\0\0\0\x04".to_vec(), // size but no chunk size
        ];
        for payload in cases {
            let resp = handle_file_open(&req(SoxCmd::FileOpen, payload), OWNER);
            assert_eq!(err_text(&resp), "bad request");
        }
        // Multi-byte UTF-8 in the uri: answered either way, no panic.
        for uri in ["/tmp/çğ\u{1F600}/ü.bin", "m:ü\u{1F600}.xml", "/kits/ş"] {
            let open = build_file_open_payload("p", uri, 4, 4);
            let resp = handle_file_open(&req(SoxCmd::FileOpen, open), OWNER);
            assert!(resp.cmd == b'F' || resp.cmd == b'!');
            clear_file_xfer();
        }
    }

    #[test]
    fn file_open_put_touches_nothing_until_close() {
        let _guard = lock_file_xfer();
        let dir = temp_path("lazy_dir");
        let _ = std::fs::remove_dir_all(&dir);
        let target = dir.join("sub").join("f.bin");
        let open = build_file_open_payload("p", &target.to_string_lossy(), 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, open), OWNER).cmd,
            b'F'
        );
        assert!(!dir.exists(), "fileOpen creates no directory");
        // Abandoned: still nothing on disk, and the close says so.
        release_stale_file_xfer(&[], SOX_FILE_XFER_IDLE);
        assert!(!dir.exists());
        assert_eq!(err_text(&close(OWNER)), "transfer expired");
        // A second close of that session is a plain no-op again.
        assert_eq!(close(OWNER).cmd, b'Z');

        let open = build_file_open_payload("p", &target.to_string_lossy(), 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, open), OWNER).cmd,
            b'F'
        );
        assert_eq!(write(OWNER, 0, b"abcd").cmd, b'H');
        assert_eq!(close(OWNER).cmd, b'Z');
        assert_eq!(std::fs::read(&target).expect("written"), b"abcd");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_refused_file_open_keeps_the_owners_transfer() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        assert_eq!(write(OWNER, 0, &[1; 4]).cmd, b'H');
        let bad = build_file_open_payload("p", "/tmp/../etc/x", 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, bad), OWNER).cmd,
            b'!'
        );
        let big = build_file_open_payload("p", "/tmp/x", 11 * 1024 * 1024, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, big), OWNER).cmd,
            b'!'
        );
        with_xfer(|x| assert_eq!(x.expect("kept").chunks_received, 1));
    }

    #[test]
    fn rejected_chunks_are_counted() {
        let _guard = lock_file_xfer();
        set_xfer(SoxFileXfer::put(OWNER, 8, 4, None));
        for _ in 0..5 {
            assert!(handle_put_chunk(OWNER, &[0, 9, 0, 1, 7]).is_none());
        }
        assert_eq!(err_text(&write(OWNER, 0, &[1; 3])), "bad chunk size");
        with_xfer(|x| {
            let file = x.expect("transfer");
            assert_eq!(file.rejected, 6);
            assert_eq!(file.chunks_received, 0);
        });
    }

    #[test]
    fn validate_path_allows_dots_inside_a_name() {
        let file = temp_path("kit..xml");
        assert!(validate_path(&file.to_string_lossy(), PathUse::WriteCheck).is_ok());
    }

    #[test]
    fn validate_path_creates_a_missing_allowed_dir() {
        // The allowed dir itself does not exist yet, its parent does (as with
        // etc/manifests on a fresh device): a put must still be possible.
        let root = temp_path("allow_root");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("root");
        let allowed = root.join("manifests");
        let dirs = vec![allowed.clone()];
        let f = allowed.join("kit.xml").to_string_lossy().into_owned();
        assert!(validate_path_in(&f, PathUse::WriteCheck, &dirs, &[]).is_ok());
        assert!(!allowed.exists(), "a check creates nothing");
        assert!(validate_path_in(&f, PathUse::Write, &dirs, &[]).is_ok());
        assert!(allowed.is_dir());
        // Beside the allowed dir: refused, nothing created.
        let b = root
            .join("other")
            .join("x.xml")
            .to_string_lossy()
            .into_owned();
        assert!(validate_path_in(&b, PathUse::Write, &dirs, &[]).is_err());
        assert!(!root.join("other").exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_link_as_the_file_itself_is_refused() {
        let _guard = lock_file_xfer();
        let outside = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("target")
            .join(format!("s45_victim_{}", std::process::id()));
        std::fs::create_dir_all(outside.parent().expect("parent")).expect("target dir");
        std::fs::write(&outside, b"keep").expect("victim");
        let link = temp_path("file_link");
        let _ = std::fs::remove_file(&link);
        std::os::unix::fs::symlink(&outside, &link).expect("symlink");
        let l = link.to_string_lossy().into_owned();

        assert!(validate_path(&l, PathUse::WriteCheck).is_err());
        assert!(validate_path(&l, PathUse::RenameSource).is_err());
        let open = build_file_open_payload("p", &l, 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, open), OWNER).cmd,
            b'!'
        );

        // A link put in place after fileOpen is refused at fileClose.
        let target = temp_path("late_link");
        let _ = std::fs::remove_file(&target);
        let t = target.to_string_lossy().into_owned();
        let open = build_file_open_payload("p", &t, 4, 4);
        assert_eq!(
            handle_file_open(&req(SoxCmd::FileOpen, open), OWNER).cmd,
            b'F'
        );
        assert_eq!(write(OWNER, 0, b"new!").cmd, b'H');
        std::os::unix::fs::symlink(&outside, &target).expect("late symlink");
        assert_eq!(close(OWNER).cmd, b'!', "the target is a link at fileClose");
        assert_eq!(std::fs::read(&outside).expect("victim"), b"keep");

        let _ = std::fs::remove_file(&link);
        let _ = std::fs::remove_file(&target);
        let _ = std::fs::remove_file(&outside);
    }

    // ---- Persistence tests ----

    #[test]
    fn persist_save_load_round_trip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        // Build a tree with channel components and user-added components
        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());

        // Add two user-added components under control (comp_id=6)
        let id1 = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id1,
            parent_id: 6,
            name: "myConst".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Float(72.5),
            }],
            links: Vec::new(),
        });
        tree.mark_user_added(id1);

        let id2 = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id2,
            parent_id: 6,
            name: "myAdd".into(),
            type_name: "control::Add2".into(),
            kit_id: 5,
            type_id: 2,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "in1".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(0.0),
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id2);

        // Add a link between them
        tree.add_link(id1, 0, id2, 0);
        tree.mark_dirty();

        // Save
        tree.save_user_components().expect("save should succeed");
        assert!(persist_path.exists(), "persist file should be created");

        // Load into a new tree built from the same channels
        let mut tree2 = ComponentTree::from_channels(&channels);
        tree2.set_persist_path(persist_str);
        let loaded = tree2.load_user_components().expect("load should succeed");
        assert_eq!(loaded, 2);

        // Verify components restored
        let comp1 = tree2.get(id1).expect("user comp 1 should exist");
        assert_eq!(comp1.name, "myConst");
        assert_eq!(comp1.parent_id, 6);
        assert_eq!(comp1.slots.len(), 1);
        assert_eq!(comp1.slots[0].value, SlotValue::Float(72.5));

        let comp2 = tree2.get(id2).expect("user comp 2 should exist");
        assert_eq!(comp2.name, "myAdd");
        assert_eq!(comp2.slots.len(), 3);

        // Verify link restored
        assert!(!comp2.links.is_empty(), "links should be restored");
        assert_eq!(comp2.links[0].from_comp, id1);
        assert_eq!(comp2.links[0].to_comp, id2);

        // Verify user_added_ids restored
        assert!(tree2.is_user_added(id1));
        assert!(tree2.is_user_added(id2));

        // Verify next_comp_id is correct (no collisions)
        let id3 = tree2.next_comp_id();
        assert!(id3 > id2, "next_comp_id should be beyond loaded components");

        // Verify parent registered children
        let control = tree2.get(6).expect("control folder should exist");
        assert!(
            control.children.contains(&id1),
            "control should contain user comp 1"
        );
        assert!(
            control.children.contains(&id2),
            "control should contain user comp 2"
        );
    }

    #[test]
    fn persist_channel_comps_not_saved() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str);

        // No user-added components — save should produce empty list
        tree.mark_dirty();
        tree.save_user_components().expect("save should succeed");

        let json = std::fs::read_to_string(&persist_path).expect("read");
        let data: PersistData = serde_json::from_str(&json).expect("parse");
        assert_eq!(
            data.components.len(),
            0,
            "channel components should NOT be saved"
        );
        assert_eq!(data.user_added_ids.len(), 0);
    }

    #[test]
    fn persist_user_comps_are_saved() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str);

        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "userComp".into(),
            type_name: "test::Thing".into(),
            kit_id: 99,
            type_id: 1,
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "val".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(42),
            }],
            links: Vec::new(),
        });
        tree.mark_user_added(id);

        tree.save_user_components().expect("save should succeed");

        let json = std::fs::read_to_string(&persist_path).expect("read");
        let data: PersistData = serde_json::from_str(&json).expect("parse");
        assert_eq!(data.components.len(), 1);
        assert_eq!(data.components[0].name, "userComp");
        assert_eq!(data.user_added_ids, vec![id]);
    }

    #[test]
    fn persist_dirty_flag_behavior() {
        let mut tree = ComponentTree::new();

        // Initially not dirty
        assert!(!tree.take_dirty());

        // Mark dirty
        tree.mark_dirty();
        assert!(tree.take_dirty());

        // take_dirty clears the flag
        assert!(!tree.take_dirty());

        // mark_user_added sets dirty
        tree.mark_user_added(999);
        assert!(tree.take_dirty());
    }

    /// A tree with one user component whose only slot holds `value`, saved
    /// to a file in `dir`.
    fn tree_saving_to(dir: &tempfile::TempDir, value: i32) -> (ComponentTree, u16, String) {
        let path = dir
            .path()
            .join("sox_components.json")
            .to_str()
            .unwrap()
            .to_string();
        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(path.clone());
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "userComp".into(),
            type_name: "test::Thing".into(),
            kit_id: 99,
            type_id: 1,
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "val".into(),
                type_id: SoxValueType::Int as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Int(value),
            }],
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        (tree, id, path)
    }

    /// The value the saved file holds for the component of `tree_saving_to`.
    fn value_on_disk(path: &str) -> SlotValue {
        let data: PersistData =
            serde_json::from_str(&std::fs::read_to_string(path).expect("read")).expect("parse");
        data.components[0].slots[0].value.clone()
    }

    #[test]
    fn a_change_made_after_the_snapshot_is_in_the_next_save_not_in_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, id, path) = tree_saving_to(&dir, 42);
        assert!(tree.take_dirty());
        let snapshot = tree.save_snapshot();
        assert_eq!(snapshot.components(), 1);
        // Nothing is written by taking it.
        assert!(!std::path::Path::new(&path).exists());

        // The tree changes while the snapshot waits to be written.
        tree.get_mut(id).unwrap().slots[0].value = SlotValue::Int(43);
        tree.mark_dirty();

        assert_eq!(snapshot.write(), Ok(SaveOutcome::Written));
        assert_eq!(value_on_disk(&path), SlotValue::Int(42));
        // The change is still owed to the disk, and the next save has it.
        assert!(tree.take_dirty());
        assert_eq!(tree.save_snapshot().write(), Ok(SaveOutcome::Written));
        assert_eq!(value_on_disk(&path), SlotValue::Int(43));
        assert!(!std::path::Path::new(&format!("{path}.tmp")).exists());
    }

    #[test]
    fn a_snapshot_written_after_a_later_one_leaves_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, id, path) = tree_saving_to(&dir, 1);
        let first = tree.save_snapshot();
        tree.get_mut(id).unwrap().slots[0].value = SlotValue::Int(2);
        let second = tree.save_snapshot();
        tree.get_mut(id).unwrap().slots[0].value = SlotValue::Int(3);
        let third = tree.save_snapshot();

        // The later one gets to the disk first.
        assert_eq!(second.write(), Ok(SaveOutcome::Written));
        assert_eq!(first.write(), Ok(SaveOutcome::Superseded));
        assert_eq!(value_on_disk(&path), SlotValue::Int(2));
        // In order, each one is written.
        assert_eq!(third.write(), Ok(SaveOutcome::Written));
        assert_eq!(value_on_disk(&path), SlotValue::Int(3));
    }

    #[test]
    fn a_save_that_fails_does_not_stand_in_the_way_of_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, _id, path) = tree_saving_to(&dir, 7);
        // The file's parent is a file, so it cannot be written.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        tree.set_persist_path(
            blocker
                .join("sox_components.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let lost = tree.save_snapshot();
        assert!(lost.write().is_err());

        tree.set_persist_path(path.clone());
        assert_eq!(tree.save_snapshot().write(), Ok(SaveOutcome::Written));
        assert_eq!(value_on_disk(&path), SlotValue::Int(7));
    }

    #[test]
    fn a_snapshot_is_written_while_the_tree_stays_locked() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _id, path) = tree_saving_to(&dir, 5);
        let shared = Arc::new(std::sync::RwLock::new(tree));
        // The write lock is held here for the whole write.
        let guard = shared.write().unwrap();
        let snapshot = guard.save_snapshot();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let writer = std::thread::spawn(move || {
            let _ = done_tx.send(snapshot.write());
        });
        let result = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the write waited for the tree's lock");
        assert_eq!(result, Ok(SaveOutcome::Written));
        drop(guard);
        writer.join().unwrap();
        assert_eq!(value_on_disk(&path), SlotValue::Int(5));
    }

    /// Waits until `path` is there; panics after ten seconds.
    async fn wait_for_file(path: &str) {
        for _ in 0..1000 {
            if std::path::Path::new(path).exists() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("{path} was not written");
    }

    #[tokio::test]
    async fn write_snapshot_starts_the_write_when_it_is_called() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _id, path) = tree_saving_to(&dir, 3);
        // The future is kept and not polled: the file is written all the same.
        let write = write_snapshot(tree.save_snapshot());
        wait_for_file(&path).await;
        assert_eq!(value_on_disk(&path), SlotValue::Int(3));
        assert_eq!(write.await, Ok(SaveOutcome::Written));
    }

    // The gate is held across the await on purpose: holding it is what
    // keeps the write from ending.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn a_client_is_told_its_save_failed_when_the_write_does_not_end() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _id, path) = tree_saving_to(&dir, 9);
        let gate = tree.save_gate.clone();
        let save = ClientSave::new(&tree, "save");

        let held = gate.written.lock().unwrap();
        let written = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            save.written_within(std::time::Duration::from_millis(100)),
        )
        .await
        .expect("the wait for the write has no end");
        assert!(!written, "answered as saved while the write could not end");
        assert!(!std::path::Path::new(&path).exists());

        // The write was not stopped: it reaches the disk once it can.
        drop(held);
        wait_for_file(&path).await;
        assert_eq!(value_on_disk(&path), SlotValue::Int(9));
    }

    // As above: the gate is held on purpose.
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn write_snapshot_does_not_write_on_the_runtime_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, _id, path) = tree_saving_to(&dir, 9);
        let snapshot = tree.save_snapshot();
        let gate = tree.save_gate.clone();

        // The gate is held on this, the runtime's only thread. A write on
        // this thread would wait for it here and never come back.
        let held = gate.written.lock().unwrap();
        let mut write = Box::pin(write_snapshot(snapshot));
        let waited = tokio::time::timeout(std::time::Duration::from_millis(200), &mut write).await;
        assert!(waited.is_err(), "written while the gate was held");
        assert!(!std::path::Path::new(&path).exists());

        drop(held);
        assert_eq!(write.await, Ok(SaveOutcome::Written));
        assert_eq!(value_on_disk(&path), SlotValue::Int(9));
    }

    #[tokio::test]
    async fn write_snapshot_passes_a_failed_write_on() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, _id, _path) = tree_saving_to(&dir, 9);
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        tree.set_persist_path(
            blocker
                .join("sox_components.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let result = write_snapshot(tree.save_snapshot()).await;
        assert!(result.is_err(), "{result:?}");
    }

    /// The tree of `tree_saving_to` with more slots on its component: the
    /// actions `save` (1), `hibernate` (2) and `set` (3), and a property
    /// that is only named `save` (4).
    fn tree_with_save_actions(dir: &tempfile::TempDir) -> (ComponentTree, u16, String) {
        let (mut tree, id, path) = tree_saving_to(dir, 42);
        let comp = tree.get_mut(id).unwrap();
        for name in ["save", "hibernate", "set"] {
            comp.slots.push(VirtualSlot {
                name: name.into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            });
        }
        comp.slots.push(VirtualSlot {
            name: "save".into(),
            type_id: SoxValueType::Int as u8,
            flags: SLOT_FLAG_CONFIG,
            value: SlotValue::Int(0),
        });
        (tree, id, path)
    }

    fn invoke_request(comp_id: u16, slot_id: u8) -> SoxRequest {
        let mut payload = comp_id.to_be_bytes().to_vec();
        payload.push(slot_id);
        SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 9,
            payload,
        }
    }

    #[tokio::test]
    async fn a_binary_save_is_taken_before_its_handler_and_answered_after_the_write() {
        for slot in [1u8, 2] {
            let dir = tempfile::tempdir().unwrap();
            let (tree, id, path) = tree_with_save_actions(&dir);
            let asked = save_invoke(&invoke_request(id, slot), &tree).expect("a save");
            // Taking it writes nothing.
            assert!(!std::path::Path::new(&path).exists(), "slot {slot}");
            let answer = asked.answer().await;
            assert_eq!(
                answer.to_bytes(),
                SoxResponse::success(SoxCmd::Invoke, 9).to_bytes(),
                "slot {slot}"
            );
            assert_eq!(value_on_disk(&path), SlotValue::Int(42), "slot {slot}");
        }
    }

    #[tokio::test]
    async fn a_binary_save_that_fails_is_answered_with_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let (mut tree, id, _path) = tree_with_save_actions(&dir);
        // The file's parent is a file, so it cannot be written.
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        tree.set_persist_path(
            blocker
                .join("sox_components.json")
                .to_str()
                .unwrap()
                .to_string(),
        );
        let asked = save_invoke(&invoke_request(id, 1), &tree).expect("a save");
        let answer = asked.answer().await.to_bytes();
        assert_eq!(answer.first(), Some(&b'!'));
        assert_eq!(
            answer,
            error_msg(SoxCmd::Invoke, 9, "save failed").to_bytes()
        );
        // The handler, for a caller that did not take the save first,
        // gives the same answer.
        assert_eq!(
            handle_invoke(&invoke_request(id, 1), &mut tree).to_bytes(),
            answer
        );
    }

    #[test]
    fn only_a_save_action_is_taken_out_of_the_packet_round() {
        let dir = tempfile::tempdir().unwrap();
        let (tree, id, path) = tree_with_save_actions(&dir);
        // Another action, a property named like the action, a property, a
        // slot that is not there and a component that is not there.
        for (comp, slot) in [(id, 3u8), (id, 4), (id, 0), (id, 99), (9999, 1)] {
            assert!(
                save_invoke(&invoke_request(comp, slot), &tree).is_none(),
                "{comp}/{slot}"
            );
        }
        // A request too short to name a component and a slot.
        for payload in [Vec::new(), vec![0], id.to_be_bytes().to_vec()] {
            let req = SoxRequest {
                cmd: SoxCmd::Invoke,
                req_id: 9,
                payload,
            };
            assert!(save_invoke(&req, &tree).is_none());
        }
        // The same bytes under another command.
        let mut req = invoke_request(id, 1);
        req.cmd = SoxCmd::Write;
        assert!(save_invoke(&req, &tree).is_none());
        assert!(!std::path::Path::new(&path).exists());
    }

    #[test]
    fn persist_load_nonexistent_file_is_noop() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("does_not_exist.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::new();
        tree.set_persist_path(persist_str);

        let loaded = tree
            .load_user_components()
            .expect("load should succeed even with no file");
        assert_eq!(loaded, 0);
    }

    #[test]
    fn the_saved_file_lists_components_in_id_order_and_does_not_change_between_saves() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let build = || {
            let mut tree = ComponentTree::from_channels(&[]);
            tree.set_persist_path(persist_str.clone());
            let mut ids = Vec::new();
            for n in 0..40 {
                let id = tree.next_comp_id();
                tree.add(VirtualComponent {
                    comp_id: id,
                    parent_id: 6,
                    name: format!("c{n}"),
                    type_name: "test::Thing".into(),
                    kit_id: 99,
                    type_id: 1,
                    children: Vec::new(),
                    slots: Vec::new(),
                    links: Vec::new(),
                });
                tree.mark_user_added(id);
                ids.push(id);
            }
            (tree, ids)
        };

        // Two trees with the same content: each set has its own hash seed,
        // so an order taken from the set differs between them.
        let (first, ids) = build();
        first.save_user_components().expect("save");
        let one = std::fs::read_to_string(&persist_path).expect("read");
        let (second, _) = build();
        second.save_user_components().expect("save");
        let two = std::fs::read_to_string(&persist_path).expect("read");
        assert_eq!(one, two, "the same content must give the same file");

        let data: PersistData = serde_json::from_str(&one).expect("parse");
        let saved: Vec<u16> = data.components.iter().map(|c| c.comp_id).collect();
        assert_eq!(saved, ids, "components are in id order");
        assert_eq!(data.user_added_ids, ids, "ids are in order");
    }

    #[test]
    fn a_saved_file_with_a_float_that_is_not_a_number_loads_again() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str.clone());
        let id = tree.next_comp_id();
        let mut comp = typed_comp(id, SoxValueType::Float, SlotValue::Float(f32::NAN));
        comp.parent_id = 6;
        tree.add(comp);
        tree.mark_user_added(id);
        let other = tree.next_comp_id();
        let mut comp = typed_comp(other, SoxValueType::Float, SlotValue::Float(2.5));
        comp.parent_id = 6;
        tree.add(comp);
        tree.mark_user_added(other);
        tree.save_user_components().expect("save");

        let mut again = ComponentTree::from_channels(&[]);
        again.set_persist_path(persist_str);
        let loaded = again.load_user_components();
        assert_eq!(
            loaded,
            Ok(2),
            "file: {}",
            std::fs::read_to_string(&persist_path).unwrap()
        );
        assert_eq!(
            again.get(other).unwrap().slots[1].value,
            SlotValue::Float(2.5)
        );
        assert!(matches!(again.get(id).unwrap().slots[1].value, SlotValue::Float(v) if v.is_nan()));
    }

    #[test]
    fn persist_delete_removes_from_user_added_ids() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str.clone());

        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "toDelete".into(),
            type_name: "test::Thing".into(),
            kit_id: 99,
            type_id: 1,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        assert!(tree.is_user_added(id));

        // Remove it (simulating handle_delete behavior)
        tree.remove(id);
        tree.user_added_ids.remove(&id);
        tree.mark_dirty();

        assert!(!tree.is_user_added(id));

        // Save and verify it's gone
        tree.save_user_components().expect("save");
        let json = std::fs::read_to_string(&persist_path).expect("read");
        let data: PersistData = serde_json::from_str(&json).expect("parse");
        assert_eq!(data.components.len(), 0);
    }

    #[test]
    fn persist_slot_value_types_round_trip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str.clone());

        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "allTypes".into(),
            type_name: "test::AllTypes".into(),
            kit_id: 99,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "b".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Bool(true),
                },
                VirtualSlot {
                    name: "i".into(),
                    type_id: 2,
                    flags: 0,
                    value: SlotValue::Int(-42),
                },
                VirtualSlot {
                    name: "l".into(),
                    type_id: 3,
                    flags: 0,
                    value: SlotValue::Long(123456789),
                },
                VirtualSlot {
                    name: "f".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(3.14),
                },
                VirtualSlot {
                    name: "d".into(),
                    type_id: 5,
                    flags: 0,
                    value: SlotValue::Double(2.71828),
                },
                VirtualSlot {
                    name: "s".into(),
                    type_id: 7,
                    flags: 0,
                    value: SlotValue::Str("hello".into()),
                },
                VirtualSlot {
                    name: "buf".into(),
                    type_id: 8,
                    flags: 0,
                    value: SlotValue::Buf(vec![1, 2, 3]),
                },
                VirtualSlot {
                    name: "n".into(),
                    type_id: 0,
                    flags: 0,
                    value: SlotValue::Null,
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id);

        tree.save_user_components().expect("save");

        let mut tree2 = ComponentTree::from_channels(&[]);
        tree2.set_persist_path(persist_str);
        tree2.load_user_components().expect("load");

        let comp = tree2.get(id).expect("comp should exist");
        assert_eq!(comp.slots[0].value, SlotValue::Bool(true));
        assert_eq!(comp.slots[1].value, SlotValue::Int(-42));
        assert_eq!(comp.slots[2].value, SlotValue::Long(123456789));
        assert_eq!(comp.slots[3].value, SlotValue::Float(3.14));
        assert_eq!(comp.slots[4].value, SlotValue::Double(2.71828));
        assert_eq!(comp.slots[5].value, SlotValue::Str("hello".into()));
        assert_eq!(comp.slots[6].value, SlotValue::Buf(vec![1, 2, 3]));
        assert_eq!(comp.slots[7].value, SlotValue::Null);
    }

    #[test]
    fn persist_next_comp_id_restored_correctly() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&sample_channels());
        tree.set_persist_path(persist_str.clone());

        // Add a component with a high ID
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "highId".into(),
            type_name: "test::Thing".into(),
            kit_id: 99,
            type_id: 1,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        tree.save_user_components().expect("save");

        // Load into a fresh tree — next_comp_id should not collide
        let mut tree2 = ComponentTree::from_channels(&sample_channels());
        tree2.set_persist_path(persist_str);
        tree2.load_user_components().expect("load");

        let new_id = tree2.next_comp_id();
        assert!(
            new_id > id,
            "next_comp_id ({new_id}) should be > loaded id ({id})"
        );
    }

    // ---- Cycle detection tests ----

    #[test]
    fn cycle_detection_simple_no_cycle() {
        // A→B should be allowed (no cycle)
        let mut tree = ComponentTree::from_channels(&sample_channels());
        assert!(tree.add_link(100, 0, 101, 0));
    }

    #[test]
    fn cycle_detection_direct_cycle_rejected() {
        // A→B then B→A should be rejected (direct cycle)
        let mut tree = ComponentTree::from_channels(&sample_channels());
        assert!(tree.add_link(100, 0, 101, 0));
        assert!(!tree.add_link(101, 0, 100, 0));
    }

    #[test]
    fn cycle_detection_longer_chain_rejected() {
        // A→B→C then C→A should be rejected (3-node cycle)
        let mut tree = ComponentTree::from_channels(&sample_channels());
        assert!(tree.add_link(100, 0, 101, 0));
        assert!(tree.add_link(101, 0, 102, 0));
        assert!(!tree.add_link(102, 0, 100, 0));
    }

    #[test]
    fn cycle_detection_self_loop_allowed() {
        // A→A self-loop should be allowed (editor uses these)
        let mut tree = ComponentTree::from_channels(&sample_channels());
        assert!(tree.add_link(100, 0, 100, 1));
    }

    #[test]
    fn cycle_detection_chain_then_cycle() {
        // A→B→C, then C→A via different slots — still a cycle
        let mut tree = ComponentTree::from_channels(&sample_channels());
        assert!(tree.add_link(100, 1, 101, 2));
        assert!(tree.add_link(101, 3, 102, 4));
        // C→A would close the cycle
        assert!(!tree.add_link(102, 5, 100, 6));
    }

    #[test]
    fn cycle_detection_large_chain_no_cycle() {
        // Build a long chain of components without a cycle — all should be allowed.
        // Use dynamically-added components beyond the channel range.
        let mut tree = ComponentTree::from_channels(&sample_channels());
        // Add extra components (IDs 200..209)
        for id in 200..210u16 {
            tree.add(VirtualComponent {
                comp_id: id,
                parent_id: 1,
                name: format!("Comp{id}"),
                type_name: "sys::Component".into(),
                kit_id: 0,
                type_id: 5,
                children: vec![],
                slots: vec![VirtualSlot {
                    name: "meta".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(0),
                }],
                links: vec![],
            });
        }
        // Chain: 200→201→202→…→209 (no cycle)
        for id in 200..209u16 {
            assert!(
                tree.add_link(id, 0, id + 1, 0),
                "link {id}->{} should succeed",
                id + 1
            );
        }
        // Adding 209→200 would create a cycle — rejected
        assert!(!tree.add_link(209, 0, 200, 0));
        // Adding 209→100 (not in chain) should be fine
        assert!(tree.add_link(209, 0, 100, 0));
    }

    #[test]
    fn handle_link_cycle_rejected_error() {
        // Verify handle_link returns error for cyclic links
        let mut tree = ComponentTree::from_channels(&sample_channels());
        tree.add_link(100, 0, 101, 0);
        // Try adding 101→100 via handler — should fail with cycle error
        let mut payload = Vec::new();
        payload.push(b'a'); // subcmd = add
        payload.extend_from_slice(&101u16.to_be_bytes()); // fromCompId
        payload.push(0); // fromSlotId
        payload.extend_from_slice(&100u16.to_be_bytes()); // toCompId
        payload.push(0); // toSlotId
        let req = SoxRequest {
            cmd: SoxCmd::Link,
            req_id: 50,
            payload,
        };
        let resp = handle_link(&req, &mut tree);
        assert_eq!(resp.cmd, b'!'); // error response
    }

    // ---- collect_channel_writes tests ----

    /// Helper: create a channel component with the standard slot layout.
    /// Slot 2 = channel ID (Int), Slot 6 = out (Float).
    fn make_channel_comp(
        comp_id: u16,
        parent_id: u16,
        name: &str,
        channel_id: i32,
        out_value: f32,
    ) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id,
            name: name.into(),
            type_name: "EacIo::AnalogInput".into(),
            kit_id: 15, // EacIo kit
            type_id: 0,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(1),
                },
                VirtualSlot {
                    name: "channelName".into(),
                    type_id: 8,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Str(name.into()),
                },
                VirtualSlot {
                    name: "channel".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Int(channel_id),
                },
                VirtualSlot {
                    name: "pointQuery".into(),
                    type_id: 8,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Str(String::new()),
                },
                VirtualSlot {
                    name: "pointQuerySize".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "pointQueryStatus".into(),
                    type_id: 0,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Bool(false),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(out_value),
                },
                VirtualSlot {
                    name: "curStatus".into(),
                    type_id: 8,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Str("ok".into()),
                },
                VirtualSlot {
                    name: "enabled".into(),
                    type_id: 0,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Bool(true),
                },
            ],
            links: Vec::new(),
        }
    }

    #[test]
    fn collect_channel_writes_logic_to_channel() {
        // Setup: Add2 component (comp 200) wired to channel comp (comp 100)
        let mut tree = ComponentTree::new();
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 0.0);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let mut add = make_math_comp(200, 6, "add", 2, 3);
        add.slots[1].value = SlotValue::Float(42.5); // out = 42.5
        tree.add(add);

        // Link: add.out(slot 1) -> channel.out(slot 6)
        tree.add_link(200, 1, CHANNEL_COMP_BASE, 6);

        // Simulate execute_links: propagate add.out to channel.out
        let link_changed = tree.execute_links();
        assert!(link_changed.contains(&CHANNEL_COMP_BASE));

        // Now collect channel writes
        let writes = tree.collect_channel_writes(&link_changed);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, 1113); // channel_id
        assert!((writes[0].1 - 42.5).abs() < 0.001); // value
    }

    #[test]
    fn collect_channel_writes_no_link_no_write() {
        // Channel comp changed but has no incoming link — should NOT produce a write.
        let mut tree = ComponentTree::new();
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 72.5);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let writes = tree.collect_channel_writes(&[CHANNEL_COMP_BASE]);
        assert!(writes.is_empty(), "no incoming link means no write");
    }

    #[test]
    fn collect_channel_writes_link_to_non_out_slot_ignored() {
        // Link targets slot 0 (meta) on a channel comp, not slot 6 (out).
        let mut tree = ComponentTree::new();
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 0.0);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "src", 99.0);
        tree.add(src);

        // Link to slot 0 (meta), not slot 6 (out)
        tree.add_link(200, 1, CHANNEL_COMP_BASE, 0);

        let writes = tree.collect_channel_writes(&[CHANNEL_COMP_BASE]);
        assert!(
            writes.is_empty(),
            "link to non-out slot should not produce channel write"
        );
    }

    #[test]
    fn collect_channel_writes_non_channel_comp_ignored() {
        // Changed comp_id is NOT a channel comp — should be ignored.
        let mut tree = ComponentTree::new();
        tree.channel_comp_end = CHANNEL_COMP_BASE; // no channel comps

        let src = make_source_comp(200, 6, "src", 50.0);
        tree.add(src);

        let writes = tree.collect_channel_writes(&[200]);
        assert!(
            writes.is_empty(),
            "non-channel comp should not produce channel write"
        );
    }

    #[test]
    fn collect_channel_writes_full_dataflow() {
        // End-to-end: ConstFloat(78.0) → Add2 → channel comp
        // Simulates sensor value flowing through logic and back to a channel.
        let mut tree = ComponentTree::new();

        // Channel comp 100: channel 2001, initial out=0.0
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_2001", 2001, 0.0);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        // ConstFloat source: out=78.0
        let src = make_source_comp(200, 6, "const", 78.0);
        tree.add(src);

        // Add2: in1 wired from const, in2=2.0 (manual offset)
        let mut add = make_math_comp(201, 6, "add", 2, 3);
        add.slots[3].value = SlotValue::Float(2.0); // in2 = 2.0
        tree.add(add);

        // Wire: const.out(1) -> add.in1(2)
        tree.add_link(200, 1, 201, 2);
        // Wire: add.out(1) -> channel.out(6)
        tree.add_link(201, 1, CHANNEL_COMP_BASE, 6);

        // Execute dataflow
        let link_changed = tree.execute_links();
        let comp_changed = tree.execute_components();

        // After execute_links: add.in1 = 78.0
        // After execute_components: add.out = 78.0 + 2.0 = 80.0

        // Second round of link propagation to push add.out to channel.out
        let link_changed2 = tree.execute_links();

        let all_changed: Vec<u16> = link_changed
            .iter()
            .chain(comp_changed.iter())
            .chain(link_changed2.iter())
            .copied()
            .collect();

        let writes = tree.collect_channel_writes(&all_changed);
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].0, 2001);
        assert!(
            (writes[0].1 - 80.0).abs() < 0.001,
            "expected 80.0, got {}",
            writes[0].1
        );
    }

    // ---- Sensor bridge (chXXXX naming) tests ----

    #[test]
    fn sensor_bridge_ch1713_matching_channel_updates_out() {
        // A user-added ConstFloat named "ch1713" should auto-bridge from channel 1713.
        let mut tree = ComponentTree::new();

        // Channel comp for channel 1713 with sensor value 78.0
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1713", 1713, 78.0);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        // User-added ConstFloat named "ch1713" — out is slot 1, initially 0.0
        let src = make_source_comp(200, 6, "ch1713", 0.0);
        tree.add(src);
        tree.user_added_ids.insert(200);

        let changed = tree.execute_components();

        // The bridge should have updated slot 1 (out) to 78.0
        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert!((*v - 78.0).abs() < 0.001, "expected 78.0, got {v}"),
            other => panic!("expected Float, got {other:?}"),
        }
        assert!(changed.contains(&200), "comp 200 should be in changed list");
    }

    #[test]
    fn sensor_bridge_ch9999_no_matching_channel_stays_zero() {
        // "ch9999" has no matching channel comp — out should stay 0.0.
        let mut tree = ComponentTree::new();

        // Only channel 1113 exists
        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 72.5);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "ch9999", 0.0);
        tree.add(src);
        tree.user_added_ids.insert(200);

        let changed = tree.execute_components();

        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => {
                assert!((*v - 0.0).abs() < 0.001, "out should stay 0.0, got {v}")
            }
            other => panic!("expected Float, got {other:?}"),
        }
        assert!(
            !changed.contains(&200),
            "no change expected for unmatched channel"
        );
    }

    #[test]
    fn sensor_bridge_cheese_not_a_channel_number() {
        // "cheese" starts with "ch" but the remainder is not a number — no bridge.
        let mut tree = ComponentTree::new();

        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 72.5);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "cheese", 0.0);
        tree.add(src);
        tree.user_added_ids.insert(200);

        let changed = tree.execute_components();

        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => {
                assert!((*v - 0.0).abs() < 0.001, "out should stay 0.0, got {v}")
            }
            other => panic!("expected Float, got {other:?}"),
        }
        assert!(
            !changed.contains(&200),
            "cheese should not trigger sensor bridge"
        );
    }

    #[test]
    fn sensor_bridge_ch0_invalid_channel_no_bridge() {
        // "ch0" parses to channel 0 which is invalid (ch_id > 0 required) — no bridge.
        let mut tree = ComponentTree::new();

        let ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 72.5);
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "ch0", 0.0);
        tree.add(src);
        tree.user_added_ids.insert(200);

        let changed = tree.execute_components();

        let comp = tree.get(200).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert!(
                (*v - 0.0).abs() < 0.001,
                "out should stay 0.0 for ch0, got {v}"
            ),
            other => panic!("expected Float, got {other:?}"),
        }
        assert!(
            !changed.contains(&200),
            "ch0 should not trigger sensor bridge"
        );
    }

    #[test]
    fn output_channel_bridge_does_not_overwrite_user_value() {
        // An output channel (direction="out") should NOT have its ConstFloat
        // overwritten by the sensor bridge. Instead, the ConstFloat value should
        // flow TO the channel component.
        let channels = vec![
            ChannelInfo {
                id: 360,
                label: "Digital Output 6".into(),
                channel_type: "digital".into(),
                direction: "out".into(),
                enabled: true,
                status: "ok".into(),
                cur: 0.0,
                raw: 0.0,
            },
            ChannelInfo {
                id: 1113,
                label: "AI1 10K Therm".into(),
                channel_type: "analog".into(),
                direction: "AI".into(),
                enabled: true,
                status: "ok".into(),
                cur: 72.5,
                raw: 2048.0,
            },
        ];
        let mut tree = ComponentTree::from_channels(&channels);

        // Verify output_channel_ids was populated
        assert!(
            tree.output_channel_ids.contains(&360),
            "ch360 should be in output_channel_ids"
        );
        assert!(
            !tree.output_channel_ids.contains(&1113),
            "ch1113 should NOT be in output_channel_ids"
        );

        // Add a user ConstFloat named "ch360" with value 1.0 (user wants output ON)
        let cf_id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: cf_id,
            parent_id: 6,
            name: "ch360".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 1,
            type_id: 100,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 4,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(1),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(1.0),
                },
            ],
            links: Vec::new(),
        });
        tree.user_added_ids.insert(cf_id);

        // Execute — the output bridge should write ConstFloat value (1.0) TO the channel,
        // NOT overwrite the ConstFloat with the channel's current value (0.0).
        tree.execute_components();

        // ConstFloat "ch360" should still be 1.0
        let comp = tree.get(cf_id).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert!(
                (*v - 1.0).abs() < 0.001,
                "output channel ConstFloat should keep user value 1.0, got {v}"
            ),
            other => panic!("expected Float, got {other:?}"),
        }

        // Run again to confirm stability across multiple ticks
        tree.execute_components();
        let comp = tree.get(cf_id).unwrap();
        match &comp.slots[1].value {
            SlotValue::Float(v) => assert!(
                (*v - 1.0).abs() < 0.001,
                "output channel ConstFloat should still be 1.0 after second tick, got {v}"
            ),
            other => panic!("expected Float, got {other:?}"),
        }
    }

    // ---- Sensor bridge and channel status (R-64) ----

    /// One channel (1713) and a user ConstFloat "ch1713" that holds 70.0.
    fn bridged_tree(channel_value: f32, status: &str) -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.add(make_channel_comp(
            CHANNEL_COMP_BASE,
            5,
            "ch_1713",
            1713,
            channel_value,
        ));
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;
        set_channel(&mut tree, channel_value, status);
        tree.add(make_source_comp(200, 6, "ch1713", 70.0));
        tree.user_added_ids.insert(200);
        tree
    }

    fn set_channel(tree: &mut ComponentTree, value: f32, status: &str) {
        let ch = tree.components.get_mut(&CHANNEL_COMP_BASE).unwrap();
        ch.slots[6].value = SlotValue::Float(value);
        ch.slots[7].value = SlotValue::Str(status.into());
    }

    fn bridged_out(tree: &ComponentTree, comp_id: u16, slot: usize) -> f32 {
        match &tree.get(comp_id).unwrap().slots[slot].value {
            SlotValue::Float(v) => *v,
            other => panic!("expected Float, got {other:?}"),
        }
    }

    #[test]
    fn a_bridge_copies_the_value_of_an_ok_channel() {
        for status in ["ok", "Ok", "OK"] {
            let mut tree = bridged_tree(78.0, status);
            let changed = tree.execute_components();
            assert_eq!(bridged_out(&tree, 200, 1), 78.0, "status {status}");
            assert!(changed.contains(&200));
            assert!(tree.held_bridges.is_empty());
        }
    }

    #[test]
    fn a_bridge_does_not_copy_from_a_channel_that_is_not_ok() {
        // A broken channel carries 0.0; that is not a measurement.
        for status in [
            "Down",
            "Fault",
            "Disabled",
            "Stale",
            "Unknown",
            "",
            "something",
        ] {
            let mut tree = bridged_tree(0.0, status);
            let changed = tree.execute_components();
            assert_eq!(
                bridged_out(&tree, 200, 1),
                70.0,
                "status {status:?}: the component keeps its value"
            );
            assert!(!changed.contains(&200), "status {status:?}");
            assert!(
                tree.held_bridges.contains(&(200, 1713)),
                "status {status:?}"
            );
        }
    }

    #[test]
    fn a_bridge_does_not_copy_a_non_finite_value() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut tree = bridged_tree(bad, "ok");
            let changed = tree.execute_components();
            assert_eq!(bridged_out(&tree, 200, 1), 70.0);
            assert!(!changed.contains(&200));
        }
    }

    #[test]
    fn a_held_bridge_copies_again_when_the_channel_recovers() {
        let mut tree = bridged_tree(78.0, "ok");
        tree.execute_components();
        assert_eq!(bridged_out(&tree, 200, 1), 78.0);

        // The sensor drops: the last good value stays.
        set_channel(&mut tree, 0.0, "Down");
        tree.execute_components();
        tree.execute_components();
        assert_eq!(bridged_out(&tree, 200, 1), 78.0);
        assert!(tree.held_bridges.contains(&(200, 1713)));

        set_channel(&mut tree, 81.5, "ok");
        let changed = tree.execute_components();
        assert_eq!(bridged_out(&tree, 200, 1), 81.5);
        assert!(changed.contains(&200));
        assert!(tree.held_bridges.is_empty());
    }

    #[test]
    fn a_channel_read_component_follows_the_same_rule() {
        let mut tree = bridged_tree(78.0, "ok");
        tree.add(VirtualComponent {
            comp_id: 201,
            parent_id: 6,
            name: "reader".into(),
            type_name: "EacIo::ChannelRead".into(),
            kit_id: 1,
            type_id: 100,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(1),
                },
                VirtualSlot {
                    name: "channelId".into(),
                    type_id: 1,
                    flags: SLOT_FLAG_CONFIG,
                    value: SlotValue::Int(1713),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: SLOT_FLAG_RUNTIME,
                    value: SlotValue::Float(0.0),
                },
            ],
            links: Vec::new(),
        });

        tree.execute_components();
        assert_eq!(bridged_out(&tree, 201, 2), 78.0);

        set_channel(&mut tree, 0.0, "Fault");
        tree.execute_components();
        assert_eq!(bridged_out(&tree, 201, 2), 78.0);
        assert!(tree.held_bridges.contains(&(201, 1713)));
    }

    #[test]
    fn a_bridge_to_a_virtual_channel_reads_and_is_guarded() {
        // A virtual channel has no direction: the bridge reads it.
        let channels = vec![ChannelInfo {
            id: 7500,
            label: "Cooling Setpoint".into(),
            channel_type: "VirtualAnalog".into(),
            direction: "None".into(),
            enabled: true,
            status: "Ok".into(),
            cur: 72.0,
            raw: 72.0,
        }];
        let mut tree = ComponentTree::from_channels(&channels);
        let id = tree.next_comp_id();
        tree.add(make_source_comp(id, 6, "ch7500", 0.0));
        tree.user_added_ids.insert(id);

        tree.update_from_channels(&channels);
        tree.execute_components();
        assert_eq!(bridged_out(&tree, id, 1), 72.0);

        // Released: the engine reports Unknown and 0.0 (R-50).
        let released = vec![ChannelInfo {
            status: "Unknown".into(),
            cur: 0.0,
            raw: 0.0,
            ..channels[0].clone()
        }];
        tree.update_from_channels(&released);
        let changed = tree.execute_components();
        assert_eq!(bridged_out(&tree, id, 1), 72.0);
        assert!(!changed.contains(&id));
        assert!(
            tree.collect_channel_writes(&changed).is_empty(),
            "a read bridge writes nothing"
        );
    }

    #[test]
    fn a_bridge_to_a_channel_that_does_not_exist_is_held() {
        let mut tree = bridged_tree(78.0, "ok");
        tree.add(make_source_comp(202, 6, "ch9999", 5.0));
        tree.user_added_ids.insert(202);

        let changed = tree.execute_components();
        assert_eq!(bridged_out(&tree, 202, 1), 5.0);
        assert!(!changed.contains(&202));
        assert!(tree.held_bridges.contains(&(202, 9999)));
        // The bridge beside it is not affected.
        assert_eq!(bridged_out(&tree, 200, 1), 78.0);
    }

    #[test]
    fn a_held_bridge_renamed_to_another_channel_is_tracked_under_the_new_one() {
        let mut tree = bridged_tree(0.0, "Down");
        tree.execute_components();
        assert!(tree.held_bridges.contains(&(200, 1713)));

        tree.components.get_mut(&200).unwrap().name = "ch1714".into();
        tree.execute_components();
        assert!(!tree.held_bridges.contains(&(200, 1713)));
        assert!(tree.held_bridges.contains(&(200, 1714)));
    }

    #[test]
    fn a_removed_bridge_is_no_longer_held() {
        let mut tree = bridged_tree(0.0, "Down");
        tree.execute_components();
        assert!(tree.held_bridges.contains(&(200, 1713)));

        tree.components.get_mut(&200).unwrap().name = "plain".into();
        tree.execute_components();
        assert!(tree.held_bridges.is_empty());
    }

    // ---- Links from a channel component and channel status (R-64) ----

    /// Channel 1713 wired straight to a logic input: ch.out (6) -> 201.in1 (2),
    /// which holds 70.0.
    fn linked_tree(channel_value: f32, status: &str) -> ComponentTree {
        let mut tree = ComponentTree::new();
        tree.add(make_channel_comp(
            CHANNEL_COMP_BASE,
            5,
            "ch_1713",
            1713,
            channel_value,
        ));
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;
        set_channel(&mut tree, channel_value, status);
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        tree.components.get_mut(&201).unwrap().slots[2].value = SlotValue::Float(70.0);
        assert!(tree.add_link(CHANNEL_COMP_BASE, 6, 201, 2));
        tree
    }

    #[test]
    fn a_link_from_an_ok_channel_carries_its_value() {
        let mut tree = linked_tree(78.0, "Ok");
        let changed = tree.execute_links();
        assert_eq!(bridged_out(&tree, 201, 2), 78.0);
        assert!(changed.contains(&201));
        assert!(tree.held_links.is_empty());
    }

    #[test]
    fn a_link_from_a_channel_that_is_not_ok_carries_nothing() {
        for status in [
            "Down",
            "Fault",
            "Disabled",
            "Stale",
            "Unknown",
            "",
            "something",
        ] {
            let mut tree = linked_tree(0.0, status);
            let changed = tree.execute_links();
            assert_eq!(bridged_out(&tree, 201, 2), 70.0, "status {status:?}");
            assert!(!changed.contains(&201), "status {status:?}");
            assert!(tree.held_links.contains(&(CHANNEL_COMP_BASE, 201, 2)));
        }
    }

    #[test]
    fn a_link_from_a_channel_does_not_carry_a_non_finite_value() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut tree = linked_tree(bad, "ok");
            let changed = tree.execute_links();
            assert_eq!(bridged_out(&tree, 201, 2), 70.0);
            assert!(!changed.contains(&201));
        }
    }

    #[test]
    fn a_held_link_carries_again_when_the_channel_recovers() {
        let mut tree = linked_tree(78.0, "ok");
        tree.execute_links();
        set_channel(&mut tree, 0.0, "Down");
        tree.execute_links();
        tree.execute_links();
        assert_eq!(bridged_out(&tree, 201, 2), 78.0);
        assert!(tree.held_links.contains(&(CHANNEL_COMP_BASE, 201, 2)));

        set_channel(&mut tree, 81.5, "ok");
        let changed = tree.execute_links();
        assert_eq!(bridged_out(&tree, 201, 2), 81.5);
        assert!(changed.contains(&201));
        assert!(tree.held_links.is_empty());
    }

    #[test]
    fn a_link_from_the_status_slot_of_a_broken_channel_still_carries() {
        // Only `out` is a measurement; the status itself is always valid.
        let mut tree = linked_tree(0.0, "Down");
        // The sink is a text slot: a link copies a value only into a slot
        // of its own type (S-127).
        tree.add(typed_comp(
            202,
            SoxValueType::Buf,
            SlotValue::Str(String::new()),
        ));
        assert!(tree.add_link(CHANNEL_COMP_BASE, 7, 202, 1));
        tree.execute_links();
        assert_eq!(
            tree.get(202).unwrap().slots[1].value,
            SlotValue::Str("Down".into())
        );
    }

    // ---- A link copies a value only into a slot of its type (S-127) ----

    /// A component with one slot (index 1) of the given type and value.
    fn typed_comp(comp_id: u16, slot_type: SoxValueType, value: SlotValue) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id: NO_PARENT,
            name: format!("c{comp_id}"),
            type_name: "test::Typed".into(),
            kit_id: 2,
            type_id: 255,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "v".into(),
                    type_id: slot_type as u8,
                    flags: 0,
                    value,
                },
            ],
            links: Vec::new(),
        }
    }

    /// Link 300.v to 301.v, run the links once, and give 301.v back.
    fn carried(source: (SoxValueType, SlotValue), target: (SoxValueType, SlotValue)) -> SlotValue {
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, source.0, source.1));
        tree.add(typed_comp(301, target.0, target.1));
        assert!(tree.add_link(300, 1, 301, 1));
        tree.execute_links();
        tree.get(301).unwrap().slots[1].value.clone()
    }

    #[test]
    fn a_link_does_not_copy_a_value_of_another_type() {
        use SoxValueType as T;
        // (source, target as it is, what the target holds afterwards)
        let cases = [
            (
                (T::Bool, SlotValue::Bool(true)),
                (T::Float, SlotValue::Float(1.5)),
            ),
            (
                (T::Float, SlotValue::Float(2.5)),
                (T::Bool, SlotValue::Bool(false)),
            ),
            (
                (T::Int, SlotValue::Int(7)),
                (T::Float, SlotValue::Float(1.5)),
            ),
            (
                (T::Float, SlotValue::Float(2.5)),
                (T::Int, SlotValue::Int(3)),
            ),
            (
                (T::Float, SlotValue::Float(2.5)),
                (T::Double, SlotValue::Double(4.0)),
            ),
            ((T::Int, SlotValue::Int(7)), (T::Long, SlotValue::Long(9))),
            (
                (T::Buf, SlotValue::Str("x".into())),
                (T::Float, SlotValue::Float(1.5)),
            ),
            (
                (T::Float, SlotValue::Float(2.5)),
                (T::Buf, SlotValue::Str("kept".into())),
            ),
        ];
        for (source, target) in cases {
            let kept = target.1.clone();
            let what = format!("{:?} -> {:?}", source, target);
            assert_eq!(carried(source, target), kept, "{what}");
        }
    }

    #[test]
    fn a_link_copies_a_value_of_the_slot_s_own_type() {
        use SoxValueType as T;
        let cases = [
            (
                (T::Bool, SlotValue::Bool(true)),
                (T::Bool, SlotValue::Bool(false)),
            ),
            ((T::Int, SlotValue::Int(-7)), (T::Int, SlotValue::Int(0))),
            (
                (T::Long, SlotValue::Long(1 << 40)),
                (T::Long, SlotValue::Long(0)),
            ),
            (
                (T::Float, SlotValue::Float(2.5)),
                (T::Float, SlotValue::Float(0.0)),
            ),
            (
                (T::Double, SlotValue::Double(2.5)),
                (T::Double, SlotValue::Double(0.0)),
            ),
            (
                (T::Buf, SlotValue::Str("x".into())),
                (T::Buf, SlotValue::Str(String::new())),
            ),
            (
                (T::Buf, SlotValue::Buf(vec![1, 2])),
                (T::Buf, SlotValue::Buf(Vec::new())),
            ),
            // A null bool goes into a bool slot.
            ((T::Bool, SlotValue::Null), (T::Bool, SlotValue::Bool(true))),
            (
                (T::Float, SlotValue::Null),
                (T::Bool, SlotValue::Bool(true)),
            ),
        ];
        for (source, target) in cases {
            let sent = source.1.clone();
            let what = format!("{:?} -> {:?}", source, target);
            assert_eq!(carried(source, target), sent, "{what}");
        }
    }

    #[test]
    fn a_link_into_a_byte_or_short_slot_carries_only_a_value_in_its_range() {
        use SoxValueType as T;
        let byte = |v: i32| carried((T::Int, SlotValue::Int(v)), (T::Byte, SlotValue::Int(1)));
        assert_eq!(byte(0), SlotValue::Int(0));
        assert_eq!(byte(255), SlotValue::Int(255));
        assert_eq!(byte(256), SlotValue::Int(1), "kept");
        assert_eq!(byte(-1), SlotValue::Int(1), "kept");

        let short = |v: i32| carried((T::Int, SlotValue::Int(v)), (T::Short, SlotValue::Int(1)));
        assert_eq!(short(65_535), SlotValue::Int(65_535));
        assert_eq!(short(65_536), SlotValue::Int(1), "kept");
        assert_eq!(short(-1), SlotValue::Int(1), "kept");

        // What the client reads is what the slot holds.
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, T::Int, SlotValue::Int(300)));
        tree.add(typed_comp(301, T::Byte, SlotValue::Int(9)));
        assert!(tree.add_link(300, 1, 301, 1));
        tree.execute_links();
        let slot = &tree.get(301).unwrap().slots[1];
        let mut raw = Vec::new();
        encode_slot_raw(&mut raw, slot);
        assert_eq!(raw, vec![9]);
    }

    #[test]
    fn a_link_that_does_not_fit_is_recorded_once_and_forgotten_when_it_fits_or_goes() {
        use SoxValueType as T;
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, T::Int, SlotValue::Int(300)));
        tree.add(typed_comp(301, T::Byte, SlotValue::Int(9)));
        assert!(tree.add_link(300, 1, 301, 1));

        let changed = tree.execute_links();
        assert!(!changed.contains(&301), "nothing changed on the target");
        assert_eq!(tree.mismatched_links.len(), 1);
        assert!(tree.mismatched_links.contains(&(300, 1, 301, 1)));
        tree.execute_links();
        assert_eq!(tree.mismatched_links.len(), 1, "still the same one");

        // The source comes into range: the link carries, the record goes.
        tree.get_mut(300).unwrap().slots[1].value = SlotValue::Int(200);
        let changed = tree.execute_links();
        assert!(changed.contains(&301));
        assert_eq!(tree.get(301).unwrap().slots[1].value, SlotValue::Int(200));
        assert!(tree.mismatched_links.is_empty());

        // Out of range again, then the source goes: nothing is kept.
        tree.get_mut(300).unwrap().slots[1].value = SlotValue::Int(999);
        tree.execute_links();
        assert_eq!(tree.mismatched_links.len(), 1);
        assert_eq!(tree.get(301).unwrap().slots[1].value, SlotValue::Int(200));
        tree.remove(300);
        tree.execute_links();
        assert!(tree.mismatched_links.is_empty());
    }

    #[test]
    fn a_link_whose_value_moves_in_and_out_of_range_is_warned_about_once() {
        use SoxValueType as T;
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, T::Int, SlotValue::Int(300)));
        tree.add(typed_comp(301, T::Byte, SlotValue::Int(9)));
        assert!(tree.add_link(300, 1, 301, 1));
        let key = (300, 1, 301, 1);

        for value in [300, 200, 300, 200, 300] {
            tree.get_mut(300).unwrap().slots[1].value = SlotValue::Int(value);
            tree.execute_links();
            // Warned at the first pass; the record stays while the link
            // does, so no later pass warns again.
            assert!(tree.mismatch_warned.contains(&key), "at {value}");
            assert_eq!(
                tree.mismatched_links.contains(&key),
                value == 300,
                "at {value}"
            );
        }

        // The link goes: both records go, and a new link is warned about.
        assert!(tree.remove_link(300, 1, 301, 1));
        tree.execute_links();
        assert!(tree.mismatch_warned.is_empty());
        assert!(tree.mismatched_links.is_empty());
    }

    #[test]
    fn the_records_of_a_link_that_does_not_fit_go_with_its_target() {
        use SoxValueType as T;
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, T::Bool, SlotValue::Bool(true)));
        tree.add(typed_comp(301, T::Byte, SlotValue::Int(9)));
        assert!(tree.add_link(300, 1, 301, 1));
        tree.execute_links();
        assert_eq!(tree.get(301).unwrap().slots[1].value, SlotValue::Int(9));
        assert_eq!(tree.mismatched_links.len(), 1);
        tree.remove(301);
        tree.execute_links();
        assert!(tree.mismatched_links.is_empty());
        assert!(tree.mismatch_warned.is_empty());
    }

    #[test]
    fn a_channel_link_that_does_not_fit_leaves_its_target_unfed() {
        // The channel reads 72.5 and is ok; its `out` is a float.
        let mut tree = linked_tree(72.5, "ok");
        tree.add(typed_comp(300, SoxValueType::Int, SlotValue::Int(5)));
        assert!(tree.add_link(CHANNEL_COMP_BASE, 6, 300, 1));
        tree.execute_links();
        tree.execute_links();

        // Nothing was copied, and the link never counts as having fed.
        assert_eq!(tree.get(300).unwrap().slots[1].value, SlotValue::Int(5));
        assert!(tree
            .mismatched_links
            .contains(&(CHANNEL_COMP_BASE, 6, 300, 1)));
        assert!(!tree.fed_links.contains(&(CHANNEL_COMP_BASE, 300, 1)));
        assert!(tree.held_links.is_empty(), "not a held channel link either");
        assert!(
            tree.unfed_now.contains(&300),
            "it rests on an input that never read"
        );
        // The fitting link beside it is not affected.
        assert_eq!(
            tree.get(201).unwrap().slots[2].value,
            SlotValue::Float(72.5)
        );
        assert!(!tree.unfed_now.contains(&201));
    }

    #[test]
    fn a_null_is_carried_as_the_null_of_its_own_type_only() {
        use SoxValueType as T;
        // A null float is NaN and goes as a float.
        let got = carried(
            (T::Float, SlotValue::Float(f32::NAN)),
            (T::Float, SlotValue::Float(1.0)),
        );
        assert!(matches!(got, SlotValue::Float(v) if v.is_nan()));
        // A null bool does not go into a slot of a type with no null, nor
        // into a float.
        for (target_type, kept) in [
            (T::Int, SlotValue::Int(7)),
            (T::Byte, SlotValue::Int(7)),
            (T::Long, SlotValue::Long(7)),
            (T::Float, SlotValue::Float(7.0)),
            (T::Buf, SlotValue::Str("x".into())),
        ] {
            let got = carried((T::Bool, SlotValue::Null), (target_type, kept.clone()));
            assert_eq!(got, kept, "{target_type:?}");
        }
    }

    #[test]
    fn the_null_of_a_type_is_what_sedona_has() {
        use SoxValueType as T;
        assert!(matches!(null_for_type(T::Float as u8), Some(SlotValue::Float(v)) if v.is_nan()));
        assert!(matches!(null_for_type(T::Double as u8), Some(SlotValue::Double(v)) if v.is_nan()));
        assert_eq!(null_for_type(T::Bool as u8), Some(SlotValue::Null));
        for none in [T::Byte, T::Short, T::Int, T::Long, T::Buf] {
            assert_eq!(null_for_type(none as u8), None, "{none:?}");
        }
        assert_eq!(null_for_type(200), None);
    }

    #[test]
    fn a_slot_holding_null_takes_the_width_of_its_type_on_the_wire() {
        use SoxValueType as T;
        let cases: [(T, Vec<u8>); 9] = [
            (T::Bool, vec![2]),
            (T::Byte, vec![0]),
            (T::Short, vec![0, 0]),
            (T::Int, vec![0; 4]),
            (T::Long, vec![0; 8]),
            (T::Float, vec![0x7f, 0xc0, 0, 0]),
            (T::Double, vec![0x7f, 0xf8, 0, 0, 0, 0, 0, 0]),
            (T::Buf, vec![0, 0]),
            (T::Void, vec![]),
        ];
        for (slot_type, bytes) in cases {
            let slot = VirtualSlot {
                name: "v".into(),
                type_id: slot_type as u8,
                flags: 0,
                value: SlotValue::Null,
            };
            let mut raw = Vec::new();
            encode_slot_raw(&mut raw, &slot);
            assert_eq!(raw, bytes, "raw {slot_type:?}");
            let mut resp = SoxResponse::success(SoxCmd::ReadProp, 1);
            let before = resp.payload.len();
            encode_slot(&mut resp, &slot);
            assert_eq!(
                &resp.payload[before..],
                &bytes[..],
                "response {slot_type:?}"
            );
        }
        // A slot that holds a value is written as before.
        let slot = VirtualSlot {
            name: "v".into(),
            type_id: T::Float as u8,
            flags: 0,
            value: SlotValue::Float(1.5),
        };
        let mut raw = Vec::new();
        encode_slot_raw(&mut raw, &slot);
        assert_eq!(raw, 1.5f32.to_be_bytes());
    }

    #[test]
    fn a_bool_of_2_from_the_wire_is_the_null_bool() {
        let decode = |bytes: &[u8]| {
            let mut reader = SoxReader::new(bytes);
            decode_slot_value(&mut reader, SoxValueType::Bool as u8)
        };
        assert_eq!(decode(&[0]), Some(SlotValue::Bool(false)));
        assert_eq!(decode(&[1]), Some(SlotValue::Bool(true)));
        assert_eq!(decode(&[2]), Some(SlotValue::Null));
        assert_eq!(decode(&[3]), Some(SlotValue::Bool(true)));
        assert_eq!(decode(&[]), None);
    }

    #[test]
    fn a_saved_file_with_null_in_a_float_slot_loads_as_the_null_float() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str.clone());
        let float_id = tree.next_comp_id();
        let mut comp = typed_comp(float_id, SoxValueType::Float, SlotValue::Null);
        comp.parent_id = 6;
        tree.add(comp);
        tree.mark_user_added(float_id);
        let bool_id = tree.next_comp_id();
        let mut comp = typed_comp(bool_id, SoxValueType::Bool, SlotValue::Null);
        comp.parent_id = 6;
        tree.add(comp);
        tree.mark_user_added(bool_id);
        tree.save_user_components().expect("save");

        let mut again = ComponentTree::from_channels(&[]);
        again.set_persist_path(persist_str);
        assert_eq!(again.load_user_components(), Ok(2));
        assert!(matches!(
            again.get(float_id).unwrap().slots[1].value,
            SlotValue::Float(v) if v.is_nan()
        ));
        assert_eq!(again.get(bool_id).unwrap().slots[1].value, SlotValue::Null);
    }

    #[test]
    fn a_slot_that_keeps_holding_the_null_float_does_not_count_as_changed() {
        // A constant set to null feeds an adder: both stay NaN.
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(
            300,
            SoxValueType::Float,
            SlotValue::Float(f32::NAN),
        ));
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        assert!(tree.add_link(300, 1, 201, 2));

        // The first passes carry the NaN in and compute the NaN out.
        tree.execute_links();
        tree.execute_components();
        let held = |tree: &ComponentTree, slot: usize| matches!(tree.get(201).unwrap().slots[slot].value, SlotValue::Float(v) if v.is_nan());
        assert!(held(&tree, 2), "the input took the null");
        assert!(held(&tree, 1), "the sum of a null is a null, not 0");

        // After that nothing changes, pass after pass.
        for pass in 0..3 {
            assert_eq!(
                tree.execute_links(),
                Vec::<u16>::new(),
                "links, pass {pass}"
            );
            assert_eq!(
                tree.execute_components(),
                Vec::<u16>::new(),
                "logic, pass {pass}"
            );
        }
    }

    #[test]
    fn a_saved_file_that_cannot_be_read_is_kept_beside_itself() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();
        let kept = dir.path().join("sox_components.json.unreadable");
        std::fs::write(&persist_path, "{ not json").unwrap();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_str.clone());
        assert!(tree.load_user_components().is_err());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{ not json");

        // A later save replaces the file; the copy stays.
        assert!(!tree.saves_off());
        tree.save_user_components().expect("save");
        assert_ne!(
            std::fs::read_to_string(&persist_path).unwrap(),
            "{ not json"
        );
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{ not json");

        // A second unreadable file does not replace the first copy. It
        // cannot be kept, so it is not written over either (R-86).
        std::fs::write(&persist_path, "[ other").unwrap();
        let mut again = ComponentTree::from_channels(&[]);
        again.set_persist_path(persist_str);
        assert!(again.load_user_components().is_err());
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "{ not json");
        assert!(again.saves_off());
        assert_eq!(again.save_user_components(), Err(SAVES_OFF.to_string()));
        assert_eq!(again.save_snapshot().write(), Err(SAVES_OFF.to_string()));
        assert_eq!(std::fs::read_to_string(&persist_path).unwrap(), "[ other");
        assert!(!dir.path().join("sox_components.json.tmp").exists());
    }

    #[test]
    fn a_saved_file_whose_bytes_cannot_be_read_is_moved_aside() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let kept = dir.path().join("sox_components.json.unreadable");
        // Not UTF-8: reading it as text fails before anything is parsed.
        let bytes = [b'{', 0xff, 0xfe, b'}'];
        std::fs::write(&persist_path, bytes).unwrap();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_path.to_str().unwrap().to_string());
        let loaded = tree.load_user_components();
        assert!(
            loaded.as_ref().is_err_and(|e| e.contains("read error")),
            "{loaded:?}"
        );
        assert_eq!(std::fs::read(&kept).unwrap(), bytes);
        assert!(!persist_path.exists(), "moved, not copied");

        // The file is safe: saving goes on, into a new file.
        assert!(!tree.saves_off());
        tree.save_user_components().expect("save");
        assert!(persist_path.exists());
        assert_eq!(std::fs::read(&kept).unwrap(), bytes);
    }

    #[test]
    fn a_directory_in_the_place_of_the_saved_file_is_not_a_fresh_start() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let kept = dir.path().join("sox_components.json.unreadable");
        std::fs::create_dir(&persist_path).unwrap();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_path.to_str().unwrap().to_string());
        assert!(tree.load_user_components().is_err());
        assert!(kept.is_dir(), "kept under the other name");
        assert!(!tree.saves_off());
    }

    #[test]
    fn unreadable_bytes_with_an_earlier_kept_file_turn_the_saves_off() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let kept = dir.path().join("sox_components.json.unreadable");
        let bytes = [0xff, 0xfe];
        std::fs::write(&persist_path, bytes).unwrap();
        std::fs::write(&kept, "earlier").unwrap();

        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_path.to_str().unwrap().to_string());
        assert!(tree.load_user_components().is_err());
        // Neither file is touched, and nothing is written from here on.
        assert_eq!(std::fs::read_to_string(&kept).unwrap(), "earlier");
        assert_eq!(std::fs::read(&persist_path).unwrap(), bytes);
        assert!(tree.saves_off());
        tree.mark_dirty();
        assert_eq!(tree.save_user_components(), Err(SAVES_OFF.to_string()));
        assert_eq!(std::fs::read(&persist_path).unwrap(), bytes);
    }

    #[test]
    fn no_saved_file_is_a_fresh_start_with_saving_on() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(persist_path.to_str().unwrap().to_string());
        assert_eq!(tree.load_user_components(), Ok(0));
        assert!(!tree.saves_off());
        assert!(!dir.path().join("sox_components.json.unreadable").exists());
        tree.save_user_components().expect("save");
        assert!(persist_path.exists());
    }

    #[test]
    fn a_saved_double_that_is_not_a_number_loads_again() {
        let json = serde_json::to_string(&SlotValue::Double(f64::NAN)).unwrap();
        assert!(matches!(
            serde_json::from_str::<SlotValue>(&json),
            Ok(SlotValue::Double(v)) if v.is_nan()
        ));
        // An infinity is written the same way and comes back as NaN.
        let json = serde_json::to_string(&SlotValue::Float(f32::INFINITY)).unwrap();
        assert!(matches!(
            serde_json::from_str::<SlotValue>(&json),
            Ok(SlotValue::Float(v)) if v.is_nan()
        ));
        // Numbers are read as before.
        assert_eq!(
            serde_json::from_str::<SlotValue>(r#"{"Float":2.5}"#).unwrap(),
            SlotValue::Float(2.5)
        );
        assert_eq!(
            serde_json::from_str::<SlotValue>(r#"{"Double":-1}"#).unwrap(),
            SlotValue::Double(-1.0)
        );
    }

    #[test]
    fn a_link_into_a_void_slot_is_not_checked() {
        let carried_value = carried(
            (SoxValueType::Float, SlotValue::Float(2.5)),
            (SoxValueType::Void, SlotValue::Null),
        );
        assert_eq!(carried_value, SlotValue::Float(2.5));
    }

    #[test]
    fn a_link_into_a_slot_of_no_known_type_is_not_checked() {
        let mut tree = ComponentTree::new();
        tree.add(typed_comp(300, SoxValueType::Bool, SlotValue::Bool(true)));
        let mut odd = typed_comp(301, SoxValueType::Float, SlotValue::Float(0.0));
        odd.slots[1].type_id = 200;
        tree.add(odd);
        assert!(tree.add_link(300, 1, 301, 1));
        tree.execute_links();
        assert_eq!(tree.get(301).unwrap().slots[1].value, SlotValue::Bool(true));
        assert!(tree.mismatched_links.is_empty());
    }

    #[test]
    fn a_removed_link_is_no_longer_held() {
        let mut tree = linked_tree(0.0, "Down");
        tree.execute_links();
        assert!(!tree.held_links.is_empty());
        tree.remove(201);
        tree.execute_links();
        assert!(tree.held_links.is_empty());
    }

    // ---- Channel refresh stalled: components read Stale (R-65) ----

    /// The tree of `sample_channels`, with channel 1713 feeding three
    /// things: a logic input (201.in1, holding 70.0), a bridge component
    /// "ch1713" (200, holding 70.0) and the `out` of channel 2100.
    fn fed_tree() -> (ComponentTree, u16, u16) {
        let mut tree = ComponentTree::from_channels(&sample_channels());
        let src = tree.channel_comps()[&1713];
        let dst = tree.channel_comps()[&2100];
        tree.add(make_source_comp(200, NO_PARENT, "ch1713", 70.0));
        tree.user_added_ids.insert(200);
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        tree.components.get_mut(&201).unwrap().slots[2].value = SlotValue::Float(70.0);
        assert!(tree.add_link(src, 6, 201, 2));
        assert!(tree.add_link(src, 6, dst, 6));
        (tree, src, dst)
    }

    fn status_of(tree: &ComponentTree, comp_id: u16) -> SlotValue {
        tree.get(comp_id).unwrap().slots[7].value.clone()
    }

    #[test]
    fn a_fed_tree_carries_and_writes_while_the_channel_is_ok() {
        // What the stale mark below takes away.
        let (mut tree, _, _) = fed_tree();
        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        assert_eq!(bridged_out(&tree, 201, 2), 78.0);
        assert_eq!(bridged_out(&tree, 200, 1), 78.0);
        assert_eq!(tree.collect_channel_writes(&changed), vec![(2100, 78.0)]);
    }

    #[test]
    fn stale_channels_feed_no_logic_and_no_write() {
        let (mut tree, src, dst) = fed_tree();
        let marked = tree.mark_channels_stale();
        assert_eq!(marked.len(), 3);
        assert_eq!(status_of(&tree, src), SlotValue::Str("Stale".into()));
        // The value stays for display.
        assert_eq!(bridged_out(&tree, src, 6), 78.0);

        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        assert_eq!(bridged_out(&tree, 201, 2), 70.0, "the link holds");
        assert_eq!(bridged_out(&tree, 200, 1), 70.0, "the bridge holds");
        assert_eq!(
            bridged_out(&tree, dst, 6),
            1.0,
            "the output keeps its value"
        );
        assert!(tree.collect_channel_writes(&changed).is_empty());
        assert!(tree.held_links.contains(&(src, 201, 2)));
        assert!(tree.held_bridges.contains(&(200, 1713)));
    }

    #[test]
    fn a_status_slot_written_to_ok_during_a_stall_does_not_end_the_hold() {
        // A client can write to the status slot; only the engine's answer
        // makes a channel usable again.
        let (mut tree, src, _) = fed_tree();
        tree.mark_channels_stale();
        tree.components.get_mut(&src).unwrap().slots[7].value = SlotValue::Str("ok".into());

        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        assert_eq!(bridged_out(&tree, 201, 2), 70.0);
        assert_eq!(bridged_out(&tree, 200, 1), 70.0);
        assert!(tree.collect_channel_writes(&changed).is_empty());

        // Marking again puts the status back, and reports it for COV.
        assert_eq!(tree.mark_channels_stale(), vec![src]);
    }

    #[test]
    fn a_channel_that_comes_back_broken_after_a_stall_stays_held() {
        let (mut tree, src, _) = fed_tree();
        tree.mark_channels_stale();
        let mut channels = sample_channels();
        channels[1].status = "Fault".into();
        channels[1].cur = 0.0;
        tree.update_from_channels(&channels);

        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        assert_eq!(bridged_out(&tree, 201, 2), 70.0);
        assert_eq!(bridged_out(&tree, 200, 1), 70.0);
        assert!(tree.collect_channel_writes(&changed).is_empty());
        assert!(tree.held_links.contains(&(src, 201, 2)));
    }

    #[test]
    fn marking_stale_again_changes_nothing() {
        let (mut tree, _, _) = fed_tree();
        assert_eq!(tree.mark_channels_stale().len(), 3);
        assert!(tree.mark_channels_stale().is_empty());
    }

    #[test]
    fn a_refresh_after_a_stall_gives_the_engine_s_status_back() {
        let (mut tree, src, _) = fed_tree();
        tree.mark_channels_stale();
        tree.execute_links();
        tree.execute_components();

        let mut channels = sample_channels();
        channels[1].cur = 81.5;
        channels[2].status = "Fault".into();
        let changed = tree.update_from_channels(&channels);
        assert!(changed.contains(&src));
        assert_eq!(status_of(&tree, src), SlotValue::Str("ok".into()));
        assert_eq!(
            status_of(&tree, tree.channel_comps()[&2100]),
            SlotValue::Str("Fault".into())
        );

        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        assert_eq!(bridged_out(&tree, 201, 2), 81.5);
        assert_eq!(bridged_out(&tree, 200, 1), 81.5);
        assert!(tree.held_links.is_empty());
        assert!(tree.held_bridges.is_empty());
        assert_eq!(tree.collect_channel_writes(&changed), vec![(2100, 81.5)]);
    }

    #[test]
    fn a_channel_the_engine_no_longer_has_stays_unknown_when_marked_stale() {
        let (mut tree, src, dst) = fed_tree();
        let mut channels = sample_channels();
        channels.retain(|ch| ch.id != 2100);
        tree.update_from_channels(&channels);
        assert_eq!(status_of(&tree, dst), SlotValue::Str("Unknown".into()));

        let marked = tree.mark_channels_stale();
        assert!(marked.contains(&src));
        assert!(!marked.contains(&dst));
        assert_eq!(status_of(&tree, dst), SlotValue::Str("Unknown".into()));
    }

    #[test]
    fn a_broken_sensor_linked_to_an_output_channel_writes_nothing() {
        let sensor = |status: &str, cur: f64| ChannelInfo {
            id: 1113,
            label: "AI1".into(),
            channel_type: "analog".into(),
            direction: "In".into(),
            enabled: true,
            status: status.into(),
            cur,
            raw: 0.0,
        };
        let output = ChannelInfo {
            id: 360,
            label: "Digital Output 6".into(),
            channel_type: "digital".into(),
            direction: "Out".into(),
            enabled: true,
            status: "Ok".into(),
            cur: 1.0,
            raw: 1.0,
        };
        let channels = vec![sensor("Ok", 1.0), output.clone()];
        let mut tree = ComponentTree::from_channels(&channels);
        // Components are in channel id order: 360, then 1113.
        let (dst, src) = (CHANNEL_COMP_BASE, CHANNEL_COMP_BASE + 1);
        assert!(tree.add_link(src, 6, dst, 6));

        // The sensor drops and reports 0.0. That must not switch the output off.
        tree.update_from_channels(&[sensor("Down", 0.0), output.clone()]);
        let changed = tree.execute_links();
        assert!(tree.collect_channel_writes(&changed).is_empty());

        // Back, with a real 0.0: that is written.
        tree.update_from_channels(&[sensor("Ok", 0.0), output]);
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 0.0)]);
    }

    // ---- no channel write from an input that has had no reading (R-65 c) ----

    fn io_channels(sensor_status: &str, sensor: f64) -> Vec<ChannelInfo> {
        let ch = |id: u32, direction: &str, status: &str, cur: f64| ChannelInfo {
            id,
            label: format!("ch {id}"),
            channel_type: "analog".into(),
            direction: direction.into(),
            enabled: true,
            status: status.into(),
            cur,
            raw: 0.0,
        };
        vec![
            ch(360, "Out", "Ok", 1.0),
            ch(1113, "In", sensor_status, sensor),
        ]
    }

    /// Output 360 and sensor 1113, and an Add2 (201) whose `out` is linked
    /// to the output. 201 comes from the file with 55.0 in `out`.
    /// Returns the tree and the components of 360 and 1113.
    fn io_tree(sensor_status: &str, sensor: f64) -> (ComponentTree, u16, u16) {
        let mut tree = ComponentTree::from_channels(&io_channels(sensor_status, sensor));
        let (dst, src) = (tree.channel_comps()[&360], tree.channel_comps()[&1113]);
        let mut add = make_math_comp(201, NO_PARENT, "add", 2, 3);
        add.slots[1].value = SlotValue::Float(55.0);
        tree.add(add);
        tree.user_added_ids.insert(201);
        assert!(tree.add_link(201, 1, dst, 6));
        (tree, dst, src)
    }

    /// One pass of the SOX loop after a refresh.
    fn pass(tree: &mut ComponentTree) -> Vec<(u32, f64)> {
        let mut changed = tree.execute_links();
        changed.extend(tree.execute_components());
        tree.collect_channel_writes(&changed)
    }

    fn passes(tree: &mut ComponentTree, n: usize) -> Vec<(u32, f64)> {
        (0..n).flat_map(|_| pass(tree)).collect()
    }

    #[test]
    fn a_sensor_broken_at_start_makes_no_write_through_a_link() {
        let (mut tree, dst, src) = io_tree("Down", 0.0);
        assert!(tree.add_link(src, 6, 201, 2));
        assert!(passes(&mut tree, 30).is_empty());
        assert_eq!(
            bridged_out(&tree, dst, 6),
            1.0,
            "the output keeps its value"
        );

        // The first reading: it goes, and only it.
        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 4), vec![(360, 5.0)]);
    }

    #[test]
    fn a_saved_value_is_not_written_at_a_healthy_start() {
        // 201 holds 55.0 from the file; the sensor reads 5.0.
        let (mut tree, _, src) = io_tree("Ok", 5.0);
        assert!(tree.add_link(src, 6, 201, 2));
        assert!(pass(&mut tree).is_empty(), "nothing from before the start");
        assert_eq!(pass(&mut tree), vec![(360, 5.0)]);
    }

    #[test]
    fn a_sensor_broken_at_start_makes_no_write_through_a_name_bridge() {
        let (mut tree, _, _) = io_tree("Down", 0.0);
        // "ch1113" comes from the file with an old reading.
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 2));
        assert!(passes(&mut tree, 30).is_empty());

        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 5), vec![(360, 5.0)]);
    }

    #[test]
    fn a_healthy_name_bridge_writes_only_what_was_read() {
        let (mut tree, _, _) = io_tree("Ok", 5.0);
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 2));
        // Never 55.0 (saved output) or 70.0 (saved reading).
        assert_eq!(passes(&mut tree, 5), vec![(360, 5.0)]);
    }

    #[test]
    fn a_sensor_broken_at_start_makes_no_write_through_a_channel_read() {
        let (mut tree, _, _) = io_tree("Down", 0.0);
        // ChannelRead: kit 1 type 100, channel id in slot 1, value in slot 2.
        let mut read = make_math_comp(202, NO_PARENT, "read", 1, 100);
        read.slots[1].value = SlotValue::Int(1113);
        read.slots[2].value = SlotValue::Float(70.0);
        tree.add(read);
        assert!(tree.add_link(202, 2, 201, 2));
        assert!(passes(&mut tree, 30).is_empty());

        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 5), vec![(360, 5.0)]);
    }

    #[test]
    fn an_unfed_value_does_not_go_through_an_output_bridge() {
        // 201.out -> "ch360" (output bridge) instead of the direct link.
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        let (dst, src) = (tree.channel_comps()[&360], tree.channel_comps()[&1113]);
        tree.add(make_math_comp(201, NO_PARENT, "add", 2, 3));
        tree.add(make_source_comp(203, NO_PARENT, "ch360", 1.0));
        tree.user_added_ids.extend([201, 203]);
        assert!(tree.add_link(src, 6, 201, 2));
        assert!(tree.add_link(201, 1, 203, 1));
        assert!(passes(&mut tree, 30).is_empty());
        assert_eq!(bridged_out(&tree, dst, 6), 1.0);

        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 5), vec![(360, 5.0)]);
    }

    #[test]
    fn an_unfed_input_holds_what_is_computed_two_components_on() {
        let (mut tree, _, src) = io_tree("Down", 0.0);
        tree.add(make_math_comp(204, NO_PARENT, "first", 2, 3));
        assert!(tree.add_link(src, 6, 204, 2));
        assert!(tree.add_link(204, 1, 201, 2));
        assert!(passes(&mut tree, 30).is_empty());

        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 6), vec![(360, 5.0)]);
    }

    #[test]
    fn a_long_chain_lets_nothing_through_from_before_the_first_reading() {
        // "ch1113" (saved 70.0) -> 15 Add2, each saved with 55.0 -> output.
        // Whatever the length, the only value written is the reading.
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        let dst = tree.channel_comps()[&360];
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        let (first, last) = (210u16, 224u16);
        for id in first..=last {
            let mut add = make_math_comp(id, NO_PARENT, "add", 2, 3);
            add.slots[1].value = SlotValue::Float(55.0);
            tree.add(add);
            let from = if id == first { 200 } else { id - 1 };
            assert!(tree.add_link(from, 1, id, 2));
        }
        assert!(tree.add_link(last, 1, dst, 6));
        assert_eq!(passes(&mut tree, 60), vec![(360, 5.0)]);

        // And nothing at all while the sensor has not read.
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        let dst = tree.channel_comps()[&360];
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        for id in first..=last {
            tree.add(make_math_comp(id, NO_PARENT, "add", 2, 3));
            let from = if id == first { 200 } else { id - 1 };
            assert!(tree.add_link(from, 1, id, 2));
        }
        assert!(tree.add_link(last, 1, dst, 6));
        assert!(passes(&mut tree, 60).is_empty());
    }

    #[test]
    fn a_new_component_under_a_removed_one_s_id_is_not_taken_as_fed() {
        let (mut tree, _, _) = io_tree("Ok", 5.0);
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 2));
        passes(&mut tree, 5);
        assert!(tree.fed_bridges.contains(&(200, 1113)));
        tree.remove(200);
        assert!(tree.fed_bridges.is_empty());
    }

    #[test]
    fn one_unfed_input_among_fed_ones_is_enough_to_hold() {
        let (mut tree, _, src) = io_tree("Ok", 5.0);
        assert!(tree.add_link(src, 6, 201, 2));
        // The second input is bridged to a channel that does not exist.
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 2.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 3));
        assert!(passes(&mut tree, 30).is_empty());

        // Removing that component does not make its value a reading: the
        // slot still holds it (R-69).
        tree.remove(200);
        assert!(passes(&mut tree, 30).is_empty());
        assert!(tree.tainted_slots.contains_key(&(201, 3)));

        // The user writes the slot: now the value is theirs.
        tree.components.get_mut(&201).unwrap().slots[3].value = SlotValue::Float(1.0);
        assert_eq!(passes(&mut tree, 4), vec![(360, 6.0)]);
        assert!(tree.tainted_slots.is_empty());
    }

    // ---- gaps in the holds (R-69) ----

    /// io_tree with 201.in1 fed by the sensor and 201.in2 linked from an
    /// unfed bridge (200, a channel that does not exist) holding 2.0.
    fn tree_with_unfed_second_input() -> (ComponentTree, u16) {
        let (mut tree, dst, src) = io_tree("Ok", 5.0);
        assert!(tree.add_link(src, 6, 201, 2));
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 2.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 3));
        assert!(passes(&mut tree, 5).is_empty());
        (tree, dst)
    }

    #[test]
    fn removing_the_link_from_an_unfed_input_does_not_release_its_value() {
        let (mut tree, _) = tree_with_unfed_second_input();
        assert!(tree.remove_link(200, 1, 201, 3));
        assert!(passes(&mut tree, 30).is_empty());
        assert_eq!(bridged_out(&tree, 201, 3), 2.0, "the slot keeps the value");
    }

    #[test]
    fn removing_the_subtree_of_an_unfed_input_does_not_release_its_value() {
        let (mut tree, _) = tree_with_unfed_second_input();
        assert!(tree.remove_subtree(200).is_some());
        assert!(passes(&mut tree, 30).is_empty());
    }

    #[test]
    fn a_kept_slot_goes_again_when_it_is_linked_to_a_fed_source() {
        let (mut tree, _) = tree_with_unfed_second_input();
        assert!(tree.remove_link(200, 1, 201, 3));
        assert!(passes(&mut tree, 5).is_empty());
        tree.add(make_source_comp(205, NO_PARENT, "setpoint", 3.0));
        tree.user_added_ids.insert(205);
        assert!(tree.add_link(205, 1, 201, 3));
        assert_eq!(passes(&mut tree, 5), vec![(360, 8.0)]);
        assert!(tree.tainted_slots.is_empty());
    }

    #[test]
    fn a_kept_slot_does_not_outlive_its_component() {
        let (mut tree, _) = tree_with_unfed_second_input();
        assert!(tree.remove_link(200, 1, 201, 3));
        passes(&mut tree, 2);
        assert!(!tree.tainted_slots.is_empty());
        tree.remove(201);
        assert!(tree.tainted_slots.is_empty());
        assert!(tree.slot_settle.keys().all(|(id, _)| *id != 201));
    }

    /// Sensor -> 201 -> 202 -> 203 -> output 360, fed and settled at 5.0.
    fn fed_chain() -> ComponentTree {
        let (mut tree, dst, src) = io_tree("Ok", 5.0);
        assert!(tree.remove_link(201, 1, dst, 6));
        assert!(tree.add_link(src, 6, 201, 2));
        for id in 202..=203u16 {
            tree.add(make_math_comp(id, NO_PARENT, "add", 2, 3));
            assert!(tree.add_link(id - 1, 1, id, 2));
        }
        assert!(tree.add_link(203, 1, dst, 6));
        assert_eq!(passes(&mut tree, 10).last(), Some(&(360, 5.0)));
        tree
    }

    #[test]
    fn nothing_in_a_chain_reaches_a_channel_while_the_refresh_is_stalled() {
        let mut tree = fed_chain();
        // A new reading enters the chain, then the engine stops answering
        // while it is still on its way.
        tree.update_from_channels(&io_channels("Ok", 9.0));
        pass(&mut tree);
        tree.mark_channels_stale();
        // /live runs a full pass per operation.
        assert!(passes(&mut tree, 10).is_empty());
        assert_eq!(
            bridged_out(&tree, tree.channel_comps()[&360], 6),
            5.0,
            "the channel component keeps what it had before the stall"
        );

        // The refresh is back: the reading goes.
        tree.update_from_channels(&io_channels("Ok", 9.0));
        assert_eq!(passes(&mut tree, 6).last(), Some(&(360, 9.0)));
    }

    #[test]
    fn a_hand_set_value_waits_for_the_refresh_too() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch360", 1.0));
        tree.user_added_ids.insert(200);
        assert!(passes(&mut tree, 3).is_empty());

        tree.mark_channels_stale();
        tree.components.get_mut(&200).unwrap().slots[1].value = SlotValue::Float(0.0);
        assert!(passes(&mut tree, 5).is_empty());

        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 2), vec![(360, 0.0)]);
    }

    // ---- R-81: the level of a bridge that is gone ----

    type Jobs = tokio::sync::mpsc::Receiver<crate::sox::write_queue::WriteJob>;

    /// Outputs 360 and 370 (both at 1.0) and sensor 1113.
    fn two_outputs() -> Vec<ChannelInfo> {
        let mut channels = io_channels("Ok", 5.0);
        let mut second = channels[0].clone();
        second.id = 370;
        channels.push(second);
        channels
    }

    /// Outputs 360 and 370, the bridge 200 ("ch360", 0.0) and a queue of
    /// `capacity`; the bridge has carried its value, which is queued.
    fn carried_bridge(capacity: usize) -> (ComponentTree, Jobs) {
        let mut tree = ComponentTree::from_channels(&two_outputs());
        let (queue, rx) = crate::sox::write_queue::SoxWriteQueue::for_test(capacity);
        tree.set_channel_write_queue(queue);
        tree.add(make_source_comp(200, NO_PARENT, "ch360", 0.0));
        tree.user_added_ids.insert(200);
        for _ in 0..6 {
            tree.execute_dataflow_and_forward();
        }
        assert!(tree.owned_levels.contains(&360));
        (tree, rx)
    }

    fn queued(rx: &mut Jobs) -> Vec<(u32, Option<f64>, u8, &'static str)> {
        let mut jobs = Vec::new();
        while let Ok(job) = rx.try_recv() {
            jobs.push((job.channel, job.value, job.level, job.who));
        }
        jobs
    }

    const WRITE_360: (u32, Option<f64>, u8, &str) = (360, Some(0.0), 17, "sox-logic");
    const RELEASE_360: (u32, Option<f64>, u8, &str) = (360, None, 17, "sox-logic");

    #[test]
    fn deleting_a_bridge_that_wrote_releases_its_level_once() {
        let (mut tree, mut rx) = carried_bridge(8);
        assert_eq!(queued(&mut rx), vec![WRITE_360]);
        // While the bridge is there nothing is released.
        tree.execute_dataflow_and_forward();
        assert!(queued(&mut rx).is_empty());
        tree.remove(200);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(queued(&mut rx).is_empty());
        assert!(tree.owned_levels.is_empty());
    }

    #[test]
    fn deleting_a_bridge_with_what_is_below_it_releases_its_level() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        assert!(tree.remove_subtree(200).is_some());
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_bridge_that_never_carried_releases_nothing() {
        // Held from the first pass on: the engine does not answer.
        let mut tree = ComponentTree::from_channels(&two_outputs());
        let (queue, mut rx) = crate::sox::write_queue::SoxWriteQueue::for_test(8);
        tree.set_channel_write_queue(queue);
        tree.mark_channels_stale();
        tree.add(make_source_comp(200, NO_PARENT, "ch360", 0.0));
        tree.user_added_ids.insert(200);
        tree.execute_dataflow_and_forward();
        tree.remove(200);
        tree.update_from_channels(&two_outputs());
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(queued(&mut rx).is_empty());
    }

    #[test]
    fn a_bridge_renamed_to_a_plain_name_releases_its_level() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        assert!(tree.rename(200, "plain".into()));
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_bridge_renamed_to_another_output_releases_the_one_it_left() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        assert!(tree.rename(200, "ch370".into()));
        let mut jobs = Vec::new();
        for _ in 0..6 {
            tree.execute_dataflow_and_forward();
            jobs.extend(queued(&mut rx));
        }
        assert!(jobs.contains(&RELEASE_360), "{jobs:?}");
        assert!(
            jobs.contains(&(370, Some(0.0), 17, "sox-logic")),
            "{jobs:?}"
        );
        assert_eq!(jobs.len(), 2, "{jobs:?}");
    }

    #[test]
    fn a_level_another_bridge_still_feeds_is_released_when_that_one_goes_too() {
        // The second bridge never carries (its value is not a number), but
        // while it is there the channel is not left without a source.
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        tree.add(make_source_comp(201, NO_PARENT, "ch_360", f32::NAN));
        tree.user_added_ids.insert(201);
        tree.remove(200);
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(queued(&mut rx).is_empty());
        tree.remove(201);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_level_a_link_feeds_is_not_released() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        let dst = tree.channel_comps()[&360];
        tree.add(make_source_comp(201, NO_PARENT, "plain", 0.0));
        tree.user_added_ids.insert(201);
        assert!(tree.add_link(201, 1, dst, 6));
        tree.remove(200);
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(!queued(&mut rx).contains(&RELEASE_360));
        assert!(tree.owned_levels.contains(&360));
        // The link goes: now nothing feeds the channel.
        assert!(tree.remove_link(201, 1, dst, 6));
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_release_waits_while_the_engine_does_not_answer() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        tree.mark_channels_stale();
        tree.remove(200);
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(queued(&mut rx).is_empty());
        tree.update_from_channels(&two_outputs());
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_bridge_that_is_back_before_the_release_went_keeps_its_level() {
        // Back while the engine does not answer, and with a value it
        // cannot carry: the level is still its own.
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        tree.mark_channels_stale();
        tree.remove(200);
        tree.execute_dataflow_and_forward();
        tree.add(make_source_comp(200, NO_PARENT, "ch360", f32::NAN));
        tree.user_added_ids.insert(200);
        tree.update_from_channels(&two_outputs());
        for _ in 0..6 {
            tree.execute_dataflow_and_forward();
        }
        assert!(queued(&mut rx).is_empty());
        assert!(tree.owned_levels.contains(&360));
    }

    #[test]
    fn a_channel_missing_from_one_refresh_keeps_its_level() {
        let (mut tree, mut rx) = carried_bridge(8);
        queued(&mut rx);
        // 360 is not in this refresh: the bridge is not an output bridge
        // for the moment.
        let mut without = two_outputs();
        without.remove(0);
        tree.update_from_channels(&without);
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        tree.update_from_channels(&two_outputs());
        for _ in 0..3 {
            tree.execute_dataflow_and_forward();
        }
        assert!(!queued(&mut rx).contains(&RELEASE_360));
        assert!(tree.owned_levels.contains(&360));
    }

    #[test]
    fn a_release_the_queue_does_not_take_is_tried_again() {
        // The queue of one still holds the bridge's write.
        let (mut tree, mut rx) = carried_bridge(1);
        tree.remove(200);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![WRITE_360]);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn a_release_the_engine_did_not_answer_is_due_again() {
        let (mut tree, mut rx) = carried_bridge(8);
        tree.remove(200);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![WRITE_360, RELEASE_360]);
        tree.execute_dataflow_and_forward();
        assert!(queued(&mut rx).is_empty());
        // What the writer does after an engine timeout.
        tree.channel_write_queue
            .as_ref()
            .unwrap()
            .note_lost_release_for_test(360);
        tree.execute_dataflow_and_forward();
        assert_eq!(queued(&mut rx), vec![RELEASE_360]);
    }

    #[test]
    fn the_engine_s_newer_value_wins_over_a_value_held_through_a_stall() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch360", 1.0));
        tree.user_added_ids.insert(200);
        passes(&mut tree, 2);
        tree.mark_channels_stale();
        tree.components.get_mut(&200).unwrap().slots[1].value = SlotValue::Float(0.0);
        assert!(passes(&mut tree, 3).is_empty());

        // Someone else moved the output meanwhile.
        let mut channels = io_channels("Ok", 5.0);
        channels[0].cur = 4.0;
        let changed = tree.update_from_channels(&channels);
        assert!(changed.contains(&200));
        assert_eq!(bridged_out(&tree, 200, 1), 4.0);
        assert!(
            passes(&mut tree, 3).is_empty(),
            "the held 0.0 is not written"
        );
    }

    #[test]
    fn a_stall_keeps_the_log_records_of_holds_and_refusals() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        let dst = tree.channel_comps()[&360];
        let mut flag = make_source_comp(205, NO_PARENT, "flag", 0.0);
        flag.slots[1].value = SlotValue::Bool(true);
        tree.add(flag);
        tree.user_added_ids.insert(205);
        assert!(tree.add_link(205, 1, dst, 6));
        let mut bridge = make_source_comp(206, NO_PARENT, "ch360", 0.0);
        bridge.slots[1].value = SlotValue::Bool(false);
        tree.add(bridge);
        tree.user_added_ids.insert(206);
        passes(&mut tree, 2);
        assert_eq!(
            (tree.refused_links.len(), tree.refused_bridges.len()),
            (1, 1)
        );

        tree.mark_channels_stale();
        passes(&mut tree, 3);
        assert_eq!(
            (tree.refused_links.len(), tree.refused_bridges.len()),
            (1, 1)
        );
    }

    #[test]
    fn nan_and_infinity_are_not_put_into_a_channel() {
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
            let dst = tree.channel_comps()[&360];
            tree.add(make_source_comp(205, NO_PARENT, "setpoint", bad));
            tree.user_added_ids.insert(205);
            assert!(tree.add_link(205, 1, dst, 6));
            tree.add(make_source_comp(206, NO_PARENT, "ch360", bad));
            tree.user_added_ids.insert(206);
            assert!(passes(&mut tree, 4).is_empty());
            assert_eq!(bridged_out(&tree, dst, 6), 1.0);
            assert_eq!(
                (tree.refused_links.len(), tree.refused_bridges.len()),
                (1, 1)
            );
        }
    }

    #[test]
    fn a_kept_nan_stays_kept() {
        let (mut tree, _) = tree_with_unfed_second_input();
        tree.components.get_mut(&200).unwrap().slots[1].value = SlotValue::Float(f32::NAN);
        passes(&mut tree, 2);
        assert!(tree.remove_link(200, 1, 201, 3));
        passes(&mut tree, 5);
        assert!(tree.tainted_slots.contains_key(&(201, 3)));
    }

    // ---- components that keep state wait for their inputs (R-65) ----

    /// A Hysteresis (rising 10.0, falling 0.0) whose `in` holds a saved
    /// 55.0 and is linked from sensor 1113; its out is false.
    fn hysteresis_on_sensor(sensor_status: &str, sensor: f64) -> ComponentTree {
        let mut tree = ComponentTree::from_channels(&io_channels(sensor_status, sensor));
        let src = tree.channel_comps()[&1113];
        let mut hyst = make_math_comp(210, NO_PARENT, "hyst", 2, 25);
        hyst.slots[1].value = SlotValue::Bool(false);
        hyst.slots[2].value = SlotValue::Float(55.0);
        hyst.slots[3].value = SlotValue::Float(10.0);
        tree.add(hyst);
        tree.user_added_ids.insert(210);
        assert!(tree.add_link(src, 6, 210, 2));
        tree
    }

    fn slot_of(tree: &ComponentTree, comp: u16, slot: usize) -> SlotValue {
        tree.components[&comp].slots[slot].value.clone()
    }

    #[test]
    fn a_hysteresis_does_not_latch_from_a_saved_input() {
        let mut tree = hysteresis_on_sensor("Down", 0.0);
        passes(&mut tree, 20);
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(false));
        assert!(tree.frozen_comps.contains(&210));

        // The first reading is below the rising point: it stays off. Had
        // it latched on the saved 55.0, 5.0 would have kept it on.
        tree.update_from_channels(&io_channels("Ok", 5.0));
        passes(&mut tree, 4);
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(false));
        assert!(tree.frozen_comps.is_empty());

        // And it works from then on.
        tree.update_from_channels(&io_channels("Ok", 12.0));
        passes(&mut tree, 2);
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(true));
    }

    #[test]
    fn a_tstat_waits_for_its_reading_and_then_computes() {
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        let src = tree.channel_comps()[&1113];
        tree.add(make_tstat(211, 70.0, 0.0, 4.0));
        tree.user_added_ids.insert(211);
        assert!(tree.add_link(src, 6, 211, 4));
        let before: Vec<SlotValue> = (5..8).map(|i| slot_of(&tree, 211, i)).collect();
        passes(&mut tree, 20);
        let waiting: Vec<SlotValue> = (5..8).map(|i| slot_of(&tree, 211, i)).collect();
        assert_eq!(before, waiting);

        tree.update_from_channels(&io_channels("Ok", 5.0));
        passes(&mut tree, 4);
        // 5.0 is far below the setpoint: raise or lower is on now.
        assert!(
            slot_of(&tree, 211, 6) == SlotValue::Bool(true)
                || slot_of(&tree, 211, 7) == SlotValue::Bool(true)
        );
    }

    /// An unfed bridge (200, a channel that does not exist) holding `true`.
    fn unfed_true(tree: &mut ComponentTree) {
        let mut flag = make_source_comp(200, NO_PARENT, "ch9999", 0.0);
        flag.slots[1].value = SlotValue::Bool(true);
        tree.add(flag);
        tree.user_added_ids.insert(200);
    }

    #[test]
    fn timers_counters_and_latches_keep_their_state_while_unfed() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        tree.add(make_dlyon(220, false, 3.0));
        tree.add(make_dlyoff(221, true, 3.0));
        tree.add(make_count(222, false, 0));
        tree.add(make_bool_comp(223, "sr", 2, 48, 2));
        for id in 220..=223u16 {
            tree.user_added_ids.insert(id);
            assert!(tree.add_link(200, 1, id, 2));
        }
        let before: Vec<SlotValue> = (220..=223).map(|id| slot_of(&tree, id, 1)).collect();
        passes(&mut tree, 20);
        let after: Vec<SlotValue> = (220..=223).map(|id| slot_of(&tree, id, 1)).collect();
        assert_eq!(before, after);
        for id in 220..=223u16 {
            assert!(tree.frozen_comps.contains(&id), "{id}");
            assert!(!tree.component_state.contains_key(&id), "{id}");
            // The link still shows the value in the input slot.
            assert_eq!(slot_of(&tree, id, 2), SlotValue::Bool(true), "{id}");
        }
    }

    #[test]
    fn a_component_with_state_that_rests_on_no_channel_runs_at_once() {
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        let mut flag = make_source_comp(205, NO_PARENT, "flag", 0.0);
        flag.slots[1].value = SlotValue::Bool(true);
        tree.add(flag);
        tree.user_added_ids.insert(205);
        tree.add(make_bool_comp(223, "sr", 2, 48, 2));
        tree.user_added_ids.insert(223);
        assert!(tree.add_link(205, 1, 223, 2));
        passes(&mut tree, 2);
        assert_eq!(slot_of(&tree, 223, 1), SlotValue::Bool(true));
        assert!(tree.frozen_comps.is_empty());
    }

    #[test]
    fn a_component_without_state_still_computes_while_unfed() {
        let (mut tree, _, src) = io_tree("Down", 0.0);
        assert!(tree.add_link(src, 6, 201, 2));
        tree.components.get_mut(&201).unwrap().slots[2].value = SlotValue::Float(3.0);
        tree.components.get_mut(&201).unwrap().slots[3].value = SlotValue::Float(4.0);
        passes(&mut tree, 2);
        assert_eq!(bridged_out(&tree, 201, 1), 7.0);
        assert!(tree.frozen_comps.is_empty());
    }

    #[test]
    fn a_latch_behind_a_chain_waits_until_the_chain_has_settled() {
        // sensor -> 201 (add) -> 210 (hysteresis). 201 holds a saved 55.0.
        let (mut tree, dst, src) = io_tree("Down", 0.0);
        assert!(tree.remove_link(201, 1, dst, 6));
        assert!(tree.add_link(src, 6, 201, 2));
        let mut hyst = make_math_comp(210, NO_PARENT, "hyst", 2, 25);
        hyst.slots[1].value = SlotValue::Bool(false);
        hyst.slots[3].value = SlotValue::Float(10.0);
        tree.add(hyst);
        tree.user_added_ids.insert(210);
        assert!(tree.add_link(201, 1, 210, 2));
        passes(&mut tree, 20);
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(false));

        // The sensor reads 5.0: at no pass does the old 55.0 latch it.
        tree.update_from_channels(&io_channels("Ok", 5.0));
        for _ in 0..6 {
            pass(&mut tree);
            assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(false));
        }
        assert_eq!(bridged_out(&tree, 210, 2), 5.0);
        assert!(tree.frozen_comps.is_empty());
    }

    #[test]
    fn one_unfed_input_is_enough_to_make_a_latch_wait() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        let mut set = make_source_comp(205, NO_PARENT, "flag", 0.0);
        set.slots[1].value = SlotValue::Bool(true);
        tree.add(set);
        tree.user_added_ids.insert(205);
        tree.add(make_bool_comp(223, "sr", 2, 48, 2));
        tree.user_added_ids.insert(223);
        assert!(tree.add_link(205, 1, 223, 2));
        assert!(tree.add_link(200, 1, 223, 3));
        passes(&mut tree, 10);
        assert_eq!(slot_of(&tree, 223, 1), SlotValue::Bool(false));
        assert!(tree.frozen_comps.contains(&223));
    }

    #[test]
    fn a_latch_with_a_kept_slot_waits_until_the_slot_is_written() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        tree.add(make_bool_comp(223, "sr", 2, 48, 2));
        tree.user_added_ids.insert(223);
        assert!(tree.add_link(200, 1, 223, 2));
        passes(&mut tree, 3);
        assert!(tree.remove_link(200, 1, 223, 2));
        passes(&mut tree, 10);
        assert_eq!(slot_of(&tree, 223, 1), SlotValue::Bool(false));
        assert!(tree.frozen_comps.contains(&223));

        // The user writes the slot (false, then true): the latch runs.
        tree.components.get_mut(&223).unwrap().slots[2].value = SlotValue::Bool(false);
        passes(&mut tree, 2);
        assert!(tree.frozen_comps.is_empty());
        tree.components.get_mut(&223).unwrap().slots[2].value = SlotValue::Bool(true);
        passes(&mut tree, 2);
        assert_eq!(slot_of(&tree, 223, 1), SlotValue::Bool(true));
    }

    // ---- a write by the user releases a kept slot (R-69) ----

    /// Component 224 whose `out` (slot 1) keeps 3.0 from the unfed bridge
    /// 200 after the link was removed; slot 2 is a `set` action.
    fn kept_float_slot() -> ComponentTree {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 3.0));
        let mut target = make_source_comp(224, NO_PARENT, "c", 0.0);
        target.slots[1].type_id = SoxValueType::Float as u8;
        target.slots.push(VirtualSlot {
            name: "set".into(),
            type_id: 4,
            flags: SLOT_FLAG_ACTION,
            value: SlotValue::Null,
        });
        tree.add(target);
        tree.user_added_ids.insert(200);
        tree.user_added_ids.insert(224);
        assert!(tree.add_link(200, 1, 224, 1));
        passes(&mut tree, 3);
        assert!(tree.remove_link(200, 1, 224, 1));
        passes(&mut tree, 3);
        assert!(tree.keeps_unfed_value(224, 1));
        assert_eq!(bridged_out(&tree, 224, 1), 3.0);
        tree
    }

    fn released(tree: &mut ComponentTree) -> bool {
        let now = !tree.keeps_unfed_value(224, 1) && !tree.slot_settle.contains_key(&(224, 1));
        passes(tree, 3);
        now && !tree.keeps_unfed_value(224, 1) && !tree.slot_settle.contains_key(&(224, 1))
    }

    #[test]
    fn writing_the_value_a_kept_slot_already_holds_releases_it() {
        let mut tree = kept_float_slot();
        tree.note_user_write(224, 1);
        assert!(released(&mut tree));
        assert_eq!(bridged_out(&tree, 224, 1), 3.0);
    }

    #[test]
    fn a_sox_write_of_the_same_value_releases_a_kept_slot() {
        let mut tree = kept_float_slot();
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&224u16.to_be_bytes());
        payload.push(1);
        payload.extend_from_slice(&3.0f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Write,
            req_id: 1,
            payload,
        };
        assert_eq!(handle_sox_request(&req, &mut tree, &mut subs, 1).cmd, b'W');
        assert_eq!(bridged_out(&tree, 224, 1), 3.0);
        assert!(released(&mut tree));
    }

    #[test]
    fn a_sox_action_that_sets_the_same_value_releases_a_kept_slot() {
        let mut tree = kept_float_slot();
        let mut subs = SubscriptionManager::new();
        let mut payload = Vec::new();
        payload.extend_from_slice(&224u16.to_be_bytes());
        payload.push(2);
        payload.extend_from_slice(&3.0f32.to_be_bytes());
        let req = SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 1,
            payload,
        };
        handle_sox_request(&req, &mut tree, &mut subs, 1);
        assert_eq!(bridged_out(&tree, 224, 1), 3.0);
        assert!(released(&mut tree));
    }

    #[test]
    fn a_write_to_a_slot_that_is_still_linked_does_not_end_its_wait() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 3.0));
        tree.add(make_source_comp(224, NO_PARENT, "c", 0.0));
        tree.user_added_ids.insert(200);
        tree.user_added_ids.insert(224);
        assert!(tree.add_link(200, 1, 224, 1));
        passes(&mut tree, 3);
        assert!(tree
            .slot_settle
            .get(&(224, 1))
            .is_some_and(|left| *left > 0));
        tree.note_user_write(224, 1);
        assert!(tree
            .slot_settle
            .get(&(224, 1))
            .is_some_and(|left| *left > 0));
        passes(&mut tree, 3);
        assert!(tree
            .slot_settle
            .get(&(224, 1))
            .is_some_and(|left| *left > 0));
    }

    #[test]
    fn a_write_right_after_the_link_went_also_releases_the_slot() {
        // The slot is not yet recorded as kept: that happens at the next
        // pass. The write must still count.
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 3.0));
        tree.add(make_source_comp(224, NO_PARENT, "c", 0.0));
        tree.user_added_ids.insert(200);
        tree.user_added_ids.insert(224);
        assert!(tree.add_link(200, 1, 224, 1));
        passes(&mut tree, 3);
        assert!(tree.remove_link(200, 1, 224, 1));
        tree.note_user_write(224, 1);
        assert!(released(&mut tree));
    }

    #[test]
    fn a_link_whose_source_is_gone_does_not_keep_a_write_from_counting() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        tree.add(make_source_comp(200, NO_PARENT, "ch9999", 3.0));
        tree.add(make_source_comp(224, NO_PARENT, "c", 0.0));
        tree.user_added_ids.insert(200);
        tree.user_added_ids.insert(224);
        assert!(tree.add_link(200, 1, 224, 1));
        passes(&mut tree, 3);
        // The source goes without its link being taken off the target.
        tree.components.remove(&200);
        assert!(!tree.components[&224].links.is_empty());
        tree.note_user_write(224, 1);
        assert!(released(&mut tree));
    }

    #[test]
    fn noting_a_write_where_nothing_waits_changes_nothing() {
        let mut tree = kept_float_slot();
        let channel_comp = tree.channel_comps()[&360];
        tree.note_user_write(224, 0);
        tree.note_user_write(9999, 1);
        tree.note_user_write(224, 200);
        tree.note_user_write(channel_comp, 6);
        assert!(tree.keeps_unfed_value(224, 1));
    }

    #[test]
    fn a_component_with_state_keeps_running_through_a_stall() {
        let mut tree = hysteresis_on_sensor("Ok", 12.0);
        passes(&mut tree, 4);
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(true));
        tree.mark_channels_stale();
        passes(&mut tree, 3);
        assert!(tree.frozen_comps.is_empty());
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(true));
    }

    #[test]
    fn a_stall_does_not_start_a_component_that_never_had_a_reading() {
        let mut tree = hysteresis_on_sensor("Down", 0.0);
        tree.mark_channels_stale();
        passes(&mut tree, 5);
        assert!(tree.frozen_comps.contains(&210));
        assert_eq!(slot_of(&tree, 210, 1), SlotValue::Bool(false));
    }

    #[test]
    fn what_a_timer_had_counted_is_still_there_after_the_wait() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        tree.add(make_dlyon(220, false, 3.0));
        tree.user_added_ids.insert(220);
        assert!(tree.add_link(200, 1, 220, 2));
        tree.component_state.insert(
            220,
            ComponentState {
                counter: 2,
                ..Default::default()
            },
        );
        passes(&mut tree, 10);
        assert_eq!(tree.component_state[&220].counter, 2);
        assert_eq!(slot_of(&tree, 220, 1), SlotValue::Bool(false));
    }

    #[test]
    fn a_ramp_and_an_up_down_counter_do_not_move_while_unfed() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        unfed_true(&mut tree);
        tree.add(make_ramp(230, 0.0, 10.0, 1.0));
        tree.add(make_updn(231, 4.0, false, false, 1.0, 0.0, 10.0));
        for id in [230u16, 231] {
            tree.user_added_ids.insert(id);
            assert!(tree.add_link(200, 1, id, 2));
        }
        let before = (slot_of(&tree, 230, 1), slot_of(&tree, 231, 1));
        passes(&mut tree, 10);
        assert_eq!(before, (slot_of(&tree, 230, 1), slot_of(&tree, 231, 1)));
        assert!(!tree.component_state.contains_key(&230));
    }

    #[test]
    fn removing_a_component_drops_what_it_had_counted() {
        let mut tree = ComponentTree::new();
        tree.add(make_dlyon(220, true, 3.0));
        passes(&mut tree, 2);
        assert!(tree.component_state.contains_key(&220));
        tree.remove(220);
        assert!(!tree.component_state.contains_key(&220));
    }

    #[test]
    fn a_removed_component_is_no_longer_recorded_as_waiting() {
        let mut tree = hysteresis_on_sensor("Down", 0.0);
        passes(&mut tree, 2);
        assert!(tree.frozen_comps.contains(&210));
        tree.remove(210);
        assert!(tree.frozen_comps.is_empty());
    }

    #[test]
    fn the_types_that_keep_state_are_the_eight_known_ones() {
        let known: Vec<u8> = (0..=255u8).filter(|ty| keeps_state(2, *ty)).collect();
        assert_eq!(known, vec![16, 19, 20, 25, 44, 48, 54, 55]);
        assert!(!keeps_state(1, 100));
    }

    #[test]
    fn collect_writes_nothing_while_stalled_whatever_changed() {
        let (mut tree, dst, _) = io_tree("Ok", 5.0);
        tree.mark_channels_stale();
        tree.components.get_mut(&dst).unwrap().slots[6].value = SlotValue::Float(0.0);
        assert!(tree.collect_channel_writes(&[dst]).is_empty());
    }

    #[test]
    fn a_link_into_another_slot_of_a_channel_component_carries_nothing() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        let dst = tree.channel_comps()[&360];
        tree.add(make_source_comp(205, NO_PARENT, "setpoint", 1113.0));
        tree.user_added_ids.insert(205);
        let before: Vec<SlotValue> = [2usize, 7]
            .iter()
            .map(|i| tree.components[&dst].slots[*i].value.clone())
            .collect();
        for slot in [2u8, 7] {
            // The link may be refused when it is made; if it is taken, it
            // must carry nothing.
            let _ = tree.add_link(205, 1, dst, slot);
        }
        assert!(passes(&mut tree, 5).is_empty());
        let after: Vec<SlotValue> = [2usize, 7]
            .iter()
            .map(|i| tree.components[&dst].slots[*i].value.clone())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn a_value_that_is_not_a_number_is_not_put_into_a_channel() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        let dst = tree.channel_comps()[&360];
        let mut flag = make_source_comp(205, NO_PARENT, "flag", 0.0);
        flag.slots[1].value = SlotValue::Bool(true);
        tree.add(flag);
        tree.user_added_ids.insert(205);
        assert!(tree.add_link(205, 1, dst, 6));
        assert!(passes(&mut tree, 5).is_empty());
        assert_eq!(
            bridged_out(&tree, dst, 6),
            1.0,
            "the channel keeps its number"
        );
        assert_eq!(tree.refused_links.len(), 1);

        // The same through a name bridge.
        let mut bridge = make_source_comp(206, NO_PARENT, "ch360", 0.0);
        bridge.slots[1].value = SlotValue::Bool(false);
        tree.add(bridge);
        tree.user_added_ids.insert(206);
        assert!(passes(&mut tree, 5).is_empty());
        assert_eq!(tree.refused_bridges.len(), 1);
        assert_eq!(bridged_out(&tree, dst, 6), 1.0);
    }

    #[test]
    fn only_ch_and_digits_is_a_bridge_name() {
        let mut tree = ComponentTree::from_channels(&io_channels("Ok", 5.0));
        let names = [
            ("ch1113", true),
            ("ch_1113", true),
            ("chch1113", false),
            ("ch+1113", false),
            ("ch-3", false),
            ("ch1113a", false),
            ("ch__1113", false),
            ("ch", false),
            ("ch_", false),
            ("ch0", false),
            ("ch99999999999", false),
            ("ch\u{661}", false),
        ];
        for (i, (name, bridge)) in names.iter().enumerate() {
            let id = 300 + i as u16;
            tree.add(make_source_comp(id, NO_PARENT, name, 0.0));
            tree.user_added_ids.insert(id);
            let comp = &tree.components[&id];
            assert_eq!(tree.channel_bridge_of(comp).is_some(), *bridge, "{name}");
        }
    }

    #[test]
    fn an_input_that_was_fed_and_then_breaks_does_not_stop_writes() {
        // The last-value hold of R-64 stays as it was.
        let (mut tree, _, src) = io_tree("Ok", 5.0);
        assert!(tree.add_link(src, 6, 201, 2));
        assert_eq!(passes(&mut tree, 3), vec![(360, 5.0)]);

        // (The engine list still has the output at 1.0, so the refresh
        // puts that back and the held 5.0 is written again first.)
        tree.update_from_channels(&io_channels("Down", 0.0));
        tree.components.get_mut(&201).unwrap().slots[3].value = SlotValue::Float(2.0);
        assert_eq!(passes(&mut tree, 3).last(), Some(&(360, 7.0)));
    }

    #[test]
    fn a_value_that_rests_on_no_channel_is_written_at_once() {
        // The sensor is broken, but nothing here comes from it.
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        let dst = tree.channel_comps()[&360];
        tree.add(make_source_comp(205, NO_PARENT, "setpoint", 3.0));
        tree.user_added_ids.insert(205);
        assert!(tree.add_link(205, 1, dst, 6));
        assert_eq!(pass(&mut tree), vec![(360, 3.0)]);

        // A value set on an output bridge by hand goes as well.
        let mut tree = ComponentTree::from_channels(&io_channels("Down", 0.0));
        tree.add(make_source_comp(203, NO_PARENT, "ch360", 0.0));
        tree.user_added_ids.insert(203);
        assert_eq!(pass(&mut tree), vec![(360, 0.0)]);
    }

    #[test]
    fn links_in_a_loop_are_released_after_the_inputs_are_fed() {
        // 201 feeds itself (the one loop `add_link` allows; a file can
        // hold others) and also takes the sensor.
        let (mut tree, _, src) = io_tree("Down", 0.0);
        assert!(tree.add_link(src, 6, 201, 2));
        assert!(tree.add_link(201, 1, 201, 3));
        assert!(passes(&mut tree, 40).is_empty(), "held while the sensor is");

        tree.update_from_channels(&io_channels("Ok", 5.0));
        let settle = usize::from(tree.settle_budget);
        assert!(passes(&mut tree, 2).is_empty(), "not at once");
        assert!(!passes(&mut tree, settle + 2).is_empty(), "but in the end");
    }

    #[test]
    fn a_bridge_renamed_to_another_channel_is_unfed_again() {
        let (mut tree, _, _) = io_tree("Ok", 5.0);
        tree.add(make_source_comp(200, NO_PARENT, "ch1113", 70.0));
        tree.user_added_ids.insert(200);
        assert!(tree.add_link(200, 1, 201, 2));
        assert_eq!(passes(&mut tree, 5), vec![(360, 5.0)]);
        assert!(tree.fed_bridges.contains(&(200, 1113)));

        tree.components.get_mut(&200).unwrap().name = "ch9999".into();
        tree.components.get_mut(&201).unwrap().slots[3].value = SlotValue::Float(2.0);
        assert!(passes(&mut tree, 5).is_empty());
        assert!(tree.fed_bridges.is_empty());
    }

    #[test]
    fn a_stall_of_the_refresh_at_start_holds_writes_too() {
        // S-84 and this together: stale channels feed nothing.
        let (mut tree, _, src) = io_tree("Ok", 5.0);
        assert!(tree.add_link(src, 6, 201, 2));
        tree.mark_channels_stale();
        assert!(passes(&mut tree, 30).is_empty());
        tree.update_from_channels(&io_channels("Ok", 5.0));
        assert_eq!(passes(&mut tree, 4), vec![(360, 5.0)]);
    }

    // ---- a channel is found by its id, not by its place in the list (R-66) ----

    fn chan(id: u32, direction: &str, cur: f64) -> ChannelInfo {
        ChannelInfo {
            id,
            label: format!("ch {id}"),
            channel_type: "analog".into(),
            direction: direction.into(),
            enabled: true,
            status: "Ok".into(),
            cur,
            raw: 0.0,
        }
    }

    /// (channel id, out, status) of a channel component.
    fn chan_comp(tree: &ComponentTree, comp_id: u16) -> (SlotValue, SlotValue, SlotValue) {
        let s = &tree.get(comp_id).expect("channel component").slots;
        (s[2].value.clone(), s[6].value.clone(), s[7].value.clone())
    }

    #[test]
    fn components_are_numbered_in_channel_id_order_whatever_the_list_order() {
        let a = ComponentTree::from_channels(&[
            chan(2100, "In", 3.0),
            chan(1113, "In", 1.0),
            chan(1713, "In", 2.0),
        ]);
        let b = ComponentTree::from_channels(&[
            chan(1713, "In", 2.0),
            chan(2100, "In", 3.0),
            chan(1113, "In", 1.0),
        ]);
        for (i, id) in [1113, 1713, 2100].into_iter().enumerate() {
            let comp_id = CHANNEL_COMP_BASE + i as u16;
            assert_eq!(chan_comp(&a, comp_id).0, SlotValue::Int(id));
            assert_eq!(chan_comp(&b, comp_id).0, SlotValue::Int(id));
            assert_eq!(a.get(comp_id).unwrap().name, format!("ch_{id}"));
        }
        assert_eq!(a.channel_comp_end, CHANNEL_COMP_BASE + 3);
    }

    #[test]
    fn a_refresh_in_another_order_updates_each_channel_s_own_component() {
        let mut tree = ComponentTree::from_channels(&[
            chan(1113, "In", 1.0),
            chan(1713, "In", 2.0),
            chan(2100, "In", 3.0),
        ]);
        tree.update_from_channels(&[
            chan(2100, "In", 30.0),
            chan(1113, "In", 10.0),
            chan(1713, "In", 20.0),
        ]);
        let expect = [(1113, 10.0), (1713, 20.0), (2100, 30.0)];
        for (i, (id, cur)) in expect.into_iter().enumerate() {
            let (ch, out, _) = chan_comp(&tree, CHANNEL_COMP_BASE + i as u16);
            assert_eq!(ch, SlotValue::Int(id));
            assert_eq!(out, SlotValue::Float(cur));
        }
    }

    #[test]
    fn a_channel_leaving_the_list_does_not_move_the_others_or_their_writes() {
        let list = vec![
            chan(1113, "In", 1.0),
            chan(1713, "In", 2.0),
            chan(2100, "In", 3.0),
        ];
        let mut tree = ComponentTree::from_channels(&list);
        let (c1113, c1713, c2100) = (
            CHANNEL_COMP_BASE,
            CHANNEL_COMP_BASE + 1,
            CHANNEL_COMP_BASE + 2,
        );
        tree.add(make_source_comp(200, 6, "const", 55.0));
        assert!(tree.add_link(200, 1, c1713, 6));
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(1713, 55.0)]);

        // A reload removes 1113; the engine lists the two that are left.
        let changed = tree.update_from_channels(&list[1..]);
        assert!(changed.contains(&c1113));
        assert_eq!(chan_comp(&tree, c1713).0, SlotValue::Int(1713));
        assert_eq!(chan_comp(&tree, c2100).0, SlotValue::Int(2100));
        assert_eq!(chan_comp(&tree, c2100).1, SlotValue::Float(3.0));
        // The one that left keeps its id and value but vouches for nothing.
        let (ch, out, status) = chan_comp(&tree, c1113);
        assert_eq!(ch, SlotValue::Int(1113));
        assert_eq!(out, SlotValue::Float(1.0));
        assert_eq!(status, SlotValue::Str("Unknown".into()));

        // The link still writes its own channel, and only that one.
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(1713, 55.0)]);

        // The one that left is reported once, not on every refresh.
        assert!(!tree.update_from_channels(&list[1..]).contains(&c1113));
    }

    #[test]
    fn a_channel_that_left_is_not_read_and_not_written_until_it_is_back() {
        let list = vec![chan(360, "Out", 0.0), chan(1113, "In", 21.0)];
        let mut tree = ComponentTree::from_channels(&list);
        let (c360, c1113) = (CHANNEL_COMP_BASE, CHANNEL_COMP_BASE + 1);
        // 1113 feeds a component; a constant is linked to output 360.
        tree.add(make_source_comp(200, 6, "reader", 0.0));
        assert!(tree.add_link(c1113, 6, 200, 1));
        tree.add(make_source_comp(201, 6, "const", 1.0));
        assert!(tree.add_link(201, 1, c360, 6));
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(21.0)
        );

        // Both leave. The reader keeps 21.0; nothing is written to 360.
        tree.update_from_channels(&[]);
        tree.get_mut(201).unwrap().slots[1].value = SlotValue::Float(0.0);
        let changed = tree.execute_links();
        assert!(changed.contains(&c360));
        assert!(tree.collect_channel_writes(&changed).is_empty());
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(21.0)
        );

        // Back: the engine holds 1.0 on 360, the link says 0.0, so it is written.
        tree.update_from_channels(&[chan(360, "Out", 1.0), chan(1113, "In", 22.0)]);
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 0.0)]);
        assert_eq!(
            tree.get(200).unwrap().slots[1].value,
            SlotValue::Float(22.0)
        );
    }

    #[test]
    fn a_channel_added_after_the_start_leaves_the_components_alone() {
        let mut tree =
            ComponentTree::from_channels(&[chan(1113, "In", 1.0), chan(2100, "In", 3.0)]);
        let before = tree.len();
        // 1713 sorts between the two; it has no component until a restart.
        tree.update_from_channels(&[
            chan(1113, "In", 10.0),
            chan(1713, "In", 20.0),
            chan(2100, "In", 30.0),
        ]);
        assert_eq!(tree.len(), before);
        assert_eq!(
            chan_comp(&tree, CHANNEL_COMP_BASE),
            (
                SlotValue::Int(1113),
                SlotValue::Float(10.0),
                SlotValue::Str("Ok".into())
            )
        );
        assert_eq!(
            chan_comp(&tree, CHANNEL_COMP_BASE + 1),
            (
                SlotValue::Int(2100),
                SlotValue::Float(30.0),
                SlotValue::Str("Ok".into())
            )
        );
    }

    #[test]
    fn a_channel_whose_direction_changes_is_bridged_the_new_way() {
        let mut tree = ComponentTree::from_channels(&[chan(360, "In", 5.0)]);
        // A user component named after the channel: a read bridge while 360 is an input.
        let id = 200;
        tree.add(make_source_comp(id, 6, "ch360", 9.0));
        tree.mark_user_added(id);
        tree.execute_components();
        assert_eq!(tree.get(id).unwrap().slots[1].value, SlotValue::Float(5.0));

        // A reload makes 360 an output: the component now drives the channel.
        tree.update_from_channels(&[chan(360, "Out", 5.0)]);
        tree.get_mut(id).unwrap().slots[1].value = SlotValue::Float(7.0);
        let changed = tree.execute_components();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 7.0)]);
    }

    #[test]
    fn a_client_write_to_a_channel_that_left_is_not_sent() {
        let list = vec![chan(360, "Out", 0.0), chan(1113, "In", 21.0)];
        let mut tree = ComponentTree::from_channels(&list);
        let write = |comp_id: u16| WriteRequest {
            comp_id,
            slot_id: 6,
            value: SlotValue::Float(1.0),
        };
        assert_eq!(
            write(CHANNEL_COMP_BASE).to_channel_write(&tree),
            Some((360, 1.0))
        );

        tree.update_from_channels(&list[1..]);
        assert_eq!(write(CHANNEL_COMP_BASE).to_channel_write(&tree), None);

        tree.update_from_channels(&list);
        assert_eq!(
            write(CHANNEL_COMP_BASE).to_channel_write(&tree),
            Some((360, 1.0))
        );
    }

    #[test]
    fn a_client_write_to_a_component_that_is_no_channel_is_no_channel_write() {
        let mut tree = ComponentTree::from_channels(&[chan(360, "Out", 0.0)]);
        // A user component above the channel range that happens to look like one.
        let mut fake = make_channel_comp(300, 6, "fake", 360, 0.0);
        fake.comp_id = 300;
        tree.add(fake);
        let write = WriteRequest {
            comp_id: 300,
            slot_id: 6,
            value: SlotValue::Float(1.0),
        };
        assert_eq!(write.to_channel_write(&tree), None);
    }

    #[test]
    fn the_numbering_helper_agrees_with_the_tree() {
        let list = vec![
            chan(2100, "In", 3.0),
            chan(360, "Out", 0.0),
            chan(1713, "In", 2.0),
        ];
        let tree = ComponentTree::from_channels(&list);
        let ids = channel_comp_ids(&list);
        assert_eq!(ids.len(), 3);
        for (channel_id, comp_id) in ids {
            assert_eq!(
                chan_comp(&tree, comp_id).0,
                SlotValue::Int(channel_id as i32)
            );
        }
    }

    #[test]
    fn many_channels_leaving_at_once_are_all_marked() {
        let list: Vec<ChannelInfo> = (1..=40).map(|i| chan(1000 + i, "In", 1.0)).collect();
        let mut tree = ComponentTree::from_channels(&list);
        let changed = tree.update_from_channels(&[]);
        assert_eq!(changed.len(), 40);
        assert!(tree.update_from_channels(&[]).is_empty());
        assert_eq!(tree.update_from_channels(&list).len(), 40);
    }

    #[test]
    fn a_list_with_one_id_twice_builds_one_component_for_it() {
        let tree = ComponentTree::from_channels(&[chan(1113, "In", 1.0), chan(1113, "In", 2.0)]);
        assert_eq!(tree.channel_comp_end, CHANNEL_COMP_BASE + 1);
    }

    // ---- saved components are fitted to the channels of the start (R-66, R-67) ----

    /// A tree over `list` that saves to and loads from `path`.
    fn tree_at(list: &[ChannelInfo], path: &str) -> ComponentTree {
        let mut tree = ComponentTree::from_channels(list);
        tree.set_persist_path(path.to_string());
        tree
    }

    fn persist_file(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("sox_components.json")
            .to_str()
            .unwrap()
            .to_string()
    }

    /// Two channels, a `reader` fed by input 1113 and a `writer` (1.0)
    /// linked to output 360, saved. Returns (reader id, writer id).
    fn save_reader_and_writer(path: &str) -> (Vec<ChannelInfo>, u16, u16) {
        let list = vec![chan(360, "Out", 0.0), chan(1113, "In", 21.0)];
        let mut tree = tree_at(&list, path);
        let (c360, c1113) = (CHANNEL_COMP_BASE, CHANNEL_COMP_BASE + 1);
        let reader = tree.next_comp_id();
        tree.add(make_source_comp(reader, 6, "reader", 0.0));
        tree.mark_user_added(reader);
        let writer = tree.next_comp_id();
        tree.add(make_source_comp(writer, 6, "writer", 1.0));
        tree.mark_user_added(writer);
        assert!(tree.add_link(c1113, 6, reader, 1));
        assert!(tree.add_link(writer, 1, c360, 6));
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        tree.save_user_components().unwrap();
        (list, reader, writer)
    }

    fn out_of(tree: &ComponentTree, comp_id: u16) -> SlotValue {
        tree.get(comp_id).unwrap().slots[1].value.clone()
    }

    fn id_named(tree: &ComponentTree, name: &str) -> u16 {
        tree.comp_ids()
            .into_iter()
            .find(|id| tree.get(*id).unwrap().name == name)
            .unwrap_or_else(|| panic!("no component named {name}"))
    }

    #[test]
    fn a_saved_link_into_a_channel_writes_again_after_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);

        let mut tree = tree_at(&list, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(out_of(&tree, reader), SlotValue::Float(21.0));
        assert_eq!(out_of(&tree, writer), SlotValue::Float(1.0));

        // Both links got their copy on the channel end; the file is as it was.
        assert_eq!(tree.last_load().links_restored, 2);
        assert!(!tree.last_load().differs_from_file());
        assert_eq!(tree.last_load().links_unverified, 0);
        assert!(!tree.take_dirty());
        assert!(!std::path::Path::new(&format!("{path}.bak")).exists());
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn a_saved_component_whose_id_is_a_channel_s_now_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (mut list, reader, writer) = save_reader_and_writer(&path);
        // Two more channels: their components take the ids the two had.
        list.push(chan(2000, "In", 5.0));
        list.push(chan(2001, "In", 6.0));

        let mut tree = tree_at(&list, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        // The channel components are all there, each its own channel.
        for (i, id) in [360, 1113, 2000, 2001].into_iter().enumerate() {
            let comp_id = CHANNEL_COMP_BASE + i as u16;
            assert_eq!(chan_comp(&tree, comp_id).0, SlotValue::Int(id));
            assert!(!tree.is_user_added(comp_id));
        }
        let (new_reader, new_writer) = (id_named(&tree, "reader"), id_named(&tree, "writer"));
        assert!(!tree.is_channel_comp(new_reader) && !tree.is_channel_comp(new_writer));
        assert_ne!(new_reader, new_writer);
        assert_eq!(
            tree.last_load().moved,
            vec![(reader, new_reader), (writer, new_writer)]
        );
        assert!(tree.is_user_added(new_reader) && tree.is_user_added(new_writer));
        // Parent and children follow.
        let parent = tree.get(6).unwrap();
        assert!(parent.children.contains(&new_reader) && parent.children.contains(&new_writer));
        assert!(!parent.children.contains(&reader) && !parent.children.contains(&writer));
        // So do the links: the logic works as before the restart.
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(out_of(&tree, new_reader), SlotValue::Float(21.0));
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
        // A refresh does not touch the moved components.
        tree.update_from_channels(&list);
        assert_eq!(tree.get(new_writer).unwrap().slots.len(), 2);

        // The file is rewritten, and what it held is kept.
        assert!(tree.last_load().differs_from_file());
        assert!(tree.take_dirty());
        let kept = std::fs::read_to_string(format!("{path}.bak")).unwrap();
        assert_eq!(kept, std::fs::read_to_string(&path).unwrap());
        tree.save_user_components().unwrap();
        assert_ne!(kept, std::fs::read_to_string(&path).unwrap());

        // The rewritten file loads without another change.
        let mut again = tree_at(&list, &path);
        assert_eq!(again.load_user_components().unwrap(), 2);
        assert!(!again.last_load().differs_from_file());
        assert!(!again.take_dirty());
        let changed = again.execute_links();
        assert_eq!(again.collect_channel_writes(&changed), vec![(360, 1.0)]);
    }

    #[test]
    fn saved_links_follow_their_channels_when_the_ids_shift() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (mut list, _, _) = save_reader_and_writer(&path);
        // A channel that sorts first moves every channel component up by one.
        list.push(chan(200, "In", 99.0));

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(chan_comp(&tree, CHANNEL_COMP_BASE).0, SlotValue::Int(200));
        let changed = tree.execute_links();
        // Still output 360 and input 1113, not their neighbours.
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(
            out_of(&tree, id_named(&tree, "reader")),
            SlotValue::Float(21.0)
        );
        assert_eq!(tree.last_load().channel_refs_renumbered, 2);
        assert_eq!(tree.last_load().links_dropped, 0);
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn a_saved_link_whose_channel_is_gone_is_dropped_and_the_rest_stays() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, _, _) = save_reader_and_writer(&path);

        // Output 360 is no longer configured.
        let mut tree = tree_at(&list[1..], &path);
        tree.load_user_components().unwrap();
        let (reader, writer) = (id_named(&tree, "reader"), id_named(&tree, "writer"));
        assert!(tree.get(writer).unwrap().links.is_empty());
        assert_eq!(tree.get(reader).unwrap().links.len(), 1);
        let changed = tree.execute_links();
        assert!(tree.collect_channel_writes(&changed).is_empty());
        assert_eq!(out_of(&tree, reader), SlotValue::Float(21.0));
        // Set aside, not dropped.
        assert_eq!(tree.last_load().links_dropped, 0);
        assert_eq!(tree.last_load().links_parked, 1);
        assert_eq!(tree.last_load().channels_missing, vec![360]);
        assert!(tree.take_dirty());
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
        tree.save_user_components().unwrap();

        // Another start without it: still waiting, and the file is left alone.
        let mut still = tree_at(&list[1..], &path);
        still.load_user_components().unwrap();
        assert_eq!(still.last_load().parked_total, 1);
        assert!(!still.last_load().differs_from_file());
        assert!(!still.take_dirty());

        // The channel is back, among others that shift the ids: so is the link.
        let mut back = list.clone();
        back.push(chan(200, "In", 9.0));
        let mut tree = tree_at(&back, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().links_unparked, 1);
        assert_eq!(tree.last_load().parked_total, 0);
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(
            out_of(&tree, id_named(&tree, "reader")),
            SlotValue::Float(21.0)
        );
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn a_start_without_any_channel_costs_no_wiring() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);

        // The engine did not answer: the tree has no channel component.
        let mut tree = tree_at(&[], &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        assert_eq!(tree.last_load().links_parked, 2);
        assert_eq!(tree.last_load().links_dropped, 0);
        assert_eq!(tree.last_load().channels_missing, vec![360, 1113]);
        assert!(tree.get(reader).unwrap().links.is_empty());
        tree.execute_links();
        assert!(tree.take_dirty());
        tree.save_user_components().unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().links_unparked, 2);
        let changed = tree.execute_links();
        assert_eq!(tree.collect_channel_writes(&changed), vec![(360, 1.0)]);
        assert_eq!(out_of(&tree, reader), SlotValue::Float(21.0));
        assert_eq!(tree.get(writer).unwrap().links.len(), 1);
    }

    #[test]
    fn a_link_drawn_while_another_waited_stands_when_that_one_returns() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        // The reader is fed by 1113; start without 1113, so that link waits.
        let (list, reader, writer) = save_reader_and_writer(&path);
        let mut tree = tree_at(&list[..1], &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().parked_total, 1);
        // Meanwhile the operator feeds the reader from the writer.
        assert!(tree.add_link(writer, 1, reader, 1));
        tree.save_user_components().unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        // One source on the slot: the one drawn later.
        let incoming: Vec<&Link> = tree
            .get(reader)
            .unwrap()
            .links
            .iter()
            .filter(|l| l.to_comp == reader && l.to_slot == 1)
            .collect();
        assert_eq!(incoming.len(), 1);
        assert_eq!(incoming[0].from_comp, writer);
        assert_eq!(tree.last_load().links_unparked, 0);
        assert_eq!(tree.last_load().links_dropped, 1);
        assert_eq!(tree.last_load().parked_total, 0);
        tree.execute_links();
        assert_eq!(out_of(&tree, reader), SlotValue::Float(1.0));
    }

    #[test]
    fn hand_written_parked_links_that_no_save_writes_are_dropped() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, _) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["parked_links"] = serde_json::json!([
            // no channel end; both ends on channels
            {"from_comp": 0, "from_slot": 0, "to_comp": 1, "to_slot": 0},
            {"from_comp": 0, "from_slot": 6, "to_comp": 0, "to_slot": 6,
             "from_channel": 1113, "to_channel": 360},
            // its component is not in the file
            {"from_comp": 0, "from_slot": 6, "to_comp": 5000, "to_slot": 1,
             "from_channel": 1113}
        ]);
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut tree = tree_at(&list, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        assert_eq!(tree.last_load().links_dropped, 3);
        assert_eq!(tree.last_load().links_unparked, 0);
        assert_eq!(tree.last_load().parked_total, 0);
        assert!(tree.get(0).unwrap().links.is_empty());
        assert_eq!(tree.get(reader).unwrap().links.len(), 1);
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn parked_entries_no_save_writes_are_dropped_while_their_channel_is_missing_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, _, _) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["parked_links"] = serde_json::json!([
            // both ends on channels, neither there
            {"from_comp": 0, "from_slot": 6, "to_comp": 0, "to_slot": 6,
             "from_channel": 9001, "to_channel": 9002},
            // a missing channel and a component that is not of the file
            {"from_comp": 0, "from_slot": 6, "to_comp": CONTROL_FOLDER_COMP_ID, "to_slot": 1,
             "from_channel": 9001}
        ]);
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().links_dropped, 2);
        assert_eq!(tree.last_load().parked_total, 0);
        tree.save_user_components().unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved
            .get("parked_links")
            .and_then(|p| p.as_array())
            .is_none_or(|p| p.is_empty()));
    }

    #[test]
    fn a_returning_link_the_file_cannot_vouch_for_meets_the_same_rules() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["parked_links"] = serde_json::json!([
            // the reader's input has its source already
            {"from_comp": 0, "from_slot": 7, "to_comp": reader, "to_slot": 1,
             "from_channel": 1113, "unverified": true},
            // fine: waits on the writer only, marked
            {"from_comp": writer, "from_slot": 1, "to_comp": 0, "to_slot": 7,
             "to_channel": 1113, "unverified": true}
        ]);
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().links_dropped, 1);
        assert_eq!(tree.last_load().links_unparked, 1);
        assert_eq!(tree.last_load().links_unverified, 1);
        let c1113 = CHANNEL_COMP_BASE + 1;
        let kept = Link {
            from_comp: writer,
            from_slot: 1,
            to_comp: c1113,
            to_slot: 7,
        };
        assert!(tree.get(writer).unwrap().links.contains(&kept));
        assert!(!tree.get(c1113).unwrap().links.contains(&kept));
        assert_eq!(tree.get(reader).unwrap().links.len(), 1);
    }

    #[test]
    fn a_returning_link_yields_to_a_marked_link_on_the_same_channel_slot() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // First the marked one, on the writer only; then one that the file
        // vouches for, onto the same slot of the same channel component.
        json["parked_links"] = serde_json::json!([
            {"from_comp": writer, "from_slot": 1, "to_comp": 0, "to_slot": 7,
             "to_channel": 1113, "unverified": true},
            {"from_comp": reader, "from_slot": 1, "to_comp": 0, "to_slot": 7,
             "to_channel": 1113}
        ]);
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().links_unparked, 1);
        assert_eq!(tree.last_load().links_dropped, 1);
        let c1113 = CHANNEL_COMP_BASE + 1;
        let onto_slot = tree
            .comp_ids()
            .into_iter()
            .flat_map(|id| tree.get(id).unwrap().links.clone())
            .filter(|l| l.to_comp == c1113 && l.to_slot == 7)
            .collect::<HashSet<Link>>();
        assert_eq!(onto_slot.len(), 1);
    }

    #[test]
    fn a_copy_that_cannot_be_made_leaves_the_file_and_the_older_copies_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, _, _) = save_reader_and_writer(&path);
        let original = std::fs::read_to_string(&path).unwrap();
        std::fs::write(format!("{path}.bak"), "older").unwrap();
        std::fs::write(format!("{path}.bak.1"), "oldest").unwrap();
        // The copy has nowhere to go.
        std::fs::create_dir(format!("{path}.bak.tmp")).unwrap();

        // A start without channels would rewrite the file.
        let mut tree = tree_at(&list[..1], &path);
        tree.load_user_components().unwrap();
        assert!(tree.last_load().differs_from_file());
        assert!(!tree.take_dirty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak")).unwrap(),
            "older"
        );
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak.1")).unwrap(),
            "oldest"
        );
    }

    #[test]
    fn the_copy_before_the_last_one_is_kept_too() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, _, _) = save_reader_and_writer(&path);
        let original = std::fs::read_to_string(&path).unwrap();

        // A start without channels, then one with them: two rewrites.
        let mut tree = tree_at(&[], &path);
        tree.load_user_components().unwrap();
        tree.save_user_components().unwrap();
        let parked = std::fs::read_to_string(&path).unwrap();
        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();

        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak")).unwrap(),
            parked
        );
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak.1")).unwrap(),
            original
        );
    }

    #[test]
    fn a_parked_link_goes_with_its_component_when_that_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, _, writer) = save_reader_and_writer(&path);
        let mut tree = tree_at(&list[1..], &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().parked_total, 1);
        tree.remove(writer);
        tree.save_user_components().unwrap();

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.last_load().parked_total, 0);
        assert_eq!(tree.last_load().links_unparked, 0);
        assert!(tree.get(CHANNEL_COMP_BASE).unwrap().links.is_empty());
    }

    #[test]
    fn a_moved_component_gets_a_free_id_even_when_the_file_s_counter_is_at_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (mut list, reader, _) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        json["next_comp_id"] = serde_json::json!(65535);
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();
        list.push(chan(2000, "In", 5.0));

        let mut tree = tree_at(&list, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        assert_eq!(tree.last_load().components_dropped, 0);
        let new_reader = id_named(&tree, "reader");
        assert_eq!(tree.last_load().moved, vec![(reader, new_reader)]);
        assert!(!tree.is_channel_comp(new_reader));
        assert_eq!(chan_comp(&tree, reader).0, SlotValue::Int(2000));
    }

    #[test]
    fn a_parent_that_is_gone_puts_the_component_under_the_control_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, _) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        // Hung under the component of channel 360, which then goes.
        for comp in json["components"].as_array_mut().unwrap() {
            if comp["comp_id"] == serde_json::json!(reader) {
                comp["parent_id"] = serde_json::json!(CHANNEL_COMP_BASE);
            }
        }
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut tree = tree_at(&list[1..], &path);
        tree.load_user_components().unwrap();
        assert_eq!(tree.get(reader).unwrap().parent_id, CONTROL_FOLDER_COMP_ID);
        assert_eq!(tree.last_load().reparented, 1);
        // The channel component that has that id now got no child.
        assert!(tree.get(CHANNEL_COMP_BASE).unwrap().children.is_empty());
    }

    /// Rewrite the saved file the way a version before the channel record wrote it.
    fn strip_channel_record(path: &str) {
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let map = json.as_object_mut().unwrap();
        assert!(map.remove("channel_comps").is_some());
        map.remove("unverified_links");
        std::fs::write(path, serde_json::to_string_pretty(&json).unwrap()).unwrap();
    }

    #[test]
    fn a_file_without_the_channel_record_loads_and_its_channel_links_are_not_revived() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);
        strip_channel_record(&path);

        let mut tree = tree_at(&list, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        // As before this version: the link into the channel does nothing,
        // the link out of it works from its copy on the reader.
        let changed = tree.execute_links();
        assert!(tree.collect_channel_writes(&changed).is_empty());
        assert_eq!(out_of(&tree, reader), SlotValue::Float(21.0));
        assert_eq!(tree.last_load().links_unverified, 2);
        assert_eq!(tree.last_load().links_restored, 0);
        assert!(!tree.last_load().differs_from_file());
        assert!(!tree.take_dirty());

        // Saving records the channels but not a promise about those links.
        tree.save_user_components().unwrap();
        let mut second = tree_at(&list, &path);
        second.load_user_components().unwrap();
        assert_eq!(second.last_load().links_unverified, 2);
        assert_eq!(second.last_load().links_restored, 0);
        let changed = second.execute_links();
        assert!(second.collect_channel_writes(&changed).is_empty());

        // Drawing the link again makes it a known one.
        assert!(second.remove_link(writer, 1, CHANNEL_COMP_BASE, 6));
        assert!(second.add_link(writer, 1, CHANNEL_COMP_BASE, 6));
        second.save_user_components().unwrap();
        let mut third = tree_at(&list, &path);
        third.load_user_components().unwrap();
        assert_eq!(third.last_load().links_unverified, 1);
        let changed = third.execute_links();
        assert_eq!(third.collect_channel_writes(&changed), vec![(360, 1.0)]);
    }

    #[test]
    fn a_file_without_the_channel_record_still_has_its_colliding_components_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (mut list, reader, _) = save_reader_and_writer(&path);
        strip_channel_record(&path);
        list.push(chan(2000, "In", 5.0));

        let mut tree = tree_at(&list, &path);
        tree.load_user_components().unwrap();
        assert_eq!(chan_comp(&tree, reader).0, SlotValue::Int(2000));
        let new_reader = id_named(&tree, "reader");
        assert!(!tree.is_channel_comp(new_reader));
        assert_eq!(tree.last_load().moved, vec![(reader, new_reader)]);
        assert_eq!(tree.last_load().links_unverified, 2);
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn a_damaged_file_is_loaded_without_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = persist_file(&dir);
        let (list, reader, writer) = save_reader_and_writer(&path);
        let mut json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        {
            let comps = json["components"].as_array_mut().unwrap();
            // The first component twice, a parent that is nothing, a link
            // to itself, and a link from an id that was nothing at save time
            // but is inside the channel range of a larger start.
            let twin = comps[0].clone();
            comps.push(twin);
            comps[1]["parent_id"] = serde_json::json!(40000);
            let me = comps[1]["comp_id"].clone();
            let links = comps[1]["links"].as_array_mut().unwrap();
            links.push(
                serde_json::json!({"from_comp": me, "from_slot": 1, "to_comp": me, "to_slot": 1}),
            );
            links.push(
                serde_json::json!({"from_comp": 104, "from_slot": 6, "to_comp": me, "to_slot": 1}),
            );
            json["user_added_ids"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!(65535));
            json["channel_comps"]
                .as_array_mut()
                .unwrap()
                .push(serde_json::json!({"comp_id": 100, "channel": 999}));
        }
        std::fs::write(&path, serde_json::to_string(&json).unwrap()).unwrap();

        let mut bigger = list.clone();
        for id in [3000, 3001, 3002] {
            bigger.push(chan(id, "In", 1.0));
        }
        let mut tree = tree_at(&bigger, &path);
        assert_eq!(tree.load_user_components().unwrap(), 2);
        assert_eq!(tree.last_load().components_dropped, 1);
        assert_eq!(tree.last_load().links_dropped, 1);
        // The second entry for component 100 is not believed.
        assert_eq!(tree.last_load().record_entries_ignored, 1);
        // An id in the user list without a component is no user component.
        assert!(!tree.is_user_added(65535));
        let (new_reader, new_writer) = (id_named(&tree, "reader"), id_named(&tree, "writer"));
        assert_ne!((new_reader, new_writer), (reader, writer));
        // No link names channel component 104 (channel 3002).
        for id in [new_reader, new_writer] {
            assert!(tree
                .get(id)
                .unwrap()
                .links
                .iter()
                .all(|l| l.from_comp != 104 && l.to_comp != 104));
        }
        tree.execute_links();
        tree.execute_components();
    }

    #[test]
    fn a_file_from_this_version_is_read_as_before_by_its_fields() {
        // The two new fields are optional: a file with only the old ones parses.
        let old = r#"{"components":[],"user_added_ids":[],"next_comp_id":7}"#;
        let data: PersistData = serde_json::from_str(old).unwrap();
        assert!(data.channel_comps.is_none());
        assert!(data.unverified_links.is_empty());
    }

    // ---- Save/Hibernate invoke tests ----

    #[test]
    fn invoke_save_action_on_app_calls_persist() {
        // Invoke "save" on comp 0 (App) should trigger save_user_components.
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());

        // Add a user component so save has something to write
        let id1 = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id1,
            parent_id: 6,
            name: "saveTest".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(42.0),
                },
                VirtualSlot {
                    name: "save".into(),
                    type_id: 4,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id1);

        // Build invoke request: comp_id=0, slot_id for "save" action
        // App comp (0) has slots; we need to find a slot named "save".
        // For simplicity, invoke on the user comp that has a "save" slot at index 2.
        let mut payload = Vec::new();
        payload.extend_from_slice(&id1.to_be_bytes()); // comp_id
        payload.push(2); // slot_id = index 2 ("save")
        let req = SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 99,
            payload,
        };
        let resp = handle_invoke(&req, &mut tree);

        // Should succeed
        assert_ne!(resp.cmd, b'!', "invoke save should not return error");
        // Persistence file should exist
        assert!(
            persist_path.exists(),
            "save action should create persistence file"
        );
    }

    #[test]
    fn invoke_hibernate_action_persists() {
        // Invoke "hibernate" should also trigger save_user_components.
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_components.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());

        let id1 = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id1,
            parent_id: 6,
            name: "hibTest".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(10.0),
                },
                VirtualSlot {
                    name: "hibernate".into(),
                    type_id: 4,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id1);

        let mut payload = Vec::new();
        payload.extend_from_slice(&id1.to_be_bytes()); // comp_id
        payload.push(2); // slot_id = index 2 ("hibernate")
        let req = SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 98,
            payload,
        };
        let resp = handle_invoke(&req, &mut tree);

        assert_ne!(resp.cmd, b'!', "invoke hibernate should not return error");
        assert!(
            persist_path.exists(),
            "hibernate action should create persistence file"
        );
    }

    // ---- Manifest slot inheritance tests ----

    #[test]
    fn manifest_inherit_add4_from_add2_gets_6_slots() {
        // Add4 (base=control::Add2) should inherit Add2's slots (meta, out, in1, in2)
        // plus its own (in3, in4) = 6 total.
        let xml_control = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="3" name="Add2" sizeof="64" base="sys::Component">
  <slot id="0" name="out" type="float" flags="r"/>
  <slot id="1" name="in1" type="float" flags="c"/>
  <slot id="2" name="in2" type="float" flags="c"/>
</type>
<type id="49" name="Add4" sizeof="80" base="control::Add2">
  <slot id="0" name="in3" type="float" flags="c"/>
  <slot id="1" name="in4" type="float" flags="c"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        db.parse_kit_manifest(xml_control, 2); // kit_index=2 for control

        let slots = db.get_slots(2, 49).expect("Add4 should be in manifest");
        assert_eq!(
            slots.len(),
            6,
            "Add4 should have 6 slots: meta, out, in1, in2, in3, in4"
        );
        assert_eq!(slots[0].name, "meta");
        assert_eq!(slots[1].name, "out");
        assert_eq!(slots[2].name, "in1");
        assert_eq!(slots[3].name, "in2");
        assert_eq!(slots[4].name, "in3");
        assert_eq!(slots[5].name, "in4");
    }

    #[test]
    fn manifest_inherit_sub4_from_sub2() {
        // Sub4 (base=control::Sub2) inherits Sub2's slots.
        let xml_control = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="37" name="Sub2" sizeof="64" base="sys::Component">
  <slot id="0" name="out" type="float" flags="r"/>
  <slot id="1" name="in1" type="float" flags="c"/>
  <slot id="2" name="in2" type="float" flags="c"/>
</type>
<type id="50" name="Sub4" sizeof="80" base="control::Sub2">
  <slot id="0" name="in3" type="float" flags="c"/>
  <slot id="1" name="in4" type="float" flags="c"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        db.parse_kit_manifest(xml_control, 2);

        let slots = db.get_slots(2, 50).expect("Sub4 should be in manifest");
        assert_eq!(
            slots.len(),
            6,
            "Sub4 should have 6 slots: meta, out, in1, in2, in3, in4"
        );
        assert_eq!(slots[0].name, "meta");
        assert_eq!(slots[1].name, "out");
        assert_eq!(slots[2].name, "in1");
        assert_eq!(slots[3].name, "in2");
        assert_eq!(slots[4].name, "in3");
        assert_eq!(slots[5].name, "in4");
    }

    #[test]
    fn manifest_type_with_sys_component_base_gets_meta_prepended() {
        // A type with base="sys::Component" and no meta in its own slots
        // should get meta prepended.
        let xml = r#"<?xml version='1.0'?>
<kitManifest name="control" checksum="808b7db3" version="1.2.28">
<type id="99" name="CustomComp" sizeof="32" base="sys::Component">
  <slot id="0" name="value" type="float" flags="c"/>
</type>
</kitManifest>"#;

        let mut db = ManifestDb::new();
        db.parse_kit_manifest(xml, 2);

        let slots = db
            .get_slots(2, 99)
            .expect("CustomComp should be in manifest");
        assert!(slots.len() >= 2, "should have at least meta + value");
        assert_eq!(slots[0].name, "meta", "meta should be prepended");
        assert_eq!(slots[1].name, "value");
    }

    // ---- collect_channel_writes additional edge-case tests ----

    #[test]
    fn collect_channel_writes_double_value_coerced() {
        // Channel comp with Double value in slot 6 should still produce a write.
        let mut tree = ComponentTree::new();
        let mut ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 0.0);
        ch.slots[6].value = SlotValue::Double(99.9);
        ch.slots[6].type_id = SoxValueType::Double as u8;
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "src", 99.9);
        tree.add(src);
        tree.add_link(200, 1, CHANNEL_COMP_BASE, 6);

        let writes = tree.collect_channel_writes(&[CHANNEL_COMP_BASE]);
        assert_eq!(writes.len(), 1);
        assert!(
            (writes[0].1 - 99.9).abs() < 0.001,
            "Double should coerce to f64"
        );
    }

    #[test]
    fn collect_channel_writes_int_value_coerced() {
        // Channel comp with Int value in slot 6 should coerce to f64.
        let mut tree = ComponentTree::new();
        let mut ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 0.0);
        ch.slots[6].value = SlotValue::Int(42);
        ch.slots[6].type_id = SoxValueType::Int as u8;
        tree.add(ch);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;

        let src = make_source_comp(200, 6, "src", 42.0);
        tree.add(src);
        tree.add_link(200, 1, CHANNEL_COMP_BASE, 6);

        let writes = tree.collect_channel_writes(&[CHANNEL_COMP_BASE]);
        assert_eq!(writes.len(), 1);
        assert!(
            (writes[0].1 - 42.0).abs() < 0.001,
            "Int should coerce to f64"
        );
    }

    // ---- Persistence round-trip with links ----

    #[test]
    fn persist_round_trip_with_links_preserved() {
        // Create comps with links, save, load into new tree — verify links survive.
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_links.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());

        // Add a ConstFloat source
        let src_id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: src_id,
            parent_id: 6,
            name: "linkSrc".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(55.5),
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(src_id);

        // Add an Add2 target
        let tgt_id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: tgt_id,
            parent_id: 6,
            name: "linkTgt".into(),
            type_name: "control::Add2".into(),
            kit_id: 2,
            type_id: 3,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: 1,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in1".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
                VirtualSlot {
                    name: "in2".into(),
                    type_id: 6,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(tgt_id);

        // Wire: src.out(1) -> tgt.in1(2)
        tree.add_link(src_id, 1, tgt_id, 2);
        // Wire: src.out(1) -> tgt.in2(3) (second link)
        tree.add_link(src_id, 1, tgt_id, 3);
        tree.mark_dirty();

        // Save
        tree.save_user_components().expect("save should succeed");

        // Load into a fresh tree
        let mut tree2 = ComponentTree::from_channels(&channels);
        tree2.set_persist_path(persist_str);
        let loaded = tree2.load_user_components().expect("load should succeed");
        assert_eq!(loaded, 2);

        // Verify source component
        let src_loaded = tree2.get(src_id).expect("source should exist");
        assert_eq!(src_loaded.name, "linkSrc");
        assert_eq!(src_loaded.slots[1].value, SlotValue::Float(55.5));

        // Verify target component has links restored
        let tgt_loaded = tree2.get(tgt_id).expect("target should exist");
        assert_eq!(tgt_loaded.name, "linkTgt");
        assert!(
            tgt_loaded.links.len() >= 2,
            "target should have 2 links, got {}",
            tgt_loaded.links.len()
        );

        // Check specific link details
        let link1 = tgt_loaded.links.iter().find(|l| l.to_slot == 2);
        assert!(link1.is_some(), "link to in1 (slot 2) should exist");
        let link1 = link1.unwrap();
        assert_eq!(link1.from_comp, src_id);
        assert_eq!(link1.from_slot, 1);

        let link2 = tgt_loaded.links.iter().find(|l| l.to_slot == 3);
        assert!(link2.is_some(), "link to in2 (slot 3) should exist");
        let link2 = link2.unwrap();
        assert_eq!(link2.from_comp, src_id);
        assert_eq!(link2.from_slot, 1);

        // Verify user_added_ids restored
        assert!(tree2.is_user_added(src_id));
        assert!(tree2.is_user_added(tgt_id));

        // Verify execute_links works after load (links are functional, not just serialized)
        let changed = tree2.execute_links();
        // src.out(55.5) should propagate to tgt.in1 and tgt.in2
        let tgt_after = tree2.get(tgt_id).unwrap();
        match &tgt_after.slots[2].value {
            SlotValue::Float(v) => assert!(
                (*v - 55.5).abs() < 0.001,
                "in1 should be 55.5 after link exec"
            ),
            other => panic!("expected Float for in1, got {other:?}"),
        }
        match &tgt_after.slots[3].value {
            SlotValue::Float(v) => assert!(
                (*v - 55.5).abs() < 0.001,
                "in2 should be 55.5 after link exec"
            ),
            other => panic!("expected Float for in2, got {other:?}"),
        }
        assert!(
            changed.contains(&tgt_id),
            "target should be in changed list after link exec"
        );
    }

    /// Deterministic pseudo-random bytes (no extra dependency, same run every time).
    fn sweep_rng(seed: &mut u64) -> u64 {
        *seed = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        *seed >> 33
    }

    /// A SOX request for `cmd` with a random payload. The first payload
    /// bytes lean toward small component ids so handlers get past lookup.
    fn sweep_request(cmd: u8, seed: &mut u64) -> Vec<u8> {
        let len = (sweep_rng(seed) % 48) as usize;
        let mut data = vec![cmd, (sweep_rng(seed) % 250) as u8];
        for i in 0..len {
            let r = sweep_rng(seed);
            data.push(match (i, r % 6) {
                (0, _) => 0,
                (1, _) => (r % 24) as u8,
                (_, 0) => 0,
                (_, 1) => 0xFF,
                _ => (r >> 8) as u8,
            });
        }
        data
    }

    /// Commands swept for panics. File transfer (f/g/h/…) is left out: it
    /// writes to disk and keeps global state (R-15).
    const SWEPT_CMDS: &[u8] = b"vycrlsuwiadno";

    #[test]
    fn sox_handlers_never_panic_on_random_payloads() {
        // R-4: a panic in a SOX handler aborts the process in release.
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist = dir.path().join("sweep.json").to_string_lossy().into_owned();
        let channels = sample_channels();
        let mut seed = 0x5EED_u64;
        let mut failures = Vec::new();

        // Fresh tree per request: every handler sees the same starting state.
        for &cmd in SWEPT_CMDS {
            for _ in 0..600 {
                let data = sweep_request(cmd, &mut seed);
                let Some(req) = SoxRequest::parse(&data) else {
                    continue;
                };
                let (chans, path) = (channels.clone(), persist.clone());
                let res = std::panic::catch_unwind(move || {
                    let mut tree = ComponentTree::from_channels(&chans);
                    tree.set_persist_path(path);
                    let mut subs = SubscriptionManager::new();
                    let _ = handle_sox_request(&req, &mut tree, &mut subs, 1);
                });
                if res.is_err() {
                    failures.push(format!("fresh {data:02x?}"));
                }
            }
        }

        // One tree across all requests: adds, links and renames build up
        // state that later requests run into.
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist);
        let mut subs = SubscriptionManager::new();
        for _ in 0..12_000 {
            let cmd = SWEPT_CMDS[(sweep_rng(&mut seed) % SWEPT_CMDS.len() as u64) as usize];
            let data = sweep_request(cmd, &mut seed);
            let Some(req) = SoxRequest::parse(&data) else {
                continue;
            };
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _ = handle_sox_request(&req, &mut tree, &mut subs, 1);
            }));
            if res.is_err() {
                failures.push(format!("stateful {data:02x?}"));
                break; // the tree may be half-updated after a panic
            }
        }

        assert!(
            failures.is_empty(),
            "{} panics, first: {:?}",
            failures.len(),
            failures.first()
        );
    }

    #[test]
    fn persist_writes_only_names_still_in_use() {
        // Renames used to leave every old name in the table and the
        // persistence file, so a full table survived restarts (R-47).
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_names.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "oldName".into(),
            type_name: "Test".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        for n in ["tmpA", "tmpB", "newName"] {
            assert!(tree.rename(id, n.into()));
        }
        assert!(tree.name_table.contains("oldName"));
        tree.save_user_components().expect("save");

        let json = std::fs::read_to_string(&persist_path).expect("read persist file");
        let data: PersistData = serde_json::from_str(&json).expect("parse");
        assert!(data.name_table.contains(&"newName".to_string()));
        for stale in ["oldName", "tmpA", "tmpB"] {
            assert!(!data.name_table.contains(&stale.to_string()), "{stale}");
        }

        let mut tree2 = ComponentTree::from_channels(&channels);
        tree2.set_persist_path(persist_str);
        tree2.load_user_components().expect("load");
        assert!(tree2.name_table.contains("newName"));
        assert!(!tree2.name_table.contains("oldName"));
    }

    #[test]
    fn full_name_table_does_not_block_rename_or_add() {
        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        // A one-name table: intern one name to fill it, then every new
        // name is refused.
        tree.name_table = super::super::name_intern::NameInternTable::with_limit(1);
        assert!(tree.name_table.intern("filler").is_valid());

        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "addedWhenFull".into(),
            type_name: "Test".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        assert!(tree.rename(id, "renamedWhenFull".into()));
        assert_eq!(
            tree.get(id).map(|c| c.name.as_str()),
            Some("renamedWhenFull")
        );
        // The filler belongs to no component, so it was dropped for the new name.
        assert!(tree.name_table.contains("renamedWhenFull"));
        assert!(!tree.name_table.contains("filler"));
        assert_eq!(tree.name_table.len(), 1);
    }

    #[test]
    fn rename_flood_keeps_the_table_to_names_in_use() {
        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "flood".into(),
            type_name: "Test".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        let live = tree.live_names().len();
        tree.name_table = super::super::name_intern::NameInternTable::with_limit(live + 5);
        for comp in tree.components.values() {
            tree.name_table.intern(&comp.name);
        }
        for i in 0..100 {
            assert!(tree.rename(id, format!("flood{i}")));
        }
        assert!(tree.name_table.contains("flood99"));
        assert!(tree.name_table.len() <= live + 5);
    }

    #[test]
    fn loading_an_old_full_name_table_keeps_component_names() {
        // Files saved before S-26 list every name ever used. Loading one
        // into a full table must not crowd out the live components.
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_names.json");
        let persist_str = persist_path.to_str().unwrap().to_string();
        let channels = sample_channels();

        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: 6,
            name: "liveComp".into(),
            type_name: "Test".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        tree.save_user_components().expect("save");
        let json = std::fs::read_to_string(&persist_path).expect("read");
        let mut data: PersistData = serde_json::from_str(&json).expect("parse");
        data.name_table = (0..200).map(|i| format!("stale{i}")).collect();
        std::fs::write(&persist_path, serde_json::to_string(&data).unwrap()).unwrap();

        let mut tree2 = ComponentTree::from_channels(&channels);
        let builtin = tree2.live_names().len();
        tree2.name_table = super::super::name_intern::NameInternTable::with_limit(builtin + 50);
        for comp in tree2.components.values() {
            tree2.name_table.intern(&comp.name);
        }
        tree2.set_persist_path(persist_str);
        tree2.load_user_components().expect("load");
        assert!(tree2.name_table.contains("liveComp"));
        assert_eq!(tree2.get(id).map(|c| c.name.as_str()), Some("liveComp"));
    }

    #[test]
    fn persist_name_table_round_trip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_names.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str.clone());

        // Add a user component (its name gets interned)
        let id1 = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id1,
            parent_id: 6,
            name: "nameTest".into(),
            type_name: "Test".into(),
            kit_id: 2,
            type_id: 14,
            children: Vec::new(),
            slots: vec![VirtualSlot {
                name: "out".into(),
                type_id: SoxValueType::Float as u8,
                flags: SLOT_FLAG_CONFIG,
                value: SlotValue::Float(1.0),
            }],
            links: Vec::new(),
        });
        tree.mark_user_added(id1);
        tree.mark_dirty();

        // Verify the name is interned
        assert!(tree.name_table.contains("nameTest"));
        let original_count = tree.name_table.len();

        // Save (includes name_table)
        tree.save_user_components().expect("save should succeed");

        // Verify the persisted JSON contains name_table
        let json = std::fs::read_to_string(&persist_path).expect("read persist file");
        let data: PersistData = serde_json::from_str(&json).expect("parse");
        assert!(
            !data.name_table.is_empty(),
            "name_table should be non-empty in persistence"
        );
        assert!(data.name_table.contains(&"nameTest".to_string()));

        // Load into a fresh tree
        let mut tree2 = ComponentTree::from_channels(&channels);
        tree2.set_persist_path(persist_str);
        tree2.load_user_components().expect("load should succeed");

        // Verify name_table restored
        assert!(
            tree2.name_table.contains("nameTest"),
            "name should be re-interned from persistence"
        );
        assert!(
            tree2.name_table.len() >= original_count,
            "restored name table should have at least as many entries"
        );
    }

    #[test]
    fn persist_backward_compat_no_name_table() {
        // Verify that old persistence files without name_table still load correctly
        let dir = tempfile::tempdir().expect("tmpdir");
        let persist_path = dir.path().join("sox_old.json");
        let persist_str = persist_path.to_str().unwrap().to_string();

        // Write old-format JSON (no name_table field)
        let old_json = r#"{
            "components": [],
            "user_added_ids": [],
            "next_comp_id": 100
        }"#;
        std::fs::write(&persist_path, old_json).expect("write old json");

        let channels = sample_channels();
        let mut tree = ComponentTree::from_channels(&channels);
        tree.set_persist_path(persist_str);

        // Should load without error — name_table defaults to empty
        let loaded = tree
            .load_user_components()
            .expect("load should succeed with old format");
        assert_eq!(loaded, 0);
    }

    // ── Name validation tests ──────────────────────────────

    #[test]
    fn validate_sox_name_valid() {
        assert!(validate_sox_name("myComp").is_none());
        assert!(validate_sox_name("a").is_none());
        assert!(validate_sox_name("comp_1").is_none());
        assert!(validate_sox_name("Add2").is_none());
        assert!(validate_sox_name("A").is_none());
    }

    #[test]
    fn validate_sox_name_empty() {
        assert_eq!(validate_sox_name(""), Some("name cannot be empty"));
    }

    #[test]
    fn validate_sox_name_too_long() {
        let long = "a".repeat(32);
        assert_eq!(
            validate_sox_name(&long),
            Some("name too long (max 31 chars)")
        );
        // Exactly 31 should be fine
        let exact = "a".repeat(31);
        assert!(validate_sox_name(&exact).is_none());
    }

    #[test]
    fn validate_sox_name_starts_digit() {
        assert_eq!(
            validate_sox_name("1comp"),
            Some("name must start with a letter")
        );
    }

    #[test]
    fn validate_sox_name_starts_underscore() {
        assert_eq!(
            validate_sox_name("_comp"),
            Some("name must start with a letter")
        );
    }

    #[test]
    fn validate_sox_name_special_chars() {
        assert_eq!(
            validate_sox_name("my-comp"),
            Some("name can only contain letters, numbers, and underscores")
        );
        assert_eq!(
            validate_sox_name("my comp"),
            Some("name can only contain letters, numbers, and underscores")
        );
    }

    #[test]
    fn sox_rename_rejects_invalid_name() {
        let mut tree = ComponentTree::new();
        // Add a user component to rename
        let comp = VirtualComponent {
            comp_id: 100,
            parent_id: 0,
            name: "validName".to_string(),
            type_name: "test::Comp".to_string(),
            kit_id: 0,
            type_id: 0,
            children: Vec::new(),
            slots: Vec::new(),
            links: Vec::new(),
        };
        tree.add(comp);

        // Try renaming with invalid name (starts with digit)
        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes()); // comp_id
        payload.extend_from_slice(b"1bad\0"); // invalid name
        let req = SoxRequest {
            cmd: SoxCmd::Rename,
            req_id: 1,
            payload,
        };
        let resp = handle_rename(&req, &mut tree);
        // Should fail — response cmd should be error ('!')
        assert_ne!(
            resp.payload.first().copied(),
            Some(b'R'),
            "rename with digit-first name should be rejected"
        );
    }

    #[test]
    fn sox_add_rejects_invalid_name() {
        let mut tree = ComponentTree::new();

        // Try adding with name that has special chars
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u16.to_be_bytes()); // parent_id = root
        payload.push(0); // kit_id
        payload.push(0); // type_id
        payload.extend_from_slice(b"bad-name\0"); // invalid name (hyphen)
        let req = SoxRequest {
            cmd: SoxCmd::Add,
            req_id: 1,
            payload,
        };
        let resp = handle_add(&req, &mut tree);
        // Should fail — response should not contain a new comp ID
        assert_ne!(
            resp.payload.first().copied(),
            Some(b'A'),
            "add with hyphenated name should be rejected"
        );
    }

    // ═══════════════════════════════════════════════════════════
    // readComp what='d' (dynamic tags extension) tests
    // ═══════════════════════════════════════════════════════════

    use crate::sox::dyn_slots::{DynSlotStore, DynValue};
    use crate::sox::DynSlotStoreHandle;

    fn make_dyn_store() -> DynSlotStoreHandle {
        Arc::new(std::sync::RwLock::new(DynSlotStore::with_defaults()))
    }

    #[test]
    fn handle_read_comp_dynamic_no_tags() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let store = make_dyn_store();

        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes()); // comp_id = first channel
        payload.push(b'd');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 1,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, Some(&store));

        assert_eq!(resp.cmd, b'C');
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(100)); // comp_id
        assert_eq!(r.read_u8(), Some(b'd')); // what echoed
        assert_eq!(r.read_u16(), Some(0)); // zero tags
        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn handle_read_comp_dynamic_no_store() {
        let tree = ComponentTree::from_channels(&sample_channels());

        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(b'd');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 2,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, None);

        assert_eq!(resp.cmd, b'C');
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(100));
        assert_eq!(r.read_u8(), Some(b'd'));
        assert_eq!(r.read_u16(), Some(0)); // zero tags when no store
    }

    #[test]
    fn handle_read_comp_dynamic_with_tags() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let store = make_dyn_store();

        // Set some tags on comp 100
        {
            let mut s = store.write().unwrap();
            s.set(100, "modbusAddr".into(), DynValue::Int(40001))
                .unwrap();
            s.set(100, "point".into(), DynValue::Marker).unwrap();
            s.set(100, "enabled".into(), DynValue::Bool(true)).unwrap();
        }

        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(b'd');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 3,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, Some(&store));

        assert_eq!(resp.cmd, b'C');
        let mut r = SoxReader::new(&resp.payload);
        assert_eq!(r.read_u16(), Some(100)); // comp_id
        assert_eq!(r.read_u8(), Some(b'd')); // what
        let count = r.read_u16().unwrap();
        assert_eq!(count, 3); // three tags

        // Tags are sorted by key: enabled, modbusAddr, point
        // Tag 1: "enabled" Bool(true)
        assert_eq!(r.read_str(), Some("enabled".into()));
        assert_eq!(r.read_u8(), Some(2)); // type=Bool
        assert_eq!(r.read_u8(), Some(1)); // true

        // Tag 2: "modbusAddr" Int(40001)
        assert_eq!(r.read_str(), Some("modbusAddr".into()));
        assert_eq!(r.read_u8(), Some(3)); // type=Int
        assert_eq!(r.read_i32(), Some(40001));

        // Tag 3: "point" Marker
        assert_eq!(r.read_str(), Some("point".into()));
        assert_eq!(r.read_u8(), Some(1)); // type=Marker

        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn handle_read_comp_dynamic_all_value_types() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let store = make_dyn_store();

        {
            let mut s = store.write().unwrap();
            s.set(100, "a_null".into(), DynValue::Null).unwrap();
            s.set(100, "b_marker".into(), DynValue::Marker).unwrap();
            s.set(100, "c_bool".into(), DynValue::Bool(false)).unwrap();
            s.set(100, "d_int".into(), DynValue::Int(-42)).unwrap();
            s.set(100, "e_float".into(), DynValue::Float(3.14)).unwrap();
            s.set(100, "f_str".into(), DynValue::Str("hello".into()))
                .unwrap();
            s.set(100, "g_ref".into(), DynValue::Ref("@p:r:abc".into()))
                .unwrap();
        }

        let mut payload = Vec::new();
        payload.extend_from_slice(&100u16.to_be_bytes());
        payload.push(b'd');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 4,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, Some(&store));

        let mut r = SoxReader::new(&resp.payload);
        r.read_u16(); // comp_id
        r.read_u8(); // what

        let count = r.read_u16().unwrap();
        assert_eq!(count, 7);

        // Sorted by key: a_null, b_marker, c_bool, d_int, e_float, f_str, g_ref

        // a_null: type=0 (Null)
        assert_eq!(r.read_str(), Some("a_null".into()));
        assert_eq!(r.read_u8(), Some(0));

        // b_marker: type=1 (Marker)
        assert_eq!(r.read_str(), Some("b_marker".into()));
        assert_eq!(r.read_u8(), Some(1));

        // c_bool: type=2, val=0
        assert_eq!(r.read_str(), Some("c_bool".into()));
        assert_eq!(r.read_u8(), Some(2));
        assert_eq!(r.read_u8(), Some(0));

        // d_int: type=3, val=-42
        assert_eq!(r.read_str(), Some("d_int".into()));
        assert_eq!(r.read_u8(), Some(3));
        assert_eq!(r.read_i32(), Some(-42));

        // e_float: type=4, val=3.14
        assert_eq!(r.read_str(), Some("e_float".into()));
        assert_eq!(r.read_u8(), Some(4));
        let f = r.read_f32().unwrap();
        assert!((f - 3.14).abs() < 0.01);

        // f_str: type=5, val="hello"
        assert_eq!(r.read_str(), Some("f_str".into()));
        assert_eq!(r.read_u8(), Some(5));
        assert_eq!(r.read_str(), Some("hello".into()));

        // g_ref: type=6, val="@p:r:abc"
        assert_eq!(r.read_str(), Some("g_ref".into()));
        assert_eq!(r.read_u8(), Some(6));
        assert_eq!(r.read_str(), Some("@p:r:abc".into()));

        assert_eq!(r.remaining(), 0);
    }

    #[test]
    fn handle_read_comp_dynamic_unknown_comp() {
        let tree = ComponentTree::from_channels(&sample_channels());
        let store = make_dyn_store();

        let mut payload = Vec::new();
        payload.extend_from_slice(&999u16.to_be_bytes()); // nonexistent comp
        payload.push(b'd');
        let req = SoxRequest {
            cmd: SoxCmd::ReadComp,
            req_id: 5,
            payload,
        };
        let resp = handle_read_comp(&req, &tree, Some(&store));

        // Should return error (unknown comp)
        assert_eq!(resp.cmd, b'!');
    }

    // ── S-55: links to nothing, orphans, saved-file report ──

    fn s55_comp(comp_id: u16, parent_id: u16, slots: usize) -> VirtualComponent {
        VirtualComponent {
            comp_id,
            parent_id,
            name: format!("s55c{comp_id}"),
            type_name: "Test".into(),
            kit_id: 200,
            type_id: 1,
            children: vec![],
            slots: (0..slots)
                .map(|i| VirtualSlot {
                    name: format!("s{i}"),
                    type_id: SoxValueType::Float as u8,
                    flags: 0,
                    value: SlotValue::Float(0.0),
                })
                .collect(),
            links: vec![],
        }
    }

    fn s55_tree() -> ComponentTree {
        let mut manifest = ManifestDb::new();
        manifest.know_type_for_test(200, 1);
        let mut tree = ComponentTree::new_with_manifest(Arc::new(manifest));
        tree.add(s55_comp(0, NO_PARENT, 1));
        tree.add(s55_comp(300, 0, 3));
        tree.add(s55_comp(301, 0, 3));
        tree
    }

    #[test]
    fn try_add_link_names_each_reason() {
        let mut tree = s55_tree();
        assert_eq!(tree.try_add_link(300, 1, 999, 1), Err(LinkError::NotFound));
        assert_eq!(tree.try_add_link(999, 1, 301, 1), Err(LinkError::NotFound));
        assert_eq!(tree.try_add_link(300, 3, 301, 1), Err(LinkError::BadSlot));
        assert_eq!(tree.try_add_link(300, 1, 301, 3), Err(LinkError::BadSlot));
        assert_eq!(tree.try_add_link(300, 1, 301, 1), Ok(()));
        assert_eq!(tree.try_add_link(300, 1, 301, 1), Err(LinkError::Duplicate));
        assert_eq!(tree.try_add_link(301, 2, 300, 2), Err(LinkError::Cycle));
        // A refused link leaves nothing behind.
        assert_eq!(tree.get(300).unwrap().links.len(), 1);
        assert_eq!(tree.get(301).unwrap().links.len(), 1);
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn subtree_ids_of_a_missing_component_is_empty() {
        let tree = s55_tree();
        assert!(tree.subtree_ids(999).is_empty());
        assert_eq!(tree.subtree_ids(300), vec![300]);
        let mut all = tree.subtree_ids(0);
        all.sort_unstable();
        assert_eq!(all, vec![0, 300, 301]);
    }

    #[test]
    fn remove_subtree_of_a_missing_component_changes_nothing() {
        let mut tree = s55_tree();
        assert!(tree.remove_subtree(999).is_none());
        assert_eq!(tree.len(), 3);
    }

    #[test]
    fn integrity_report_counts_orphans_and_bad_links_once() {
        let mut tree = s55_tree();
        assert!(tree.add_link(300, 1, 301, 1));
        assert_eq!(tree.integrity_report(), IntegrityReport::default());

        // An orphan: its parent was never in the tree.
        tree.add(s55_comp(302, 777, 3));
        // A link to a component that is not there, and one to a slot past
        // the end; the second is stored on both of its ends.
        let gone = Link {
            from_comp: 300,
            from_slot: 1,
            to_comp: 888,
            to_slot: 1,
        };
        let bad_slot = Link {
            from_comp: 300,
            from_slot: 2,
            to_comp: 301,
            to_slot: 9,
        };
        tree.get_mut(300).unwrap().links.push(gone);
        tree.get_mut(300).unwrap().links.push(bad_slot.clone());
        tree.get_mut(301).unwrap().links.push(bad_slot);

        assert_eq!(
            tree.integrity_report(),
            IntegrityReport {
                orphans: 1,
                bad_links: 2
            }
        );
    }

    /// The UDP SOX delete takes the subtree and its links with it too.
    #[test]
    fn sox_delete_removes_the_subtree_and_its_links() {
        let mut tree = s55_tree();
        tree.add(s55_comp(310, 300, 3));
        tree.mark_user_added(300);
        tree.mark_user_added(310);
        assert!(tree.add_link(310, 1, 301, 1));

        let req = SoxRequest {
            cmd: SoxCmd::Delete,
            req_id: 1,
            payload: 300u16.to_be_bytes().to_vec(),
        };
        let _ = handle_delete(&req, &mut tree);

        assert!(tree.get(300).is_none());
        assert!(tree.get(310).is_none());
        assert!(!tree.is_user_added(310));
        assert!(tree.get(301).unwrap().links.is_empty());
        assert!(tree.dirty);
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    /// A tree whose channel component (id 100) feeds 301 and has the user
    /// component 310 below it. Nothing is waiting to be saved.
    fn tree_with_a_channel_component() -> ComponentTree {
        let mut tree = s55_tree();
        tree.add(s55_comp(CHANNEL_COMP_BASE, 0, 3));
        tree.channel_comp_end = CHANNEL_COMP_BASE + 1;
        tree.add(s55_comp(310, CHANNEL_COMP_BASE, 3));
        tree.mark_user_added(310);
        assert!(tree.add_link(CHANNEL_COMP_BASE, 1, 301, 1));
        let _ = tree.take_dirty();
        tree
    }

    /// What a refused delete has to leave behind.
    fn assert_channel_component_untouched(tree: &mut ComponentTree) {
        assert!(tree.get(CHANNEL_COMP_BASE).is_some(), "channel component");
        assert!(tree.get(310).is_some(), "the component below it");
        assert!(tree.is_user_added(310));
        assert_eq!(tree.get(301).unwrap().links.len(), 1, "the link it feeds");
        assert_eq!(tree.get(CHANNEL_COMP_BASE).unwrap().links.len(), 1);
        assert!(!tree.take_dirty(), "nothing to save after a refused delete");
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn delete_refusal_names_each_reason() {
        let mut tree = tree_with_a_channel_component();
        // System ids are refused whether or not the component exists.
        for id in 0..FIRST_USER_COMP_ID {
            assert_eq!(tree.delete_refusal(id), Some(DeleteRefusal::System));
        }
        assert_eq!(
            tree.delete_refusal(CHANNEL_COMP_BASE),
            Some(DeleteRefusal::Channel)
        );
        // User components, one of them below the channel component.
        assert_eq!(tree.delete_refusal(300), None);
        assert_eq!(tree.delete_refusal(310), None);
        // Missing ids are the caller's "not found", also inside the range.
        assert_eq!(tree.delete_refusal(999), None);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 2;
        assert_eq!(tree.delete_refusal(CHANNEL_COMP_BASE + 1), None);

        // A user component with a channel component below it.
        tree.add(s55_comp(320, 0, 3));
        tree.add(s55_comp(CHANNEL_COMP_BASE + 1, 320, 3));
        assert_eq!(tree.delete_refusal(320), Some(DeleteRefusal::HoldsChannel));
    }

    /// The first id after the channel range is a user component.
    #[test]
    fn the_component_after_the_channel_range_can_be_deleted() {
        let mut tree = tree_with_a_channel_component();
        let first_user = tree.channel_comp_end;
        tree.add(s55_comp(first_user, 0, 3));
        assert_eq!(tree.delete_refusal(first_user), None);
        assert!(tree.remove_subtree(first_user).is_some());
    }

    /// The UDP SOX delete leaves a channel component, its links and what
    /// is below it where they are.
    #[test]
    fn sox_delete_refuses_a_channel_component() {
        let mut tree = tree_with_a_channel_component();
        let req = SoxRequest {
            cmd: SoxCmd::Delete,
            req_id: 1,
            payload: CHANNEL_COMP_BASE.to_be_bytes().to_vec(),
        };
        let resp = handle_delete(&req, &mut tree);
        assert_eq!(resp.cmd, b'!');
        assert_channel_component_untouched(&mut tree);

        // The component below it is the user's and still goes.
        let req = SoxRequest {
            cmd: SoxCmd::Delete,
            req_id: 2,
            payload: 310u16.to_be_bytes().to_vec(),
        };
        let resp = handle_delete(&req, &mut tree);
        assert_ne!(resp.cmd, b'!');
        assert!(tree.get(310).is_none());
        assert!(tree.get(CHANNEL_COMP_BASE).is_some());
    }

    /// The tree as a start builds it from the engine's channels: every
    /// channel component is refused, the first and the last too, and so is
    /// the folder they hang under. The id after the range is the user's.
    #[test]
    fn no_component_of_a_tree_built_from_channels_can_be_deleted() {
        let mut tree = ComponentTree::from_channels(&[
            chan(2100, "In", 3.0),
            chan(1113, "In", 1.0),
            chan(1713, "Out", 2.0),
        ]);
        let end = tree.channel_comp_end;
        assert_eq!(end, CHANNEL_COMP_BASE + 3);
        let before = tree.len();
        let _ = tree.take_dirty();

        let delete = |tree: &mut ComponentTree, comp_id: u16| {
            let req = SoxRequest {
                cmd: SoxCmd::Delete,
                req_id: 1,
                payload: comp_id.to_be_bytes().to_vec(),
            };
            handle_delete(&req, tree).cmd
        };
        for comp_id in (CHANNEL_COMP_BASE..end).chain(0..FIRST_USER_COMP_ID) {
            assert_eq!(delete(&mut tree, comp_id), b'!', "component {comp_id}");
        }
        assert_eq!(tree.len(), before);
        assert!(!tree.take_dirty());

        tree.add(s55_comp(end, CONTROL_FOLDER_COMP_ID, 3));
        assert_ne!(delete(&mut tree, end), b'!');
        assert_eq!(tree.len(), before);
        assert!((CHANNEL_COMP_BASE..end).all(|id| tree.get(id).is_some()));
    }

    /// A system id keeps the answer this path has always given.
    #[test]
    fn sox_delete_still_refuses_a_system_component() {
        let mut tree = tree_with_a_channel_component();
        let req = SoxRequest {
            cmd: SoxCmd::Delete,
            req_id: 1,
            payload: 0u16.to_be_bytes().to_vec(),
        };
        let resp = handle_delete(&req, &mut tree);
        assert_eq!(resp.cmd, b'!');
        let bytes = resp.to_bytes();
        assert_eq!(
            &bytes[2..bytes.len() - 1],
            b"cannot delete system component"
        );
        assert_channel_component_untouched(&mut tree);
    }

    // ---- Rename and add: components the save does not hold (R-18, S-168) ----

    /// A user component named `name` whose slot 1 (`out`) holds `out`: an
    /// output bridge when the name is `ch<N>` and N is an output channel.
    fn bridge_named(comp_id: u16, name: &str, out: f32) -> VirtualComponent {
        let mut comp = s55_comp(comp_id, CONTROL_FOLDER_COMP_ID, 2);
        comp.name = name.into();
        comp.slots[1].value = SlotValue::Float(out);
        comp
    }

    fn sox_rename(tree: &mut ComponentTree, comp_id: u16, name: &str) -> SoxResponse {
        let mut payload = comp_id.to_be_bytes().to_vec();
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
        let req = SoxRequest {
            cmd: SoxCmd::Rename,
            req_id: 1,
            payload,
        };
        handle_rename(&req, tree)
    }

    /// The engine's value of an output comes back to its bridge through the
    /// name index. A channel component that took the bridge's name took the
    /// index entry with it, and the bridge kept the old value until the
    /// next start.
    #[test]
    fn a_channel_component_cannot_take_the_name_of_an_output_bridge() {
        let mut tree = ComponentTree::from_channels(&[chan(1713, "out", 2.0)]);
        let channel_comp = tree.channel_comp_by_id[&1713];
        let bridge = tree.channel_comp_end;
        tree.add(bridge_named(bridge, "ch1713", 2.0));
        tree.mark_user_added(bridge);

        tree.update_from_channels(&[chan(1713, "out", 3.0)]);
        assert_eq!(
            out_of(&tree, bridge),
            SlotValue::Float(3.0),
            "the sync works to begin with"
        );

        let resp = sox_rename(&mut tree, channel_comp, "ch1713");
        assert_eq!(resp.cmd, b'!');
        assert_eq!(tree.get(channel_comp).unwrap().name, "ch_1713");
        assert_eq!(tree.lookup_by_name("ch1713"), Some(bridge));

        tree.update_from_channels(&[chan(1713, "out", 4.0)]);
        assert_eq!(
            out_of(&tree, bridge),
            SlotValue::Float(4.0),
            "the bridge still follows"
        );
    }

    fn sox_add(tree: &mut ComponentTree, parent_id: u16, name: &str) -> SoxResponse {
        let mut payload = parent_id.to_be_bytes().to_vec();
        payload.extend_from_slice(&[200, 1]);
        payload.extend_from_slice(name.as_bytes());
        payload.push(0);
        let req = SoxRequest {
            cmd: SoxCmd::Add,
            req_id: 1,
            payload,
        };
        handle_add(&req, tree)
    }

    fn error_text(resp: &SoxResponse) -> String {
        let bytes = resp.to_bytes();
        String::from_utf8(bytes[2..bytes.len() - 1].to_vec()).unwrap()
    }

    #[test]
    fn rename_refusal_names_each_reason() {
        let mut tree = tree_with_a_channel_component();
        // System ids are refused whether or not the component exists.
        for id in 0..FIRST_USER_COMP_ID {
            assert_eq!(
                tree.rename_refusal(id, "plain"),
                Some(RenameRefusal::System)
            );
        }
        assert_eq!(
            tree.rename_refusal(CHANNEL_COMP_BASE, "plain"),
            Some(RenameRefusal::Channel)
        );
        // User components, one of them below the channel component.
        assert_eq!(tree.rename_refusal(300, "plain"), None);
        assert_eq!(tree.rename_refusal(310, "plain"), None);
        // Missing ids are the caller's "not found", also inside the range.
        assert_eq!(tree.rename_refusal(999, "plain"), None);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 2;
        assert_eq!(tree.rename_refusal(CHANNEL_COMP_BASE + 1, "plain"), None);
        // The first id after the range is the user's.
        let first_user = tree.channel_comp_end;
        tree.add(s55_comp(first_user, 0, 3));
        assert_eq!(tree.rename_refusal(first_user, "plain"), None);
    }

    #[test]
    fn add_refusal_is_for_a_channel_parent_only() {
        let mut tree = tree_with_a_channel_component();
        assert_eq!(
            tree.add_refusal(CHANNEL_COMP_BASE, "plain"),
            Some(AddRefusal::ChannelParent)
        );
        // System folders, user components (also the one below a channel).
        assert_eq!(tree.add_refusal(0, "plain"), None);
        assert_eq!(tree.add_refusal(300, "plain"), None);
        assert_eq!(tree.add_refusal(310, "plain"), None);
        // A parent that is not there, also inside the range.
        assert_eq!(tree.add_refusal(999, "plain"), None);
        tree.channel_comp_end = CHANNEL_COMP_BASE + 2;
        assert_eq!(tree.add_refusal(CHANNEL_COMP_BASE + 1, "plain"), None);
    }

    /// The tree as a start builds it: no system or channel component takes
    /// a new name over UDP SOX, and nothing is left to save.
    #[test]
    fn sox_rename_refuses_system_and_channel_components() {
        let mut tree = ComponentTree::from_channels(&[
            chan(2100, "In", 3.0),
            chan(1113, "In", 1.0),
            chan(1713, "Out", 2.0),
        ]);
        let end = tree.channel_comp_end;
        let names = |tree: &ComponentTree| -> Vec<(u16, String)> {
            let mut all: Vec<(u16, String)> = (0..end)
                .filter_map(|id| tree.get(id).map(|c| (id, c.name.clone())))
                .collect();
            all.sort();
            all
        };
        let before = names(&tree);

        for comp_id in (CHANNEL_COMP_BASE..end).chain(0..FIRST_USER_COMP_ID) {
            let resp = sox_rename(&mut tree, comp_id, "renamed");
            assert_eq!(resp.cmd, b'!', "component {comp_id}");
        }
        assert_eq!(names(&tree), before);
        assert_eq!(tree.lookup_by_name("renamed"), None);

        assert_eq!(
            error_text(&sox_rename(&mut tree, CHANNEL_COMP_BASE, "renamed")),
            "cannot rename a channel component"
        );
        assert_eq!(
            error_text(&sox_rename(&mut tree, 0, "renamed")),
            "cannot rename system components (id < 7)"
        );
        // The name is looked at first, as before.
        assert_eq!(
            error_text(&sox_rename(&mut tree, CHANNEL_COMP_BASE, "")),
            error_text(&sox_rename(&mut tree, end + 50, ""))
        );
    }

    /// What the user added keeps its rename, also below a channel
    /// component, and a missing id keeps its answer.
    #[test]
    fn sox_rename_still_renames_the_users_components() {
        let mut tree = tree_with_a_channel_component();
        assert_ne!(sox_rename(&mut tree, 310, "mine").cmd, b'!');
        assert_eq!(tree.get(310).unwrap().name, "mine");
        assert!(tree.take_dirty());
        assert_eq!(
            error_text(&sox_rename(&mut tree, 999, "mine")),
            "bad compId"
        );
    }

    #[test]
    fn sox_add_refuses_a_channel_parent() {
        let mut tree = tree_with_a_channel_component();
        let before = tree.len();
        let next = tree.next_comp_id();

        let resp = sox_add(&mut tree, CHANNEL_COMP_BASE, "child");
        assert_eq!(resp.cmd, b'!');
        assert_eq!(
            error_text(&resp),
            "cannot add a component below a channel component"
        );
        assert_eq!(tree.len(), before);
        assert_eq!(tree.get(CHANNEL_COMP_BASE).unwrap().children, vec![310]);
        assert_eq!(tree.lookup_by_name("child"), None);
        assert_eq!(tree.next_comp_id(), next, "no id was used up");
        assert!(!tree.take_dirty());
        assert_eq!(tree.integrity_report(), IntegrityReport::default());

        // Elsewhere it is added as before: below a user component, also
        // the one that already hangs below the channel component.
        for parent in [300, 310] {
            let resp = sox_add(&mut tree, parent, "child");
            assert_ne!(resp.cmd, b'!', "parent {parent}");
        }
        assert_eq!(tree.len(), before + 2);
        assert_eq!(error_text(&sox_add(&mut tree, 999, "child")), "bad compId");
    }

    // ---- One bridge per output channel (S-169) ----

    /// Output 1713 with two user components that are bridges to it, as a
    /// file saved before S-169 can hold them: `first` (lower id) holds 5.0,
    /// `second` holds 9.0. Returns (tree, channel component, first, second).
    fn tree_with_two_bridges(
        first_name: &str,
        second_name: &str,
    ) -> (ComponentTree, u16, u16, u16) {
        let mut tree = ComponentTree::from_channels(&[chan(1713, "out", 2.0)]);
        let channel_comp = tree.channel_comp_by_id[&1713];
        let first = tree.channel_comp_end;
        let second = first + 1;
        // The higher id goes in first: the order of adding is not the rule.
        tree.add(bridge_named(second, second_name, 9.0));
        tree.add(bridge_named(first, first_name, 5.0));
        tree.mark_user_added(first);
        tree.mark_user_added(second);
        (tree, channel_comp, first, second)
    }

    fn channel_out(tree: &ComponentTree, channel_comp: u16) -> SlotValue {
        tree.get(channel_comp).unwrap().slots[6].value.clone()
    }

    /// Which of two bridges writes does not depend on the order the map
    /// hands them out in: every tree has its own.
    #[test]
    fn of_two_bridges_to_one_output_the_lower_id_writes() {
        for (first_name, second_name) in [("ch1713", "ch1713"), ("ch_1713", "ch1713")] {
            for _ in 0..40 {
                let (mut tree, channel_comp, first, second) =
                    tree_with_two_bridges(first_name, second_name);
                tree.execute_components();
                tree.execute_components();
                assert_eq!(channel_out(&tree, channel_comp), SlotValue::Float(5.0));
                assert_eq!(
                    tree.shadowed_bridges,
                    HashMap::from([((second, 1713), first)]),
                    "the other one is known not to write"
                );
                assert_eq!(out_of(&tree, first), SlotValue::Float(5.0));
                assert_eq!(out_of(&tree, second), SlotValue::Float(9.0));
            }
        }
    }

    /// The engine's value of the output goes back to the bridge that
    /// writes, under either bridge name; the other keeps what it held.
    #[test]
    fn the_engines_value_goes_back_to_the_bridge_that_writes() {
        for first_name in ["ch1713", "ch_1713"] {
            let (mut tree, _, first, second) = tree_with_two_bridges(first_name, "ch1713");
            tree.update_from_channels(&[chan(1713, "out", 3.0)]);
            assert_eq!(out_of(&tree, first), SlotValue::Float(3.0), "{first_name}");
            assert_eq!(out_of(&tree, second), SlotValue::Float(9.0), "{first_name}");
        }
    }

    /// When the bridge that wrote is gone, the one that was held back
    /// writes, and is not listed as held back any more.
    #[test]
    fn a_bridge_that_was_held_back_writes_when_the_other_is_gone() {
        let (mut tree, channel_comp, first, second) = tree_with_two_bridges("ch1713", "ch_1713");
        tree.execute_components();
        assert_eq!(channel_out(&tree, channel_comp), SlotValue::Float(5.0));

        assert!(tree.remove_subtree(first).is_some());
        tree.execute_components();
        assert_eq!(channel_out(&tree, channel_comp), SlotValue::Float(9.0));
        assert!(tree.shadowed_bridges.is_empty());
        let _ = second;
    }

    /// A component with no value slot that carries a bridge name and a
    /// lower id does not hold back the bridge that has a value.
    #[test]
    fn a_component_with_no_value_slot_does_not_hold_back_the_bridge() {
        let (mut tree, channel_comp, first, _) = tree_with_two_bridges("ch1713", "ch_1713");
        tree.get_mut(first).unwrap().slots.truncate(1);
        tree.execute_components();
        assert_eq!(channel_out(&tree, channel_comp), SlotValue::Float(9.0));
        assert!(tree.shadowed_bridges.is_empty());
    }

    /// Of three, the lowest writes and the two others are recorded with
    /// it; when it goes, the next one writes and the record names it.
    #[test]
    fn the_record_of_held_back_bridges_names_the_one_that_writes() {
        let (mut tree, channel_comp, first, second) = tree_with_two_bridges("ch1713", "ch_1713");
        let third = second + 1;
        tree.add(bridge_named(third, "ch1713", 11.0));
        tree.mark_user_added(third);
        tree.execute_components();
        assert_eq!(
            tree.shadowed_bridges,
            HashMap::from([((second, 1713), first), ((third, 1713), first)])
        );
        assert!(tree.remove_subtree(first).is_some());
        tree.execute_components();
        assert_eq!(channel_out(&tree, channel_comp), SlotValue::Float(9.0));
        assert_eq!(
            tree.shadowed_bridges,
            HashMap::from([((third, 1713), second)])
        );
    }

    /// With two bridges already in the file, either may be sent its own
    /// name again or take its other name: no new bridge comes of it.
    #[test]
    fn a_bridge_of_a_saved_pair_may_keep_or_swap_its_name() {
        let (tree, _, first, second) = tree_with_two_bridges("ch1713", "ch_1713");
        for id in [first, second] {
            assert_eq!(tree.rename_refusal(id, "ch1713"), None);
            assert_eq!(tree.rename_refusal(id, "ch_1713"), None);
        }
    }

    /// A single bridge is what it was: it writes, and nothing is held back.
    #[test]
    fn a_single_bridge_to_an_output_writes_as_before() {
        for name in ["ch1713", "ch_1713"] {
            let mut tree = ComponentTree::from_channels(&[chan(1713, "out", 2.0)]);
            let channel_comp = tree.channel_comp_by_id[&1713];
            let bridge = tree.channel_comp_end;
            tree.add(bridge_named(bridge, name, 7.0));
            tree.mark_user_added(bridge);
            tree.execute_components();
            assert_eq!(
                channel_out(&tree, channel_comp),
                SlotValue::Float(7.0),
                "{name}"
            );
            assert!(tree.shadowed_bridges.is_empty());
        }
    }

    #[test]
    fn a_name_that_makes_a_second_output_bridge_is_refused() {
        let mut tree =
            ComponentTree::from_channels(&[chan(1713, "out", 2.0), chan(1113, "in", 1.0)]);
        let bridge = tree.channel_comp_end;
        let other = bridge + 1;
        let reader = bridge + 2;
        tree.add(bridge_named(bridge, "ch1713", 2.0));
        tree.add(bridge_named(other, "plain", 0.0));
        tree.add(bridge_named(reader, "ch1113", 0.0));
        for id in [bridge, other, reader] {
            tree.mark_user_added(id);
        }

        // Either bridge name of the taken output, for a rename and an add.
        for name in ["ch1713", "ch_1713"] {
            assert_eq!(
                tree.rename_refusal(other, name),
                Some(RenameRefusal::OutputBridgeTaken),
                "{name}"
            );
            assert_eq!(
                tree.add_refusal(CONTROL_FOLDER_COMP_ID, name),
                Some(AddRefusal::OutputBridgeTaken),
                "{name}"
            );
        }
        // The bridge itself may take its other name, or keep its own.
        assert_eq!(tree.rename_refusal(bridge, "ch_1713"), None);
        assert_eq!(tree.rename_refusal(bridge, "ch1713"), None);
        // Inputs are only read: any number of bridges.
        assert_eq!(tree.rename_refusal(other, "ch1113"), None);
        assert_eq!(tree.add_refusal(CONTROL_FOLDER_COMP_ID, "ch_1113"), None);
        // Names that are not bridge names, an output nobody bridges, a
        // channel that does not exist.
        for name in ["chch1713", "ch1713x", "Ch1713", "ch", "ch_", "ch9999"] {
            assert_eq!(tree.rename_refusal(other, name), None, "{name}");
            assert_eq!(
                tree.add_refusal(CONTROL_FOLDER_COMP_ID, name),
                None,
                "{name}"
            );
        }
        // A reader by type and a component with no value slot are not
        // output bridges, whatever they are called.
        let reader_by_type = reader + 1;
        let folder = reader + 2;
        let mut by_type = bridge_named(reader_by_type, "plain2", 0.0);
        by_type.kit_id = 1;
        by_type.type_id = 100;
        tree.add(by_type);
        let mut no_value = bridge_named(folder, "plain3", 0.0);
        no_value.slots.truncate(1);
        tree.add(no_value);
        tree.mark_user_added(reader_by_type);
        tree.mark_user_added(folder);
        assert_eq!(tree.rename_refusal(reader_by_type, "ch1713"), None);
        assert_eq!(tree.rename_refusal(folder, "ch_1713"), None);
        // Once the bridge is gone the name is free again.
        assert!(tree.remove_subtree(bridge).is_some());
        assert_eq!(tree.rename_refusal(other, "ch1713"), None);
        assert_eq!(tree.add_refusal(CONTROL_FOLDER_COMP_ID, "ch1713"), None);
    }

    #[test]
    fn sox_rename_and_add_refuse_a_second_output_bridge() {
        let mut tree = ComponentTree::from_channels(&[chan(1713, "out", 2.0)]);
        let bridge = tree.channel_comp_end;
        let other = bridge + 1;
        tree.add(bridge_named(bridge, "ch1713", 2.0));
        tree.add(bridge_named(other, "plain", 0.0));
        tree.mark_user_added(bridge);
        tree.mark_user_added(other);
        let _ = tree.take_dirty();
        let before = tree.len();
        let next = tree.next_comp_id();
        let text = "another component is already the bridge to this output channel";

        assert_eq!(error_text(&sox_rename(&mut tree, other, "ch_1713")), text);
        assert_eq!(tree.get(other).unwrap().name, "plain");
        // The channel component's own name still leads to it.
        assert_eq!(
            tree.lookup_by_name("ch_1713"),
            Some(tree.channel_comp_by_id[&1713])
        );
        assert_eq!(
            error_text(&sox_add(&mut tree, CONTROL_FOLDER_COMP_ID, "ch1713")),
            text
        );
        assert_eq!(tree.len(), before);
        assert_eq!(tree.lookup_by_name("ch1713"), Some(bridge));
        assert_eq!(tree.next_comp_id(), next);
        assert!(!tree.take_dirty());

        // The bridge takes its other name; then that one is the taken name.
        assert_ne!(sox_rename(&mut tree, bridge, "ch_1713").cmd, b'!');
        assert_eq!(error_text(&sox_rename(&mut tree, other, "ch1713")), text);
        assert_ne!(sox_rename(&mut tree, other, "ch1714").cmd, b'!');
    }

    #[test]
    fn try_add_link_does_not_bound_slots_of_an_unknown_type() {
        let mut tree = s55_tree();
        // Kit 201 is not in the manifest.
        let mut unknown = s55_comp(320, 0, 1);
        unknown.kit_id = 201;
        tree.add(unknown);
        assert_eq!(tree.try_add_link(300, 1, 320, 9), Ok(()));
        assert_eq!(tree.try_add_link(320, 200, 301, 1), Ok(()));
        assert_eq!(tree.integrity_report(), IntegrityReport::default());
    }

    #[test]
    fn remove_subtree_handles_a_wide_parent_and_a_wide_fan_out() {
        let mut tree = s55_tree();
        // 2000 children under 300, each fed by 301.
        for i in 0..2000u16 {
            let id = 1000 + i;
            tree.add(s55_comp(id, 300, 3));
            assert!(tree.add_link(301, 1, id, 1));
        }
        assert_eq!(tree.get(301).unwrap().links.len(), 2000);

        let removed = tree.remove_subtree(300).unwrap();

        assert_eq!(removed.len(), 2001);
        assert_eq!(tree.len(), 2);
        assert!(tree.get(301).unwrap().links.is_empty());
        assert_eq!(tree.get(0).unwrap().children, vec![301]);
    }

    #[test]
    fn forget_component_drops_its_subscriptions_only() {
        let mut subs = SubscriptionManager::new();
        subs.subscribe(1, 300);
        subs.subscribe(2, 300);
        subs.subscribe(1, 301);

        subs.forget_component(300);

        assert!(subs.get_watchers(300).is_none());
        assert_eq!(subs.get_watchers(301).map(|s| s.len()), Some(1));
        assert_eq!(subs.total_subscriptions(), 1);
    }

    // ── invoke: nothing is answered as done when nothing ran (S-119) ──

    /// A user component with `out` (float) at 1 and the action `set` at 2.
    fn tree_with_const_float() -> (ComponentTree, u16) {
        let mut tree = ComponentTree::new();
        let id = tree.next_comp_id();
        tree.add(VirtualComponent {
            comp_id: id,
            parent_id: NO_PARENT,
            name: "constF".into(),
            type_name: "control::ConstFloat".into(),
            kit_id: 5,
            type_id: 1,
            children: Vec::new(),
            slots: vec![
                VirtualSlot {
                    name: "meta".into(),
                    type_id: SoxValueType::Int as u8,
                    flags: 0,
                    value: SlotValue::Int(0),
                },
                VirtualSlot {
                    name: "out".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: 0,
                    value: SlotValue::Float(42.0),
                },
                VirtualSlot {
                    name: "set".into(),
                    type_id: SoxValueType::Float as u8,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                },
            ],
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        (tree, id)
    }

    fn invoke_with(tree: &mut ComponentTree, payload: Vec<u8>) -> SoxResponse {
        let req = SoxRequest {
            cmd: SoxCmd::Invoke,
            req_id: 7,
            payload,
        };
        handle_invoke(&req, tree)
    }

    fn const_out(tree: &ComponentTree, id: u16) -> SlotValue {
        tree.get(id).unwrap().slots[1].value.clone()
    }

    #[test]
    fn invoke_set_without_a_value_is_refused_and_sets_nothing() {
        let (mut tree, id) = tree_with_const_float();
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(2);
        // No argument, then an argument cut short.
        for extra in [&[][..], &[0x41, 0x20][..]] {
            let mut p = payload.clone();
            p.extend_from_slice(extra);
            assert_eq!(invoke_with(&mut tree, p).cmd, b'!', "{extra:?}");
            assert_eq!(const_out(&tree, id), SlotValue::Float(42.0), "{extra:?}");
        }
    }

    #[test]
    fn invoke_set_with_a_value_still_sets_out() {
        let (mut tree, id) = tree_with_const_float();
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(2);
        payload.extend_from_slice(&10.0f32.to_be_bytes());
        assert_ne!(invoke_with(&mut tree, payload).cmd, b'!');
        assert_eq!(const_out(&tree, id), SlotValue::Float(10.0));
    }

    #[test]
    fn invoke_set_on_a_component_without_out_or_in_is_refused() {
        let (mut tree, id) = tree_with_const_float();
        tree.get_mut(id).unwrap().slots[1].name = "other".into();
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(2);
        payload.extend_from_slice(&10.0f32.to_be_bytes());
        assert_eq!(invoke_with(&mut tree, payload).cmd, b'!');
        assert_eq!(const_out(&tree, id), SlotValue::Float(42.0));
    }

    // ── invoke: an action without a handler is refused (S-123) ──

    #[test]
    fn only_the_six_handled_actions_are_supported() {
        for name in ["set", "setNull", "setTrue", "setFalse", "save", "hibernate"] {
            assert!(is_supported_action(name), "{name}");
        }
        for name in [
            "restart", "reboot", "quit", "reset", "query", "", "Set", "sét",
        ] {
            assert!(!is_supported_action(name), "{name}");
        }
    }

    #[test]
    fn invoke_of_an_action_without_a_handler_is_refused_and_writes_nothing() {
        for name in ["restart", "reboot", "quit", "reset"] {
            let (mut tree, id) = tree_with_const_float();
            tree.get_mut(id).unwrap().slots.push(VirtualSlot {
                name: name.into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            });
            // Without an argument, with a float (it used to go to `out`),
            // and with an argument cut short.
            for extra in [&[][..], &10.0f32.to_be_bytes()[..], &[0x41][..]] {
                let mut payload = id.to_be_bytes().to_vec();
                payload.push(3);
                payload.extend_from_slice(extra);
                assert_eq!(
                    invoke_with(&mut tree, payload).cmd,
                    b'!',
                    "{name} {extra:?}"
                );
                assert_eq!(const_out(&tree, id), SlotValue::Float(42.0), "{name}");
            }
        }
    }

    #[test]
    fn invoke_of_a_slot_that_is_not_an_action_is_refused() {
        let (mut tree, id) = tree_with_const_float();
        // Slot 1 is `out`, a property.
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(1);
        payload.extend_from_slice(&10.0f32.to_be_bytes());
        assert_eq!(invoke_with(&mut tree, payload).cmd, b'!');
        assert_eq!(const_out(&tree, id), SlotValue::Float(42.0));
    }

    #[test]
    fn invoke_set_true_without_a_bool_slot_is_refused_and_writes_nothing() {
        for name in ["setTrue", "setFalse"] {
            let (mut tree, id) = tree_with_const_float();
            tree.get_mut(id).unwrap().slots.push(VirtualSlot {
                name: name.into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            });
            let mut payload = id.to_be_bytes().to_vec();
            payload.push(3);
            assert_eq!(invoke_with(&mut tree, payload).cmd, b'!', "{name}");
            // `out` is a float: it does not get a bool.
            assert_eq!(const_out(&tree, id), SlotValue::Float(42.0), "{name}");
        }
    }

    #[test]
    fn invoke_set_true_writes_the_bool_slot_whatever_its_name() {
        let (mut tree, id) = tree_with_const_float();
        {
            let comp = tree.get_mut(id).unwrap();
            comp.slots.push(VirtualSlot {
                name: "state".into(),
                type_id: SoxValueType::Bool as u8,
                flags: 0,
                value: SlotValue::Bool(false),
            });
            comp.slots.push(VirtualSlot {
                name: "setTrue".into(),
                type_id: SoxValueType::Void as u8,
                flags: SLOT_FLAG_ACTION,
                value: SlotValue::Null,
            });
        }
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(4);
        assert_ne!(invoke_with(&mut tree, payload).cmd, b'!');
        assert_eq!(tree.get(id).unwrap().slots[3].value, SlotValue::Bool(true));
        assert_eq!(const_out(&tree, id), SlotValue::Float(42.0));
    }

    #[test]
    fn invoke_set_null_puts_the_null_of_the_slot_s_type_or_is_refused() {
        use SoxValueType as T;
        // (type of `out`, what it holds, what it holds after `setNull`;
        // `None`: refused, nothing written)
        let cases = [
            (T::Float, SlotValue::Float(42.0), Some("nan")),
            (T::Double, SlotValue::Double(42.0), Some("nan")),
            (T::Bool, SlotValue::Bool(true), Some("null")),
            (T::Int, SlotValue::Int(42), None),
            (T::Byte, SlotValue::Int(42), None),
            (T::Short, SlotValue::Int(42), None),
            (T::Long, SlotValue::Long(42), None),
            (T::Buf, SlotValue::Str("x".into()), None),
        ];
        for (slot_type, value, expected) in cases {
            let (mut tree, id) = tree_with_const_float();
            let action = {
                let comp = tree.get_mut(id).unwrap();
                comp.slots[1].type_id = slot_type as u8;
                comp.slots[1].value = value.clone();
                comp.slots.push(VirtualSlot {
                    name: "setNull".into(),
                    type_id: T::Void as u8,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                });
                comp.slots.len() - 1
            };
            let mut payload = id.to_be_bytes().to_vec();
            payload.push(action as u8);
            let answer = invoke_with(&mut tree, payload);
            let out = const_out(&tree, id);
            match expected {
                Some("nan") => {
                    assert_ne!(answer.cmd, b'!', "{slot_type:?}");
                    let is_nan = match out {
                        SlotValue::Float(v) => v.is_nan(),
                        SlotValue::Double(v) => v.is_nan(),
                        _ => false,
                    };
                    assert!(is_nan, "{slot_type:?}: {out:?}");
                }
                Some(_) => {
                    assert_ne!(answer.cmd, b'!', "{slot_type:?}");
                    assert_eq!(out, SlotValue::Null, "{slot_type:?}");
                }
                None => {
                    assert_eq!(answer.cmd, b'!', "{slot_type:?}");
                    assert_eq!(out, value, "{slot_type:?}");
                }
            }
            // Whatever it holds, the slot keeps the width of its type.
            let mut raw = Vec::new();
            encode_slot_raw(&mut raw, &tree.get(id).unwrap().slots[1]);
            let width = match slot_type {
                T::Bool | T::Byte => 1,
                T::Short => 2,
                T::Int | T::Float => 4,
                T::Long | T::Double => 8,
                _ => raw.len(),
            };
            assert_eq!(raw.len(), width, "{slot_type:?}");
        }
    }

    #[test]
    fn invoke_set_on_a_bool_takes_2_as_the_null_bool() {
        for (arg, expected) in [
            (0u8, SlotValue::Bool(false)),
            (1, SlotValue::Bool(true)),
            (2, SlotValue::Null),
        ] {
            let (mut tree, id) = tree_with_const_float();
            let action = {
                let comp = tree.get_mut(id).unwrap();
                comp.slots[1].type_id = SoxValueType::Bool as u8;
                comp.slots[1].value = SlotValue::Bool(true);
                comp.slots.push(VirtualSlot {
                    name: "set".into(),
                    type_id: SoxValueType::Bool as u8,
                    flags: SLOT_FLAG_ACTION,
                    value: SlotValue::Null,
                });
                comp.slots.len() - 1
            };
            let mut payload = id.to_be_bytes().to_vec();
            payload.push(action as u8);
            payload.push(arg);
            assert_ne!(invoke_with(&mut tree, payload).cmd, b'!', "arg {arg}");
            assert_eq!(const_out(&tree, id), expected, "arg {arg}");
        }
    }

    fn both_encodings(slot: &VirtualSlot) -> Vec<u8> {
        let mut raw = Vec::new();
        encode_slot_raw(&mut raw, slot);
        let mut resp = SoxResponse::success(SoxCmd::ReadProp, 1);
        let before = resp.payload.len();
        encode_slot(&mut resp, slot);
        assert_eq!(&resp.payload[before..], &raw[..], "the two encoders differ");
        raw
    }

    fn every_kind_of_value() -> Vec<SlotValue> {
        vec![
            SlotValue::Null,
            SlotValue::Bool(true),
            SlotValue::Int(-7),
            SlotValue::Long(1 << 40),
            SlotValue::Float(2.5),
            SlotValue::Float(f32::NAN),
            SlotValue::Double(-1e300),
            SlotValue::Double(f64::INFINITY),
            SlotValue::Str("çay".into()),
            SlotValue::Buf(vec![1, 2, 3]),
        ]
    }

    #[test]
    fn every_value_takes_the_width_of_the_slot_s_type_on_the_wire() {
        use SoxValueType as T;
        for (slot_type, width) in [
            (T::Bool, 1usize),
            (T::Byte, 1),
            (T::Short, 2),
            (T::Int, 4),
            (T::Long, 8),
            (T::Float, 4),
            (T::Double, 8),
        ] {
            for value in every_kind_of_value() {
                let slot = typed(slot_type, value.clone());
                assert_eq!(
                    both_encodings(&slot).len(),
                    width,
                    "{slot_type:?} holding {value:?}"
                );
            }
        }
        // A Buf says its own length; whatever it holds, the length is true.
        for value in every_kind_of_value() {
            let raw = both_encodings(&typed(T::Buf, value.clone()));
            let said = u16::from_be_bytes([raw[0], raw[1]]) as usize;
            assert_eq!(raw.len(), 2 + said, "Buf holding {value:?}");
        }
    }

    #[test]
    fn a_buf_longer_than_its_length_can_say_is_cut_and_the_next_slot_is_in_place() {
        use SoxValueType as T;
        for long in [
            SlotValue::Str("ç".repeat(40_000)),
            SlotValue::Buf(vec![7; 70_000]),
            SlotValue::Str("a".repeat(65_534)),
            SlotValue::Str("a".repeat(65_535)),
            SlotValue::Buf(vec![7; 65_535]),
        ] {
            let mut frame = both_encodings(&typed(T::Buf, long));
            let said = u16::from_be_bytes([frame[0], frame[1]]) as usize;
            assert_eq!(frame.len(), 2 + said);
            encode_slot_raw(&mut frame, &typed(T::Int, SlotValue::Int(0x0102_0304)));
            let mut reader = SoxReader::new(&frame);
            assert!(decode_slot_value(&mut reader, T::Buf as u8).is_some());
            assert_eq!(
                decode_slot_value(&mut reader, T::Int as u8),
                Some(SlotValue::Int(0x0102_0304))
            );
        }
        // The longest text that fits is whole.
        let fits = both_encodings(&typed(T::Buf, SlotValue::Str("a".repeat(65_534))));
        assert_eq!(fits.len(), 2 + 65_535);
    }

    #[test]
    fn a_value_of_another_kind_is_turned_into_the_slot_s_type() {
        use SoxValueType as T;
        let bytes = |t: T, v: SlotValue| both_encodings(&typed(t, v));
        // double and float
        assert_eq!(
            bytes(T::Double, SlotValue::Float(2.5)),
            2.5f64.to_be_bytes()
        );
        assert_eq!(bytes(T::Double, SlotValue::Int(3)), 3.0f64.to_be_bytes());
        assert_eq!(
            bytes(T::Float, SlotValue::Double(2.5)),
            2.5f32.to_be_bytes()
        );
        assert_eq!(bytes(T::Float, SlotValue::Int(3)), 3.0f32.to_be_bytes());
        assert_eq!(bytes(T::Float, SlotValue::Bool(true)), 1.0f32.to_be_bytes());
        assert!(f32::from_be_bytes(
            bytes(T::Float, SlotValue::Str("x".into()))
                .try_into()
                .unwrap()
        )
        .is_nan());
        // A float keeps its own bits, a null float among them.
        assert_eq!(
            bytes(T::Float, SlotValue::Float(f32::NAN)),
            f32::NAN.to_be_bytes()
        );
        // whole numbers
        assert_eq!(bytes(T::Long, SlotValue::Int(-7)), (-7i64).to_be_bytes());
        assert_eq!(bytes(T::Long, SlotValue::Float(2.9)), 2i64.to_be_bytes());
        assert_eq!(bytes(T::Int, SlotValue::Float(2.9)), 2i32.to_be_bytes());
        assert_eq!(
            bytes(T::Int, SlotValue::Float(f32::NAN)),
            0i32.to_be_bytes()
        );
        assert_eq!(bytes(T::Int, SlotValue::Bool(true)), 1i32.to_be_bytes());
        // Out of range is held at the end of the range, not wrapped.
        assert_eq!(
            bytes(T::Int, SlotValue::Long(1 << 40)),
            i32::MAX.to_be_bytes()
        );
        assert_eq!(
            bytes(T::Int, SlotValue::Long(-(1 << 40))),
            i32::MIN.to_be_bytes()
        );
        assert_eq!(
            bytes(T::Int, SlotValue::Double(f64::INFINITY)),
            i32::MAX.to_be_bytes()
        );
        // bool
        assert_eq!(bytes(T::Bool, SlotValue::Bool(true)), [1]);
        assert_eq!(bytes(T::Bool, SlotValue::Int(0)), [0]);
        assert_eq!(bytes(T::Bool, SlotValue::Int(-3)), [1]);
        assert_eq!(bytes(T::Bool, SlotValue::Float(0.0)), [0]);
        assert_eq!(bytes(T::Bool, SlotValue::Float(0.5)), [1]);
        assert_eq!(bytes(T::Bool, SlotValue::Float(f32::NAN)), [2]);
        assert_eq!(bytes(T::Bool, SlotValue::Null), [2]);
        assert_eq!(bytes(T::Bool, SlotValue::Str("x".into())), [2]);
        // Buf
        assert_eq!(bytes(T::Buf, SlotValue::Buf(vec![9, 8])), [0, 2, 9, 8]);
        assert_eq!(bytes(T::Buf, SlotValue::Float(1.0)), [0, 0]);
        // A value of the slot's own kind is written as it always was.
        for (t, v) in [
            (T::Bool, SlotValue::Bool(false)),
            (T::Int, SlotValue::Int(-7)),
            (T::Long, SlotValue::Long(1 << 40)),
            (T::Float, SlotValue::Float(2.5)),
            (T::Double, SlotValue::Double(-1e300)),
            (T::Buf, SlotValue::Buf(vec![1, 2, 3])),
            (T::Buf, SlotValue::Str("çay".into())),
        ] {
            let mut plain = Vec::new();
            encode_slot_value_raw(&mut plain, &v);
            assert_eq!(bytes(t, v.clone()), plain, "{t:?} {v:?}");
        }
        // void and an unknown type have no form of their own.
        assert_eq!(bytes(T::Void, SlotValue::Null), Vec::<u8>::new());
        let unknown = VirtualSlot {
            name: "v".into(),
            type_id: 200,
            flags: 0,
            value: SlotValue::Int(5),
        };
        assert_eq!(both_encodings(&unknown), 5i32.to_be_bytes());
    }

    #[test]
    fn slots_after_one_holding_another_kind_of_value_are_read_in_place() {
        use SoxValueType as T;
        let types = [
            T::Bool,
            T::Byte,
            T::Short,
            T::Int,
            T::Long,
            T::Float,
            T::Double,
            T::Buf,
        ];
        for odd in every_kind_of_value() {
            // Every slot holds the odd value; a marker follows each one.
            let mut frame = Vec::new();
            for t in types {
                encode_slot_raw(&mut frame, &typed(t, odd.clone()));
                encode_slot_raw(&mut frame, &typed(T::Int, SlotValue::Int(0x0102_0304)));
            }
            let mut reader = SoxReader::new(&frame);
            for t in types {
                assert!(
                    decode_slot_value(&mut reader, t as u8).is_some(),
                    "{t:?} {odd:?}"
                );
                assert_eq!(
                    decode_slot_value(&mut reader, T::Int as u8),
                    Some(SlotValue::Int(0x0102_0304)),
                    "the slot after a {t:?} holding {odd:?}"
                );
            }
            assert_eq!(reader.remaining(), 0, "{odd:?}");
        }
    }

    /// A ConstFloat whose `out` and `set` are of `slot_type`.
    fn tree_with_const_of(slot_type: SoxValueType, held: SlotValue) -> (ComponentTree, u16) {
        let (mut tree, id) = tree_with_const_float();
        let comp = tree.get_mut(id).unwrap();
        comp.slots[1].type_id = slot_type as u8;
        comp.slots[1].value = held;
        comp.slots[2].type_id = slot_type as u8;
        (tree, id)
    }

    fn set_payload(id: u16, arg: &[u8]) -> Vec<u8> {
        let mut payload = id.to_be_bytes().to_vec();
        payload.push(2);
        payload.extend_from_slice(arg);
        payload
    }

    #[test]
    fn invoke_set_reads_its_value_by_the_type_of_the_slot() {
        use SoxValueType as T;
        let cases: Vec<(T, Vec<u8>, SlotValue)> = vec![
            (T::Bool, vec![1], SlotValue::Bool(true)),
            (T::Bool, vec![2], SlotValue::Null),
            (T::Byte, vec![200], SlotValue::Int(200)),
            (T::Short, vec![0xff, 0xfe], SlotValue::Int(65534)),
            (T::Int, (-7i32).to_be_bytes().to_vec(), SlotValue::Int(-7)),
            (
                T::Long,
                (1i64 << 40).to_be_bytes().to_vec(),
                SlotValue::Long(1 << 40),
            ),
            (
                T::Float,
                2.5f32.to_be_bytes().to_vec(),
                SlotValue::Float(2.5),
            ),
            (
                T::Double,
                (-1e300f64).to_be_bytes().to_vec(),
                SlotValue::Double(-1e300),
            ),
            (T::Buf, vec![0, 2, 9, 8], SlotValue::Buf(vec![9, 8])),
        ];
        for (slot_type, arg, expected) in cases {
            let (mut tree, id) = tree_with_const_of(slot_type, SlotValue::Int(-1));
            let resp = invoke_with(&mut tree, set_payload(id, &arg));
            assert_ne!(resp.cmd, b'!', "{slot_type:?}");
            assert_eq!(const_out(&tree, id), expected, "{slot_type:?}");
            // What was set goes back out in the same bytes.
            let slot = tree.get(id).unwrap().slots[1].clone();
            assert_eq!(both_encodings(&slot), arg, "{slot_type:?}");

            // One byte short, and no value at all: refused, nothing set.
            for short in [&arg[..arg.len() - 1], &[][..]] {
                let (mut tree, id) = tree_with_const_of(slot_type, SlotValue::Int(-1));
                let resp = invoke_with(&mut tree, set_payload(id, short));
                assert_eq!(resp.cmd, b'!', "{slot_type:?} with {} bytes", short.len());
                assert_eq!(const_out(&tree, id), SlotValue::Int(-1), "{slot_type:?}");
            }
        }
    }

    #[test]
    fn invoke_set_on_a_slot_of_no_type_is_refused() {
        for type_id in [SoxValueType::Void as u8, 200] {
            let (mut tree, id) = tree_with_const_float();
            tree.get_mut(id).unwrap().slots[1].type_id = type_id;
            let resp = invoke_with(&mut tree, set_payload(id, &1.0f32.to_be_bytes()));
            assert_eq!(resp.cmd, b'!', "type {type_id}");
            assert_eq!(
                const_out(&tree, id),
                SlotValue::Float(42.0),
                "type {type_id}"
            );
        }
    }

    #[test]
    fn a_value_that_is_not_a_finite_number_is_no_channel_write() {
        for (held, sent) in [
            (SlotValue::Float(f32::NAN), false),
            (SlotValue::Float(f32::INFINITY), false),
            (SlotValue::Float(f32::NEG_INFINITY), false),
            (SlotValue::Double(f64::NAN), false),
            (SlotValue::Double(f64::INFINITY), false),
            (SlotValue::Float(12.5), true),
            (SlotValue::Double(12.5), true),
        ] {
            // From the tree: a link into the channel's out.
            let mut tree = ComponentTree::new();
            let mut ch = make_channel_comp(CHANNEL_COMP_BASE, 5, "ch_1113", 1113, 0.0);
            ch.slots[6].value = held.clone();
            tree.add(ch);
            tree.channel_comp_end = CHANNEL_COMP_BASE + 1;
            tree.add(make_source_comp(200, 6, "src", 1.0));
            tree.add_link(200, 1, CHANNEL_COMP_BASE, 6);
            let writes = tree.collect_channel_writes(&[CHANNEL_COMP_BASE]);
            assert_eq!(writes.len(), usize::from(sent), "tree {held:?}");
            if sent {
                assert_eq!(writes[0], (1113, 12.5));
            }

            // From a client: a write to the channel's out.
            let tree = ComponentTree::from_channels(&sample_channels());
            let wr = WriteRequest {
                comp_id: 100,
                slot_id: 6,
                value: held.clone(),
            };
            assert_eq!(
                wr.to_channel_write(&tree),
                sent.then_some((1113, 12.5)),
                "client {held:?}"
            );
        }
    }

    /// The kind of value a slot of each type is built with. An encoder that
    /// goes by the slot's type would turn any other kind into something else.
    fn holds_its_own_kind(slot: &VirtualSlot) -> bool {
        use SoxValueType as T;
        match (SoxValueType::from_byte(slot.type_id), &slot.value) {
            (_, SlotValue::Null) => true,
            (Some(T::Bool), SlotValue::Bool(_)) => true,
            (Some(T::Byte | T::Short | T::Int), SlotValue::Int(_)) => true,
            (Some(T::Long), SlotValue::Long(_)) => true,
            (Some(T::Float), SlotValue::Float(_)) => true,
            (Some(T::Double), SlotValue::Double(_)) => true,
            (Some(T::Buf), SlotValue::Str(_) | SlotValue::Buf(_)) => true,
            _ => false,
        }
    }

    #[test]
    fn every_built_in_slot_is_built_with_a_value_of_its_own_type() {
        let db = std::sync::Arc::new(ManifestDb::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../SedonaRepo/2026-03-11_21-56-18/manifests"
        )));
        let mut seen = 0;
        let mut odd = Vec::new();
        for (key, slots) in db.all_types() {
            for slot in ManifestDb::slots_to_virtual(slots) {
                seen += 1;
                if !holds_its_own_kind(&slot) {
                    odd.push(format!("type {key:?} {}", slot.name));
                }
            }
        }
        for (kit_id, type_id) in [(2u8, 14u8), (2, 13), (2, 57), (200, 200)] {
            for slot in default_slots_for_type(kit_id, type_id) {
                seen += 1;
                if !holds_its_own_kind(&slot) {
                    odd.push(format!("default ({kit_id}, {type_id}) {}", slot.name));
                }
            }
        }
        for tree in [
            ComponentTree::from_channels_with_manifest(&sample_channels(), db.clone()),
            ComponentTree::from_channels(&sample_channels()),
        ] {
            for comp in tree.components.values() {
                for slot in &comp.slots {
                    seen += 1;
                    if !holds_its_own_kind(slot) {
                        odd.push(format!("{} {} {}", comp.comp_id, comp.type_name, slot.name));
                    }
                }
            }
        }
        assert!(seen > 1000, "only {seen} slots looked at");
        assert!(odd.is_empty(), "{odd:#?}");
    }

    #[test]
    fn the_app_and_platform_actions_without_a_handler_are_refused() {
        let db = std::sync::Arc::new(ManifestDb::load(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../SedonaRepo/2026-03-11_21-56-18/manifests"
        )));
        let mut tree = ComponentTree::from_channels_with_manifest(&[], db);
        let mut refused = 0;
        for comp_id in [0u16, 4] {
            let actions: Vec<(usize, String)> = tree
                .get(comp_id)
                .unwrap()
                .slots
                .iter()
                .enumerate()
                .filter(|(_, s)| s.flags & SLOT_FLAG_ACTION != 0)
                .map(|(i, s)| (i, s.name.clone()))
                .collect();
            for (index, name) in actions {
                if is_supported_action(&name) {
                    continue;
                }
                let mut payload = comp_id.to_be_bytes().to_vec();
                payload.push(index as u8);
                assert_eq!(
                    invoke_with(&mut tree, payload).cmd,
                    b'!',
                    "{comp_id} {name}"
                );
                refused += 1;
            }
        }
        // quit, restart, reboot on the app; restart, reboot on plat.
        assert_eq!(refused, 5);
    }

    #[test]
    fn invoke_on_a_missing_component_or_slot_is_refused() {
        let (mut tree, id) = tree_with_const_float();
        let mut missing_comp = 60_000u16.to_be_bytes().to_vec();
        missing_comp.push(2);
        missing_comp.extend_from_slice(&10.0f32.to_be_bytes());
        assert_eq!(invoke_with(&mut tree, missing_comp).cmd, b'!');

        let mut missing_slot = id.to_be_bytes().to_vec();
        missing_slot.push(200);
        missing_slot.extend_from_slice(&10.0f32.to_be_bytes());
        assert_eq!(invoke_with(&mut tree, missing_slot).cmd, b'!');
        assert_eq!(const_out(&tree, id), SlotValue::Float(42.0));

        // Empty and one-byte requests (R-74) are still refused.
        assert_eq!(invoke_with(&mut tree, Vec::new()).cmd, b'!');
        assert_eq!(invoke_with(&mut tree, vec![0]).cmd, b'!');
    }

    // ── byte and short slots take their own width on the wire (R-83) ──

    fn typed(ty: SoxValueType, value: SlotValue) -> VirtualSlot {
        VirtualSlot {
            name: "x".into(),
            type_id: ty as u8,
            flags: SLOT_FLAG_CONFIG,
            value,
        }
    }

    fn raw_bytes(slot: &VirtualSlot) -> Vec<u8> {
        let mut raw = Vec::new();
        encode_slot_raw(&mut raw, slot);
        let mut resp = SoxResponse::success(SoxCmd::ReadProp, 1);
        let before = resp.payload.len();
        encode_slot(&mut resp, slot);
        assert_eq!(&resp.payload[before..], &raw[..], "the two encoders differ");
        raw
    }

    #[test]
    fn byte_and_short_slots_are_written_in_one_and_two_bytes() {
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Byte, SlotValue::Int(8))),
            [8]
        );
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Short, SlotValue::Int(1876))),
            1876u16.to_be_bytes()
        );
        // Cut to the width, never more bytes.
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Byte, SlotValue::Int(300))),
            [44]
        );
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Short, SlotValue::Int(-1))),
            [0xFF, 0xFF]
        );
    }

    #[test]
    fn a_byte_or_short_slot_keeps_its_width_whatever_value_it_holds() {
        let values = [
            SlotValue::Null,
            SlotValue::Bool(true),
            SlotValue::Float(3.7),
            SlotValue::Float(f32::NAN),
            SlotValue::Float(f32::INFINITY),
            SlotValue::Double(1e300),
            SlotValue::Long(i64::MAX),
            SlotValue::Str("x".into()),
            SlotValue::Buf(vec![1, 2, 3]),
        ];
        for value in values {
            assert_eq!(
                raw_bytes(&typed(SoxValueType::Byte, value.clone())).len(),
                1,
                "{value:?}"
            );
            assert_eq!(
                raw_bytes(&typed(SoxValueType::Short, value.clone())).len(),
                2,
                "{value:?}"
            );
        }
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Byte, SlotValue::Float(3.7))),
            [3]
        );
        assert_eq!(raw_bytes(&typed(SoxValueType::Byte, SlotValue::Null)), [0]);
    }

    #[test]
    fn other_slot_types_are_encoded_as_before() {
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Int, SlotValue::Int(1876))),
            1876i32.to_be_bytes()
        );
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Float, SlotValue::Float(1.5))),
            1.5f32.to_be_bytes()
        );
        assert_eq!(
            raw_bytes(&typed(SoxValueType::Bool, SlotValue::Bool(true))),
            [1]
        );
    }
}
