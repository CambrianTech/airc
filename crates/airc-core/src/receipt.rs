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

/// A receipt payload that does not decode as a [`Receipt`]: the sender's encoding and this
/// reader's disagree, said as itself rather than read as some other receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptUnreadable(pub String);

impl std::fmt::Display for ReceiptUnreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "receipt payload unreadable: {}", self.0)
    }
}

impl std::error::Error for ReceiptUnreadable {}

impl Receipt {
    /// The bytes a receipt frame carries (CBOR). A frame of kind receipt is routed by its kind;
    /// these are read only by whoever shows or aggregates it.
    pub fn encode(&self) -> Result<Vec<u8>, ReceiptUnreadable> {
        let mut bytes = Vec::new();
        ciborium::into_writer(self, &mut bytes)
            .map_err(|error| ReceiptUnreadable(error.to_string()))?;
        Ok(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ReceiptUnreadable> {
        ciborium::from_reader(bytes).map_err(|error| ReceiptUnreadable(error.to_string()))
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
        assert!(Receipt::decode(b"\xff\x00").is_err());
    }
}
