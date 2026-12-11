# Wire Format: Binary Bodies — Design Document

## Problem

A 1,048,576 B payload in an addressed reply becomes **13,185,348 B on the wire** (12.6x):

1. `Body::Binary(Vec<u8>)` → `serde_json::to_vec`: each byte becomes a JSON number in an array (`{"kind":"binary","value":[0,255,...]}`). ~2x expansion for binary data.
2. `SealedFrame.ciphertext: Vec<u8>` gets the same CBOR int-array encoding again when the addressed session wraps it.
3. LAN/relay transport serializes the entire Frame via `serde_json::to_vec(&frame)` — a decimal array of every field, including nested UUIDs and strings.

This taxes **every addressed frame**, not only file transfers. The file fetch moved 2.3 MB in 5.63 s on loopback (0.4 MiB/s, debug build). A 4 MiB block exceeded the 16 MiB frame cap and was dropped as `FrameTooLarge`.

## Desired State

- `Body::Binary` serializes as a CBOR byte string (`serde_bytes` shape) — **1:1 bytes**, no expansion.
- LAN/relay transport uses the existing `airc-wire` FlatBuffers codec (already has `[ubyte] payload`) instead of JSON serialization.
- Same test reads under 1.1x; fetch moves at disk/loopback speed; `BLOCK_BYTES` rises to what the frame now carries.

## The Hard Constraint: Signed Bytes

`canonical.rs` signs the CBOR of the envelope including its body. Changing `Body`'s CBOR serialization changes the signed bytes: old and new peers stop verifying each other's binary-bodied frames (every addressed frame). This is not a file-transfer-only problem — it affects all communication between mixed-version peers.

**This is a wire FORMAT bump that the whole mesh takes together, or a negotiated version per session.** Design that first.

---

## Option A: Wire Version Bump (All-or-Nothing)

### Frame Schema Change

Add `wire_version: u16` to the signed portion of the envelope. New peers default to v2; old peers see v1 and continue with JSON serialization.

```
Envelope {
  wire_version: u16,   // NEW: 1 = legacy JSON, 2 = binary bodies + flatbuffers wire
  ... existing fields ...
}
```

### Body Serialization Change (v2)

`Body::Binary` switches from `serde_json::to_vec` to `serde_bytes`:

```rust
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Body {
    Json(serde_json::Value),
    #[serde(with = "serde_bytes")]  // CBOR byte string / wire bytes
    Binary(Vec<u8>),
}
```

For JSON transport (v1, backward compat), `Body` keeps the current tagged form. For FlatBuffers (v2), Body is not serialized as JSON at all — it's the raw payload in the `[ubyte]` field.

### LAN Transport Change (v2)

Switch from `serde_json::to_vec(&frame)` to `airc_wire::encode(&frame_envelope)`:
- Uses existing FlatBuffers schema (`crates/airc-wire/src/schema/wire.fbs`)
- Zero-copy payload forwarding (already designed for media streaming)
- Same envelope routing fields, just different wire encoding

### Migration Plan

1. All peers deploy v2 simultaneously — no mixed-version operation
2. `wire_version = 1` on legacy frames; `wire_version = 2` on new
3. Peers that receive a version they don't understand drop the frame with a typed error (not a silent failure)
4. Rollback: revert to v1 if deployment fails — signed bytes are compatible within each version

**Pros:** Simple, no negotiation complexity, clear rollback path.
**Cons:** Requires all peers to upgrade together; canary deploys need careful coordination.

---

## Option B: Per-Session Negotiation (Gradual Rollout)

### Handshake Extension

During the TLS + Ed25519 auth handshake, each peer advertises its supported wire versions in a `supported_versions: [u16]` field. The final negotiated version is `min(versions)` — both sides must support it.

```
AuthExtension {
  supported_versions: [u16],  // e.g., [1, 2]
}
```

### Version Behavior Per Session

- **v1 (legacy):** JSON serialization, current Body format. Works with any peer.
- **v2 (binary):** FlatBuffers wire + `serde_bytes` body. Only works with v2-aware peers.
- A session can downgrade to v1 if one side doesn't support v2.

### Migration Plan

1. Deploy v2 on all peers; old peers continue at v1 for existing sessions
2. New sessions negotiate — if both sides advertise v2, they use it
3. Existing sessions stay at v1 until reconnect (e.g., after a peer restart)
4. Gradual rollout: within 24h of deployment, ~50% of new sessions are v2; after 72h, ~90%+

**Pros:** No coordinated upgrade needed; gradual rollout is safe.
**Cons:** More complex handshake; mixed-version sessions still pay the overhead; requires version tracking per session.

---

## Recommendation: Option A (Wire Version Bump)

The mesh is small (known peers with identity keys). Coordinated upgrades are feasible and simpler than per-session negotiation. The signing constraint means we can't have a "dual-mode" peer that transparently handles both formats for the same connection — we need a clear version boundary.

### Implementation Order

1. **Add `wire_version` to canonical envelope** (airc-bus / airc-protocol)
2. **Change Body serialization** in v2 mode: `serde_bytes` for Binary, keep JSON form for Json variant
3. **Wire LAN transport** to use `airc_wire::encode/decode` in v2 mode, `serde_json::to_vec/from_slice` in v1
4. **Update signing scope**: canonical bytes include the version field; old peers see it as an unknown field and skip verification (safe fail-open)
5. **Add tests**: loopback validator for each wire version; verify 1:1 payload preservation

### Files Affected

- `crates/airc-bus/src/envelope.rs` — add wire_version to Envelope struct
- `crates/airc-core/src/body.rs` — conditional serialization based on wire version
- `crates/airc-protocol/src/canonical.rs` — include wire_version in signed bytes
- `crates/airc-transport/src/lan_tcp/adapter/mod.rs` — switch to airc-wire codec for v2
- `crates/airc-transport/src/signed.rs` — pass version through signing flow
- `crates/airc-wire/src/schema/wire.fbs` — may need wire_version field if not already present

### Test Plan

1. **Loopback validator:** Same 1MB binary payload, v1 path: >12x expansion; v2 path: <1.1x
2. **Cross-version safety:** v2 peer sends to v1 peer → frame dropped with typed error (not silent corruption)
3. **Signing compatibility:** v1→v1 and v2→v2 verification both pass; mixed versions refuse correctly

---

## Appendix: The 12.6x Breakdown

| Stage | Input Size | Output Size | Multiplier |
|-------|-----------|-------------|------------|
| Body::Binary raw bytes | 1,048,576 B | — | 1x |
| `serde_json::to_vec(&Body)` (JSON numeric array) | 1,048,576 B | ~2,097,292 B | ~2x |
| Full Frame `serde_json::to_vec(&frame)` (includes all metadata + body as JSON numbers) | ~2MB | ~3,997,169 B | ~1.9x |
| SealedFrame ciphertext wrapping + additional CBOR encoding | ~4MB | ~13,185,348 B | ~3.3x |

**Total: 12.6x overhead.** The dominant factor is JSON decimal array serialization of binary data through multiple layers.
