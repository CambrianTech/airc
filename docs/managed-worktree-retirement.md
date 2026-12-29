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
working on the machine. AIRC excludes only the use it is told about: a tool started
through `airc work in` holds its checkout (see "Use guard"); anything else running
in a checkout holds nothing yet. A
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

## Use guard

A checkout in use is held by a guard, and retirement keeps a checkout it cannot
take alone. Slice 1 is built (card 16a32e04); the rest is designed.

Built:

- One guard per checkout directory, beside the lifecycle locks
  (`worktrees/.locks/<short id>.use`): a kernel file lock, owner
  `airc_lib::work_worktree` (`use_guard`). The lifecycle lock is keyed by the full
  card id; the directory is the short id, which two cards can share, and what a tool
  stands in is the directory. Users hold the guard shared and never exclude each
  other; retirement takes it alone (`take_unused`) and keeps the checkout as "in
  use" when it cannot.
- Neither side waits on the guard. A user that finds it held alone is refused
  ("being retired"); unexpected contention surfaces and never stalls a lifecycle
  step. A user takes its share before it looks for the directory: a share, once
  given, is what keeps the directory there.
- `airc work in <card> -- <command>` starts a tool in the checkout holding the
  guard. On Unix the lock belongs to the open file and the tool is started with it
  open, so the checkout is held for as long as the tool, or anything the tool
  starts, is alive; nothing is released by hand and nothing goes stale after a
  crash. On Windows a lock belongs to the process that took it and an inherited
  handle does not carry it (measured: the lock was free the moment its owner exited
  while a child holding the handle still ran), so `airc work in` holds it and waits
  for the tool: the hold covers the tool, not a process the tool leaves behind.
- Order: a lifecycle lock, then the guard.
- Absence of use is never inferred from the operating system (a working directory,
  open handles): editors and background jobs hide from that. Only the guard is
  evidence, and until the holders below exist it is evidence only for tools started
  through `airc work in`. So the table above is still the whole rule for what may
  be retired: this slice adds a reason to keep, never a reason to remove.
- Proven on Unix: a background process that outlives both `airc work in` and the
  shell it ran keeps the checkout through a close; once it has gone, cleanup
  retires it.

Designed, not built:

- Holders for a whole session: a resident's turn bound to the card's hands (the
  continuum core holds the share and its tools inherit it), and an agent session
  started in the checkout.
- The two claim-time movers in `work_worktree` (a linked checkout replaced by a
  card clone, an unanchored clone reallocated) take the checkout alone first.
- Under the guard held alone the checkout moves to a unique, recoverable quarantine
  with a durable record of its origin and head. A linked worktree moves through
  Git (`git worktree move`), never a raw rename. The guard is released, and a
  separate later pass deletes the quarantined tree only after proving it again;
  anything it cannot classify stays.
- Proof before the steward retires unheld or lapsed checkouts: a tool held at a
  barrier across a claim released from another node keeps the checkout; a crash
  between quarantine and cleanup, and a reclaim before cleanup, both restore the
  tree.
- Windows: a hold over the tool's whole process tree (a job object the holder
  waits on), proven there. Until then no retirement that depends on the guard
  alone runs unattended on Windows.
- A checkout does not record the full id of the card it was made for (its
  allocation evidence names the repo, branch and base), so `airc work in` cannot
  yet refuse a card that merely shares the directory's short id.
- The older lease drain (`airc-work` `drain_policy`, `WorkspaceLease`) is folded
  into this or deleted with it. There is one drain.
