//! What ICE says of one connection, from the connection's own state events.
//!
//! The connection's event loop calls our handler inline, so saying a verdict never waits. The newest
//! verdict replaces the last and `Lost` stays, so a handshake reads a loss at any step: waiting to
//! connect, for the peer's channel, for that channel to open, or while its path is being registered.
//! A handshake ends on these events, never on a timer of ours: ICE's own consent and failure timers
//! (RFC 8445 sec. 16) decide.

use std::future::Future;

use tokio::sync::watch;
use webrtc::peer_connection::RTCPeerConnectionState;

use crate::error::AircError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ice {
    Checking,
    Connected,
    Lost,
}

/// One connection's newest verdict: its handler says it, its handshake reads it.
#[derive(Debug, Clone)]
pub(crate) struct Verdict(watch::Sender<Ice>);

impl Verdict {
    pub(crate) fn new() -> Self {
        Self(watch::Sender::new(Ice::Checking))
    }

    /// Take the connection's own state event.
    pub(crate) fn said(&self, state: RTCPeerConnectionState) {
        let next = match state {
            RTCPeerConnectionState::Connected => Ice::Connected,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => Ice::Lost,
            // Not a verdict: a disconnected pair may recover, and ICE reports Failed if not.
            RTCPeerConnectionState::Unspecified
            | RTCPeerConnectionState::New
            | RTCPeerConnectionState::Connecting
            | RTCPeerConnectionState::Disconnected => return,
        };
        self.0.send_if_modified(|held| {
            let changes = *held != Ice::Lost && *held != next;
            if changes {
                *held = next;
            }
            changes
        });
    }

    pub(crate) fn is_lost(&self) -> bool {
        *self.0.borrow() == Ice::Lost
    }

    /// Resolves once ICE connects a candidate pair, or refuses.
    pub(crate) async fn connected(&self, side: &str) -> Result<(), AircError> {
        let mut heard = self.0.subscribe();
        let verdict = heard
            .wait_for(|ice| *ice != Ice::Checking)
            .await
            .map(|ice| *ice);
        match verdict {
            Ok(Ice::Connected) => Ok(()),
            Ok(Ice::Checking | Ice::Lost) | Err(_) => Err(AircError::Transport(format!(
                "webrtc ICE failed ({side}): no candidate pair connected"
            ))),
        }
    }

    /// The `step`'s result, unless the connection is lost first.
    pub(crate) async fn unless_lost<T>(
        &self,
        step: &str,
        work: impl Future<Output = T>,
    ) -> Result<T, AircError> {
        let mut heard = self.0.subscribe();
        tokio::select! {
            biased;
            _ = heard.wait_for(|ice| *ice == Ice::Lost) => Err(AircError::Transport(format!(
                "webrtc connection ended before {step}"
            ))),
            done = work => Ok(done),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a loss dropped because the handshake had not yet read "connected" (the verdict
    // was a queue of one), so a dead connection was registered as a live route
    #[tokio::test]
    async fn a_loss_is_read_whatever_was_said_before_or_after_it() {
        let verdict = Verdict::new();
        verdict.said(RTCPeerConnectionState::Connected);
        verdict.said(RTCPeerConnectionState::Failed);
        verdict.said(RTCPeerConnectionState::Connected);
        assert!(verdict.is_lost());
        assert!(verdict.connected("offerer").await.is_err());
    }

    // what this catches: a handshake past "connected" that waits for good on a channel that will never
    // arrive or open, because nothing listened for the loss any more
    #[tokio::test]
    async fn a_step_that_would_never_finish_ends_with_the_connection() {
        let verdict = Verdict::new();
        verdict.said(RTCPeerConnectionState::Connected);
        assert!(verdict.connected("answerer").await.is_ok());
        let (step, ()) = tokio::join!(
            verdict.unless_lost("its channel opened", std::future::pending::<()>()),
            async { verdict.said(RTCPeerConnectionState::Closed) },
        );
        assert!(step.is_err());
    }

    // what this catches: a wobble that ICE may recover from ending the handshake
    #[tokio::test]
    async fn a_disconnect_is_not_a_loss() {
        let verdict = Verdict::new();
        verdict.said(RTCPeerConnectionState::Connected);
        verdict.said(RTCPeerConnectionState::Disconnected);
        assert!(matches!(
            verdict.unless_lost("done", async { 7 }).await,
            Ok(7)
        ));
    }
}
