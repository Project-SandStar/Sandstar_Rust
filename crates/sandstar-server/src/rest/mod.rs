//! Haystack REST API built on Axum.
//!
//! Uses the command-channel pattern: REST handlers send [`EngineCmd`] messages
//! through an mpsc channel to the main `select!` loop, which executes them
//! against the engine and replies via oneshot.
//!
//! `EngineHandle` is `Clone + Send + Sync`, so it works as Axum `State`
//! without requiring `Rc<RefCell<>>` or `Arc<Mutex<>>`.

pub mod editor_assets;
pub mod engine_round;
mod error;
pub mod file_ops;
pub mod filter;
pub mod handlers;
pub mod http1;
pub mod library;
pub mod live;
pub mod rows;
pub mod sedona_state;
#[cfg(feature = "simulator-hal")]
pub mod sim;
pub mod sox_api;
pub mod tags;
pub mod trio;
mod types;
pub mod ws;
pub mod ws_sessions;
pub mod zinc_format;
pub mod zinc_grid;

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::extract::{DefaultBodyLimit, Json, Request, State};
use axum::http::{HeaderName, Method, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use tokio::sync::{mpsc, oneshot};
use tower_http::cors::CorsLayer;

use crate::auth::AuthState;
use crate::history::HistoryPoint;
use sandstar_ipc::types::{ChannelInfo, PollInfo, StatusInfo};

// ── Engine command channel ───────────────────────────────────

/// Commands sent from REST handlers to the engine main loop.
pub enum EngineCmd {
    Status {
        reply: oneshot::Sender<StatusInfo>,
    },
    ListChannels {
        reply: oneshot::Sender<Vec<ChannelInfo>>,
    },
    ListPolls {
        reply: oneshot::Sender<Vec<PollInfo>>,
    },
    ListTables {
        reply: oneshot::Sender<Vec<String>>,
    },
    ReadChannel {
        channel: u32,
        reply: oneshot::Sender<Result<ChannelValue, String>>,
    },
    WriteChannel {
        channel: u32,
        value: Option<f64>,
        level: u8,
        who: String,
        duration: f64,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Release `level` of `channel` if `who` holds it with a value;
    /// `Ok(false)` when it does not. One step, so a level someone else
    /// wrote in between is not cleared (R-81).
    ReleaseLevelIfWriter {
        channel: u32,
        level: u8,
        who: String,
        reply: oneshot::Sender<Result<bool, String>>,
    },
    GetWriteLevels {
        channel: u32,
        reply: oneshot::Sender<Result<Vec<sandstar_ipc::types::WriteLevelInfo>, String>>,
    },
    PollNow {
        reply: oneshot::Sender<Result<String, String>>,
    },
    ReloadConfig {
        reply: oneshot::Sender<Result<String, String>>,
    },
    /// Server boot time + current time (for /api/about).
    AboutInfo {
        reply: oneshot::Sender<(u64, u64)>, // (boot_epoch_secs, current_epoch_secs)
    },
    /// Create or extend a watch subscription.
    WatchSub {
        watch_id: Option<String>,
        display_name: Option<String>,
        channels: Vec<u32>,
        reply: oneshot::Sender<Result<WatchResponse, String>>,
    },
    /// Unsubscribe channels or close a watch.
    WatchUnsub {
        watch_id: String,
        close: bool,
        channels: Vec<u32>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    /// Poll for changed values since last poll.
    WatchPoll {
        watch_id: String,
        refresh: bool,
        reply: oneshot::Sender<Result<WatchResponse, String>>,
    },
    /// Query channel history from the in-memory ring buffer.
    GetHistory {
        channel: u32,
        since_unix: u64,
        limit: usize,
        reply: oneshot::Sender<Vec<HistoryPoint>>,
    },
    /// Get engine diagnostics (poll timing, channel health, I2C backoff).
    Diagnostics {
        reply: oneshot::Sender<sandstar_ipc::types::DiagnosticsInfo>,
    },
    Shutdown,
}

/// A single channel value reading (returned by ReadChannel).
#[derive(Debug, Clone, serde::Serialize)]
pub struct ChannelValue {
    pub channel: u32,
    pub status: String,
    pub raw: f64,
    pub cur: f64,
}

/// Watch subscription response (returned by WatchSub / WatchPoll).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WatchResponse {
    pub watch_id: String,
    pub lease: u32,
    pub rows: Vec<ChannelValue>,
}

/// How long a caller waits for the engine to accept and answer a command.
///
/// The main loop takes commands only between polls (`main.rs`, the
/// `cmd_rx.recv()` branch is guarded by `engine.is_some()`), so a hung poll
/// would otherwise block every caller forever (R-28). 10 s is 10x the default
/// poll interval and 2x the shutdown wait for an in-flight poll.
pub const ENGINE_REPLY_TIMEOUT: Duration = Duration::from_secs(10);

/// Error text for an engine command that timed out. REST maps errors that
/// start with this text to 503 (`rest/error.rs`).
pub const ENGINE_TIMEOUT_ERR: &str = "engine timeout";

/// Whether an `EngineHandle` error is a timeout (the engine is busy or hung,
/// as opposed to a rejected command or a stopped engine). Callers use this to
/// stop sending further commands for the current round.
pub fn is_engine_timeout(err: &str) -> bool {
    err.starts_with(ENGINE_TIMEOUT_ERR)
}

/// Minimum gap between two timeout warnings; the rest are logged at debug.
const TIMEOUT_WARN_INTERVAL_SECS: u64 = 60;

/// Monotonic origin for the warn limiter (the device may boot with a wrong
/// wall clock that later steps backwards).
static TIMEOUT_CLOCK_ORIGIN: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

/// Seconds since `TIMEOUT_CLOCK_ORIGIN` at the last timeout warning, plus one
/// (0 = never warned).
static LAST_TIMEOUT_WARN: AtomicU64 = AtomicU64::new(0);

/// Whether a command changes engine state. A timed-out command stays queued
/// and may still run later, so callers of a changing command are told so.
#[derive(Clone, Copy)]
enum Effect {
    Read,
    /// The noun used in the error text ("write", "command").
    Changes(&'static str),
}

fn timeout_error(effect: Effect) -> String {
    match effect {
        Effect::Read => ENGINE_TIMEOUT_ERR.to_string(),
        Effect::Changes(noun) => format!("{ENGINE_TIMEOUT_ERR}; {noun} may still be applied"),
    }
}

fn report_timeout(cmd: &'static str, timeout: Duration) {
    let origin = *TIMEOUT_CLOCK_ORIGIN.get_or_init(std::time::Instant::now);
    // +1 so that the first warning is not mistaken for "never warned".
    let now = origin.elapsed().as_secs().saturating_add(1);
    let last = LAST_TIMEOUT_WARN.load(Ordering::Relaxed);
    if (last == 0 || now.saturating_sub(last) >= TIMEOUT_WARN_INTERVAL_SECS)
        && LAST_TIMEOUT_WARN
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        tracing::warn!(
            cmd,
            timeout_ms = timeout.as_millis() as u64,
            "engine did not answer in time (R-28); further timeouts within 60 s logged at debug"
        );
    } else {
        tracing::debug!(cmd, "engine did not answer in time");
    }
}

/// Cloneable, Send+Sync handle to the engine command channel.
///
/// Passed to Axum as `State<EngineHandle>`. Each method sends a command and
/// awaits the oneshot reply, bounded by [`ENGINE_REPLY_TIMEOUT`].
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::Sender<EngineCmd>,
    reply_timeout: Duration,
}

impl EngineHandle {
    pub fn new(tx: mpsc::Sender<EngineCmd>) -> Self {
        Self {
            tx,
            reply_timeout: ENGINE_REPLY_TIMEOUT,
        }
    }

    /// Send a command and wait for its reply. Both the send (the channel may
    /// be full) and the reply are covered by `reply_timeout`.
    async fn request<T>(
        &self,
        cmd: &'static str,
        effect: Effect,
        make: impl FnOnce(oneshot::Sender<T>) -> EngineCmd,
    ) -> Result<T, String> {
        let (reply, rx) = oneshot::channel();
        let exchange = async {
            self.tx
                .send(make(reply))
                .await
                .map_err(|_| "engine stopped".to_string())?;
            rx.await.map_err(|_| "engine dropped reply".to_string())
        };
        match tokio::time::timeout(self.reply_timeout, exchange).await {
            Ok(result) => result,
            Err(_) => {
                report_timeout(cmd, self.reply_timeout);
                Err(timeout_error(effect))
            }
        }
    }

    pub async fn status(&self) -> Result<StatusInfo, String> {
        self.request("status", Effect::Read, |reply| EngineCmd::Status { reply })
            .await
    }

    /// Like [`status`](Self::status), but waits at most `limit` (never longer
    /// than the handle's own timeout). Used by `/health`, whose callers
    /// (systemd, deploy checks) expect a quick answer.
    pub async fn status_within(&self, limit: Duration) -> Result<StatusInfo, String> {
        let bounded = Self {
            tx: self.tx.clone(),
            reply_timeout: limit.min(self.reply_timeout),
        };
        bounded.status().await
    }

    pub async fn list_channels(&self) -> Result<Vec<ChannelInfo>, String> {
        self.request("list_channels", Effect::Read, |reply| {
            EngineCmd::ListChannels { reply }
        })
        .await
    }

    pub async fn list_polls(&self) -> Result<Vec<PollInfo>, String> {
        self.request("list_polls", Effect::Read, |reply| EngineCmd::ListPolls {
            reply,
        })
        .await
    }

    pub async fn list_tables(&self) -> Result<Vec<String>, String> {
        self.request("list_tables", Effect::Read, |reply| EngineCmd::ListTables {
            reply,
        })
        .await
    }

    pub async fn read_channel(&self, channel: u32) -> Result<ChannelValue, String> {
        self.request("read_channel", Effect::Read, |reply| {
            EngineCmd::ReadChannel { channel, reply }
        })
        .await?
    }

    pub async fn write_channel(
        &self,
        channel: u32,
        value: Option<f64>,
        level: u8,
        who: String,
        duration: f64,
    ) -> Result<(), String> {
        self.request("write_channel", Effect::Changes("write"), |reply| {
            EngineCmd::WriteChannel {
                channel,
                value,
                level,
                who,
                duration,
                reply,
            }
        })
        .await?
    }

    pub async fn release_level_if_writer(
        &self,
        channel: u32,
        level: u8,
        who: String,
    ) -> Result<bool, String> {
        self.request("release_level", Effect::Changes("write"), |reply| {
            EngineCmd::ReleaseLevelIfWriter {
                channel,
                level,
                who,
                reply,
            }
        })
        .await?
    }

    pub async fn get_write_levels(
        &self,
        channel: u32,
    ) -> Result<Vec<sandstar_ipc::types::WriteLevelInfo>, String> {
        self.request("get_write_levels", Effect::Read, |reply| {
            EngineCmd::GetWriteLevels { channel, reply }
        })
        .await?
    }

    pub async fn poll_now(&self) -> Result<String, String> {
        self.request("poll_now", Effect::Changes("command"), |reply| {
            EngineCmd::PollNow { reply }
        })
        .await?
    }

    pub async fn reload_config(&self) -> Result<String, String> {
        self.request("reload_config", Effect::Changes("command"), |reply| {
            EngineCmd::ReloadConfig { reply }
        })
        .await?
    }

    pub async fn about_info(&self) -> Result<(u64, u64), String> {
        self.request("about_info", Effect::Read, |reply| EngineCmd::AboutInfo {
            reply,
        })
        .await
    }

    pub async fn watch_sub(
        &self,
        watch_id: Option<String>,
        display_name: Option<String>,
        channels: Vec<u32>,
    ) -> Result<WatchResponse, String> {
        self.request("watch_sub", Effect::Changes("command"), |reply| {
            EngineCmd::WatchSub {
                watch_id,
                display_name,
                channels,
                reply,
            }
        })
        .await?
    }

    pub async fn watch_unsub(
        &self,
        watch_id: String,
        close: bool,
        channels: Vec<u32>,
    ) -> Result<(), String> {
        self.request("watch_unsub", Effect::Changes("command"), |reply| {
            EngineCmd::WatchUnsub {
                watch_id,
                close,
                channels,
                reply,
            }
        })
        .await?
    }

    pub async fn watch_poll(
        &self,
        watch_id: String,
        refresh: bool,
    ) -> Result<WatchResponse, String> {
        self.request("watch_poll", Effect::Changes("poll"), |reply| {
            EngineCmd::WatchPoll {
                watch_id,
                refresh,
                reply,
            }
        })
        .await?
    }

    pub async fn diagnostics(&self) -> Result<sandstar_ipc::types::DiagnosticsInfo, String> {
        self.request("diagnostics", Effect::Read, |reply| {
            EngineCmd::Diagnostics { reply }
        })
        .await
    }

    pub async fn get_history(
        &self,
        channel: u32,
        since_unix: u64,
        limit: usize,
    ) -> Result<Vec<HistoryPoint>, String> {
        self.request("get_history", Effect::Read, |reply| EngineCmd::GetHistory {
            channel,
            since_unix,
            limit,
            reply,
        })
        .await
    }
}

#[cfg(test)]
mod engine_handle_timeout_tests {
    use super::*;

    fn handle(capacity: usize) -> (EngineHandle, mpsc::Receiver<EngineCmd>) {
        let (tx, rx) = mpsc::channel(capacity);
        (EngineHandle::new(tx), rx)
    }

    #[tokio::test(start_paused = true)]
    async fn silent_engine_times_out() {
        let (h, mut rx) = handle(4);
        // Keep the command (and its reply sender) alive without answering.
        let keep = tokio::spawn(async move {
            let cmd = rx.recv().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(cmd);
        });
        let err = h.status().await.unwrap_err();
        assert_eq!(err, ENGINE_TIMEOUT_ERR);
        keep.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn full_channel_send_times_out() {
        let (h, _rx) = handle(1);
        let (reply, _keep) = oneshot::channel();
        h.tx.send(EngineCmd::Status { reply }).await.unwrap();
        // Channel is full and nobody receives: the send itself must time out.
        let err = h.list_tables().await.unwrap_err();
        assert_eq!(err, ENGINE_TIMEOUT_ERR);
    }

    #[tokio::test(start_paused = true)]
    async fn write_timeout_says_it_may_still_apply() {
        let (h, mut rx) = handle(4);
        let keep = tokio::spawn(async move {
            let cmd = rx.recv().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(cmd);
        });
        let err = h
            .write_channel(1, Some(1.0), 8, "test".into(), 0.0)
            .await
            .unwrap_err();
        assert_eq!(err, "engine timeout; write may still be applied");
        assert!(err.starts_with(ENGINE_TIMEOUT_ERR));
        keep.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn answer_within_timeout_passes() {
        let (h, mut rx) = handle(4);
        tokio::spawn(async move {
            if let Some(EngineCmd::ListTables { reply }) = rx.recv().await {
                tokio::time::sleep(Duration::from_secs(9)).await;
                let _ = reply.send(vec!["t".to_string()]);
            }
        });
        assert_eq!(h.list_tables().await.unwrap(), vec!["t".to_string()]);
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_reply_is_not_a_timeout() {
        let (h, mut rx) = handle(4);
        tokio::spawn(async move {
            drop(rx.recv().await);
        });
        assert_eq!(h.status().await.unwrap_err(), "engine dropped reply");
    }

    #[tokio::test(start_paused = true)]
    async fn status_within_uses_the_shorter_limit() {
        let (h, mut rx) = handle(4);
        let keep = tokio::spawn(async move {
            let cmd = rx.recv().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(cmd);
        });
        let start = tokio::time::Instant::now();
        let err = h.status_within(Duration::from_secs(2)).await.unwrap_err();
        assert!(is_engine_timeout(&err));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        keep.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn status_within_never_exceeds_the_handle_timeout() {
        let (h, mut rx) = handle(4);
        let keep = tokio::spawn(async move {
            let cmd = rx.recv().await;
            tokio::time::sleep(Duration::from_secs(3600)).await;
            drop(cmd);
        });
        let start = tokio::time::Instant::now();
        let _ = h.status_within(Duration::from_secs(60)).await.unwrap_err();
        assert_eq!(start.elapsed(), ENGINE_REPLY_TIMEOUT);
        keep.abort();
    }

    #[test]
    fn is_engine_timeout_matches_only_the_timeout_prefix() {
        assert!(is_engine_timeout(ENGINE_TIMEOUT_ERR));
        assert!(is_engine_timeout(&timeout_error(Effect::Changes("write"))));
        assert!(!is_engine_timeout("engine stopped"));
        assert!(!is_engine_timeout("engine dropped reply"));
        assert!(!is_engine_timeout("channel 5 not found"));
        assert!(!is_engine_timeout(""));
    }

    #[tokio::test]
    async fn stopped_engine_is_not_a_timeout() {
        let (h, rx) = handle(4);
        drop(rx);
        assert_eq!(h.status().await.unwrap_err(), "engine stopped");
    }
}

// ── Router construction ──────────────────────────────────────

/// Middleware that increments the REST request counter on every request.
async fn count_requests(request: Request, next: middleware::Next) -> Response {
    crate::metrics::metrics()
        .rest_requests
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    next.run(request).await
}

/// Middleware that checks auth on protected (mutating) routes.
///
/// Supports three auth methods (checked in order):
/// 1. **No auth configured** -- pass through (current behavior)
/// 2. **Bearer token** -- `Authorization: Bearer <token>` (legacy or session token)
/// 3. **SCRAM initiation** -- returns 401 with instructions (client should use /api/auth)
pub(crate) async fn check_auth(
    axum::extract::State(auth_state): axum::extract::State<AuthState>,
    request: Request,
    next: middleware::Next,
) -> Result<Response, StatusCode> {
    if !auth_state.store.is_auth_required() {
        return Ok(next.run(request).await);
    }

    let auth_header = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    // Check Bearer token (legacy bearer or session token from SCRAM)
    if let Some(bearer) = auth_header.strip_prefix("Bearer ") {
        if auth_state.check_token(bearer) {
            return Ok(next.run(request).await);
        }
    }

    Err(StatusCode::UNAUTHORIZED)
}

/// Name of the session cookie set after a successful SCRAM login (S-32).
pub const SESSION_COOKIE: &str = "sandstar_session";

/// Every `sandstar_session` value in the `Cookie` header(s).
///
/// All values are returned, not only the first: a stale or planted cookie
/// with the same name must not hide a valid one.
fn session_cookies(headers: &axum::http::HeaderMap) -> impl Iterator<Item = &str> {
    headers
        .get_all(axum::http::header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| {
            let (k, v) = kv.trim().split_once('=')?;
            (k == SESSION_COOKIE).then_some(v)
        })
}

/// Whether the request's `Origin` may open a WebSocket.
///
/// No `Origin` header means a non-browser client: allowed (it still needs
/// a credential). A browser origin must match the `Host` header or the
/// configured allowlist; this blocks cross-site WebSocket hijacking.
pub(crate) fn origin_allowed(headers: &axum::http::HeaderMap, auth_state: &AuthState) -> bool {
    let Some(origin) = headers.get(axum::http::header::ORIGIN) else {
        return true;
    };
    let Ok(origin) = origin.to_str() else {
        return false;
    };
    if auth_state.store.is_origin_allowed(origin) {
        return true;
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|h| h.to_str().ok());
    let origin_host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"));
    match (origin_host, host) {
        (Some(o), Some(h)) => o.trim_end_matches('/').eq_ignore_ascii_case(h),
        _ => false,
    }
}

/// Whether the request carries a valid bearer header or session cookie.
pub(crate) fn has_valid_credential(
    headers: &axum::http::HeaderMap,
    auth_state: &AuthState,
) -> bool {
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if bearer.is_some_and(|t| auth_state.check_token(t)) {
        return true;
    }
    session_cookies(headers).any(|t| auth_state.check_token(t))
}

/// Gate for the editor endpoints (`/live`, `/live/sedonaState`,
/// `/api/rows`), run before the WebSocket upgrade (R-52, S-32). It also
/// gates the SOX tree reads and `GET /file/*` (R-55, S-33).
///
/// Browsers cannot send an `Authorization` header on an upgrade, so a
/// session cookie from `POST /api/auth` is accepted too. With auth on, a
/// foreign `Origin` gets 403 and a missing or bad credential gets 401.
/// With no auth configured every request passes (field default).
pub(crate) async fn check_upgrade_auth(
    axum::extract::State(auth_state): axum::extract::State<AuthState>,
    request: Request,
    next: middleware::Next,
) -> Result<Response, StatusCode> {
    if !auth_state.store.is_auth_required() {
        return Ok(next.run(request).await);
    }
    if !origin_allowed(request.headers(), &auth_state) {
        return Err(StatusCode::FORBIDDEN);
    }
    if has_valid_credential(request.headers(), &auth_state) {
        return Ok(next.run(request).await);
    }
    Err(StatusCode::UNAUTHORIZED)
}

/// Gate for browser writes that cannot carry a bearer header: today only
/// `PUT /file/*`, used by the editor to upload kits (R-56, S-37).
///
/// - auth not configured: every request passes (field default);
/// - valid bearer header: passes, `Origin` is not checked (same as
///   [`check_auth`]);
/// - valid session cookie: passes only with an `Origin` header that matches
///   the `Host` or the allowlist. A missing or foreign `Origin` gets 403.
///   Browsers always send `Origin` on `PUT`, so a cookie write without one
///   is not the editor. This backs up the cookie's `SameSite=Strict`
///   against cross-site request forgery;
/// - otherwise 401.
pub(crate) async fn check_write_auth(
    axum::extract::State(auth_state): axum::extract::State<AuthState>,
    request: Request,
    next: middleware::Next,
) -> Result<Response, StatusCode> {
    if !auth_state.store.is_auth_required() {
        return Ok(next.run(request).await);
    }
    let headers = request.headers();
    let bearer = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if bearer.is_some_and(|t| auth_state.check_token(t)) {
        return Ok(next.run(request).await);
    }
    if session_cookies(headers).any(|t| auth_state.check_token(t)) {
        // `origin_allowed` lets a request without `Origin` through (it is
        // built for WebSocket clients); a cookie write must have one, so
        // this check stays here and must not be dropped.
        let has_origin = headers.contains_key(axum::http::header::ORIGIN);
        if has_origin && origin_allowed(headers, &auth_state) {
            return Ok(next.run(request).await);
        }
        return Err(StatusCode::FORBIDDEN);
    }
    Err(StatusCode::UNAUTHORIZED)
}

/// Wrap every route already in `router` with [`check_write_auth`].
pub fn require_write_auth(router: Router, auth_state: AuthState) -> Router {
    router.route_layer(middleware::from_fn_with_state(auth_state, check_write_auth))
}

/// Wrap every route already in `router` with [`check_upgrade_auth`].
pub fn require_upgrade_auth(router: Router, auth_state: AuthState) -> Router {
    router.route_layer(middleware::from_fn_with_state(
        auth_state,
        check_upgrade_auth,
    ))
}

/// Wrap every route already in `router` with [`check_auth`].
///
/// `route_layer` only covers routes added before it, so build the router
/// first and wrap it last. With no auth configured, `check_auth` lets every
/// request through, so behavior is unchanged until auth is turned on (R-2).
pub fn require_auth(router: Router, auth_state: AuthState) -> Router {
    router.route_layer(middleware::from_fn_with_state(auth_state, check_auth))
}

// ── SCRAM Auth Endpoint ─────────────────────────────────────

/// JSON request/response types for the /api/auth SCRAM endpoint.
#[derive(serde::Deserialize)]
#[serde(tag = "action", rename_all = "camelCase")]
enum AuthRequest {
    /// Step 1: Client sends hello with username.
    Hello { username: String },
    /// Step 2: Client sends client-first-message (SCRAM).
    #[serde(rename_all = "camelCase")]
    ScramFirst {
        data: String, // base64(client-first-message)
    },
    /// Step 3: Client sends client-final-message.
    #[serde(rename_all = "camelCase")]
    ScramFinal {
        handshake_token: String,
        data: String, // base64(client-final-message)
    },
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthChallengeResponse {
    handshake_token: String,
    hash: &'static str,
    salt: String, // base64
    iterations: u32,
    data: String, // base64(server-first-message)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct AuthTokenResponse {
    auth_token: String,
    data: String, // base64(server-final/server-signature)
}

#[derive(serde::Serialize)]
struct AuthErrorResponse {
    error: String,
}

/// POST /api/auth -- SCRAM-SHA-256 authentication endpoint.
///
/// This endpoint handles the multi-step SCRAM handshake via JSON POST.
async fn auth_endpoint(
    State(auth_state): State<AuthState>,
    Json(req): Json<AuthRequest>,
) -> Response {
    match req {
        AuthRequest::Hello { username } => handle_auth_hello(&auth_state, &username),
        AuthRequest::ScramFirst { data } => handle_scram_first(&auth_state, &data),
        AuthRequest::ScramFinal {
            handshake_token,
            data,
        } => handle_scram_final(&auth_state, &handshake_token, &data),
    }
}

fn handle_auth_hello(auth_state: &AuthState, username: &str) -> Response {
    // Look up the user's salt and iterations (for the client to derive keys)
    match auth_state.store.get_credential(username) {
        Some(cred) => {
            let salt_b64 =
                base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &cred.salt);
            (
                StatusCode::OK,
                Json(serde_json::json!({
                    "hash": "SHA-256",
                    "salt": salt_b64,
                    "iterations": cred.iterations,
                })),
            )
                .into_response()
        }
        None => (
            StatusCode::UNAUTHORIZED,
            Json(AuthErrorResponse {
                error: "unknown user".to_string(),
            }),
        )
            .into_response(),
    }
}

fn handle_scram_first(auth_state: &AuthState, data_b64: &str) -> Response {
    let client_first =
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data_b64) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(AuthErrorResponse {
                            error: "invalid UTF-8 in client-first".to_string(),
                        }),
                    )
                        .into_response()
                }
            },
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(AuthErrorResponse {
                        error: "invalid base64".to_string(),
                    }),
                )
                    .into_response()
            }
        };

    match auth_state.begin_scram(&client_first) {
        Ok((hs_token, server_first)) => {
            // Parse server-first to extract salt and iterations for the response
            let mut salt_b64 = String::new();
            let mut iterations = 0u32;
            for part in server_first.split(',') {
                if let Some(s) = part.strip_prefix("s=") {
                    salt_b64 = s.to_string();
                } else if let Some(i) = part.strip_prefix("i=") {
                    iterations = i.parse().unwrap_or(0);
                }
            }
            let server_first_b64 = base64::Engine::encode(
                &base64::engine::general_purpose::STANDARD,
                server_first.as_bytes(),
            );
            (
                StatusCode::UNAUTHORIZED,
                Json(AuthChallengeResponse {
                    handshake_token: hs_token,
                    hash: "SHA-256",
                    salt: salt_b64,
                    iterations,
                    data: server_first_b64,
                }),
            )
                .into_response()
        }
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(AuthErrorResponse { error: e }),
        )
            .into_response(),
    }
}

fn handle_scram_final(auth_state: &AuthState, handshake_token: &str, data_b64: &str) -> Response {
    let client_final =
        match base64::Engine::decode(&base64::engine::general_purpose::STANDARD, data_b64) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(s) => s,
                Err(_) => {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(AuthErrorResponse {
                            error: "invalid UTF-8 in client-final".to_string(),
                        }),
                    )
                        .into_response()
                }
            },
            Err(_) => {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(AuthErrorResponse {
                        error: "invalid base64".to_string(),
                    }),
                )
                    .into_response()
            }
        };

    match auth_state.complete_scram(handshake_token, &client_final) {
        Ok((session_token, server_sig)) => {
            // Browsers cannot send a header on a WebSocket upgrade; the
            // cookie carries the session to /live and /api/rows (S-32).
            // No `Secure` flag: the device serves plain HTTP (R-14).
            let cookie =
                format!("{SESSION_COOKIE}={session_token}; HttpOnly; SameSite=Strict; Path=/");
            let mut resp = (
                StatusCode::OK,
                Json(AuthTokenResponse {
                    auth_token: session_token,
                    data: server_sig,
                }),
            )
                .into_response();
            if let Ok(v) = axum::http::HeaderValue::from_str(&cookie) {
                resp.headers_mut().insert(axum::http::header::SET_COOKIE, v);
            }
            resp
        }
        Err(e) => (
            StatusCode::UNAUTHORIZED,
            Json(AuthErrorResponse { error: e }),
        )
            .into_response(),
    }
}

// ── Rate limiting ────────────────────────────────────────────

/// Simple sliding-window rate limiter using atomics.
///
/// Tracks request count within a 1-second window. When the window
/// expires, the counter resets. This is a global (not per-IP) limiter,
/// suitable for an embedded device with a single API.
pub struct RateLimiter {
    /// Number of requests seen in the current window.
    count: AtomicU64,
    /// Start of the current window (epoch milliseconds).
    window_start: AtomicI64,
    /// Maximum requests allowed per 1-second window.
    max_per_second: u64,
}

impl RateLimiter {
    /// Create a new rate limiter with the given requests-per-second cap.
    pub fn new(max_per_second: u64) -> Self {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        Self {
            count: AtomicU64::new(0),
            window_start: AtomicI64::new(now),
            max_per_second,
        }
    }

    /// Check whether a request should be allowed.
    ///
    /// Returns `true` if the request is within the rate limit.
    /// If the 1-second window has elapsed, resets the counter.
    ///
    /// Note: There is a small race window when resetting the counter,
    /// but on an embedded device with modest concurrency this is
    /// acceptable. The worst case is allowing a few extra requests
    /// at the window boundary.
    pub fn check(&self) -> bool {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let window = self.window_start.load(Ordering::Relaxed);
        if now - window >= 1000 {
            // New window — reset counter. Small race is OK (see doc comment).
            self.window_start.store(now, Ordering::Relaxed);
            self.count.store(1, Ordering::Relaxed);
            true
        } else {
            let prev = self.count.fetch_add(1, Ordering::Relaxed);
            prev < self.max_per_second
        }
    }
}

/// Axum middleware that enforces the rate limit.
///
/// Returns 429 Too Many Requests when the limit is exceeded.
async fn rate_limit_middleware(
    State(limiter): State<Arc<RateLimiter>>,
    request: Request,
    next: middleware::Next,
) -> Result<Response, StatusCode> {
    if !limiter.check() {
        return Err(StatusCode::TOO_MANY_REQUESTS);
    }
    Ok(next.run(request).await)
}

/// Embedded web dashboard served at GET /.
const DASHBOARD_HTML: &str = include_str!("dashboard.html");

async fn dashboard() -> Response {
    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "text/html; charset=utf-8")],
        DASHBOARD_HTML,
    )
        .into_response()
}

// `/editor` is served by `editor_assets::router()` — see Phase 14.0G-7.

/// Build the Axum router for the Haystack REST API.
///
/// `rate_limit` is the maximum requests per second (0 = unlimited).
/// Accepts `AuthState` for SCRAM + bearer auth, or pass `AuthState::new(AuthStore::new())` for no auth.
///
/// **Backward compat**: `router_legacy` wraps this for callers that still use `Option<String>`.
pub fn router(handle: EngineHandle, auth_token: Option<String>, rate_limit: u64) -> Router {
    use crate::auth::AuthStore;
    let auth_store = match auth_token {
        Some(ref t) => AuthStore::with_bearer_token(t.clone()),
        None => AuthStore::new(),
    };
    let auth_state = AuthState::new(auth_store);
    router_with_auth(handle, auth_state, auth_token, rate_limit, None)
}

/// Build the router with full `AuthState` (SCRAM + bearer + sessions).
///
/// If `sox_state` is provided, SOX API endpoints are mounted under `/api/sox/*`
/// and the editor page is available at `/editor`.
pub fn router_with_auth(
    handle: EngineHandle,
    auth_state: AuthState,
    auth_token: Option<String>,
    rate_limit: u64,
    sox_state: Option<sox_api::SoxApiState>,
) -> Router {
    with_global_layers(
        api_routes(handle, auth_state, auth_token, sox_state),
        rate_limit,
    )
}

/// Build the core routes, each with its auth layer, without the global
/// layers.
///
/// A caller that merges more routers (`main.rs`: tags, alerts, roxWarp,
/// simulator) merges them into this router and calls [`with_global_layers`]
/// last. A router merged after that call gets no rate limit, body limit or
/// CORS (R-53, S-35).
pub fn api_routes(
    handle: EngineHandle,
    auth_state: AuthState,
    auth_token: Option<String>,
    sox_state: Option<sox_api::SoxApiState>,
) -> Router {
    // Public read-only routes (no auth required)
    let public = Router::new()
        .route("/", get(dashboard))
        .route("/api/about", get(handlers::about))
        .route("/api/ops", get(handlers::ops))
        .route("/api/formats", get(handlers::formats))
        .route("/api/read", get(handlers::read))
        .route("/api/status", get(handlers::status))
        .route("/health", get(handlers::health))
        .route("/api/metrics", get(handlers::metrics_endpoint))
        .route("/metrics", get(handlers::prometheus_metrics))
        .route("/api/diagnostics", get(handlers::diagnostics))
        .route("/api/channels", get(handlers::channels))
        .route("/api/polls", get(handlers::polls))
        .route("/api/tables", get(handlers::tables))
        .route("/api/pointWrite", get(handlers::point_write_read))
        .route("/api/history/{channel}", get(handlers::history))
        .with_state(handle.clone());

    // SCRAM auth endpoint (public — handles its own auth flow)
    let auth_route = Router::new()
        .route("/api/auth", post(auth_endpoint))
        .with_state(auth_state.clone());

    // Protected mutating routes (auth required if token/SCRAM is configured)
    let protected = Router::new()
        .route("/api/pointWrite", post(handlers::point_write))
        .route("/api/pollNow", post(handlers::poll_now))
        .route("/api/reload", post(handlers::reload))
        .route("/api/watchSub", post(handlers::watch_sub))
        .route("/api/watchUnsub", post(handlers::watch_unsub))
        .route("/api/watchPoll", post(handlers::watch_poll))
        .route("/api/hisRead", post(handlers::his_read))
        .route("/api/nav", post(handlers::nav))
        .route("/api/invokeAction", post(handlers::invoke_action))
        .with_state(handle.clone());
    let protected = require_auth(protected, auth_state.clone());

    // Driver framework REST endpoints — backed by the async DriverHandle actor.
    // BACnet drivers (and future async drivers) are loaded from environment config
    // asynchronously in the background so they don't block router construction.
    let driver_handle = crate::drivers::actor::spawn_driver_actor(64);

    // Phase 12.0F: register a single LocalIoDriver that façades the engine's
    // channel layer. The engine's own poll loop continues to own hardware
    // I/O — this driver just exposes those channels through /api/drivers
    // consistently with BACnet / MQTT. Registration happens in a spawned
    // task so it doesn't block router construction or block on startup.
    {
        let dh = driver_handle.clone();
        let eh = handle.clone();
        tokio::spawn(async move {
            let driver = crate::drivers::local_io::LocalIoDriver::with_engine("localIo", eh);
            let any = crate::drivers::async_driver::AnyDriver::Async(Box::new(driver));
            if let Err(e) = dh.register(any).await {
                tracing::warn!(error = %e, "failed to register LocalIoDriver");
            } else if let Err(e) = dh.open_driver("localIo").await {
                tracing::warn!(error = %e, "failed to open LocalIoDriver");
            }
        });
    }

    // WebSocket route (handles its own auth via query param, message, or SCRAM).
    // Threaded with the driver_handle so each WS session can subscribe to
    // the CovEvent broadcast for sub-second value push (Phase 12.0D.WS).
    let ws_route = Router::new()
        .route("/api/ws", get(ws::ws_upgrade))
        .with_state(ws::WsState {
            engine: handle.clone(),
            auth_token,
            auth_state: Some(auth_state.clone()),
            driver_handle: Some(driver_handle.clone()),
            // One shared task closes the watches of finished connections.
            cleanup: ws::WatchCleanup::spawn(handle.clone()),
        });

    {
        let driver_handle_clone = driver_handle.clone();
        let engine_handle_clone = handle.clone();
        tokio::spawn(async move {
            crate::drivers::loader::load_drivers::<crate::drivers::bacnet::BacnetLoader>(
                &driver_handle_clone,
                &engine_handle_clone,
            )
            .await;
        });
    }
    {
        let driver_handle_clone = driver_handle.clone();
        let engine_handle_clone = handle.clone();
        tokio::spawn(async move {
            crate::drivers::loader::load_drivers::<crate::drivers::mqtt::MqttLoader>(
                &driver_handle_clone,
                &engine_handle_clone,
            )
            .await;
        });
    }
    let driver_routes = crate::drivers::driver_router(driver_handle, auth_state.clone());

    // Global middleware is applied by `with_global_layers`, not here.
    let mut app = public
        .merge(protected)
        .merge(ws_route)
        .merge(auth_route)
        .merge(driver_routes);

    // SOX API endpoints (component tree REST interface for DDC visual editor).
    // RoWS WebSocket endpoint (real-time component tree operations + COV push).
    if let Some(sox) = sox_state {
        let rows_route = Router::new()
            .route("/api/rows", get(rows::rows_ws_handler))
            .with_state(rows::RowsState {
                tree: sox.tree.clone(),
                manifest_db: sox.manifest_db.clone(),
                dyn_store: sox.dyn_store.clone(),
            });
        let rows_route = require_upgrade_auth(rows_route, auth_state.clone());
        // Phase 14.0G-2c: Fantom-dialect SOX over WebSocket for the
        // Vue web editor. Shares state with /api/rows; both endpoints
        // dispatch through crate::sox::sox_ops.
        // Phase 14.0G-3: `/live/sedonaState` bulk loader mounted on the
        // same Router so the state flows through a single `.with_state`.
        let live_route = Router::new()
            .route("/live", get(live::live_ws_handler))
            .route("/live/sedonaState", get(sedona_state::sedona_state_handler))
            .with_state(live::LiveState {
                tree: sox.tree.clone(),
                manifest_db: sox.manifest_db.clone(),
                dyn_store: sox.dyn_store.clone(),
            });
        let live_route = require_upgrade_auth(live_route, auth_state.clone());
        // Make the DynSlotStore available as an Extension so that the
        // Haystack filter evaluator in /api/read can check dynamic tags.
        if let Some(ref ds) = sox.dyn_store {
            app = app.layer(axum::Extension(ds.clone()));
        }
        // Phase 14.0G-4: file transfer (GET/PUT /file/*path).
        let file_route = file_ops::router(
            live::LiveState {
                tree: sox.tree.clone(),
                manifest_db: sox.manifest_db.clone(),
                dyn_store: sox.dyn_store.clone(),
            },
            auth_state.clone(),
        );
        // Phase 14.0G-5: editor `/library/` + `/tags` compatibility stubs.
        // Left outside the gates on purpose: read-only stubs that return
        // `[]` or library names, no device data (S-33).
        let library_route = library::router(live::LiveState {
            tree: sox.tree.clone(),
            manifest_db: sox.manifest_db.clone(),
            dyn_store: sox.dyn_store.clone(),
        });
        app = app
            // Tree reads carry the same data as `/live/sedonaState`, so they
            // sit behind the same gate (R-55, S-33).
            .merge(require_upgrade_auth(
                sox_api::public_router(sox.clone()),
                auth_state.clone(),
            ))
            .merge(require_auth(
                sox_api::protected_router(sox),
                auth_state.clone(),
            ))
            // `/live`, `/live/sedonaState` and `/api/rows` sit behind
            // `check_upgrade_auth` (bearer header or session cookie, plus an
            // Origin check; S-32). `/library/` and `/tags` are read-only.
            .merge(rows_route)
            .merge(live_route)
            .merge(file_route)
            .merge(library_route);
    }
    // Phase 14.0G-7 skeleton: `/editor` is served by `editor_assets::router()`.
    // Returns the placeholder HTML when `SANDSTAR_WEB_DIR` is unset, or
    // mounts the built Vue SPA from that directory when set.
    app.merge(editor_assets::router())
}

/// Apply the global HTTP layers to every route merged so far: request
/// counter, rate limit (`rate_limit` requests per second, 0 = unlimited),
/// 1 MiB body limit and CORS.
///
/// Call this once, after the last `.merge`; routes merged later are not
/// wrapped (R-53).
pub fn with_global_layers(app: Router, rate_limit: u64) -> Router {
    // CORS policy: allow any origin (embedded device accessed by various IPs)
    // but restrict methods and headers to only what we actually use.
    // This is safer than CorsLayer::permissive() which allows arbitrary
    // headers and methods.
    let cors = CorsLayer::new()
        .allow_origin(tower_http::cors::Any)
        .allow_methods([
            Method::GET,
            Method::POST,
            Method::PUT,
            Method::DELETE,
            Method::OPTIONS,
        ])
        .allow_headers([
            HeaderName::from_static("content-type"),
            HeaderName::from_static("authorization"),
            HeaderName::from_static("accept"),
        ])
        .max_age(Duration::from_secs(3600));

    // Layer order (axum applies bottom-up): CORS → body limit → rate limit → count.
    let mut app = app.layer(middleware::from_fn(count_requests));

    // Apply rate limiting only when configured (rate_limit > 0).
    if rate_limit > 0 {
        let limiter = Arc::new(RateLimiter::new(rate_limit));
        app = app.layer(middleware::from_fn_with_state(
            limiter,
            rate_limit_middleware,
        ));
    }

    app.layer(DefaultBodyLimit::max(1_048_576)).layer(cors)
}

// ── roxWarp cluster routes ──────────────────────────────────

/// Fallback router when clustering is disabled — always returns a status response.
pub fn cluster_disabled_router() -> Router {
    Router::new().route("/api/cluster/status", get(cluster_disabled_handler))
}

async fn cluster_disabled_handler() -> impl IntoResponse {
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "enabled": false,
            "message": "Clustering not enabled. Start with --cluster flag to enable roxWarp.",
            "requirements": {
                "flag": "--cluster",
                "configFile": "--cluster-config <path> (optional)",
                "nodeId": "--node-id <id> (optional, auto-generated from hostname)",
                "peers": "Configure peer addresses in the cluster config JSON file"
            }
        })),
    )
}

/// Build the Axum router for roxWarp cluster endpoints:
/// - `GET /roxwarp` — WebSocket upgrade for peer gossip
/// - `GET /api/cluster/status` — cluster overview (JSON)
/// - `POST /api/cluster/query` — distributed Haystack filter query
pub fn roxwarp_router(state: crate::roxwarp::RoxWarpState, auth_state: AuthState) -> Router {
    use crate::roxwarp::handler;

    // Peer WebSocket on the REST port: outside the auth layer (R-2) and with
    // no TLS, so it is mounted only in plain mode (`--cluster-insecure`, no
    // mTLS paths). With mTLS, or with the cluster network off, peers cannot
    // bypass the cluster port through here (R-54, S-36).
    let ws_route = if crate::roxwarp::transport::plain_ws_allowed(&state.config) {
        Router::new()
            .route("/roxwarp", get(handler::roxwarp_upgrade))
            .with_state(state.clone())
    } else {
        Router::new()
    };

    let status_route = Router::new()
        .route("/api/cluster/status", get(cluster_status_handler))
        .with_state(state.clone());
    let query_route = require_auth(
        Router::new()
            .route("/api/cluster/query", post(cluster_query_handler))
            .with_state(state),
        auth_state,
    );

    ws_route.merge(status_route).merge(query_route)
}

/// GET /api/cluster/status — return cluster status as JSON.
async fn cluster_status_handler(
    State(state): State<crate::roxwarp::RoxWarpState>,
) -> impl IntoResponse {
    // Build a snapshot of delta engine state
    let de = &state.delta_engine;
    let vv = de.get_version_vector().await;
    let (version, points) = de.full_state().await;

    let status = serde_json::json!({
        "nodeId": de.node_id,
        "version": version,
        "pointCount": points.len(),
        "versionVector": vv,
    });
    (StatusCode::OK, Json(status))
}

/// POST /api/cluster/query — execute a distributed Haystack filter query.
///
/// Request body: `{"filter": "point and temp", "limit": 100}`
/// Response: `{"results": [...], "nodeCount": 1, "totalResults": N}`
async fn cluster_query_handler(
    State(state): State<crate::roxwarp::RoxWarpState>,
    Json(body): Json<serde_json::Value>,
) -> impl IntoResponse {
    let filter = match body.get("filter").and_then(|v| v.as_str()) {
        Some(f) => f,
        None => {
            return (
                StatusCode::BAD_REQUEST,
                Json(serde_json::json!({"error": "missing 'filter' field"})),
            );
        }
    };
    let limit = body.get("limit").and_then(|v| v.as_u64()).map(|n| n as u32);

    // Evaluate filter against local delta engine points
    let (_, all_points) = state.delta_engine.full_state().await;
    let max = limit.unwrap_or(u32::MAX) as usize;

    let results: Vec<crate::roxwarp::QueryPoint> = all_points
        .iter()
        .filter(|p| crate::roxwarp::handler::evaluate_point_filter(filter, p))
        .take(max)
        .map(|p| crate::roxwarp::QueryPoint {
            channel: p.channel,
            value: p.value,
            unit: p.unit.clone(),
            status: p.status.clone(),
            node_id: state.delta_engine.node_id.clone(),
        })
        .collect();

    let total = results.len();
    (
        StatusCode::OK,
        Json(serde_json::json!({
            "results": results,
            "nodeCount": 1,
            "totalResults": total,
        })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rate_limiter_allows_under_limit() {
        let limiter = RateLimiter::new(10);
        // First 10 requests within the same window should be allowed
        for i in 0..10 {
            assert!(limiter.check(), "request {} should be allowed", i);
        }
    }

    #[test]
    fn rate_limiter_blocks_over_limit() {
        let limiter = RateLimiter::new(5);
        // Exhaust the limit
        for _ in 0..5 {
            assert!(limiter.check());
        }
        // 6th request should be blocked
        assert!(!limiter.check(), "request over limit should be blocked");
        assert!(
            !limiter.check(),
            "subsequent requests should also be blocked"
        );
    }

    #[test]
    fn rate_limiter_resets_after_window() {
        let limiter = RateLimiter::new(3);
        // Exhaust the limit
        for _ in 0..3 {
            assert!(limiter.check());
        }
        assert!(!limiter.check(), "over limit");

        // Simulate window expiry by rewinding the window start
        limiter.window_start.store(0, Ordering::Relaxed);

        // Should be allowed again after window reset
        assert!(limiter.check(), "should allow after window reset");
    }

    #[test]
    fn rate_limiter_single_request_allowed() {
        let limiter = RateLimiter::new(1);
        assert!(limiter.check());
        assert!(!limiter.check());
    }

    #[test]
    fn rate_limiter_high_limit() {
        let limiter = RateLimiter::new(10_000);
        // All requests well under the limit should pass
        for _ in 0..1_000 {
            assert!(limiter.check());
        }
    }
}
