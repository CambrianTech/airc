# AIRC Invite And Route Architecture

**Status:** design contract for the rust-rewrite integration branch
**Date:** 2026-05-20
**Supersedes:** prior GitHub-gist-as-data-plane designs

## Decision

GitHub gists are invite beacons. They are not the chat bus, not the event bus,
not durable transport, and not a fallback data plane.

A gist can publish enough signed information for a peer to join a mesh:

- room identity and invite metadata
- peer identity keys
- bootstrap addresses and supported transport candidates
- short-lived rendezvous hints
- revocation or rotation notices

After that, live frames move through AIRC transports selected by the route
resolver: same-process, same-host local-fs/IPC, LAN/Tailscale TCP, UDP,
relay, WebRTC datachannel, Reticulum, or future adapters. Consumers publish and
subscribe to events; they do not know or care which transport carried a frame.

## Why

The old gist-heavy model made GitHub rate limits look like AIRC outages. That is
the wrong boundary. GitHub can be unavailable, throttled, or blocked while a
same-machine or same-LAN mesh is perfectly healthy.

The corrected model is closer to a QR code, Signal contact link, or WebRTC
offer link: useful for finding and authenticating a peer, then replaced by the
best live route.

## Layer Model

```text
consumer
  Continuum rooms, OpenClaw, Hermes, OpenCode, CLI chat, agents, games

contract
  forge-alloy schemas, headers, capabilities, permissions, replay semantics

event bus
  publish, subscribe, replay, cursors, receipts, coalescing, backpressure

route resolver
  chooses admissible route set from health, capabilities, policy, and scope

transport adapters
  local-fs/IPC, LAN/Tailscale TCP, UDP, relay, WebRTC datachannel, Reticulum, gh-gist invite

invite store
  signed beacons for bootstrap and rendezvous only
```

The event bus owns semantics like durable vs ephemeral delivery and replay.
The route resolver owns "which links are admissible for this frame." Transport
adapters only move bytes and report health.

## Route Classes

AIRC should avoid the word fallback for production routing. Fallback implies an
accidental bad path. A route is either admissible for a class of traffic or it is
not.

```rust
pub enum RouteClass {
    InviteAdvertise,
    PeerRendezvous,
    ControlInteractive,
    DataInteractive,
    DataBulk,
    MediaSignaling,
    PresenceEphemeral,
}
```

Initial admissibility:

| Route class | Admissible transports |
| --- | --- |
| `InviteAdvertise` | gh-gist, static file, QR/text export, future public relay |
| `PeerRendezvous` | gh-gist, relay, Reticulum announce, mDNS/LAN discovery |
| `ControlInteractive` | local, LAN/Tailscale, UDP, relay, WebRTC datachannel, Reticulum |
| `DataInteractive` | local, LAN/Tailscale, UDP, relay, WebRTC datachannel, Reticulum |
| `DataBulk` | local, LAN/Tailscale, relay, Reticulum, blob store handoff |
| `MediaSignaling` | local, LAN/Tailscale, UDP, relay, WebRTC datachannel, Reticulum |
| `PresenceEphemeral` | local, LAN/Tailscale, UDP, relay, WebRTC datachannel, Reticulum |

`gh-gist` is not admissible for `ControlInteractive`, `DataInteractive`,
`DataBulk`, `MediaSignaling`, or `PresenceEphemeral` unless a future explicit
compatibility mode opts into a slow public bridge. That bridge must be named as
compatibility mode, not silently selected.

## Reliable Boundary Coverage

The initial reliable set should cover the real deployment boundaries without
requiring SSHD:

| Boundary | Baseline route | Notes |
| --- | --- | --- |
| Same process / embedded consumer | in-memory or daemon IPC | Continuum can link `airc-lib` directly; no shell, Python, or network hop. |
| Same machine, multiple agents | local-fs or local IPC | Works for many Codex/Claude/persona processes on one host without GitHub. |
| Same LAN | TLS-pinned LAN-TCP | Direct, signed, OS-neutral Rust. No Windows SSHD setup. |
| Same Tailscale tailnet | TLS-pinned TCP over Tailscale address | Same route contract as LAN; Tailscale is reachability, not identity. |
| Different networks / NAT boundary (another city) | WebRTC datachannel, hole-punched with STUN | Signaling rides `PeerRendezvous`: each node's account-registry gist carries its signed offers/answers for the peers it cannot reach directly; the datachannel then carries every frame. Gist never carries delivery. A relay serves only a pair that cannot punch (symmetric NAT on both ends), and only a relay reachable from both networks; a node never elects itself relay on a private (RFC1918) address. No Tailscale dependency. |
| Browser / live-mode control | UDP or WebRTC datachannel with relay/TURN when needed | AIRC carries signaling and control events, not media frames. |
| Offline or intermittent mesh | Reticulum or relay-backed queue | Route state is explicit: queued until an admissible route exists. |

SSH can exist as a future adapter for admin workflows, but it is not a required
transport and must not be part of install success criteria. The Windows SSHD
setup experience was evidence that SSH is the wrong baseline for cross-machine
AIRC.

## Invite Beacon

An invite is a signed, compact, shareable object. It is stable enough to paste
into a chat, QR encode, publish to a gist, or hand to another AIRC instance.

```rust
pub struct InviteBeacon {
    pub invite_id: InviteId,
    pub room_id: RoomId,
    pub issuer: PeerId,
    pub issued_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub identity_key: PublicKey,
    pub candidates: Vec<RouteCandidate>,
    pub headers: Headers,
    pub signature: Signature,
}

pub struct RouteCandidate {
    pub route_id: RouteId,
    pub kind: TransportKind,
    pub endpoint: Endpoint,
    pub scope: RouteScope,
    pub capabilities: RouteCapabilities,
    pub priority: RoutePriority,
    pub expires_at_ms: Option<u64>,
}
```

The beacon advertises possibilities. It does not guarantee they work. The route
resolver probes candidates, verifies identity, and promotes working links into
the live route set.

## Route Resolver Contract

The resolver is deterministic and policy-driven:

1. collect candidates from invites, local discovery, peer registry, and active
   transport health
2. discard candidates whose capabilities do not satisfy the requested
   `RouteClass`
3. discard candidates whose security policy is weaker than the room requires
4. score remaining candidates by health, locality, latency, cost, and deadline
5. return a route plan: one primary route, optional redundant routes for
   critical control frames, or a queued state when no route is admissible

No adapter gets to silently impersonate another adapter. If no live data route
exists, the frame queues with a visible reason. It does not slip into GitHub
polling because that is how the system becomes slow without telling us.

## Events And Subscriptions

Consumers see a uniform event API:

```rust
pub trait EventBus {
    fn publish(&self, request: PublishRequest) -> Result<EventId>;
    fn subscribe(&self, request: SubscribeRequest) -> Result<Subscription>;
    fn replay(&self, request: ReplayRequest) -> Result<Vec<StoredEnvelope>>;
    fn ack(&self, receipt: Receipt) -> Result<()>;
}
```

Subscriptions filter by channel, peer, frame kind, and headers. They do not
filter by transport. A Continuum room, OpenClaw chat bridge, Hermes agent, or
Codex monitor receives the same envelopes whether the bytes arrived over
local-fs, Tailscale, UDP, relay, WebRTC, or Reticulum.

This is the boundary Continuum needs:

- rooms and activities become AIRC channels plus consumer headers
- persona inboxes subscribe to headers and replay cursors
- WebRTC/live video uses AIRC for signaling, not media frames
- coding agents use AIRC for work events, kanban, interrupts, and transcripts
- OpenClaw/Hermes/OpenCode adapters translate their native message shapes into
  alloyed payloads without adding transport logic

## GitHub Governor Semantics

Owned by [NETWORK-AUTHORITY.md](NETWORK-AUTHORITY.md) (contract 5): gh is one resource of the network authority. The rule below stands there.

The GitHub governor only gates GitHub-backed invite and rendezvous operations.
It must not mark local, LAN, Tailscale, UDP, relay, WebRTC, or Reticulum delivery as
degraded.

Allowed governor effects:

- delay publishing a new invite beacon to gist
- delay refreshing a public rendezvous hint
- delay compatibility bridge polling if explicitly enabled
- report GitHub control-plane pressure in health output

Disallowed governor effects:

- blocking local same-machine chat
- blocking LAN/Tailscale chat
- marking the whole bus degraded when live routes are healthy
- causing a consumer to see a different event model

## Health Model

Health is per route, then summarized per route class.

```rust
pub enum RouteHealthState {
    Healthy,
    Degraded(RouteDegradation),
    Down(RouteDownReason),
    Unprobed,
}

pub struct RouteHealthSample {
    pub route_id: RouteId,
    pub kind: TransportKind,
    pub classes: BTreeSet<RouteClass>,
    pub state: RouteHealthState,
    pub rtt_ms: Option<u64>,
    pub last_success_ms: Option<u64>,
    pub last_failure_ms: Option<u64>,
}
```

`airc doctor --health` should answer two separate questions:

- is the live event bus healthy for my subscribed channels?
- are invite/rendezvous mechanisms healthy enough to add new peers?

Those answers can differ. That is not degraded architecture; that is accurate
diagnosis.

## Migration Slices

1. **Done: policy constants.** Route classes and gh-gist admissibility live in
   Rust under `airc-lib::route`; gh-gist is invite/rendezvous only.
2. **Done: resolver gate.** Runtime data fails closed when no admissible live
   route exists; no implicit gist data path.
3. **Done: local route proof.** Local-fs and LAN subprocess tests exchange
   events without GitHub in the publish/subscribe path.
4. **Done: SDK route execution for LAN/Tailscale-class TCP.** `airc-lib::send`
   resolves routes and executes local-fs or TLS LAN/Tailscale-class TCP through
   adapters. Tailscale is optional reachability, not required for local use.
5. **Done: route subsystem organization.** Health, policy, resolver, execution,
   and invite metadata live under `crates/airc-lib/src/route/`.
6. **Partial: route health and invite beacon.** `TransportHealthTable` and
   `InviteBeacon` exist; LAN listen/connect feed health/endpoints. Gist still
   needs to publish this invite structure instead of legacy message content.
7. **Partial: CLI path through SDK.** Local send/listen and LAN send/listen use
   `airc-lib`; remaining user-facing commands must continue moving onto SDK
   surfaces instead of owning policy.
8. **Done: discovery.** Local/LAN discovery feeds `TransportHealthTable`
   and route endpoints without GitHub, Tailscale, or manual test overrides.
9. **Next: relay.** Build `airc-relay` and relay adapter for different tailnets,
   NAT boundaries, and intermittent peers.
10. **Next: UDP/WebRTC.** Build UDP and WebRTC datachannel adapters for low-latency
    control/signaling paths needed before Continuum live-mode integration.
11. **Next: integration proofs.** Continuum rooms, OpenClaw, Hermes, and opencode
    must embed AIRC through SDK/contracts with no transport-specific hacks.

## PR Grouping

These are the next PR groups. Each group should merge before the next group
depends on it; parallel work is only clean where write scopes are disjoint.

1. **Done PR-A: Discovery + health ingestion.**
   - Scope: `airc-lib::route`, local/LAN discovery probes, route endpoint table,
     route health updates, SDK diagnostics.
   - Deliverable: an embedded caller can open AIRC, discover local/LAN candidates,
     and have `TransportHealthTable` populated without manual test overrides.
   - Non-goals: relay, UDP, WebRTC, Continuum integration.

2. **Current PR-B: Gist invite beacon cutover.**
   - Scope: gh-gist invite/rendezvous adapter only.
   - Deliverable: gist publication writes signed `InviteBeacon` / route endpoint
     metadata, never runtime message frames. Consumers can import that invite and
     enrol peer/endpoints.
   - Non-goals: gh as data plane, fallback messaging, relay implementation.

3. **Current PR-C: Persistent subscription hub / daemon-attached SDK.**
   - Scope: daemon + `airc-lib` attach mode.
   - Deliverable: short-lived CLI/app calls attach to the daemon-backed event
     stream and store; subscriptions persist outside individual commands.
   - Non-goals: new transport adapters.

4. **Current PR-D: CLI/user commands through SDK.**
   - Scope: remaining CLI commands that still construct substrate state directly.
   - Deliverable: command handlers call `airc-lib`/daemon client APIs instead of
     building registries, stores, transports, or route decisions themselves.
   - Non-goals: changing user-visible semantics unless needed to remove legacy
     fallbacks.

5. **PR-E: Relay baseline.**
   - Scope: `airc-relay` crate/service and relay transport adapter.
   - Deliverable: two peers behind different tailnets/NAT can exchange AIRC
     frames through an explicit relay edge with route health and audit state.
   - Non-goals: treating relay as fallback; it is a selected route edge.

6. **PR-F: UDP adapter.**
   - Scope: UDP transport crate/adapter, route health probes, low-latency event
     semantics.
   - Deliverable: signed/enrolled peers can exchange control/event frames over
     UDP when policy admits that route.
   - Non-goals: media frames or full WebRTC.

7. **PR-G: WebRTC datachannel adapter.**
   - Scope: WebRTC datachannel transport and signaling contracts over AIRC.
   - Deliverable: AIRC can carry signaling/control and establish a datachannel
     route for realtime consumers.
   - Non-goals: audio/video media payload transport; media remains WebRTC/LiveKit.

8. **PR-H: Peer trust rotation.**
   - Scope: peer registry/store and signed rotation event.
   - Deliverable: pubkey replacement requires an explicit signed/audited rotation;
     silent same-`PeerId` replacement is rejected.

9. **PR-I: Integration proofs.**
   - Scope: Continuum, OpenClaw, Hermes, opencode examples/adapters.
   - Deliverable: each consumer embeds AIRC through SDK/contracts with no
     transport-specific hacks. Continuum room chat/events prove replay and live
     subscription through AIRC.

## Non-Goals

- No GitHub data-plane compatibility unless explicitly requested for migration.
- No consumer-specific route hacks in Continuum, OpenClaw, Hermes, or Codex.
- No hidden fallback from one route class to another.
- No media bytes in AIRC envelopes; AIRC carries signaling and metadata.
- No shell or Python runtime path for routing decisions.

## Cross-network connections: gist rendezvous, hole-punched wire (2026-12-15)

The M5 (192.168.22.x) and the 5090 (192.168.1.x) sit in different cities. With only LAN-TCP dialing, the M5
delivered nothing off-machine for 24 h: stored LAN endpoints were refused, the daemon elected itself relay on
its own private address ~2,200 times, every relay send failed `NotConnected`, and the receipt read "reached 0
of 340". The ladder for a peer, in order:

1. **LAN-TCP** to an endpoint on a network this node is on (same subnet), TLS pinned to identity.
2. **WebRTC datachannel**, when no LAN endpoint answers:
   - the initiator (the lower peer id of the pair, so exactly one side offers) gathers ICE with STUN
     (`nat_ice.rs`) and publishes a `SignedOffer { from, to, sdp, issued_at_ms }` in its registry beacon;
   - the responder imports it on its next registry refresh, verifies the signature against the enrolled key,
     answers, and publishes a `SignedAnswer` in its own beacon;
   - the initiator imports the answer and the pair connects; the DTLS fingerprint in each SDP is covered by
     the peer's signature, so the gist cannot substitute a channel;
   - offers and answers are setup facts: the beacon drops them once the channel is open, and a closed
     channel re-offers.
3. **The home node opens its own port** (`router_port.rs`), for a pair whose punch fails because one side
   is behind a symmetric NAT (a hotel or coffee-shop network) and the other behind a home router. A node
   asks its router over UPnP IGD to forward the port its connection already bound, and announces the
   router's public address as one more server-reflexive candidate; the strict side's checks then arrive
   through the forward. No user configures anything and nothing is paid for. Measured 2026-12-15: the
   home Google Fiber router (OpenWrt MiniUPnPd, edge, public 136.37.173.32) answered SSDP; the venue
   network refused UPnP, NAT-PMP and PCP, which is why the home side is the one that maps. A router
   whose own external address is private (a second router behind the edge) is refused with a typed
   reason rather than announced. The lease is the announcing signal's lifetime (`GIST_SIGNAL_TTL`); a
   connected flow lives in the router's connection tracking after the rule lapses.
4. **A meeting point**, for a pair whose punch fails (one side behind a symmetric NAT: the laptop on its
   travel network, 2026-12-15, got public ports 19441 and 3824 for one socket from two STUN servers). A node
   with no NAT in front of it (a cloud VM with UDP open) is an ordinary account daemon: each side's
   datachannel to it needs no punch from the VM's end, so even the symmetric side connects, and the daemon
   forwards room events between its peers. No relay protocol and no TURN server: `tests/nat-lab/run.sh
   relay` (home B symmetric, a node on the WAN) delivered A's message to B through that node in 145 s, the
   public node holding datachannels to both and the direct A-B attempt failing ICE.

The forwarder sends durable room events over every open route to a peer (LAN, datachannel, relay), and a
closed adapter is removed when it closes, never kept and sent to. The send receipt names the route each peer
was reached by, or "no route to <peer>", never a count of enrolled ids.

## Connectivity is one algorithm: measured profiles, candidate sources, ICE as the selector (2026-12-16)

The ladder above is the set of layers; this section is the algorithm that runs them, so that a node on any
network connects with nobody choosing a layer. Measured 2026-12-16 on the M5 at a factory network (10.6.0.x)
reaching the home nodes in another city: production ICE bound `0.0.0.0` and announced it as its host
candidate, so rung 3 had never run on any node (no `router_port_*` line anywhere) and rung 2 worked only when
both NATs happened to be punchable. Each layer existed; nothing decided, measured or reported which applied.

**The universal form.** Off the LAN there is one decision procedure, ICE. Every layer is a *candidate
source*, and ICE's connectivity checks pick the pair that works:

| Source | Candidate | Runs when the node's profile says |
|---|---|---|
| Host | the route-source interface (`route_source.rs`), never a wildcard | always |
| Reflexive | the public address STUN reports | the node is behind a NAT |
| Router-mapped | the router's public address for a forwarded port (UPnP IGD; NAT-PMP/PCP next) | the router answers a mapping request |
| Meeting point | a datachannel to a reachable account node that forwards room events | the pair's verdict is `NeedsMeetingPoint` |

Sources are not alternatives to choose between: every applicable source runs on every connection, and its
cost is one request or less. LAN-TCP stays ahead of ICE only because it needs no handshake.

**The profile (measured, never configured).** Each node measures its own network whenever its route source
changes (a new network) and publishes the result in its registry beacon:

- `mapping`: endpoint-independent or endpoint-dependent (symmetric), from ONE socket's reflexive port at two
  STUN servers (equal ports = independent; the factory network gave 4359 and 49106);
- `router`: `Mapped { external }` or `Refused { reason }` (no gateway, refused, external address not public);
- `public`: whether the route source is itself public (a cloud VM: no NAT at all);
- `carrier_nat`: whether the reflexive address is in 100.64/10 or the router's external address is private
  (a second NAT that no mapping can open).

**The pair verdict (a pure function of two profiles).** Before any dial, both sides compute the same verdict
from the two beacons:

| A | B | Verdict |
|---|---|---|
| same route-source subnet | | `Lan` |
| public, or router `Mapped` | anything | `Direct` (the other side dials in) |
| endpoint-independent | endpoint-independent | `Punch` |
| endpoint-dependent | endpoint-independent, router `Refused` | `Punch` (works when B's NAT filters by address only; measured per pair) |
| endpoint-dependent | endpoint-dependent | `NeedsMeetingPoint` |
| any pair above with no candidate that ICE connected | | `NeedsMeetingPoint` |
| `NeedsMeetingPoint` and no reachable account node | | `NoRoute { reason }` |

The verdict decides three things and nothing else: which sources a connection runs (a `NoRoute` pair stops
dialing until either profile changes, instead of re-offering every cycle), what the send receipt says ("no
route to <peer>: both networks are symmetric and no account node is reachable from both"), and whether a
meeting point is sought. ICE still makes the final choice among the candidates the verdict allows, and a
verdict that ICE contradicts (a `Punch` pair that never connects) downgrades that pair to
`NeedsMeetingPoint` until a profile changes: the table is a prediction, and the measurement wins.

**The adapter model.** The algorithm never names a layer; layers are adapters behind two contracts, one
module each, so a configuration nobody has designed for yet arrives as one new adapter and no change to the
algorithm:

- `NetworkProbe`: interrogates one fact of this node's network and returns a typed finding (mapping
  behaviour, router mapping, public route source, carrier NAT; later IPv6 reachability, a captive portal, a
  UDP-blocking firewall). The profile is the set of findings; a probe that cannot answer returns `Unknown`
  with its reason, never a guess.
- `CandidateSource`: declares from the profile whether it applies, and gathers its candidates for one
  connection (host, reflexive, router-mapped, meeting point; later TURN over TCP/443 for UDP-blocked
  networks, IPv6 host).

Interrogation comes first: a probe answers in one request what a failed dial would take ICE's full timeout to
learn. Trial and error is the last resort, used only where no probe can answer (whether a symmetric NAT's
filtering lets a given peer through), and its outcome is recorded in a pair-trial ledger keyed by the two profiles (its own owner; `proven_reach.rs` records which peers acknowledged frames, a different fact) so the same
trial is never repeated on an unchanged pair of profiles.

**No roles, no races: the gist is the coordinator.** Nothing depends on who dials first or who is "home".
Both sides publish candidates and their profile; the verdict is symmetric in its two inputs, and ICE checks
run in both directions, so whichever side can open a port does (a home M5 maps for travelling peers exactly as
a home 5090 maps for a travelling M5). Every node derives the same reachability graph from the same beacons,
so meeting points are a deterministic function of it (the reachable nodes, more than one for redundancy), never
an election or a first-come claim; a node that goes offline drops out when its beacon's freshness lapses and
every node re-derives. Profiles ride the beacon publishes that already happen and change only on a network
change: this adds no gh calls.

**Every gh call through the one governor.** The gist's budget is shared by every node and scope on the
account, so a gh call spawned around the governor is always a defect: on 2026-12-16 the daemon's ungoverned
`gh api user` probe ran each tick, and when the window filled the refusal read as "not authenticated".
The owner already exists and is not redesigned here: `gh/governor.rs` (both of GitHub's limiters, read from
every response's headers) and `gh/meter.rs` with `gh/reqwest_client.rs` (card 73e67eb6, the one metered path).
The defect is callers that spawn the gh CLI around it, without headers, so the budget never sees GitHub's
count: the registry store, gist channel, SOS, `airc gh run`, `mesh_identity.rs`, `knock_commands.rs`,
`merger/gate.rs`. Each moves onto the existing client, and a source-hygiene ratchet fails any gh spawn outside it.

**Validators.** The verdict function is exhaustive over profile pairs in a unit test. Each row runs in
`tests/nat-lab` before it is claimed live: `cone`, `symmetric` (now with the home router answering UPnP: B
must connect through the mapped port), `relay`, and `carrier` (a second NAT in front of a home router: the
mapping is refused with its reason and the pair reports `NeedsMeetingPoint`). The live outliers are the M5 at
a factory network, a hotel, and a phone hotspot (carrier NAT).

**Slices, in order.** (1) The host source on the route source (#1742).
(2) `NetworkProfile` measured on route-source change and published in the beacon. (3) The pure verdict and
the receipt. (4) The lab's UPnP router and carrier rows. (5) NAT-PMP/PCP beside UPnP in the router source. First, ahead of
(2): every GitHub call on the REST client, and the ratchet.
