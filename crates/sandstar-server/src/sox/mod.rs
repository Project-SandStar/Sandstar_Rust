//! SOX (Sedona Object eXchange) protocol implementation.
//!
//! This module provides the binary wire-protocol parser and builder for SOX,
//! the native communication protocol used by Sedona Framework devices.
//!
//! # Sub-modules
//!
//! - [`dasp`] — DASP transport layer (UDP sessions, authentication, reliability)
//! - [`sox_protocol`] — SOX command codec
//! - [`sox_handlers`] — SOX command dispatch

pub mod dasp;
pub mod dyn_slots;
pub mod name_intern;
pub mod sox_handlers;
pub mod sox_ops;
pub mod sox_protocol;
pub mod write_queue;

pub use sox_protocol::*;

use crate::rest::EngineHandle;
use crate::sox::dasp::DaspTransport;
use crate::sox::dyn_slots::DynSlotStore;
use crate::sox::sox_handlers::{
    handle_put_chunk, handle_sox_request_with_dyn, is_put_transfer_active, parse_write_request,
    release_stale_file_xfer, ComponentTree, ManifestDb, SubscriptionManager, SOX_FILE_XFER_IDLE,
};
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};

/// Default manifest directory on the BeagleBone device.
pub const DEFAULT_MANIFESTS_DIR: &str = "/home/eacio/sandstar/etc/manifests";

/// Minimum gap between two "failed to refresh channels" warnings.
const REFRESH_WARN_INTERVAL: Duration = Duration::from_secs(60);

/// Pause before the next tree refresh after an engine timeout (R-28, S-22).
const REFRESH_BACKOFF_AFTER_TIMEOUT: Duration = Duration::from_secs(10);

/// How old the last good channel refresh may get before the channel
/// components read `Stale` (R-65). The refresh runs every second; an engine
/// that does not answer is only reported after ENGINE_REPLY_TIMEOUT, so the
/// age is watched on every tick, not on the failure.
const REFRESH_STALE_AFTER: Duration = Duration::from_secs(5);

/// Watches the age of the last good channel refresh.
struct RefreshWatch {
    last_good: tokio::time::Instant,
    stale: bool,
}

impl RefreshWatch {
    fn new(now: tokio::time::Instant) -> Self {
        Self {
            last_good: now,
            stale: false,
        }
    }

    /// `Some(age)` once per stall, when the last good refresh has become
    /// too old: the caller marks the channel components stale.
    fn overdue(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        if self.stale {
            return None;
        }
        let age = now.saturating_duration_since(self.last_good);
        if age < REFRESH_STALE_AFTER {
            return None;
        }
        self.stale = true;
        Some(age)
    }

    /// A refresh succeeded. `Some(stall)` if the components were stale:
    /// how long the tree went without one.
    fn good(&mut self, now: tokio::time::Instant) -> Option<Duration> {
        let stall = now.saturating_duration_since(self.last_good);
        self.last_good = now;
        std::mem::take(&mut self.stale).then_some(stall)
    }

    fn is_stale(&self) -> bool {
        self.stale
    }
}

/// Start the SOX/DASP server as a background tokio task.
///
/// The server binds a UDP socket on `port`, runs the DASP handshake for
/// incoming connections, and dispatches authenticated SOX datagrams.
/// Channel data and writes are proxied through the `EngineHandle`.
///
/// `manifests_dir` is the path to the kit manifest XML files. If `None`,
/// uses the default path (`/home/eacio/sandstar/etc/manifests`).
///
/// Returns a `JoinHandle` that can be used to await or abort the task.
/// Thread-safe handle to a shared [`DynSlotStore`].
pub type DynSlotStoreHandle = Arc<std::sync::RwLock<DynSlotStore>>;

/// Thread-safe handle to a shared [`ComponentTree`].
///
/// Uses `std::sync::RwLock` (not tokio) because all tree operations are
/// fast in-memory ops with no I/O.
pub type SharedComponentTree = Arc<std::sync::RwLock<ComponentTree>>;

/// Result from spawning the SOX server: the join handle, shared tree, and manifest DB.
pub struct SoxServerHandles {
    pub join_handle: JoinHandle<()>,
    pub tree: SharedComponentTree,
    pub manifest_db: Arc<ManifestDb>,
}

pub fn spawn_sox_server(
    port: u16,
    username: String,
    password: String,
    engine_handle: EngineHandle,
    manifests_dir: Option<String>,
    dyn_store: Option<DynSlotStoreHandle>,
) -> SoxServerHandles {
    // Load manifest database synchronously before spawning the async task.
    let dir = manifests_dir.unwrap_or_else(|| DEFAULT_MANIFESTS_DIR.to_string());
    let manifest_db = Arc::new(ManifestDb::load(&dir));

    // Build the initial tree synchronously so we can share it with REST.
    // The async task will populate it from channels on its first tick.
    let tree = Arc::new(std::sync::RwLock::new(ComponentTree::new_with_manifest(
        manifest_db.clone(),
    )));

    let tree_clone = tree.clone();
    let manifest_db_clone = manifest_db.clone();

    let join_handle = tokio::spawn(async move {
        run_sox_server(
            port,
            username,
            password,
            engine_handle,
            manifest_db_clone,
            dyn_store,
            tree_clone,
        )
        .await;
    });

    SoxServerHandles {
        join_handle,
        tree,
        manifest_db,
    }
}

/// Main SOX server loop.
///
/// This runs on a dedicated tokio task. The DASP transport uses non-blocking
/// UDP, so we yield periodically to avoid busy-spinning.
///
/// The loop:
/// 1. Polls for incoming DASP packets and dispatches SOX commands.
/// 2. Periodically refreshes the virtual component tree from engine channel data.
/// 3. Sends COV event payloads to subscribed sessions.
/// 4. Cleans up expired DASP sessions and their subscriptions.
async fn run_sox_server(
    port: u16,
    username: String,
    password: String,
    engine_handle: EngineHandle,
    manifest_db: Arc<ManifestDb>,
    dyn_store_handle: Option<DynSlotStoreHandle>,
    shared_tree: SharedComponentTree,
) {
    let mut transport = match DaspTransport::bind(port, &username, &password) {
        Ok(t) => t,
        Err(e) => {
            error!("SOX server failed to bind on port {port}: {e}");
            return;
        }
    };

    info!(port, "SOX/DASP server listening");

    // Build initial component tree from current channel data.
    // Values will be corrected on the first `update_from_channels` tick.
    {
        // `update_from_channels` only refreshes components that already
        // exist, so an empty start would stay empty. Retry while the engine
        // is merely slow (each attempt is bounded by ENGINE_REPLY_TIMEOUT,
        // R-28); start empty only if the engine is gone.
        let mut attempt: u32 = 0;
        let initial_tree = loop {
            attempt = attempt.saturating_add(1);
            match engine_handle.list_channels().await {
                Ok(channels) => {
                    let t =
                        ComponentTree::from_channels_with_manifest(&channels, manifest_db.clone());
                    info!(
                        components = t.len(),
                        manifest_types = manifest_db.type_count(),
                        "SOX component tree built"
                    );
                    break t;
                }
                Err(e) if crate::rest::is_engine_timeout(&e) => {
                    warn!(
                        attempt,
                        "SOX: engine did not answer for the initial channel list; retrying"
                    );
                }
                Err(e) => {
                    warn!("SOX: failed to get initial channels: {e}, starting with empty tree");
                    break ComponentTree::new_with_manifest(manifest_db.clone());
                }
            }
        };
        // Replace the empty shared tree with the fully initialized one.
        *crate::lock::write_or_recover(&shared_tree, "SOX component tree") = initial_tree;
    }

    // Channel writes go through one bounded queue and one writer (R-40).
    // The tree holds a copy, set after the tree above is in place: dataflow
    // that `/live` runs outside this loop writes through the same queue
    // (S-79). Until here the tree has no queue and `/live` writes nothing.
    let write_queue = write_queue::SoxWriteQueue::spawn(engine_handle.clone());
    crate::lock::write_or_recover(&shared_tree, "SOX component tree")
        .set_channel_write_queue(write_queue.clone());

    // Load persisted user-added components from disk (survives restarts).
    {
        let mut tree = crate::lock::write_or_recover(&shared_tree, "SOX component tree");
        match tree.load_user_components() {
            Ok(0) => debug!("SOX: no persisted components to load"),
            Ok(n) => info!(count = n, "SOX: restored persisted user components"),
            Err(e) => warn!("SOX: failed to load persisted components: {e}"),
        }
    }

    // Dynamic slot store (side-car tag dictionaries for components).
    // If a shared handle was provided, use it; otherwise create a local one.
    let dyn_store_handle = dyn_store_handle
        .unwrap_or_else(|| Arc::new(std::sync::RwLock::new(DynSlotStore::with_defaults())));
    let dyn_persist_path = {
        let config_dir = std::env::var("SANDSTAR_CONFIG_DIR")
            .unwrap_or_else(|_| "/home/eacio/sandstar/etc/config".to_string());
        format!("{config_dir}/dyn_slots.json")
    };

    // Read before the dyn store is locked: the tree lock comes first
    // wherever both are held.
    let (moved_at_load, channel_comps) = {
        let tree = crate::lock::read_or_recover(&shared_tree, "SOX component tree");
        (tree.last_load().moved.clone(), tree.channel_comps().clone())
    };

    // Load persisted dynamic tags from disk (survives restarts).
    {
        let mut ds = crate::lock::write_or_recover(&dyn_store_handle, "dyn slot store");
        match ds.load(&dyn_persist_path) {
            Ok(0) => debug!("dyn_slots: no persisted tags to load"),
            Ok(n) => info!(count = n, "dyn_slots: restored persisted tags"),
            Err(e) => warn!("dyn_slots: failed to load persisted tags: {e}"),
        }
        // User components that were given another id at load keep their tags.
        if !moved_at_load.is_empty() {
            ds.move_components(&moved_at_load);
        }
        // Tags of channel components are kept by channel id (R-68).
        ds.bind_channels(&channel_comps);
    }

    let mut subscriptions = SubscriptionManager::new();

    // Timers
    let mut cleanup_interval = tokio::time::interval(Duration::from_secs(10));
    cleanup_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut tree_refresh_interval = tokio::time::interval(Duration::from_secs(1));
    tree_refresh_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Last refresh-failure warning; the refresh runs every second, so further
    // failures within REFRESH_WARN_INTERVAL are logged at debug.
    let mut last_refresh_warn: Option<tokio::time::Instant> = None;
    // The tree was built from a channel list just now.
    let mut refresh_watch = RefreshWatch::new(tokio::time::Instant::now());
    // The channel list for the refresh is fetched beside the loop, so DASP
    // packets keep flowing while the engine is slow (R-28, S-22).
    let mut refresh: crate::rest::engine_round::EngineRound<
        Result<Vec<sandstar_ipc::types::ChannelInfo>, String>,
    > = crate::rest::engine_round::EngineRound::new();

    // Persistence save timer: check dirty flag every 5 seconds.
    let mut persist_interval = tokio::time::interval(Duration::from_secs(5));
    persist_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The two files are written beside the loop, on a blocking thread, from
    // a snapshot taken under the lock: written here, under the lock, a slow
    // disk stopped REST, SOX, the drivers and the poll loop with it (S-132).
    // At most one write of each is in flight.
    let mut tree_save: PeriodicSave<sox_handlers::SaveOutcome> = PeriodicSave::new();
    let mut dyn_save: PeriodicSave<()> = PeriodicSave::new();

    let mut force_full_cov = false;
    let mut first_cov_burst = false; // true on the tick immediately after subscribe
    let mut pending_cov: std::collections::VecDeque<u16> = std::collections::VecDeque::new();

    loop {
        // 1. Poll for incoming DASP packets (non-blocking).
        //    Process up to 16 packets per iteration to drain bursts without starving timers.
        //    Acquire the tree write lock for the entire packet processing section
        //    (no .await points here, so holding std::sync::RwLock is safe).
        let mut packets_this_round = 0;
        // A `save` a client asked for in this round. It ends the round: the
        // file is written below, once the tree's lock is let go (S-132).
        let mut save_asked: Option<(u16, sox_handlers::SaveInvoke)> = None;
        {
            let mut tree = crate::lock::write_or_recover(&shared_tree, "SOX component tree");
            while packets_this_round < 16 {
                match transport.poll() {
                    Some((session_id, payload)) => {
                        packets_this_round += 1;

                        // Intercept 'k' (0x6B) during active PUT transfer — route to
                        // chunk handler instead of the normal Invoke handler.
                        // In Sedona, 'k' is used for both invoke and file chunk transfer.
                        // During a put, chunks are received silently (no response).
                        if payload.len() >= 2
                            && payload[0] == b'k'
                            && is_put_transfer_active(session_id)
                        {
                            debug!(
                                session = session_id,
                                "SOX: routing 'k' to put chunk handler"
                            );
                            let chunk_payload = &payload[2..]; // skip cmd + replyNum
                            handle_put_chunk(session_id, chunk_payload);
                            continue; // no response for put chunks
                        }

                        if let Some(request) = SoxRequest::parse(&payload) {
                            // Log write/invoke at info level, everything else at debug
                            if request.cmd as u8 == b'w' || request.cmd as u8 == b'k' {
                                info!(
                                    session = session_id,
                                    cmd = request.cmd as u8,
                                    req_id = request.req_id,
                                    "SOX write/invoke received"
                                );
                            } else {
                                debug!(
                                    session = session_id,
                                    cmd = request.cmd as u8,
                                    req_id = request.req_id,
                                    "SOX request"
                                );
                            }
                            // A save is not written under the lock: its
                            // snapshot is taken here and the round ends.
                            if let Some(asked) = sox_handlers::save_invoke(&request, &tree) {
                                save_asked = Some((session_id, asked));
                                break;
                            }

                            // Handle write commands: forward to engine via EngineHandle.
                            if request.cmd == sox_protocol::SoxCmd::Write {
                                if let Some(write_req) = parse_write_request(&request, &tree) {
                                    info!(
                                        comp_id = write_req.comp_id,
                                        slot_id = write_req.slot_id,
                                        "SOX: write parsed"
                                    );
                                    if let Some((channel_id, value)) =
                                        write_req.to_channel_write(&tree)
                                    {
                                        // Queued without waiting (don't block the SOX loop).
                                        if write_queue.submit(write_queue::WriteJob {
                                            channel: channel_id,
                                            value: Some(value),
                                            level: 8, // priority level 8 (operator)
                                            who: "sox",
                                        }) {
                                            info!(
                                                channel_id,
                                                value, "SOX: write queued for the engine"
                                            );
                                        }
                                    }
                                }
                            }

                            // Save comp_id + parent_id before delete (component removed by handle_sox_request)
                            let delete_comp_id = if request.cmd as u8 == b'd'
                                && request.payload.len() >= 2
                            {
                                Some(u16::from_be_bytes([request.payload[0], request.payload[1]]))
                            } else {
                                None
                            };
                            // Everything a delete will take along, known only
                            // before it runs.
                            let delete_subtree = delete_comp_id
                                .map(|cid| tree.subtree_ids(cid))
                                .unwrap_or_default();
                            let delete_parent_id = if let Some(cid) = delete_comp_id {
                                tree.get(cid).map(|c| c.parent_id).unwrap_or(0)
                            } else {
                                0
                            };

                            let response = handle_sox_request_with_dyn(
                                &request,
                                &mut tree,
                                &mut subscriptions,
                                session_id,
                                Some(&dyn_store_handle),
                            );
                            let response_bytes = response.to_bytes();
                            if let Err(e) = transport.send_to_session(session_id, &response_bytes) {
                                debug!(session = session_id, "SOX: failed to send response: {e}");
                            }

                            // After a delete that happened (a refused one leaves
                            // the component in place): drop the tags and the
                            // subscriptions of everything that went, so a new
                            // component with a reused id starts clean.
                            if let Some(cid) = delete_comp_id {
                                if tree.get(cid).is_none() && !delete_subtree.is_empty() {
                                    sox_ops::forget_tags(Some(&dyn_store_handle), &delete_subtree);
                                    for &gone in &delete_subtree {
                                        subscriptions.forget_component(gone);
                                    }
                                }
                            }

                            // After Write to a channel component: push COV event.
                            if request.cmd as u8 == b'w' && request.payload.len() >= 2 {
                                let written_comp =
                                    u16::from_be_bytes([request.payload[0], request.payload[1]]);
                                if tree.is_channel_comp(written_comp) {
                                    let events = subscriptions.build_events(&[written_comp], &tree);
                                    for (sid, evt) in events {
                                        let _ = transport.send_to_session(sid, &evt);
                                    }
                                }
                            }

                            // After invoke ('k') or write ('w') on a non-channel component:
                            // push a CONFIG COV event so the editor updates displayed values.
                            // This is needed for components like ConstFloat where "out" is a
                            // config slot — the editor's applyProps for 'c' reads config slots.
                            if (request.cmd as u8 == b'k' || request.cmd as u8 == b'w')
                                && request.payload.len() >= 2
                            {
                                let target_comp =
                                    u16::from_be_bytes([request.payload[0], request.payload[1]]);
                                if !tree.is_channel_comp(target_comp) {
                                    let events =
                                        subscriptions.build_config_events(target_comp, &tree);
                                    for (sid, evt) in events {
                                        let _ = transport.send_to_session(sid, &evt);
                                    }
                                }
                            }

                            // After Add/Delete: push tree event for the parent so editor refreshes
                            if request.cmd as u8 == b'a' || request.cmd as u8 == b'd' {
                                // For Add: payload[0..2] = parentId
                                // For Delete: payload[0..2] = compId (deleted), look up parent from saved value
                                let parent_id =
                                    if request.cmd as u8 == b'a' && request.payload.len() >= 2 {
                                        u16::from_be_bytes([request.payload[0], request.payload[1]])
                                    } else {
                                        delete_parent_id // saved before handle_sox_request
                                    };
                                // Send tree event for parent component
                                if let Some(parent) = tree.get(parent_id) {
                                    let mut evt = Vec::with_capacity(64);
                                    evt.push(b'e');
                                    evt.push(0xFF);
                                    evt.extend_from_slice(&parent_id.to_be_bytes());
                                    evt.push(b't'); // tree change
                                    evt.push(parent.kit_id);
                                    evt.push(parent.type_id);
                                    // name (null-terminated)
                                    evt.extend_from_slice(parent.name.as_bytes());
                                    evt.push(0x00);
                                    evt.extend_from_slice(&parent.parent_id.to_be_bytes());
                                    evt.push(0xFF); // permissions
                                    evt.push(parent.children.len() as u8);
                                    for &child_id in &parent.children {
                                        evt.extend_from_slice(&child_id.to_be_bytes());
                                    }
                                    // Also send tree event for the new/deleted component itself
                                    let _ = transport.send_to_session(session_id, &evt);
                                }
                                // If it was an Add, also send tree event for the new component
                                if request.cmd as u8 == b'a' {
                                    let new_id =
                                        u16::from_be_bytes([response_bytes[2], response_bytes[3]]);
                                    if let Some(comp) = tree.get(new_id) {
                                        let mut evt = Vec::with_capacity(64);
                                        evt.push(b'e');
                                        evt.push(0xFF);
                                        evt.extend_from_slice(&new_id.to_be_bytes());
                                        evt.push(b't');
                                        evt.push(comp.kit_id);
                                        evt.push(comp.type_id);
                                        evt.extend_from_slice(comp.name.as_bytes());
                                        evt.push(0x00);
                                        evt.extend_from_slice(&comp.parent_id.to_be_bytes());
                                        evt.push(0xFF);
                                        evt.push(0); // no children
                                        let _ = transport.send_to_session(session_id, &evt);
                                    }
                                }
                            }

                            // After Link add/delete: push LINKS COV events for affected components.
                            if request.cmd as u8 == b'l'
                                && response_bytes[0] == b'L'
                                && request.payload.len() >= 7
                            {
                                // Parse the affected comp IDs from the link request payload
                                // payload: u1 subcmd, u2 fromComp, u1 fromSlot, u2 toComp, u1 toSlot
                                let from_comp =
                                    u16::from_be_bytes([request.payload[1], request.payload[2]]);
                                let to_comp =
                                    u16::from_be_bytes([request.payload[4], request.payload[5]]);
                                // Send links COV event for both affected components
                                for &affected_id in &[from_comp, to_comp] {
                                    if let Some(comp) = tree.get(affected_id) {
                                        let mut evt = Vec::with_capacity(64);
                                        evt.push(b'e');
                                        evt.push(0xFF);
                                        evt.extend_from_slice(&affected_id.to_be_bytes());
                                        evt.push(b'l'); // what = links
                                                        // Write links for this component + 0xFFFF terminator
                                        for link in &comp.links {
                                            evt.extend_from_slice(&link.from_comp.to_be_bytes());
                                            evt.push(link.from_slot);
                                            evt.extend_from_slice(&link.to_comp.to_be_bytes());
                                            evt.push(link.to_slot);
                                        }
                                        evt.extend_from_slice(&0xFFFFu16.to_be_bytes());
                                        let _ = transport.send_to_session(session_id, &evt);
                                    }
                                }
                            }

                            // After subscribe: queue all channel components for COV push.
                            if request.cmd as u8 == b's' {
                                force_full_cov = true;
                                // Also push link events for all components that have links
                                for comp_id in tree.comp_ids() {
                                    if let Some(comp) = tree.get(comp_id) {
                                        if !comp.links.is_empty() {
                                            let mut evt = Vec::with_capacity(64);
                                            evt.push(b'e');
                                            evt.push(0xFF);
                                            evt.extend_from_slice(&comp_id.to_be_bytes());
                                            evt.push(b'l');
                                            for link in &comp.links {
                                                evt.extend_from_slice(
                                                    &link.from_comp.to_be_bytes(),
                                                );
                                                evt.push(link.from_slot);
                                                evt.extend_from_slice(&link.to_comp.to_be_bytes());
                                                evt.push(link.to_slot);
                                            }
                                            evt.extend_from_slice(&0xFFFFu16.to_be_bytes());
                                            let _ = transport.send_to_session(session_id, &evt);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    None => break,
                }
            }
        } // drop tree write lock before await points

        // A client's `save`: written on a blocking thread, and answered when
        // the file is on disk or with the error. The packets left in the
        // socket are taken in the next round.
        if let Some((session_id, asked)) = save_asked {
            let response = asked.answer().await;
            if let Err(e) = transport.send_to_session(session_id, &response.to_bytes()) {
                debug!(session = session_id, "SOX: failed to send response: {e}");
            }
        }

        // 2. Wait for timers (or a small sleep if no timers fire).
        tokio::select! {
            _ = cleanup_interval.tick() => {
                // Clean up expired DASP sessions and their subscriptions.
                let expired_sessions = transport.expired_session_ids();
                for sid in &expired_sessions {
                    subscriptions.unsubscribe_all(*sid);
                }
                transport.cleanup_expired();
                // A file transfer whose session ended (expired or closed) or
                // went quiet would otherwise hold the single slot (R-15).
                release_stale_file_xfer(&transport.authenticated_sessions(), SOX_FILE_XFER_IDLE);
            }
            _ = tree_refresh_interval.tick() => {
                // Refresh the component tree from engine channel data. The
                // channel list is fetched beside the loop; the tree is
                // updated in the arm below when it arrives.
                if refresh.is_idle() {
                    let handle = engine_handle.clone();
                    refresh.start(async move { handle.list_channels().await });
                }
                // No good refresh for too long: what the tree holds is not
                // what the channels read. The components say so, and the
                // logic holds on them instead of computing from it (R-65).
                let now = tokio::time::Instant::now();
                if let Some(age) = refresh_watch.overdue(now) {
                    let mut tree = crate::lock::write_or_recover(&shared_tree, "SOX component tree");
                    let marked = tree.mark_channels_stale();
                    warn!(
                        channels = marked.len(),
                        age_secs = age.as_secs(),
                        "SOX: no channel refresh from the engine; channel components read Stale and logic holds its inputs"
                    );
                    for id in marked {
                        if !pending_cov.contains(&id) {
                            pending_cov.push_back(id);
                        }
                    }
                }
                // The refresh arm sends the queued events; while it does
                // not run, they go from here.
                if refresh_watch.is_stale() && !pending_cov.is_empty() {
                    let tree = crate::lock::read_or_recover(&shared_tree, "SOX component tree");
                    let mut sent = 0;
                    while sent < 50 {
                        let Some(comp_id) = pending_cov.pop_front() else { break };
                        let events = subscriptions.build_events(&[comp_id], &tree);
                        for (session_id, event_bytes) in events {
                            let _ = transport.send_to_session(session_id, &event_bytes);
                            sent += 1;
                        }
                    }
                }
            }
            result = refresh.next() => {
                match result {
                    Ok(channels) => {
                        if let Some(stall) = refresh_watch.good(tokio::time::Instant::now()) {
                            info!(
                                stall_secs = stall.as_secs(),
                                "SOX: channel refresh resumed; channel components read the engine's status again"
                            );
                        }
                        // All tree operations below are synchronous — safe to hold std::sync::RwLock.
                        let mut tree = crate::lock::write_or_recover(&shared_tree, "SOX component tree");

                        let changed = tree.update_from_channels(&channels);

                        // Execute link propagation and component logic
                        let link_changed = tree.execute_links();
                        let comp_changed = tree.execute_components();
                        if !link_changed.is_empty() || !comp_changed.is_empty() {
                            info!(links = link_changed.len(), comps = comp_changed.len(), "SOX: dataflow executed");
                        }

                        // Logic→Channel bridge: when a logic component output is
                        // wired to a channel component's "out" slot, forward the
                        // value to the engine so it reaches real hardware.
                        let all_changed: Vec<u16> = link_changed.iter()
                            .chain(comp_changed.iter())
                            .copied()
                            .collect();
                        let channel_writes = tree.collect_channel_writes(&all_changed);
                        // Levels of bridges that are gone (R-81); never waits.
                        tree.forward_channel_releases(&write_queue);
                        // Queued after dropping the lock.
                        let bridge_writes = channel_writes;

                        // On first tick after subscribe, queue ALL channel comps for burst push
                        if force_full_cov {
                            force_full_cov = false;
                            first_cov_burst = true;
                            pending_cov.clear();
                            for id in sox_handlers::CHANNEL_COMP_BASE..tree.channel_comp_end {
                                pending_cov.push_back(id);
                            }
                            // Also queue non-channel components
                            for &id in link_changed.iter().chain(comp_changed.iter()) {
                                if !pending_cov.contains(&id) {
                                    pending_cov.push_back(id);
                                }
                            }
                            info!(count = pending_cov.len(), "SOX: queued full COV after subscribe (burst mode)");
                        }

                        // Add newly changed comps to pending queue
                        for id in &changed {
                            if !pending_cov.contains(id) {
                                pending_cov.push_back(*id);
                            }
                        }

                        // Push BOTH config AND runtime COV events for non-channel components
                        // that changed (link propagation or component execution results).
                        // Config events update config slots (meta, out for ConstFloat).
                        // Runtime events update runtime slots (in1, in2, out for Add2).
                        for &id in link_changed.iter().chain(comp_changed.iter()) {
                            if !tree.is_channel_comp(id) {
                                // Config COV
                                let events = subscriptions.build_config_events(id, &tree);
                                for (session_id, event_bytes) in events {
                                    let _ = transport.send_to_session(session_id, &event_bytes);
                                }
                                // Runtime COV (for slots like in1, in2 on Add2)
                                if let Some(comp) = tree.get(id) {
                                    let watchers: Vec<u16> = subscriptions.get_watchers(id)
                                        .map(|w| w.iter().copied().collect())
                                        .unwrap_or_default();
                                    if !watchers.is_empty() {
                                        let mut evt = Vec::with_capacity(64);
                                        evt.push(b'e');
                                        evt.push(0xFF);
                                        evt.extend_from_slice(&id.to_be_bytes());
                                        evt.push(b'r'); // runtime
                                        for slot in &comp.slots {
                                            if slot.flags & sox_handlers::SLOT_FLAG_ACTION != 0 { continue; }
                                            if slot.flags & sox_handlers::SLOT_FLAG_CONFIG != 0 { continue; }
                                            sox_handlers::encode_slot_raw(&mut evt, slot);
                                        }
                                        for sid in &watchers {
                                            let _ = transport.send_to_session(*sid, &evt);
                                        }
                                    }
                                }
                            }
                        }

                        // Push COV events with proper seq_nums (required for editor to process).
                        // First tick after subscribe: burst up to 200 events to populate
                        // the editor immediately (~150 channels sent in one shot).
                        // Normal ticks: 50 events per 1-second tick. DASP ACKs return
                        // within ~100ms, so 50/tick is well within the send window.
                        let batch_limit = if first_cov_burst {
                            first_cov_burst = false;
                            200
                        } else {
                            50
                        };
                        let mut sent = 0;
                        while sent < batch_limit {
                            let Some(comp_id) = pending_cov.pop_front() else { break };
                            let events = subscriptions.build_events(&[comp_id], &tree);
                            for (session_id, event_bytes) in events {
                                let _ = transport.send_to_session(session_id, &event_bytes);
                                sent += 1;
                            }
                        }

                        drop(tree);

                        // Channel writes from the logic→channel bridge, queued
                        // without waiting.
                        for (channel_id, value) in bridge_writes {
                            if write_queue.submit(write_queue::WriteJob {
                                channel: channel_id,
                                value: Some(value),
                                level: 17, // priority level 17 (default) — same as browser writes
                                who: "sox-logic",
                            }) {
                                info!(channel_id, value, "SOX: logic→channel write queued");
                            }
                        }
                    }
                    // Timeouts are already reported (rate-limited) by
                    // EngineHandle. Back off so a hung engine does not get a
                    // new (stale, queued) request every second.
                    Err(e) if crate::rest::is_engine_timeout(&e) => {
                        debug!("SOX: failed to refresh channels: {e}");
                        refresh.back_off(REFRESH_BACKOFF_AFTER_TIMEOUT);
                    }
                    Err(e) => {
                        let now = tokio::time::Instant::now();
                        if last_refresh_warn
                            .is_none_or(|t| now.duration_since(t) >= REFRESH_WARN_INTERVAL)
                        {
                            last_refresh_warn = Some(now);
                            warn!("SOX: failed to refresh channels: {e} (repeats within 60 s logged at debug)");
                        } else {
                            debug!("SOX: failed to refresh channels: {e}");
                        }
                    }
                }
            }
            _ = persist_interval.tick() => {
                // Save user-added components to disk if dirty. While a
                // write is in flight the flag is left alone: what changed
                // since is taken at the pass after it.
                let now = tokio::time::Instant::now();
                if let Some(lasted) = tree_save.pass(now, || {
                    tree_snapshot_if_dirty(&shared_tree).map(sox_handlers::write_snapshot)
                }) {
                    warn!(
                        secs = lasted.as_secs(),
                        "SOX: a save of user components has not ended; nothing more is saved until it does"
                    );
                }
                // Save dynamic slot store to disk if dirty.
                if let Some(lasted) = dyn_save.pass(now, || {
                    dyn_snapshot_if_dirty(&dyn_store_handle)
                        .map(|snapshot| write_dyn_snapshot(snapshot, dyn_persist_path.clone()))
                }) {
                    warn!(
                        secs = lasted.as_secs(),
                        "dyn_slots: a save has not ended; nothing more is saved until it does"
                    );
                }
            }
            result = tree_save.next() => tree_save_ended(&shared_tree, result),
            result = dyn_save.next() => dyn_save_ended(&dyn_store_handle, result),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {
                // Small yield to avoid busy-spinning when no timers fire.
            }
        }
    }
}

/// The periodic save of one file: at most one write in flight, and a word
/// for the log when a write does not end.
struct PeriodicSave<T> {
    round: crate::rest::engine_round::EngineRound<Result<T, String>>,
    /// When the write in flight was started.
    since: Option<tokio::time::Instant>,
    /// The write in flight has been reported as not ending.
    reported: bool,
}

impl<T> PeriodicSave<T> {
    fn new() -> Self {
        Self {
            round: crate::rest::engine_round::EngineRound::new(),
            since: None,
            reported: false,
        }
    }

    /// One pass of the save timer.
    ///
    /// With no write in flight, `start` is asked for one: it takes the
    /// snapshot and starts its write, or gives `None` when nothing changed.
    /// While a write is in flight `start` is not called, so the dirty flag
    /// is left alone and what changed since is taken at the pass after it.
    ///
    /// Returns how long the write in flight has lasted, once, when that is
    /// [`SAVE_WAIT`](sox_handlers::SAVE_WAIT) or more: nothing more is
    /// saved until it ends, and the log has to say so.
    fn pass<F, Fut>(&mut self, now: tokio::time::Instant, start: F) -> Option<Duration>
    where
        F: FnOnce() -> Option<Fut>,
        Fut: std::future::Future<Output = Result<T, String>> + Send + 'static,
    {
        if self.round.is_running() {
            let lasted = now.saturating_duration_since(self.since?);
            if self.reported || lasted < sox_handlers::SAVE_WAIT {
                return None;
            }
            self.reported = true;
            return Some(lasted);
        }
        if let Some(write) = start() {
            self.round.start(write);
            self.since = Some(now);
            self.reported = false;
        }
        None
    }

    /// The result of the write in flight; pending while there is none.
    /// Cancel-safe, as `EngineRound::next` is: nothing is changed before
    /// the result is there.
    async fn next(&mut self) -> Result<T, String> {
        let result = self.round.next().await;
        self.since = None;
        self.reported = false;
        result
    }
}

/// What the periodic save of the tree writes: a snapshot, if the tree
/// changed since the last one. The flag is cleared here; a write that fails
/// sets it again ([`tree_save_ended`]).
fn tree_snapshot_if_dirty(tree: &SharedComponentTree) -> Option<sox_handlers::SaveSnapshot> {
    let mut tree = crate::lock::write_or_recover(tree, "SOX component tree");
    tree.take_dirty().then(|| tree.save_snapshot())
}

/// A periodic save of the tree that did not reach the disk is owed again
/// at the next pass (R-74).
fn tree_save_ended(tree: &SharedComponentTree, result: Result<sox_handlers::SaveOutcome, String>) {
    if let Err(e) = result {
        crate::lock::write_or_recover(tree, "SOX component tree").mark_dirty();
        warn!("SOX: failed to save user components, will try again: {e}");
    }
}

/// What the periodic save of the dynamic slot store writes: a snapshot, if
/// the store changed since the last one.
fn dyn_snapshot_if_dirty(store: &DynSlotStoreHandle) -> Option<dyn_slots::DynSaveSnapshot> {
    let mut store = crate::lock::write_or_recover(store, "dynamic slot store");
    store.take_dirty().then(|| store.save_snapshot())
}

/// Start writing a snapshot of the dynamic slot store on a blocking thread;
/// the future gives the result. As with [`sox_handlers::write_snapshot`],
/// the write is started by this call and goes on if the future is dropped.
fn write_dyn_snapshot(
    snapshot: dyn_slots::DynSaveSnapshot,
    path: String,
) -> impl std::future::Future<Output = Result<(), String>> + Send + 'static {
    let task = tokio::task::spawn_blocking(move || snapshot.write(&path));
    async move {
        match task.await {
            Ok(result) => result,
            Err(e) => Err(format!("the save task ended early: {e}")),
        }
    }
}

/// A periodic save of the dynamic slot store that did not reach the disk
/// is owed again at the next pass.
fn dyn_save_ended(store: &DynSlotStoreHandle, result: Result<(), String>) {
    if let Err(e) = result {
        crate::lock::write_or_recover(store, "dynamic slot store").mark_dirty();
        warn!("dyn_slots: failed to save, will try again: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A path that cannot be written: its parent is a file.
    fn unwritable(dir: &tempfile::TempDir, name: &str) -> String {
        let blocker = dir.path().join("blocker");
        std::fs::write(&blocker, "x").unwrap();
        blocker.join(name).to_str().unwrap().to_string()
    }

    /// A tree that saves to `path` and holds one component of the user's.
    fn tree_saving_to(path: &str) -> SharedComponentTree {
        use sox_handlers::{SlotValue, VirtualComponent, VirtualSlot};
        let mut tree = ComponentTree::from_channels(&[]);
        tree.set_persist_path(path.to_string());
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
                flags: 0,
                value: SlotValue::Int(1),
            }],
            links: Vec::new(),
        });
        tree.mark_user_added(id);
        Arc::new(std::sync::RwLock::new(tree))
    }

    #[tokio::test]
    async fn a_periodic_save_of_the_tree_is_taken_once_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sox_components.json");
        let tree = tree_saving_to(path.to_str().unwrap());
        let snapshot = tree_snapshot_if_dirty(&tree).expect("the tree changed");
        // Taken: nothing more is owed, and nothing is written yet.
        assert!(tree_snapshot_if_dirty(&tree).is_none());
        assert!(!path.exists());

        tree_save_ended(&tree, sox_handlers::write_snapshot(snapshot).await);
        assert!(path.exists());
        assert!(tree_snapshot_if_dirty(&tree).is_none());
    }

    #[tokio::test]
    async fn a_periodic_save_of_the_tree_that_fails_is_owed_again() {
        let dir = tempfile::tempdir().unwrap();
        let tree = tree_saving_to(&unwritable(&dir, "sox_components.json"));
        let snapshot = tree_snapshot_if_dirty(&tree).expect("the tree changed");
        let result = sox_handlers::write_snapshot(snapshot).await;
        assert!(result.is_err(), "{result:?}");

        tree_save_ended(&tree, result);
        assert!(tree_snapshot_if_dirty(&tree).is_some());
    }

    type Write = tokio::sync::oneshot::Receiver<Result<u8, String>>;

    /// A write that ends when its sender is used.
    async fn until(write: Write) -> Result<u8, String> {
        write.await.unwrap_or_else(|_| Err("dropped".into()))
    }

    /// A pass that finds nothing to save, and says whether it was asked.
    fn nothing(asked: &mut bool) -> Option<std::future::Ready<Result<u8, String>>> {
        *asked = true;
        None
    }

    #[tokio::test]
    async fn no_second_periodic_write_starts_while_one_is_in_flight() {
        let start = tokio::time::Instant::now();
        let mut save: PeriodicSave<u8> = PeriodicSave::new();
        let (done, write) = tokio::sync::oneshot::channel();
        assert_eq!(save.pass(start, || Some(until(write))), None);

        // In flight: the snapshot is not asked for, so the dirty flag is
        // left for the pass after the write.
        let mut asked = false;
        assert_eq!(save.pass(at(start, 5_000), || nothing(&mut asked)), None);
        assert!(!asked, "a second write was asked for");

        done.send(Ok(7)).unwrap();
        assert_eq!(save.next().await, Ok(7));
        assert_eq!(save.pass(at(start, 10_000), || nothing(&mut asked)), None);
        assert!(asked, "nothing was asked for after the write ended");
    }

    #[tokio::test]
    async fn a_periodic_write_that_does_not_end_is_said_once() {
        let wait = sox_handlers::SAVE_WAIT;
        let start = tokio::time::Instant::now();
        let mut save: PeriodicSave<u8> = PeriodicSave::new();
        let (done, write) = tokio::sync::oneshot::channel();
        save.pass(start, || Some(until(write)));

        let mut asked = false;
        let just_before = start + wait - Duration::from_millis(1);
        assert_eq!(save.pass(just_before, || nothing(&mut asked)), None);
        assert_eq!(save.pass(start + wait, || nothing(&mut asked)), Some(wait));
        assert_eq!(save.pass(start + 2 * wait, || nothing(&mut asked)), None);
        assert!(!asked);

        // It ends at last, and a later write that does not end is said again.
        done.send(Err("late".into())).unwrap();
        assert_eq!(save.next().await, Err("late".to_string()));
        let again = start + 3 * wait;
        let (_kept, write) = tokio::sync::oneshot::channel();
        save.pass(again, || Some(until(write)));
        assert_eq!(save.pass(again + wait, || nothing(&mut asked)), Some(wait));
    }

    #[tokio::test]
    async fn a_periodic_write_is_started_by_the_pass_not_by_the_wait_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sox_components.json");
        let tree = tree_saving_to(path.to_str().unwrap());
        let mut save: PeriodicSave<sox_handlers::SaveOutcome> = PeriodicSave::new();
        save.pass(tokio::time::Instant::now(), || {
            tree_snapshot_if_dirty(&tree).map(sox_handlers::write_snapshot)
        });
        // `next` is not called: the file is written all the same.
        for _ in 0..1000 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(path.exists(), "the write waited for the loop to poll it");
        assert_eq!(save.next().await, Ok(sox_handlers::SaveOutcome::Written));
    }

    fn store_with_a_tag() -> DynSlotStoreHandle {
        let mut store = DynSlotStore::with_defaults();
        store
            .set(300, "note".into(), dyn_slots::DynValue::Str("mine".into()))
            .unwrap();
        Arc::new(std::sync::RwLock::new(store))
    }

    #[tokio::test]
    async fn a_periodic_save_of_the_tags_is_taken_once_and_written() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dyn_slots.json");
        let store = store_with_a_tag();
        let snapshot = dyn_snapshot_if_dirty(&store).expect("the store changed");
        assert!(dyn_snapshot_if_dirty(&store).is_none());
        assert!(!path.exists());

        let result = write_dyn_snapshot(snapshot, path.to_str().unwrap().to_string()).await;
        dyn_save_ended(&store, result);
        assert!(path.exists());
        assert!(dyn_snapshot_if_dirty(&store).is_none());
    }

    #[tokio::test]
    async fn a_periodic_save_of_the_tags_that_fails_is_owed_again() {
        let dir = tempfile::tempdir().unwrap();
        let store = store_with_a_tag();
        let snapshot = dyn_snapshot_if_dirty(&store).expect("the store changed");
        let result = write_dyn_snapshot(snapshot, unwritable(&dir, "dyn_slots.json")).await;
        assert!(result.is_err(), "{result:?}");

        dyn_save_ended(&store, result);
        assert!(dyn_snapshot_if_dirty(&store).is_some());
    }

    fn at(start: tokio::time::Instant, millis: u64) -> tokio::time::Instant {
        start + Duration::from_millis(millis)
    }

    #[test]
    fn a_refresh_that_is_not_old_yet_is_not_overdue() {
        let start = tokio::time::Instant::now();
        let mut watch = RefreshWatch::new(start);
        assert_eq!(watch.overdue(start), None);
        assert_eq!(watch.overdue(at(start, 4_999)), None);
        assert!(!watch.is_stale());
    }

    #[test]
    fn a_stall_is_reported_once() {
        let start = tokio::time::Instant::now();
        let mut watch = RefreshWatch::new(start);
        assert_eq!(
            watch.overdue(at(start, 5_000)),
            Some(Duration::from_secs(5))
        );
        assert!(watch.is_stale());
        assert_eq!(watch.overdue(at(start, 6_000)), None);
        assert_eq!(watch.overdue(at(start, 60_000)), None);
        assert!(watch.is_stale());
    }

    #[test]
    fn a_good_refresh_ends_the_stall_and_says_how_long_it_was() {
        let start = tokio::time::Instant::now();
        let mut watch = RefreshWatch::new(start);
        watch.overdue(at(start, 7_000));
        assert_eq!(watch.good(at(start, 21_000)), Some(Duration::from_secs(21)));
        assert!(!watch.is_stale());
        // The age counts from that refresh.
        assert_eq!(watch.overdue(at(start, 25_999)), None);
        assert_eq!(
            watch.overdue(at(start, 26_000)),
            Some(Duration::from_secs(5))
        );
    }

    #[test]
    fn a_good_refresh_without_a_stall_reports_nothing() {
        let start = tokio::time::Instant::now();
        let mut watch = RefreshWatch::new(start);
        assert_eq!(watch.good(at(start, 1_000)), None);
        assert_eq!(watch.good(at(start, 2_000)), None);
        // Slow answers that each arrive in time never add up to a stall.
        assert_eq!(watch.overdue(at(start, 6_900)), None);
    }

    #[test]
    fn a_clock_that_reads_earlier_than_the_last_refresh_is_no_stall() {
        let start = tokio::time::Instant::now();
        let mut watch = RefreshWatch::new(at(start, 10_000));
        assert_eq!(watch.overdue(start), None);
        assert_eq!(watch.good(start), None);
    }
}
