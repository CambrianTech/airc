//! Retiring the checkout of a card the board shows finished: the decision, the removal and the
//! record, as one step under the card's lifecycle lock (the caller holds it).
//!
//! Before anything is removed:
//! - the card is resolved to exactly one card on the boards read under the lock. None, or more
//!   than one, retains the checkout: a card id found on two boards names no one card;
//! - that card is Merged or Closed;
//! - the checkout's own stamp, if it has one, names this card and this card's repository. An
//!   unreadable stamp or one naming another card or repository retains the checkout: a path under
//!   the managed root is not proof of whose checkout it is. A checkout with valid evidence from
//!   before stamps, or with no allocation evidence, is retired as it always was and leaves no
//!   record; the two are reported apart.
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

/// The stamp of the checkout at `path`, when it is not another card's or repository's checkout.
fn stamped_for(path: &Path, card: &WorkCard) -> Result<Stamped, Retained> {
    let stamped = checkout_retirement::identity_of(path).map_err(Retained::Unidentified)?;
    if let Stamped::Identified(identity) = &stamped {
        if (identity.card, &identity.repo) != (card.card_id, &card.repo) {
            return Err(Retained::NotThisCards {
                stamped: identity.clone(),
                repo: card.repo.clone(),
                card: card.card_id,
            });
        }
    }
    Ok(stamped)
}

/// Retire `card_id`'s checkout at `path` under `root`. `found` is every card with that id on the
/// boards the caller read while holding the card's lifecycle lock, which it holds until this
/// returns.
pub(crate) async fn retire(
    home: &Path,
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
    let (stamped, mut retirement) = tokio::task::spawn_blocking(
        move || -> Result<_, Box<dyn std::error::Error + Send + Sync>> {
            let stamped = stamped_for(&path, &card)?;
            Ok((stamped, worktree_retirement::retire(&path, &root)?))
        },
    )
    .await?
    .map_err(|retained| retained as Box<dyn std::error::Error>)?;
    retirement.record = match stamped {
        Stamped::Legacy => retirement_record::Record::Unstamped,
        Stamped::NoEvidence => retirement_record::Record::NoEvidence,
        Stamped::Identified(identity) => {
            let retired = Retired {
                identity,
                claim,
                retained_branch: retirement.retained_branch.clone(),
                at_ms,
            };
            retirement_record::write(home, retired).await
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
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        worktree_retirement::git(dir, args).unwrap()
    }

    impl Checkout {
        fn new() -> Self {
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
            let mut checkout = Self {
                root: home.join(".airc").join("worktrees"),
                path: PathBuf::new(),
                _temp: temp,
                home,
                repo_dir,
                repo: RepoId::new("Example/repo").unwrap(),
                card: WorkCardId::from_uuid(uuid::Uuid::now_v7()),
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
            home: &Path,
            card_id: WorkCardId,
            found: Vec<WorkCard>,
        ) -> Result<Retirement, Box<dyn std::error::Error>> {
            super::retire(
                home,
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
            let store = airc_store::SqliteEventStore::open_path(
                &airc_lib::machine_account_home(&self.home).join("events.sqlite"),
            )
            .await
            .unwrap();
            checkout_retirement::retirement_of(&store, instance.instance)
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
        let f = Checkout::new();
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
            let refused = f.retire(&f.home, card_id, found).await.unwrap_err();
            assert!(refused.to_string().contains(why), "{why}: {refused}");
            assert!(f.path.exists(), "{why}: the checkout stays");
        }

        let base = git(&f.path, &["rev-parse", CREATION_BASE_REF]);
        git(&f.path, &["commit", "--allow-empty", "-m", "moved"]);
        git(&f.path, &["update-ref", CREATION_BASE_REF, "HEAD"]);
        let refused = f.retire(&f.home, f.card, vec![done()]).await.unwrap_err();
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
        let f = Checkout::new();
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

        let outcome = f.retire(&f.home, f.card, vec![done]).await.unwrap();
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

    // what this catches (Codex on #1766): the two ways a checkout has no stamp collapsing into
    // one. Valid evidence from before stamps and no allocation evidence at all both retire as
    // they did before stamps existed, each under its own outcome, and neither leaves a row.
    #[tokio::test]
    async fn a_legacy_and_an_unrecorded_checkout_retire_under_different_outcomes_with_no_row() {
        use airc_lib::work_worktree::ALLOCATION_REF;
        let legacy = Checkout::new();
        let stamp = legacy.stamp();
        let evidence = git(&legacy.path, &["cat-file", "blob", ALLOCATION_REF]);
        let mut fields: serde_json::Value = serde_json::from_str(&evidence).unwrap();
        fields.as_object_mut().unwrap().remove("checkout").unwrap();
        let blob = legacy.path.join("legacy-evidence");
        std::fs::write(&blob, fields.to_string()).unwrap();
        let object = git(&legacy.path, &["hash-object", "-w", blob.to_str().unwrap()]);
        std::fs::remove_file(&blob).unwrap();
        git(&legacy.path, &["update-ref", ALLOCATION_REF, &object]);
        assert_eq!(
            checkout_retirement::identity_of(&legacy.path).unwrap(),
            Stamped::Legacy
        );
        let done = vec![legacy.card(CardState::Merged)];
        let outcome = legacy
            .retire(&legacy.home, legacy.card, done)
            .await
            .unwrap();
        assert!(
            matches!(outcome.record, Record::Unstamped),
            "{:?}",
            outcome.record
        );
        assert!(!legacy.path.exists());
        assert_eq!(legacy.recorded(stamp).await, None);

        let bare = Checkout::new();
        let stamp = bare.stamp();
        git(&bare.path, &["update-ref", "-d", ALLOCATION_REF]);
        assert_eq!(
            checkout_retirement::identity_of(&bare.path).unwrap(),
            Stamped::NoEvidence
        );
        let done = vec![bare.card(CardState::Merged)];
        let outcome = bare.retire(&bare.home, bare.card, done).await.unwrap();
        assert!(
            matches!(outcome.record, Record::NoEvidence),
            "{:?}",
            outcome.record
        );
        assert!(!bare.path.exists());
        assert_eq!(bare.recorded(stamp).await, None);
    }

    // what this catches (Codex on continuum 8f4d85b9): the record write failing after the
    // checkout is already gone. The retirement still succeeded, says REMOVED BUT UNRECORDED
    // through its typed outcome, and no row exists for anything to be reclaimed on.
    #[tokio::test]
    async fn a_record_write_that_fails_after_removal_is_removed_but_unrecorded() {
        let f = Checkout::new();
        let stamp = f.stamp();
        // A home whose machine store cannot be opened: its database path is a directory.
        let broken = f.home.parent().unwrap().join("broken");
        std::fs::create_dir_all(airc_lib::machine_account_home(&broken).join("events.sqlite"))
            .unwrap();
        let outcome = f
            .retire(&broken, f.card, vec![f.card(CardState::Closed)])
            .await
            .unwrap();
        assert!(!f.path.exists(), "removed");
        assert!(
            matches!(
                outcome.record,
                Record::Unrecorded(checkout_retirement::Unrecorded::Store(_))
            ),
            "{:?}",
            outcome.record
        );
        assert_eq!(f.recorded(stamp).await, None);
    }
}
