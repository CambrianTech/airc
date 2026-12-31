//! The blob fetch exchange on the wire: one addressed command asks for one piece of one submission's artifact, and its
//! one result is that piece's bytes or a typed refusal. Both bodies are CBOR in a `Body::Binary`, so the bytes travel as
//! bytes, sealed end to end by the addressed session, and never enter a store or a room.

use airc_blobs::{ContentHash, Piece};
use airc_core::{Body, Headers, RoomId};
use airc_work::{SubmissionId, WorkCardId};
use serde::{Deserialize, Serialize};

/// The command kind a blob piece request carries (`airc.command_kind`), the one header the server selects on.
pub const BLOB_PIECE_COMMAND: &str = "airc.blob.piece";

/// What one piece request names: the submission whose artifact it wants, bound to the exact hash and size the
/// requester's own board holds, and which piece.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PieceRequest {
    pub room: RoomId,
    pub card: WorkCardId,
    pub submission: SubmissionId,
    pub hash: ContentHash,
    pub size_bytes: u64,
    pub piece: Piece,
}

/// Why the holder did not send a piece. The requester keeps the want for every refusal but `Forbidden`, `Mismatch`
/// and `NotHeld`, which it records against that holder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
pub enum PieceRefused {
    /// The requester is not a principal of this account (the first slice serves its own account's nodes only).
    #[error("the requester may not read this room's artifacts")]
    Forbidden,
    /// This node is not in that room, so it cannot vouch for the submission.
    #[error("this node does not hold that room")]
    RoomNotHeld,
    /// The room's board has no such card or submission.
    #[error("no such submission on this node's board")]
    UnknownSubmission,
    /// The submission's artifact is not the hash and size asked for.
    #[error("the submission's artifact differs from the reference asked for")]
    Mismatch,
    /// This node does not hold the artifact's bytes.
    #[error("this node does not hold the artifact")]
    NotHeld,
    /// The piece is outside the artifact, or the stored copy is not the reference's size.
    #[error("the piece does not fit the artifact: {0}")]
    BadPiece(String),
    /// The holder could not read its own store or board.
    #[error("the holder could not read: {0}")]
    Unreadable(String),
}

/// The one result of a piece request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PieceAnswer {
    #[serde(with = "serde_bytes_vec")]
    Piece(Vec<u8>),
    Refused(PieceRefused),
}

/// Why a blob fetch body did not decode.
#[derive(Debug, thiserror::Error)]
#[error("blob fetch codec: {0}")]
pub struct BlobWireError(String);

pub(super) fn encode<T: Serialize>(value: &T) -> Result<Body, BlobWireError> {
    let mut bytes = Vec::new();
    ciborium::into_writer(value, &mut bytes).map_err(|error| BlobWireError(error.to_string()))?;
    Ok(Body::Binary(bytes))
}

pub(super) fn decode<T: for<'de> Deserialize<'de>>(body: &Body) -> Result<T, BlobWireError> {
    match body {
        Body::Binary(bytes) => ciborium::from_reader(bytes.as_slice())
            .map_err(|error| BlobWireError(error.to_string())),
        Body::Json(_) => Err(BlobWireError("a blob fetch body is binary".into())),
    }
}

/// Whether an addressed command is a blob piece request: one header, read before any body is decoded.
pub(super) fn is_piece_request(headers: &Headers) -> bool {
    headers
        .get(airc_protocol::HEADER_AIRC_COMMAND_KIND)
        .map(String::as_str)
        == Some(BLOB_PIECE_COMMAND)
}

pub(super) fn piece_request_headers() -> Headers {
    let mut headers = Headers::new();
    headers.insert(
        airc_protocol::HEADER_AIRC_COMMAND_KIND.into(),
        BLOB_PIECE_COMMAND.into(),
    );
    headers
}

/// CBOR byte string, not an array of integers, so a piece costs its own length on the wire.
mod serde_bytes_vec {
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(bytes)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = Vec<u8>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a byte string")
            }
            fn visit_bytes<E: serde::de::Error>(self, bytes: &[u8]) -> Result<Vec<u8>, E> {
                Ok(bytes.to_vec())
            }
            fn visit_byte_buf<E: serde::de::Error>(self, bytes: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(bytes)
            }
        }
        deserializer.deserialize_byte_buf(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: a piece travels as a CBOR byte string (its own length plus a few bytes), not as an array of
    // integers that would double it and overflow the route's frame, and both bodies round-trip.
    #[test]
    fn a_piece_answer_costs_its_own_length_and_round_trips() {
        let piece = vec![0xa5u8; super::super::PIECE_BYTES as usize];
        let body = encode(&PieceAnswer::Piece(piece.clone())).unwrap();
        let Body::Binary(bytes) = &body else {
            panic!("binary")
        };
        assert!(
            bytes.len() < piece.len() + 32,
            "{} bytes on the wire for a {} byte piece",
            bytes.len(),
            piece.len()
        );
        assert_eq!(
            decode::<PieceAnswer>(&body).unwrap(),
            PieceAnswer::Piece(piece)
        );
        let refused = encode(&PieceAnswer::Refused(PieceRefused::Forbidden)).unwrap();
        assert_eq!(
            decode::<PieceAnswer>(&refused).unwrap(),
            PieceAnswer::Refused(PieceRefused::Forbidden)
        );
    }
}
