# Sandstar Rust — Progress Overview

**Last updated:** 2026-11-18 (audited against `master` `b48484b`; earlier text last updated 2026-04-20)
**Current version:** workspace `2.36.0` (`Cargo.toml`, 2026-12-30); `CHANGELOG.md` covers 2.9.0 to 2.36.0. Latest tag `v2.36.0` (2026-12-30) is on `master`. Earlier tags: `v2.35.0` (2026-12-29), `v2.34.0` (2026-12-27), `v2.33.0` (2026-12-26), `v2.32.0` (2026-12-25), `v2.31.0` (2026-12-25), `v2.30.0` (2026-12-24), `v2.29.0` (2026-12-23), `v2.28.0` (2026-12-18), `v2.27.0` (2026-12-17), `v2.26.0` (2026-12-17), `v2.25.0` (2026-12-16), `v2.24.0` (2026-12-16), `v2.23.0` (2026-12-16), `v2.22.0` (2026-12-13), `v2.21.0` (2026-12-13), `v2.20.0` (2026-12-09), `v2.19.0` and `v2.18.0` (both 2026-12-07), `v2.17.0`, `v2.16.0` and `v2.15.0` (all 2026-12-04), `v2.14.0`, `v2.13.0`, `v2.12.0` and `v2.11.0` (all 2026-12-03), `v2.10.0` (2026-11-26), `v2.9.0` (2026-04-25) and `v2.9.1` (2026-04-29; that tag had no `Cargo.toml` bump).
**Deployed:** one field BeagleBone runs `2.36.0+5f24f84` (2026-12-30; version + git hash, readable from `/api/about` `buildInfo`).
**Workspace:** 7 crates. Tests: 3739 passed on Windows, 0 failed (34 suites; Linux CI also runs the platform-gated tests). `test_sys_ticks` is flaky.
**Quality gate:** `bash tools/gates.sh` (fmt, clippy `-D warnings`, `test --no-fail-fast`, `linux-hal,svm` check). CI is green on `master`.
**GitHub:** https://github.com/Project-SandStar/Sandstar_Rust
**Research docs:** each `../research/NN_*.md` now starts with a "Status (2026-11-18)" block; the doc-by-doc summary is [`../research/PROGRESS_REPORT_2026_11_18.md`](../research/PROGRESS_REPORT_2026_11_18.md).

This is the single-read status tracker for the Sandstar Rust project. It consolidates everything in `docs/Progress/` into one scan. For per-phase rationale, design decisions, or operator instructions, follow the links into the detailed documents — they remain the **source of truth**.

---

## Table of contents

- [§1 TL;DR status matrix](#1-tldr-status-matrix)
- [§2 Completed work](#2-completed-work)
  - [§2.1 Pure Rust VM migration](#21-pure-rust-vm-migration)
  - [§2.2 SOX/DASP protocol + DDC engine](#22-soxdasp-protocol--ddc-engine)
  - [§2.3 Haystack filter improvements (Project A)](#23-haystack-filter-improvements-project-a)
  - [§2.4 BACnet/IP driver (Project B)](#24-bacnetip-driver-project-b)
  - [§2.5 MQTT driver (Project C)](#25-mqtt-driver-project-c)
  - [§2.6 Poll integration + shared tick task](#26-poll-integration--shared-tick-task)
  - [§2.7 Driver Framework v2 — Phase 12.0A](#27-driver-framework-v2--phase-120a)
  - [§2.8 Native editor backend — Phase 14.0G](#28-native-editor-backend--phase-140g)
  - [§2.9 Maintenance steps S-1 to S-9 (2026-11)](#29-maintenance-steps-s-1-to-s-9-2026-11)
- [§3 REST API surface](#3-rest-api-surface)
- [§4 Deployment state](#4-deployment-state)
- [§5 Quality gates](#5-quality-gates)
- [§6 What's pending](#6-whats-pending)
- [§7 Version timeline](#7-version-timeline)
- [§8 Document map](#8-document-map)

---

## §1 TL;DR status matrix

| Area | Status | Primary doc |
|------|--------|-------------|
| Pure Rust VM migration | ✅ Port complete, no C left. ⚠ The VM cannot yet run real scode (natives get no VM memory) and the field service does not start it; control logic runs on the SOX dataflow | [PURE_RUST_PLAN.md](PURE_RUST_PLAN.md), [PURE_RUST_VM_COMPLETION_PLAN.md](PURE_RUST_VM_COMPLETION_PLAN.md), [research/13](../research/13_SEDONA_VM_RUST_PORTING_STRATEGY.md) |
| SOX/DASP protocol (20/20 commands) | ✅ Complete (off by default; the field service runs with `--sox`) | [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 8.0A-SOX |
| Visual DDC programming + dataflow engine | ✅ Complete (full loop verified on hardware) | [ROADMAP_v2.md](ROADMAP_v2.md) |
| Haystack filter (`not` compound, `->` path) | ✅ Complete — Project A | [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) |
| BACnet/IP driver (read + write + COV + RPM + BBMD) | ✅ Complete — Project B, 11 phases, live-validated | [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md), [BACNET_SETUP.md](BACNET_SETUP.md) |
| MQTT driver | ✅ Complete — Project C, 4 phases, live-validated | [IMPLEMENTATION_PLAN_MQTT.md](IMPLEMENTATION_PLAN_MQTT.md), [MQTT_SETUP.md](MQTT_SETUP.md) |
| Poll integration (driver → engine channels) | ✅ Complete — shared tick task in rest/mod.rs | [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) Stage 1/2 |
| REST API + WebSocket | ✅ 30+ routes (see §3), bearer + SCRAM auth, rate limit, WS push. Since S-31 every HTTP write route is behind the auth layer and since S-32 the editor endpoints (`/live`, `/api/rows`, `/live/sedonaState`) are too (bearer header or session cookie, plus an Origin check). `/roxwarp` on the REST port has no auth and is mounted only with `--cluster-insecure` (S-36) | [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 1, [DRIVER_REST_API.md](DRIVER_REST_API.md) |
| Security hardening | 🟡 Partial. Open: the packaged unit binds `0.0.0.0` with no auth (the test device turns it on with a drop-in since S-38); `/roxwarp` outside `check_auth` when `--cluster-insecure` is given (§3, S-36); at shutdown the TLS listener does not let a request in flight finish and cuts its WebSockets (the plain REST port lets a request finish since S-144 and closes its WebSocket sessions with a close frame since S-149; SIGTERM stops the loop and runs the shutdown steps since S-43) | [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 5.7, §Phase 6.5 |
| Visual DDC editor | 🟡 14.0A REST complete. 14.0B–F were superseded by 14.0G (native backend for the external Vue editor): about 75%, G-6 open, G-7/G-8 partial | [IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md](IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md) |
| Driver Framework v2 (Phase 12) | ✅ All sub-phases complete (12.0A–G + 12.0D.WS). Caveats: BACnet COV subscriptions never start in production; drivers come from the startup configuration only (the REST create and delete routes were removed in 2.33.0, S-157); Modbus is not loadable; MQTT has no TLS (it reconnects since S-51, 2.10.0) | [IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md](IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md) |
| Clustering — roxWarp (Phase 9) | 🟡 9.0a + 9.0b + 9.0c shipped; 9.0d SkySpark Fantom pod open. The typed binary-Trio format exists in code but is not what goes over the wire | [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 9, [research/16](../research/16_ROXWARP_PROTOCOL.md) |
| Dynamic Slots (Phase 13) | ✅ All 7 sub-phases complete — `DynSlotStore`, REST `/api/tags/{id}`, ROX `readTags`/`setTags`/`deleteTag`, SOX `readComp` extension, filter engine integration, atomic persistence | [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 13 |
| Field sensor validation | 🟡 The field device has live HVAC channels; one table-converted reading looks implausible and is under investigation | — |
| Real BACnet vendor device validation | 🟡 Pending — no hardware available | — |
| Maintenance steps S-1 to S-9 (Nov 2026) | ✅ CI gate green again, toolchain pin, log retention, cluster interval validation, watchdog visibility/retry, gate script, secrets hook (§2.9) | — |

Legend: ✅ complete · 🟡 partial / deferred / paused · ⬜ not started

---

## §2 Completed work

### §2.1 Pure Rust VM migration

**Source of truth:** [PURE_RUST_PLAN.md](PURE_RUST_PLAN.md), [PURE_RUST_VM_COMPLETION_PLAN.md](PURE_RUST_VM_COMPLETION_PLAN.md)

Shipped in v2.0.0 (2026-04-10). All 240 Sedona VM opcodes and 131 native methods rewritten in Rust; the C source tree (`csrc/`, `ffi.rs`, `runner.rs`) was deleted. `pure-rust-vm` is the default; the `cc` crate no longer appears in the build.

Phase transitions (all ✅):

1. Enable 37 previously-disabled native methods
2. Wire server to use `RustSvmRunner`
3. Integration test against real `.scode` files
4. Make pure-rust-vm the default
5. Remove the C FFI path

**Resulting footprint:**
- `sandstar-svm` crate: 577 tests, `build.rs` is a no-op
- ARM .deb: 1.8 MB
- Target binary: 5.4 MB (server), 779 KB (CLI), stripped

### §2.2 SOX/DASP protocol + DDC engine

**Source of truth:** [ROADMAP_v2.md](ROADMAP_v2.md) §Phase 8.0A-SOX and §SOX Protocol Implementation Status

All 20/20 SOX editor commands implemented. Full DASP transport with UDP reliable messaging and ACK piggybacking. 185 component types from 15 kits. Dataflow engine with cycle detection (DFS). 35 executable component types (Add2, Sub2, Mul2, Div2, Tstat, ConstFloat, PID, …). Full DDC loop verified on real hardware: sensor (121 °F) through Tstat to heating output.

Key implementation facts (from [ROADMAP_v2.md](ROADMAP_v2.md)):
- Null-terminated strings (Sedona wire format)
- Sedona Str encoding: `u2(size_including_null) + chars + 0x00`
- DASP ACK piggybacking on response datagrams
- `sox_components.json` auto-save every 5s, and once more at shutdown (S-133)
- Channel-to-logic bridge via "chXXXX" naming (e.g. rename a `ConstFloat` to `ch1713` to proxy live sensor data; the value is copied only while the channel is `ok`, otherwise the component keeps its last value (from 2.14.0))
- 200-message COV burst on subscribe, 50/tick normal rate limit

### §2.3 Haystack filter improvements (Project A)

**Source of truth:** [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) Project A

Completed 2026-04-13.

| Phase | Scope | Status |
|---|---|---|
| A1 | Proper `not` operator — `Expr::Not(Box<Expr>)` AST variant; fixed parse_term bug where `Expr::Missing(format!("{:?}", other))` produced nonsense | ✅ |
| A2 | `->` path dereference — new `Path` struct, `Token::Arrow`, `Pather` callback, rewrote `parse_cmp`, unified `matches_full` evaluator | ✅ |
| A3 | Unified test suite expanded to cover all new paths | ✅ |
| A4 | Deployed to 1-11 with v2.0.0 | ✅ |

### §2.4 BACnet/IP driver (Project B)

**Source of truth:** [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) Project B
**Operator guide:** [BACNET_SETUP.md](BACNET_SETUP.md)

The plan originally said "read-only" but B7 (WriteProperty) was added mid-sprint. Final driver supports discovery, read (+ batching), write (priority array), COV subscribe/renew/notification cache, and BBMD foreign-device registration.

| Phase | Scope | Ver | Status |
|---|---|---|---|
| B1 | BVLL / NPDU / APDU frame codec, ObjectType, BacnetValue, TransactionTable | 2.1.0 | ✅ |
| B2 | Who-Is / I-Am discovery wired into `open()` | 2.1.0 | ✅ |
| B3 | `sync_cur()` + `read_present_value()` + retry/dispatch via TransactionTable | 2.1.0 | ✅ |
| B4 | `learn()` — reads Device.object-list + ObjectName per device; `BacnetValue::Array` | 2.1.0 | ✅ |
| B5 | REST wiring; `SANDSTAR_BACNET_CONFIGS` env; DriverHandle replaces SharedDriverManager | 2.1.0 | ✅ |
| B6 | Production deploy to 1-11 + live validation via `tools/bacnet_sim.py` | 2.1.2 | ✅ |
| B7 | WriteProperty — `Apdu::{WritePropertyRequest, SimpleAck}`, `encode_write_property`, dispatcher (Real for AI/AO/AV, Enumerated for BI/BO/BV, priority 16) | 2.2.0 | ✅ |
| B9 | ReadPropertyMultiple — `RpmRequestSpec` + `RpmResult`, sync_cur groups by device and batches; fallback to individual RP on Error PDU | 2.3.0 | ✅ |
| B8 | SubscribeCOV wire-level — `Apdu::{SubscribeCovRequest, UnconfirmedCovNotification, ConfirmedCovNotification}`, on_watch/on_unwatch tracking | 2.4.0 | ✅ |
| B8.1 | COV notification reception — `CovCache` with max_age expiry; 6 inline recv loops process notifications as side-effect | 2.5.0 | ✅ |
| B8.2 | COV subscription renewal — `CovSubscription.subscribed_at`, `renewal_interval` (default 240s = 80% of lifetime), piggyback on `sync_cur` | 2.5.1 | ✅ |
| B10 | BBMD / Router — Register-Foreign-Device and Distribute-Broadcast-To-Network encoders, BVLL-Result decoder; auto-registration in `open()`. Forwarded-NPDU is **not** decoded (found 2026-12-07, R-71): devices behind a BBMD that answer by broadcast are not discovered, see BACNET_SETUP §4 | 2.5.0 | ✅ |

**Two critical operational notes** (documented in [BACNET_SETUP.md](BACNET_SETUP.md)):
1. Linux hosts typically need an explicit firewalld rule: `firewall-cmd --permanent --zone=public --add-port=47808/udp && firewall-cmd --reload`. Without it, conntrack drops the I-Am reply because its source doesn't match the outbound broadcast tuple. This was how the v2.1.2 debug logging was used to diagnose the issue on 1-11.
2. `point_id` in the config MUST correspond to an existing VirtualAnalog channel in `database.zinc`. The driver does NOT auto-create channels. Writes to non-existent channels fail cleanly with `channel N not found` (logged as WARN).

### §2.5 MQTT driver (Project C)

**Source of truth:** [IMPLEMENTATION_PLAN_MQTT.md](IMPLEMENTATION_PLAN_MQTT.md)
**Operator guide:** [MQTT_SETUP.md](MQTT_SETUP.md)

rumqttc 0.24 (pure-Rust, cross-compiles cleanly under Zig CC). All 4 phases shipped 2026-04-17.

| Phase | Scope | Commit | Ver | Status |
|---|---|---|---|---|
| M1 | Client lifecycle — `MqttConfig` / `MqttObjectConfig`, `MqttDriver` with AsyncClient + event-loop task, open/close/ping/learn | `3abd14c` | 2.8.0-dev | ✅ |
| M2 | Value cache + `sync_cur` — shared `Arc<Mutex<MqttValueCache>>`, JSON pointer extraction, plain-f64 parse | `a6b7049` | 2.8.0-dev | ✅ |
| M3 | `AsyncDriver::write()` — publish to `publish_topic`, payload format (`"N"` or `{"value":N}` JSON) | `4191fc2` | 2.8.0-dev | ✅ |
| M4 | Server wiring (`load_mqtt_drivers` in `rest/mod.rs`), 5 E2E tests, `MQTT_SETUP.md` | `763bdea` | 2.8.0 | ✅ |

**Live validation:** mosquitto 2.1.2 on Windows dev box `<dev-host>:1884` → `mosquitto_pub -t sandstar/test/humidity -m "55.5"` → cache → `sync_cur` → `write_channel` at priority 16 → `/api/read?id=103` returned `cur=55.5`. (ISP blocks outbound TCP 1883 to public brokers; local mosquitto was the workaround.)

### §2.6 Poll integration + shared tick task

**Source of truth:** [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) (Stage 1 and Stage 2 sections)

The gap that no one had noticed until v2.6.0: the driver actor's loop was purely command-driven. Nothing invoked `handle.sync_all()` periodically, so every `sync_cur` implementation — BACnet + MQTT — was effectively dead code in production.

**Fix** (now shared by both drivers): `load_bacnet_drivers` and `load_mqtt_drivers` in `rest/mod.rs` each spawn a `tokio::spawn` tick task (5s interval, `MissedTickBehavior::Skip`) that:
1. Calls `handle.sync_all(tick_points.clone()).await`
2. For each `Ok(value)` result: calls `engine.write_channel(point_id, Some(value), level=16, who="bacnet:{id}" | "mqtt:{id}", duration=30s)`

Values now flow end-to-end: `peer → driver.sync_cur → engine channel → /api/read`.

Also in this work:
- Version bump choreography: v2.6.0 added `register_point` + `add_poll_bucket`; v2.6.1 added the tick task; v2.7.0 wired results into engine.write_channel. Deployed incrementally with verification at each step.
- Discovery for both drivers documented its value: the live broker validation for MQTT used this path end-to-end.

### §2.7 Driver Framework v2 — Phase 12.0A

**Source of truth:** [IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md](IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md)
**Research:** [research/18_*.md](../research/18_SEDONA_DRIVER_FRAMEWORK_V2.md)

Phase 12.0A completed 2026-04-17 (v2.8.1). Scoped refactor that collapses the ~200-line-each `load_bacnet_drivers` + `load_mqtt_drivers` functions in `rest/mod.rs` into a single generic `load_drivers<L: DriverLoader>(handle, engine_handle)` helper.

| Piece | Location | Description |
|---|---|---|
| `DriverLoader` trait | `crates/sandstar-server/src/drivers/loader.rs` | 5 associated items (env var, driver type, label, config type, factory) capture everything that differs between drivers |
| `load_drivers<L>` | same file | Parse env var → register drivers → register points → add poll bucket → `open_all` → spawn tick task. Single source of truth for the whole glue. |
| `BacnetLoader` | `drivers/bacnet/mod.rs` | Impl for BACnet: `ENV_VAR="SANDSTAR_BACNET_CONFIGS"`, factory `BacnetDriver::from_config`, who prefix `"bacnet"` |
| `MqttLoader` | `drivers/mqtt.rs` | Impl for MQTT: `ENV_VAR="SANDSTAR_MQTT_CONFIGS"`, factory `MqttDriver::from_config`, who prefix `"mqtt"` |

**Net LOC impact:** `rest/mod.rs` dropped from ~1,400 to ~998 lines (-417 lines of duplication removed); `loader.rs` added 289 lines (generic + reusable); two loader impls added ~30 lines each. Net: -~130 LOC, but more importantly adding a 4th driver is now ~30 lines of glue instead of ~200.

Behavior preserved identically — 2,643 tests still passed at the time, deployed v2.8.1 with the BACnet driver still running cleanly.

> **Update (2026-11-18):** 12.0B-G and 12.0D.WS were also completed the same week (v2.8.2-v2.8.8, see §7 and [IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md](IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md)). The "deferred" note that stood here is obsolete.

### §2.8 Native editor backend — Phase 14.0G

**Source of truth:** [IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md](IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md)

Serves the external Vue editor directly from the Rust binary, replacing the SkySpark/Fantom bridge: shared SOX op dispatcher (`sox/sox_ops.rs`), the `/live` WebSocket (Fantom dialect), `/live/sedonaState`, `/file/*`, `/library/` and editor assets. G-0 to G-5 are done; v2.9.0 (`03b4979`, 2026-04-25) and the fix-pack tagged v2.9.1 (`44de90b`, 2026-04-29) were production bring-up fixes. Open: G-6 (`.sab` → `.sax` endpoint), G-7 (`.deb` bundle, SCRAM on `/live` and `/file`), G-8 (protocol tests, setup guide).

### §2.9 Maintenance steps S-1 to S-9 (2026-11)

Tracked step by step in the internal progress notes; summary of what reached `master`:

| Step | Result |
|---|---|
| S-5 | CI quality gate green again (clippy, IPC tests on the Unix transport, PWM test). Toolchain pinned to 1.99.1 (`rust-toolchain.toml`, CI); MSRV 1.82. Project rules tracked under `.claude/rules/`. |
| S-6 | Credential-bearing `tools/` scripts moved out of git (`.gitignore` credentials block). |
| S-7 | Log retention: daily files `sandstar-engine.log.YYYY-MM-DD`, newest 14 kept (`--log-max-files`, `SANDSTAR_LOG_MAX_FILES`), pruned by the date in the file name. roxWarp timer intervals validated on load (1..=86400 s). Table files fall back to the `tables.csv` path. Watchdog logs why a device cannot be opened. |
| S-8 | GPIO60 (external watchdog) export is logged and retried in `initialize.sh`; the engine retries opening GPIO60 for about 5 minutes after a failed start. Deployed as `2.9.0+3b8e97c`. |
| S-9 | `tools/gates.sh` quality-gate runner; a hook that blocks file-tool access to credential files; process rules (branch per step, status ladder, plan approval). |

---

## §3 REST API surface

Router: `router_with_auth` in `crates/sandstar-server/src/rest/mod.rs`, plus routers merged in `main.rs`. All routes are on the REST port (default 8085). The "Auth" column says whether the route is behind the `check_auth` middleware. With no token and no SCRAM user configured, `check_auth` lets every request through.

| Routes | Auth | Purpose |
|---|---|---|
| `GET /`, `/editor` + assets | no | Dashboard and bundled editor page |
| `GET /api/about`, `/api/ops`, `/api/formats`, `/api/read`, `/api/status`, `/health`, `/api/metrics`, `/metrics`, `/api/diagnostics`, `/api/channels`, `/api/polls`, `/api/tables`, `/api/history/{channel}`, `GET /api/pointWrite` | no | Read-only metadata, data and observability (`/metrics` is Prometheus text) |
| `POST /api/auth` | — | SCRAM handshake |
| `POST /api/pointWrite`, `/api/pollNow`, `/api/reload`, `/api/watchSub`, `/api/watchUnsub`, `/api/watchPoll`, `/api/hisRead`, `/api/nav`, `/api/invokeAction` | **yes** | Haystack ops and engine writes |
| `GET /api/ws` | handshake | Haystack-over-WebSocket (JSON) with SCRAM inside the socket. With auth on (S-32): a foreign browser `Origin` gets 403; a bearer header, session cookie or the deprecated legacy `?token=` pre-authenticates, otherwise the client must send an `auth` message |
| `GET /api/drivers`, `/api/drivers/{id}/status` | no | Driver listing |
| `GET /api/drivers/{id}/learn` | **yes** (S-114) | Point discovery; it starts a discovery in the driver, so it is not a plain read (R-76) |
| `POST /api/drivers/{id}/open\|close\|ping\|message\|write`, `POST /api/syncCur` | **yes** | Driver lifecycle ([DRIVER_REST_API.md](DRIVER_REST_API.md)). From 2.33.0 (S-157) there is no `POST /api/drivers` or `DELETE /api/drivers/{id}`: drivers come from the startup configuration only (R-26) |
| `GET /api/sox/tree`, `/api/sox/comp/{id}`, `/api/sox/palette`, `/api/sox/names` | **yes** (S-33, `check_upgrade_auth`) | SOX component tree (with `--sox`). Bearer or `sandstar_session` cookie, plus Origin check |
| `POST/DELETE/PUT /api/sox/comp*`, `/api/sox/link` | **yes** (S-31) | SOX component edits (with `--sox`). From 2.33.0 (S-158) `DELETE /api/sox/comp/{id}` answers 403 for a channel component as it does for a system component. The same delete over `/live` answers an error envelope with the reason in `cause` (no error code on that wire), over `/api/rows` (`deleteComp`) the code `FORBIDDEN`, and the SOX `d` command an error (R-18). From 2.36.0 (S-168) a rename of a system or channel component and an add below a channel component are refused with the same answers: `PUT /api/sox/comp/{id}/name` and `POST /api/sox/comp` 403, `/live` an error envelope, `/api/rows` (`rename`, `addComp`) `FORBIDDEN`, SOX `n` and `a` an error; a name that would make a second bridge (`ch<N>`, `ch_<N>`) to an output channel is refused the same way (S-169) |
| `GET /api/rows`, `GET /live`, `GET /live/sedonaState` | **yes** (S-32, `check_upgrade_auth`) | Editor endpoints (with `--sox`). Accept `Authorization: Bearer` or the `sandstar_session` cookie from `POST /api/auth`; with auth on a browser `Origin` must be the same host or in `--ws-allowed-origins` (else 403). The editor logs in since S-32b and connects with auth on (seen on the device, last on 2026-12-24) |
| `GET /file/*` | **yes** (S-33, `check_upgrade_auth`) | File download (with `--sox`); the editor fetches kit files same-origin with the session cookie. Serves regular files below the file root only: the real location is checked, so a link that leads out of the root answers 404 (from 2.34.0; R-15, S-160) |
| `/library/`, `GET /tags` | no | Editor library stubs (with `--sox`) |
| `PUT /file/*` | **yes** (S-31; `check_write_auth` since S-37) | File upload (with `--sox`). Bearer, or the session cookie with a required `Origin` that matches the `Host` or `--ws-allowed-origins` (missing or foreign `Origin`: 403); the editor uploads kits with its cookie. The other write routes stay bearer-only. The real location is checked before a directory is created; a path that leaves the file root, a link or a directory as target answers 400; the write is atomic (from 2.34.0, S-160) |
| `GET /api/tags`, `/api/tags/stats`, `/api/tags/{comp_id}` | no | Dynamic tags (read) |
| `PUT /api/tags/{comp_id}`, `DELETE /api/tags/{comp_id}/{key}` | **yes** (S-31) | Dynamic tags (write) |
| `GET /api/alerts/active`, `/history` | no | Alert state (read) |
| `GET /api/alerts/config` (password masked), `/recipients` | **yes** (S-114) | SMTP server, account and recipient addresses (R-76) |
| `PUT /api/alerts/config`, `POST/DELETE /api/alerts/recipients*`, `POST /api/alerts/test` | **yes** (S-31) | Alert management (write, test e-mail). `PUT` with the password `********` (the GET mask) keeps the stored one, an empty one clears it; `alerts.json` is written atomically, owner-only 0600 (S-48) |
| `GET /roxwarp` | **no** ⚠ | roxWarp peer WebSocket on the REST port, mounted only with `--cluster --cluster-insecure` and no mTLS paths (S-36). Peers send no bearer token. With mTLS, peers use the cluster port only |
| `GET /api/cluster/status` | no | Cluster overview |
| `POST /api/cluster/query` | **yes** (S-31) | Distributed Haystack query |
| `GET /api/sim/state` | no | Only in builds with the `simulator-hal` feature |
| `GET /api/sim/outputs` (drains recorded writes), `POST /api/sim/inject`, `POST /api/sim/scenario` | **yes** (S-31) | Only in builds with the `simulator-hal` feature |

**Security posture:**
- `--http-bind` defaults to `127.0.0.1`. ⚠ The packaged systemd unit passes `--http-bind 0.0.0.0` and configures no auth, so a fresh install answers every route above on the LAN without credentials. Auth is turned on per device with an `EnvironmentFile` drop-in (DEPLOYMENT_CHECKLIST §7a); the test device has it since S-38 (2026-11-23).
- The SOX/DASP UDP socket and the roxWarp cluster listener bind to `0.0.0.0` by default; `--sox-bind` / `SANDSTAR_SOX_BIND` and `--cluster-bind` / `SANDSTAR_CLUSTER_BIND` set another IP address (S-135). The packaged unit sets neither. The BACnet socket is fixed to `0.0.0.0`. A listener whose address is not on the host at start-up is logged at ERROR and stays off until a restart; a SOX socket bound to one address gets no broadcast discovery; mDNS advertisement is not narrowed to the bind address.
- SOX sessions (from 2.35.0; S-166, R-3): at most 4 authenticated sessions; handshakes that have not logged in wait in a table of their own (8 places, 15 s) and do not count towards the 4. KEEPALIVE and CLOSE are taken only from the session's own address. DASP has no authentication per packet, so this does not hold against a sender that forges a client's address. The SOX credentials have a public default and the packaged unit does not set them.
- Bearer token (`--auth-token` / `SANDSTAR_AUTH_TOKEN`) and SCRAM-SHA-256 (`--auth-user` / `--auth-pass`, `SANDSTAR_AUTH_USER` / `SANDSTAR_AUTH_PASS`).
- REST TLS is behind the `tls` cargo feature; the release alias `arm-build-svm` does not enable it.
- Filter depth cap 32, watch cap 64, max channels per watch 256, body limit 1 MB, rate limit on by default (100 req/s, one counter shared by all clients).
- roxWarp cluster is fail-closed (R-54, S-36): the cluster port (default 7443) and outbound peer connections use mTLS (`--cluster-cert/--cluster-key/--cluster-ca`), or plain WS only with `--cluster-insecure`. No certificates and no flag, or a broken or incomplete mTLS setup: no cluster listener and no peer connections, with a WARN/ERROR line saying why; `/api/cluster/status` keeps answering. The field unit runs `--cluster` without either, so 7443 is closed there after S-36.
- The request counter, rate limit, body limit and CORS wrap every route on the REST port, including the tags, alerts, roxWarp/cluster and simulator routers merged in `main.rs` (`rest::with_global_layers`, applied last; R-53, S-35). Before S-35 those routers were outside these layers.
- CORS: any origin, with an explicit method and header list.
- The plain REST listener serves HTTP/1.1 only (`rest/http1.rs`, R-72, S-98): it does not answer the HTTP/2 preface or an `h2c` upgrade; WebSocket upgrades work. The TLS listener and the cluster listeners (`axum-server`) still accept HTTP/2.
- Engine calls from REST, the `/api/ws` WebSocket, SOX, roxWarp and drivers wait at most 10 s (`ENGINE_REPLY_TIMEOUT`). REST then answers `503 {"err":"engine timeout"}`; for writes and other state-changing commands the text adds "may still be applied" (R-28, S-20).
- On an engine timeout (R-28, S-21):
  - `/health` waits at most 2 s and answers `503 {"healthy":false,"uptimeSecs":0}`; a healthy engine still gives 200.
  - `/api/ws` replies with error code `ENGINE_TIMEOUT` and ends the current push round; the timed-out watch asks for all values on its next poll, because the queued poll may still advance the change baseline.
  - Since S-22, `/api/ws` push polls and the SOX tree refresh run beside their event loops, so pings, client messages and DASP packets are still handled while the engine is slow. The next round or refresh waits 10 s after a timeout. Since S-23 each `/api/ws` connection has a single engine slot: client requests (`subscribe`, `unsubscribe`, `refresh`) and push rounds share it, so a connection has at most one engine command in flight. Client requests wait in a per-connection queue of 16 and are answered in order; replies that need no engine (`pong`, auth, errors) are sent at once and may overtake them. Client messages over 16 KiB close the connection, and a `subscribe` with more than 256 ids gets `CHANNEL_LIMIT` at once.
  - Watches of closed `/api/ws` connections are closed by one shared task that retries after a timeout (pauses growing from 10 s to 10 min) and gives up after the 1 h lease. A push result taken before a client `refresh` or re-subscribe is dropped, so an older `update` never follows a newer `snapshot`.
  - `localIo` marks the points `Down` (`RemoteDown`) instead of `Fault` and stops the round.
- Signals: SIGINT (Ctrl+C) and SIGTERM (`systemctl stop`) stop the event loop and run the graceful shutdown; SIGHUP reloads the configuration directory. A SIGHUP that arrives while a poll cycle has the engine is carried out when that poll returns.
- Reload: SIGHUP, `sandstar-cli reload` and `POST /api/reload` do the same thing. `tables.csv` and `database.zinc` are reloaded first; if that fails nothing changes and `control.toml` is not read. Then `control.toml` (or the `--control-config` file) is read, unless the server runs with `--no-control` or read-only. A file with the same text as the loaded one is left alone, so PID integrals, sequencer and timer state survive; a changed file rebuilds every loop and component from scratch in 2.11.0; from 2.12.0 the reload keeps the state of each loop and component whose name is unique and whose definition is unchanged, and reset only the others, and release the priority level of every output the new file no longer writes (only levels the control runner wrote; the output goes to the next lower level if one is set, otherwise a hardware output keeps its last value and, from 2.14.0, a virtual output has no value and reads `Unknown`); a file that cannot be read or parsed gives an error reply and the loaded loops keep running. If the file is gone, the loaded loops keep running until restart. From 2.33.0 (S-151) a reload also checks the write levels stored before it against the new range and conversion of each PWM output: a level whose value the output cannot take any more is logged (`priority level holds a value the output cannot take any more`) and counted in the summary's `errors`; it is not dropped by the reload, but by the engine when it would become the effective level, so that it cannot block the other levels of its channel. The REST reply and, from 2.12.0, the `sandstar-cli reload` output carry the summary, which ends with the control result (`control: unchanged`, `control: reloaded <n> loops, <m> components`, …).

---

## §4 Deployment state

Host addresses, SSH details and site names are deliberately not written in this repository. They live in the machine-local connection files used by the deploy tooling.

| Item | State |
|---|---|
| Field devices | One BeagleBone (Debian 9, kernel 4.9, armv7). Older device labels in this repo's history refer to the same unit. |
| Installed build | `2.36.0+5f24f84` (2026-12-30); the header of this document carries the current value |
| Service | `sandstar-engine.service`: `--http-bind 0.0.0.0 --sox --cluster`. The packaged unit has no auth; this device turns it on with a site-local drop-in (`auth.conf`, since S-38) and has a second one, `file-root.conf`. The C service no longer exists. |
| Drivers | None configured: local I/O and the control loop only. The BACnet drop-in that was on the device earlier is no longer there (read 2026-12-24: the only drop-ins are `auth.conf` and `file-root.conf`, and the log has no BACnet lines). No MQTT driver. |
| Logs | `/var/log/sandstar/sandstar-engine.log.YYYY-MM-DD`, newest 14 kept. The systemd journal is volatile and holds well under an hour. |
| Watchdogs | The GPIO60 external watchdog sometimes cannot be opened at start; since S-8 the export is logged and retried. Root cause open. |

**Build** (from Windows):
- Load the machine-local cross environment first (`arm-env` script, provides `CC`/`AR`), then `cargo arm-build-svm && cargo arm-deb --no-strip`.
- The linker is a Zig wrapper targeting glibc 2.24.
- The `.deb` bundles lookup tables from a sibling `shaystack` checkout.

**Deploy:** follow [DEPLOYMENT_CHECKLIST.md](DEPLOYMENT_CHECKLIST.md). Always take a full backup of the installed version first.

**Operator documents:**
- [DEPLOYMENT_CHECKLIST.md](DEPLOYMENT_CHECKLIST.md) — deploy and rollback runbook
- [BACNET_SETUP.md](BACNET_SETUP.md) — enable, configure, firewall, BBMD, verify, troubleshoot
- [MQTT_SETUP.md](MQTT_SETUP.md) — same six sections for MQTT
- [DRIVER_REST_API.md](DRIVER_REST_API.md) — REST surface for driver lifecycle (list/open/close/ping/write/syncCur/message) + WS push behavior, with copy-pasteable curl recipes
- [HARDCODED_LIMITS.md](HARDCODED_LIMITS.md) — audit of tuning constants

---

## §5 Quality gates

- **One command:** `bash tools/gates.sh`, which runs:
  1. `cargo fmt --all -- --check`
  2. `cargo clippy --workspace -- -D warnings`
  3. `cargo test --workspace --no-fail-fast`
  4. `cargo check -p sandstar-server --no-default-features --features linux-hal,svm`
  5. `docs` reminder (not a gate): lists documents from `tools/docs-map.tsv` whose code paths changed on the branch while the document did not (rule: `.claude/rules/workflow.md` "Doküman disiplini").
- **Tests:** 3739 passed on Windows, 0 failed (Linux CI also runs the platform-gated tests). `test_sys_ticks` is flaky.
- **Toolchain:** pinned to 1.99.1 (`rust-toolchain.toml`, CI); MSRV 1.82.
- **Not clean yet:** `cargo clippy --all-targets` (lints in test code).
- **CI:** fmt, clippy and tests with the default features; then clippy and the server tests with the device features (`linux-hal,svm`); then an ARM build on push, also with `linux-hal,svm`. No `.deb` is produced. `tests/sigterm.rs` is not built with `linux-hal` (it starts the server without a configuration directory); it runs in the default-feature test step.
- **Security audit (Phase 5.7 + 6.5):** the 10 issues found then were resolved. A later full review found new open items: no auth in the field configuration, write routes outside auth, panic paths on network input in release builds (`panic = "abort"`), and SIGTERM handling (handled since S-43; see §6).

**Coverage highlights (hand-inspection, not formal tool):**
- Frame codecs (BACnet, MQTT) have round-trip + wire-snapshot tests pinning exact byte sequences
- Mock-socket tests for every read / write / subscribe path
- 10+ E2E tests spawn UDP mock BACnet devices for full-stack validation
- MQTT has 5 integration tests (config parsing, JSON shape, env-var absence)
- Subscription renewal tested with accelerated intervals

**Observability:**
- `tracing` spans across driver `open` / discovery / `sync_cur` / `write` paths
- Tick task emits structured `ok=N err=N write_err=N` log lines every 5s
- Pre-existing lints in unrelated modules (`sox_handlers.rs`, `sax_converter.rs`, …) are documented but don't block the driver gates

---

## §6 What's pending

Rewritten 2026-11-18. Ranked by risk first, then value.

### 🔴 Security and robustness (field device affected)
1. **Auth in the field configuration.** The packaged unit binds `0.0.0.0` with no auth; each device needs the auth drop-in (DEPLOYMENT_CHECKLIST §7a; on the test device since S-38). With `--cluster-insecure`, `/roxwarp` bypasses auth (§3, S-36). HTTP write routes are behind it since S-31, the editor endpoints since S-32, and the editor logs in since S-32b.
2. **Panic paths on network input.** Release builds abort on panic. The cases known in 2026-11 were fixed in 2.10.0: malformed BACnet, MQTT and Modbus input is rejected (S-24), poisoned locks are recovered (S-16 to S-19), numbers that do not fit their field are refused on `/live`, RoWS and the SOX REST API. No open case is on record; the rule for new parsers and handlers is `.claude/rules/panic-safety.md`.
3. **Graceful shutdown of the HTTP server.** SIGTERM is handled (S-43): it stops the event loop and runs the shutdown steps, with the last save of the SOX files (S-133). Since S-144 the plain REST port stops accepting at shutdown and a request in flight still sends its response (`rest/http1.rs`, waited for at most 2 s). A request that needs the engine by then is answered with an error (500, `engine stopped`) and was not carried out. Since S-149 a WebSocket session on that port (`/live`, `/api/ws`, `/api/rows`) is sent a close frame (1001, `server shutting down`) after the answer it owed, and is waited for in the same 2 s (`rest/ws_sessions.rs`). Still open: `/roxwarp` sessions are cut without a close frame, and the TLS listener (`axum_server`) is not stopped this way.
4. **Numeric output guards.** Done for the paths known so far: NaN and infinities are refused on writes and before the HAL (S-25), fault the channel on reads (S-27), are refused in driver reads and writes (S-28), are not replicated by roxWarp (S-14) and are not sent from a SOX slot into a channel (S-131). A new output path needs the same check (`.claude/rules/numeric-output.md`).

### 🟡 Correctness gaps in shipped features
5. **MQTT.** Reconnect is fixed (S-51, 2.10.0): the driver reconnects with a backoff of 1 s doubling to 60 s, subscribes again, and is `Down` meanwhile. Still open: no TLS (a config with `tls: true` is refused), and the driver has not run in the field.
6. **BACnet COV in production.** `add_watch` has no production caller, so COV subscriptions never start; values arrive by the 5 s poll.
7. **REST-created drivers.** Closed in 2.33.0 (S-157): `POST /api/drivers` and `DELETE /api/drivers/{id}` were removed, so no driver is created over REST any more. A driver created that way got no poll tick and was lost on restart (R-26).
8. **Zinc request bodies.** Every POST handler takes JSON; `/api/formats` says so since S-95 (`text/zinc`: `receive` false, `send` true).
9. **Sedona VM.** Decide its future: fix native memory access, mark experimental, or remove. It is not used in production.

### 🟢 Feature work
10. **14.0G remainder:** G-6 `.sab` → `.sax` endpoint, G-7 packaging and auth, G-8 tests and guide.
11. **roxWarp 9.0d** (Fantom pod) and putting the typed binary-Trio format on the wire, if a non-Rust peer is planned.
12. **Haystack ops not implemented:** `watchList`, `hisWrite`, `commit`, `root`, `xeto`.
13. **Field validation:** 24-48 h soak test; vendor BACnet device; the implausible table-converted reading. (The BACnet `comm fault` stream came from a simulator drop-in whose device was absent; the drop-in was removed on 2026-11-24.)
14. **Housekeeping:** `clippy --all-targets`. (Version, `CHANGELOG.md` and README were aligned in 2.10.0, S-53.)

---

## §7 Version timeline

One-week sprint 2026-04-10 → 2026-04-17:

| Date | Version | Scope |
|---|---|---|
| 2026-04-10 | 2.0.0 | Pure Rust VM complete — production baseline. Zero C. |
| 2026-04-14 | 2.1.0 | BACnet B1 frame codec deployed to 1-11 |
| 2026-04-14 | 2.1.1 | Fix: call `open_all()` on registered drivers |
| 2026-04-14 | 2.1.2 | Discovery debug logging (used to find firewalld issue) |
| 2026-04-15 | 2.2.0 | BACnet B7 WriteProperty |
| 2026-04-15 | 2.3.0 | BACnet B9 ReadPropertyMultiple |
| 2026-04-16 | 2.4.0 | BACnet B8 SubscribeCOV wire-level |
| 2026-04-16 | 2.5.0 | BACnet B8.1 COV reception + B10 BBMD |
| 2026-04-16 | 2.5.1 | BACnet B8.2 COV renewal |
| 2026-04-16 | 2.6.0 | Poll integration: `register_point` + `add_poll_bucket` |
| 2026-04-16 | 2.6.1 | Tick task — `sync_cur` actually fires |
| 2026-04-16 | 2.7.0 | Stage 2 — sync_cur results → engine channels visible in `/read` |
| 2026-04-17 | 2.8.0 | MQTT M1-M4 complete + live broker validated |
| 2026-04-17 | 2.8.1 | Phase 12.0A — generic `DriverLoader` trait + `load_drivers<L>`; rest/mod.rs shrunk by 417 lines |
| 2026-04-17 | 2.8.2 | Phase 12.0B — `PointStatus::Remote{Disabled,Down,Fault}` + `from_driver_error`; sync_cur errors now set per-point status in the actor |
| 2026-04-17 | 2.8.3 | Phase 12.0C — `SyncContext`/`WriteContext` callback-style API; `Driver` + `AsyncDriver` trait `sync_cur`/`write` now take `&mut ctx` instead of returning `Vec`. `AnyDriver` wrapper preserves the old Vec signature for actor/REST callers. Four driver impls migrated. |
| 2026-04-17 | 2.8.4 | Phase 12.0D — `CovEvent` broadcast channel. `DriverHandle::subscribe_cov()` returns a `tokio::sync::broadcast::Receiver<CovEvent>`; actor `sync_all` emits on change-of-value per point. WS bridge deferred to 12.0D.WS (trigger-based). |
| 2026-04-17 | 2.8.5 | Phase 12.0G — runtime driver-lifecycle REST: `POST /api/drivers` (create), `POST /api/drivers/{id}/{open,close,ping}`, `DELETE /api/drivers/{id}`, `POST /api/syncCur`. All behind bearer/SCRAM auth. Factory dispatches bacnet/mqtt by `driver_type` string. |
| 2026-04-17 | 2.8.6 | Phase 12.0E — custom driver messages: `DriverMessage{id, payload}` + `on_receive` trait method + `DriverHandle::send_message` + `POST /api/drivers/{id}/message`. Default impl returns NotSupported; drivers opt in per-id. |
| 2026-04-17 | 2.8.7 | Phase 12.0D.WS — WebSocket COV push. Each WS session subscribes to the CovEvent broadcast; matching watches are force-polled on next push-timer tick (~200 ms latency bound). `RecvError::Lagged`/`Closed` handled defensively. |
| 2026-04-17 | 2.8.8 | Phase 12.0F — `LocalIoDriver` migrated to `AsyncDriver` with optional engine-backed delegation. One instance registered in production via `rest/mod.rs`. Engine's own poll loop untouched; driver is a façade that exposes local channels through `/api/drivers`. |

| 2026-04-18 | 2.8.9 | 14.0Aj reorder endpoint, 14.0Ak SOX API integration tests, 9.0b mDNS peer discovery (opt-in) |
| 2026-04-20 | 2.8.10 | Prometheus `GET /metrics` (18 counters + 5 gauges, `sandstar_build_info`) |
| 2026-04-25 | 2.9.0 | Phase 14.0G native editor backend, production bring-up fixes (`03b4979`) |
| 2026-04-29 | tag v2.9.1 | 14.0G fix-pack (`44de90b`); `Cargo.toml` still says 2.9.0 |
| 2026-11 | 2.9.0+hash | Maintenance steps S-5 to S-52 deployed as hash builds; field device on `2.9.0+1beb2b1` (2026-11-24) |
| 2026-11-25 | 2.10.0 | Hardening release: version number for S-5 to S-52 (auth layering, input validation, driver recovery, package cleanup); see `CHANGELOG.md` |
| 2026-11-27 | 2.11.0 | Reload and control loops: a sensor channel without its table reads as fault, every reload path reloads `control.toml` and keeps loop state when the file is unchanged, a SIGHUP during a poll is not lost, event loop moved to `run_loop.rs` (S-58 to S-64); see `CHANGELOG.md`. Deployed 2026-12-03 as `2.11.0+a8e0cd2` |
| 2026-12-03 | 2.12.0 | Control reload: `sandstar-cli reload` prints the summary, a changed `control.toml` keeps the state of loops and components whose definition did not change, and the priority levels of removed control outputs are released (S-66 to S-68); see `CHANGELOG.md`. Deployed 2026-12-03 as `2.12.0+5a1a4c3` |
| 2026-12-03 | 2.13.0 | Sensor read path: the spike detectors follow a real change of level after 3 agreeing readings, and a read of a polled hardware input returns the value of its last poll and no longer reads the hardware (R-30; S-71, S-72); see `CHANGELOG.md`. Deployed 2026-12-03 as `2.13.0+ae7c6f7` |
| 2026-12-03 | 2.14.0 | A channel without a value is not taken for 0.0: a virtual channel nobody has written reads `Unknown`, and a SOX bridge or link from a channel that is not `ok` carries nothing (R-50, R-64; S-75 to S-77); see `CHANGELOG.md`. Deployed 2026-12-03 as `2.14.0+4887f62` |
| 2026-12-04 | 2.15.0 | SOX logic and channels: a value written to a bridged output over `/live` reaches the channel; channel components are found by channel id, not list place; saved components and links are fitted to the channels of each start (R-65, R-66, R-67; S-79 to S-82); see `CHANGELOG.md` |
| 2026-12-04 | 2.16.0 | SOX logic holds instead of working from values that are not readings: channel components read `Stale` when the engine does not answer the refresh, and nothing is written to a channel from an input that has had no reading since the start; dynamic tags of channel components are kept by channel id (R-65, R-68; S-83 to S-86); see `CHANGELOG.md`. Deployed 2026-12-04 as `2.16.0+30f69dd` |
| 2026-12-04 | 2.17.0 | Gaps in the SOX holds of 2.16.0: nothing is written to a channel from the SOX tree while the refresh is stalled, a removed link or source no longer releases an unfed value, links into engine-owned slots and values that are not finite numbers carry nothing, and a bridge name is exactly `ch`, an optional `_` and digits (R-69; S-87, S-88); see `CHANGELOG.md`. Deployed 2026-12-04 as `2.17.0+4e0d733` |
| 2026-12-07 | 2.18.0 | SOX components that keep state (`Count`, `DlyOff`, `DlyOn`, `Hysteresis`, `Ramp`, `SRLatch`, `Tstat`, `UpDn`) are not evaluated while an input they rest on has had no reading since the start; a write by the user releases a slot that kept a value from an unfed input, whatever the value (S-89, S-90) |
| 2026-12-12 | 2.21.0 | An already exported GPIO pin is not exported again, so digital and Triac outputs can be driven; a failed output write is written again (S-103); a SOX `Ramp` or `UpDn` does not stick at NaN, a failed SOX save is answered with an error and tried again (S-106); the level of a deleted or renamed channel bridge is released (S-107) |
| 2026-12-13 | 2.22.0 | `/live` pushes runtime slot values (`e` / `what:"r"`) and sends the current values once after a subscribe, so the editor shows computed values without a reload (S-108, R-82). |
| 2026-12-16 | 2.23.0 | A level write to an input channel is refused before it is stored (S-113). Alert config, recipients and driver `learn` need a credential (R-76, S-114). The REST port closes a connection whose request head does not arrive in 30 s (R-72, S-118). Invoking an action no longer answers "done" when nothing ran (R-74, S-119). CI: `cargo audit` in warning mode, Node.js 24 actions, a flaky WebSocket stress test fixed. |
| 2026-12-16 | 2.24.0 | The system components (app, folders, sox / users / plat services) carry the slot list of their kit type, so a client no longer runs off the end of the app's config event; `byte` and `short` slots are written in one and two bytes (R-83, S-121). |
| 2026-12-17 | 2.27.0 | A saved component file that holds a float that is not a number loads again, and a file that cannot be read is kept as `sox_components.json.unreadable` (R-84); `setNull` stores the null of the slot's own type and a null keeps its width on the wire; a `bool` of 2 is the null bool (S-129). |
| 2026-12-18 | 2.28.0 | A slot's value goes out in the form of the slot's type, `set` reads its value by that type, and a value that is not a finite number is not sent to a channel (S-131); the component and tag files are written off the lock and the runtime thread, and a client's save is answered when its write has ended, within 30 s (S-132); what changed since the last save is written when the server stops (R-85, S-133). |
| 2026-12-23 | 2.29.0 | The SOX and roxWarp listeners can bind to a set address, `--sox-bind` and `--cluster-bind` (S-135); a saved component file that cannot be read is moved aside and never written over, and when it cannot be kept the component file is not saved for the rest of the run (R-86, S-136). |
| 2026-12-24 | 2.30.0 | The saved component and tag files, their `.bak` copies and the `.unreadable` copy are flushed to the disk before they take their name, and the directory after it, so a power cut does not leave an empty or half-written file (R-88, S-138); the alert configuration and a file put over SOX flush their directory too (S-140); the save log lines carry `elapsed_ms` (S-141). |
| 2026-12-25 | 2.31.0 | A request in flight when the service stops gets its response, and idle REST connections are closed at once; shutdown waits up to 2 s for the rest (S-144); a binary SOX client that watches a component is sent its config slots after an `invoke`, as after a `write` (R-16, S-145); no known advisory is left in the dependencies: `rumqttc` is built without TLS and `quick-xml` is 0.41 (R-72, S-146). |
| 2026-12-25 | 2.32.0 | At shutdown a WebSocket session on the plain REST port (`/live`, `/api/rows`, `/api/ws`) is sent a close frame (1001, `server shutting down`) after the answer it owed, instead of being cut (1006); a client that does not read or does not answer keeps its session for at most 1 s (S-149). The SOX server is tested over its UDP socket (R-16, S-148) |
| 2026-12-26 | 2.33.0 | A channel component cannot be deleted any more: the delete is refused on `/live`, `/api/rows`, REST and SOX and changes nothing (R-18, S-158). `POST /api/drivers` and `DELETE /api/drivers/{id}` are removed; drivers come from the startup configuration only (R-26, S-157). A write level the output cannot take any more is dropped instead of blocking the other levels of its channel, and a reload reports such levels (R-77, S-151). CI builds and tests the device feature set (`linux-hal,svm`) (R-20, S-156); site addresses in tracked documents and tools are placeholders or command-line values (R-24, S-153 to S-155) |
| 2026-12-27 | 2.34.0 | `/file/*` checks where a path really leads, so a link out of the file root is refused, and `PUT /file/*` writes the whole file or nothing (R-15, S-160). The SOX file requests that go to the disk run off the runtime thread and are waited for at most 30 s (S-161). `/tmp` is no longer a place SOX can write to (S-162). The installed service keeps its IPC socket in `/var/run/sandstar` instead of `/tmp`, and `sandstar-cli` looks there first (R-89, S-163). |
| 2026-12-29 | 2.35.0 | SOX/DASP handshake: the limit of 4 sessions counts authenticated sessions only, handshakes wait in a table of their own (8 places, 15 s), KEEPALIVE and CLOSE are taken only from the session's own address, a HELLO no longer ends the open session of its address, the digest is compared in constant time, a session that ends gives up its subscriptions, and the SOX loop takes 16 packets a round whatever they are (R-3, S-166). The deploy how-to no longer skips the SSH host key check or puts the sudo password on a command line (R-22, S-165). |
| 2026-12-30 | 2.36.0 | SOX component tree: a system or channel component is not renamed and nothing is added below a channel component; an output channel takes one bridge (`ch<N>` / `ch_<N>`), a name that would make a second is refused, and of several in a saved file the lowest id writes; no tree event after a refused SOX add (R-18; S-168, S-169) |
| 2026-12-17 | 2.26.0 | A SOX link carries a value only into a slot of the value's own type, and into a `byte` or `short` slot only inside its range; otherwise the target keeps its value and one warning is logged (R-83, S-127); `sox_components.json` is written in id order, so it no longer changes between saves without a change (S-126). |
| 2026-12-16 | 2.25.0 | An action the server does not carry out (`restart`, `reboot`, `quit`, …) is refused on all three invoke paths instead of being answered as done (R-74, S-123); a JSON or REST write to a `byte` or `short` slot outside its range is refused (R-83, S-124). |
| 2026-12-09 | 2.20.0 | The plain REST port serves HTTP/1.1 only and the advised crates are updated; a PWM duty outside the hardware range is refused; caller mistakes get 4xx and a negative write duration is refused; a write that does not reach the output is logged (S-98, S-99, S-100, S-101) |
| 2026-12-07 | 2.19.0 | SOX `DlyOn`, `DlyOff`, `Ramp` and `UpDn` count seconds, not evaluations; the BACnet client takes a reply only from the address its request went to and a COV notification only if it matches a subscription; `/api/formats` no longer says Zinc request bodies are accepted (S-92, S-93, S-95) |

---

## §8 Document map

| Doc | Purpose |
|---|---|
| [ROADMAP_v2.md](ROADMAP_v2.md) | Master phase ledger, 860 lines — everything from Phase 0 to Phase 14. Covers SOX details, security audit, feature gaps, research summaries. |
| [IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md](IMPLEMENTATION_PLAN_FILTER_AND_BACNET.md) | Project A + B per-phase detail, 838 lines. Design rationale, byte layouts, per-phase scope + completion notes. |
| [IMPLEMENTATION_PLAN_MQTT.md](IMPLEMENTATION_PLAN_MQTT.md) | Project C plan — scope, schema, risk table, completion criteria, progress log. |
| [IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md](IMPLEMENTATION_PLAN_DRIVER_FRAMEWORK.md) | Phase 12 plan. Completed (12.0A-G). |
| [IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md](IMPLEMENTATION_PLAN_NATIVE_EDITOR_BACKEND.md) | Phase 14.0G plan (native backend for the external Vue editor). About 75% done. |
| [NOTES_EDITOR_ROWS_SPIKE.md](NOTES_EDITOR_ROWS_SPIKE.md), [NOTES_FANTOM_MSGTYPE_SEMANTICS.md](NOTES_FANTOM_MSGTYPE_SEMANTICS.md) | 14.0G spike and reference notes (implemented). |
| [PURE_RUST_PLAN.md](PURE_RUST_PLAN.md) | Historical: plan to rewrite the VM in pure Rust (complete). |
| [PURE_RUST_VM_COMPLETION_PLAN.md](PURE_RUST_VM_COMPLETION_PLAN.md) | Historical: 5-phase plan to make pure-Rust the default (complete). |
| [BACNET_SETUP.md](BACNET_SETUP.md) | **Operator guide** for BACnet. Enable, configure, firewall, BBMD, verify, troubleshoot. |
| [MQTT_SETUP.md](MQTT_SETUP.md) | **Operator guide** for MQTT. Same six-section structure. |
| [DRIVER_REST_API.md](DRIVER_REST_API.md) | **Operator/integrator guide** for the driver REST surface (Phase 12 endpoints). Auth model, per-endpoint curl recipes, WS push behavior, error codes, troubleshooting. |
| [DEPLOYMENT_CHECKLIST.md](DEPLOYMENT_CHECKLIST.md) | Deploy, verify and rollback runbook (rewritten 2026-11-18). |
| [HARDCODED_LIMITS.md](HARDCODED_LIMITS.md) | Audit of tuning constants across REST/WS/engine/sensors/HAL/IPC/SVM. |
| `../research/` | Pre-migration analysis (20 numbered docs, 00–19), each with a 2026-11-18 status block. Summary: [PROGRESS_REPORT_2026_11_18.md](../research/PROGRESS_REPORT_2026_11_18.md); older snapshots `STATUS_REPORT_2026_04_09.md` and `PROGRESS_REPORT_2026_04_10.md` are superseded. |

---

## Maintenance

This document is the **derived snapshot**. The plan documents listed above are the **source of truth** — when a phase ships, the plan doc's phase row gets the ✅ and commit hash, and this overview gets a matching one-line update in the relevant §2 table and §7 timeline.

**Don't use this file to track work in progress** — use the plan docs' progress logs for that. This is the "are we done?" view, not the "what's next?" view.

---

*Generated 2026-04-17 from the plan documents in this directory; header, §1, §2.7-§2.9, §3-§8 revised 2026-11-18 against the code at `b48484b`. For the live authoritative status, follow the per-section links — this overview is a snapshot.*
