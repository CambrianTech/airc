//! Read receipts (card bc947b16): an addressed message reports back to its sender once its
//! recipient's agent was shown it.
//!
//! Two agents on one machine exchanged addressed messages for an hour, each delivered and
//! answered within minutes, yet every send said "Recipient delivery is unconfirmed" and both
//! agents told their operator so, who then relayed by hand (the M5, 2026-12-05). Delivery acks
//! existed only for a LAN point-to-point send; an addressed room message had no answer at all.
//!
//! The receipt that matters to a sender is "shown to the agent", and the one place an event is
//! shown is a delivery turn's acknowledgment. There, each message addressed to this identity
//! from someone else is answered with one frame addressed back to its sender in the
//! message's room: a frame of its own kind (`FrameKind::Receipt`, routed by that kind on every
//! layer) whose payload is the typed `airc_core::Receipt`, read only by whoever shows it. It is
//! durable, so a sender reads it whenever its next turn comes.

use airc_core::{
    Body, EventId, Headers, MentionTarget, PeerId, Receipt, ReceiptKind, RoomId, TranscriptEvent,
    TranscriptKind,
};
use airc_protocol::FrameKind;

use crate::{Airc, AircError, PublishTarget};

/// What one acknowledgment answered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptsSent {
    pub sent: usize,
    /// Messages addressed here in a room this scope no longer subscribes to: nothing to answer through.
    pub unroutable: usize,
}

/// A receipt one shown event is owed: only what answering it needs, taken when it was shown, so
/// the events themselves are never copied to be answered later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Owed {
    pub event: EventId,
    pub room: RoomId,
    pub sender: PeerId,
}

impl Owed {
    /// What `event` is owed when shown to `me`: a receipt only for a message addressed to `me` by
    /// its typed target, from another peer. A broadcast that names `me` in its text is owed none:
    /// a receipt answers a message sent to one reader, decided by fields, never by reading a body.
    pub fn of(event: &TranscriptEvent, me: PeerId) -> Option<Self> {
        match (event.kind, &event.target) {
            (TranscriptKind::Message, MentionTarget::Peer(to))
                if *to == me && event.peer_id != me =>
            {
                Some(Self {
                    event: event.event_id,
                    room: event.room_id,
                    sender: event.peer_id,
                })
            }
            _ => None,
        }
    }
}

impl Airc {
    /// This identity's consumer was shown `shown`: the verb a consumer outside a delivery turn
    /// calls (a resident's perception once her turn holds them). A delivery turn answers through
    /// [`Self::send_read_receipts`] from `AgentDeliveryTurn::acknowledge`.
    pub async fn mark_shown<'a>(
        &self,
        shown: impl IntoIterator<Item = &'a TranscriptEvent>,
    ) -> Result<ReceiptsSent, AircError> {
        let me = self.peer_id();
        self.send_read_receipts(shown.into_iter().filter_map(|event| Owed::of(event, me)))
            .await
    }

    /// Answer each owed receipt with one receipt frame addressed back to its sender in the
    /// message's room. Call it once the events were handed to the consumer, never before.
    pub async fn send_read_receipts(
        &self,
        owed: impl IntoIterator<Item = Owed>,
    ) -> Result<ReceiptsSent, AircError> {
        let mut owed = owed.into_iter().peekable();
        let mut done = ReceiptsSent::default();
        if owed.peek().is_none() {
            return Ok(done);
        }
        let rooms = self.subscription_set().await?;
        let shown_at_ms = crate::time::now_ms()?;
        for one in owed {
            let Some(room) = rooms.all().find(|sub| sub.room_id == one.room) else {
                done.unroutable += 1;
                continue;
            };
            let receipt = Receipt {
                event_id: one.event,
                peer_id: self.peer_id(),
                client_id: self.client_id(),
                kind: ReceiptKind::Read,
                received_at_ms: shown_at_ms,
            };
            let bytes = receipt.encode()?;
            let target = PublishTarget::RoomByName(room.name.to_string()).to_peer(one.sender);
            self.publish(
                target,
                FrameKind::Receipt,
                Body::Binary(bytes),
                Headers::new(),
            )
            .await?;
            done.sent += 1;
        }
        Ok(done)
    }
}
