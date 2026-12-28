# Managed worktree retirement

`airc work cleanup` previews managed card worktrees. `--force` applies the
preview candidates, checking their files again before each removal. Card close
and merge completion use the same retirement operation.

A checkout is cache of what Git already holds, kept while someone can be working
in it. What a card's checkout is for has one owner, `WorkCard::checkout_use`:

| Card | Use | Who retires it | Proof about its commits |
|---|---|---|---|
| Merged, Closed | finished | the daemon's steward, a merge, `cleanup --force` | every commit is pushed |
| Open | unheld | only `cleanup --force --include-unheld` | no commit of its own: HEAD is reachable from an integration branch as last fetched |
| Claimed, InProgress, Review, Blocked | held | nobody | |

`--dry-run` refuses `--force`. The preview always lists unheld, unworked
checkouts under `RemovableUnheld`, and unheld ones with commits of their own
under `SkipOwnCommits`: a later claim resumes pushed work only through a pull
request, so those stay.

`--include-unheld` is an operator's statement that no agent or resident is
working on the machine. Nothing in AIRC excludes use yet: the lifecycle lock is
held by claim and state-change commands, not by a tool running in a checkout. A
claim whose lease lapsed is held for the same reason: a lapsed lease shows the
card is anyone's to take, not that its holder left the directory.

A missing remote branch does not prove
completion and cannot override an active or unknown card. Dirty, unpushed,
unclassified, ignored-file, primary, locked and initialized-submodule checkouts
are retained. Cleanup does not fetch, delete remote branches, or change unrelated
local branches.

Before removing a clean managed checkout, AIRC saves its exact commit at
`refs/airc/retired/<branch>/<commit>`. It then removes the checkout without forcing
Git and attempts to retire its local branch using `git branch -d`. Git's own
checked-out and merged-history guards remain in force. If the branch advanced
since the snapshot, or Git refuses retirement, it remains with an explicit
diagnostic and recovery ref. These recovery refs preserve history without
cluttering `git branch`.

Inspect and restore a retained commit:

```sh
git for-each-ref refs/airc/retired/ --format='%(refname) %(objectname)'
git branch recovered-work refs/airc/retired/BRANCH/COMMIT
```

A squash-equivalent patch can pass the existing integration-ref proof even when
its original tracking ref is gone, allowing checkout removal. Its branch still
remains when Git cannot establish merged ancestry; no forced deletion follows.
Ambiguous multi-commit squash histories retain their checkouts too. Deleting an
upstream alone never proves them disposable. Standalone
branches whose worktrees were removed by older versions are not automatically
attributed to a card or swept. Recovery refs have no automatic expiration.

## Use guard (designed, not built)

Unattended retirement of unheld and lapsed checkouts waits on this. Until it is
built and proven, the table above is the whole rule.

- One guard per card, beside the lifecycle lock (`worktrees/.locks/<card id>.use`).
  Users hold it shared and never serialize with each other; retirement takes it
  exclusive without waiting, and keeps the checkout when it cannot.
- A long-lived owner holds it for a session's lifetime (a resident's turn bound to
  the card's hands, an agent session started in the checkout), and each child tool
  holds it for its own lifetime, so a child that outlives its turn still protects
  the tree.
- Absence of use is never inferred from the operating system (a working directory,
  open handles): editors and background jobs hide from that. An OS check may only
  veto a retirement.
- Under the exclusive guard the checkout moves to a unique, recoverable quarantine
  with a durable record of its origin and head. A linked worktree moves through
  Git (`git worktree move`), never a raw rename. The guard is released, and a
  separate later pass deletes the quarantined tree only after proving it again;
  anything it cannot classify stays.
- Proof before the steward uses it: a tool held at a barrier across a claim
  released from another node keeps the checkout; a child outliving its turn keeps
  it; a crash between quarantine and cleanup, and a reclaim before cleanup, both
  restore the tree.
- The older lease drain (`airc-work` `drain_policy`, `WorkspaceLease`) is folded
  into this or deleted with it. There is one drain.
