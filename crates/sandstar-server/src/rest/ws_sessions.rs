//! WebSocket sessions of a listener that can be stopped (S-149).
//!
//! A connection that was upgraded is no longer hyper's: [`super::http1`]
//! hands the socket to the session's own task and stops counting it. Such a
//! session used to learn nothing of a shutdown and was cut when the process
//! exited, which a client sees as close code 1006 (no close frame).
//!
//! A listener started with [`super::http1::spawn`] puts a [`WsSessions`]
//! into the extensions of every request. A session handler takes it as
//! `Option<Extension<WsSessions>>`, opens a [`Session`] before the upgrade
//! and looks at [`Session::is_stopped`] before each wait of its loop, with
//! [`Session::stopped`] as one of the things it waits for. Once stopped the
//! handler calls [`close_going_away`] and returns: the client is sent a
//! close frame with code 1001 and the reason [`CLOSE_REASON`].
//!
//! What the session is working on when the stop comes is answered first,
//! because the loop looks at the stop only between messages. After it has
//! seen the stop it reads no further message.
//!
//! Everything a session does after the stop has one deadline,
//! [`CLOSE_WAIT`] after the stop was told: the sessions send with [`send`],
//! which gives up at that deadline, so a client that does not read what it
//! is sent keeps its session for that long and no longer. A handler that
//! does not return is not covered: its session stays open until the
//! listener's own wait runs out.
//!
//! A handler behind a listener that cannot be stopped (the TLS listener,
//! `http1::serve`, a test on `axum::serve`) finds no extension. Its session
//! is never told to stop and is cut when the process exits, as before.
//!
//! This is the WebSocket layer only: the messages of `/live`, `/api/rows`
//! and `/api/ws` are what they were.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::ws::{close_code, CloseFrame, Message, WebSocket};
use axum::Extension;
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::sync::watch;
use tokio::time::Instant;

/// The reason text of the close frame a session is closed with at shutdown.
pub const CLOSE_REASON: &str = "server shutting down";

/// How long after the stop a session may still send (the answer to what it
/// was working on, its close frame) and wait for the client's answer to
/// the close frame. Shorter than `http1::DRAIN_WAIT`, so a client that does
/// not read or does not answer does not make the shutdown wait run out.
pub const CLOSE_WAIT: Duration = Duration::from_secs(1);

/// `None` until the stop; then the time by which the sessions are to end.
type Stop = Option<Instant>;

/// The sessions' side: cloned into every request of the listener.
#[derive(Clone, Debug)]
pub struct WsSessions {
    stop: watch::Receiver<Stop>,
    open: Arc<watch::Sender<usize>>,
}

/// The listener's side: tells the sessions to close and waits for them.
#[derive(Debug)]
pub struct WsSessionsStop {
    stop: watch::Sender<Stop>,
    open: Arc<watch::Sender<usize>>,
}

/// The two sides for one listener.
pub fn channel() -> (WsSessionsStop, WsSessions) {
    let (stop, stopped) = watch::channel(None);
    let open = Arc::new(watch::Sender::new(0usize));
    (
        WsSessionsStop {
            stop,
            open: Arc::clone(&open),
        },
        WsSessions {
            stop: stopped,
            open,
        },
    )
}

impl WsSessionsStop {
    /// Tell every session to close, the ones opened later included, and
    /// to be done [`CLOSE_WAIT`] from now. Returns how many are open now.
    /// Does not wait: [`WsSessionsStop::all_closed`] does. A second call
    /// does not move the deadline.
    pub fn stop(&self) -> usize {
        self.stop.send_if_modified(|stop| {
            if stop.is_some() {
                return false;
            }
            *stop = Some(Instant::now() + CLOSE_WAIT);
            true
        });
        self.open_now()
    }

    /// How many sessions are open.
    pub fn open_now(&self) -> usize {
        *self.open.borrow()
    }

    /// Resolves when no session is open.
    pub async fn all_closed(&self) {
        let mut open = self.open.subscribe();
        // INVARIANT: `self.open` keeps the sender alive, so the wait ends
        // with the count at zero and not with an error.
        let _ = open.wait_for(|open| *open == 0).await;
    }
}

/// One WebSocket session, from before its upgrade until it is dropped.
#[derive(Debug)]
pub struct Session {
    /// `None` behind a listener that cannot be stopped.
    counted: Option<Counted>,
}

#[derive(Debug)]
struct Counted {
    stop: watch::Receiver<Stop>,
    open: Arc<watch::Sender<usize>>,
}

impl Session {
    /// Open a session. It counts as open until it is dropped, so a handler
    /// opens it before the upgrade and moves it into the session's task:
    /// there is then no moment in which the connection is neither hyper's
    /// nor counted here.
    pub fn open(sessions: Option<Extension<WsSessions>>) -> Session {
        let counted = sessions.map(|Extension(sessions)| {
            sessions.open.send_modify(|open| *open += 1);
            Counted {
                stop: sessions.stop,
                open: sessions.open,
            }
        });
        Session { counted }
    }

    /// Resolves when the listener is told to stop, at once if it already
    /// was. Never resolves for a session that is not counted, or when
    /// nobody can tell the listener to stop any more.
    pub async fn stopped(&mut self) {
        self.close_by().await;
    }

    /// Whether the listener was told to stop. Looked at before each wait of
    /// a session's loop, so that no further message is read after the stop.
    pub fn is_stopped(&self) -> bool {
        self.counted
            .as_ref()
            .is_some_and(|counted| counted.stop.borrow().is_some())
    }

    /// What `work` ends in, or `None` if it has not ended by the time the
    /// session is to end. For a session that has seen the stop.
    pub async fn before_close<T>(
        &mut self,
        work: impl std::future::Future<Output = T>,
    ) -> Option<T> {
        let close_by = self.close_by().await;
        tokio::time::timeout_at(close_by, work).await.ok()
    }

    /// As [`Session::stopped`], and resolves with the time by which the
    /// session is to end.
    async fn close_by(&mut self) -> Instant {
        if let Some(counted) = self.counted.as_mut() {
            if let Ok(stop) = counted.stop.wait_for(Option::is_some).await {
                if let Some(close_by) = *stop {
                    return close_by;
                }
            }
        }
        std::future::pending().await
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.open.send_modify(|open| *open = open.saturating_sub(1));
    }
}

/// Send `message` to the client of a session. `false` when the session is
/// to end: the client has gone, or the listener was told to stop and the
/// client did not take the message by the sessions' deadline.
///
/// Without the deadline a client that does not read would keep the session
/// in this send, where the stop is not looked at.
pub async fn send(
    session: &mut Session,
    tx: &mut SplitSink<WebSocket, Message>,
    message: Message,
) -> bool {
    let sending = tx.send(message);
    tokio::pin!(sending);
    tokio::select! {
        // The send first: a client that reads gets its message, stop or not.
        biased;
        sent = &mut sending => sent.is_ok(),
        close_by = session.close_by() => {
            matches!(tokio::time::timeout_at(close_by, sending).await, Ok(Ok(())))
        }
    }
}

/// Close a session because the server is shutting down: send a close frame
/// (1001, [`CLOSE_REASON`]) and read until the client has answered it or
/// has gone, until the sessions' deadline at the latest. Called once the
/// session has seen the stop.
///
/// The answer is waited for because closing a socket that still has unread
/// bytes from the client can reset the connection, and a reset can reach
/// the client before it has read the close frame.
pub async fn close_going_away(
    session: &mut Session,
    tx: &mut SplitSink<WebSocket, Message>,
    rx: &mut SplitStream<WebSocket>,
) {
    let close_by = session.close_by().await;
    let closing = async {
        let frame = CloseFrame {
            code: close_code::AWAY,
            reason: CLOSE_REASON.into(),
        };
        if tx.send(Message::Close(Some(frame))).await.is_err() {
            return;
        }
        while let Some(Ok(message)) = rx.next().await {
            if matches!(message, Message::Close(_)) {
                break;
            }
        }
    };
    // A client that does not read, or does not answer, is not waited for
    // beyond this.
    let _ = tokio::time::timeout_at(close_by, closing).await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(sessions: &WsSessions) -> Session {
        Session::open(Some(Extension(sessions.clone())))
    }

    async fn is_stopped(session: &mut Session) -> bool {
        tokio::time::timeout(Duration::from_secs(60), session.stopped())
            .await
            .is_ok()
    }

    #[test]
    fn a_session_counts_as_open_until_it_is_dropped() {
        let (stop, sessions) = channel();
        assert_eq!(stop.open_now(), 0);

        let first = session(&sessions);
        let second = session(&sessions);
        assert_eq!(stop.open_now(), 2);

        drop(first);
        assert_eq!(stop.open_now(), 1);
        drop(second);
        assert_eq!(stop.open_now(), 0);
    }

    #[test]
    fn stop_says_how_many_sessions_were_open() {
        let (stop, sessions) = channel();
        let _first = session(&sessions);
        let _second = session(&sessions);

        assert_eq!(stop.stop(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_is_not_stopped_before_the_stop() {
        let (_stop, sessions) = channel();
        let mut open = session(&sessions);

        assert!(!is_stopped(&mut open).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_learns_of_the_stop() {
        let (stop, sessions) = channel();
        let mut open = session(&sessions);

        stop.stop();

        assert!(is_stopped(&mut open).await);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_opened_after_the_stop_is_stopped_at_once() {
        let (stop, sessions) = channel();
        stop.stop();

        let mut late = session(&sessions);

        assert!(is_stopped(&mut late).await);
        assert_eq!(stop.open_now(), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_without_a_listener_to_stop_it_is_never_stopped() {
        let mut uncounted = Session::open(None);

        assert!(!uncounted.is_stopped());
        assert!(!is_stopped(&mut uncounted).await);
    }

    #[tokio::test(start_paused = true)]
    async fn is_stopped_says_what_stopped_would() {
        let (stop, sessions) = channel();
        let open = session(&sessions);
        assert!(!open.is_stopped());

        stop.stop();

        assert!(open.is_stopped());
    }

    #[tokio::test(start_paused = true)]
    async fn the_sessions_are_to_end_one_close_wait_after_the_stop() {
        let (stop, sessions) = channel();
        let mut open = session(&sessions);
        let told = Instant::now();

        stop.stop();
        tokio::time::sleep(Duration::from_millis(300)).await;
        // A session that looks later has the same deadline, and so has one
        // that is opened later; a second stop does not move it.
        stop.stop();
        let mut late = session(&sessions);

        assert_eq!(open.close_by().await, told + CLOSE_WAIT);
        assert_eq!(late.close_by().await, told + CLOSE_WAIT);
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_whose_listener_is_gone_is_never_stopped() {
        let (stop, sessions) = channel();
        let mut open = session(&sessions);

        drop(stop);

        assert!(!is_stopped(&mut open).await);
    }

    #[tokio::test(start_paused = true)]
    async fn all_closed_is_at_once_with_no_session_open() {
        let (stop, _sessions) = channel();
        stop.stop();

        let closed = tokio::time::timeout(Duration::from_millis(1), stop.all_closed()).await;

        assert!(closed.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn all_closed_waits_for_the_last_session() {
        let (stop, sessions) = channel();
        let first = session(&sessions);
        let second = session(&sessions);
        stop.stop();

        drop(first);
        let waited = tokio::time::timeout(Duration::from_secs(60), stop.all_closed()).await;
        assert!(waited.is_err(), "one session is still open");

        drop(second);
        let waited = tokio::time::timeout(Duration::from_secs(60), stop.all_closed()).await;
        assert!(waited.is_ok());
    }
}
