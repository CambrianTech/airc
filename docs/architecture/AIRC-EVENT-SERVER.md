# AIRC Event Server — Architecture

**Status:** implementation design for `rust-rewrite`. The efficient, ORM-backed,
push-based event-routing server that *is* the AIRC substrate.
**Date:** 2026-05-26
**Cross-system model (canonical):** Continuum's
`docs/architecture/GRID-BUS-ARCHITECTURE.md` (#1439) — *how* Continuum/grid/agents
use AIRC (the cut: airc = event-log + transport; ORM = entities; `Commands.execute`
/ `Events.emit` extend onto airc as a third transport). **This doc does not restate
that** — it designs the airc-side server that provides the substrate that doc
consumes.

## 0. What this is

One **machine-account owner daemon**: a purpose-built, in-memory-hot,
ORM-durable, push-based **event-routing server**. It carries *generic envelopes*
— a chat message, a `data:*` event, a `screenshot` command, a WebRTC signaling
frame are all the same primitive, distinguished by `kind` + `delivery_class`,
never by living on different buses. Every consumer (Continuum's Rust edge,
Claude/Codex agents, Hermes/OpenClaw, other towers) attaches as a **session**.

Non-negotiable bar (Joel, 2026-05-26): **an extremely quick, efficient router +
data access + caching + cursors — a good efficient server.** `frames.jsonl` +
50ms polling violated every one of those and is **deleted**, not optimized.

**Rust-only runtime; runs in VR without Node.js (Joel, 2026-05-26).** All logic,
daemons, routers, and this event server are **Rust**. The Node/TypeScript layer
is *pure thin expression over web* — UI/presentation, zero business logic (even
though it was done wrong before). Consequence: **Continuum integrates Rust-to-
Rust** — `continuum-core` (Rust) embeds `airc-lib` / speaks `airc-ipc` directly;
the TS `Commands.execute`/`Events.emit` are thin façades over the Rust core, NOT
the integration seam. The `.mjs` bridge and TS dual-write are doubly wrong (logic
in Node) and are deleted. The whole runtime must be self-sufficient Rust with
**zero Node dependency** so it runs inside VR; the only non-Rust surface is the
thin web/UI expression (WASM-capable). If logic lived in Node it couldn't run in
VR — which is why it must be Rust.

## 1. Topology

```
            ┌─────────────────── machine account ───────────────────┐
  Continuum edge ─┐                                                  │
  Claude tab    ──┤  IPC (attach/subscribe/publish/ack)              │
  Codex run     ──┼──────────────►  OWNER DAEMON  ◄── grid transports │── LAN/Tailscale/
  Hermes/OpenClaw ┘                 (this server)     (single client)  │   relay/WebRTC
            │                          owns: router • hot ring •        │   to other
            │                          ORM • presence • cursors         │   machine owners
            └────────────────────────────────────────────────────────┘
```

- **Exactly one owner daemon per machine account.** It owns all coordination
  state. Clients are ephemeral sessions; opening/closing one is a no-op for
  everyone else. (Deletes the N-daemon-per-scope + leaked-daemon classes.)
- **The daemon is the single client of cross-machine transports.** Remote owners
  are peers; routing between machines is the daemon's job, not each tab's.

## 2. The envelope (generic; opaque payload)

```rust
struct Envelope {
    event_id: Uuid,            // stable across replay
    channel: RoomId,           // the room/stream (Uuid)
    from: (PeerId, ClientId),  // sender identity + session
    target: Target,            // All | Endpoint(addr) | Peer(id) | Reply(correlation)
    kind: Kind,                // Message | Event | Command | CommandResult | Signal | StreamChunk | Control
    delivery: DeliveryClass,   // Durable | EphemeralLatest | EphemeralWindow | RequestResponse | StreamChunk
    seq: Seq,                  // owner-assigned order = (epoch: u64, counter: u64).
                               // epoch is persisted and bumped on every daemon
                               // start, so post-crash events sort strictly AFTER
                               // anything pre-crash even if the in-memory counter
                               // rewinds (deliver-first can ack a counter the ORM
                               // hasn't flushed yet — see §3.8). A bare u64 counter
                               // is NOT safe here.
    occurred_at_ms: u64,       // owner-stamped via an injectable clock (deterministic tests)
    correlation_id: Option<Uuid>, // command ↔ result, request ↔ response
    coalesce_key: Option<String>, // for EphemeralLatest
    headers: BTreeMap<String,String>, // routable metadata; airc routes on these, never parses payload
    payload: Bytes,            // OPAQUE. consumer-typed (Continuum JTAG/GridFrame, agent, …)
}
```

The server routes on `channel` / `target` / `headers` / `delivery` and **never
interprets `payload`**. That opacity is what keeps it generic across towers.

**Signature scope:** the sender signs the sender-authored fields only. `seq` is
owner-assigned metadata *outside* the sender's signature — otherwise a remote
owner re-injecting an event (§3.7) would invalidate the signature when it stamps
its own seq. Verification covers `{event_id, channel, from, target, kind,
correlation_id, headers, payload}`; `seq`/`occurred_at_ms` are owner-stamped and
covered (if at all) by a separate owner signature.

### 2.1 One message is parsed once, by its consumer (Joel, 2026-12-17)

airc is a bus. It routes on numeric headers, forwards a handle to the bytes it was given, and never brings a body into
memory as a structure. The one parse belongs to the consumer that needs the structure.

**What already holds** (read at `5c97517e`): the router passes `Arc<Envelope>` with the payload as shared `Bytes`;
`Kind` and `DeliveryClass` are enums; the IPC frame is a FlatBuffer, encoded once and shared by every listener
(`airc-daemon/src/shared_frames.rs`).

**What breaks it.** One JSON message from a peer, up to one listener:

| Hop | Work on the body or headers | Where |
|---|---|---|
| peer frame in | whole frame parsed as JSON, body into a value tree | `airc-transport/src/lan_tcp/adapter/connection.rs` |
| signature check | envelope encoded again, as CBOR, to get the signed bytes | `airc-protocol/src/canonical.rs` |
| onto the bus | body written back to JSON bytes; every header string cloned | `airc-lib/src/router_bridge.rs` `bus_envelope_for_inbound` |
| stored | body parsed again, to find a leading `@name`; one text row per header | `airc-bus/src/addressing.rs`, `bus_event_headers` |
| fan-out | header names and values compared as strings | `airc-bus/src/subscriber_index.rs`, `airc-core/src/headers.rs` |
| each client | body parsed again for every event it receives, wanted or not; headers cloned again | `airc-lib/src/daemon.rs` `project` |
| event kind | body opened on every `Event` to see whether it is an identity card | same function |

So the body is parsed three times and written twice before its consumer looks at it, and once more per further client.

**Measured** on the M5's store, the newest 5,000 events, 2026-12-17: bodies 2.01 MB, headers 1.02 MB. Sixteen keys cover
every header. Most values are ids or members of a small set, written as text: `airc.delivery_class` had one value in 2,108
events. `airc.channel_name` repeats a name the channel id already identifies.

**The shape.**

1. *Headers are typed.* A key airc or a known consumer owns is a numeric `HeaderKey`; its value is a 16-byte id, an enum
   number, or text only where the value is text. An open namespace keeps string keys for consumers airc does not know.
   Filters compile to numbers, and the store keeps the key and value in the same form.
2. *The sender states who is addressed.* A leading mention becomes a header written once by the sender, so the store never
   opens a body.
3. *A peer frame is the bus's own FlatBuffer.* The signature covers the sender's bytes as received. Checking it needs no
   second encoding, and the bytes that were checked are the bytes that are stored and forwarded.
4. *A client hands out the body as bytes.* `TranscriptEvent` decodes it when the consumer asks, and filters are applied in
   the daemon, so an unwanted event costs its client nothing. An identity card is named by its kind, never
   recognized by opening a body.

Each step is a format change where it touches the wire or the store: the version goes up, every node updates, and the old
form is deleted in the same change. Order: 4 (no format change), 2, 1, 3.

**Gate.** A counting test sends one message from peer to consumer and asserts body parses = 1 and body writes = 1, the
consumer's and the sender's own. A source check refuses a body parse in the bus, store, daemon or transport crates. Daemon
CPU, allocation and store growth are read on a live node before and after each step.

## 3. The layers (the "good efficient server")

### 3.1 Router — hot path, in-memory, sub-µs
Routing is a memory operation; it never touches the DB.

- **Subscription index:** `channel → SmallVec<SubscriberHandle>`, plus a
  header/kind predicate compiled per subscription. Lookup is O(1) on channel +
  cheap predicate eval. Pattern subscriptions (continuum's wildcard/elegant)
  compile to a predicate, so one subscription spans many rooms.
- **Endpoint/peer routing table:** `endpoint → route`, `peer → transport` —
  cached, folded from manifests once (not re-queried per send). Cross-machine
  routing is a table lookup.
- **Sharding:** the channel→subscriber map is sharded (e.g. `DashMap` or N
  mutex-striped maps keyed by `channel`) so unrelated rooms never serialize on
  one lock. No lock is ever held across an `.await`.
- **Dispatch:** publish → assign lamport → index lookup → push into each
  subscriber's bounded channel. Sub-µs for in-process; one hop for IPC clients.

### 3.2 Hot ring — per-channel recent-event cache
- Each active channel has a fixed-capacity in-memory ring of recent envelopes.
- Serves **live fan-out** and **tail-N / replay-of-recent** entirely from RAM.
- The ORM is consulted **only** for cold/deep replay past the ring. Common case
  (live + recent backfill on widget/persona mount) never hits disk.
- Idle channels keep a tiny ring (or drop to zero) — many rooms stay cheap.

### 3.3 ORM durable tier — `airc-store`, done right
- `events(channel, lamport, event_id PK, occurred_at, kind, delivery, headers,
  payload)`; index `(channel, lamport)`; SQLite WAL.
- **Single writer = the owner daemon** → no write-lock contention (this is what
  makes SQLite fast here). Prepared-statement cache. **Batched appends** (group
  commit on a short timer / N-events).
- **Deliver-first, persist-async:** publish fans out + rings *before* the ORM
  write; a write-behind task persists `Durable`-class envelopes. Delivery latency
  is the broadcast, never the fsync. Durability source of truth is the ORM; a
  crash loses only un-flushed tail, replayable from peers.
- **Only `Durable` events become rows.** This is the efficiency keystone:
  high-frequency ephemerals never hit the DB (see 3.4).

### 3.4 Presence / ephemeral cache — coalesced, in-memory
- `EphemeralLatest` (presence, typing, resource-pressure, signaling churn,
  media keepalives) is coalesced **latest-wins by `coalesce_key`** in an
  in-memory map with TTL — **not** one row per update. 1000 typing updates → one
  latest value. The firehose that would kill a DB never reaches it.
- Rebuildable from recent events; it's a projection, not a log.

### 3.5 Cursor engine — efficient replay
Writer reservation receipt (2026-10-04, card `f6ee0017`): file-WAL durable
replay now uses a bounded read-only pool owned by `SqliteDurableSink`; its
existing writer retains append, batch and epoch operations. Five read callers
migrated from the writer pool. Memory, temporary, URI, shared-cache and existing
read-only observation retain compatible single-pool behavior. The existing
ORM fixture holds a reader snapshot and queues replay while writes commit,
then checks stable snapshot, fresh replay, read-only enforcement and reopen.
All 16 existing sink tests passed. The unsupported SeaORM `sqlite://:memory:`
alias is explicitly rejected rather than claiming new support. Installed
adoption and fleet consumer/resource measurements remain outstanding; a
reserved writer does not remove external SQLite write-lock contention.
Retention repair receipt (2026-10-04, card `309566f9`): the existing
`EventRouter::run_write_behind` now retains a failed batch with capped backoff
instead of discarding it and leaving its ring pins indefinitely. The existing
ring reclaims only non-durable cache behind a pinned head; persisted durable
suffixes remain intact. Daemon construction injects its existing diagnostic
sink, and the shared diagnostic event adapter maps failure/recovery codes.
No additional writer, queue or persistence implementation was introduced.
The existing real SQLite router fixture now forwards `append_batch` and covers
failure, bounded rejection, non-durable flooding, recovery and replay: 2/2
tests passed. Bus unit tests passed 25/25; workspace Clippy with warnings denied
and formatting checks passed. Independent source review found no blockers.
Installed adoption and heap/consumer measurements remain outstanding; these
tests do not establish the observed allocator growth's complete cause.

- Cursor = `(seq, event_id)`, `seq = (epoch, counter)`; durable per-subscriber
  position. **Scoped per-owner-per-channel** — a channel's total order is
  authoritative only within one owner daemon. Cross-machine order of a shared
  channel is deliberately NOT assumed here (§9); slice 1 must not bake in a single
  global authority.
- **One atomic contract:** "deliver everything strictly after my cursor, then go
  live" — no poll gap, no double-delivery. **Precondition that makes "no gap"
  true:** a `Durable` ring entry is not evictable until the write-behind confirms
  it is persisted (§3.8), so the seam's deep-replay can never miss an event that
  is neither in the ring nor in the ORM yet. Recent from ring, deep from ORM via
  the `(channel, epoch, counter)` index, then attach to the live broadcast at a
  seam that admits no miss/dup.
- **Slow subscriber = lagged, never a stall.** Fan-out NEVER blocks on a slow
  `Durable` subscriber (that would head-of-line-block the whole shard). It is
  marked lagged, the live push dropped, and it resumes from the store via its
  cursor (§3.8).

### 3.6 IPC — sessions attach
- `attach{filter, from_cursor}` → server replays-then-streams. `publish{envelope}`
  → routed. `ack{cursor}` → durable cursor advance. Length-framed, the existing
  v4 protocol. The push stream is the `attach` long-response.

### 3.7 Grid transport — the daemon is the single grid client
- Envelopes whose `target`/route resolves remote are handed to the selected
  transport (LAN/Tailscale/relay/WebRTC); inbound remote envelopes are verified
  once and re-injected into the local router (so a remote `data:*` reaches local
  subscribers identically to a local one). The `grid-router-daemon` policy
  (BGP-style, from GRID-BUS) lives here.

### 3.8 Crash-safety, ordering & backpressure invariants
The preconditions that make §3.5's cursor contract actually hold under
deliver-first + persist-async. **Slice 1 implements these; it must not assume
them away** — they're where a naive cursor contract silently drops or reorders.

- **Generational order (`seq = (epoch, counter)`).** `epoch` persisted, bumped
  every daemon start; `counter` the in-memory monotonic. Deliver-first acks a
  `counter` before the ORM flushes it, so a crash loses the tail and a counter
  rebuilt from ORM-max would *reissue* numbers live subscribers already observed.
  Bumping `epoch` makes post-crash events sort strictly after anything pre-crash
  regardless of counter rewind. `(epoch, counter, event_id)` is the total order
  within one owner+channel.
- **Ring entries pinned until persisted.** A `Durable` ring entry is not evictable
  until write-behind confirms it's in the ORM — the precondition for "no gap"
  (otherwise an event can be neither in the ring nor persisted at a seam replay).
  Sets a **ring capacity floor ≥ max un-persisted backlog**.
  A failed batch stays with the same writer and retries with capped backoff;
  newer batches remain queued so admission backpressure bounds the accepted
  durable backlog. Only a successful append unpins the batch. Failure and
  recovery use typed diagnostics, with pinned counts and exponentially spaced
  failure reminders; diagnostics never enter the failing event queue.
  A pinned head does not retain unlimited non-durable traffic: the ring may
  reclaim those lossy cache entries behind it, but retains every durable there
  so the ring/deep-replay merge still sees a complete durable suffix. This
  does not change deliver-first receipts or eliminate the unflushed crash tail.
- **Durable receipt + `await_durable` opt-in.** Default receipt `(event_id, seq)`
  returns after fan-out, before persistence — correct for fire-and-forget chat.
  Durability-critical flows (a command/result the publisher acts on) pass
  `await_durable: true`; publish resolves only after the group-commit. Fast path
  stays default.
- **Bounded write-behind + explicit full policy.** Queue is bounded (≥ ring
  floor). When full: durable/`await_durable` publishers **block** (publisher-side
  backpressure); fire-and-forget sheds with a surfaced `WriteBehindSaturated`
  error. Never silently drop a `Durable`; never OOM.
- **WAL checkpoint off the hot path.** Sustained durable writes grow the WAL;
  checkpoints run on the writer task by cadence/size trigger, off the publish hot
  path, so they can't spike publish→subscriber p95 (§6 benches this).

### 3.9 Domain flow patterns (validated against Continuum recipes/academy/rooms/grid)
The entity/flow cut holds for all four domains (entities → ORM: RecipeEntity,
AcademySessionEntity, RoomEntity metadata, grid topology snapshot; flows → airc:
sentinel progress, academy curriculum/training/exam events, chat/presence/
membership, grid node/route/contract events). Four flow patterns must be
*first-class so slice 1 doesn't preclude them* (the primitives live in the
slice-1/2 envelope; the orchestration is realized in slices 3-4):

- **Long-running operations.** A `Command` returns a handle = its `correlation_id`
  immediately; progress arrives as `StreamChunk` events on that correlation;
  the terminal result is a `Durable` `CommandResult`. **Cancellation** is a
  `Control` envelope addressed to the `correlation_id` that the executor observes
  (academy `pause`/`stop`, recipe step abort). Covers academy training hours/days
  and sentinel/recipe pipelines — which today only emit on completion.
- **Fan-out / scatter-gather.** `target` may be a **capability/query** (e.g.
  `inference:* on a gpu peer`), which the grid-router resolves to a peer *set* —
  1-to-N addressing. Each replies tagged with the `correlation_id`. **Aggregation
  policy (all / majority / first / quorum / timeout) is a client/router concern**
  built on target-set + correlation — NOT a new substrate primitive. The GRID-BUS
  bid loop (`command:bid-request → bid-response → bid-accepted`) is the canonical
  realization. Slice 1 must include the capability/query `Target` variant + the
  `Control` kind so this isn't precluded.
- **Lease-bounded coordination waits.** A watcher of a long-running producer must
  rely on the producer's heartbeat — an `EphemeralLatest` presence / the existing
  `airc-work` claim lease (TTL + heartbeat) — to detect death (lease expiry → fail
  clean), never an indefinite `timeout=0` watch (today's teacher/student sentinel
  hang). "Watch with lease" = a subscription + a presence lease; no new primitive,
  but stated so coordination is crash-safe.
- **State-changes are events; snapshots are entities.** A room membership
  change, an academy status transition, a grid node join/leave is a `Durable`
  event on the relevant channel (`room:member:joined`, `node:joined`); the
  queryable *current* snapshot (room metadata + member list, session entity,
  routing table) is the ORM entity tier or an in-memory projection folded from
  those events. Mutations flow; queryable state is the entity. (This is the
  GRID-BUS migration for rooms — membership/presence/messages move onto the bus;
  room metadata stays ORM.)
- **Real-time avatar rooms (mixed persona + human, audio/video).** A call/VR room
  is ONE airc channel whose sessions are a MIX of AI personas and humans — same
  channel, same events, no distinction at the bus. airc carries the
  **control-plane**: signaling (offer/answer/ICE), participant join/leave,
  mute/speaking/turn state, call lifecycle. **Animated-avatar state — pose /
  expression / lip-sync at 60-90Hz per participant — is the canonical
  `EphemeralLatest` firehose:** coalesced latest-wins by `(channel, participant,
  state_kind)`, TTL'd, push-fanned, and **never an ORM row.** This is at once the
  hardest perf case (N participants × 60-90Hz × fan-out, sub-ms, zero DB — the
  existing `consumer_throughput` pose fixture already drives this) and the live
  proof that the ephemeral tier keeps the firehose off the ORM. Audio/video
  *frames* stay on the WebRTC media path; **airc coordinates the room, it never
  carries media.** The file-poll bus dies here; in-memory-coalesced + push is
  built for it.

## 4. Data flow

**Publish (hot):** `publish(env)` → assign `lamport` (atomic) → verify signature
**once** → router fan-out to local subscribers + append to channel ring (sub-µs)
→ if remote target, enqueue to transport → if `Durable`, enqueue to write-behind
ORM batch; if `EphemeralLatest`, update coalesced cache. Return receipt
(`event_id, lamport`) immediately.

**Subscribe:** `attach(filter, cursor)` → register predicate in the sharded
index → replay `(cursor, now]` from ring (recent) or ORM (deep) → flip to live
broadcast at the seam (no gap/dup) → push thereafter.

**Cross-machine:** local publish with remote target → transport → remote owner
verifies + re-injects → its local subscribers receive it. Symmetric inbound.

## 5. Concurrency model

- Tokio multi-thread. Per-channel sharding for the router; one **dedicated ORM
  writer task** draining a **bounded** batch queue (single writer, group commit).
- **Backpressure is on the publisher, never on fan-out.** When the write-behind
  queue is full the *publisher* blocks (or sheds with a surfaced error for
  fire-and-forget) — §3.8. Fan-out to subscribers is **never** blocked by a slow
  consumer: a lagging `Durable` subscriber is marked lagged and resumes from the
  store (§3.5); ephemeral drops-and-counts. Neither stalls the shard, so this
  doesn't contradict "no blocking across `.await`."
- **No lock held across `.await`; no global mutable state; injectable clock + seq
  counter** — the reliability invariant, and what makes §9's tests deterministic.

## 6. Performance targets (gated, not claimed)

- p95 publish→subscriber **< 20 ms** (in-process sub-ms; IPC low-ms).
- Idle subscription loop **< 1% CPU** (push, not poll — idle is truly idle).
- Room-per-activity: thousands of channels, idle ones ≈ free (cursor pays only
  for consumed events; no per-room file or poll).
- Ephemeral burst (typing/presence/signaling) does **not** touch the ORM.
- Bench: extend `crates/airc-lib/tests/fanout_bench.rs` with many-rooms,
  burst-ephemeral, deep-replay, idle-CPU, and a **sustained-durable-write** case
  long enough to trigger real WAL checkpoints (not just bursts) — proves
  checkpoint stalls don't blow p95.

## 7. What this deletes / replaces

- **`frames.jsonl` / `LocalFsAdapter` same-machine path — deleted.** Same-machine
  delivery is owner in-memory fan-out + IPC push.
- **N daemons per scope → one owner daemon.** Tabs/personas are sessions.
- **Continuum dual-write / mirror stack** (`src/system/airc-chat/*`,
  `continuum-airc-bridge.mjs`) — deleted per GRID-BUS; Continuum's Rust edge
  speaks generic envelopes to this server.

## 8. Maps onto existing crates

- `airc-store` — the ORM tier (reuse + harden: batching, prepared stmts, indexes).
- `airc-daemon` — becomes the owner daemon (router + ring + cursor engine + IPC).
- `airc-lib` — embeddable client + the in-process fast path (Continuum's edge,
  agents).
- `airc-ipc` — the attach/publish/ack session protocol (v4).
- Foundation already merged (L1/L2 PRs #1443-1456): EventClass registry,
  `AircEventTransport` seam, command scope, peer manifests, realtime-over-daemon-
  IPC, **lamport cursors**, contract-chain primitives. We finish on top of these.

## 9. Reliability invariants

Deterministic convergence (account-canonical identity → stable room_id); no
shared mutable global state (runtime or tests); **injectable clock + seq counter**
so tests are bit-deterministic; tests run against isolated embeddable owner
instances with explicit lifecycle (every spawned daemon reaped); durable path
never loses an event (§3.8), ephemeral drops counted; **every CI job green before
merge** (this repo doesn't enforce required checks — the merging agent verifies
each, esp. `windows-latest`; no `--auto`).

**Cross-machine ordering is an open problem, scoped OUT of slice 1 (and not
precluded).** When account-canonical identity lets two owner daemons write the
same `room_id`, each has its own `(epoch, counter)` authority — there is no single
per-channel total order across owners, so re-injection (§3.7) can interleave/dup.
Slice 1's cursor contract is therefore **per-owner-per-channel** (§3.5); the
cross-machine resolution (hybrid logical clock, or per-channel owner election)
lands in slices 4-5. Slice 1 must not inherit a single-global-authority
assumption that slice 4 then has to tear out.

## 10. Implementation slices (top-down, each benchmark + reliability gated)

1. **Owner daemon core:** in-memory router (sharded) + per-channel hot ring +
   ORM durable tier (batched, single-writer) + IPC attach/publish + cursor
   contract. **Delete the `frames.jsonl` same-machine path.** Bench: fan-out p95,
   many-rooms idle, deep replay.
2. **DeliveryClass + ephemeral coalescing** (`realtime_latest`, TTL) — keep the
   firehose off the ORM.
3. **Sessions:** Continuum Rust edge + agent sessions attach; one client API.
4. **Grid transport + router-daemon:** remote targets, manifest folding,
   BGP-style policy; cross-machine re-injection.
5. **Cross-machine convergence:** account-registry publish/refresh; same account
   converges across machines.
6. **Continuum embed + delete dual-write:** finish GRID-BUS migration steps;
   `src/system/airc-chat/*` deleted.

Slice 1 is the keystone and dissolves the file-poll, the leaked-daemon class, and
the macOS test-flake class structurally.

## 11. Battle-harden acceptance suite (the gate)

airc is hardened **in isolation** — every continuum use case is modeled as airc
envelopes + scripted sessions against isolated embeddable owner instances, with
**no continuum/Node dependency**. The test model *is* the production model
(§3.8/§9: isolated instances, injectable clock+seq, no global state, reaped). Each
test is deterministic and asserts an invariant; continuum's patterns are
*fixtures* (envelope shapes + session scripts), so we prove behavior under
realistic shapes before wiring the full stack. **A slice is not done until its
acceptance tests are green on every CI job.**

Harness: spin N isolated owner instances + M scripted client sessions; injectable
clock/seq; assert delivery, order, persistence, coalescing, lag, and latency.
Lives in `crates/airc-lib/tests/` (extends `fanout_bench.rs` for the perf cases).

### 11.1 Substrate reliability — gates slice 1-2
| Test | Asserts | Slice |
|---|---|---|
| convergence | 2 owners, same account → same room_id; A→B delivers | 1 |
| crash-safety/seq | kill before write-behind flush → restart never reissues a `seq`; epoch bumped; cursor monotonic | 1 |
| no-gap cursor | attach mid-stream (incl. ring eviction during deliver-first) → replay-then-live, zero miss/dup at seam | 1 |
| slow subscriber | one lagging `Durable` consumer never stalls fan-out to others; lagged→resume from store | 1 |
| ephemeral-off-ORM | 1000 `EphemeralLatest` updates → 0 ORM rows; only latest delivered (TTL) | 2 |
| many-rooms idle | 1000 idle channels ≈ 0 CPU; cheap create; one pattern subscription spans them | 1 |
| durable replay | late joiner catches up N from cursor (ring recent + ORM deep) | 1 |
| cursor pagination | tail-N from ring then page deeper through ORM via `(channel,epoch,counter)`; stable, monotonic, no dup across pages | 1 |
| `await_durable` | receipt only after group-commit; crash after receipt → event survives | 1 |
| perf gates | p95 publish→subscriber < 20ms under K subs + burst-ephemeral + **sustained-durable (WAL checkpoint)** | 1-2 |

### 11.2 Continuum domains (patterns as fixtures) — gates slice 3-6
| Test | Scenario (fixture) | Asserts | Slice |
|---|---|---|---|
| rooms | create room; sessions join/leave | `room:member:*` Durable on channel; room-list = snapshot + one pattern sub; voice/video signaling routes | 3 |
| chat | post from one session | Durable; delivered to all room sessions; late-joiner replay from cursor | 3 |
| presence | typing/online churn | `EphemeralLatest` coalesced; TTL expiry; never an ORM row | 2-3 |
| commands | `screenshot`/`ping` to an endpoint | routed to endpoint (env/grid scope); correlated `CommandResult` back | 3-4 |
| events | `data:users:created` broadcast | wildcard/pattern subscribers across sessions receive it | 3 |
| long-running | academy/recipe run | handle → `StreamChunk` progress → `Control` cancel honored → terminal `Durable` result; **lease-wait detects producer death** (no hang) | 4 |
| fan-out | command to N capability-matched peers | responses correlated; client quorum/first/timeout aggregation | 4 |
| grid | manifest broadcast; cross-machine dispatch | routing table folds manifests; remote command→result; contract chain (proposed→…→paid) replayable from cursor | 4-5 |
| cross-machine convergence | two machine owners, same account | same `#room` without pasted invite; per-owner-per-channel order respected | 5 |
| webrtc avatar room | mixed persona+human room; audio/video; animated avatars | signaling + participant/speaking lifecycle on airc; per-participant avatar pose 60-90Hz coalesced (`EphemeralLatest`, **0 ORM rows**); fan-out to all participants under p95<20ms; **media frames never enter airc** | 5 |
| continuum embed | `continuum-core` (Rust) embeds `airc-lib` | Rust-to-Rust send/subscribe; no Node; dual-write path absent | 6 |

Each row is one realistic, isolated, deterministic integration test. Together they
are the proof that airc carries *everything* continuum needs — before the full
stack is wired — and the regression wall that keeps it that way.

### Exact-header command reply handles

Command requests register an exact `airc.correlation_id` subscription before
publishing. The existing channel router indexes `HeaderFilter::Exact` (and a
necessary exact clause inside `All`) by borrowed header key/value lookups.
Publishing visits general subscriptions and the matching exact buckets, never
parses payload content, and passes `Arc<Envelope>` through the existing bounded
queues. Work is proportional to the event header count plus selected bucket
sizes and general subscriptions, rather than all pending commands in the room.
Remaining predicates and the command's room, author and requester checks still
apply. A registration's unique ID and owned stream guard remove exactly that
handle on drop, including an unpolled stream; empty buckets are removed too.

A live attach now registers without a ring snapshot or transcript page read.
Explicit cursor attaches and lag recovery retain the replay/live seam. No
polling, request-local history scan, or separate command bus is introduced.

This is not zero-copy IPC or session multiplexing: every pending command still
opens an IPC attach and waits for its registration acknowledgement. Each selected
IPC delivery still builds the airc-wire buffer and owned header values; CBOR
framing allocates its output, and the SDK decodes the selected body. Embedded SDK subscriptions
still share their existing decoded broadcast stream. Eliminating those remaining
copy/handshake costs requires a separate owner/session change; it is not implied
by router-side shared `Arc` delivery.
The regression tests measure routing work and boundary counts, not elapsed
throughput: 128 unrelated correlations select zero of 128 pending handles; 32
IPC handles see only their 32 replies plus 32 terminal fences after 64 unrelated
16 KiB publications. Baseline latency still needs a separate no-model measurement
of register/ack, local dispatch and serialization, with network transit and model
queue/inference time reported separately. No model or network speedup is claimed.
### IPC event payload borrowing and byte-string compatibility

Card 59b79686-2a1f-4253-9594-a21e08fde2b2 removes the intermediate
`Bytes::to_vec()` from live and buffered attach event emission. The typed
`Response::event_ref` borrows the already-encoded FlatBuffer through framing.
For each nonempty selected event this removes one payload-sized allocation and
copy, while preserving the exact CBOR integer-sequence representation and JSON
array. It does not reduce frame size, remove the FlatBuffer or CBOR output
allocations, optimize inbox pages, or establish an elapsed-time speedup.

Measured length-framed sizes for deterministic bytes cycling through 0..255:

| Payload bytes | Current/borrowed sequence frame | Candidate byte-string frame |
| ---: | ---: | ---: |
| 0 | 26 | 26 |
| 256 | 516 | 284 |
| 16,384 | 31,260 | 16,412 |
| 1,048,576 | 1,998,878 | 1,048,606 |

The byte-string candidate is **incompatible**: the installed `Response::Event`
`Vec<u8>` decoder rejects every tested size with “invalid type: byte array,
expected a sequence”. Production keeps the sequence encoding. A future migration
requires readers that accept both representations first, plus explicit
capability/version negotiation before a sender emits byte strings; JSON must
retain its array shape. The regression compares the borrowed and existing framed
CBOR bytes and JSON bytes exactly, then decodes with the unchanged response type.
Connection-tail attribution remains separate (card 1034c91d); no network, model,
or p99 latency improvement is claimed by this copy-boundary change.

### Local IPC publish phase attribution

Card 1034c91d-9a6d-43e1-a024-4215962634e2 adds opt-in observation to the
same `DaemonClient` connect/write/read path. Ordinary calls use a generic no-op
observer with no clock reads or allocations. Diagnostic callbacks report only
completed boundaries; an incomplete phase emits no completion, and decoded daemon
errors do report response completion. Callback work is inside the normal deadline.

The existing ignored many-room owner-core benchmark now records paired samples
for connection setup, request encode/write/flush, response wait/read/decode, and
total RPC duration. Request construction is outside these samples. Three callback
clock reads perturb the diagnostic path; no unconditional telemetry is enabled.
A failed operation aborts the measurement rather than silently discarding it.
Independent phase percentiles are not additive; the five slowest operations are
also printed with their actual paired phase durations.

Windows debug-profile baseline (15 concurrent publishers, 40 publishes each,
600 completed samples per run, zero failures/exclusions), three consecutive runs
of the cached test executable on 2026-09-15:

| Repeat | Publish wall ms | Total min ms | Total p50 ms | Total p95 ms | Total p99 ms | Connect p99 ms | Write p99 ms | Response p99 ms |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 161.044 | 0.204 | 0.319 | 1.160 | 64.435 | 64.098 | 0.360 | 0.710 |
| 2 | 157.338 | 0.216 | 0.322 | 0.895 | 64.943 | 64.666 | 0.314 | 0.652 |
| 3 | 131.393 | 0.219 | 0.352 | 1.826 | 50.288 | 50.027 | 0.356 | 0.817 |

The slowest paired connect/total durations were 144.092/145.417 ms,
140.654/140.846 ms, and 102.170/102.851 ms. This localizes the observed tail
to the connection phase in these runs. That phase includes Windows pipe-name
resolution, blocking-open task scheduling, actual opens and busy retries; these
measurements do not distinguish those causes. The existing 15 ms busy backoff
remains unchanged. Minimum observed times are a baseline under this workload,
not a lower bound or a latency target proven achieved. Publish acknowledgement
excludes durable commit, remote network transport, and model execution. Release
and cross-platform measurements remain necessary before broader performance claims.
