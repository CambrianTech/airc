use std::path::{Path, PathBuf};

use airc_work::model::{BranchName, PullRequestRef};
use airc_work::{RepoId, WorkCardId};

use crate::work_worktree::{
    allocation_evidence, creation_base, ensure_card_clone, ensure_mirror, ensure_worktree, git_in,
    Start, WorktreeOutcome, WorktreeSpec,
};

fn card() -> WorkCardId {
    WorkCardId::from_u128(0xb276_87f9_0000_0000_0000_0000_0000_0001)
}

/// The remote, and the two nodes that work on the card: `here` pushed, `there` claims.
struct Nodes {
    _temp: tempfile::TempDir,
    home: PathBuf,
    here: PathBuf,
    there: PathBuf,
    repo: RepoId,
}

fn git(dir: &Path, args: &[&str]) -> String {
    match git_in(dir, args) {
        Ok(out) => out,
        Err(error) => panic!("test: {error}"),
    }
}

/// `to` with a leading `+` is a forced push.
fn refspec(head: &str, to: &str) -> String {
    match to.strip_prefix('+') {
        Some(to) => format!("+{head}:{to}"),
        None => format!("{head}:{to}"),
    }
}

fn commit(dir: &Path, file: &str) -> String {
    std::fs::write(dir.join(file), file).expect("test: write");
    git(dir, &["add", "."]);
    git(dir, &["commit", "-qm", file]);
    git(dir, &["rev-parse", "HEAD"])
}

fn nodes() -> Nodes {
    let temp = tempfile::tempdir().expect("test: directory");
    let at = |name: &str| temp.path().join(name);
    let (remote, here, there) = (at("remote.git"), at("here"), at("there"));
    git(
        temp.path(),
        &["init", "-q", "--bare", "-b", "main", "remote.git"],
    );
    let url = remote.to_string_lossy().into_owned();
    let clone = |name: &str| {
        git(temp.path(), &["clone", "-q", &url, name]);
        git(&at(name), &["config", "user.email", "t@example.invalid"]);
        git(&at(name), &["config", "user.name", "t"]);
    };
    clone("here");
    git(&here, &["checkout", "-q", "-B", "main"]);
    commit(&here, "root");
    git(&here, &["push", "-q", "origin", "main"]);
    clone("there");
    Nodes {
        home: at("home"),
        here,
        there,
        repo: RepoId::new("Example/repo").expect("test: repo"),
        _temp: temp,
    }
}

impl Nodes {
    /// A branch cut from `from` with one commit, pushed as `to` on the remote.
    fn push(&self, from: &str, file: &str, to: &str) -> String {
        git(&self.here, &["checkout", "-q", "--detach", from]);
        let head = commit(&self.here, file);
        git(&self.here, &["push", "-q", "origin", &refspec(&head, to)]);
        head
    }

    fn pr(&self, head: &str) -> PullRequestRef {
        PullRequestRef {
            repo: self.repo.clone(),
            number: 7,
            head: BranchName::new(head).expect("test: branch"),
            base: BranchName::new("main").expect("test: branch"),
        }
    }

    /// What a claim on the other node makes, from its worktree and from a resident's clone alike.
    fn claim(
        &self,
        pull_request: Option<&PullRequestRef>,
        clone: bool,
    ) -> Result<WorktreeOutcome, String> {
        temp_env::with_var("HOME", Some(&self.home), || {
            let mirror = ensure_mirror(&self.repo, &self.there)?;
            let spec = WorktreeSpec {
                card_id: card(),
                repo: &self.repo,
                clone_path: if clone { &mirror } else { &self.there },
                branch: "b27687f9/a-new-title",
                start: Start::PushedWork { pull_request },
            };
            if clone {
                ensure_card_clone(&spec)
            } else {
                ensure_worktree(&spec)
            }
        })
    }
}

// what this catches (b27687f9): a card taken up on another node starting over beside its pushed work; a retitled card
// losing it; the anchor put at the resumed head, so a submission shows only what came after; a base that moved on
// making the pushed work look too old to adopt.
#[test]
fn a_claim_elsewhere_stands_at_the_pushed_work_and_measures_it_from_where_it_left_the_base() {
    for clone in [false, true] {
        let nodes = nodes();
        let left = git(&nodes.here, &["rev-parse", "main"]);
        let pushed = nodes.push("main", "work", "refs/heads/b27687f9/the-old-title");
        nodes.push("main", "canary moved on", "refs/heads/main");
        let outcome = nodes.claim(None, clone).expect("test: claim");
        assert!(
            matches!(&outcome, WorktreeOutcome::Resumed { from, .. } if from == "refs/heads/b27687f9/the-old-title")
        );
        let path = outcome.path();
        assert_eq!(git(path, &["rev-parse", "HEAD"]), pushed);
        assert_eq!(
            git(path, &["branch", "--show-current"]),
            "b27687f9/the-old-title"
        );
        assert_eq!(creation_base(path), Ok(left));
        assert_eq!(
            git(
                path,
                &[
                    "diff",
                    "--name-only",
                    &format!("{}..HEAD", creation_base(path).expect("test: anchor"))
                ]
            ),
            "work"
        );
        assert_eq!(
            git(path, &["rev-list", "--count", "HEAD", "--not", "--remotes"]),
            "0",
            "nothing here is unpushed"
        );
        let evidence = allocation_evidence(path)
            .expect("test: evidence")
            .expect("test: recorded");
        assert_eq!(evidence.requested_branch, "b27687f9/the-old-title");
    }
}

// what this catches: two heads that disagree settled by picking one; the later of two that agree not taken.
#[test]
fn the_later_head_is_taken_and_heads_that_disagree_are_both_named() {
    let nodes = nodes();
    let first = nodes.push("main", "first", "refs/heads/b27687f9/fix");
    let second = nodes.push(&first, "second", "refs/pull/7/head");
    let pr = nodes.pr("deleted-branch");
    let outcome = nodes.claim(Some(&pr), true).expect("test: claim");
    assert_eq!(
        git(outcome.path(), &["rev-parse", "HEAD"]),
        second,
        "the PR's head holds the branch's"
    );
    // no branch on origin holds the PR's head: the card's own takes it
    assert_eq!(
        git(outcome.path(), &["branch", "--show-current"]),
        "b27687f9/a-new-title"
    );

    let nodes = self::nodes();
    let ours = nodes.push("main", "ours", "refs/heads/b27687f9/fix");
    let theirs = nodes.push("main", "theirs", "refs/pull/7/head");
    for clone in [false, true] {
        let refused = nodes
            .claim(Some(&pr), clone)
            .expect_err("test: they disagree");
        assert!(
            refused.contains(&ours) && refused.contains(&theirs),
            "{refused}"
        );
    }
}

// what this catches: a stranger's branch of the PR's name continued as if it were the PR's, and a PR on its own branch
// moved onto another name.
#[test]
fn a_pr_is_continued_on_its_own_branch_only_when_origin_has_it_at_that_head() {
    let nodes = nodes();
    let head = nodes.push("main", "work", "refs/pull/7/head");
    nodes.push("main", "a stranger's", "refs/heads/patch-1");
    let pr = nodes.pr("patch-1");
    let outcome = nodes.claim(Some(&pr), true).expect("test: claim");
    assert_eq!(git(outcome.path(), &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(outcome.path(), &["branch", "--show-current"]),
        "b27687f9/a-new-title"
    );

    let nodes = self::nodes();
    let head = nodes.push("main", "work", "refs/pull/7/head");
    git(
        &nodes.here,
        &[
            "push",
            "-q",
            "origin",
            &format!("{head}:refs/heads/patch-1"),
        ],
    );
    let outcome = nodes.claim(Some(&pr), true).expect("test: claim");
    assert_eq!(
        git(outcome.path(), &["branch", "--show-current"]),
        "patch-1"
    );
}

// what this catches: finished work taken up again; nothing pushed read as a fault; an unreachable remote or unrelated
// history read as nothing pushed; local commits moved off their branch.
#[test]
fn nothing_ahead_starts_fresh_and_what_cannot_be_proven_is_refused() {
    let nodes = nodes();
    let landed = nodes.push("main", "landed", "refs/heads/b27687f9/fix");
    git(
        &nodes.here,
        &["push", "-q", "origin", &format!("{landed}:refs/heads/main")],
    );
    let outcome = nodes.claim(None, true).expect("test: claim");
    assert!(
        matches!(&outcome, WorktreeOutcome::Created(_)),
        "{outcome:?}"
    );
    assert_eq!(git(outcome.path(), &["rev-parse", "HEAD"]), landed);

    let nodes = self::nodes();
    git(&nodes.here, &["checkout", "-q", "--orphan", "unrelated"]);
    let unrelated = commit(&nodes.here, "unrelated");
    git(
        &nodes.here,
        &[
            "push",
            "-q",
            "origin",
            &format!("{unrelated}:refs/heads/b27687f9/fix"),
        ],
    );
    let refused = nodes.claim(None, true).expect_err("test: unrelated");
    assert!(refused.contains("shares no history"), "{refused}");

    let nodes = self::nodes();
    nodes.push("main", "work", "refs/heads/b27687f9/fix");
    git(&nodes.there, &["checkout", "-q", "-b", "b27687f9/fix"]);
    let mine = commit(&nodes.there, "never pushed");
    git(&nodes.there, &["checkout", "-q", "main"]);
    let refused = nodes.claim(None, false).expect_err("test: local commits");
    assert!(refused.contains(&mine), "{refused}");
    assert_eq!(git(&nodes.there, &["rev-parse", "b27687f9/fix"]), mine);
}

// what this catches: a PR origin does not show, or a remote that does not answer, read as "nothing was pushed".
#[test]
fn a_head_origin_does_not_show_is_an_error() {
    let nodes = nodes();
    let refused = nodes
        .claim(Some(&nodes.pr("fix")), true)
        .expect_err("test: no such PR");
    assert!(refused.contains("refs/pull/7/head"), "{refused}");
}

// what this catches: a clone holding only the newest commits reading pushed work as unrelated, or measuring it from the
// edge of what it happens to hold.
#[test]
fn a_clone_with_part_of_the_history_completes_it_before_it_judges() {
    for clone in [false, true] {
        let nodes = nodes();
        let left = git(&nodes.here, &["rev-parse", "main"]);
        let pushed = nodes.push("main", "work", "refs/heads/b27687f9/fix");
        let second = nodes.push("main", "second", "refs/heads/main");
        nodes.push(&second, "third", "refs/heads/main");
        let url = git(&nodes.there, &["remote", "get-url", "origin"]);
        std::fs::remove_dir_all(&nodes.there).expect("test: replaced by a shallow clone");
        let there = nodes.there.to_string_lossy().into_owned();
        git(
            &nodes.here,
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                &format!("file://{url}"),
                &there,
            ],
        );
        assert_eq!(
            git(&nodes.there, &["rev-parse", "--is-shallow-repository"]),
            "true"
        );
        let outcome = nodes.claim(None, clone).expect("test: claim");
        assert_eq!(git(outcome.path(), &["rev-parse", "HEAD"]), pushed);
        assert_eq!(creation_base(outcome.path()), Ok(left));
    }
}

// what this catches (Codex on #1773): the PR's head dropped because the card's branch has its name at another commit, so
// the only newer work was lost and a divergence went unsaid.
#[test]
fn a_pr_head_that_differs_from_its_branch_is_never_dropped() {
    let named = "b27687f9/fix";
    let nodes = nodes();
    let first = nodes.push("main", "first", "refs/heads/b27687f9/fix");
    let newer = nodes.push(&first, "newer", "refs/pull/7/head");
    let outcome = nodes
        .claim(Some(&nodes.pr(named)), true)
        .expect("test: claim");
    assert_eq!(git(outcome.path(), &["rev-parse", "HEAD"]), newer);

    let nodes = self::nodes();
    let ours = nodes.push("main", "ours", "refs/heads/b27687f9/fix");
    let theirs = nodes.push("main", "theirs", "refs/pull/7/head");
    let refused = nodes
        .claim(Some(&nodes.pr(named)), true)
        .expect_err("test: they disagree");
    assert!(
        refused.contains(&ours) && refused.contains(&theirs),
        "{refused}"
    );
}

// what this catches (Codex on #1773): work that moved while it was read resumed at its old commit because this clone
// already had it. Moved forward or forced; the PR alone, when it began equal to the card's branch and so was set aside; and
// a branch of the card's that appeared.
#[test]
fn work_that_moves_while_it_is_read_is_refused_whatever_moved() {
    let branch = "refs/heads/b27687f9/fix";
    for (from_old, to) in [
        (true, "+refs/heads/b27687f9/fix"),
        (false, "+refs/heads/b27687f9/fix"),
        (true, "+refs/pull/7/head"),
        (false, "+refs/pull/7/head"),
        (true, "refs/heads/b27687f9/another"),
    ] {
        let nodes = nodes();
        let old = nodes.push("main", "old", branch);
        git(
            &nodes.here,
            &["push", "-q", "origin", &format!("{old}:refs/pull/7/head")],
        );
        git(&nodes.there, &["fetch", "-q", "origin", branch]);
        let pr = nodes.pr("b27687f9/fix");
        let spec = WorktreeSpec {
            card_id: card(),
            repo: &nodes.repo,
            clone_path: &nodes.there,
            branch: "b27687f9/fix",
            start: Start::PushedWork {
                pull_request: Some(&pr),
            },
        };
        let asked = super::Asked::of(&spec, Some(&pr));
        let seen = asked.refs().expect("test: listed");
        assert_eq!(
            asked.heads(&seen).expect("test: heads").len(),
            1,
            "one commit is one work"
        );
        nodes.push(if from_old { old.as_str() } else { "main" }, "moved", to);
        let base = git(&nodes.there, &["rev-parse", "origin/main"]);
        let refused = super::latest(&asked, seen, &base).expect_err("test: it moved");
        assert!(refused.contains("claim again"), "{to}: {refused}");
    }
}
