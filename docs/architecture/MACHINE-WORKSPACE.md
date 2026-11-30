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
| Workspace lease events and `WorkspaceLease` (requested, allocated, heartbeat, released, pressure, drain) | `event.rs:366-445`, `model.rs:67,261`, `airc-lib/src/work.rs:874-910` | extended: the card clone publishes them, and holds its warm caches (§6) |
| Card clones from the node's mirror, `--shared` alternates | `airc-lib/src/work_worktree.rs:462` | unchanged; seeded after checkout (§6) |
| Reclaim on merge: `checkout_steward` retires a card's checkout on Merged/Closed/PR merged | `airc-cli/src/checkout_steward.rs` | unchanged |
| Per-card lifecycle lock | `work_worktree.rs:100-145` | reused for seeding |
| A stored lock with a holder (`StoredRefreshLock`: holder pid, held_at) | `airc-store/src/refresh_lock.rs` | the pattern for every lease (§4) |
| Queue cards (GitHub issues, read-only planning) | `airc-cli/src/queue_card_*.rs` | not this; a task board, not a job queue |
| continuum's deploy claim (`~/.continuum/run/deploy.claim`) | `continuum-cli-lifecycle/src/deploy_claim.rs:129` | becomes a holder of an airc deploy lease (§8); never two |
| continuum's port leases (31000-31999 per citizen service, ORM) | `continuum-hands/src/code/ports.rs` | becomes a client of airc's port owner (§5, §8); never two |
| continuum's CargoTargetPool (budgeted eviction of agents' cargo target dirs) | `continuum-kernel/.../disk_eviction` | unchanged for agents; airc's warm caches have their own owner (§6) |

New: the queue that runs builds, tests and deploys, the leases and ports owner, and warm caches.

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

A grant is a lease (§4): it is heartbeat-renewed by its holder and ends on `done`, on the holder's
death (pid gone), or on a missed renewal. The holder runs its own work; airc never runs a project's
command. `airc job run --kind build --repo <r> --needs cores=<n> -- <cmd>` is the convenience that
requests, waits, runs `<cmd>` under the grant, renews it while it runs and reports how it ended.

**What a serving node holds.** A long-running service (the continuum engine) holds its resources as
a standing grant (`cores`, `memory` it measured it needs), so builds queue against what serving
leaves, not against the whole machine. That is the M5 case: the builds wait, residents keep serving.

## 4. Leases

One table in airc's machine store, the `StoredRefreshLock` pattern widened: a lease names its
resource, its holder (peer, pid, client), its request, `granted_at`, `renewed_at` and its TTL. It
survives a daemon restart. A holder whose pid is gone, or that missed its renewal, loses the lease
with a typed `Expired { by }`, and the next waiter is granted. Release is typed too:
`Released { by: Holder | Expired | Superseded }`.

## 5. Ports

A port is an exclusive resource (`port:<n>`) assigned by the same owner, never picked by a caller:
`airc port assign --service <name> --holder <h>` returns one from the machine's port range, held
as a lease, released on the holder's release or death, quarantined briefly after release (as
continuum's `ports.rs` does today) so a late packet never reaches a new owner.

## 6. Card worktrees and warm caches (66aaddf3)

A card clone is made as today (`ensure_card_clone`). Then its **build caches** are seeded, only
from a **machine-owned snapshot**, never from another card:

- **Which directories.** Only those the project declares, in one file committed in the repo
  (`.airc/caches`, one path per line), read from the **integration base**, never from the card's
  branch, so a card cannot add `.env`. A `CACHEDIR.TAG` (the Cache Directory Tagging standard;
  cargo writes one in every target dir) only confirms a declared directory, never adds one. airc
  names no directory.
- **Where from.** `~/.airc/warm/<repo>/<path>`, each snapshot stamped with the commit that built it
  and the build receipt that published it.
- **How.** A copy-on-write clone (clonefile on APFS, reflink on btrfs and xfs). A filesystem
  without clones seeds nothing, and the claim's receipt says so ("cold: no clone support"), as it
  does when no snapshot exists ("cold: none built yet").
- **Paths.** Every seed and eviction path is resolved without following links or junctions; a
  declared path that resolves outside its declared place is refused.
- **Publishing.** A snapshot is published only from a finished build receipt (§7) for the exact
  source commit, under the repo's `warm:<repo>` lease, and verified (the receipt's commit, every
  declared path present) before the older snapshot is retired.
- **Eviction.** Only `~/.airc/warm` snapshots are ever evicted, oldest-built first, under disk
  pressure; never a card's checkout. A card's checkout is retired at merge, as today.

### 6a. Several minds on one branch

Joel, 2026-11-29: several minds often collaborate on the same code and branch. A claim may name an
existing branch instead of making a new one. Each mind still gets its **own** checkout (its own
clone, its own caches, its own uncommitted work), on the shared branch, and they integrate by
commits, pushes and rebases as they go:

- **Path.** A checkout is keyed by (card, mind), not by card alone: `worktree_path_for` grows the
  mind, so two minds on one card never share a tree. One mind on its own card is the case of today.
- **Checkout.** On a shared branch the clone checks out the branch's remote head (no `-b`), and a
  mind's push that is behind is a typed refusal that tells her to fetch and rebase, never a force.
- **Seeding.** The same as §6: each mind's checkout gets its own copy-on-write clone of the warm
  caches, so their builds never write into each other's.
- **Reclaim.** When the shared branch's PR merges, `checkout_steward` retires every mind's checkout
  of that card, each with its own recovery ref.

## 7. Lifecycle events

Every request says what happens to it, as typed events on the machine's channel, addressed to its
requester (headers addressing, migration m20261029_000021), so a waiting mind works on something
else and is woken by the event:

`JobQueued { position }`, `JobGranted`, `JobProgress { note }`, `JobLanded { receipt }`,
`JobFailed { exit, why }`, `JobStalled { since }` (no renewal or progress past its measured
expected time), `JobPastDeadline { deadline }`, and `LeaseExpired`, `LeaseReleased`.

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
- **Caches**: a card cannot seed `.env` (declared only on the base); a symlink out of a declared
  path is refused; a node without clone support says "cold" in the receipt.
- **Shared branch**: two minds claim one card on one branch: two checkouts, each warm; one pushes,
  the other's push is refused as behind until she rebases; both retire at the merge.

## 10. Slices, in order

1. The lease table and the lifecycle events (§4, §7), with `airc lease acquire|renew|release`.
2. The queue and `airc job run` (§3), aging and standing grants.
3. Ports (§5), then continuum's `ports.rs` moves onto it.
4. Warm caches (§6) and the card clone's seeding, with checkouts keyed by (card, mind) for shared branches (§6a).
5. continuum adopts deploys and builds (§8); the deploy claim and the build windows are deleted.

Each slice lands with its validator and its review before the next starts.
