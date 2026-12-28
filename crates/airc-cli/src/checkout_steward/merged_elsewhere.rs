//! A card in Review whose pull request was merged by something other than airc's own merge.
//!
//! `airc work merge` records the merge on the board and retires the checkout. A pull request
//! merged on GitHub's page, or by a raw `gh pr merge`, tells the board nothing: the card stays in
//! Review and its checkout stays on disk for good (the M5, 2026-12-28: 31 of 107 Review cards
//! with a linked pull request were already merged). At its start the steward asks GitHub once per
//! repository which of those pull requests are merged, and settles each card whose latest
//! submission is the commit that was merged, through the one helper every merge site uses.
//!
//! A pull request closed without merging settles nothing (it may be reworked or superseded), and
//! neither does one merged at a head the card never submitted, or one GitHub did not answer for.

use std::collections::BTreeMap;

use airc_lib::gh::client::{GhClient, MergedPr, PrsMergedArgs};
use airc_lib::Airc;
use airc_work::event::SeenSubmission;
use airc_work::model::{CardState, PullRequestRef, WorkCard};

/// A card the board should show Merged.
#[derive(Debug, PartialEq, Eq)]
struct Settled {
    card: airc_lib::WorkCardId,
    pull_request: PullRequestRef,
    merged_at_ms: u64,
    /// The submission the merged commit was matched to. It travels in the merged event, and the
    /// board's fold refuses the merge if the card has moved past it by then: the cards here were
    /// read before GitHub was asked, and a card can be resubmitted or relinked meanwhile.
    seen: SeenSubmission,
}

/// The pull request a Review card waits on, and its latest submission with the commit it ends at.
fn waiting(card: &WorkCard) -> Option<(&PullRequestRef, SeenSubmission)> {
    if card.state != CardState::Review {
        return None;
    }
    let latest = card.latest_submission()?;
    let seen = SeenSubmission {
        submission_id: latest.submission_id,
        head: latest.head.commit()?.clone(),
    };
    Some((card.pull_request.as_ref()?, seen))
}

/// The pull request numbers to ask about, by repository.
fn asked(cards: &[WorkCard]) -> BTreeMap<String, Vec<u64>> {
    let mut by_repo: BTreeMap<String, Vec<u64>> = BTreeMap::new();
    for (pull_request, _) in cards.iter().filter_map(waiting) {
        by_repo
            .entry(pull_request.repo.as_str().to_string())
            .or_default()
            .push(pull_request.number);
    }
    // Two cards on one pull request ask once: an alias may appear once in the document.
    for numbers in by_repo.values_mut() {
        numbers.sort_unstable();
        numbers.dedup();
    }
    by_repo
}

/// The cards of `repo` that `merged` settles: merged at the commit the card last submitted.
fn settled(cards: &[WorkCard], repo: &str, merged: &[MergedPr]) -> Vec<Settled> {
    cards
        .iter()
        .filter_map(|card| {
            let (pull_request, seen) = waiting(card)?;
            let fact = merged.iter().find(|fact| {
                pull_request.repo.as_str() == repo
                    && fact.number == pull_request.number
                    && fact.head_sha == seen.head.as_str()
            })?;
            Some(Settled {
                card: card.card_id,
                pull_request: pull_request.clone(),
                merged_at_ms: fact.merged_at_ms,
                seen,
            })
        })
        .collect()
}

/// Settle every followed room's Review cards whose pull request is already merged: one request
/// per repository for the whole node, however many rooms hold its cards. A repository GitHub
/// could not be asked about is said and left as it is: its cards are asked again at the next start.
pub(super) async fn settle(
    airc: &Airc,
    gh: &dyn GhClient,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut rooms = Vec::new();
    for subscription in airc.subscriptions().await? {
        let room = subscription.as_room();
        let cards = airc.work_board_in(&room).await?.snapshot().cards;
        rooms.push((room, cards));
    }
    let every_card: Vec<WorkCard> = rooms
        .iter()
        .flat_map(|(_, cards)| cards.iter().cloned())
        .collect();
    for (repo, numbers) in asked(&every_card) {
        let args = PrsMergedArgs {
            repo: repo.clone(),
            numbers,
        };
        let merged = match gh.prs_merged(args).await {
            Ok(merged) => merged,
            Err(error) => {
                eprintln!("airc daemon: checkout steward could not ask which pull requests of {repo} are merged: {error}");
                continue;
            }
        };
        for (room, cards) in &rooms {
            for settled in settled(cards, &repo, &merged) {
                let (card, number) = (settled.card, settled.pull_request.number);
                let marked = crate::work_commands::mark_merged_and_reclaim(
                    airc,
                    room,
                    card,
                    settled.pull_request,
                    settled.merged_at_ms,
                    Some(settled.seen),
                )
                .await;
                match marked {
                    Ok(()) => eprintln!("airc daemon: checkout steward recorded {repo}#{number} merged outside airc for card {card}"),
                    Err(error) => eprintln!("airc daemon: checkout steward could not settle card {card} ({repo}#{number}): {error}"),
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(digit: char) -> airc_work::GitObjectId {
        airc_work::GitObjectId::new(digit.to_string().repeat(40)).unwrap()
    }

    fn id(n: u128) -> airc_lib::WorkCardId {
        airc_lib::WorkCardId::from_uuid(uuid::Uuid::from_u128(n))
    }

    /// Card `n` in `state`, linked to pull request `pr` of octo/repo, its one submission ending at `submitted`.
    fn card(n: u128, state: CardState, pr: Option<u64>, submitted: Option<char>) -> WorkCard {
        let peer = airc_core::PeerId::from_uuid(uuid::Uuid::from_u128(9));
        let repo = airc_work::RepoId::new("octo/repo").unwrap();
        WorkCard {
            card_id: id(n),
            repo: repo.clone(),
            title: "a card".into(),
            body: None,
            priority: airc_work::model::Priority::P2,
            lane_id: None,
            state,
            owner: None,
            claim_id: None,
            claim_provenance: None,
            claim_expires_at_ms: None,
            last_heartbeat_at_ms: None,
            pull_request: pr.map(|number| PullRequestRef {
                repo,
                number,
                head: airc_work::model::BranchName::new("work").unwrap(),
                base: airc_work::model::BranchName::new("canary").unwrap(),
            }),
            created_by: peer,
            created_at_ms: 0,
            updated_at_ms: 0,
            reviews: None,
            submissions: vec![airc_work::event::WorkSubmission {
                submission_id: airc_work::SubmissionId::from_u128(n),
                card_id: id(n),
                claim_id: airc_work::ClaimId::from_uuid(uuid::Uuid::from_u128(3)),
                instance: "repo".into(),
                base_sha: sha('a'),
                head: match submitted {
                    Some(digit) => airc_work::SubmissionHead::At(sha(digit)),
                    None => airc_work::SubmissionHead::Unrecorded,
                },
                artifact: airc_blobs::MediaRef {
                    hash: airc_blobs::ContentHash::from_bytes(b"patch"),
                    size_bytes: 5,
                    mime: None,
                },
                publisher: peer,
                submitted_at_ms: 1,
            }],
            last_submission_rejection: None,
        }
    }

    fn merged(number: u64, head: char) -> MergedPr {
        MergedPr {
            number,
            head_sha: head.to_string().repeat(40),
            merged_at_ms: 7,
        }
    }

    // what this catches: a card settled as Merged on evidence that does not cover it (a merge at a
    // commit it never submitted, another repository's pull request of the same number, a card no
    // longer in Review), and a card left in Review for good although its submitted commit merged
    // (the M5 2026-12-28: 31 such cards, each keeping a checkout).
    #[test]
    fn only_a_review_card_merged_at_its_submitted_commit_is_settled() {
        let cards = [
            card(1, CardState::Review, Some(11), Some('b')),
            card(2, CardState::Review, Some(12), Some('b')),
            card(3, CardState::Review, Some(13), Some('b')),
            card(4, CardState::Claimed, Some(14), Some('b')),
            card(5, CardState::Review, Some(15), None),
            card(6, CardState::Review, None, Some('b')),
            card(7, CardState::Review, Some(11), Some('c')),
        ];
        assert_eq!(
            asked(&cards),
            BTreeMap::from([("octo/repo".to_string(), vec![11, 12, 13])]),
            "only a Review card with a pull request and a recorded head is asked about, each pull request once"
        );
        // 12 merged at another commit; 13 is not reported merged; 14 and 15 were never asked.
        let reported = [
            merged(11, 'b'),
            merged(12, 'c'),
            merged(14, 'b'),
            merged(15, 'b'),
        ];
        let settled_here: Vec<_> = settled(&cards, "octo/repo", &reported)
            .into_iter()
            .map(|settled| {
                (
                    settled.card,
                    settled.pull_request.number,
                    settled.merged_at_ms,
                )
            })
            .collect();
        assert_eq!(settled_here, [(id(1), 11, 7)]);
        assert!(
            settled(&cards, "other/repo", &reported).is_empty(),
            "another repository's numbers settle nothing here"
        );
    }
}
