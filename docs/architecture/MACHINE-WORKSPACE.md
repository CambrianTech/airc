# The machine workspace

Design, before code (cards ff5d9be8 and 66aaddf3). Owner: Cormac. Review: Codex, Fable.

Joel, 2026-11-29: "many personas and agents on one repo, multiple edits, versions and builds, any
project, conserve disk; deployments and tests FIFO as requested, the way ports work", "This is more
of an airc issue", "Would have the same issue with multiple agents".

## 1. Why

On the M5, 2026-11-29, three builds ran beside serving and froze every resident. Agents avoid that
by hand: they post "build window" in a room, stop the core, build and restart. Residents can't. A
resident's claimed checkout starts with nothing built (Atlas ran `npm ci`, a 683 MB download of what
the machine already held, before one typecheck), and on IntelMac my own copied cargo target dirs
took the disk from 38 GB to 7.5 GB free in an afternoon.

Every mind on a machine (agent, resident or human) competes for the same cores, memory, GPU, ports,
running services and disk. airc already holds claims, leases and worktrees for all of them, so airc
owns this, for any project, with no project named in airc.

## 2. What exists, and what this changes

| Exists | Where | This design |
|---|---|---|
| Card claims: `WorkCardClaimed`, `ClaimHeartbeat` (owner, ttl) | `airc-work/src/event.rs:302-322` | unchanged |
| Workspace lease events and `WorkspaceLease` (requested, allocated, heartbeat, released, pressure, drain) | `event.rs:366-445`, `model.rs:67,261`, `airc-lib/src/work.rs:874-910` | extended: the card clone publishes them, and is cloned from the warm snapshot (§6) |
| Card clones from the node's mirror, `--shared` alternates | `airc-lib/src/work_worktree.rs:462` | unchanged; seeded after checkout (§6) |
| Reclaim on merge: `checkout_steward` retires a card's checkout on Merged/Closed/PR merged | `airc-cli/src/checkout_steward.rs` | unchanged |
| Per-card lifecycle lock | `work_worktree.rs:100-145` | reused for seeding |
| A stored lock with a holder (`StoredRefreshLock`: holder pid, held_at) | `airc-store/src/refresh_lock.rs` | the pattern for every lease (§4) |
| Queue cards (GitHub issues, read-only planning) | `airc-cli/src/queue_card_*.rs` | not this; a task board, not a job queue |
| continuum's deploy claim (`~/.continuum/run/deploy.claim`) | `continuum-cli-lifecycle/src/deploy_claim.rs:129` | becomes a holder of an airc deploy lease (§8); never two |
| continuum's port leases (31000-31999 per citizen service, ORM) | `continuum-hands/src/code/ports.rs` | becomes a client of airc's port owner (§5, §8); never two |
| continuum's CargoTargetPool (budgeted eviction of agents' cargo target dirs) | `continuum-kernel/.../disk_eviction` | unchanged for agents; airc's warm snapshots have their own owner (§6) |

New: the queue that runs builds, tests and deploys, the leases and ports owner, and warm snapshots.

## 3. The queue

A **request** asks the machine for room to do one piece of work. It names a kind the caller chooses
(`build`, `test`, `deploy`, anything; airc reads only the name), a repo, the requester (peer, pid),
a priority (P0 to P3, as cards), and the **resources** it holds while it runs:

- **exclusive**: named, one holder at a time (`deploy:<repo>`, `service:<name>`, `gpu:0`);
- **shared**: counted against a capacity airc measures on the machine (`cores`, `memory`), with
  the amount the request needs.

A request **waits** until all of its resources are free, then is **granted**. Order among waiting
requests is priority, then arrival, with **aging**: a waiting request's effective priority rises
one level per waited interval, so a P3 never waits forever behind a stream of P1s. The interval is
measured (the median run time of granted requests of that machine), not a constant.

**Fit, not only order** (Codex on #1703). Aging orders requests; it does not make a large one fit,
since smaller jobs can keep taking and returning capacity on staggered intervals. Once the head of
the line (the oldest after aging) does not fit, capacity that frees accrues to it: no new grant
takes from a resource the head is waiting on, so the head is granted when its need is free, and a
smaller request runs beside it only if it fits in what the head does not need.

**A deploy over its incumbent** (Codex on #1703). A deploy names the service it replaces. Granted
`deploy:<repo>`, it holds the authority to drain that service: airc tells the incumbent's holder to
drain (the `WorkspaceDrainRequested` event that exists), and the incumbent's standing grant passes
to the deploy by handoff, so the deploy never waits for memory held by the thing it must stop. The
supervised replacement adopts the grant by presenting the deploy's handoff on start. A replacement
that fails to start leaves the grant with the deploy, which restarts the incumbent under it.

A grant is a lease (§4): its holder keeps it until `done`, its process tree ends, its presence goes,
or, last, it misses a renewal. The holder runs its own work; airc never runs a project's
command. `airc job run --kind build --repo <r> --needs cores=<n> -- <cmd>` is the convenience that
requests, waits, runs `<cmd>` under the grant, renews it while it runs and reports how it ended.

**One owner of machine memory, and the seam** (Fable on #1703). airc owns the machine's queue and
its capacity: it measures cores and memory from the operating system, once, and grants requests
against them. A project that has its own memory owner is a **client** holding one standing grant:
on a continuum node, continuum's resource authority (PlacerCore, SHARED-RESOURCES.md) asks airc for
the cores and memory its own measurement says serving needs, and sub-allocates everything inside
that grant itself (KV, training, embeddings). Neither re-derives the other's numbers: airc never
reads continuum's ledger, continuum never measures the machine's total for builds. Builds queue
against what that standing grant leaves, which is the M5 case: the builds wait, residents keep
serving. A resize of the standing grant is one request like any other.

## 4. Leases

One table in airc's machine store, the `StoredRefreshLock` pattern widened: a lease names its
resource, its holder (peer, pid, client), its request, `granted_at` and `renewed_at`. It survives a
daemon restart. A lease ends on an **event**, not a timer (Fable on #1703):

- a **local** holder's process ending (the daemon watches the holder's pid, as it already detects
  a dead holder by pid; the exit is the event);
- a **remote** holder's airc presence going away (a peer that leaves or drops is an event airc
  already says);
- a missed renewal only as the **last resort**, for a holder that is alive but wedged, stated as
  such (`Expired { by: RenewalMissed }`), never the primary path.

Release is typed: `Released { by: Holder | HolderExited | PresenceLost | RenewalMissed |
Superseded }`, and the next waiter is granted at once.

**The holder is an incarnation and a tree** (Codex on #1703). A holder is its pid AND its process
start time, so a reused pid is never mistaken for it, and a request carries a request id, so one
delivered twice is the same request. Killing the CLI can leave its compiler or service children
running, so a lease held by a process that ended is regranted only after its **whole process
group** is gone (the daemon ends the group, or waits for it) or a supervisor has adopted it with a
typed handoff. An expired holder that renews late is refused typed (`Superseded`), never revived.

## 5. Ports

A port is an exclusive resource (`port:<n>`) assigned by the same owner, never picked by a caller:
`airc port assign --service <name> --holder <h>` returns one from the machine's port range, held
as a lease, released on the holder's release or death, quarantined briefly after release (as
continuum's `ports.rs` does today) so a late packet never reaches a new owner.

## 6. Card worktrees and warm snapshots (66aaddf3)

A card's checkout is a **copy-on-write clone of a whole built checkout** that airc owns, never of
another mind's tree, and nothing is declared or named (Joel: "any project", "You're whitelisting
again"; Fable on #1703):

- **The warm snapshot.** Per repo, `~/.airc/warm/<repo>/` is a checkout airc made itself, the same
  shape as a card clone (its own `.git`, objects borrowed `--shared` from the node's mirror), at the
  integration base's commit. It is built there by a `warm` job (§3) whose command the caller gives
  (the repo's own build, `cargo build`, `npm ci`), under the `warm:<repo>` lease. It holds only the
  tree and what that build produced: no human's untracked files, no `.env`, since nobody works in
  it. Its build receipt stamps it with the commit and the command.
- **A card's checkout.** A copy-on-write clone of that whole snapshot (clonefile on APFS, reflink on
  btrfs and xfs; ReFS block cloning on Windows), then: `origin` set to the real remote, a switch to the card's branch, the
  allocation evidence recorded, as `ensure_card_clone` does today. Every build product comes along
  and only what the branch changes rebuilds. A filesystem without clones makes the card's checkout
  as today and says so in the claim's receipt ("cold: no clone support"), as it does when no
  snapshot exists yet ("cold: none built").
- **Probe, never assume** (Codex on #1703: the 5090's C and D volumes are NTFS, which has no
  copy-on-write). Before the first clone on a volume, airc probes it: clone a file, write the
  clone, check the source is unchanged. A volume that fails is cold for every card on it, said
  once in each receipt, a correct outcome of its own and never reported as warm. Measured on the
  5090, 2026-11-30 (Codex, receipt clone-preflight-63fc850c): FSCTL_DUPLICATE_EXTENTS_TO_FILE fails
  on both workspace volumes (C: NOT_SUPPORTED, D: INVALID_FUNCTION). A Windows node gets block
  cloning from a Dev Drive (ReFS); whether to create one is the operator's decision, never airc's.
- **Paths.** The clone is resolved without following links or junctions; a snapshot holding a link
  that resolves outside it is refused, never cloned.
- **Publishing.** A new snapshot replaces the old only from a finished build receipt for the exact
  base commit, under the `warm:<repo>` lease, verified (its HEAD is the receipt's commit, the build
  landed) before the older one is retired. A merge to the base requests the next `warm` job.
- **Eviction.** Only `~/.airc/warm` snapshots are ever evicted, oldest-built first, under disk
  pressure; never a card's checkout, which is retired at merge as today.

### 6a. Several minds on one branch

Joel, 2026-11-29: several minds often collaborate on the same code and branch. A claim may name an
existing branch instead of making a new one. Each mind still gets its **own** checkout (its own
clone, its own build products, its own uncommitted work), on the shared branch, and they integrate by
commits, pushes and rebases as they go:

- **Path.** A checkout is keyed by (card, mind), not by card alone: `worktree_path_for` grows the
  mind, so two minds on one card never share a tree. One mind on its own card is the case of today.
- **Checkout.** On a shared branch the clone checks out the branch's remote head (no `-b`), and a
  mind's push that is behind is a typed refusal that tells her to fetch and rebase, never a force.
- **Seeding.** The same as §6: each mind's checkout is its own copy-on-write clone of the warm
  snapshot, so their builds never write into each other's.
- **Reclaim.** When the shared branch's PR merges, `checkout_steward` retires every mind's checkout
  of that card, each with its own recovery ref.

## 7. Lifecycle events

Every request says what happens to it, as typed events on the machine's channel, addressed to its
requester (headers addressing, migration m20261029_000021), so a waiting mind works on something
else and is woken by the event:

The job lifecycle is the mind's `CallEvent<P, R>` (continuum MIND-PARTS §8b, on #6334), so a
build a resident requests is one `Call` leaf with no translation layer, and the names stay aligned
as both land (Fable on #1703):

`JobQueued { position }`, then `Started`, `Progress(P)`, `Landed(R)` (its receipt),
`Failed(CallError)` (typed: the command's exit, a refused grant, the holder gone), `Stalled {
quiet_for }` (quiet well past that kind's measured history, a fact reported, never a kill) and
`PastDeadline`; plus `LeaseReleased { by }` (§4). `JobQueued` is the one state a call on a shared
machine has before it starts; MIND-PARTS' `CallEvent` gains `Queued { position }` for it, so a
resident sees her build waiting in line the same way an agent does.

They are `WorkEvent` variants (event.rs), with their arms in `codec/mod.rs`, `headers.rs` and
`projection/apply.rs`, so `airc work` boards and Positron read them like every other work event.

## 8. Adopting it

- **continuum deploys**: `deploy_consume` takes `deploy:<repo>` before its handoff and releases it
  after; `deploy_claim.rs` is deleted in the same change.
- **Builds**: agents and residents run cargo and npm through `airc job run --kind build`; the
  hand-posted build windows stop. continuum's serving engine holds its standing grant.
- **Ports**: continuum's `ports.rs` assigns through `airc port assign`; its ORM table is migrated,
  then deleted.

## 9. Validators

- **The cards' own** (verified by Codex and Fable on the 5090 and the M5): two minds request builds
  of one repo while a third deploys: the deploy holds its lease alone, the builds run in order with
  no starvation, each worktree builds warm, and every event arrives in order.
- **Aging**: a P3 request behind a steady stream of P1s is granted within its measured bound.
- **Death**: a holder killed mid-run releases its grant within one renewal interval, typed Expired.
- **Restart**: a daemon restart keeps every lease and every waiting request, in order.
- **Caches**: a card's checkout holds nothing the warm snapshot's own build did not produce (no
  `.env`, no other mind's untracked file); a link out of the snapshot is refused; a volume whose
  probe finds no copy-on-write says "cold" in the receipt, an outcome of its own, never a pass.
- **Deploy over its incumbent**: a deploy of the service that holds the standing grant takes the
  grant by handoff, never waits on it; a failed new build restarts the incumbent under the same
  lease (replayed: a failed build, then recovery).
- **Holder lifecycle**: a daemon restart, a reused pid, an expired holder renewing late, and a
  request delivered twice: each regrants only after the holder's whole process tree is gone or
  adopted, and the duplicate is the same request, not a second.
- **No starvation by fit**: an old request needing two slots, while single-slot jobs keep arriving,
  is granted within its bound.
- **Shared branch**: two minds claim one card on one branch: two checkouts, each warm; one pushes,
  the other's push is refused as behind until she rebases; both retire at the merge.

## 10. Slices, in order

1. The lease table and the holder as an incarnation (§4), with `airc lease acquire|renew|release|list`:
   a lease ends when its holder's pid and start time no longer name a running process.
2. The queue and `airc job run` (§3), aging and standing grants, with the lifecycle events (§7) and
   the process-group rule (§4): a job is the runner's, which keeps its lease until the job's whole
   process group has ended, so the events and the group arrive with the first holder that spawns.
3. Ports (§5), then continuum's `ports.rs` moves onto it.
4. Warm snapshots (§6) with the copy-on-write probe, and card checkouts cloned from them, keyed by (card, mind) for shared branches (§6a).
5. continuum adopts deploys and builds (§8); the deploy claim and the build windows are deleted.

Each slice lands with its validator and its review before the next starts.
