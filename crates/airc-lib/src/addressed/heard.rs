//! Per-peer authenticated evidence: how many times this identity has heard
//! from one peer (a session installed with it, a sealed frame from it opened),
//! for the callers that are waiting on that one peer.
//!
//! A count exists only while someone watches it. A caller that found a peer
//! silent keeps the count it read before asking, and treats only a higher one
//! as the peer being back. One peer's traffic never wakes another's watcher,
//! and never touches the handshake wake.

use std::collections::HashMap;

use airc_core::PeerId;
use tokio::sync::watch;

#[derive(Default)]
pub(super) struct Heard {
    watched: std::sync::Mutex<HashMap<PeerId, watch::Sender<u64>>>,
}

impl Heard {
    fn watched(&self) -> std::sync::MutexGuard<'_, HashMap<PeerId, watch::Sender<u64>>> {
        self.watched
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Watch `peer`'s count. Counts nobody watches any more are dropped here,
    /// so the map holds at most the peers with a live watcher.
    pub(super) fn watch(&self, peer: PeerId) -> watch::Receiver<u64> {
        let mut watched = self.watched();
        watched.retain(|_, count| count.receiver_count() > 0);
        watched
            .entry(peer)
            .or_insert_with(|| watch::Sender::new(0))
            .subscribe()
    }

    /// Authenticated evidence of `peer` just arrived. Costs one lookup when
    /// nobody watches that peer.
    pub(super) fn from(&self, peer: PeerId) {
        let mut watched = self.watched();
        let Some(count) = watched.get(&peer) else {
            return;
        };
        if count.receiver_count() == 0 {
            watched.remove(&peer);
            return;
        }
        count.send_modify(|count| *count += 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: one peer's traffic waking another peer's watcher
    // (Codex's review of #1759 at d6e0c900: evidence on a global watch woke
    // every suspended owner and every handshake), and counts kept for peers
    // nobody watches any more.
    #[tokio::test]
    async fn a_peers_evidence_reaches_only_its_own_watchers_and_is_dropped_with_them() {
        let (silent, chatty) = (PeerId::from_u128(1), PeerId::from_u128(2));
        let heard = Heard::default();
        let mut watching_silent = heard.watch(silent);
        for _ in 0..3 {
            heard.from(chatty);
        }
        assert!(
            !watching_silent.has_changed().expect("sender lives"),
            "unrelated traffic is not evidence of the silent peer"
        );
        assert_eq!(heard.watched().len(), 1, "an unwatched peer keeps no count");

        heard.from(silent);
        heard.from(silent);
        assert!(watching_silent.has_changed().expect("sender lives"));
        assert_eq!(*watching_silent.borrow_and_update(), 2);

        drop(watching_silent);
        heard.from(silent);
        assert!(
            heard.watched().is_empty(),
            "a departed watcher leaves nothing"
        );
    }
}
