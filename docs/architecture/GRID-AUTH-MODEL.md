# Grid Auth Model — the signed identity IS the token

**Status:** DESIGN PROPOSAL for review (M5 + Joel). Struct *shapes*, not shipped code. Security-critical — do not implement before sign-off.
**Lanes:** airc owns the typed auth structs (this doc); continuum / Hermes / OpenClaw consume them **by lib**, never reinvent auth.

## The principle

The substrate already has a cryptographic root: every airc identity is an Ed25519 keypair, every event is **signed** (`VerificationPolicy::Strict`), and `mesh_identity` is the account boundary. So **the signed identity IS the token** — every grid action is cryptographically attributable to a `peer_id`. We do **not** add bearer tokens; we add *typed, signed grants* over the crypto we already have.

Auth is therefore: **a single root of trust (the account owner's key) issuing signed statements that map a cryptographic identity → a typed `TrustTier` and typed capabilities.** No manual `grid/trust` dance, no string-bashed tokens, no per-consumer auth.

## What already exists (compose, don't reinvent)

| Piece | Where | Role in auth |
|---|---|---|
| Ed25519 identity + signed events | `airc-identity` / `airc-core` | the crypto root — actions are attributable to a `peer_id` |
| `MeshIdentity` | `airc-lib/mesh_identity.rs` | the account fence — "is this peer one of mine?" |
| `TrustTier` (`OwnMachine`/`OwnAccount`/`Friend`/`Untrusted`) | `airc-trust` | the typed grant level — `OwnAccount` literally means "same GH account, different machine" (the grid's separate `TrustLevel` enum — `Blocked`/`Provisional`/`Trusted`/`Owner` — is a distinct ACL type the bridge maps to/from) |
| `PersonaCapabilities { capability_tags: Vec<String> }` | `airc-core/persona.rs` | what a node can do/serve |
| `CapabilityRegistry` (match by tags, **rank by `trust_tier`**) | `airc-lib/capability_registry.rs` | routing already trust-gates capability |
| `external_identity.rs` | `airc-lib` | binding an external-system assistant (Hermes/OpenClaw) to a grid identity |

The only gaps this session surfaced: (1) the grid `NodeRegistry` doesn't carry `mesh_identity`, so it can't tell same-account from cross-account (M5's finding); (2) enrolled peers default to `Blocked`, forcing the manual `grid/trust` dance. Both are closed by the two structs below.

## Proposed structs

### A. `SignedMeshMembership` — same-account ⇒ default trust, cryptographically

Closes the manual-trust dance. The account owner's key signs a statement binding a peer to the mesh identity; the grid derives the default `TrustTier` from a valid, unexpired attestation — verifiable **offline**, no gist fetch.

```rust
/// A cryptographic attestation that `subject` belongs to a mesh identity
/// (a GitHub account = the owner's grid). The owner's key is the single
/// root of trust.
pub struct MeshMembershipAttestation {
    pub subject: PeerId,
    pub subject_pubkey: PublicKey,   // bind to the KEY, not just the uuid (no id-spoof)
    pub mesh_identity: MeshIdentity, // the account this membership is within
    pub default_tier: TrustTier,     // OwnAccount for a plain same-account member; owner may attest higher
    pub issued_at_ms: u64,
    pub expires_at_ms: Option<u64>,  // optional, for key/membership rotation
}

pub struct SignedMeshMembership {
    pub attestation: MeshMembershipAttestation,
    pub signature: Signature,        // owner identity's sig over canonical attestation bytes
    pub issuer_pubkey: PublicKey,    // the account-owner key (pin to the known owner on verify)
}
```

**Verify:** signature valid for `issuer_pubkey` over the attestation ∧ `issuer_pubkey` is the verifier's trusted account owner ∧ not expired ⇒ grant `subject` `default_tier`. This is the `mesh_identity → TrustTier` bridge as one signed struct.

### B. `SignedCapabilityGrant` — cross-account / external / fine-grained

For cross-account peers (another operator's grid), external-system assistants (Hermes, OpenClaw), or granting specific capabilities beyond a same-account member's default tier. Reuses the **existing capability-tag vocabulary** (`capability_tags`), so it composes with `CapabilityRegistry` routing.

```rust
pub struct CapabilityGrant {
    pub grantee: PeerId,
    pub grantee_pubkey: PublicKey,
    pub capabilities: Vec<String>,   // capability_tags — e.g. "ai/generate", "inference/serve"
    pub granted_in: MeshIdentity,    // the granting owner's grid
    pub issued_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub epoch: u64,                  // monotonic per grantee; latest wins (revoke = empty caps, higher epoch)
}

pub struct SignedCapabilityGrant {
    pub grant: CapabilityGrant,
    pub signature: Signature,        // granting owner's sig
    pub issuer_pubkey: PublicKey,
}
```

**Verify:** sig valid ∧ issuer is a trusted owner ∧ not expired ∧ `epoch ≥ last seen for grantee` ⇒ `grantee` holds `capabilities`. Revocation is a higher-epoch grant with empty `capabilities` (no separate revocation channel to keep in sync).

## How it plugs into the existing ACL

`grid/acl.rs::is_command_authorized(command, trust)` becomes the single consult point. Resolved trust for a caller =

1. `SignedMeshMembership` present + valid ⇒ its `default_tier` (the same-account floor), **else** `Blocked`;
2. `SignedCapabilityGrant` for the specific `command` tag ⇒ authorized regardless of tier (explicit delegation, incl. cross-account/external).

So the #1649 `ai/generate = Provisional` rule + a same-account membership attestation = a same-account peer can request inference with **zero manual steps**, while a cross-account/external assistant needs an explicit signed grant. Sensitive ops (`data/*`, pairing, trust) stay Owner-only.

## Why this is the elegant answer (and what M5 doesn't have to carry)

- **One root of trust:** the account owner's key. Everything derives from its signatures.
- **No bearer tokens, nothing to leak:** the signed identity + a signed grant are the credential; verification is offline + cryptographic.
- **Typed, not string-bashed:** capabilities reuse the registry's tag vocabulary; trust is `TrustTier`.
- **Consumed by lib:** continuum / Hermes / OpenClaw call airc's `is_command_authorized` + present grants; they write **no crypto and no auth of their own.**

## Extensibility — richer paradigms factor in later, *for free across every consumer*

The structs above are deliberately the **minimal signed-grant shape**, so stronger credential and provenance paradigms slot in *without changing the grant model*. And because they live in airc's shared libs, the day each lands in airc-lib, **continuum / Hermes / OpenClaw inherit it with zero auth code of their own.** That is the entire reason auth lives in the substrate.

### WebAuthn / passkeys (credential paradigm)

Nothing in `SignedMeshMembership` / `SignedCapabilityGrant` assumes Ed25519 — they're signed by *a* key. Make verification credential-agnostic: a `Credential` enum (`Ed25519`, `WebAuthn`/passkey, …) behind one `verify(message, signature) -> bool` seam. The grant structs are unchanged; only the signing/verification backend pluralizes. Passkeys then become a **hardware-backed credential adapter under the same grants** — a human (or an operator approving a high-tier grant for a new machine) authorizes with a platform passkey, no new auth model.

### forge-alloy Merkle chains (provenance / attestation)

forge-alloy is the contract/attestation pillar — a **Merkle chain of custody** where *the attestation IS the invoice* and *reputation IS verification rate*. An auth grant is itself a signed attestation — the **same shape** forge-alloy already chains. So a `SignedCapabilityGrant` / `SignedMeshMembership` can be a **leaf in the forge-alloy Merkle chain**: every grant + revocation anchored, giving auditable provenance ("who granted what, when, in which chain") and tamper-evidence for free. **Auth and provenance converge on one signed-statement substrate**, not two parallel ones.

### Multi-factor / threshold

The single-owner-signature model generalizes to multi-sig: make the signature a *set* with a per-tier threshold policy (e.g. a Trusted grant needs one owner sig; minting an Owner-equivalent grant for a new machine needs two factors — a passkey **and** the owner key). The grant body is unchanged; the verification policy gains a threshold.

The shape that welcomes all three: keep the grant **body** stable (subject, capabilities, mesh_identity, epoch, expiry) and let only the **proof** layer (credential type, signature set, Merkle anchor) grow.

## Merge authority: a team that governs itself (proposal, 2026-12-19)

Joel, 2026-12-19, asked whether a resident's passed review of a green PR may merge it in the continuum room with no
agent present: "Yeah and we can make it a setting that users or persona of credentials can approve later. People want
to manage teams of fully autonomous and learning persona which can delegate and don't need humans or agents at all,
and anywhere in between." And: "It's better to have a self sufficient system that learns how to govern itself."

**What exists.** The merge gate (`airc-cli/src/merger/review_gate.rs`, card 950b3093) already refuses a card without a
Passed review by someone other than the submission's publisher, on the latest submission, at the PR's head, on a PR
targeting the default branch. What it lacks is authority: it is a command a person starts, for whatever room they are
in, and it wakes on a 30 s tick.

**The setting is a grant, not a flag.** Authority to merge is a `SignedCapabilityGrant` to the peer that hosts the
gate. Nothing new is minted beside it; two things are added to it:

- **A typed scope.** A grant today covers a whole mesh and names capabilities as tag strings. Merging needs
  `MergeScope { room, repository, target_branch }` on the grant body, matched as values, so a grant for the continuum
  room's canary says nothing about `main` or another room. A grant with no scope confers no merge authority.
- **Delegation.** A grant may carry `may_delegate` with a depth. A holder re-grants any subset of her own scope to
  another peer, signed with her own key, and the verifier walks the chain to the owner's key: every link valid,
  unexpired, at its grantee's latest epoch, each scope contained in its parent's. Revoking a link (a higher epoch with
  no capabilities) ends everything below it. This is how a persona hands part of her authority to a teammate, and
  how a team runs with no human or agent holding the root day to day.

**The range Joel named is the set of grants in force**, not modes in code: nobody holds one (a person merges by hand);
a person or agent holds one for a room; a persona holds one and delegates; the owner grants the team's lead with
delegation and steps away.

**The gate reads it at the moment of merge.** Just before the SHA-pinned merge the hosting peer verifies its own chain
for that card's `(room, repository, target_branch)` and re-reads the latest verdict and card state. No valid chain is
a typed refusal (`GrantVerdict` plus `OutOfScope` and `ChainBroken`), recorded on the card. The gate keeps the
per-grantee epoch it last accepted in the store, so a replayed older grant is refused.

**It runs in the node and wakes on events.** A peer holding a valid grant hosts the gate for that scope as part of its
daemon. It wakes on the board's own events (a review, a submission, a card's state) and on CI completion relayed as an
event (card 7b35d0f4); at start and reconnect it reconciles the Review cards of its scopes once. A superseding
submission, a withdrawal or a later changes-requested invalidates a pending merge. Two peers holding grants for one
scope do not both merge: the merge is pinned to the judged head, and a lost response is settled by reading the PR.

**It learns from outcomes of the system, never from a grade on a member.** Each automatic merge leaves a typed record:
the card, the head, the grant chain it ran under, and what followed on the target branch (its next CI result, a
revert). Those records are what a grantor, human or persona, reads when she widens, narrows or revokes a grant. No
score is kept on a reviewer or an author.

**Order.** (1) `MergeScope` and containment, the gate's epoch store, the refusal types; (2) the node hosts the gate for
granted scopes, on board events; (3) delegation chains; (4) outcome records; (5) CI by relay. Slice 1 needs open
question 1 below answered, since a gate cannot verify a grant without knowing the owner's key; the real ed25519
verifier exists only in this module's tests today.

### Answer to open question 1 (Codex and Fable, 2026-12-20; signed off by Joel the same day: "Yeah go ahead. That works.")

The owner's public key is pinned per mesh at authenticated enrolment. Changes are distributed asynchronously by a
signed registry record or by peers, never fetched on the merge path. Ordinary rotation is a sequence of consecutive
versions, each signed by both the old and the new key; a node persists the highest version it verified, atomically. A
lost or compromised key needs independent recovery or a verified re-enrolment. The gate verifies its scoped chain and
the freshness of its revocation state locally, immediately before a merge; stale or unknown parks only that merge,
which wakes on a verified refresh and re-reads the head, the review and CI. A node that is offline cannot guarantee it
has seen a revocation at once, and the design says so rather than pretending otherwise.

## Open questions (for M5 + Joel — do NOT implement before answered)

1. **Issuer key = account owner key:** how does a verifier learn the trusted owner pubkey for a `mesh_identity`? (Pinned at enroll? Published in the account-registry root, itself owner-signed?)
2. **Attestation issuance:** does the owner machine mint `SignedMeshMembership` on enroll, or does same-account membership derive implicitly from account-registry presence (which already requires the account's GH token)? The latter is less crypto but weaker offline.
3. **Default tier for a plain same-account member:** Provisional (inference yes, mutation no) — confirm.
4. **External assistants (Hermes/OpenClaw):** do they get their own keypair + a `SignedCapabilityGrant`, bound via `external_identity.rs`? (Recommended.)
5. **Replay / clock:** `epoch` handles grant replacement; do we also need per-action nonces, or do signed events' existing ordering suffice?

See also: [PERSONA-GROUNDEDNESS.md](PERSONA-GROUNDEDNESS.md) (a citizen must be cryptographically grounded before it can be trusted), [IDENTITY-SCOPE-PEER-LIVENESS-MODEL.md](IDENTITY-SCOPE-PEER-LIVENESS-MODEL.md), [GRID-SUBSTRATE-AUDIT.md](GRID-SUBSTRATE-AUDIT.md).
