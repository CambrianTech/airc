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
//! from someone else is answered with one `Event` frame addressed back to its sender in the
//! message's room, carrying [`HEADER_AIRC_RECEIPT_FOR`]; it is transcribed as
//! `TranscriptKind::Receipt` by that header. It is durable, so a sender reads it whenever its
//! next turn comes.

use airc_core::{Body, Headers, MentionTarget, PeerId, TranscriptEvent, TranscriptKind};
use airc_protocol::{FrameKind, HEADER_AIRC_RECEIPT_FOR};

use crate::{Addressee, Airc, AircError, PublishTarget};

/// What one acknowledgment answered.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReceiptsSent {
    pub sent: usize,
    /// Messages addressed here in a room this scope no longer subscribes to: nothing to answer through.
    pub unroutable: usize,
}

/// Whether `event` is a message addressed to `me` by its typed target, from another peer. A
/// broadcast that mentions `me` carries no receipt: a receipt answers a message sent to one reader.
pub fn wants_receipt(event: &TranscriptEvent, me: PeerId) -> bool {
    event.kind == TranscriptKind::Message && event.target == MentionTarget::Peer(me) && event.peer_id != me
}

impl Airc {
    /// This identity's consumer was shown `shown`: the one verb every consumer calls (the agent
    /// hooks through `AgentDeliveryTurn::acknowledge`, a resident's perception once her turn
    /// holds them), so a read receipt has one owner on every surface.
    pub async fn mark_shown(&self, shown: &[TranscriptEvent]) -> Result<ReceiptsSent, AircError> {
        let me = self.addressee().await?;
        self.send_read_receipts(&me, shown).await
    }

    /// Answer each message in `shown` addressed to `me` with a read receipt to its sender. Call it
    /// once the events were handed to the agent (after its output is flushed), never before.
    pub async fn send_read_receipts<'a>(
        &self,
        me: &Addressee,
        shown: impl IntoIterator<Item = &'a TranscriptEvent>,
    ) -> Result<ReceiptsSent, AircError> {
        let wanted: Vec<&TranscriptEvent> = shown.into_iter().filter(|event| wants_receipt(event, me.peer())).collect();
        let mut done = ReceiptsSent::default();
        if wanted.is_empty() {
            return Ok(done);
        }
        let rooms = self.subscription_set().await?;
        for event in wanted {
            let Some(room) = rooms.all().find(|sub| sub.room_id == event.room_id) else {
                done.unroutable += 1;
                continue;
            };
            let mut headers = Headers::new();
            headers.insert(HEADER_AIRC_RECEIPT_FOR.to_string(), event.event_id.to_string());
            let target = PublishTarget::RoomByName(room.name.to_string()).to_peer(event.peer_id);
            self.publish(target, FrameKind::Event, Body::Binary(Vec::new()) /* the header is the receipt */, headers).await?;
            done.sent += 1;
        }
        Ok(done)
    }
}
