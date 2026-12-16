//! GitHub operations: open a card's pull request, link an open one, relink a successor. Every
//! request runs on the governed production client ([`crate::gh_backend::production_gh_client`])
//! as Interactive work: the operator asked for it, and each call is reserved in the account's
//! shared budget before it is sent (card dec35ec7).

use crate::gh_backend::{production_gh_client, ProductionClientError};
use crate::lease;
use airc_lib::gh::client::{
    GhClient, PrCreateArgs, PrForBranchArgs, PrRefs, PrRefsArgs, PrState, RepoArgs,
};
use airc_lib::gh::governor::GhClass;
use airc_lib::work_repository::configured_base_branch;

/// The governed client these verbs run on.
fn github() -> Result<Box<dyn GhClient>, ProductionClientError> {
    production_gh_client(GhClass::Interactive)
}

/// A pull request's state and branches, read in one request.
async fn read_refs(
    repo: &airc_work::ids::RepoId,
    number: u64,
) -> Result<PrRefs, Box<dyn std::error::Error>> {
    let refs = github()?
        .pr_refs(PrRefsArgs {
            repo: repo.as_str().to_owned(),
            number,
        })
        .await
        .map_err(|refused| format!("pull request #{number} ({}): {refused}", repo.as_str()))?;
    Ok(refs)
}

/// Open and link a PR before the caller advertises Review. Prerequisite failures
/// leave the card in its current state and are returned to the caller.
pub(crate) async fn open_pr_and_link(
    airc: &airc_lib::Airc,
    home: &std::path::Path,
    room: &airc_lib::Room,
    card_id: airc_lib::WorkCardId,
    workspace: Option<&std::path::Path>,
) -> Result<(), Box<dyn std::error::Error>> {
    use airc_work::model::{BranchName, PullRequestRef};

    // The caller resolved this room once; the lookup, the link and the review sibling
    // it spawns all bind to THAT room (#1447 extended to the review-transition path).
    let board = airc.work_board_in(room).await?;
    let card = board
        .card(card_id)
        .ok_or_else(|| format!("card {card_id} not visible in board projection"))?;
    if !opens_pull_request(card) {
        // A review-only card and a card with a linked PR are reviewable as they stand. A card
        // with only a submission still needs its PR: CI and the merger act on the PR, so the
        // submission alone left code cards in Review with nothing to merge (Cormac, 432002f2).
        return Ok(());
    }

    let short = card.card_id.shown();
    let lease_root = lease::lease_root()
        .ok_or_else(|| "HOME/USERPROFILE not set; cannot resolve ~/.airc/worktrees/".to_string())?;
    let canonical = lease_root.join(&short);
    // Card 52bf7370: the canonical `<lease_root>/<short>` path is the default, unchanged.
    // An explicit --workspace replaces it only after it is proven to be THIS card's: the
    // caller holds the card's claim, and the checkout is a governed worktree on the card's
    // branch and repo. The PR metadata, the patch submission and the pushed-head gate below
    // all read this one path; there is no cwd fallback.
    let worktree_path = match workspace {
        None => canonical,
        Some(candidate) => {
            crate::work_commands::resolve_my_active_claim(airc, room, card_id).await?;
            crate::work_commands_git::validate_review_workspace(
                candidate,
                &lease_root,
                &short,
                card.repo.as_str(),
                &canonical,
            )?
        }
    };
    if !worktree_path.exists() {
        return Err(format!(
            "no worktree at {} — claim was made before card d1b2798d shipped, or with --no-lease-required (re-claim from a worktree to get auto-PR on review)",
            worktree_path.display()
        )
        .into());
    }
    let worktree_str = worktree_path.to_string_lossy().to_string();
    let head_branch = crate::work_commands_git::require_pushed_head(&worktree_str)?;

    // gh pr create — pass --title + --body explicitly from the HEAD
    // commit's metadata. `--fill` SOUNDS right but its heuristic
    // sometimes falls back to a slugified branch name as the title
    // (observed live on cards 53698eb9 and ef168afe — branch
    // `53698eb9/agents-md-encode-engineering-staff-not-a` became
    // PR title `53698eb9/agents md encode engineering staff not a`,
    // which stripped the `docs(agents):` prefix the canary-gate's
    // bypass regex needs). Reading the commit subject directly is
    // deterministic and matches what the author actually wrote.
    //
    // Card a4fe899f: `gh` does NOT accept `-C` (that's git's flag).
    // The cwd has to be set via `Command::current_dir(...)` so gh's
    // own repo-resolution (which scans `git remote get-url origin`
    // from cwd) picks the worktree's branch. Without this, gh
    // silently ran against whatever the shell's cwd was at invoke
    // time — usually the wrong repo — and the whole Review-state →
    // PR-link pipeline failed (best-effort warning was swallowed).
    let subject = crate::work_commands_git::git_show_format(&worktree_str, "%s")?;
    let body = crate::work_commands_git::git_show_format(&worktree_str, "%b")?;
    // Card 70e87d33: resolve --base PER REPO. Card 812b5a1b pinned a
    // single global base (rust-rewrite) — correct for airc, but it
    // BROKE every other repo: continuum has no rust-rewrite branch, so
    // `gh pr create --base rust-rewrite` failed, no PullRequestLinked
    // fired, and the merger never saw the PR (flywheel stall on
    // #1469/#1470/#1471). configured_base_branch() returns the repo's
    // pinned integration branch (airc→rust-rewrite, continuum→canary);
    // repos with no override fall back to their actual GitHub default
    // branch. This is deliberately NOT a blanket default-branch switch
    // — that would re-break airc by landing PRs on main.
    let base_branch = match configured_base_branch(&card.repo) {
        Some(base) => base,
        None => {
            github()?
                .repo_default_branch(RepoArgs {
                    repo: card.repo.as_str().to_owned(),
                })
                .await?
        }
    };
    // A retry after the PR was opened but never linked (the link failed, or the process ended
    // between them) finds that PR by its exact head and base and links it; opening a second is
    // refused by GitHub, and before card 4a9fda3f the bare state change that followed parked the
    // card in Review with nothing linked, where nothing could ever resolve it.
    let client = github()?;
    let open = client
        .pr_for_branch(PrForBranchArgs {
            repo: card.repo.as_str().to_owned(),
            head: head_branch.clone(),
            base: base_branch.clone(),
        })
        .await?;
    let (pr_number, pr_url) = match open {
        Some(open) => (open.number, open.url),
        None => {
            let created = client
                .pr_create(PrCreateArgs {
                    repo: card.repo.as_str().to_owned(),
                    head: head_branch.clone(),
                    base: base_branch.clone(),
                    title: subject.trim().to_owned(),
                    body: body.trim().to_owned(),
                })
                .await?;
            (created.number, created.url)
        }
    };

    // The projection records the base the PR was opened against, never the repo's default.
    let pull_request = PullRequestRef {
        repo: card.repo.clone(),
        number: pr_number,
        head: BranchName::new(head_branch)?,
        base: BranchName::new(base_branch.clone())?,
    };
    airc.link_card_pull_request_in(
        room,
        airc_lib::LinkCardPullRequest {
            card_id,
            pull_request,
        },
    )
    .await?;

    println!("pull_request: {pr_url}");

    // THE PR'S PATCH IS ITS SUBMISSION (BigMama, 2026-10-06): Kimi's verdicts on continuum
    // #4825 and #4840 were refused "no submission to review yet", because opening a PR
    // published none. Submitted before the review card spawns, so its reviewer finds a
    // candidate. Best-effort like the PR: a failure warns, never undoes the transition.
    // Errors become text before the await, so no `dyn Error` is held across it.
    let submitted = crate::work_commands_git::pr_patch(&worktree_str, &base_branch)
        .map_err(|e| e.to_string())
        .and_then(|(base, head, patch)| {
            let base = airc_work::GitObjectId::new(base.as_str())
                .map_err(|e| format!("merge-base `{base}`: {e}"))?;
            let head = airc_work::GitObjectId::new(head.as_str())
                .map_err(|e| format!("HEAD `{head}`: {e}"))?;
            Ok((base, head, patch))
        });
    match submitted {
        // A submission already at this head is the PR's: never a second copy of the same patch.
        Ok((_, head, _)) if submitted_at(card, &head) => {}
        Ok((base, head, patch)) => {
            if let Err(error) = crate::work_commands::submit_patch(
                airc,
                home,
                room,
                card_id,
                &patch,
                crate::work_commands::PatchRange { base, head },
                None,
            )
            .await
            {
                eprintln!("airc: submission skipped — {error}");
            }
        }
        Err(error) => eprintln!("airc: submission skipped — {error}"),
    }

    // Card ad7e100b Sub-C: with PR linked, spawn a sibling review
    // card so any peer (other than the author) can claim it and
    // review the diff. Best-effort and idempotent — a spawn failure
    // here must not undo the state transition or the PR link, and
    // re-running `state review` on a card whose review card already
    // exists is a no-op.
    if let Err(error) =
        crate::work_commands::auto_spawn_review_card(airc, room, card_id, &pr_url).await
    {
        eprintln!("airc: review card auto-spawn skipped — {error}");
    }

    Ok(())
}

/// Card 70e87d33 (part b) — retroactively link an ALREADY-OPEN PR to a
/// card by emitting `PullRequestLinked`. The auto-link in
/// `open_pr_and_link` only fires when `airc work state review` itself
/// creates the PR; a PR opened manually (e.g. while the base-default
/// bug blocked the auto path, as on #1471/#1472) has no link, so the
/// merger never picks it up. This closes that gap: `airc work link
/// <card> --pr <n>` reads the PR's real head/base from GitHub and links
/// it, after which the merger's gate sees a linked PR and can merge.
///
/// Idempotent: re-linking a card that already has a PR is a no-op.
pub(crate) async fn link_existing_pr(
    airc: &airc_lib::Airc,
    room: &airc_lib::Room,
    card_id: airc_lib::WorkCardId,
    pr_number: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    use airc_work::model::{BranchName, PullRequestRef};

    let board = airc.work_board_in(room).await?;
    let card = board
        .card(card_id)
        .ok_or_else(|| format!("card {card_id} not visible in room {}'s board", room.name))?;
    if let Some(existing) = &card.pull_request {
        println!(
            "pull_request already linked: card={card_id} pr=#{} ({})",
            existing.number,
            existing.repo.as_str()
        );
        return Ok(());
    }
    let repo = card.repo.clone();

    // Read the PR's actual head, base and state from GitHub, by the card's repo (not the cwd), so
    // this works from anywhere, including a card whose worktree was already cleaned up.
    let refs = read_refs(&repo, pr_number).await?;
    if refs.state != PrState::Open {
        // Linking a closed or merged PR records history, but the merger won't act on it.
        eprintln!(
            "airc: warning — PR #{pr_number} is {:?}, not open",
            refs.state
        );
    }

    let pull_request = PullRequestRef {
        repo,
        number: pr_number,
        head: BranchName::new(refs.head)?,
        base: BranchName::new(refs.base)?,
    };
    airc.link_card_pull_request_in(
        room,
        airc_lib::LinkCardPullRequest {
            card_id,
            pull_request,
        },
    )
    .await?;
    println!("pull_request_linked: card={card_id} pr=#{pr_number}");
    Ok(())
}

/// Card 09fddedd — supersede a card's linked PR with a successor PR.
/// Sibling of [`link_existing_pr`]: same `gh pr view --json` read (no
/// stdout scraping of human output), same explicit `--repo` so it
/// works after the card's worktree is gone.
///
/// Division of labour: this adapter validates the things only the
/// forge knows — the successor PR must EXIST and must target the SAME
/// base branch as the link it supersedes (a relink across bases is a
/// retarget, not a supersede, and would hand the merger a PR landing
/// somewhere the card never promised). Projection-side validation
/// (card exists, currently linked, not terminal, successor differs)
/// lives in `Airc::relink_card_pull_request`, the single emit path.
pub(crate) async fn relink_card_pr(
    airc: &airc_lib::Airc,
    card_id: airc_lib::WorkCardId,
    pr_number: u64,
) -> Result<(), Box<dyn std::error::Error>> {
    use airc_work::model::{BranchName, PullRequestRef};

    let board = airc
        .work_board_complete(airc_lib::WORK_BOARD_PROJECTION_PAGE_SIZE)
        .await?;
    let card = board
        .card(card_id)
        .ok_or_else(|| format!("card {card_id} not visible in board projection"))?;
    let Some(current) = &card.pull_request else {
        return Err(format!(
            "card {card_id} has no linked pull_request to supersede — \
             use `airc work link {card_id} --pr {pr_number}` for the first link"
        )
        .into());
    };
    let repo = card.repo.clone();

    // Read the successor PR's actual head/base/state from GitHub —
    // typed JSON, explicit --repo, never parsed from human output.
    let refs = read_refs(&repo, pr_number).await?;
    if refs.base != current.base.as_str() {
        return Err(format!(
            "refusing to relink card {card_id}: successor PR #{pr_number} targets base {:?} \
             but the superseded PR #{} targets {:?} — a cross-base relink is a retarget, not a \
             supersede; open the successor against the same base first",
            refs.base,
            current.number,
            current.base.as_str()
        )
        .into());
    }
    if refs.state != PrState::Open {
        eprintln!(
            "airc: warning — successor PR #{pr_number} is {:?}, not open",
            refs.state
        );
    }

    let new_pull_request = PullRequestRef {
        repo,
        number: pr_number,
        head: BranchName::new(refs.head)?,
        base: BranchName::new(refs.base)?,
    };
    let superseded = airc
        .relink_card_pull_request(airc_lib::RelinkCardPullRequest {
            card_id,
            new_pull_request,
        })
        .await?;
    println!(
        "pull_request_relinked: card={card_id} old=#{} new=#{pr_number}",
        superseded.number
    );
    Ok(())
}

/// Whether moving `card` to Review opens (or finds) its pull request. A review-only card and a
/// card whose PR is linked are reviewable as they stand; every other card is code whose PR CI
/// and the merger act on, so a submission alone never stands in for it.
fn opens_pull_request(card: &airc_work::WorkCard) -> bool {
    card.reviews.is_none() && card.pull_request.is_none()
}

/// Whether `card` already holds a submission ending at `head`: the PR's own patch, never sent twice.
fn submitted_at(card: &airc_work::WorkCard, head: &airc_work::GitObjectId) -> bool {
    card.submissions
        .iter()
        .any(|submitted| submitted.head.commit() == Some(head))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code_card() -> airc_work::WorkCard {
        airc_work::WorkCard {
            submissions: Vec::new(),
            last_submission_rejection: None,
            card_id: airc_work::WorkCardId::from_uuid(uuid::Uuid::from_u128(2)),
            repo: airc_work::RepoId::new("CambrianTech/continuum").expect("test repo"),
            title: "step 0a".to_string(),
            body: None,
            priority: airc_work::Priority::P1,
            lane_id: None,
            state: airc_work::CardState::Claimed,
            owner: None,
            claim_id: None,
            claim_provenance: None,
            claim_expires_at_ms: None,
            last_heartbeat_at_ms: None,
            pull_request: None,
            created_by: airc_core::PeerId::from_uuid(uuid::Uuid::from_u128(10)),
            created_at_ms: 0,
            updated_at_ms: 0,
            reviews: None,
        }
    }

    fn submission_at(head: &airc_work::GitObjectId) -> airc_work::WorkSubmission {
        airc_work::WorkSubmission {
            submission_id: airc_work::SubmissionId::from_u128(1),
            card_id: airc_work::WorkCardId::from_uuid(uuid::Uuid::from_u128(2)),
            claim_id: airc_work::ClaimId::from_uuid(uuid::Uuid::from_u128(3)),
            instance: "CambrianTech/continuum".into(),
            base_sha: airc_work::GitObjectId::new("a".repeat(40)).expect("test sha"),
            head: airc_work::SubmissionHead::At(head.clone()),
            artifact: airc_blobs::MediaRef {
                hash: airc_blobs::ContentHash::from_bytes(b"patch"),
                size_bytes: 5,
                mime: None,
            },
            publisher: airc_core::PeerId::from_uuid(uuid::Uuid::from_u128(10)),
            submitted_at_ms: 1,
        }
    }

    // what this catches (Cormac, card 432002f2): a code card submitted before `state review` moved
    // to Review with no PR, so CI and the merger had nothing to act on. A submission never stands in
    // for the PR; only a linked PR or a review-only card skips opening one, and the PR's patch is not
    // submitted a second time when a submission already ends at its head.
    #[test]
    fn a_submitted_code_card_still_opens_its_pull_request_without_a_second_submission() {
        let head = airc_work::GitObjectId::new("b".repeat(40)).expect("test sha");
        let mut card = code_card();
        card.submissions.push(submission_at(&head));
        assert!(opens_pull_request(&card), "a submission is not a PR");
        assert!(
            submitted_at(&card, &head),
            "the PR's patch is already its submission"
        );
        let later = airc_work::GitObjectId::new("c".repeat(40)).expect("test sha");
        assert!(!submitted_at(&card, &later), "a newer head is submitted");

        card.pull_request = Some(airc_work::model::PullRequestRef {
            repo: airc_work::RepoId::new("CambrianTech/continuum").expect("test repo"),
            number: 6297,
            head: airc_work::model::BranchName::new("432002f2/schema").expect("test head"),
            base: airc_work::model::BranchName::new("canary").expect("test base"),
        });
        assert!(
            !opens_pull_request(&card),
            "a linked PR is reviewable as it stands"
        );
    }
}
