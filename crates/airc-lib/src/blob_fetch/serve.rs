//! The holder's side: answer one piece request, after proving the requester may read it.
//!
//! Fail closed (card 8b2c0118, Codex 2026-12-21): no remote read ACL exists in airc, and a peer's announced channels
//! are routing hints, so this first slice serves only the account's own principals: the addressed session pins the
//! requester's identity, and its durable trust row must say this machine or this account, read on every request so a
//! revocation refuses the next piece. The request must also name a submission on this node's own board for that room
//! whose artifact is exactly the hash and size asked for; only then is a piece read, on a blocking worker.

use std::sync::Arc;

use airc_blobs::{BlobError, FsStore, MediaRef};
use airc_core::PeerId;
use airc_store::TrustTier;

use super::wire::{PieceAnswer, PieceRefused, PieceRequest};
use crate::Airc;

/// The trust tiers this slice serves: this machine's other scopes and this account's other machines.
fn may_read(tier: TrustTier) -> bool {
    matches!(tier, TrustTier::OwnMachine | TrustTier::OwnAccount)
}

/// Answer `request` from `requester`. Every outcome is a typed answer; nothing here waits on the network.
pub(super) async fn answer(
    airc: &Airc,
    store: &Arc<FsStore>,
    trust: &airc_trust::TrustStore,
    requester: PeerId,
    request: PieceRequest,
) -> PieceAnswer {
    match authorize(airc, trust, requester, &request).await {
        Ok(reference) => read(store, reference, request.piece).await,
        Err(refused) => PieceAnswer::Refused(refused),
    }
}

async fn authorize(
    airc: &Airc,
    trust: &airc_trust::TrustStore,
    requester: PeerId,
    request: &PieceRequest,
) -> Result<MediaRef, PieceRefused> {
    let row = trust
        .peer(requester)
        .await
        .map_err(|error| PieceRefused::Unreadable(error.to_string()))?;
    match row {
        Some(row) if may_read(row.tier) => {}
        Some(_) | None => return Err(PieceRefused::Forbidden),
    }
    let subscriptions = airc
        .subscriptions()
        .await
        .map_err(|error| PieceRefused::Unreadable(error.to_string()))?;
    let Some(room) = subscriptions
        .iter()
        .find(|subscription| subscription.room_id == request.room)
        .map(|subscription| subscription.as_room())
    else {
        return Err(PieceRefused::RoomNotHeld);
    };
    let board = airc
        .work_board_in(&room)
        .await
        .map_err(|error| PieceRefused::Unreadable(error.to_string()))?;
    let submission = board
        .card(request.card)
        .and_then(|card| {
            card.submissions
                .iter()
                .find(|submission| submission.submission_id == request.submission)
        })
        .ok_or(PieceRefused::UnknownSubmission)?;
    if submission.artifact.hash != request.hash
        || submission.artifact.size_bytes != request.size_bytes
    {
        return Err(PieceRefused::Mismatch);
    }
    Ok(submission.artifact.clone())
}

async fn read(store: &Arc<FsStore>, reference: MediaRef, piece: airc_blobs::Piece) -> PieceAnswer {
    let store = Arc::clone(store);
    let read = tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        store
            .read_piece(&reference, piece, &mut bytes)
            .map(|()| bytes)
    })
    .await;
    match read {
        Ok(Ok(bytes)) => PieceAnswer::Piece(bytes),
        Ok(Err(BlobError::NotFound { .. })) => PieceAnswer::Refused(PieceRefused::NotHeld),
        Ok(Err(error @ (BlobError::SizeMismatch { .. } | BlobError::Io(_)))) => {
            PieceAnswer::Refused(PieceRefused::BadPiece(error.to_string()))
        }
        Ok(Err(error)) => PieceAnswer::Refused(PieceRefused::Unreadable(error.to_string())),
        Err(joined) => PieceAnswer::Refused(PieceRefused::Unreadable(joined.to_string())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches: the serving rule is the account's own principals only; a Friend or Untrusted peer, even one
    // enrolled, is refused (fail closed until a room read ACL exists).
    #[test]
    fn only_this_machine_and_this_account_may_read() {
        for (tier, allowed) in [
            (TrustTier::OwnMachine, true),
            (TrustTier::OwnAccount, true),
            (TrustTier::Friend, false),
            (TrustTier::Untrusted, false),
        ] {
            assert_eq!(may_read(tier), allowed, "{tier:?}");
        }
    }
}
