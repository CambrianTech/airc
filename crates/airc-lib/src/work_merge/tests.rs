use std::sync::Arc;

use airc_work::{GitObjectId, PullRequestRef, RepoId};

use super::*;
use crate::{ClaimWorkCard, CreateWorkCard, LinkCardPullRequest, Priority, Room, SubmitWork};

/// A card on a real local board, claimed, submitted at head `c…`, and linked to acme/widgets#7 into `canary`, with the
/// merge a passing review of that submission approves.
struct Linked {
    _home: tempfile::TempDir,
    airc: Arc<Airc>,
    room: Room,
    merge: ApprovedMerge,
}

fn branch(name: &str) -> BranchName {
    BranchName::new(name).expect("test: a branch")
}

async fn linked_and_approved(name: &str) -> Linked {
    let home = tempfile::tempdir().expect("test: a home");
    let airc = Arc::new(
        Airc::open_with_wire_root_for_test(home.path(), home.path())
            .await
            .expect("test: a local airc scope"),
    );
    let room = airc.join(name).await.expect("test: the room");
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
    let head = GitObjectId::new("c".repeat(40)).expect("test: a commit");
    let artifact = airc_work::SubmissionArtifact {
        hash: airc_blobs::ContentHash::from_bytes(b"patch"),
        size_bytes: 5,
        mime: Some("text/x-patch".into()),
    };
    let base_sha = GitObjectId::new("a".repeat(40)).expect("test: a commit");
    airc.submit_work_in(
        &room,
        SubmitWork {
            submission_id: submission,
            card_id,
            claim_id,
            instance: "ordinary".into(),
            base_sha,
            head: head.clone(),
            artifact,
        },
    )
    .await
    .expect("test: the submission");
    let pull_request = PullRequestRef {
        repo,
        number: 7,
        head: branch("work"),
        base: branch("canary"),
    };
    airc.link_card_pull_request(LinkCardPullRequest {
        card_id,
        pull_request,
    })
    .await
    .expect("test: the link");
    let merge = ApprovedMerge {
        room: room.channel,
        card_id,
        submission,
        head,
        repo: "acme/widgets".into(),
        number: 7,
        base: branch("canary"),
        merged_at_ms: 1_797_818_000_000,
    };
    Linked {
        _home: home,
        airc,
        room,
        merge,
    }
}

async fn reads_merged(linked: &Linked) -> bool {
    let board = linked
        .airc
        .work_board_in(&linked.room)
        .await
        .expect("test: the board");
    board
        .card(linked.merge.card_id)
        .is_some_and(|card| card.state == CardState::Merged)
}

// what this catches (Codex on continuum#6498): two asks to record one merge at once (a repeated merge command, two
// sessions of one identity) each reading the card unmerged and each publishing the fact.
#[tokio::test]
async fn asks_at_once_publish_one_merge_fact() {
    let linked = linked_and_approved("merge-fact-once").await;
    let asks =
        futures::future::join_all((0..4).map(|_| linked.airc.record_approved_merge(&linked.merge)))
            .await;
    let recorded = asks
        .iter()
        .filter(|ask| matches!(ask, Ok(MergeRecorded::Recorded)))
        .count();
    let already = asks
        .iter()
        .filter(|ask| matches!(ask, Ok(MergeRecorded::AlreadyRecorded)))
        .count();
    assert_eq!((recorded, already), (1, 3), "{asks:?}");
    assert!(reads_merged(&linked).await);
}

// what this catches (Codex on continuum#6498): a merge recorded on a card that is no longer the work it approved (a
// newer submission landed while GitHub merged, the link retargeted to another branch), or in a room this identity is
// not in; and a stale approval answered "already recorded" because the card merged for other work.
#[tokio::test]
async fn a_card_that_changed_since_its_approval_records_nothing() {
    let linked = linked_and_approved("merge-fact-changed").await;
    let stale = ApprovedMerge {
        submission: SubmissionId::new(),
        ..linked.merge.clone()
    };
    assert!(matches!(
        linked.airc.record_approved_merge(&stale).await,
        Err(MergeUnrecorded::Superseded { .. })
    ));
    let retargeted = ApprovedMerge {
        base: branch("main"),
        ..linked.merge.clone()
    };
    assert!(matches!(
        linked.airc.record_approved_merge(&retargeted).await,
        Err(MergeUnrecorded::Unlinked { .. })
    ));
    let elsewhere = ApprovedMerge {
        room: RoomId::from_u128(9),
        ..linked.merge.clone()
    };
    assert!(matches!(
        linked.airc.record_approved_merge(&elsewhere).await,
        Err(MergeUnrecorded::RoomNotSubscribed { .. })
    ));
    assert!(!reads_merged(&linked).await, "nothing was recorded");

    assert!(matches!(
        linked.airc.record_approved_merge(&linked.merge).await,
        Ok(MergeRecorded::Recorded)
    ));
    let refused = linked.airc.record_approved_merge(&stale).await;
    assert!(
        matches!(refused, Err(MergeUnrecorded::Superseded { .. })),
        "a stale approval is refused, never told already recorded: {refused:?}"
    );
}
