//! Retiring the checkout of a card the board shows finished: the decision, the removal and the
//! record, as one step under the card's lifecycle lock (the caller holds it).
//!
//! Before anything is removed:
//! - the card is resolved to exactly one card on the boards read under the lock. None, or more
//!   than one, retains the checkout: a card id found on two boards names no one card;
//! - that card is Merged or Closed;
//! - the checkout's own stamp, if it has one, names this card and this card's repository. An
//!   unreadable stamp or one naming another card or repository retains the checkout: a path under
//!   the managed root is not proof of whose checkout it is. A checkout with no allocation
//!   evidence is retained too: nothing binds it to any card, and a deleted evidence ref must not
//!   make another card's checkout removable. Valid evidence from before stamps names a
//!   repository and a branch and no card: the repository must be the card's, the branch must be
//!   the head of the card's pull request, a card with no pull request retains it (only the path
//!   would bind them), and the retirement leaves no record.
//!
//! After the removal the retirement is put on record ([`crate::retirement_record`]).

use std::path::{Path, PathBuf};

use airc_lib::checkout_retirement::{self, CheckoutIdentity, Retired, Stamped};
use airc_work::{CardState, RepoId, WorkCard, WorkCardId};

use crate::retirement_record;
use crate::worktree_retirement::{self, Retirement};

/// Why a checkout was left in place, decided before anything was removed.
#[derive(Debug, thiserror::Error)]
pub(crate) enum Retained {
    #[error("{0} is on no subscribed board; retained")]
    NotOnBoard(WorkCardId),
    #[error("{card} is on {boards} boards, so it names no one card; retained")]
    Ambiguous { card: WorkCardId, boards: usize },
    #[error("{0} is no longer Merged or Closed on the board; retained")]
    NotTerminal(WorkCardId),
    #[error("the checkout's allocation evidence is unreadable ({0}); retained")]
    Unidentified(String),
    #[error(
        "the checkout carries no allocation evidence, so nothing binds it to a card; retained"
    )]
    NoEvidence,
    #[error("the checkout was allocated for {allocated}, not {repo}; retained")]
    AnotherRepository { allocated: RepoId, repo: RepoId },
    #[error(
        "the checkout predates instance stamps and the card has no pull request, so only its path binds it to the card; retained"
    )]
    LegacyUnbound,
    #[error("the checkout was allocated on {allocated}, not the card's pull request head {head}; retained")]
    AnotherBranch { allocated: String, head: String },
    #[error(
        "the checkout is stamped for {} card {}, not {repo} card {card}; retained",
        .stamped.repo, .stamped.card
    )]
    NotThisCards {
        stamped: CheckoutIdentity,
        repo: RepoId,
        card: WorkCardId,
    },
}

/// The one card `found` names, if it is finished.
fn terminal(card_id: WorkCardId, mut found: Vec<WorkCard>) -> Result<WorkCard, Retained> {
    let card = match (found.pop(), found.len()) {
        (None, _) => return Err(Retained::NotOnBoard(card_id)),
        (Some(card), 0) => card,
        (Some(_), others) => {
            return Err(Retained::Ambiguous {
                card: card_id,
                boards: others + 1,
            })
        }
    };
    match card.state {
        CardState::Merged | CardState::Closed => Ok(card),
        _ => Err(Retained::NotTerminal(card_id)),
    }
}

/// The identity to record for the checkout at `path`, once its own evidence binds it to `card`
/// as far as that evidence goes. `None`: legacy evidence, which names the card's repository and
/// no instance to record under.
fn bound_to(path: &Path, card: &WorkCard) -> Result<Option<CheckoutIdentity>, Retained> {
    match checkout_retirement::identity_of(path).map_err(Retained::Unidentified)? {
        // Location under the managed root and git recoverability are not custody: without
        // evidence nothing says this is the card's checkout, and deleting the evidence must
        // never make another card's checkout removable.
        Stamped::NoEvidence => Err(Retained::NoEvidence),
        Stamped::Legacy { repo, .. } if repo != card.repo => Err(Retained::AnotherRepository {
            allocated: repo,
            repo: card.repo.clone(),
        }),
        // The card's pull request, when it has one, names the branch its work was on: a legacy
        // checkout allocated on another branch is another card's work at this card's path.
        Stamped::Legacy { branch, .. } => match &card.pull_request {
            // No pull request: the path alone would decide whose checkout this is.
            None => Err(Retained::LegacyUnbound),
            Some(pr) if pr.head.as_str() != branch => Err(Retained::AnotherBranch {
                allocated: branch,
                head: pr.head.as_str().to_owned(),
            }),
            Some(_) => Ok(None),
        },
        Stamped::Identified(identity)
            if (identity.card, &identity.repo) == (card.card_id, &card.repo) =>
        {
            Ok(Some(identity))
        }
        Stamped::Identified(stamped) => Err(Retained::NotThisCards {
            stamped,
            repo: card.repo.clone(),
            card: card.card_id,
        }),
    }
}

/// Retire `card_id`'s checkout at `path` under `root`. `found` is every card with that id on the
/// boards the caller read while holding the card's lifecycle lock, which it holds until this
/// returns. `ledger` is the machine's store the session holds open.
pub(crate) async fn retire(
    ledger: &dyn airc_store::EventStore,
    card_id: WorkCardId,
    found: Vec<WorkCard>,
    path: PathBuf,
    root: PathBuf,
    at_ms: u64,
) -> Result<Retirement, Box<dyn std::error::Error>> {
    let card = terminal(card_id, found)?;
    let claim = card.claim_id;
    // Blocking git and directory removal run on the blocking pool, never the daemon's runtime
    // (Cormac on #1694). The stamp is read while the checkout still exists: once it is removed
    // there is nothing to read it from, and it is never reconstructed from the path.
    let (identity, mut retirement) = tokio::task::spawn_blocking(
        move || -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
            let identity = bound_to(&path, &card)?;
            Ok((identity, worktree_retirement::retire(&path, &root)?))
        },
    )
    .await?
    .map_err(|retained| retained as Box<dyn std::error::Error>)?;
    retirement.record = match identity {
        None => retirement_record::Record::Unstamped,
        Some(identity) => {
            let retired = Retired {
                identity,
                claim,
                retained_branch: retirement.retained_branch.clone(),
                at_ms,
            };
            retirement_record::write(ledger, retired).await
        }
    };
    Ok(retirement)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::retirement_record::Record;
    use airc_core::PeerId;
    use airc_lib::work_worktree::{ensure_worktree, WorktreeSpec, CREATION_BASE_REF};
    use airc_work::{ClaimId, Priority};

    /// A card's checkout made by the real allocator in a managed root of its own, with the
    /// repository it is a worktree of and an airc home whose machine store takes the records.
    struct Checkout {
        _temp: tempfile::TempDir,
        home: PathBuf,
        repo_dir: PathBuf,
        root: PathBuf,
        path: PathBuf,
        repo: RepoId,
        card: WorkCardId,
        /// The machine's store, opened once as a session holds it.
        ledger: airc_store::SqliteEventStore,
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        worktree_retirement::git(dir, args).unwrap()
    }

    impl Checkout {
        async fn new() -> Self {
            airc_lib::store_admission::install();
            let temp = tempfile::tempdir().unwrap();
            let (home, repo_dir) = (temp.path().join("home"), temp.path().join("repo"));
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&repo_dir).unwrap();
            git(&repo_dir, &["init", "-b", "main"]);
            git(&repo_dir, &["config", "user.email", "fixture@example.test"]);
            git(&repo_dir, &["config", "user.name", "Fixture"]);
            git(&repo_dir, &["commit", "--allow-empty", "-m", "base"]);
            git(
                &repo_dir,
                &["update-ref", "refs/remotes/origin/canary", "HEAD"],
            );
            let ledger = airc_lib::machine_account_home(&home).join("events.sqlite");
            let mut checkout = Self {
                root: home.join(".airc").join("worktrees"),
                path: PathBuf::new(),
                _temp: temp,
                home,
                repo_dir,
                repo: RepoId::new("Example/repo").unwrap(),
                card: WorkCardId::from_uuid(uuid::Uuid::now_v7()),
                ledger: airc_store::SqliteEventStore::open_path(&ledger)
                    .await
                    .unwrap(),
            };
            checkout.path = checkout.claim();
            checkout
        }

        /// What a claim does to the checkout: create it, or reuse the one that is there.
        fn claim(&self) -> PathBuf {
            let _home = crate::test_env::home_env_guard();
            temp_env::with_var("HOME", Some(&self.home), || {
                ensure_worktree(&WorktreeSpec {
                    card_id: self.card,
                    repo: &self.repo,
                    clone_path: &self.repo_dir,
                    branch: "fixture/fix",
                    start_point: Some("main"),
                })
                .unwrap()
                .path()
                .to_owned()
            })
        }

        fn card(&self, state: CardState) -> WorkCard {
            WorkCard {
                submissions: Vec::new(),
                last_submission_rejection: None,
                card_id: self.card,
                repo: self.repo.clone(),
                title: "fixture".to_string(),
                body: None,
                priority: Priority::P1,
                lane_id: None,
                state,
                owner: None,
                claim_id: None,
                claim_provenance: None,
                claim_expires_at_ms: None,
                last_heartbeat_at_ms: None,
                pull_request: None,
                created_by: PeerId::new(),
                created_at_ms: 1,
                updated_at_ms: 1,
                reviews: None,
            }
        }

        fn stamp(&self) -> CheckoutIdentity {
            match checkout_retirement::identity_of(&self.path).unwrap() {
                Stamped::Identified(identity) => identity,
                other => panic!("the allocator stamps a new checkout: {other:?}"),
            }
        }

        async fn retire(
            &self,
            card_id: WorkCardId,
            found: Vec<WorkCard>,
        ) -> Result<Retirement, Box<dyn std::error::Error>> {
            super::retire(
                &self.ledger,
                card_id,
                found,
                self.path.clone(),
                self.root.clone(),
                7,
            )
            .await
        }

        async fn recorded(
            &self,
            instance: checkout_retirement::CheckoutIdentity,
        ) -> Option<airc_store::StoredCheckoutRetirement> {
            checkout_retirement::retirement_of(&self.ledger, instance.instance)
                .await
                .unwrap()
        }
    }

    // what this catches (Codex on airc #1766): a checkout removed on a path alone. Every reason
    // to retain is decided before removal: the card on no board, on two boards, not finished, a
    // checkout stamped for another card or another repository, and a stamp that cannot be read.
    // Each leaves the checkout in place and no row.
    #[tokio::test]
    async fn a_checkout_that_is_not_provably_this_finished_cards_is_retained_and_unrecorded() {
        let f = Checkout::new().await;
        let stamp = f.stamp();
        let done = || f.card(CardState::Merged);
        let other = WorkCardId::from_uuid(uuid::Uuid::now_v7());
        let elsewhere = WorkCard {
            repo: RepoId::new("Example/other").unwrap(),
            ..done()
        };
        let cases: Vec<(WorkCardId, Vec<WorkCard>, &str)> = vec![
            (f.card, vec![], "on no subscribed board"),
            (f.card, vec![done(), done()], "on 2 boards"),
            (f.card, vec![f.card(CardState::Claimed)], "no longer Merged"),
            (
                other,
                vec![WorkCard {
                    card_id: other,
                    ..done()
                }],
                "is stamped for",
            ),
            (f.card, vec![elsewhere], "is stamped for"),
        ];
        for (card_id, found, why) in cases {
            let refused = f.retire(card_id, found).await.unwrap_err();
            assert!(refused.to_string().contains(why), "{why}: {refused}");
            assert!(f.path.exists(), "{why}: the checkout stays");
        }

        let base = git(&f.path, &["rev-parse", CREATION_BASE_REF]);
        git(&f.path, &["commit", "--allow-empty", "-m", "moved"]);
        git(&f.path, &["update-ref", CREATION_BASE_REF, "HEAD"]);
        let refused = f.retire(f.card, vec![done()]).await.unwrap_err();
        assert!(refused.to_string().contains("unreadable"), "{refused}");
        assert!(f.path.exists(), "an unreadable stamp retains the checkout");
        git(&f.path, &["update-ref", CREATION_BASE_REF, &base]);
        assert_eq!(f.recorded(stamp).await, None, "and nothing was recorded");
    }

    // what this catches: the record must name the checkout that was removed. A re-claim reuses
    // the checkout, so its instance is the one minted at creation while the claim is the one the
    // finished card shows; a retirement that removes the checkout and keeps its branch is still
    // a retirement and is recorded with that diagnostic.
    #[tokio::test]
    async fn a_reclaimed_checkout_is_recorded_under_its_first_instance_with_its_kept_branch() {
        let f = Checkout::new().await;
        let stamp = f.stamp();
        assert_eq!(f.claim(), f.path, "a re-claim reuses the checkout");
        assert_eq!(f.stamp(), stamp, "and its stamp");
        // Squash-merged work: the tree is removable, the branch is not provably merged.
        std::fs::write(f.path.join("change"), "fix").unwrap();
        git(&f.path, &["add", "change"]);
        git(&f.path, &["commit", "-m", "original fix"]);
        git(&f.repo_dir, &["merge", "--squash", "fixture/fix"]);
        git(&f.repo_dir, &["commit", "-m", "squashed fix"]);
        git(
            &f.repo_dir,
            &["update-ref", "refs/remotes/origin/canary", "HEAD"],
        );
        let claim = ClaimId::from_uuid(uuid::Uuid::now_v7());
        let done = WorkCard {
            claim_id: Some(claim),
            ..f.card(CardState::Merged)
        };

        let outcome = f.retire(f.card, vec![done]).await.unwrap();
        assert!(!f.path.exists(), "removed");
        assert!(
            matches!(outcome.record, Record::Recorded),
            "{:?}",
            outcome.record
        );
        let kept = outcome.retained_branch.expect("the branch is kept");
        let row = f.recorded(stamp).await.expect("recorded");
        assert_eq!(
            (row.repo.as_str(), row.card, row.claim, row.retired_at_ms),
            ("Example/repo", f.card.as_uuid(), Some(claim.as_uuid()), 7)
        );
        assert_eq!(row.retained_branch, Some(kept));
    }

    // what this catches (Codex on #1766): deleting a checkout's evidence making it removable.
    // Another card's clean, pushed checkout with its allocation ref removed sits at a path under
    // the managed root and passes every git proof; nothing binds it to the finished card, so it
    // survives and no row is written. Valid legacy evidence is a different fact: it retires only
    // for a card of the repository it names, and leaves no row.
    #[tokio::test]
    async fn no_evidence_is_retained_and_legacy_evidence_binds_only_by_its_repository() {
        use airc_lib::work_worktree::ALLOCATION_REF;
        let theirs = Checkout::new().await;
        let stamp = theirs.stamp();
        git(&theirs.path, &["update-ref", "-d", ALLOCATION_REF]);
        assert_eq!(
            checkout_retirement::identity_of(&theirs.path).unwrap(),
            Stamped::NoEvidence
        );
        let mine = WorkCardId::from_uuid(uuid::Uuid::now_v7());
        for card in [mine, theirs.card] {
            let done = WorkCard {
                card_id: card,
                ..theirs.card(CardState::Merged)
            };
            let refused = theirs.retire(card, vec![done]).await.unwrap_err();
            assert!(
                refused.to_string().contains("no allocation evidence"),
                "{refused}"
            );
            assert!(theirs.path.exists(), "the checkout survives");
        }
        assert_eq!(theirs.recorded(stamp).await, None);

        let legacy = Checkout::new().await;
        let stamp = legacy.stamp();
        let evidence = git(&legacy.path, &["cat-file", "blob", ALLOCATION_REF]);
        let mut fields: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        fields.as_object_mut().unwrap().remove("checkout").unwrap();
        let blob = legacy.home.join("legacy-evidence");
        std::fs::write(&blob, fields.to_string()).unwrap();
        let object = git(&legacy.path, &["hash-object", "-w", blob.to_str().unwrap()]);
        git(&legacy.path, &["update-ref", ALLOCATION_REF, &object]);
        assert_eq!(
            checkout_retirement::identity_of(&legacy.path).unwrap(),
            Stamped::Legacy {
                repo: legacy.repo.clone(),
                branch: "fixture/fix".to_owned(),
            }
        );
        let elsewhere = WorkCard {
            repo: RepoId::new("Example/other").unwrap(),
            ..legacy.card(CardState::Merged)
        };
        let refused = legacy
            .retire(legacy.card, vec![elsewhere])
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("allocated for Example/repo"),
            "{refused}"
        );
        assert!(legacy.path.exists());
        // The finished card has no pull request: nothing but the path binds them.
        let unbound = vec![legacy.card(CardState::Closed)];
        let refused = legacy.retire(legacy.card, unbound).await.unwrap_err();
        assert!(
            refused.to_string().contains("only its path binds"),
            "{refused}"
        );
        assert!(legacy.path.exists());
        // Same repository, another card's work: the finished card's pull request is on another
        // branch than the one this checkout was allocated on.
        let pr = |head: &str| {
            Some(airc_work::model::PullRequestRef {
                repo: legacy.repo.clone(),
                number: 1,
                head: airc_work::model::BranchName::new(head).unwrap(),
                base: airc_work::model::BranchName::new("canary").unwrap(),
            })
        };
        let wrong_card = WorkCard {
            pull_request: pr("other/work"),
            ..legacy.card(CardState::Merged)
        };
        let refused = legacy
            .retire(legacy.card, vec![wrong_card])
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("allocated on fixture/fix"),
            "{refused}"
        );
        assert!(legacy.path.exists());
        let done = vec![WorkCard {
            pull_request: pr("fixture/fix"),
            ..legacy.card(CardState::Merged)
        }];
        let outcome = legacy.retire(legacy.card, done).await.unwrap();
        assert!(
            matches!(outcome.record, Record::Unstamped),
            "{:?}",
            outcome.record
        );
        assert!(!legacy.path.exists());
        assert_eq!(legacy.recorded(stamp).await, None);
    }

    // what this catches (Codex on continuum 8f4d85b9): the record write refused after the
    // checkout is already gone. The retirement still succeeded, reports REMOVED BUT UNRECORDED
    // through its typed outcome, and the store holds no row for this retirement.
    #[tokio::test]
    async fn a_record_write_refused_after_removal_is_removed_but_unrecorded() {
        let f = Checkout::new().await;
        let stamp = f.stamp();
        // The machine's store already holds this instance as another card's retirement.
        let another = WorkCardId::from_uuid(uuid::Uuid::now_v7());
        let earlier = Retired {
            identity: CheckoutIdentity {
                card: another,
                ..stamp.clone()
            },
            claim: None,
            retained_branch: None,
            at_ms: 1,
        };
        checkout_retirement::record(&f.ledger, earlier)
            .await
            .unwrap();

        let outcome = f
            .retire(f.card, vec![f.card(CardState::Closed)])
            .await
            .unwrap();
        assert!(!f.path.exists(), "removed");
        assert!(
            matches!(
                outcome.record,
                Record::Unrecorded(checkout_retirement::Unrecorded::Conflicting(_))
            ),
            "{:?}",
            outcome.record
        );
        let row = f.recorded(stamp).await.expect("the earlier row");
        assert_eq!(row.card, another.as_uuid(), "is untouched");
    }
}
