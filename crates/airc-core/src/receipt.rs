//! Receipts — delivered / read / applied acknowledgments tied to a
//! specific transcript event.
//!
//! Carried in a separate transcript event of kind `Receipt` so the receipt
//! itself is durable + cursor-paged like any other event. Consumers that
//! need read-state per peer aggregate these.

use serde::{Deserialize, Serialize};

use crate::ids::{ClientId, EventId, PeerId};

/// What kind of acknowledgment this receipt represents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptKind {
    /// Receiver's transport accepted the envelope (wire-level confirmation).
    Delivered,
    /// Receiver's UI / consumer surfaced the message to a human.
    Read,
    /// Consumer-level "applied" semantics (used e.g. for commands the
    /// recipient agent has executed).
    Applied,
}

/// One receipt tied to one earlier transcript event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    /// Which event this receipt acknowledges.
    pub event_id: EventId,
    /// Which peer is acknowledging.
    pub peer_id: PeerId,
    /// Which client/session under that peer is acknowledging (multi-tab
    /// disambiguation — one peer may read on phone but not desktop yet).
    pub client_id: ClientId,
    /// Kind of acknowledgment.
    pub kind: ReceiptKind,
    /// When the acknowledgment was generated (receiver-local wall clock,
    /// milliseconds since epoch).
    pub received_at_ms: u64,
}

/// Failure to encode, decode or validate an acknowledgment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiptUnreadable {
    /// CBOR writer failed.
    Encoding(String),
    /// CBOR reader rejected the payload.
    Undecodable(String),
    /// event is not a receipt.
    NotAReceipt,
    /// missing binary payload.
    NoPayload,
    /// trailing data after receipt.
    Trailing,
    /// sender or session differs from the envelope.
    SenderOrSessionDiffers,
    /// stored receipt differs from the payload.
    StoredDiffers,
}
impl std::fmt::Display for ReceiptUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Encoding(error) => write!(f, "receipt encoding failed: {error}"),
            Self::Undecodable(error) => write!(f, "receipt payload unreadable: {error}"),
            Self::NotAReceipt => f.write_str("event is not a receipt"),
            Self::NoPayload => f.write_str("missing binary payload"),
            Self::Trailing => f.write_str("trailing data after receipt"),
            Self::SenderOrSessionDiffers => {
                f.write_str("sender or session differs from the envelope")
            }
            Self::StoredDiffers => f.write_str("stored receipt differs from the payload"),
        }
    }
}

impl std::error::Error for ReceiptUnreadable {}

impl Receipt {
    /// The bytes a receipt frame carries (CBOR). A frame of kind receipt is routed by its kind;
    /// these are read only by whoever shows or aggregates it.
    pub fn encode(&self) -> Result<Vec<u8>, ReceiptUnreadable> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes)
            .map_err(|error| ReceiptUnreadable::Encoding(error.to_string()))?;
        Ok(bytes)
    }

    fn decode(mut bytes: &[u8]) -> Result<Self, ReceiptUnreadable> {
        let receipt = ciborium::from_reader(&mut bytes)
            .map_err(|error| ReceiptUnreadable::Undecodable(error.to_string()))?;
        if !bytes.is_empty() {
            return Err(ReceiptUnreadable::Trailing);
        }
        Ok(receipt)
    }
}

impl crate::TranscriptEvent {
    /// Read one acknowledgment in its publishing context. Only a Read says the
    /// consumer saw the message. Arrival order carries no information about that.
    /// This checks consistency with the envelope, whose authentication belongs
    /// to the transport. It does not verify the original message's audience.
    pub fn receipt_evidence(&self) -> Result<Receipt, ReceiptUnreadable> {
        if self.kind != crate::TranscriptKind::Receipt {
            return Err(ReceiptUnreadable::NotAReceipt);
        }
        let Some(crate::Body::Binary(bytes)) = &self.body else {
            return Err(ReceiptUnreadable::NoPayload);
        };
        let receipt = Receipt::decode(bytes)?;
        if receipt.peer_id != self.peer_id || receipt.client_id != self.client_id {
            return Err(ReceiptUnreadable::SenderOrSessionDiffers);
        }
        if self
            .receipt
            .as_ref()
            .is_some_and(|stored| stored != &receipt)
        {
            return Err(ReceiptUnreadable::StoredDiffers);
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a receipt's payload is the typed receipt, read back field for field,
    // and bytes that are not one are refused as unreadable, never taken for a receipt.
    #[test]
    fn a_receipt_round_trips_and_garbage_is_unreadable() {
        let receipt = Receipt {
            event_id: EventId::from_u128(7),
            peer_id: PeerId::new(),
            client_id: ClientId::new(),
            kind: ReceiptKind::Read,
            received_at_ms: 42,
        };
        assert_eq!(
            Receipt::decode(&receipt.encode().unwrap()).unwrap(),
            receipt
        );
        assert!(matches!(
            Receipt::decode(b"\xff\x00"),
            Err(ReceiptUnreadable::Undecodable(_))
        ));
    }

    // A decodable payload alone cannot establish who acknowledged the event.
    #[test]
    fn evidence_is_bound_to_one_sender_session_and_payload() {
        let mut receipt = Receipt {
            event_id: EventId::new(),
            peer_id: PeerId::new(),
            client_id: ClientId::new(),
            kind: ReceiptKind::Delivered,
            received_at_ms: 42,
        };
        let mut event = crate::TranscriptEvent {
            event_id: EventId::new(),
            room_id: crate::RoomId::new(),
            peer_id: receipt.peer_id,
            client_id: receipt.client_id,
            kind: crate::TranscriptKind::Receipt,
            occurred_at_ms: 100,
            lamport: 2,
            target: crate::MentionTarget::Peer(PeerId::new()),
            headers: crate::Headers::new(),
            body: None,
            attachment: None,
            receipt: None,
            metadata: serde_json::Value::Null,
        };
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::NoPayload)
        ));
        for kind in [
            ReceiptKind::Read,
            ReceiptKind::Applied,
            ReceiptKind::Delivered,
        ] {
            receipt.kind = kind;
            event.body = Some(crate::Body::Binary(receipt.encode().unwrap()));
            assert_eq!(event.receipt_evidence().unwrap(), receipt);
        }
        event.receipt = Some(receipt.clone());
        assert_eq!(event.receipt_evidence().unwrap(), receipt);
        event.receipt.as_mut().unwrap().kind = ReceiptKind::Read;
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::StoredDiffers)
        ));
        event.receipt = None;
        event.client_id = ClientId::new();
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::SenderOrSessionDiffers)
        ));
        event.client_id = receipt.client_id;
        event.peer_id = PeerId::new();
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::SenderOrSessionDiffers)
        ));
        event.peer_id = receipt.peer_id;
        event.kind = crate::TranscriptKind::Message;
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::NotAReceipt)
        ));
        event.kind = crate::TranscriptKind::Receipt;
        let one = receipt.encode().unwrap();
        event.body = Some(crate::Body::Binary(one.repeat(2)));
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::Trailing)
        ));
        event.body = Some(crate::Body::Binary(one[..one.len() - 1].to_vec()));
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::Undecodable(_))
        ));
        event.body = Some(crate::Body::text("Read"));
        assert!(matches!(
            event.receipt_evidence(),
            Err(ReceiptUnreadable::NoPayload)
        ));
    }
}
