use std::sync::Arc;

use airc_work::fixtures::{
    approved_merged, commit, folded, linked_at, log, reviewed, reviewed_as, submitted_as, CARD,
    SUBMISSION,
};
use airc_work::{PullRequestRef, RepoId, WorkReviewOutcome};

use super::*;
use crate::{ClaimWorkCard, CreateWorkCard, LinkCardPullRequest, Priority, SubmitWork};

fn branch(name: &str) -> BranchName {
    BranchName::new(name).expect("test: a branch")
}

/// The fixture card's merge, as the caller who landed it names it.
fn fixture_merge() -> ApprovedMerge {
    ApprovedMerge {
        room: RoomId::from_u128(1),
        card_id: WorkCardId::from_u128(CARD),
        submission: SubmissionId::from_u128(SUBMISSION),
        head: commit('b'),
        review: airc_work::WorkReviewId::from_u128(1),
        repo: "cambriantech/airc".into(),
        number: 7,
        base: branch("canary"),
        merged_at_ms: 90,
    }
}

fn by() -> airc_core::PeerId {
    airc_core::PeerId::from_u128(11)
}

fn approved_board() -> WorkBoardProjection {
    WorkBoardProjection::replay(log().into_iter().chain([reviewed(1)])).expect("test: replay")
}

// what this catches (Codex on airc#1761): asks serialized by the card's lock each publishing the fact, because the
// second read the card unmerged or never asked the fold; and the published fact naming anything but the board's own
// link and approving review.
#[test]
fn an_ask_after_the_fact_is_folded_publishes_nothing() {
    let mut board = approved_board();
    let fact = to_publish(&board, &fixture_merge(), by())
        .expect("test: approved")
        .expect("test: something to publish");
    assert_eq!(
        WorkEvent::ApprovedPullRequestMerged(fact.clone()),
        approved_merged(7, 1, 11),
        "the board's link, submission, head and approving review"
    );
    folded(&mut board, &WorkEvent::ApprovedPullRequestMerged(fact));
    assert!(matches!(
        to_publish(&board, &fixture_merge(), by()),
        Ok(None)
    ));
}

// what this catches: a merge published for work the board no longer approves, or for another submission or base than
// the card holds; each refused by its typed cause.
#[test]
fn a_merge_the_board_does_not_approve_is_refused_by_cause() {
    let stale = ApprovedMerge {
        submission: SubmissionId::from_u128(99),
        ..fixture_merge()
    };
    assert!(matches!(
        to_publish(&approved_board(), &stale, by()),
        Err(MergeUnrecorded::Superseded { .. })
    ));
    let retargeted = ApprovedMerge {
        base: branch("main"),
        ..fixture_merge()
    };
    assert!(matches!(
        to_publish(&approved_board(), &retargeted, by()),
        Err(MergeUnrecorded::Unlinked { .. })
    ));
    let mut revoked = approved_board();
    folded(&mut revoked, &reviewed_as(2, WorkReviewOutcome::Failed));
    assert!(matches!(
        to_publish(&revoked, &fixture_merge(), by()),
        Err(MergeUnrecorded::Unapproved { .. })
    ));
    let mut moved = approved_board();
    folded(&mut moved, &submitted_as(5, 'c', 50));
    assert!(matches!(
        to_publish(&moved, &fixture_merge(), by()),
        Err(MergeUnrecorded::Unapproved { .. })
    ));
    let mut repassed = approved_board();
    folded(&mut repassed, &reviewed_as(2, WorkReviewOutcome::Failed));
    folded(&mut repassed, &reviewed_as(3, WorkReviewOutcome::Passed));
    assert!(
        matches!(
            to_publish(&repassed, &fixture_merge(), by()),
            Err(MergeUnrecorded::Superseded { .. })
        ),
        "the gate's review 1 was revoked; the writer never substitutes today's pass 3"
    );
    let mut relinked = approved_board();
    folded(&mut relinked, &linked_at(8, 50));
    assert!(matches!(
        to_publish(&relinked, &fixture_merge(), by()),
        Err(MergeUnrecorded::Unlinked { .. })
    ));
}

// what this catches: the writer on a real local board publishing for a card its own author reviewed (no independent
// approval), for a base the card does not link, or in a room this identity is not in.
#[tokio::test]
async fn a_real_board_without_an_independent_approval_records_nothing() {
    let home = tempfile::tempdir().expect("test: a home");
    let airc = Arc::new(
        Airc::open_with_wire_root_for_test(home.path(), home.path())
            .await
            .expect("test: a local airc scope"),
    );
    let room = airc
        .join("merge-fact-unapproved")
        .await
        .expect("test: the room");
    let repo = RepoId::new("acme/widgets").expect("test: a repo");
    let card_id = airc
        .create_work_card(CreateWorkCard::new(
            repo.clone(),
            "work with a PR",
            Priority::P1,
        ))
        .await
        .expect("test: the card");
    let claim_id = airc
        .claim_work_card(ClaimWorkCard {
            card_id,
            ttl_ms: 600_000,
        })
        .await
        .expect("test: the claim");
    let submission = SubmissionId::new();
    airc.submit_work_in(
        &room,
        SubmitWork {
            submission_id: submission,
            card_id,
            claim_id,
            instance: "ordinary".into(),
            base_sha: commit('a'),
            head: commit('c'),
            artifact: airc_work::SubmissionArtifact {
                hash: airc_blobs::ContentHash::from_bytes(b"patch"),
                size_bytes: 5,
                mime: Some("text/x-patch".into()),
            },
        },
    )
    .await
    .expect("test: the submission");
    airc.link_card_pull_request(LinkCardPullRequest {
        card_id,
        pull_request: PullRequestRef {
            repo,
            number: 7,
            head: branch("work"),
            base: branch("canary"),
        },
    })
    .await
    .expect("test: the link");
    let merge = ApprovedMerge {
        room: room.channel,
        card_id,
        submission,
        head: commit('c'),
        review: airc_work::WorkReviewId::new(),
        repo: "acme/widgets".into(),
        number: 7,
        base: branch("canary"),
        merged_at_ms: 1_797_818_000_000,
    };
    assert!(matches!(
        airc.record_approved_merge(&merge).await,
        Err(MergeUnrecorded::Unapproved {
            gap: ApprovalGap::NoIndependentReview,
            ..
        })
    ));
    let retargeted = ApprovedMerge {
        base: branch("main"),
        ..merge.clone()
    };
    assert!(matches!(
        airc.record_approved_merge(&retargeted).await,
        Err(MergeUnrecorded::Unlinked { .. })
    ));
    let elsewhere = ApprovedMerge {
        room: RoomId::from_u128(9),
        ..merge.clone()
    };
    assert!(matches!(
        airc.record_approved_merge(&elsewhere).await,
        Err(MergeUnrecorded::RoomNotSubscribed { .. })
    ));
    let board = airc.work_board_in(&room).await.expect("test: the board");
    assert_ne!(
        board.card(card_id).map(|card| card.state),
        Some(airc_work::CardState::Merged),
        "nothing was recorded"
    );
}
