//! Whether an event is addressed to this reader: the one predicate behind "an
//! authorized direct request is never filtered out or reduced to a count".
//!
//! An event is addressed to me when its typed target is my peer, or when it is a
//! broadcast whose addressed-peers header (set by `PublishTarget::NameInRoom` at
//! send time) contains my peer id. The sender resolves display names to peer ids
//! once — consumers never parse body text for addressing.

use airc_core::{AddresseeFilter, MentionTarget, PeerId, TranscriptEvent};
use airc_protocol::headers_keys::HEADER_AIRC_ADDRESSED_PEERS;

use crate::{Airc, AircError};

/// Who "me" is for addressing.
#[derive(Clone, Debug)]
pub struct Addressee {
    peer: PeerId,
    names: Vec<String>,
}

impl Addressee {
    /// `names` are the names this identity answers to; blanks are dropped.
    pub fn new(peer: PeerId, names: impl IntoIterator<Item = String>) -> Self {
        let mut names: Vec<String> = names
            .into_iter()
            .map(|name| name.trim().to_string())
            .filter(|name| !name.is_empty())
            .collect();
        names.dedup();
        Self { peer, names }
    }

    /// The store-side candidate pre-filter for this addressee: a superset of
    /// what [`Self::is_addressed`] keeps, answered from indexed columns.
    pub fn filter(&self) -> AddresseeFilter {
        AddresseeFilter { peer: self.peer }
    }

    pub fn is_addressed(&self, event: &TranscriptEvent) -> bool {
        // 1. Direct peer target (DM-style).
        if event.target == MentionTarget::Peer(self.peer) {
            return true;
        }
        // 2. Broadcast with addressed-peers header carrying my resolved id.
        if let Some(added_peers) = event.headers.get(HEADER_AIRC_ADDRESSED_PEERS) {
            for peer_short in added_peers.split(',') {
                if self.matches_peer_short(peer_short.trim()) {
                    return true;
                }
            }
        }
        false
    }

    /// Check whether a short-peer-id string (8 hex chars) matches my own id.
    fn matches_peer_short(&self, short: &str) -> bool {
        if short.is_empty() {
            return false;
        }
        let mine = self.peer.to_string();
        if mine.len() < short.len() {
            return false;
        }
        // PeerId displays as a UUID ("xxxxxxxx-xxxx-..."). The first 8 chars
        // are the UUID's first 8 hex digits — same as what publish.rs emits.
        let mine_prefix = &mine[..short.len()];
        mine_prefix.eq_ignore_ascii_case(short)
    }
}

impl Airc {
    /// This identity as an addressee: its peer id, its agent name and the
    /// name on its local identity card.
    pub async fn addressee(&self) -> Result<Addressee, AircError> {
        let card = self
            .event_store()
            .load_local_identity_by_agent_name(self.agent_name())
            .await
            .map_err(AircError::from)?;
        let mut names = vec![self.agent_name().to_string()];
        names.extend(card.map(|stored| stored.identity.name));
        Ok(Addressee::new(self.peer_id(), names))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use airc_core::{Body, ClientId, EventId, Headers, RoomId, TranscriptKind};

    fn text(body: &str, target: MentionTarget) -> TranscriptEvent {
        TranscriptEvent {
            event_id: EventId::new(),
            room_id: RoomId::new(),
            peer_id: PeerId::new(),
            client_id: ClientId::new(),
            kind: TranscriptKind::Message,
            occurred_at_ms: 1,
            lamport: 1,
            target,
            headers: Headers::new(),
            body: Some(Body::text(body)),
            attachment: None,
            receipt: None,
            metadata: serde_json::Value::Null,
        }
    }

    fn with_headers(body: &str, target: MentionTarget, headers: Headers) -> TranscriptEvent {
        TranscriptEvent {
            event_id: EventId::new(),
            room_id: RoomId::new(),
            peer_id: PeerId::new(),
            client_id: ClientId::new(),
            kind: TranscriptKind::Message,
            occurred_at_ms: 1,
            lamport: 1,
            target,
            headers,
            body: Some(Body::text(body)),
            attachment: None,
            receipt: None,
            metadata: serde_json::Value::Null,
        }
    }

    // what this catches: typed addressing — Peer(target) addresses that peer;
    // broadcast (All) with addressed-peers header addresses listed peers; without
    // the header, a broadcast is not addressed to anyone by name.
    #[test]
    fn typed_peer_target_addresses_directly() {
        let fable = Addressee::new(PeerId::from_u128(0x7711fe60 << 96), ["Fable".into()]);
        // Peer target matches.
        assert!(fable.is_addressed(&text(
            "hello",
            MentionTarget::Peer(PeerId::from_u128(0x7711fe60 << 96)),
        )));
        // Different peer — no match.
        assert!(!fable.is_addressed(&text(
            "hello",
            MentionTarget::Peer(PeerId::new()),
        )));
    }

    #[test]
    fn broadcast_with_addressed_peers_header() {
        let fable = Addressee::new(PeerId::from_u128(0x7711fe60 << 96), ["Fable".into()]);
        let codex = Addressee::new(PeerId::from_u128(0xdeadbeef << 96), ["Codex".into()]);
        // Short IDs for the two peers.
        let fable_short = PeerId::from_u128(0x7711fe60 << 96).to_string();
        let codex_short = PeerId::from_u128(0xdeadbeef << 96).to_string();

        // Header with only fable's ID.
        let mut fable_header = Headers::new();
        fable_header.insert(
            HEADER_AIRC_ADDRESSED_PEERS.to_string(),
            format!("{}", &fable_short[..8]),
        );
        // My id is in the header → addressed.
        assert!(fable.is_addressed(&with_headers(
            "@Fable review #1",
            MentionTarget::All,
            fable_header.clone(),
        )));

        // Codex not in that header → not addressed.
        assert!(!codex.is_addressed(&with_headers(
            "@Fable review #1",
            MentionTarget::All,
            fable_header.clone(),
        )));

        // Header with both IDs → codex is now addressed too.
        let mut both_header = Headers::new();
        both_header.insert(
            HEADER_AIRC_ADDRESSED_PEERS.to_string(),
            format!("{},{}", &fable_short[..8], &codex_short[..8]),
        );
        assert!(codex.is_addressed(&with_headers(
            "@Fable @Codex, review",
            MentionTarget::All,
            both_header.clone(),
        )));

        // Header present but empty → not addressed.
        let mut empty_header = Headers::new();
        empty_header.insert(HEADER_AIRC_ADDRESSED_PEERS.to_string(), String::new());
        assert!(!fable.is_addressed(&with_headers(
            "hello",
            MentionTarget::All,
            empty_header,
        )));

        // No addressed-peers header → not addressed (broadcast goes to all).
        assert!(!fable.is_addressed(&text("hello", MentionTarget::All)));
    }
}
