# Hardcoded Limits Audit

> **Status (2026-11-18)**: re-checked against `master` `b48484b`. Most values are unchanged, but many line numbers moved. Search by constant name rather than trusting the `file:line` below.
>
> **Moved (same value):**
> - `MAX_PARSE_DEPTH` → `rest/filter.rs:115`; CORS max-age → `rest/mod.rs:1217` (`with_global_layers`, S-35); `ws.rs` constants → lines 29-33 (S-22).
> - `CONSECUTIVE_FAIL_THRESHOLD`: removed in S-72 (2026-12-03). It only reset the poll failure counter and had no other effect.
> - `ERR_YIELD` / `ERR_RESTART` / `ERR_HIBERNATE` → `sandstar-svm/src/types.rs:72-74`.
> - `args.rs`: rate limit line 75, port 53, bind 57.
> - `main.rs`: command channel 439, watch expiry 396. `run_loop.rs` (the event loop, moved out of `main.rs` in S-61): poll result timeout 521, slow-poll warning 320.
>
> **Changed or removed:**
> - `RETRY_COOLDOWN` is gone. It is now `RETRY_COOLDOWN_BASE = 30` and `RETRY_COOLDOWN_MAX = 300` with exponential backoff (`engine.rs:35,39`).
> - `sandstar-svm/src/runner.rs` was deleted with the C path. Its `STACK_SIZE` and sleep constants no longer exist. The unused `VmConfig.max_stack_size` is 64 KB, while the interpreter hardcodes a 4096-cell (16 KB) stack.
>
> **Added since the audit:**
> - `MAX_SESSIONS = 4` in `sox/dasp.rs:39`. Different from `auth.rs` `MAX_SESSIONS = 256`. Since 2.35.0 (S-166) it counts authenticated sessions only; handshakes have `MAX_PENDING_HANDSHAKES` (table below).
> - `CLIENT_TIMEOUT_SECS` also in `rest/live.rs` and `rest/rows.rs`.
> - Driver write level 16, duration 30 s and poll interval 5 s (`drivers/loader.rs`).
> - MQTT cache max age 600 s; BACnet discovery 2 s, COV renewal 240 s, foreign-device TTL 300 s, COV cache 600 s.
> - BACnet `REDISCOVERY_MIN` = 30 s, `REDISCOVERY_MAX` = 600 s, `DRAIN_MAX_PACKETS` = 64 (`drivers/bacnet/mod.rs`, R-25/S-49): while a configured device is not in the registry, a poll sends a Who-Is (no waiting) first 30 s after `open()`, then doubling to at most every 10 min; each poll first reads up to 64 waiting datagrams without blocking (I-Am of a configured, missing device → registry; COV → cache); socket errors while reading at most one `warn` a minute. Keep hardcoded.
> - BACnet `UNRESPONSIVE_BACKOFF_MIN` = 30 s, `UNRESPONSIVE_BACKOFF_MAX` = 300 s (`drivers/bacnet/mod.rs`, R-25/S-50): after a request to a device times out (4 × 3 s), its points are not read for 30 s, doubling to at most 5 min while it keeps timing out; they fail at once meanwhile. Writes are always sent. Keep hardcoded.
> - MQTT `MQTT_RECONNECT_MIN` = 1 s, `MQTT_RECONNECT_MAX` = 60 s, `MQTT_OPEN_WAIT` = 2 s (`drivers/mqtt.rs`, R-25/S-51): after a connection error the event loop waits 1 s, doubling to at most 60 s, and polls again (rumqttc reconnects on the next poll); `open()` waits up to 2 s for the first CONNACK, then returns with the driver `Down` and the loop still trying. Keep hardcoded.
> - Driver `FAILURE_REMINDER_INTERVAL` = 600 s (`drivers/loader.rs`, S-49): a point's error is logged when it starts or changes, and a `warn` summary repeats every 10 min while points keep failing. Keep hardcoded.
> - Request body limit 1 MB (`rest/mod.rs:1231`, `with_global_layers`); since S-35 it also covers the tags, alerts, roxWarp and simulator routes, which had axum's 2 MB `Json` default before. Driver actor channel capacity 64.
> - `/file/*` request path: `MAX_URI_LEN` = 1024 bytes, `MAX_SEGMENT_LEN` = 255 bytes (`rest/file_ops.rs`, R-15/S-160); longer answers 400 before the disk is touched. Keep hardcoded (255 is `NAME_MAX` on Linux).
> - Log files kept: 14 by default (`--log-max-files`, `logging.rs`).
> - roxWarp timer bounds: 1..=86400 s (`roxwarp/cluster.rs`).
> - `--cluster-insecure` default off (`args.rs`, R-54, S-36): without it and without mTLS certificates the cluster listener and peer connections stay off. CLI only; the cluster JSON config cannot set it (`ClusterConfig.allow_plain` is `serde(skip)`).
> - roxWarp `PEER_ANOMALY_WARN_INTERVAL_MS` = 60,000 ms (`roxwarp/cluster.rs:225`, R-45/R-27, 2026-11-19): at most one `warn` per minute about bad peer points (NaN/inf value, future timestamp); the rest go to `debug`. Keep hardcoded.
> - roxWarp `MAX_PEER_FUTURE_SKEW_MS` = 300,000 ms (5 min) (`roxwarp/cluster.rs:230`, R-27, 2026-11-19): a peer point whose timestamp is further ahead of the local clock is rejected (logged, rate-limited), so a peer cannot pin a channel under last-writer-wins. **Consider** making it configurable if field clocks drift more.
> - roxWarp `MAX_FILTER_DEPTH` = 32 (`roxwarp/handler.rs:611`, S-24): deepest `and`/`or` nesting evaluated in a point filter (REST cluster query, roxWarp `query`); terms past it do not match. Without it a long chain overflowed the stack and killed the process. Keep hardcoded.
> - BACnet `MALFORMED_WARN_INTERVAL_SECS` = 60 s (`drivers/bacnet/mod.rs:157`, S-24): at most one `warn` per minute for frames that fail to decode; the rest go to `debug`. The same interval limits `reply from an unexpected address ignored` and `COV notification that matches no subscription ignored`, each on its own (R-34, S-93). Keep hardcoded.
> - `MAX_WRITE_DURATION_SECS` = 31,536,000 s (1 year) (`sandstar-engine/src/priority.rs:25`, R-10/S-25): longest timed priority write. `channel_write_level` rejects a longer, negative, NaN or infinite duration (0 is the only "no expiry"; a negative one was taken as no expiry before S-100) (REST `pointWrite` answers 400); a negative duration is still a permanent write. Without it a huge `duration` panicked in `Duration::from_secs_f64` and killed the process. Keep hardcoded.
> - `MAX_INTERNED_NAMES` = 65,534 (`sandstar-server/src/sox/name_intern.rs:25`, R-47/S-26): most SOX component names the intern table holds. When full, names no component carries any more (left by renames and removals) are dropped and the new name is interned; only a table full of names in use refuses it (one `warn`), and components keep their names either way. Persistence writes only names still in use. Before S-26 the 65,535th name hit an `assert!` and killed the process.
> - `MAX_INTERNED_TAG_NAMES` = 65,536 (`sandstar-server/src/sox/dyn_slots.rs:76`, R-47/S-26): most dynamic tag names the interner holds (the whole `u16` id space). When full, new names are not interned (one `warn`); only accepted keys are interned. Before S-26 the id wrapped to 0 in release.
> - `/live` `LOG_PREVIEW_BYTES` = 240 (`rest/live.rs:57`, R-6/S-24): RX/TX log preview, cut back to a UTF-8 character boundary.
> - GPIO60 retry every 20 watchdog kicks, at most 30 retries (`watchdog.rs`).
> - systemd unit: `WatchdogSec=10`, `MemoryLimit=128M`.
> - Sedona `byte` slot 0 to 255, `short` slot 0 to 65535 (both unsigned; `rest/sox_api.rs` `json_to_slot_value`, S-124): a JSON or REST write outside the range is refused, not cut.

Comprehensive list of all hardcoded limits and constants across the Sandstar Rust codebase.
Audited: 2026-03-10

## Legend

- **Keep**: Correct as a compile-time constant. Changing would require protocol/spec changes.
- **Configurable**: Already exposed via CLI flag or environment variable.
- **Consider**: Could benefit from being configurable in a future release.
- **Document**: Acceptable as-is but should be documented for operators.

---

## REST API & HTTP Server

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `MAX_WATCHES` | 64 | `sandstar-server/src/cmd_handler.rs` | 30 | **Consider** — operators with many clients may need more. CLI flag `--max-watches`. |
| `MAX_CHANNELS_PER_WATCH` | 256 | `sandstar-server/src/cmd_handler.rs` | 34 | **Document** — generous for typical use. Keep hardcoded. |
| `WATCH_LEASE_SECS` | 3600 (1h) | `sandstar-server/src/cmd_handler.rs` | 27 | **Document** — matches Haystack convention. Keep hardcoded. |
| `MAX_PARSE_DEPTH` | 32 | `sandstar-server/src/rest/filter.rs` | 79 | **Keep** — security limit to prevent stack overflow in filter parser. |
| Rate limit default | 100 req/s | `sandstar-server/src/args.rs` | 65 | **Configurable** — already via `--rate-limit` / `SANDSTAR_RATE_LIMIT`. |
| HTTP port default | 8085 | `sandstar-server/src/args.rs` | 43 | **Configurable** — already via `--http-port` / `SANDSTAR_HTTP_PORT`. |
| HTTP bind default | 127.0.0.1 | `sandstar-server/src/args.rs` | 47 | **Configurable** — already via `--http-bind` / `SANDSTAR_HTTP_BIND`. |
| SOX/DASP bind default | 0.0.0.0 | `sandstar-server/src/args.rs` | `sox_bind` | **Configurable** via `--sox-bind` / `SANDSTAR_SOX_BIND` (an IP address, S-135). |
| roxWarp listener bind default | 0.0.0.0 | `sandstar-server/src/args.rs` | `cluster_bind` | **Configurable** via `--cluster-bind` / `SANDSTAR_CLUSTER_BIND` (an IP address, S-135). |
| CORS max-age | 3600s (1h) | `sandstar-server/src/rest/mod.rs` | 1217 | **Document** — standard value. Keep hardcoded. |

## WebSocket

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `MAX_WS_CONNECTIONS` | 32 | `sandstar-server/src/rest/ws.rs` | 23 | **Consider** — may need tuning for multi-client deployments. |
| `HEADER_READ_TIMEOUT` | 30 s | `sandstar-server/src/rest/http1.rs` | 84 | **Keep** — time a client has to send the head of a request on the REST port (R-72, S-118). It also closes a keep-alive connection that stays idle that long; clients reconnect for the next request. Upgraded WebSocket connections are not affected. The TLS and cluster listeners do not have it. |
| `DRAIN_WAIT` | 2 s | `sandstar-server/src/rest/http1.rs` | 92 | **Keep** — how long process shutdown waits for the open connections of the plain REST port to finish (S-144) and for its WebSocket sessions to close (S-149). A request in flight sends its response; idle connections close at once. After it the process leaves and what is still open is cut (a handler that does not return, a client that does not read its response or has sent part of a first request), with the WARN `REST: connections still open at shutdown`. Runs at the same time as `LAST_SAVE_WAIT` (3 s) and is shorter, so with `--sox` a stop takes no longer. `/roxwarp` sessions and the TLS listener are not covered. |
| `CLOSE_WAIT` | 1 s | `sandstar-server/src/rest/ws_sessions.rs` | 51 | **Keep** — how long after the stop a WebSocket session (`/live`, `/api/rows`, `/api/ws`) may still send the answer it owed and its close frame (1001) and wait for the client's answer to it (S-149). One deadline for all sessions, counted from the stop. A client that does not read or does not answer keeps its session that long. Shorter than `DRAIN_WAIT`, so such a client does not make the shutdown wait run out. |
| `MIN_POLL_INTERVAL_MS` | 200ms | `sandstar-server/src/rest/ws.rs` | 24 | **Keep** — floor to prevent CPU overload. |
| `MAX_POLL_INTERVAL_MS` | 60,000ms (1min) | `sandstar-server/src/rest/ws.rs` | 25 | **Keep** — ceiling to ensure eventual delivery. |
| `DEFAULT_POLL_INTERVAL_MS` | 1,000ms | `sandstar-server/src/rest/ws.rs` | 26 | **Document** — sensible default for building automation. |
| `CLIENT_TIMEOUT_SECS` | 120s | `sandstar-server/src/rest/ws.rs` | 27 | **Document** — idle WS client disconnect timeout. |
| `PUSH_BACKOFF_AFTER_TIMEOUT` | 10s (`ENGINE_REPLY_TIMEOUT`) | `sandstar-server/src/rest/ws.rs` | 37 | **Keep** — after an engine timeout a connection starts its next push round no earlier than this (R-28, S-22). |
| `CLIENT_QUEUE_CAPACITY` | 16 requests | `sandstar-server/src/rest/ws.rs` | 41 | **Keep** — client engine requests (`subscribe`, `unsubscribe`, `refresh`) a connection queues for its single engine slot; when full the connection stops reading until one finishes (R-28, S-23). |
| `MAX_CLIENT_MESSAGE_BYTES` | 16 KiB | `sandstar-server/src/rest/ws.rs` | 46 | **Keep** — largest `/api/ws` client message and frame; larger closes the connection (library default 64 MiB). A subscribe with 256 ids is under 4 KiB (S-23). |
| `CLEANUP_QUEUE_CAPACITY` | 256 watch ids | `sandstar-server/src/rest/ws.rs` | 50 | **Keep** — shared queue of watches to close after disconnect; overflow is logged and left to the lease (S-22). |
| `CLEANUP_RETRY_DELAY` | 10s | `sandstar-server/src/rest/ws.rs` | 54 | **Keep** — first pause before retrying a timed-out `watch_unsub`; doubles on each further timeout (S-22). |
| `CLEANUP_RETRY_MAX_DELAY` | 600s | `sandstar-server/src/rest/ws.rs` | 57 | **Keep** — longest pause between cleanup attempts for one watch; about ten attempts within the hour (S-22). |
| `CLEANUP_MAX_AGE` | 3600s | `sandstar-server/src/rest/ws.rs` | 61 | **Keep** — cleanup gives up on a watch after this; equals `WATCH_LEASE_SECS` (S-22). |
| `CLEANUP_FULL_WARN_INTERVAL_SECS` | 60s | `sandstar-server/src/rest/ws.rs` | 64 | **Keep** — at most one "cleanup queue full" `warn` per interval (S-22). |

## Authentication (SCRAM-SHA-256)

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `DEFAULT_ITERATIONS` | 10,000 | `sandstar-server/src/auth.rs` | 31 | **Document** — PBKDF2 iteration count. RFC 5802 minimum is 4096. |
| `NONCE_LEN` | 24 bytes | `sandstar-server/src/auth.rs` | 32 | **Keep** — cryptographic parameter. |
| `HANDSHAKE_TIMEOUT_SECS` | 30s | `sandstar-server/src/auth.rs` | 33 | **Keep** — prevents hanging auth handshakes. |
| `SESSION_LIFETIME_SECS` | 86,400 (24h) | `sandstar-server/src/auth.rs` | 34 | **Consider** — operators may want shorter sessions for security. |
| `MAX_SESSIONS` | 256 | `sandstar-server/src/auth.rs` | 35 | **Consider** — may need tuning for high-traffic deployments. |
| `SESSION_COOKIE` | `sandstar_session` | `sandstar-server/src/rest/mod.rs` | — | **Keep** — set by `POST /api/auth` on SCRAM success (`HttpOnly; SameSite=Strict; Path=/`, no `Secure` because the device serves plain HTTP). Accepted on `/live`, `/live/sedonaState`, `/api/rows`, `/api/ws` (S-32). |
| WS allowed origins | empty (same host only) | `sandstar-server/src/args.rs` | — | **Configurable** — `--ws-allowed-origins` / `SANDSTAR_WS_ALLOWED_ORIGINS` (comma separated). Only checked when auth is on (S-32). |

## Engine Core

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `MAX_LEVELS` | 17 | `sandstar-engine/src/priority.rs` | 15 | **Keep** — matches BACnet priority array (levels 1-17). Protocol constant. |
| `MAX_WRITE_DURATION_SECS` | 31,536,000 (1 year) | `sandstar-engine/src/priority.rs` | 25 | **Keep** — longest timed write; longer, negative, NaN or infinite durations are rejected (S-25, S-100). |
| `PWM_MAX_DUTY_NS` | 4,294,967,295 ns (about 4.29 s) | `sandstar-engine/src/engine.rs` | 44 | **Keep** — longest PWM duty the engine writes; same bound as the Linux HAL `write_duty`. A PWM write below 0 or above it is refused with `OutputOutOfRange` (REST 400) and not stored (R-73, S-99). With `low` and `high` set on the channel the range is narrowed to them. |
| `HAL_RETRY_FAST_ATTEMPTS` | 10 polls | `sandstar-engine/src/engine.rs` | 47 | **Keep** — a failed output write is written again on each of this many polls (about 10 s at the 1 s poll); covers the udev permission delay after a GPIO export (R-79). |
| `HAL_RETRY_SLOW_INTERVAL` | 30 s | `sandstar-engine/src/engine.rs` | 49 | **Keep** — retry period for an output whose hardware write keeps failing (e.g. a PWM chip that does not exist, R-78); repeats are logged at debug. |
| `MAX_WHO_LEN` | 16 | `sandstar-engine/src/priority.rs` | 18 | **Keep** — writer identity string cap. Sufficient for identifiers. |
| `MAX_STAGES` | 16 | `sandstar-engine/src/sequencer.rs` | 8 | **Keep** — max stages in a lead sequencer. 16 matches typical HVAC systems. |
| `RETRY_COOLDOWN` | 30 polls | `sandstar-engine/src/engine.rs` | 33 | **Document** — polls before retrying a failed channel. |
| `POLL_RETRY_INTERVAL` | 30 polls | `sandstar-engine/src/poll.rs` | 7 | **Document** — mirrors `RETRY_COOLDOWN`. |
| `SMOOTH_BUFFER_MAX` | 10 | `sandstar-engine/src/conversion/filters.rs` | 11 | **Keep** — max smoothing window size. Matches C engine. |

## Sensor & Conversion Constants

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `I2C_RAW_MAX` | 32,767.0 | `sandstar-engine/src/channel.rs` | 10 | **Keep** — 15-bit I2C ADC range. Hardware constant. |
| `ZERO_DROP_BASELINE` | 50.0 | `sandstar-engine/src/channel.rs` | 13 | **Document** — threshold for zero-drop detection. |
| `SDP810_SPIKE_RATIO` | 5.0 | `sandstar-engine/src/channel.rs` | 16 | **Document** — spike rejection ratio for SDP810 sensor. |
| `SPIKE_CONFIRM_READINGS` | 3 | `sandstar-engine/src/conversion/filters.rs` | 75 | **Document** — rejected readings in a row, agreeing with the first of them, that both spike detectors take for a new level instead of a glitch (R-30, S-71). A `spikeThreshold` that is not a number above 1 leaves only equal readings in agreement. Lower follows a step sooner and lets shorter faults through. |
| `NEAR_ZERO` | 1.0 | `sandstar-engine/src/conversion/filters.rs` | 79 | **Keep** — below this magnitude two rejected readings agree whatever their ratio. Same band as the zero-drop check. |
| `DEFAULT_DEAD_BAND` | 5.0 Pa | `sandstar-engine/src/conversion/sdp610.rs` | 20 | **Document** — SDP610 dead band. |
| `DEFAULT_K_FACTOR` | 14,000.0 | `sandstar-engine/src/conversion/sdp610.rs` | 23 | **Document** — SDP610 flow coefficient. |
| `DEFAULT_HYST_ON` | 16.0 Pa | `sandstar-engine/src/conversion/sdp610.rs` | 26 | **Document** — SDP610 fan hysteresis on threshold. |
| `DEFAULT_HYST_OFF` | 8.0 Pa | `sandstar-engine/src/conversion/sdp610.rs` | 29 | **Document** — SDP610 fan hysteresis off threshold. |
| `DEFAULT_SCALE_FACTOR` | 60.0 | `sandstar-engine/src/conversion/sdp610.rs` | 32 | **Document** — SDP610 scaling factor. |

## HAL (Hardware Abstraction — Linux)

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `MAX_RETRIES` | 3 | `sandstar-hal-linux/src/i2c.rs` | 38 | **Keep** — I2C retry count before failure. |
| `RETRY_BASE_MS` | 10ms | `sandstar-hal-linux/src/i2c.rs` | 41 | **Keep** — I2C retry backoff base. |
| `SDP810_TRIGGER_DELAY_MS` | 45ms | `sandstar-hal-linux/src/i2c.rs` | 45 | **Keep** — sensor datasheet timing. |
| `SDP810_RESET_DELAY_MS` | 20ms | `sandstar-hal-linux/src/i2c.rs` | 49 | **Keep** — sensor datasheet timing. |
| `MAX_PORTS` | 8 | `sandstar-hal-linux/src/uart.rs` | 46 | **Keep** — max UART ports on BeagleBone. |
| `READ_RETRIES` | 10 | `sandstar-hal-linux/src/uart.rs` | 35 | **Keep** — UART read retry attempts. |
| `READ_RETRY_DELAY_MS` | 100ms | `sandstar-hal-linux/src/uart.rs` | 39 | **Keep** — UART retry delay. |
| `RX_BUF_SIZE` | 64 bytes | `sandstar-hal-linux/src/uart.rs` | 43 | **Keep** — UART receive buffer. |

## IPC & Networking

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `MAX_FRAME_SIZE` | 1,048,576 (1MB) | `sandstar-ipc/src/protocol.rs` | 11 | **Document** — max IPC message size. Prevents unbounded allocation. |
| IPC `IO_TIMEOUT` | 5s | `sandstar-server/src/ipc.rs` | 43 | **Document** — total time to read one command frame, and again to write the reply. Connections are served on their own tasks, never in the main loop (R-28, S-42). |
| IPC `REPLY_TIMEOUT` | 10s | `sandstar-server/src/ipc.rs` | 47 | **Document** — one deadline for queueing the command and getting the engine's reply. On expiry the client gets `Error(...not run)`; the main loop skips a command whose client gave up (S-42). |
| IPC `MAX_CONNECTIONS` | 4 | `sandstar-server/src/ipc.rs` | 50 | **Document** — IPC connections served at once, also the IPC command channel capacity. A fifth gets `Error("busy...")` (S-42). |
| IPC `SHUTDOWN_REPLY_WAIT` | 1s | `sandstar-server/src/ipc.rs` | 53 | **Keep** — `Shutdown` waits this long for its reply to be written; kept short for systemd `WatchdogSec=10` (S-42). |
| IPC `ACCEPT_BACKOFF` / `ERROR_REPLY_TIMEOUT` / `LOG_EVERY` | 100ms / 1s / 10s | `sandstar-server/src/ipc.rs` | 56-62 | **Keep** — pause after a failed `accept`; time for a failure reply; one IPC failure log line per kind per period, with a suppressed count (S-42). |
| CLI `IO_TIMEOUT` | 20s | `sandstar-cli/src/client.rs` | 12 | **Keep** — `sandstar-cli` read/write timeout; above the server's own deadlines so its error reply arrives first (S-42). |
| CLI `UNIX_SOCKETS` | `/var/run/sandstar/sandstar-engine.sock`, then `/tmp/sandstar-engine.sock` | `sandstar-cli/src/main.rs` | 45 | **Keep** — where `sandstar-cli` looks for the engine on Unix without `--socket`: the installed unit's socket first, the server's own default second, with a note on stderr (from 2.34.0; R-89, S-163). Elsewhere `TCP_ADDRESS` = `127.0.0.1:9813`. |
| `ENGINE_REPLY_TIMEOUT` | 10s | `sandstar-server/src/rest/mod.rs` | 146 | **Document** — max wait for an `EngineHandle` command (send + reply). On timeout the caller gets `engine timeout` (REST: 503); a state-changing command may still run later (R-28, S-20). |
| Engine timeout warn interval | 60s | `sandstar-server/src/rest/mod.rs` | 160 | **Keep** — first timeout per 60 s logged at `warn`, the rest at `debug`. |
| `HEALTH_ENGINE_TIMEOUT` | 2s | `sandstar-server/src/rest/handlers.rs` | 369 | **Document** — `/health` waits at most this long for the engine; otherwise 503 with `healthy:false` (R-28, S-21). |
| `REFRESH_BACKOFF_AFTER_TIMEOUT` | 10s | `sandstar-server/src/sox/mod.rs` | 41 | **Keep** — pause before the next SOX tree refresh after an engine timeout (S-22). |
| `REFRESH_STALE_AFTER` | 5s | `sandstar-server/src/sox/mod.rs` | 47 | **Keep** — age of the last good SOX tree refresh at which channel components read `Stale` and logic holds its inputs (R-65, S-84). Above the 1 s refresh period so a slow answer does not trip it; below `ENGINE_REPLY_TIMEOUT`, so it is watched on every tick rather than on the failure. |
| `MAX_SESSIONS` (DASP) | 4 | `sandstar-server/src/sox/dasp.rs` | 39 | **Keep** — authenticated SOX sessions at one time; a HELLO beyond it is answered `CLOSE(Busy)`, unless its address holds one of the four (the new session then replaces that one when it logs in). Unauthenticated handshakes are not counted (from 2.35.0; R-3, S-166). |
| `SESSION_TIMEOUT_SECS` | 60s | `sandstar-server/src/sox/dasp.rs` | 43 | **Keep** — an authenticated SOX session with no packet from its own address for this long is closed (`CLOSE(Timeout)`). |
| `MAX_PENDING_HANDSHAKES` | 8 | `sandstar-server/src/sox/dasp.rs` | 47 | **Keep** — SOX handshakes that have a CHALLENGE and no valid AUTHENTICATE yet. When full, a new HELLO takes the place of the one that has waited longest; that one gets no reply (from 2.35.0; S-166). |
| `HANDSHAKE_TIMEOUT_SECS` | 15s | `sandstar-server/src/sox/dasp.rs` | 51 | **Keep** — how long a SOX handshake may stay unauthenticated, counted from its HELLO; a KEEPALIVE does not extend it, and nothing is sent when it is dropped (from 2.35.0; S-166). The Sedona client's own retry timing was not measured; raise it if a slow link needs more. |
| `REFUSAL_LOG_WINDOW` | 10s | `sandstar-server/src/sox/dasp.rs` | 56 | **Keep** — a refused HELLO, a refused login, a handshake pushed out, a failed SOX login, a HELLO of another DASP version and a socket error each write at most one `warn` per window, with the number held back (from 2.35.0; S-166). |
| SOX packets per round | 16 | `sandstar-server/src/sox/mod.rs` | — | **Keep** — most UDP packets the SOX loop takes before it lets other tasks run (a literal in the loop). Since 2.35.0 (S-166) handshake, keepalive and close packets count towards it and no longer end the round; a `save` or a file request that goes to the disk still does. |
| `REFRESH_WARN_INTERVAL` | 60s | `sandstar-server/src/sox/mod.rs` | 38 | **Keep** — SOX tree refresh runs every second; a non-timeout failure is logged at `warn` at most once per interval, the rest at `debug` (S-21). |
| `LAST_SAVE_WAIT` | 3s | `sandstar-server/src/sox/mod.rs` | 117 | **Keep** — how long the SOX server is waited for at shutdown while it writes what is not on disk yet (`sox_components.json`, `dyn_slots.json`). After it the process leaves without the save, with `SOX: the server did not end at shutdown; what it had not saved is lost` at ERROR. Kept well below the unit's `WatchdogSec=10`, which is not fed during the wait (S-133, R-85). |
| `FIRST_USER_COMP_ID` | 7 | `sandstar-server/src/sox/sox_handlers.rs` | — | **Keep** — component ids below it are the system components (app and services); they are never deleted, neither by request nor as part of a subtree (S-55) |
| `CHANNEL_COMP_BASE` | 100 | `sandstar-server/src/sox/sox_handlers.rs` | — | **Keep** — first id of the components that stand for engine channels; the range ends at `channel_comp_end` (base + number of channels). From 2.33.0 (S-158) a component in this range is not deleted, alone or as part of a subtree, by any delete request (`/live` and `/api/rows`, `DELETE /api/sox/comp/{id}`, SOX `d`): it would come back at the next start, but its links would not (R-18). The range is fixed when the tree is built, so the component of a channel that a reload removed is refused as well until the next start. After 2.35.0 (unreleased, S-168) a component in this range is not renamed either and takes no component below it (`rename_refusal`, `add_refusal`); a system component (`id < 7`) is not renamed. A user component (id from `channel_comp_end`) named `ch<N>` or `ch_<N>` is the bridge to channel N; an output takes one bridge, and of several in a saved file the lowest id writes (S-169) |
| `MISSING_TABLE` | `usize::MAX` | `sandstar-engine/src/table.rs` | — | **Keep** — table index given to a channel whose conversion table is gone after a reload; it names no table, so the channel reads as fault and refuses writes (S-56) |
| `MAX_INTERNED_NAMES` | 65,534 | `sandstar-server/src/sox/name_intern.rs` | 25 | **Keep** — SOX name intern table size; a full table drops unused names, never panics (S-26). |
| `MAX_INTERNED_TAG_NAMES` | 65,536 | `sandstar-server/src/sox/dyn_slots.rs` | 76 | **Keep** — dynamic tag name interner size (whole `u16` space); full interner stops interning (S-26). |
| `MAX_TAG_NAME_BYTES` | 63 | `sandstar-server/src/sox/dyn_slots.rs` | 27 | **Keep** — dynamic tag names must be Haystack names `[a-z][A-Za-z0-9_]*` of at most 63 bytes; REST `PUT /api/tags` answers 400, `/api/rows` `setTags` `BAD_REQUEST`. Names loaded from an older `dyn_slots.json` are kept (one `warn`) and can be deleted, not rewritten (R-48, S-46). |
| `MAX_TAG_VALUE_BYTES` | 4096 | `sandstar-server/src/sox/dyn_slots.rs` | 29 | **Keep** — largest `Str` / `Ref` dynamic tag value (R-48, S-46). |
| `DEFAULT_MAX_TOTAL_BYTES` | 2 MiB | `sandstar-server/src/sox/dyn_slots.rs` | 31 | **Keep** — budget for all dynamic tag names and values (`Str`/`Ref` by length, other values as 8 bytes), beside the count limits 64 per component / 10,000 total. A write that would pass it is refused (`LIMIT_EXCEEDED` on `/api/rows`); every write is all tags or none (R-48, S-46). |
| `SAVE_WAIT` | 30s | `sandstar-server/src/sox/sox_handlers.rs` | 578 | **Keep** — how long a write of `sox_components.json` is waited for. A client's `save` (binary SOX, `/live`, `/api/rows`, REST) is answered `save failed` after it, with `SOX: saving user components failed` at ERROR; the write itself is not stopped and may still reach the disk. For the save every 5 s, and for `dyn_slots.json`, one WARN says that a save has not ended, and nothing more of that file is saved until it does. The binary SOX loop handles no other packet while it waits for a client's save (S-132). |
| `FILE_REQUEST_WAIT` | 30s | `sandstar-server/src/sox/sox_handlers.rs` | 7582 | **Keep** — how long the handler of a binary SOX file request that goes to the disk (`fileOpen`, `fileClose`, `fileRename`) is waited for; it runs on a blocking thread (from 2.34.0; S-161, R-15). After it the client is answered `timed out`, with `SOX: file request has not ended and is not waited for any longer` at ERROR. The handler is not stopped: what it does when the disk answers still happens, and `SOX: file request ended after its wait` at WARN says so. The binary SOX loop handles no other packet while it waits. |
| `WITHHELD_WARN_AFTER` | 15s | `sandstar-server/src/sox/sox_handlers.rs` | 3954 | **Keep** — how long a value is kept from a channel before `SOX: channel write withheld` is logged; longer than a chain of links takes to settle after a start, so a healthy start logs nothing (S-85). Where links form a loop the wait after the first reading is one pass per logic component (not a constant), so a large tree with a loop can log it once at a start. |
| `MAX_CATCH_UP_STEPS` | 3600 | `sandstar-server/src/sox/sox_handlers.rs` | 3966 | **Keep** — the most one-second steps a timed SOX component (`DlyOn`, `DlyOff`, `Ramp`, `UpDn`) takes in one pass after a gap in which it was not evaluated; an hour. Bounds the work of one pass; the rest of a longer gap is dropped with a warning (R-70, S-92). |
| `SOX_PUT_MAX_SIZE` | 10 MiB | `sandstar-server/src/sox/sox_handlers.rs` | 6686 | **Keep** — largest file a SOX put may announce; checked before the path, so a refused put creates nothing (R-15, S-45). |
| `SOX_FILE_XFER_IDLE` | 60s | `sandstar-server/src/sox/sox_handlers.rs` | 6683 | **Keep** — one SOX file transfer at a time, owned by the session that opened it; dropped (nothing written) when that session is gone or sends nothing for this long, checked on the 10 s cleanup tick. The owner's next fileClose then answers "transfer expired" (R-15, S-45). |
| `SOX_WRITE_QUEUE` | 64 | `sandstar-server/src/sox/write_queue.rs` | 30 | **Keep** — SOX channel writes (client `w`, logic→channel) wait here for the single SOX writer, which sends one at a time and keeps the last value per channel and level. A full queue or a non-finite value drops the write; after an engine timeout the rest of the batch is dropped as stale. Drops and engine errors are counted; one `warn` a minute for both, each dropped write at `debug` with channel, level and value. A dropped write is not retried (R-40, S-47). |
| `SOX_CHUNK_SIZE` | 256 | `sandstar-server/src/sox/sox_handlers.rs` | 6873 | **Keep** — file transfer chunk size when the client asks for 0. A put is written only when every chunk arrived with its exact size (else fileClose answers "incomplete"); the path is checked again and directories created at fileClose, and the file is replaced atomically (temp file + rename) (S-45). |
| `WRITE_ALLOWED_DIRS` | `etc/manifests`, `etc/config` (under `/home/eacio/sandstar`) | `sandstar-server/src/sox/sox_handlers.rs` | 7025 | **Keep** — the directories a SOX put (`fileOpen`/`fileClose`) or `fileRename` may write into; anything else answers `invalid path` before the disk is touched. `/tmp` was in the list up to 2.33.0 (S-162, R-15): every local user can write there, and up to 2.33.0 the service's IPC socket was there too (S-163). Off Linux the OS temp directory is added, for development; `TMPDIR` does not widen the list on the device. A directory that other local users can write into does not belong here (`SECURITY.md`, hardening). |
| Command channel capacity | 64 | `sandstar-server/src/main.rs` | 439 | **Document** — mpsc channel buffer for REST commands. |

## Sedona VM (SVM)

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| `STACK_SIZE` | 65,536 (64KB) | `sandstar-svm/src/runner.rs` | 104 | **Keep** — generous for ARM. Matches Sedona VM spec. |
| SVM yield sleep | 10ms | `sandstar-svm/src/runner.rs` | 149 | **Keep** — Sedona yield period. |
| SVM hibernate sleep | 100ms | `sandstar-svm/src/runner.rs` | 154 | **Keep** — Sedona hibernate period. |
| SVM error retry sleep | 1s | `sandstar-svm/src/runner.rs` | 173 | **Keep** — cooldown after SVM error. |
| `ERR_YIELD` | 253 | `sandstar-svm/src/types.rs` | 77 | **Keep** — Sedona VM protocol constant. |
| `ERR_RESTART` | 254 | `sandstar-svm/src/types.rs` | 78 | **Keep** — Sedona VM protocol constant. |
| `ERR_HIBERNATE` | 255 | `sandstar-svm/src/types.rs` | 79 | **Keep** — Sedona VM protocol constant. |

## Control Engine

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| Default write level | 8 | `sandstar-server/src/control.rs` | 119-120 | **Keep** — BACnet priority 8 (manual operator). Standard default. |
| Default PID kp | 1.0 | `sandstar-server/src/control.rs` | 122-123 | **Keep** — safe default proportional gain. |
| Default PID max output | 100.0 | `sandstar-server/src/control.rs` | 125-126 | **Keep** — 0-100% output range. |
| Default PID bias | 50.0 | `sandstar-server/src/control.rs` | 128-129 | **Keep** — midpoint output bias. |
| Default PID interval | 1000ms | `sandstar-server/src/control.rs` | 134-135 | **Keep** — 1 Hz PID execution rate. |
| Default sequencer hysteresis | 0.5 | `sandstar-server/src/control.rs` | 137-138 | **Keep** — prevents stage oscillation. |
| Poll interval default | 1000ms | `sandstar-server/src/args.rs` | 31 | **Configurable** — already via `--poll-interval-ms`. |

## Server Infrastructure

| Constant | Value | File | Line | Recommendation |
|----------|-------|------|------|----------------|
| Watch expiry timer | 60s | `sandstar-server/src/main.rs` | 396 | **Document** — periodic stale watch cleanup interval. |
| Poll result timeout | 5s | `sandstar-server/src/run_loop.rs` | 521 | **Document** — max wait for in-flight poll during shutdown. |
| Slow poll warning threshold | 1s | `sandstar-server/src/run_loop.rs` | 320 | **Document** — logs warning when poll exceeds 1 second. |

---

## Summary: Candidates for Future CLI Flags

These limits are the best candidates for runtime configurability if operators need tuning:

1. **`MAX_WATCHES`** (64) — `--max-watches`
2. **`MAX_WS_CONNECTIONS`** (32) — `--max-ws-connections`
3. **`MAX_SESSIONS`** (256) — `--max-sessions`
4. **`SESSION_LIFETIME_SECS`** (86,400) — `--session-lifetime`

All other limits are either already configurable, protocol/hardware constants, or safety
guards that should not be changed without careful analysis.
