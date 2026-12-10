# Wire Format: Binary Bodies — Design Document (v2)

## Problem

A 1,048,576 B payload in an addressed reply becomes **13,185,348 B on the wire** (12.6x):

1. `Body::Binary(Vec<u8>)` → CBOR int array via ciborium: each byte > 23 costs 2 bytes. ~2x expansion.
2. Addressed session wraps it in `SealedInner.payload`, then encrypts to `SealedFrame.ciphertext` — the ciphertext is again a CBOR integer array. Another ~1.9x.
3. LAN/relay transport serializes via `serde_json::to_vec(&frame)` — a decimal JSON array of every field, including nested UUIDs and strings. ~3.3x expansion from step 2.

This taxes **every addressed frame**, not only file transfers. The file fetch moved 2.3 MB in 5.63 s on loopback (0.4 MiB/s, debug build). A 4 MiB block exceeded the 16 MiB frame cap and was dropped as `FrameTooLarge`.

## Desired State

- Three fields serialize as raw bytes, not arrays of numbers:
  - `Body::Binary` → CBOR byte string (via `serde_bytes`) or FlatBuffers `[ubyte]`
  - `SealedInner.payload` → raw encrypted bytes in the envelope payload
  - `SealedFrame.ciphertext` → raw ciphertext in the wire frame
- LAN/relay transport uses existing `airc-wire` FlatBuffers codec instead of JSON.
- Same test reads under 1.1x; fetch moves at disk/loopback speed; `BLOCK_BYTES` rises to what the frame now carries.

## The Hard Constraint: Signed Bytes

Canonical signing computes over CBOR bytes of the envelope including its body. Changing how Body serializes changes signed bytes — old and new peers stop verifying each other's frames.

**This is a wire FORMAT bump.** Design that first, with the frame format, then the code.

---

## Option A: Wire Version Bump (All-or-Nothing) — No Compat Path

### Frame Schema Change

Add `wire_version: u16` to the signed portion of the envelope. All senders emit only v2; any other version is refused with a typed error.

```
Envelope {
  wire_version: u16,   // NEW: always 2 on this branch (no legacy)
  ... existing fields ...
}
```

### Body Serialization Change (v2)

`Body::Binary` switches from CBOR int array to `serde_bytes`:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Body {
    Json(serde_json::Value),
    #[serde(with = "serde_bytes")]  // CBOR byte string / wire bytes
    Binary(Vec<u8>),
}
```

For the FlatBuffers path (v2 LAN transport), Body is not serialized as CBOR at all — it's the raw payload in `[ubyte]`. The `wire_version` field lives in the envelope, so verifiers know which canonical form to use.

### Addressed Session Change (v2)

- `SealedInner.payload` stores ciphertext as raw bytes (not re-wrapped in CBOR int array).
- `SealedFrame.ciphertext` is a `[ubyte]` in the wire frame, not an integer array.

### LAN Transport Change (v2)

Switch from JSON serialization to `airc_wire::encode`:
- Uses existing FlatBuffers schema (`crates/airc-wire/src/schema/wire.fbs`)
- Zero-copy payload forwarding (already designed for media streaming)
- Same envelope routing fields, just different wire encoding

### Migration Plan: No Compat Path

1. **All peers deploy v2 simultaneously** — no mixed-version operation
2. Senders emit only v2 frames; any other version is refused with a typed error (`WireVersionUnknown`)
3. The old signer (v1 canonical form) is deleted in the same change that adds the v2 signer
4. **Rollback**: revert to v1 if deployment fails — but this requires all nodes on the mesh updating together, which partitions a node until it updates

**Operational cost:** A node that hasn't updated cannot communicate with updated peers (frames are refused by version). This is real: say it explicitly and let operators accept it rather than hiding behind a compat path.

**Pros:** No legacy code to maintain; clean migration boundary; no dual-path bugs.
**Cons:** Requires coordinated upgrade across the mesh; operational partitioning during rollout.

---

## Option B: Per-Session Negotiation (Gradual Rollout) — Discarded

Per-session negotiation was considered but discarded because:
1. The signing constraint means we can't have a "dual-mode" peer that transparently handles both formats for the same connection
2. Mixed-version sessions would still pay the 12.6x overhead, defeating the purpose
3. Joel's rule (DEVELOPMENT-DOCTRINE): "There is no legacy" — compat paths should not ship

However, per-session negotiation could work **independently** for the stream channel carrier (Fable's scope) without affecting this control-plane change. The wire_version field provides a clean boundary: v2 frames use FlatBuffers; non-v2 frames are refused outright.

---

## Recommendation: Option A Without Compat Path

This is the right design because:
1. The mesh is small (known peers with identity keys) — coordinated upgrades are feasible
2. Joel's "no legacy" rule means compat paths accumulate technical debt
3. The signing constraint already demands a clear version boundary — negotiation adds complexity without solving the core problem
4. Operational partitioning during rollout is an acceptable trade-off for eliminating 12.6x overhead on all future frames

### Implementation Order

1. **Add `wire_version` to canonical envelope** (airc-bus / airc-protocol)
2. **Change Body serialization**: `serde_bytes` for Binary in v2 mode; delete old signer, add v2 signer
3. **Fix addressed session**: raw bytes for SealedInner.payload and SealedFrame.ciphertext
4. **Wire LAN transport** to use `airc_wire::encode/decode` in v2 mode; refuse non-v2 frames with typed error
5. **Store compatibility**: keep old canonical verifier for stored events (signatures were made over old bytes); no old signer needed — new code only signs v2

### Store Compatibility Note

Historical events signed before the bump must still verify from the store. The `wire_version` field in the envelope allows verifiers to select the correct canonical form:
- Stored events with no version → use old verifier (backward compat for history)
- Events with `wire_version = 2` → use new v2 verifier
- This is a **verifier** distinction only; all new signing uses v2

Test case: an event signed before the bump still verifies from the store after it.

### Files Affected

- `crates/airc-bus/src/envelope.rs` — add wire_version to Envelope struct
- `crates/airc-core/src/body.rs` — serde_bytes for Binary, delete old signer
- `crates/airc-protocol/src/canonical.rs` — v2 canonical form; keep old verifier for store only
- `crates/airc-transport/src/lan_tcp/adapter/mod.rs` — switch to airc-wire codec; refuse non-v2 frames
- `crates/airc-transport/src/signed.rs` — pass version through signing flow
- `crates/airc-lib/src/addressed/session.rs` — raw bytes for ciphertext/payload
- `crates/airc-wire/src/schema/wire.fbs` — add wire_version and signature fields if not present

### Test Plan

1. **Loopback validator:** Same 1MB binary payload, v2 path: <1.1x vs original
2. **Cross-version refusal:** Non-v2 frame → `WireVersionUnknown` typed error (not silent acceptance)
3. **Store compatibility:** Pre-bump signed event verifies from store after bump
4. **Signing correctness:** All new events sign and verify under v2 canonical form

---

## Appendix: The 12.6x Breakdown (Measured Order)

| Stage | Input Size | Output Size | Multiplier | Notes |
|-------|-----------|-------------|------------|-------|
| Body::Binary raw bytes | 1,048,576 B | — | 1x | Original payload |
| ciborium int array (Body) | 1,048,576 B | ~2,097,292 B | ~2.0x | `{"kind":"binary","value":[num,...]}` CBOR integer array |
| SealedFrame ciphertext (CBOR int array) | ~2MB | ~3,997,169 B | ~1.9x | Ciphertext re-encoded as CBOR int array again |
| serde_json frame serialization | ~4MB | ~13,185,348 B | ~3.3x | JSON decimal array of all envelope fields |

**Total: 12.6x overhead.** The dominant factor is step 4 (JSON serialization), but all three stages need fixing for a complete resolution.

## Appendix: Schema Gap

The wire.fbs schema currently has no `wire_version` or `signature` field — it encodes `airc_bus::Envelope`, while LAN adapters carry `airc_protocol::Frame`. Two options:
1. Add `wire_version` and `signature` to the FlatBuffers schema directly
2. Create a small outer frame wrapper around an airc-wire envelope that carries these fields

Option 1 is simpler if the schema can accommodate all Frame fields; option 2 preserves the existing wire schema as-is. This is the implementation decision to make before writing code.
