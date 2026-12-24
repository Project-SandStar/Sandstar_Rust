//! Dynamic Slots — side-car tag store for components.
//!
//! Implements the side-car pattern from research doc 19: a `DynSlotStore` maps
//! component IDs to dynamic key-value tag dictionaries. This allows runtime
//! metadata (Modbus addresses, BACnet object IDs, LoRaWAN devEUI, etc.) to be
//! attached to components without modifying the static Sedona slot model.
//!
//! # Design
//!
//! - **Zero cost for components without dynamic tags** — just a HashMap miss
//! - **Haystack-compatible value types** via [`DynValue`]
//! - **Memory-bounded** — per-component and total tag counts, tag name
//!   rule and length, value size and a total byte budget (R-48)
//! - **Persistent** — JSON serialization to disk, auto-saved when dirty

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use tracing::{debug, info, warn};

/// Default maximum tags per component.
pub const DEFAULT_MAX_PER_COMP: usize = 64;
/// Default maximum total tags across all components.
pub const DEFAULT_MAX_TOTAL: usize = 10_000;
/// Longest tag name in bytes (R-48, S-46).
pub const MAX_TAG_NAME_BYTES: usize = 63;
/// Largest `Str` / `Ref` tag value in bytes (R-48, S-46).
pub const MAX_TAG_VALUE_BYTES: usize = 4096;
/// Default budget for all tag names and values together (R-48, S-46).
pub const DEFAULT_MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;

/// Why a tag write was refused. Nothing is written when one is returned.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DynSlotError {
    /// The name is not a Haystack tag name (see [`is_valid_tag_name`]).
    InvalidKey(String),
    /// A `Str` / `Ref` value longer than [`MAX_TAG_VALUE_BYTES`].
    ValueTooLarge { key: String, len: usize },
    /// A count or byte limit of the store would be exceeded.
    Limit(String),
}

impl fmt::Display for DynSlotError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey(k) => write!(
                f,
                "invalid tag name {:?}: must match [a-z][A-Za-z0-9_]* and be at most {MAX_TAG_NAME_BYTES} bytes",
                truncate_for_msg(k)
            ),
            Self::ValueTooLarge { key, len } => write!(
                f,
                "value of tag {:?} is {len} bytes (max {MAX_TAG_VALUE_BYTES})",
                truncate_for_msg(key)
            ),
            Self::Limit(msg) => f.write_str(msg),
        }
    }
}

impl DynSlotError {
    /// A store limit (as opposed to a bad name or value in the request).
    pub fn is_limit(&self) -> bool {
        matches!(self, Self::Limit(_))
    }
}

/// At most 64 bytes of `s` (on a char boundary) for an error message.
fn truncate_for_msg(s: &str) -> &str {
    let mut end = s.len().min(64);
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// A Haystack tag name: `[a-z][A-Za-z0-9_]*`, at most
/// [`MAX_TAG_NAME_BYTES`] bytes.
pub fn is_valid_tag_name(name: &str) -> bool {
    let b = name.as_bytes();
    match b.first() {
        Some(c) if c.is_ascii_lowercase() => {}
        _ => return false,
    }
    b.len() <= MAX_TAG_NAME_BYTES && b.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Bytes a tag counts against the budget: its name plus its value
/// (`Str` / `Ref` by length, every other value as 8).
fn entry_bytes(key: &str, value: &DynValue) -> usize {
    let v = match value {
        DynValue::Str(s) | DynValue::Ref(s) => s.len(),
        _ => 8,
    };
    key.len().saturating_add(v)
}

/// Check one tag against the name rule and the value size.
fn check_entry(key: &str, value: &DynValue) -> Result<(), DynSlotError> {
    if !is_valid_tag_name(key) {
        return Err(DynSlotError::InvalidKey(key.to_string()));
    }
    if let DynValue::Str(s) | DynValue::Ref(s) = value {
        if s.len() > MAX_TAG_VALUE_BYTES {
            return Err(DynSlotError::ValueTooLarge {
                key: key.to_string(),
                len: s.len(),
            });
        }
    }
    Ok(())
}

/// Common Haystack / protocol tag names pre-interned at startup.
const COMMON_TAG_NAMES: &[&str] = &[
    "dis",
    "navName",
    "unit",
    "kind",
    "point",
    "sensor",
    "cmd",
    "equip",
    "site",
    "geoAddr",
    "geoCoord",
    "tz",
    "modbusAddr",
    "modbusReg",
    "modbusType",
    "modbusScale",
    "bacnetObj",
    "bacnetType",
    "bacnetProp",
    "devEUI",
    "appEUI",
    "devAddr",
    "mqttTopic",
    "mqttQos",
    "channel",
    "direction",
    "enabled",
    "status",
];

// ── String Interner ──────────────────────────────────────────

/// String interner for tag name deduplication.
///
/// Common tag names like "modbusAddr", "bacnetObj", "devEUI", "unit", "dis"
/// are stored once and referenced by a `u16` index. This saves memory when
/// many components carry the same tag names (typical in driver discovery
/// scenarios with hundreds of learned points).
pub struct TagNameInterner {
    names: Vec<String>,
    lookup: HashMap<String, u16>,
    /// Most names held; at most [`MAX_INTERNED_TAG_NAMES`].
    limit: usize,
    /// Set once the interner first refuses a name, so the warning fires once.
    full_warned: bool,
}

/// Most tag names the interner holds: IDs 0..=65 535, the whole `u16` space.
pub const MAX_INTERNED_TAG_NAMES: usize = u16::MAX as usize + 1;

impl TagNameInterner {
    /// Create a new interner pre-populated with common Haystack/protocol tag names.
    pub fn new() -> Self {
        Self::with_limit(MAX_INTERNED_TAG_NAMES)
    }

    /// Interner that holds at most `limit` names (capped at
    /// [`MAX_INTERNED_TAG_NAMES`]). Lets tests fill it quickly.
    pub(crate) fn with_limit(limit: usize) -> Self {
        let mut interner = Self {
            names: Vec::with_capacity(256),
            lookup: HashMap::with_capacity(256),
            limit: limit.min(MAX_INTERNED_TAG_NAMES),
            full_warned: false,
        };
        for &name in COMMON_TAG_NAMES {
            interner.intern(name);
        }
        interner
    }

    /// Intern a tag name, returning its stable u16 ID.
    ///
    /// If the name was already interned, returns the existing ID. When the
    /// interner is full a new name is not stored and `None` is returned;
    /// the old `as u16` wrapped in release and handed out duplicate IDs
    /// (R-47). The tag itself is unaffected, the interner only keeps stats.
    pub fn intern(&mut self, name: &str) -> Option<u16> {
        if let Some(&id) = self.lookup.get(name) {
            return Some(id);
        }
        let next = self.names.len();
        let id = match u16::try_from(next) {
            Ok(id) if next < self.limit => id,
            _ => {
                if !self.full_warned {
                    self.full_warned = true;
                    warn!(
                        limit = self.limit,
                        "dyn_slots: tag name interner full, new names are not interned"
                    );
                }
                return None;
            }
        };
        self.names.push(name.to_string());
        self.lookup.insert(name.to_string(), id);
        Some(id)
    }

    /// Resolve an interned ID back to the tag name string.
    pub fn resolve(&self, id: u16) -> Option<&str> {
        self.names.get(id as usize).map(|s| s.as_str())
    }

    /// Look up the ID for a tag name without interning it.
    pub fn get_id(&self, name: &str) -> Option<u16> {
        self.lookup.get(name).copied()
    }

    /// Number of unique tag names currently interned.
    pub fn len(&self) -> usize {
        self.names.len()
    }

    /// Whether the interner is empty.
    pub fn is_empty(&self) -> bool {
        self.names.is_empty()
    }

    /// Memory statistics: `(interned_count, total_string_bytes)`.
    pub fn stats(&self) -> (usize, usize) {
        let total_bytes: usize = self.names.iter().map(|s| s.len()).sum();
        (self.names.len(), total_bytes)
    }

    /// Return the list of all interned names (in ID order).
    pub fn all_names(&self) -> &[String] {
        &self.names
    }
}

impl Default for TagNameInterner {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for TagNameInterner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TagNameInterner")
            .field("count", &self.names.len())
            .finish()
    }
}

// ── Computed / Virtual Slots (Layer 3) ───────────────────────

/// A numeric binary operation for computed slot formulas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum NumericOp {
    Add,
    Sub,
    Mul,
    Div,
}

impl fmt::Display for NumericOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Add => write!(f, "+"),
            Self::Sub => write!(f, "-"),
            Self::Mul => write!(f, "*"),
            Self::Div => write!(f, "/"),
        }
    }
}

/// Formula that defines how a computed slot derives its value.
///
/// Computed slots are evaluated at read time and never persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ComputedFormula {
    /// Always returns a fixed constant value.
    Constant(DynValue),
    /// Copies the value of another tag on the same component.
    CopyTag(String),
    /// Concatenates the string representations of multiple tags.
    Concat(Vec<String>),
    /// Applies a numeric binary operation: `left op right`.
    NumericOp {
        left: String,
        op: NumericOp,
        right: String,
    },
    /// Conditional: if `tag` exists on the component, return `true_val`;
    /// otherwise return `false_val`.
    TagExists {
        tag: String,
        true_val: DynValue,
        false_val: DynValue,
    },
}

/// A computed (virtual) slot definition.
///
/// Computed slots appear alongside regular dynamic tags when reading a
/// component, but they are not persisted — their values are derived from
/// formulas evaluated against the component's current tags.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ComputedSlot {
    /// The tag name that this computed slot produces.
    pub name: String,
    /// The formula used to calculate the value.
    pub formula: ComputedFormula,
}

/// Dynamic tag value — supports Haystack-compatible types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "val")]
pub enum DynValue {
    /// Null / absent value.
    Null,
    /// Haystack marker tag (presence = true).
    Marker,
    /// Boolean value.
    Bool(bool),
    /// Integer value.
    Int(i64),
    /// Floating-point value.
    Float(f64),
    /// String value.
    Str(String),
    /// Haystack Ref (e.g., `@p:demo:r:abc`).
    Ref(String),
}

/// Interner statistics returned by [`DynSlotStore::interner_stats`].
#[derive(Debug, Clone, Serialize)]
pub struct InternerStats {
    /// Total unique tag names interned.
    pub interned_count: usize,
    /// Total bytes used by interned strings.
    pub total_string_bytes: usize,
    /// Number of pre-interned common tag names.
    pub pre_interned: usize,
}

impl DynValue {
    /// Extract a numeric value as `f64`, converting Int to Float.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            DynValue::Float(f) => Some(*f),
            DynValue::Int(i) => Some(*i as f64),
            _ => None,
        }
    }

    /// Human-readable string representation for concatenation formulas.
    pub fn to_display_string(&self) -> String {
        match self {
            DynValue::Null => String::new(),
            DynValue::Marker => "\u{2713}".to_string(), // checkmark
            DynValue::Bool(b) => b.to_string(),
            DynValue::Int(i) => i.to_string(),
            DynValue::Float(f) => f.to_string(),
            DynValue::Str(s) => s.clone(),
            DynValue::Ref(r) => r.clone(),
        }
    }
}

/// Serializable form of the entire store (for JSON persistence).
#[derive(Serialize, Deserialize)]
struct PersistData {
    /// 1: every tag under its component id. 2: tags of channel components
    /// under their channel id in `channel_slots` (R-68).
    version: u32,
    /// Component ID → tag dictionary.
    slots: HashMap<u16, HashMap<String, DynValue>>,
    /// Channel id → tag dictionary, for components that stand for a
    /// channel: their component id is given anew at every start.
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    channel_slots: HashMap<u32, Tags>,
}

type Tags = HashMap<String, DynValue>;

/// The version `save` writes.
const PERSIST_VERSION: u32 = 2;

/// What `bind_channels` did with the loaded tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChannelBind {
    /// Channels whose tags from the file went onto their component.
    pub placed: usize,
    /// Channels with tags in the file that the engine does not have; the
    /// tags are kept and written back.
    pub waiting: Vec<u32>,
    /// Channel components whose tags come from a file that did not record
    /// channels; taken as the tags of the channel at that id now.
    pub assumed: usize,
    /// Tag dictionaries dropped: they sat under a channel component's id
    /// in a file that keeps channel tags by channel id, so they are no
    /// channel's (left by a component that is gone, or set before the
    /// binding).
    pub dropped: usize,
}

/// Dynamic slot store — side-car for all components.
///
/// Maps component IDs to dynamic key-value tag dictionaries.
/// Thread safety: the caller is responsible for synchronization (the SOX
/// server loop is single-threaded; REST access goes through `Arc<RwLock>`).
pub struct DynSlotStore {
    /// comp_id → dynamic tag dictionary.
    slots: HashMap<u16, HashMap<String, DynValue>>,
    /// Maximum tags per component.
    max_per_comp: usize,
    /// Maximum total tags across all components.
    max_total: usize,
    /// Current total tag count.
    total: usize,
    /// Budget for all names and values (see [`entry_bytes`]).
    max_total_bytes: usize,
    /// Current bytes of all names and values.
    bytes: usize,
    /// Dirty flag for persistence.
    dirty: bool,
    /// String interner for tag name deduplication and stats.
    interner: TagNameInterner,
    /// comp_id → list of computed (virtual) slot definitions.
    computed: HashMap<u16, Vec<ComputedSlot>>,
    /// Channel component id → channel id, as the tree has them (R-68).
    /// Empty until `bind_channels`.
    channel_of: HashMap<u16, u32>,
    /// The same, the other way.
    comp_of: HashMap<u32, u16>,
    /// Whether `bind_channels` ran since the last load.
    bound: bool,
    /// Tags by channel id whose channel has no component: read from the
    /// file before the binding, or their channel is not in the engine.
    /// Counted in `total` and `bytes`.
    waiting: HashMap<u32, Tags>,
    /// Version of the file that was loaded, if one was.
    loaded_version: Option<u32>,
    /// The loaded file is of an older version and no copy of it was kept
    /// yet; `save` keeps one before it rewrites the file.
    ///
    /// Shared with the snapshots of the store: the copy is kept where the
    /// file is written, off the store's lock (S-132).
    copy_owed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// What a save of the store writes: its tags as they were at one moment.
///
/// Taken under the store's lock ([`DynSlotStore::save_snapshot`]) and
/// written without it ([`DynSaveSnapshot::write`], S-132).
pub struct DynSaveSnapshot {
    data: PersistData,
    copy_owed: std::sync::Arc<std::sync::atomic::AtomicBool>,
    total: usize,
    components: usize,
}

impl DynSaveSnapshot {
    /// Write the snapshot to a JSON file.
    ///
    /// A file of an older version is copied to `<path>.bak` first; without
    /// the copy it is not rewritten. This is file I/O: on the runtime
    /// thread it belongs in `spawn_blocking`. It needs no lock of the store.
    pub fn write(self, path: &str) -> Result<(), String> {
        use std::sync::atomic::Ordering;
        if self.copy_owed.load(Ordering::Relaxed) && Path::new(path).exists() {
            keep_copy_of(path).map_err(|e| {
                format!("keep {path}.bak before the file changes version: {e}; not rewritten")
            })?;
            self.copy_owed.store(false, Ordering::Relaxed);
        }
        let json = serde_json::to_string_pretty(&self.data)
            .map_err(|e| format!("serialize dyn_slots: {e}"))?;

        // Write atomically: the new file is whole on the disk before it
        // takes the name, so a power cut leaves the old file or the new one.
        let tmp_path = format!("{path}.tmp");
        let started = std::time::Instant::now();
        super::durable::write_synced_or_remove(Path::new(&tmp_path), json.as_bytes())
            .map_err(|e| format!("write {tmp_path}: {e}"))?;
        std::fs::rename(&tmp_path, path)
            .map_err(|e| format!("rename {tmp_path} -> {path}: {e}"))?;
        super::durable::sync_dir_of(Path::new(path));

        info!(
            path,
            total = self.total,
            components = self.components,
            elapsed_ms = super::durable::elapsed_ms(started),
            "dyn_slots saved"
        );
        Ok(())
    }
}

impl DynSlotStore {
    /// Create a new empty store with the given limits.
    pub fn new(max_per_comp: usize, max_total: usize) -> Self {
        Self {
            slots: HashMap::new(),
            max_per_comp,
            max_total,
            total: 0,
            max_total_bytes: DEFAULT_MAX_TOTAL_BYTES,
            bytes: 0,
            dirty: false,
            interner: TagNameInterner::new(),
            computed: HashMap::new(),
            channel_of: HashMap::new(),
            comp_of: HashMap::new(),
            bound: false,
            waiting: HashMap::new(),
            loaded_version: None,
            copy_owed: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    /// Tell the store which component stands for which channel, as the
    /// component tree has them now (R-68). Tags loaded by channel id go
    /// onto their component; those of a channel that is not there wait and
    /// are written back. Called after `load`; a second call takes the
    /// tags off the old components first.
    pub fn bind_channels(&mut self, comp_of: &HashMap<u32, u16>) -> ChannelBind {
        let mut out = ChannelBind::default();
        // Unbind: tags go back under their channel.
        for (comp, channel) in std::mem::take(&mut self.channel_of) {
            if let Some(tags) = self.slots.remove(&comp) {
                self.waiting.insert(channel, tags);
            }
        }
        self.comp_of = comp_of.clone();
        self.channel_of = comp_of.iter().map(|(ch, comp)| (*comp, *ch)).collect();
        let first = !self.bound;
        // A file from before channel records has channel tags by
        // component id; a later one has none there.
        let by_comp_id_file = first && self.loaded_version.is_some_and(|v| v < PERSIST_VERSION);
        let by_channel_file = first && self.loaded_version.is_some_and(|v| v >= PERSIST_VERSION);
        self.bound = true;

        let mut channels: Vec<(u32, u16)> = comp_of.iter().map(|(ch, c)| (*ch, *c)).collect();
        channels.sort_unstable();
        for (channel, comp) in channels {
            match self.waiting.remove(&channel) {
                Some(tags) => {
                    // The channel's own record is believed over tags that
                    // sit under the component id.
                    if let Some(old) = self.slots.insert(comp, tags) {
                        self.forget(&old);
                        out.dropped += 1;
                    }
                    out.placed += 1;
                }
                None if by_comp_id_file && self.slots.contains_key(&comp) => out.assumed += 1,
                None if by_channel_file => {
                    if let Some(old) = self.slots.remove(&comp) {
                        self.forget(&old);
                        out.dropped += 1;
                    }
                }
                None => {}
            }
        }
        out.waiting = self.waiting.keys().copied().collect();
        out.waiting.sort_unstable();
        // Pinned to their channel at the next save, so that a later change
        // of the channels does not move them again.
        if out.assumed > 0 || out.dropped > 0 {
            self.dirty = true;
        }
        if out.assumed > 0 {
            warn!(
                components = out.assumed,
                "dyn_slots: tags on channel components come from a file that did not record their channels; taken as the tags of the channels at those ids now"
            );
        }
        if out.dropped > 0 {
            warn!(
                dropped = out.dropped,
                "dyn_slots: tags under a channel component's id that are not that channel's were dropped"
            );
        }
        if !out.waiting.is_empty() {
            warn!(
                channels = ?out.waiting,
                "dyn_slots: tags wait for channels the engine does not have; they are kept in the file and come back with the channel"
            );
        }
        out
    }

    /// Mark the store as changed, so that the next save pass writes it.
    /// For a save that failed: what is in memory is not on disk.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Whether `bind_channels` ran since the last load.
    pub fn is_bound(&self) -> bool {
        self.bound
    }

    /// The tags of a channel: those on its component, or those that wait
    /// for it.
    pub fn tags_of_channel(&self, channel_id: u32) -> Option<&HashMap<String, DynValue>> {
        match self.comp_of.get(&channel_id) {
            Some(comp) => self.slots.get(comp),
            None => self.waiting.get(&channel_id),
        }
    }

    /// Take a dictionary that left the store out of the counts.
    fn forget(&mut self, tags: &Tags) {
        self.total = self.total.saturating_sub(tags.len());
        let freed: usize = tags.iter().map(|(k, v)| entry_bytes(k, v)).sum();
        self.bytes = self.bytes.saturating_sub(freed);
    }

    /// Create a store with default limits.
    pub fn with_defaults() -> Self {
        Self::new(DEFAULT_MAX_PER_COMP, DEFAULT_MAX_TOTAL)
    }

    /// Replace the byte budget (default [`DEFAULT_MAX_TOTAL_BYTES`]).
    pub fn with_byte_limit(mut self, max_total_bytes: usize) -> Self {
        self.max_total_bytes = max_total_bytes;
        self
    }

    /// Current bytes of all tag names and values.
    pub fn total_bytes(&self) -> usize {
        self.bytes
    }

    fn check_bytes(&self, new_bytes: usize) -> Result<(), DynSlotError> {
        if new_bytes > self.max_total_bytes && new_bytes > self.bytes {
            return Err(DynSlotError::Limit(format!(
                "tags would use {new_bytes} bytes (limit {})",
                self.max_total_bytes
            )));
        }
        Ok(())
    }

    /// Get a single tag value for a component.
    pub fn get(&self, comp_id: u16, key: &str) -> Option<&DynValue> {
        self.slots.get(&comp_id).and_then(|tags| tags.get(key))
    }

    /// Set a single tag on a component. Returns the previous value if any.
    ///
    /// Returns `Err` (and writes nothing) if the name or value is refused or
    /// a count or byte limit would be exceeded.
    pub fn set(
        &mut self,
        comp_id: u16,
        key: String,
        value: DynValue,
    ) -> Result<Option<DynValue>, DynSlotError> {
        check_entry(&key, &value)?;
        let old = self
            .slots
            .get(&comp_id)
            .and_then(|t| t.get(&key))
            .map(|v| entry_bytes(&key, v))
            .unwrap_or(0);
        let new_bytes = self
            .bytes
            .saturating_sub(old)
            .saturating_add(entry_bytes(&key, &value));
        self.check_bytes(new_bytes)?;

        // Every limit is checked before the component entry exists, so a
        // refused write leaves no empty map behind.
        let current = self.slots.get(&comp_id);
        let is_new = current.is_none_or(|t| !t.contains_key(&key));
        if is_new {
            let current_len = current.map(|t| t.len()).unwrap_or(0);
            if current_len >= self.max_per_comp {
                return Err(DynSlotError::Limit(format!(
                    "component {comp_id} has {current_len} tags (max {})",
                    self.max_per_comp
                )));
            }
            if self.total >= self.max_total {
                return Err(DynSlotError::Limit(format!(
                    "total tag count {} reached limit {}",
                    self.total, self.max_total
                )));
            }
            // Intern only accepted keys (dedup stats / future wire
            // optimization); a rejected request must not grow it.
            self.interner.intern(&key);
            self.total += 1;
        }
        let prev = self.slots.entry(comp_id).or_default().insert(key, value);
        self.bytes = new_bytes;
        self.dirty = true;
        Ok(prev)
    }

    /// Merge `tags` into a component: all of them or none. Every name,
    /// value and limit is checked before anything is written.
    pub fn set_many(
        &mut self,
        comp_id: u16,
        tags: HashMap<String, DynValue>,
    ) -> Result<(), DynSlotError> {
        let existing = self.slots.get(&comp_id);
        let mut added = 0usize;
        let mut new_bytes = self.bytes;
        for (key, value) in &tags {
            check_entry(key, value)?;
            match existing.and_then(|t| t.get(key)) {
                Some(old) => new_bytes = new_bytes.saturating_sub(entry_bytes(key, old)),
                None => added += 1,
            }
            new_bytes = new_bytes.saturating_add(entry_bytes(key, value));
        }
        let comp_len = existing.map(|t| t.len()).unwrap_or(0);
        if comp_len + added > self.max_per_comp && added > 0 {
            return Err(DynSlotError::Limit(format!(
                "component {comp_id} would have {} tags (max {})",
                comp_len + added,
                self.max_per_comp
            )));
        }
        if self.total + added > self.max_total && added > 0 {
            return Err(DynSlotError::Limit(format!(
                "total tag count would be {} (limit {})",
                self.total + added,
                self.max_total
            )));
        }
        self.check_bytes(new_bytes)?;

        if tags.is_empty() {
            return Ok(());
        }
        let slot = self.slots.entry(comp_id).or_default();
        for (key, value) in tags {
            if !slot.contains_key(&key) {
                self.interner.intern(&key);
            }
            slot.insert(key, value);
        }
        self.total += added;
        self.bytes = new_bytes;
        self.dirty = true;
        Ok(())
    }

    /// Remove a single tag from a component. Returns the removed value if any.
    pub fn remove(&mut self, comp_id: u16, key: &str) -> Option<DynValue> {
        let tags = self.slots.get_mut(&comp_id)?;
        let removed = tags.remove(key)?;
        self.total -= 1;
        self.bytes = self.bytes.saturating_sub(entry_bytes(key, &removed));
        self.dirty = true;
        // Clean up empty maps to save memory.
        if tags.is_empty() {
            self.slots.remove(&comp_id);
        }
        Some(removed)
    }

    /// Get all dynamic tags for a component.
    pub fn get_all(&self, comp_id: u16) -> Option<&HashMap<String, DynValue>> {
        self.slots.get(&comp_id)
    }

    /// Bulk-set all tags for a component, replacing any existing tags.
    ///
    /// Returns `Err` if the new tag count would exceed limits.
    pub fn set_all(
        &mut self,
        comp_id: u16,
        tags: HashMap<String, DynValue>,
    ) -> Result<(), DynSlotError> {
        for (key, value) in &tags {
            check_entry(key, value)?;
        }
        // Only a result that grows past a limit is refused: a store loaded
        // over a limit can still shrink (as with the byte budget).
        let old_count = self.slots.get(&comp_id).map(|t| t.len()).unwrap_or(0);
        if tags.len() > self.max_per_comp && tags.len() > old_count {
            return Err(DynSlotError::Limit(format!(
                "tag count {} exceeds per-component limit {}",
                tags.len(),
                self.max_per_comp
            )));
        }

        // Calculate new total: subtract old count, add new count.
        let old = self.slots.get(&comp_id);
        let old_bytes: usize = old
            .map(|t| t.iter().map(|(k, v)| entry_bytes(k, v)).sum())
            .unwrap_or(0);
        let new_total = self.total - old_count + tags.len();
        if new_total > self.max_total && new_total > self.total {
            return Err(DynSlotError::Limit(format!(
                "new total {} would exceed limit {}",
                new_total, self.max_total
            )));
        }
        let new_bytes = tags
            .iter()
            .fold(self.bytes.saturating_sub(old_bytes), |acc, (k, v)| {
                acc.saturating_add(entry_bytes(k, v))
            });
        self.check_bytes(new_bytes)?;

        // Intern all tag names.
        for key in tags.keys() {
            self.interner.intern(key);
        }

        self.total = new_total;
        self.bytes = new_bytes;
        if tags.is_empty() {
            self.slots.remove(&comp_id);
        } else {
            self.slots.insert(comp_id, tags);
        }
        self.dirty = true;
        Ok(())
    }

    /// Remove all dynamic tags for a component (including computed slots).
    pub fn remove_all(&mut self, comp_id: u16) {
        if let Some(tags) = self.slots.remove(&comp_id) {
            self.total -= tags.len();
            let freed: usize = tags.iter().map(|(k, v)| entry_bytes(k, v)).sum();
            self.bytes = self.bytes.saturating_sub(freed);
            self.dirty = true;
        }
        self.computed.remove(&comp_id);
    }

    // ── Computed / Virtual Slots ─────────────────────────────

    /// Register a computed (virtual) slot for a component.
    ///
    /// Computed slots are evaluated at read time and never persisted.
    /// If a computed slot with the same name already exists, it is replaced.
    pub fn add_computed(&mut self, comp_id: u16, slot: ComputedSlot) {
        let slots = self.computed.entry(comp_id).or_default();
        // Replace existing computed slot with same name.
        if let Some(existing) = slots.iter_mut().find(|s| s.name == slot.name) {
            *existing = slot;
        } else {
            slots.push(slot);
        }
    }

    /// Remove a computed slot by name. Returns true if it existed.
    pub fn remove_computed(&mut self, comp_id: u16, name: &str) -> bool {
        if let Some(slots) = self.computed.get_mut(&comp_id) {
            let before = slots.len();
            slots.retain(|s| s.name != name);
            let after = slots.len();
            let removed = after < before;
            if slots.is_empty() {
                self.computed.remove(&comp_id);
            }
            removed
        } else {
            false
        }
    }

    /// Get the computed slot definitions for a component.
    pub fn get_computed(&self, comp_id: u16) -> Option<&[ComputedSlot]> {
        self.computed.get(&comp_id).map(|v| v.as_slice())
    }

    /// Get all tags for a component, including computed (virtual) slot values.
    ///
    /// Computed slots are evaluated against the component's current stored tags.
    /// If a computed slot has the same name as a stored tag, the stored tag wins.
    pub fn get_all_with_computed(&self, comp_id: u16) -> HashMap<String, DynValue> {
        let mut result = self.slots.get(&comp_id).cloned().unwrap_or_default();

        if let Some(computed) = self.computed.get(&comp_id) {
            for slot in computed {
                // Stored tags take precedence over computed slots.
                if !result.contains_key(&slot.name) {
                    let value = self.evaluate_formula(comp_id, &slot.formula);
                    result.insert(slot.name.clone(), value);
                }
            }
        }

        result
    }

    /// Evaluate a computed formula against the stored tags of a component.
    fn evaluate_formula(&self, comp_id: u16, formula: &ComputedFormula) -> DynValue {
        let tags = self.slots.get(&comp_id);

        match formula {
            ComputedFormula::Constant(val) => val.clone(),

            ComputedFormula::CopyTag(source) => tags
                .and_then(|t| t.get(source))
                .cloned()
                .unwrap_or(DynValue::Null),

            ComputedFormula::Concat(sources) => {
                let mut buf = String::new();
                if let Some(tags) = tags {
                    for src in sources {
                        if let Some(val) = tags.get(src) {
                            buf.push_str(&val.to_display_string());
                        }
                    }
                }
                DynValue::Str(buf)
            }

            ComputedFormula::NumericOp { left, op, right } => {
                let lval = tags.and_then(|t| t.get(left)).and_then(|v| v.as_f64());
                let rval = tags.and_then(|t| t.get(right)).and_then(|v| v.as_f64());
                match (lval, rval) {
                    (Some(l), Some(r)) => {
                        let result = match op {
                            NumericOp::Add => l + r,
                            NumericOp::Sub => l - r,
                            NumericOp::Mul => l * r,
                            NumericOp::Div => {
                                if r == 0.0 {
                                    return DynValue::Null;
                                }
                                l / r
                            }
                        };
                        DynValue::Float(result)
                    }
                    _ => DynValue::Null,
                }
            }

            ComputedFormula::TagExists {
                tag,
                true_val,
                false_val,
            } => {
                let exists = tags.map(|t| t.contains_key(tag)).unwrap_or(false);
                if exists {
                    true_val.clone()
                } else {
                    false_val.clone()
                }
            }
        }
    }

    // ── Interner Access ──────────────────────────────────────

    /// Get a reference to the tag name interner.
    pub fn interner(&self) -> &TagNameInterner {
        &self.interner
    }

    /// Get interner statistics: `{ interned_count, total_string_bytes, pre_interned }`.
    pub fn interner_stats(&self) -> InternerStats {
        let (count, bytes) = self.interner.stats();
        InternerStats {
            interned_count: count,
            total_string_bytes: bytes,
            pre_interned: COMMON_TAG_NAMES.len(),
        }
    }

    /// List all component IDs that have dynamic tags.
    pub fn comp_ids(&self) -> Vec<u16> {
        self.slots.keys().copied().collect()
    }

    /// Count tags for a specific component.
    pub fn tag_count(&self, comp_id: u16) -> usize {
        self.slots.get(&comp_id).map(|t| t.len()).unwrap_or(0)
    }

    /// Total tag count across all components.
    pub fn total_count(&self) -> usize {
        self.total
    }

    /// Follow components that were given another id (R-67): the tags and
    /// computed slots under each old id go to the new one. All are taken
    /// out first, so a new id that is another one's old id is no clash.
    /// Tags already under a new id stay; the moved ones are dropped then.
    pub fn move_components(&mut self, moves: &[(u16, u16)]) {
        let taken: Vec<_> = moves
            .iter()
            .map(|(old, new)| (*new, self.slots.remove(old), self.computed.remove(old)))
            .collect();
        for (new, tags, computed) in taken {
            if let Some(tags) = tags {
                match self.slots.entry(new) {
                    std::collections::hash_map::Entry::Occupied(_) => {
                        warn!(
                            comp_id = new,
                            "dyn_slots: a moved component's tags are dropped; its new id already has tags"
                        );
                        self.total = self.total.saturating_sub(tags.len());
                        let freed: usize = tags.iter().map(|(k, v)| entry_bytes(k, v)).sum();
                        self.bytes = self.bytes.saturating_sub(freed);
                    }
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        slot.insert(tags);
                    }
                }
                self.dirty = true;
            }
            if let Some(computed) = computed {
                self.computed.entry(new).or_insert(computed);
            }
        }
    }

    /// Return and clear the dirty flag.
    pub fn take_dirty(&mut self) -> bool {
        let was = self.dirty;
        self.dirty = false;
        was
    }

    /// Check if the store has been modified since last save.
    pub fn is_dirty(&self) -> bool {
        self.dirty
    }

    /// Serialize the store to a JSON file, on the calling thread.
    ///
    /// Tags of channel components are written under their channel id. A
    /// file of an older version is copied to `<path>.bak` first; without
    /// the copy it is not rewritten. On the runtime thread, take a
    /// [`save_snapshot`](Self::save_snapshot) and write it in
    /// `spawn_blocking` instead.
    pub fn save(&self, path: &str) -> Result<(), String> {
        self.save_snapshot().write(path)
    }

    /// What a save would write now. Nothing is written here; the caller
    /// holds the store's lock (S-132).
    pub fn save_snapshot(&self) -> DynSaveSnapshot {
        let mut data = PersistData {
            version: PERSIST_VERSION,
            slots: HashMap::new(),
            channel_slots: self.waiting.clone(),
        };
        for (comp, tags) in &self.slots {
            match self.channel_of.get(comp) {
                Some(channel) => {
                    data.channel_slots.insert(*channel, tags.clone());
                }
                None => {
                    data.slots.insert(*comp, tags.clone());
                }
            }
        }
        DynSaveSnapshot {
            data,
            copy_owed: self.copy_owed.clone(),
            total: self.total,
            components: self.slots.len(),
        }
    }

    /// Load the store from a JSON file.
    ///
    /// If the file does not exist, this is a no-op (fresh start).
    pub fn load(&mut self, path: &str) -> Result<usize, String> {
        let p = Path::new(path);
        if !p.exists() {
            debug!(path, "dyn_slots: no persistence file, starting empty");
            return Ok(0);
        }

        let json = std::fs::read_to_string(p).map_err(|e| format!("read {path}: {e}"))?;
        let data: PersistData = match serde_json::from_str(&json) {
            Ok(d) => d,
            Err(e) => {
                // Corrupt file: log warning and start fresh rather than blocking startup.
                // The next save writes over it, so what it held is kept beside it.
                let aside = format!("{path}.corrupt");
                let kept = std::fs::copy(path, &aside).is_ok();
                warn!(
                    path,
                    error = %e,
                    kept_as_corrupt = kept,
                    "dyn_slots: corrupt persistence file, starting empty"
                );
                return Ok(0);
            }
        };

        if data.version > PERSIST_VERSION {
            warn!(
                path,
                version = data.version,
                "dyn_slots: the file is of a newer version; what this version knows of it is loaded"
            );
        }

        // Validate and count.
        let mut total = 0usize;
        for tags in data.channel_slots.values() {
            total += tags.len().min(self.max_per_comp);
        }
        for (comp_id, tags) in &data.slots {
            if tags.len() > self.max_per_comp {
                warn!(
                    comp_id,
                    count = tags.len(),
                    max = self.max_per_comp,
                    "dyn_slots: truncating tags over per-comp limit on load"
                );
            }
            total += tags.len().min(self.max_per_comp);
        }

        if total > self.max_total {
            warn!(
                total,
                max = self.max_total,
                "dyn_slots: loaded tag count exceeds total limit"
            );
        }

        // Apply (trusting the file for now, just count accurately).
        // Intern loaded names that pass the rule; a legacy name of any
        // length stays out of the interner (R-48).
        for tags in data.slots.values().chain(data.channel_slots.values()) {
            for key in tags.keys().filter(|k| is_valid_tag_name(k)) {
                self.interner.intern(key);
            }
        }
        self.slots = data.slots;
        // By channel id until `bind_channels` says which component each is.
        self.waiting = data.channel_slots;
        self.channel_of.clear();
        self.comp_of.clear();
        self.bound = false;
        self.loaded_version = Some(data.version);
        // Any other version loses something when this one rewrites it.
        self.copy_owed.store(
            data.version != PERSIST_VERSION,
            std::sync::atomic::Ordering::Relaxed,
        );
        self.total = self
            .slots
            .values()
            .chain(self.waiting.values())
            .map(|t| t.len())
            .sum();
        self.bytes = self
            .slots
            .values()
            .chain(self.waiting.values())
            .flat_map(|t| t.iter())
            .fold(0usize, |acc, (k, v)| acc.saturating_add(entry_bytes(k, v)));
        self.dirty = false;

        // Tags written before S-46 are kept even when they break today's
        // rules; they can be read and deleted, not rewritten (R-48).
        let legacy = self
            .slots
            .values()
            .chain(self.waiting.values())
            .flat_map(|t| t.iter())
            .filter(|(k, v)| check_entry(k, v).is_err())
            .count();
        if legacy > 0 {
            warn!(
                path,
                count = legacy,
                "dyn_slots: loaded tags break the name or value rules; kept, but cannot be rewritten"
            );
        }
        if self.bytes > self.max_total_bytes {
            warn!(
                path,
                bytes = self.bytes,
                max = self.max_total_bytes,
                "dyn_slots: loaded tags exceed the byte budget; new tags are refused until some are removed"
            );
        }

        info!(
            path,
            components = self.slots.len(),
            total_tags = self.total,
            "dyn_slots loaded"
        );
        Ok(self.total)
    }
}

/// Keep the file as it is in `<path>.bak`. The copy is complete before an
/// older one is replaced.
fn keep_copy_of(path: &str) -> std::io::Result<()> {
    let backup = format!("{path}.bak");
    let fresh = format!("{backup}.tmp");
    // On the disk before it takes the place of the older copy.
    let placed = std::fs::copy(path, &fresh)
        .and_then(|_| super::durable::sync_file(Path::new(&fresh)))
        .and_then(|()| std::fs::rename(&fresh, &backup));
    match placed {
        Ok(()) => super::durable::sync_dir_of(Path::new(&backup)),
        Err(_) => {
            let _ = std::fs::remove_file(&fresh);
        }
    }
    placed
}

impl Default for DynSlotStore {
    fn default() -> Self {
        Self::with_defaults()
    }
}

// ── Tests ──────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_store_is_empty() {
        let store = DynSlotStore::with_defaults();
        assert_eq!(store.total_count(), 0);
        assert!(store.comp_ids().is_empty());
        assert!(!store.is_dirty());
    }

    #[test]
    fn set_and_get_single_tag() {
        let mut store = DynSlotStore::with_defaults();
        let result = store.set(10, "devEUI".into(), DynValue::Str("A81758".into()));
        assert!(result.is_ok());
        assert_eq!(result.unwrap(), None); // no previous

        let val = store.get(10, "devEUI");
        assert_eq!(val, Some(&DynValue::Str("A81758".into())));
        assert_eq!(store.total_count(), 1);
        assert!(store.is_dirty());
    }

    #[test]
    fn set_replaces_existing_tag() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "rssi".into(), DynValue::Int(-72)).unwrap();
        let prev = store.set(10, "rssi".into(), DynValue::Int(-65)).unwrap();
        assert_eq!(prev, Some(DynValue::Int(-72)));
        assert_eq!(store.get(10, "rssi"), Some(&DynValue::Int(-65)));
        assert_eq!(store.total_count(), 1); // count unchanged
    }

    #[test]
    fn remove_single_tag() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "foo".into(), DynValue::Marker).unwrap();
        assert_eq!(store.total_count(), 1);

        let removed = store.remove(10, "foo");
        assert_eq!(removed, Some(DynValue::Marker));
        assert_eq!(store.total_count(), 0);
        assert!(store.comp_ids().is_empty()); // empty map cleaned up
    }

    #[test]
    fn remove_nonexistent_tag_returns_none() {
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.remove(999, "nope"), None);
    }

    #[test]
    fn get_all_tags_for_component() {
        let mut store = DynSlotStore::with_defaults();
        store.set(5, "a".into(), DynValue::Int(1)).unwrap();
        store.set(5, "b".into(), DynValue::Bool(true)).unwrap();
        store.set(5, "c".into(), DynValue::Null).unwrap();

        let tags = store.get_all(5).unwrap();
        assert_eq!(tags.len(), 3);
        assert_eq!(tags.get("a"), Some(&DynValue::Int(1)));
    }

    #[test]
    fn get_all_returns_none_for_unknown_comp() {
        let store = DynSlotStore::with_defaults();
        assert!(store.get_all(999).is_none());
    }

    #[test]
    fn set_all_bulk_replace() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "old".into(), DynValue::Marker).unwrap();
        assert_eq!(store.total_count(), 1);

        let mut new_tags = HashMap::new();
        new_tags.insert("x".into(), DynValue::Float(1.5));
        new_tags.insert("y".into(), DynValue::Float(2.5));
        store.set_all(10, new_tags).unwrap();

        assert_eq!(store.total_count(), 2); // old tag removed, 2 new
        assert!(store.get(10, "old").is_none());
        assert_eq!(store.get(10, "x"), Some(&DynValue::Float(1.5)));
    }

    #[test]
    fn set_all_with_empty_map_removes_component() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set_all(10, HashMap::new()).unwrap();
        assert_eq!(store.total_count(), 0);
        assert!(store.comp_ids().is_empty());
    }

    #[test]
    fn remove_all_tags_for_component() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set(10, "b".into(), DynValue::Int(42)).unwrap();
        store.set(20, "c".into(), DynValue::Marker).unwrap();
        assert_eq!(store.total_count(), 3);

        store.remove_all(10);
        assert_eq!(store.total_count(), 1);
        assert!(store.get_all(10).is_none());
        assert!(store.get_all(20).is_some());
    }

    #[test]
    fn remove_all_on_nonexistent_is_noop() {
        let mut store = DynSlotStore::with_defaults();
        store.remove_all(999); // should not panic
        assert_eq!(store.total_count(), 0);
    }

    #[test]
    fn comp_ids_returns_all_with_tags() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set(20, "b".into(), DynValue::Marker).unwrap();
        store.set(30, "c".into(), DynValue::Marker).unwrap();

        let mut ids = store.comp_ids();
        ids.sort();
        assert_eq!(ids, vec![10, 20, 30]);
    }

    #[test]
    fn tag_count_per_component() {
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.tag_count(10), 0);
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set(10, "b".into(), DynValue::Marker).unwrap();
        assert_eq!(store.tag_count(10), 2);
    }

    #[test]
    fn per_comp_limit_enforced() {
        let mut store = DynSlotStore::new(2, 1000);
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set(10, "b".into(), DynValue::Marker).unwrap();
        let err = store.set(10, "c".into(), DynValue::Marker);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("max 2"));
    }

    #[test]
    fn total_limit_enforced() {
        let mut store = DynSlotStore::new(100, 3);
        store.set(1, "a".into(), DynValue::Marker).unwrap();
        store.set(2, "b".into(), DynValue::Marker).unwrap();
        store.set(3, "c".into(), DynValue::Marker).unwrap();
        let err = store.set(4, "d".into(), DynValue::Marker);
        assert!(err.is_err());
        assert!(err.unwrap_err().to_string().contains("limit 3"));
    }

    #[test]
    fn set_all_rejects_over_per_comp_limit() {
        let mut store = DynSlotStore::new(2, 1000);
        let mut tags = HashMap::new();
        tags.insert("a".into(), DynValue::Marker);
        tags.insert("b".into(), DynValue::Marker);
        tags.insert("c".into(), DynValue::Marker);
        let err = store.set_all(10, tags);
        assert!(err.is_err());
    }

    #[test]
    fn set_all_rejects_over_total_limit() {
        let mut store = DynSlotStore::new(100, 3);
        store.set(1, "x".into(), DynValue::Marker).unwrap();
        store.set(2, "y".into(), DynValue::Marker).unwrap();

        let mut tags = HashMap::new();
        tags.insert("a".into(), DynValue::Marker);
        tags.insert("b".into(), DynValue::Marker);
        // total would be 2 (existing on other comps) + 2 (new) = 4 > 3
        let err = store.set_all(10, tags);
        assert!(err.is_err());
    }

    #[test]
    fn take_dirty_returns_and_clears() {
        let mut store = DynSlotStore::with_defaults();
        assert!(!store.take_dirty());

        store.set(1, "a".into(), DynValue::Marker).unwrap();
        assert!(store.take_dirty());
        assert!(!store.take_dirty()); // cleared
    }

    #[test]
    fn all_dyn_value_variants() {
        let mut store = DynSlotStore::with_defaults();
        store.set(1, "null".into(), DynValue::Null).unwrap();
        store.set(1, "marker".into(), DynValue::Marker).unwrap();
        store.set(1, "bool".into(), DynValue::Bool(true)).unwrap();
        store.set(1, "int".into(), DynValue::Int(42)).unwrap();
        store.set(1, "float".into(), DynValue::Float(3.14)).unwrap();
        store
            .set(1, "str".into(), DynValue::Str("hello".into()))
            .unwrap();
        store
            .set(1, "ref".into(), DynValue::Ref("@p:demo".into()))
            .unwrap();

        assert_eq!(store.tag_count(1), 7);
        assert_eq!(store.get(1, "null"), Some(&DynValue::Null));
        assert_eq!(store.get(1, "marker"), Some(&DynValue::Marker));
        assert_eq!(store.get(1, "bool"), Some(&DynValue::Bool(true)));
        assert_eq!(store.get(1, "int"), Some(&DynValue::Int(42)));
        assert_eq!(store.get(1, "float"), Some(&DynValue::Float(3.14)));
        assert_eq!(store.get(1, "str"), Some(&DynValue::Str("hello".into())));
        assert_eq!(store.get(1, "ref"), Some(&DynValue::Ref("@p:demo".into())));
    }

    #[test]
    fn move_components_carries_tags_to_the_new_id() {
        let mut store = DynSlotStore::with_defaults();
        store.set(102, "zone".into(), DynValue::Int(3)).unwrap();
        store.set(102, "site".into(), DynValue::Marker).unwrap();
        store.set(103, "floor".into(), DynValue::Int(1)).unwrap();
        let (total, bytes) = (store.total_count(), store.total_bytes());
        store.take_dirty();

        // 102 -> 103 and 103 -> 104 in one go: nothing is overwritten.
        store.move_components(&[(102, 103), (103, 104)]);
        assert!(store.get_all(102).is_none());
        assert_eq!(store.get(103, "zone"), Some(&DynValue::Int(3)));
        assert_eq!(store.tag_count(103), 2);
        assert_eq!(store.get(104, "floor"), Some(&DynValue::Int(1)));
        assert_eq!((store.total_count(), store.total_bytes()), (total, bytes));
        assert!(store.take_dirty());

        // Nothing under the old id: nothing happens.
        store.move_components(&[(500, 501)]);
        assert!(!store.take_dirty());
    }

    #[test]
    fn move_components_keeps_what_the_new_id_already_has() {
        let mut store = DynSlotStore::with_defaults();
        store.set(102, "zone".into(), DynValue::Int(3)).unwrap();
        store.set(200, "kept".into(), DynValue::Int(9)).unwrap();
        store.move_components(&[(102, 200)]);
        assert!(store.get_all(102).is_none());
        assert_eq!(store.get(200, "kept"), Some(&DynValue::Int(9)));
        assert_eq!(store.get(200, "zone"), None);
        assert_eq!(store.total_count(), 1);
    }

    #[test]
    fn persistence_round_trip() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        let path_str = path.to_str().unwrap();

        let mut store = DynSlotStore::with_defaults();
        store
            .set(10, "devEUI".into(), DynValue::Str("A81758".into()))
            .unwrap();
        store.set(10, "rssi".into(), DynValue::Int(-72)).unwrap();
        store
            .set(20, "address".into(), DynValue::Int(40001))
            .unwrap();
        store
            .set(20, "enabled".into(), DynValue::Bool(true))
            .unwrap();
        store.set(20, "point".into(), DynValue::Marker).unwrap();
        store.set(30, "scale".into(), DynValue::Float(0.1)).unwrap();
        store
            .set(30, "ref".into(), DynValue::Ref("@p:demo:r:abc".into()))
            .unwrap();
        store.set(30, "empty".into(), DynValue::Null).unwrap();

        store.save(path_str).expect("save should succeed");
        assert!(path.exists());

        // Load into a new store.
        let mut store2 = DynSlotStore::with_defaults();
        let loaded = store2.load(path_str).expect("load should succeed");
        assert_eq!(loaded, 8);
        assert_eq!(store2.total_count(), 8);
        assert_eq!(
            store2.get(10, "devEUI"),
            Some(&DynValue::Str("A81758".into()))
        );
        assert_eq!(store2.get(10, "rssi"), Some(&DynValue::Int(-72)));
        assert_eq!(store2.get(20, "address"), Some(&DynValue::Int(40001)));
        assert_eq!(store2.get(20, "enabled"), Some(&DynValue::Bool(true)));
        assert_eq!(store2.get(20, "point"), Some(&DynValue::Marker));
        assert_eq!(store2.get(30, "scale"), Some(&DynValue::Float(0.1)));
        assert_eq!(
            store2.get(30, "ref"),
            Some(&DynValue::Ref("@p:demo:r:abc".into()))
        );
        assert_eq!(store2.get(30, "empty"), Some(&DynValue::Null));

        // Loaded store should not be dirty.
        assert!(!store2.is_dirty());
    }

    #[test]
    fn load_nonexistent_file_is_noop() {
        let mut store = DynSlotStore::with_defaults();
        let loaded = store
            .load("/nonexistent/path/dyn_slots.json")
            .expect("should succeed");
        assert_eq!(loaded, 0);
        assert_eq!(store.total_count(), 0);
    }

    #[test]
    fn persistence_survives_empty_store() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        let path_str = path.to_str().unwrap();

        let store = DynSlotStore::with_defaults();
        store.save(path_str).expect("save empty");

        let mut store2 = DynSlotStore::with_defaults();
        let loaded = store2.load(path_str).expect("load empty");
        assert_eq!(loaded, 0);
    }

    #[test]
    fn component_delete_cleanup() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Marker).unwrap();
        store.set(10, "b".into(), DynValue::Int(42)).unwrap();
        store.set(20, "c".into(), DynValue::Marker).unwrap();

        // Simulate component delete: remove_all for the deleted comp.
        store.remove_all(10);
        assert_eq!(store.total_count(), 1);
        assert!(store.get_all(10).is_none());
        assert_eq!(store.get(20, "c"), Some(&DynValue::Marker));
    }

    #[test]
    fn persistence_after_modifications() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        let path_str = path.to_str().unwrap();

        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Int(1)).unwrap();
        store.set(10, "b".into(), DynValue::Int(2)).unwrap();
        store.set(20, "c".into(), DynValue::Int(3)).unwrap();

        // Remove one tag, modify another
        store.remove(10, "a");
        store.set(10, "b".into(), DynValue::Int(99)).unwrap();

        store.save(path_str).unwrap();

        let mut store2 = DynSlotStore::with_defaults();
        store2.load(path_str).unwrap();
        assert_eq!(store2.total_count(), 2);
        assert!(store2.get(10, "a").is_none());
        assert_eq!(store2.get(10, "b"), Some(&DynValue::Int(99)));
        assert_eq!(store2.get(20, "c"), Some(&DynValue::Int(3)));
    }

    #[test]
    fn load_corrupt_file_starts_empty() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        std::fs::write(&path, "{ this is not valid json !!!").expect("write corrupt");

        let mut store = DynSlotStore::with_defaults();
        let loaded = store
            .load(path.to_str().unwrap())
            .expect("should not error on corrupt");
        assert_eq!(loaded, 0);
        assert_eq!(store.total_count(), 0);
    }

    #[test]
    fn dyn_value_serde_round_trip() {
        // Ensure all variants survive JSON round-trip.
        let values = vec![
            ("null", DynValue::Null),
            ("marker", DynValue::Marker),
            ("bool", DynValue::Bool(false)),
            ("int", DynValue::Int(i64::MIN)),
            ("float", DynValue::Float(f64::MAX)),
            ("str", DynValue::Str("hello\nworld".into())),
            ("ref", DynValue::Ref("@p:demo:r:abc".into())),
        ];

        for (name, val) in values {
            let json = serde_json::to_string(&val).expect("serialize");
            let back: DynValue = serde_json::from_str(&json).expect("deserialize");
            assert_eq!(val, back, "round-trip failed for {name}: {json}");
        }
    }

    // ── TagNameInterner Tests ────────────────────────────────

    #[test]
    fn interner_pre_interns_common_names() {
        let interner = TagNameInterner::new();
        assert!(
            interner.len() >= 28,
            "should have pre-interned common names"
        );
        // Verify a few known common names.
        assert!(interner.get_id("dis").is_some());
        assert!(interner.get_id("unit").is_some());
        assert!(interner.get_id("modbusAddr").is_some());
        assert!(interner.get_id("devEUI").is_some());
        assert!(interner.get_id("enabled").is_some());
    }

    #[test]
    fn interner_intern_and_resolve() {
        let mut interner = TagNameInterner::new();
        let id = interner.intern("customTag").unwrap();
        assert_eq!(interner.resolve(id), Some("customTag"));
    }

    #[test]
    fn interner_dedup_same_name() {
        let mut interner = TagNameInterner::new();
        let id1 = interner.intern("myTag");
        let id2 = interner.intern("myTag");
        assert_eq!(id1, id2, "same name must return same ID");
        let before = interner.len();
        interner.intern("myTag");
        assert_eq!(interner.len(), before, "no growth on duplicate intern");
    }

    #[test]
    fn interner_get_id_without_interning() {
        let interner = TagNameInterner::new();
        assert!(interner.get_id("dis").is_some());
        assert!(interner.get_id("nonExistentTag12345").is_none());
    }

    #[test]
    fn interner_stats_reports_bytes() {
        let mut interner = TagNameInterner::new();
        let (count_before, bytes_before) = interner.stats();
        interner.intern("extra");
        let (count_after, bytes_after) = interner.stats();
        assert_eq!(count_after, count_before + 1);
        assert_eq!(bytes_after, bytes_before + 5); // "extra" = 5 bytes
    }

    #[test]
    fn full_interner_stops_without_reusing_ids() {
        let common = COMMON_TAG_NAMES.len();
        let mut interner = TagNameInterner::with_limit(common + 2);
        let a = interner.intern("extraA").unwrap();
        let b = interner.intern("extraB").unwrap();
        assert_eq!(interner.intern("extraC"), None);
        assert_eq!(interner.len(), common + 2);
        // Existing IDs still resolve to their own names.
        assert_eq!(interner.intern("extraA"), Some(a));
        assert_eq!(interner.resolve(b), Some("extraB"));
        assert_eq!(interner.resolve(0), Some(COMMON_TAG_NAMES[0]));
    }

    #[test]
    fn interner_limit_covers_the_whole_id_space() {
        // IDs 0..=u16::MAX; the old code wrapped the next ID back to 0.
        let interner = TagNameInterner::with_limit(usize::MAX);
        assert_eq!(interner.limit, MAX_INTERNED_TAG_NAMES);
        assert_eq!(u16::try_from(MAX_INTERNED_TAG_NAMES - 1), Ok(u16::MAX));
    }

    #[test]
    fn rejected_set_does_not_intern_the_key() {
        let mut store = DynSlotStore::new(1, 10);
        store.set(1, "first".into(), DynValue::Bool(true)).unwrap();
        let before = store.interner().len();
        assert!(store
            .set(1, "rejectedKey".into(), DynValue::Bool(true))
            .is_err());
        assert_eq!(store.interner().len(), before);
        assert!(store.interner().get_id("rejectedKey").is_none());
    }

    #[test]
    fn interner_resolve_invalid_id() {
        let interner = TagNameInterner::new();
        assert!(interner.resolve(60000).is_none());
    }

    #[test]
    fn store_interns_tag_names_on_set() {
        let mut store = DynSlotStore::with_defaults();
        let before = store.interner().len();
        store
            .set(1, "customDriverTag".into(), DynValue::Marker)
            .unwrap();
        assert!(store.interner().get_id("customDriverTag").is_some());
        assert_eq!(store.interner().len(), before + 1);
    }

    #[test]
    fn store_interns_tag_names_on_set_all() {
        let mut store = DynSlotStore::with_defaults();
        let mut tags = HashMap::new();
        tags.insert("bulkTag1".into(), DynValue::Int(1));
        tags.insert("bulkTag2".into(), DynValue::Int(2));
        store.set_all(10, tags).unwrap();
        assert!(store.interner().get_id("bulkTag1").is_some());
        assert!(store.interner().get_id("bulkTag2").is_some());
    }

    #[test]
    fn store_interner_stats() {
        let store = DynSlotStore::with_defaults();
        let stats = store.interner_stats();
        assert!(stats.interned_count >= 28);
        assert_eq!(stats.pre_interned, COMMON_TAG_NAMES.len());
        assert!(stats.total_string_bytes > 0);
    }

    // ── Computed Slot Tests ──────────────────────────────────

    #[test]
    fn computed_constant() {
        let mut store = DynSlotStore::with_defaults();
        store.add_computed(
            10,
            ComputedSlot {
                name: "version".into(),
                formula: ComputedFormula::Constant(DynValue::Str("1.0".into())),
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("version"), Some(&DynValue::Str("1.0".into())));
    }

    #[test]
    fn computed_copy_tag() {
        let mut store = DynSlotStore::with_defaults();
        store
            .set(10, "dis".into(), DynValue::Str("Room Temp".into()))
            .unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "label".into(),
                formula: ComputedFormula::CopyTag("dis".into()),
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("label"), Some(&DynValue::Str("Room Temp".into())));
    }

    #[test]
    fn computed_copy_tag_missing_source() {
        let mut store = DynSlotStore::with_defaults();
        store.add_computed(
            10,
            ComputedSlot {
                name: "label".into(),
                formula: ComputedFormula::CopyTag("nonexistent".into()),
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("label"), Some(&DynValue::Null));
    }

    #[test]
    fn computed_concat() {
        let mut store = DynSlotStore::with_defaults();
        store
            .set(10, "first".into(), DynValue::Str("Room".into()))
            .unwrap();
        store
            .set(10, "sep".into(), DynValue::Str(" - ".into()))
            .unwrap();
        store
            .set(10, "second".into(), DynValue::Str("Temp".into()))
            .unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "fullName".into(),
                formula: ComputedFormula::Concat(vec![
                    "first".into(),
                    "sep".into(),
                    "second".into(),
                ]),
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(
            all.get("fullName"),
            Some(&DynValue::Str("Room - Temp".into()))
        );
    }

    #[test]
    fn computed_numeric_add() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(10.0)).unwrap();
        store.set(10, "b".into(), DynValue::Int(5)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "sum".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Add,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("sum"), Some(&DynValue::Float(15.0)));
    }

    #[test]
    fn computed_numeric_sub() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(10.0)).unwrap();
        store.set(10, "b".into(), DynValue::Float(3.0)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "diff".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Sub,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("diff"), Some(&DynValue::Float(7.0)));
    }

    #[test]
    fn computed_numeric_mul() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(4.0)).unwrap();
        store.set(10, "b".into(), DynValue::Float(2.5)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "product".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Mul,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("product"), Some(&DynValue::Float(10.0)));
    }

    #[test]
    fn computed_numeric_div() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(10.0)).unwrap();
        store.set(10, "b".into(), DynValue::Float(4.0)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "ratio".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Div,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("ratio"), Some(&DynValue::Float(2.5)));
    }

    #[test]
    fn computed_numeric_div_by_zero() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(10.0)).unwrap();
        store.set(10, "b".into(), DynValue::Float(0.0)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "ratio".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Div,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("ratio"), Some(&DynValue::Null));
    }

    #[test]
    fn computed_numeric_missing_operand() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Float(10.0)).unwrap();
        // "b" is missing
        store.add_computed(
            10,
            ComputedSlot {
                name: "sum".into(),
                formula: ComputedFormula::NumericOp {
                    left: "a".into(),
                    op: NumericOp::Add,
                    right: "b".into(),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("sum"), Some(&DynValue::Null));
    }

    #[test]
    fn computed_tag_exists_true() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "point".into(), DynValue::Marker).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "isPoint".into(),
                formula: ComputedFormula::TagExists {
                    tag: "point".into(),
                    true_val: DynValue::Bool(true),
                    false_val: DynValue::Bool(false),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("isPoint"), Some(&DynValue::Bool(true)));
    }

    #[test]
    fn computed_tag_exists_false() {
        let mut store = DynSlotStore::with_defaults();
        // "point" not set
        store.add_computed(
            10,
            ComputedSlot {
                name: "isPoint".into(),
                formula: ComputedFormula::TagExists {
                    tag: "point".into(),
                    true_val: DynValue::Bool(true),
                    false_val: DynValue::Bool(false),
                },
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("isPoint"), Some(&DynValue::Bool(false)));
    }

    #[test]
    fn computed_stored_tag_takes_precedence() {
        let mut store = DynSlotStore::with_defaults();
        store
            .set(10, "label".into(), DynValue::Str("stored".into()))
            .unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "label".into(),
                formula: ComputedFormula::Constant(DynValue::Str("computed".into())),
            },
        );
        let all = store.get_all_with_computed(10);
        // Stored tag should win over computed slot with same name.
        assert_eq!(all.get("label"), Some(&DynValue::Str("stored".into())));
    }

    #[test]
    fn computed_not_persisted() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        let path_str = path.to_str().unwrap();

        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Int(1)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "doubled".into(),
                formula: ComputedFormula::Constant(DynValue::Int(2)),
            },
        );
        store.save(path_str).unwrap();

        // Load into a new store — computed slots should NOT be restored.
        let mut store2 = DynSlotStore::with_defaults();
        store2.load(path_str).unwrap();
        assert_eq!(store2.get_computed(10), None);
        // Stored tags are restored.
        assert_eq!(store2.get(10, "a"), Some(&DynValue::Int(1)));
    }

    #[test]
    fn computed_get_all_without_computed_excludes_them() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Int(1)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "computed_tag".into(),
                formula: ComputedFormula::Constant(DynValue::Int(99)),
            },
        );
        // get_all (the original method) should NOT include computed slots.
        let stored = store.get_all(10).unwrap();
        assert!(!stored.contains_key("computed_tag"));
        assert_eq!(stored.len(), 1);
    }

    #[test]
    fn computed_replace_existing_slot() {
        let mut store = DynSlotStore::with_defaults();
        store.add_computed(
            10,
            ComputedSlot {
                name: "ver".into(),
                formula: ComputedFormula::Constant(DynValue::Str("1.0".into())),
            },
        );
        store.add_computed(
            10,
            ComputedSlot {
                name: "ver".into(),
                formula: ComputedFormula::Constant(DynValue::Str("2.0".into())),
            },
        );
        let slots = store.get_computed(10).unwrap();
        assert_eq!(slots.len(), 1);
        let all = store.get_all_with_computed(10);
        assert_eq!(all.get("ver"), Some(&DynValue::Str("2.0".into())));
    }

    #[test]
    fn computed_remove() {
        let mut store = DynSlotStore::with_defaults();
        store.add_computed(
            10,
            ComputedSlot {
                name: "temp".into(),
                formula: ComputedFormula::Constant(DynValue::Int(0)),
            },
        );
        assert!(store.remove_computed(10, "temp"));
        assert!(!store.remove_computed(10, "temp")); // already gone
        assert!(store.get_computed(10).is_none());
    }

    #[test]
    fn computed_remove_all_cleans_computed() {
        let mut store = DynSlotStore::with_defaults();
        store.set(10, "a".into(), DynValue::Int(1)).unwrap();
        store.add_computed(
            10,
            ComputedSlot {
                name: "comp_tag".into(),
                formula: ComputedFormula::Constant(DynValue::Int(2)),
            },
        );
        store.remove_all(10);
        assert!(store.get_computed(10).is_none());
        assert!(store.get_all(10).is_none());
    }

    #[test]
    fn dyn_value_as_f64() {
        assert_eq!(DynValue::Float(3.14).as_f64(), Some(3.14));
        assert_eq!(DynValue::Int(42).as_f64(), Some(42.0));
        assert_eq!(DynValue::Str("nope".into()).as_f64(), None);
        assert_eq!(DynValue::Null.as_f64(), None);
        assert_eq!(DynValue::Marker.as_f64(), None);
    }

    #[test]
    fn dyn_value_display_string() {
        assert_eq!(DynValue::Null.to_display_string(), "");
        assert_eq!(DynValue::Bool(true).to_display_string(), "true");
        assert_eq!(DynValue::Int(42).to_display_string(), "42");
        assert_eq!(DynValue::Float(1.5).to_display_string(), "1.5");
        assert_eq!(DynValue::Str("hello".into()).to_display_string(), "hello");
        assert_eq!(DynValue::Ref("@ref".into()).to_display_string(), "@ref");
    }

    #[test]
    fn computed_on_empty_component() {
        let mut store = DynSlotStore::with_defaults();
        // Component 10 has NO stored tags, only computed slots.
        store.add_computed(
            10,
            ComputedSlot {
                name: "always".into(),
                formula: ComputedFormula::Constant(DynValue::Marker),
            },
        );
        let all = store.get_all_with_computed(10);
        assert_eq!(all.len(), 1);
        assert_eq!(all.get("always"), Some(&DynValue::Marker));
    }

    #[test]
    fn interner_all_names() {
        let mut interner = TagNameInterner::new();
        interner.intern("extra1");
        interner.intern("extra2");
        let names = interner.all_names();
        assert!(names.contains(&"dis".to_string()));
        assert!(names.contains(&"extra1".to_string()));
        assert!(names.contains(&"extra2".to_string()));
    }

    #[test]
    fn interner_is_empty() {
        // Default interner is not empty (has pre-interned names).
        let interner = TagNameInterner::new();
        assert!(!interner.is_empty());
    }

    #[test]
    fn persistence_preserves_interner_state() {
        let dir = tempfile::tempdir().expect("tmpdir");
        let path = dir.path().join("dyn_slots.json");
        let path_str = path.to_str().unwrap();

        let mut store = DynSlotStore::with_defaults();
        store.set(10, "customTag".into(), DynValue::Int(1)).unwrap();
        store.save(path_str).unwrap();

        let mut store2 = DynSlotStore::with_defaults();
        store2.load(path_str).unwrap();
        // After load, the custom tag name should be interned.
        assert!(store2.interner().get_id("customTag").is_some());
    }

    // ── R-48 / S-46: name rule, value size, byte budget ──

    fn s(v: &str) -> DynValue {
        DynValue::Str(v.to_string())
    }

    #[test]
    fn tag_name_rule() {
        let max = format!("a{}", "b".repeat(MAX_TAG_NAME_BYTES - 1));
        for ok in ["a", "dis", "navName", "devEUI", "a_1", "tag0", max.as_str()] {
            assert!(is_valid_tag_name(ok), "{ok:?} should be valid");
        }
        let long = format!("a{}", "b".repeat(MAX_TAG_NAME_BYTES));
        for bad in [
            "",
            "A",
            "Dis",
            "_replace",
            "1a",
            "a b",
            "a-b",
            "ç",
            "aç",
            "a\0",
            long.as_str(),
        ] {
            assert!(!is_valid_tag_name(bad), "{bad:?} should be invalid");
        }
    }

    #[test]
    fn set_refuses_a_bad_name_and_writes_nothing() {
        let mut store = DynSlotStore::with_defaults();
        let err = store
            .set(1, "Bad Key".into(), DynValue::Marker)
            .unwrap_err();
        assert!(matches!(err, DynSlotError::InvalidKey(_)));
        assert!(!err.is_limit());
        assert_eq!(store.total_count(), 0);
        assert_eq!(store.total_bytes(), 0);
        assert!(!store.is_dirty());
    }

    #[test]
    fn value_size_boundary() {
        let mut store = DynSlotStore::with_defaults();
        let at = "x".repeat(MAX_TAG_VALUE_BYTES);
        let over = "x".repeat(MAX_TAG_VALUE_BYTES + 1);
        assert!(store.set(1, "dis".into(), s(&at)).is_ok());
        let err = store.set(1, "geo".into(), s(&over)).unwrap_err();
        assert!(
            matches!(err, DynSlotError::ValueTooLarge { len, .. } if len == MAX_TAG_VALUE_BYTES + 1)
        );
        let err = store.set(1, "id".into(), DynValue::Ref(over)).unwrap_err();
        assert!(matches!(err, DynSlotError::ValueTooLarge { .. }));
        assert_eq!(store.total_count(), 1);
    }

    #[test]
    fn byte_budget_is_kept_across_set_remove_and_set_all() {
        let mut store = DynSlotStore::with_defaults().with_byte_limit(100);
        store.set(1, "a".into(), s(&"x".repeat(40))).unwrap(); // 41
        store.set(1, "b".into(), s(&"x".repeat(40))).unwrap(); // 82
        let err = store.set(1, "c".into(), s(&"x".repeat(40))).unwrap_err();
        assert!(err.is_limit());
        assert_eq!(store.total_bytes(), 82);
        // Growing an existing tag past the budget is refused, shrinking is fine.
        assert!(store.set(1, "a".into(), s(&"x".repeat(60))).is_err());
        store.set(1, "a".into(), s("y")).unwrap(); // 2 + 41
        assert_eq!(store.total_bytes(), 43);
        store.remove(1, "b");
        assert_eq!(store.total_bytes(), 2);

        let mut all = HashMap::new();
        all.insert("p".to_string(), s(&"x".repeat(50)));
        all.insert("q".to_string(), DynValue::Int(1));
        store.set_all(2, all).unwrap(); // 51 + 9
        assert_eq!(store.total_bytes(), 62);
        let mut too_big = HashMap::new();
        too_big.insert("r".to_string(), s(&"x".repeat(99)));
        assert!(store.set_all(3, too_big).unwrap_err().is_limit());
        store.remove_all(2);
        assert_eq!(store.total_bytes(), 2);
    }

    #[test]
    fn set_many_is_all_or_nothing() {
        let mut store = DynSlotStore::new(3, 100);
        store.set(1, "keep".into(), DynValue::Marker).unwrap();

        let mut bad = HashMap::new();
        bad.insert("good".to_string(), DynValue::Int(1));
        bad.insert("Bad".to_string(), DynValue::Int(2));
        assert!(matches!(
            store.set_many(1, bad),
            Err(DynSlotError::InvalidKey(_))
        ));
        assert_eq!(
            store.tag_count(1),
            1,
            "nothing of a refused request is written"
        );

        let mut many = HashMap::new();
        for k in ["x", "y", "z"] {
            many.insert(k.to_string(), DynValue::Marker);
        }
        assert!(store.set_many(1, many).unwrap_err().is_limit());
        assert_eq!(store.tag_count(1), 1);

        let mut ok = HashMap::new();
        ok.insert("keep".to_string(), DynValue::Int(5)); // replaces, no new slot
        ok.insert("x".to_string(), DynValue::Marker);
        ok.insert("y".to_string(), DynValue::Marker);
        store.set_many(1, ok).unwrap();
        assert_eq!(store.tag_count(1), 3);
        assert_eq!(store.total_count(), 3);
        assert_eq!(store.get(1, "keep"), Some(&DynValue::Int(5)));
    }

    #[test]
    fn legacy_tags_are_kept_on_load_and_can_be_removed() {
        let dir = std::env::temp_dir().join(format!("s46_dyn_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("dyn_slots.json");
        let big = "x".repeat(MAX_TAG_VALUE_BYTES + 10);
        let json = serde_json::json!({
            "version": 1,
            "slots": {"7": {
                "Bad Key": {"type": "Marker"},
                "dis": {"type": "Str", "val": big},
                "ok": {"type": "Int", "val": 1}
            }}
        });
        std::fs::write(&path, json.to_string()).unwrap();
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(path.to_str().unwrap()).unwrap(), 3);
        assert!(store.get(7, "Bad Key").is_some());
        assert_eq!(store.total_bytes(), 7 + 8 + 3 + big.len() + 2 + 8);
        // Not rewritable under the old name, but removable.
        assert!(store.set(7, "Bad Key".into(), DynValue::Marker).is_err());
        assert!(store.remove(7, "Bad Key").is_some());
        assert!(store.remove(7, "dis").is_some());
        assert_eq!(store.total_bytes(), 2 + 8);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn error_messages_cut_long_multibyte_names_safely() {
        let name = "ğ".repeat(100); // 200 bytes, 2 per char
        let msg = DynSlotError::InvalidKey(name).to_string();
        assert!(msg.len() < 200);
        let msg = DynSlotError::ValueTooLarge {
            key: "é".repeat(40),
            len: 9,
        }
        .to_string();
        assert!(msg.contains("9 bytes"));
    }

    /// Bytes recomputed from the stored tags; must equal `total_bytes`.
    fn recount(store: &DynSlotStore) -> usize {
        store
            .slots
            .values()
            .flat_map(|t| t.iter())
            .map(|(k, v)| entry_bytes(k, v))
            .sum()
    }

    #[test]
    fn a_refused_set_leaves_no_empty_component() {
        let mut store = DynSlotStore::new(1, 1);
        store.set(1, "a".into(), DynValue::Marker).unwrap();
        assert!(store
            .set(2, "b".into(), DynValue::Marker)
            .unwrap_err()
            .is_limit());
        assert_eq!(store.comp_ids(), vec![1]);
    }

    #[test]
    fn set_many_accounting_and_interner_on_refusal() {
        let mut store = DynSlotStore::with_defaults().with_byte_limit(100);
        store.set(1, "a".into(), s("12345")).unwrap();
        let mut mix = HashMap::new();
        mix.insert("a".to_string(), s("1")); // replace, shrinks
        mix.insert("b".to_string(), DynValue::Int(2)); // add
        store.set_many(1, mix).unwrap();
        assert_eq!(store.total_bytes(), recount(&store));
        assert_eq!(store.total_bytes(), 2 + 9);

        let names_before = store.interner().len();
        let mut over = HashMap::new();
        over.insert("fresh".to_string(), s(&"x".repeat(95)));
        assert!(store.set_many(1, over).unwrap_err().is_limit());
        let mut bad = HashMap::new();
        bad.insert("other".to_string(), DynValue::Marker);
        bad.insert("Nope".to_string(), DynValue::Marker);
        assert!(store.set_many(1, bad).is_err());
        assert_eq!(
            store.interner().len(),
            names_before,
            "refusals intern nothing"
        );
        assert_eq!(store.get(1, "a"), Some(&s("1")));
        assert_eq!(store.total_bytes(), recount(&store));
    }

    #[test]
    fn byte_budget_exact_boundary() {
        let mut store = DynSlotStore::with_defaults().with_byte_limit(20);
        store.set(1, "a".into(), s(&"x".repeat(19))).unwrap(); // exactly 20
        assert_eq!(store.total_bytes(), 20);
        assert!(store
            .set(1, "b".into(), DynValue::Marker)
            .unwrap_err()
            .is_limit());
    }

    #[test]
    fn value_limit_counts_bytes_not_chars() {
        let mut store = DynSlotStore::with_defaults();
        let two_byte = "é".repeat(MAX_TAG_VALUE_BYTES / 2 + 1); // < 4096 chars, > 4096 bytes
        assert!(two_byte.chars().count() < MAX_TAG_VALUE_BYTES);
        let err = store.set(1, "dis".into(), s(&two_byte)).unwrap_err();
        assert!(matches!(err, DynSlotError::ValueTooLarge { .. }));
    }

    #[test]
    fn set_all_refused_keeps_the_component_as_it_was() {
        let mut store = DynSlotStore::new(2, 100);
        store.set(1, "a".into(), DynValue::Int(1)).unwrap();
        store.set(1, "b".into(), DynValue::Int(2)).unwrap();
        let mut bad = HashMap::new();
        bad.insert("c".to_string(), DynValue::Int(3));
        bad.insert("Bad".to_string(), DynValue::Int(4));
        assert!(store.set_all(1, bad).is_err());
        let mut too_many = HashMap::new();
        for k in ["c", "d", "e"] {
            too_many.insert(k.to_string(), DynValue::Marker);
        }
        assert!(store.set_all(1, too_many).unwrap_err().is_limit());
        assert_eq!(store.get(1, "a"), Some(&DynValue::Int(1)));
        assert_eq!(store.get(1, "b"), Some(&DynValue::Int(2)));
        assert_eq!(store.total_bytes(), recount(&store));
    }

    #[test]
    fn a_store_loaded_over_its_limits_can_shrink_but_not_grow() {
        let dir = std::env::temp_dir().join(format!("s46_over_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("dyn_slots.json");
        let tags: serde_json::Map<String, serde_json::Value> = (0..4)
            .map(|i| {
                (
                    format!("t{i}"),
                    serde_json::json!({"type": "Int", "val": i}),
                )
            })
            .collect();
        let json = serde_json::json!({"version": 1, "slots": {"1": tags, "2": {"Long Legacy Name": {"type": "Marker"}}}});
        std::fs::write(&path, json.to_string()).unwrap();
        // Limits below what the file holds: 2 per component, 3 in total.
        let mut store = DynSlotStore::new(2, 3);
        assert_eq!(store.load(path.to_str().unwrap()).unwrap(), 5);
        assert!(
            store.interner().get_id("Long Legacy Name").is_none(),
            "legacy name not interned"
        );
        assert_eq!(store.total_bytes(), recount(&store));
        // Growing is refused...
        assert!(store
            .set(3, "x".into(), DynValue::Marker)
            .unwrap_err()
            .is_limit());
        // ...shrinking a component with a replace is allowed.
        let mut fewer = HashMap::new();
        fewer.insert("t0".to_string(), DynValue::Int(0));
        fewer.insert("t1".to_string(), DynValue::Int(1));
        fewer.insert("t2".to_string(), DynValue::Int(2));
        store.set_all(1, fewer).unwrap();
        assert_eq!(store.tag_count(1), 3);
        assert_eq!(store.total_count(), 4);
        // A legacy name can still be removed.
        store.remove(2, "Long Legacy Name");
        assert_eq!(store.total_bytes(), recount(&store));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- tags of channel components are kept by channel id (R-68) ----

    fn tags_file(dir: &tempfile::TempDir) -> String {
        dir.path()
            .join("dyn_slots.json")
            .to_str()
            .unwrap()
            .to_string()
    }

    /// Channel id → component id, in channel id order from 100, as the tree
    /// gives them.
    fn comps_for(channels: &[u32]) -> HashMap<u32, u16> {
        let mut ids = channels.to_vec();
        ids.sort_unstable();
        ids.into_iter()
            .enumerate()
            .map(|(i, ch)| (ch, 100 + i as u16))
            .collect()
    }

    fn zone(name: &str) -> DynValue {
        DynValue::Str(name.into())
    }

    fn saved_json(path: &str) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn a_snapshot_of_the_store_holds_what_it_had_when_it_was_taken() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let mut store = DynSlotStore::with_defaults();
        store.set(300, "note".into(), zone("first")).unwrap();
        assert!(store.take_dirty());
        let snapshot = store.save_snapshot();
        // Nothing is written by taking it.
        assert!(!Path::new(&path).exists());

        // The store changes while the snapshot waits to be written.
        store.set(300, "later".into(), zone("second")).unwrap();

        snapshot.write(&path).unwrap();
        let json = saved_json(&path);
        assert!(json["slots"]["300"]["note"].is_object());
        assert!(json["slots"]["300"].get("later").is_none());
        // The change is still owed to the disk, and the next save has it.
        assert!(store.take_dirty());
        store.save_snapshot().write(&path).unwrap();
        assert!(saved_json(&path)["slots"]["300"]["later"].is_object());
        assert!(!Path::new(&format!("{path}.tmp")).exists());
    }

    #[test]
    fn a_snapshot_of_the_store_is_written_while_the_store_stays_locked() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let mut store = DynSlotStore::with_defaults();
        store.set(300, "note".into(), zone("mine")).unwrap();
        let shared = std::sync::Arc::new(std::sync::RwLock::new(store));
        let guard = shared.write().unwrap();
        let snapshot = guard.save_snapshot();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let target = path.clone();
        let writer = std::thread::spawn(move || {
            let _ = done_tx.send(snapshot.write(&target));
        });
        let result = done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the write waited for the store's lock");
        assert_eq!(result, Ok(()));
        drop(guard);
        writer.join().unwrap();
        assert!(saved_json(&path)["slots"]["300"]["note"].is_object());
    }

    #[test]
    fn channel_tags_stay_with_their_channel_when_the_component_ids_shift() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let mut store = DynSlotStore::with_defaults();
        store.bind_channels(&comps_for(&[360, 1113]));
        // 1113 is component 101 now; 300 is a user component.
        store.set(101, "zone".into(), zone("north")).unwrap();
        store.set(300, "note".into(), zone("mine")).unwrap();
        store.save(&path).unwrap();

        let json = saved_json(&path);
        assert_eq!(json["version"], 2);
        assert!(json["channel_slots"]["1113"]["zone"].is_object());
        assert!(json["slots"].get("101").is_none());
        assert!(json["slots"]["300"]["note"].is_object());

        // A channel was added below 1113: it is component 102 now.
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 2);
        let bind = store.bind_channels(&comps_for(&[360, 500, 1113]));
        assert_eq!(bind.placed, 1);
        assert_eq!((bind.assumed, bind.dropped), (0, 0));
        assert!(bind.waiting.is_empty());
        assert_eq!(store.get(102, "zone"), Some(&zone("north")));
        assert_eq!(store.get(101, "zone"), None);
        assert_eq!(
            store.tags_of_channel(1113).unwrap().get("zone"),
            Some(&zone("north"))
        );
        assert!(store.tags_of_channel(500).is_none());
        assert_eq!(store.get(300, "note"), Some(&zone("mine")));
        // Nothing changed that the file does not say already.
        assert!(!store.is_dirty());
        assert_eq!(store.total_count(), 2);
    }

    #[test]
    fn tags_of_a_channel_that_is_gone_wait_in_the_file_and_come_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let mut store = DynSlotStore::with_defaults();
        store.bind_channels(&comps_for(&[360, 1113]));
        store.set(101, "zone".into(), zone("north")).unwrap();
        store.save(&path).unwrap();
        let bytes = store.total_bytes();

        // A start without 1113.
        let mut store = DynSlotStore::with_defaults();
        store.load(&path).unwrap();
        let bind = store.bind_channels(&comps_for(&[360]));
        assert_eq!(bind.waiting, vec![1113]);
        assert_eq!(bind.placed, 0);
        assert!(store.comp_ids().is_empty());
        // Still counted, still readable by channel, still in the file.
        assert_eq!(store.total_count(), 1);
        assert_eq!(store.total_bytes(), bytes);
        assert!(store.tags_of_channel(1113).is_some());
        store.set(100, "zone".into(), zone("south")).unwrap();
        store.save(&path).unwrap();
        let json = saved_json(&path);
        assert!(json["channel_slots"]["1113"]["zone"].is_object());
        assert!(json["channel_slots"]["360"]["zone"].is_object());

        // 1113 is back.
        let mut store = DynSlotStore::with_defaults();
        store.load(&path).unwrap();
        let bind = store.bind_channels(&comps_for(&[360, 1113]));
        assert_eq!(bind.placed, 2);
        assert!(bind.waiting.is_empty());
        assert_eq!(store.get(101, "zone"), Some(&zone("north")));
        assert_eq!(store.get(100, "zone"), Some(&zone("south")));
        assert_eq!(store.total_count(), 2);
    }

    #[test]
    fn a_file_without_channel_records_is_taken_as_it_stands_and_kept_beside() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let old = r#"{"version":1,"slots":{"101":{"zone":{"type":"Str","val":"north"}},"300":{"note":{"type":"Str","val":"mine"}},"1713":{"x":{"type":"Int","val":1}}}}"#;
        std::fs::write(&path, old).unwrap();

        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 3);
        // Before a tree is bound the tags are where the file has them.
        assert!(!store.is_bound());
        assert!(store.tags_of_channel(1113).is_none());
        let bind = store.bind_channels(&comps_for(&[360, 1113]));
        assert_eq!(bind.assumed, 1);
        assert_eq!((bind.placed, bind.dropped), (0, 0));
        assert_eq!(
            store.tags_of_channel(1113).unwrap().get("zone"),
            Some(&zone("north"))
        );
        // Pinned at the next save.
        assert!(store.take_dirty());
        store.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(format!("{path}.bak")).unwrap(), old);
        let json = saved_json(&path);
        assert_eq!(json["version"], 2);
        assert!(json["channel_slots"]["1113"]["zone"].is_object());
        assert!(json["slots"]["300"]["note"].is_object());
        // A tag under an id that is no component stays as it is.
        assert!(json["slots"]["1713"]["x"].is_object());

        // One copy: a second save leaves it alone.
        std::fs::write(format!("{path}.bak"), "kept").unwrap();
        store.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_file_without_channel_tags_is_not_rewritten_by_the_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        // As on the field device: one entry, under an id that is no component.
        let old = r#"{"version":1,"slots":{"1713":{"x":{"type":"Int","val":1}}}}"#;
        std::fs::write(&path, old).unwrap();
        let mut store = DynSlotStore::with_defaults();
        store.load(&path).unwrap();
        let bind = store.bind_channels(&comps_for(&[360, 1113, 1713]));
        assert_eq!(bind, ChannelBind::default());
        assert!(!store.is_dirty());
        assert!(store.tags_of_channel(1713).is_none());
        assert_eq!(store.get(1713, "x"), Some(&DynValue::Int(1)));
        assert!(!Path::new(&format!("{path}.bak")).exists());
    }

    #[test]
    fn the_old_file_is_not_rewritten_when_no_copy_of_it_can_be_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let old = r#"{"version":1,"slots":{"300":{"note":{"type":"Str","val":"mine"}}}}"#;
        std::fs::write(&path, old).unwrap();
        std::fs::create_dir(format!("{path}.bak.tmp")).unwrap();

        let mut store = DynSlotStore::with_defaults();
        store.load(&path).unwrap();
        store.bind_channels(&comps_for(&[360]));
        store.set(300, "more".into(), DynValue::Int(2)).unwrap();
        assert!(store.save(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), old);

        // Once the copy can be made the save goes through.
        std::fs::remove_dir(format!("{path}.bak.tmp")).unwrap();
        store.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(format!("{path}.bak")).unwrap(), old);
        assert_eq!(saved_json(&path)["version"], 2);
    }

    #[test]
    fn tags_for_a_channel_by_both_ids_keep_the_channel_s_record() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let both = r#"{"version":2,"slots":{"101":{"zone":{"type":"Str","val":"by component"}}},"channel_slots":{"1113":{"zone":{"type":"Str","val":"by channel"}},"oops":{}}}"#;
        std::fs::write(&path, both).unwrap();
        // A key that is no channel id: the file is not read, as any corrupt file.
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 0);

        let both = both.replace(r#","oops":{}"#, "");
        std::fs::write(&path, &both).unwrap();
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 2);
        let bind = store.bind_channels(&comps_for(&[360, 1113]));
        assert_eq!((bind.placed, bind.dropped), (1, 1));
        assert_eq!(store.get(101, "zone"), Some(&zone("by channel")));
        assert_eq!(store.total_count(), 1);
        assert!(store.is_dirty());
    }

    #[test]
    fn tags_left_under_an_id_that_is_a_channel_s_now_are_dropped_and_counted() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        // 101 was a user component when this was saved; it is gone.
        let file = r#"{"version":2,"slots":{"101":{"note":{"type":"Str","val":"left behind"}}}}"#;
        std::fs::write(&path, file).unwrap();
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 1);
        let bind = store.bind_channels(&comps_for(&[360, 1113]));
        assert_eq!(bind.dropped, 1);
        assert!(store.tags_of_channel(1113).is_none());
        assert_eq!(store.total_count(), 0);
        assert_eq!(store.total_bytes(), 0);
        assert!(store.is_dirty());
    }

    #[test]
    fn a_file_of_version_0_is_taken_as_one_without_channel_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let old = r#"{"version":0,"slots":{"101":{"zone":{"type":"Str","val":"north"}}}}"#;
        std::fs::write(&path, old).unwrap();
        let mut store = DynSlotStore::with_defaults();
        store.load(&path).unwrap();
        let bind = store.bind_channels(&comps_for(&[360, 1113]));
        assert_eq!((bind.assumed, bind.dropped), (1, 0));
        store.save(&path).unwrap();
        assert_eq!(std::fs::read_to_string(format!("{path}.bak")).unwrap(), old);
    }

    #[test]
    fn a_file_of_a_newer_version_is_kept_beside_before_it_is_rewritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        let newer =
            r#"{"version":3,"slots":{"300":{"note":{"type":"Str","val":"mine"}}},"later":{"a":1}}"#;
        std::fs::write(&path, newer).unwrap();
        let mut store = DynSlotStore::with_defaults();
        assert_eq!(store.load(&path).unwrap(), 1);
        store.bind_channels(&comps_for(&[360]));
        store.save(&path).unwrap();
        assert_eq!(
            std::fs::read_to_string(format!("{path}.bak")).unwrap(),
            newer
        );
    }

    #[test]
    fn a_file_that_cannot_be_read_is_kept_beside_before_it_is_written_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = tags_file(&dir);
        // No version; and a key that is no id.
        for bad in [
            r#"{"slots":{"300":{"note":{"type":"Str","val":"mine"}}}}"#,
            r#"{"version":2,"slots":{},"channel_slots":{"oops":{}}}"#,
            "not json",
        ] {
            std::fs::write(&path, bad).unwrap();
            let mut store = DynSlotStore::with_defaults();
            assert_eq!(store.load(&path).unwrap(), 0);
            assert_eq!(
                std::fs::read_to_string(format!("{path}.corrupt")).unwrap(),
                bad
            );
            store.set(300, "x".into(), DynValue::Int(1)).unwrap();
            store.save(&path).unwrap();
            assert_eq!(saved_json(&path)["version"], 2);
        }
    }

    #[test]
    fn binding_again_moves_the_tags_with_their_channels() {
        let mut store = DynSlotStore::with_defaults();
        store.bind_channels(&comps_for(&[360, 1113]));
        store.set(101, "zone".into(), zone("north")).unwrap();
        store.set(100, "zone".into(), zone("south")).unwrap();
        let bind = store.bind_channels(&comps_for(&[200, 1113]));
        assert_eq!(bind.placed, 1);
        assert_eq!(bind.waiting, vec![360]);
        assert_eq!(store.get(101, "zone"), Some(&zone("north")));
        assert_eq!(store.get(100, "zone"), None);
        assert_eq!(store.total_count(), 2);
    }
}
