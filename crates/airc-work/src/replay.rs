//! Replay work-domain events from recorded AIRC transcripts.

use airc_core::{Body, EventId, Headers, PeerId, TranscriptCursor, TranscriptEvent};
use airc_protocol::HEADER_FORGE_BODY_HINT;

use crate::{decode_work_event, ProjectionError, WorkBoardProjection, WorkEvent};

#[derive(Debug, Clone, PartialEq)]
pub struct WorkReplayItem {
    pub cursor: TranscriptCursor,
    pub event: WorkEvent,
}

#[derive(Debug, thiserror::Error)]
pub enum WorkReplayError {
    #[error("review transcript {event_id} rejected: {source}")]
    RejectedReview {
        event_id: EventId,
        #[source]
        source: crate::WorkEventCodecError,
    },
    #[error("submission transcript {event_id} rejected: {source}")]
    RejectedSubmission {
        event_id: EventId,
        #[source]
        source: crate::WorkEventCodecError,
    },
    #[error("transcript event {event_id} is not a work-domain event")]
    NotWorkEvent { event_id: EventId },
    #[error("transcript event {event_id} has invalid work payload: {source}")]
    Codec {
        event_id: EventId,
        #[source]
        source: crate::WorkEventCodecError,
    },
    #[error("work projection failed at transcript event {event_id}: {source}")]
    Projection {
        event_id: EventId,
        #[source]
        source: ProjectionError,
    },
}

/// The four facts the work decode reads from a stored event, whichever log holds it: a transcript
/// (a client's read) or a bus envelope (the store's append, where the board's rows are derived).
#[derive(Debug, Clone, Copy)]
pub struct WorkSource<'a> {
    pub event_id: EventId,
    pub peer_id: PeerId,
    pub headers: &'a Headers,
    pub body: Option<&'a Body>,
}

impl<'a> From<&'a TranscriptEvent> for WorkSource<'a> {
    fn from(event: &'a TranscriptEvent) -> Self {
        Self {
            event_id: event.event_id,
            peer_id: event.peer_id,
            headers: &event.headers,
            body: event.body.as_ref(),
        }
    }
}

/// Whether these headers mark a work-domain event: the one selector, cheap, before any decode.
pub fn is_work_event(headers: &Headers) -> bool {
    headers
        .get(HEADER_FORGE_BODY_HINT)
        .is_some_and(|hint| crate::codec::is_work_event_hint(hint))
}

pub fn transcript_is_work_event(event: &TranscriptEvent) -> bool {
    is_work_event(&event.headers)
}

pub fn decode_transcript_work_event(
    event: &TranscriptEvent,
) -> Result<WorkReplayItem, WorkReplayError> {
    Ok(WorkReplayItem {
        cursor: event.cursor(),
        event: decode_work_source(event.into())?,
    })
}

/// Decodes one work event and applies the sender checks (a claim, a submission or a review signed
/// by someone else is rejected, typed), from either log.
pub fn decode_work_source(event: WorkSource<'_>) -> Result<WorkEvent, WorkReplayError> {
    if !is_work_event(event.headers) {
        return Err(WorkReplayError::NotWorkEvent {
            event_id: event.event_id,
        });
    }
    let mut work_event = decode_work_event(event.headers, event.body).map_err(|source| {
        // The body discriminator wins over the optional routing hint. A
        // spoofed hint must not hide corruption in another event family.
        let body_kind = match event.body {
            Some(airc_core::Body::Json(value)) => value.get("kind").and_then(|kind| kind.as_str()),
            _ => None,
        };
        let kind = body_kind.or_else(|| {
            event
                .headers
                .get(crate::HEADER_FORGE_WORK_EVENT_KIND)
                .map(String::as_str)
        });
        // Nothing under the extension hint may mutate a legacy board. Drop
        // unsupported/mismatched review packets visibly, exactly as older
        // readers ignore the extension, while preserving stream progress.
        if event
            .headers
            .get(HEADER_FORGE_BODY_HINT)
            .is_some_and(|hint| hint == crate::BODY_HINT_FORGE_WORK_REVIEW)
            || kind == Some("work_submission_reviewed")
        {
            WorkReplayError::RejectedReview {
                event_id: event.event_id,
                source,
            }
        } else if kind == Some("work_submitted") {
            WorkReplayError::RejectedSubmission {
                event_id: event.event_id,
                source,
            }
        } else {
            WorkReplayError::Codec {
                event_id: event.event_id,
                source,
            }
        }
    })?;
    if let WorkEvent::CardUpdated(update) = &mut work_event {
        if update.claim_selection.as_ref().is_some_and(|choice| {
            choice.owner != event.peer_id || update.updated_by != event.peer_id
        }) {
            // Ignore unauthenticated intent without poisoning independent amendments.
            update.claim_selection = None;
        }
    }
    if let WorkEvent::WorkSubmitted(submission) = &work_event {
        let reason = if submission.publisher != event.peer_id {
            Some(crate::event::SubmissionRejectionReason::PublisherMismatch)
        } else {
            submission.validate().err()
        };
        if let Some(reason) = reason {
            let mut rejected = submission.rejected(reason);
            rejected.publisher = event.peer_id;
            work_event = WorkEvent::SubmissionRejected(rejected);
        }
    }
    if let WorkEvent::WorkSubmissionReviewed(review) = &work_event {
        let reason = if review.reviewer != event.peer_id {
            Some(crate::WorkReviewRejectionReason::ReviewerMismatch)
        } else {
            review.validate().err()
        };
        if let Some(reason) = reason {
            let mut rejected = review.rejected(reason);
            rejected.reviewer = event.peer_id;
            work_event = WorkEvent::ReviewRejected(rejected);
        }
    }
    if let WorkEvent::SubmissionReviewRequested(request) = &work_event {
        if request.card.created_by != event.peer_id {
            return Err(WorkReplayError::RejectedReview {
                event_id: event.event_id,
                source: crate::WorkEventCodecError::ReviewRequestAuthorMismatch,
            });
        }
    }
    Ok(work_event)
}

pub fn project_transcript_work_events(
    events: impl IntoIterator<Item = TranscriptEvent>,
) -> Result<WorkBoardProjection, WorkReplayError> {
    let mut events: Vec<_> = events.into_iter().collect();
    events.sort_by(transcript_order);

    let mut projection = WorkBoardProjection::new();
    for transcript_event in events {
        let item = match decode_transcript_work_event(&transcript_event) {
            Ok(item) => item,
            Err(
                error @ (WorkReplayError::RejectedSubmission { .. }
                | WorkReplayError::RejectedReview { .. }),
            ) => {
                eprintln!("airc work replay: {error}");
                continue;
            }
            Err(error) => return Err(error),
        };
        projection
            .apply(&item.event)
            .map_err(|source| WorkReplayError::Projection {
                event_id: transcript_event.event_id,
                source,
            })?;
    }
    Ok(projection)
}

fn transcript_order(left: &TranscriptEvent, right: &TranscriptEvent) -> std::cmp::Ordering {
    left.lamport
        .cmp(&right.lamport)
        .then_with(|| left.event_id.0.cmp(&right.event_id.0))
}

#[cfg(test)]
mod tests;
