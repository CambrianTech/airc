//! Substrate-owned header keys.
//!
//! Adapters and consumers reference these by constant, not by stringly-
//! typed lookup. The substrate owns the `airc.*` namespace; consumers own
//! `forge.*`, `continuum.*`, `openclaw.*`, `hermes.*`, `opencode.*`, and
//! `x-*` (see substrate design doc, "Header namespaces" section).
//!
//! These keys are projections onto the headers map for adapters that can
//! only inspect headers (legacy or generic gateways). The authoritative
//! field is on `Envelope` itself (e.g. `Envelope.reply_to`), and a
//! mismatch between the structured field and the header projection causes
//! validation to fail (see `signature::verify`).

/// Tracing correlation id — flows end-to-end so cross-process traces can
/// join. Adapters echo this value unchanged.
pub const HEADER_AIRC_TRACE_ID: &str = "airc.trace_id";

/// Reply-to projection of `Envelope.reply_to`. Header-only adapters that
/// cannot read the structured field rely on this. If both are present
/// they MUST agree, or `verify()` rejects the frame.
pub const HEADER_AIRC_REPLY_TO: &str = "airc.reply_to";

/// Substrate priority hint — adapters may use this to influence transport
/// queue ordering. Values are consumer-defined strings; substrate does
/// not interpret them.
pub const HEADER_AIRC_PRIORITY: &str = "airc.priority";

/// Substrate deadline hint — adapters may use this to drop a frame whose
/// deadline has passed before delivering. Format: epoch milliseconds as
/// a decimal string.
pub const HEADER_AIRC_DEADLINE: &str = "airc.deadline";

/// Runtime consumer identity; owned by `airc_core::headers`, where the
/// self-echo rule that reads it lives.
pub use airc_core::headers::HEADER_AIRC_CLIENT;

/// Body-shape hint from the forge/alloy contract layer. The string names
/// a forge contract (e.g. `"forge.persona.turn"`); consumers that
/// recognise the contract decode the body accordingly. Substrate never
/// interprets this — it only routes on it.
pub const HEADER_FORGE_BODY_HINT: &str = "forge.body_hint";

/// Request/reply correlation id. Distinct from `airc.trace_id`:
/// trace_id is end-to-end observability that spans many events;
/// correlation_id pairs ONE request with ONE reply. The command-bus
/// helpers (`Airc::request` / `Airc::reply` / `Airc::await_reply`)
/// generate + match on this header. Format: UUIDv4 string.
pub const HEADER_AIRC_CORRELATION_ID: &str = "airc.correlation_id";

/// Command-kind label for the command-bus primitive. Consumers
/// own the vocabulary (e.g. `continuum.lora.invoke`,
/// `forge.hermes.agent_command`); the substrate carries it as
/// opaque routing metadata. Useful for receivers to dispatch
/// matching handlers without parsing the body.
pub const HEADER_AIRC_COMMAND_KIND: &str = "airc.command_kind";

/// Media projection of `Envelope.media`. Header-only surfaces (transcript
/// metadata, legacy adapters) that cannot read the structured `media` field
/// rely on this; the value is the JSON-serialized `Vec<MediaRef>`. The
/// authoritative field is `Envelope.media` — this is the projection onto the
/// headers/metadata map, mirroring [`HEADER_AIRC_REPLY_TO`].
pub const HEADER_AIRC_MEDIA: &str = "airc.media";

// ---------------------------------------------------------------------------
// Body-encryption convention — card 1224aac2 slice 2
// ---------------------------------------------------------------------------
//
// The substrate's wire crypto (frame signing, TLS-pinned transport) authenticates
// + opaque-wraps the on-the-wire frame. Consumers that need their bodies to be
// opaque ALSO to the substrate (defense-in-depth, content-key escrow, "even my
// own daemon can't read this") wrap the body with their crypto of choice (JWE,
// age, noise-box, whatever) BEFORE handing it to `publish`. The three headers
// below are the canonical labeling convention so:
//
//   - UI / renderer surfaces show `[encrypted: <scheme>]` instead of rendering
//     ciphertext as garbled text
//   - key-rotation jobs can find every event using a given key by `key_id`
//   - audit logs surface the scheme without decrypting
//
// Substrate ships the convention; consumers ship the crypto. Substrate does NOT
// validate any of these — set them or don't, the daemon routes opaque either way.

/// Body-encryption scheme identifier. Opaque consumer-defined string —
/// `"jwe.A256GCM"`, `"age.v1"`, `"continuum.aead.v1"`, etc. Absence of the
/// header is the substrate-visible signal that the body is plaintext.
///
/// Consumers MUST choose a scheme id that round-trips through their decode
/// path — the substrate compares it only for equality across events (key
/// rotation, audit grouping); never parses it.
pub const HEADER_AIRC_BODY_ENC_SCHEME: &str = "airc.body.enc.scheme";

/// Identifier of the key that encrypted this body. Free-form consumer string —
/// could be a UUID, a key thumbprint, a label like `"continuum.user.<uid>.v3"`.
/// Used by key-rotation jobs to enumerate events still encrypted under a
/// rotated key; the substrate does no key management itself.
pub const HEADER_AIRC_BODY_ENC_KEY_ID: &str = "airc.body.enc.key_id";

/// Additional authenticated data (AAD) the encryptor bound the ciphertext
/// to. Present when the consumer's scheme uses an AEAD that binds context
/// (room id, sender peer, intended audience, etc.) into the ciphertext. The
/// substrate stores + delivers it opaque; the decryptor must supply the same
/// AAD on decrypt or authentication will fail closed.
pub const HEADER_AIRC_BODY_ENC_AAD: &str = "airc.body.enc.aad";

/// Human channel NAME the sender addressed (e.g. `"general"`) — the
/// convergence key for cross-machine room delivery. Channel UUIDs are
/// derived from `(mesh_identity, name)`, so two machines whose identity
/// resolution diverged (gh unreachable on one → `local:<host>:<user>`
/// fallback) derive DIFFERENT UUIDs for the same room and every frame
/// between them dies as `unknown_channel` (the M5↔bigmama blind-room
/// bug: bigmama's `#general` derived under `local:unknown-host:unknown-user`
/// while M5 derived under the gh login). The name header lets the
/// receiving bridge re-derive the room under ITS OWN identity and
/// deliver into the room the operator actually reads — loudly
/// (`DiagnosticCode::ChannelNameReconverged`). Senders stamp it on every
/// room send; receivers treat it as a heal hint, never as authority
/// (only consulted when the addressed UUID binds NO local scope, and
/// only within an already-authenticated, enrolled-peer link).
pub const HEADER_AIRC_CHANNEL_NAME: &str = "airc.channel_name";

/// A base64-encoded, serialized `airc_lib::grid_auth::SignedCapabilityGrant` —
/// the owner-signed capability the caller PRESENTS so a receiving node can
/// authorize the command against it (the contracted-grid auth gate): verify the
/// signature + key-binding + mesh + expiry, then check `grant.grants(command)`.
/// Substrate-owned (`airc.*`) because it's a cross-cutting authorization concern,
/// not a per-consumer routing label. Opaque to the substrate; the receiver
/// decodes + verifies. See airc-lib `grid_auth`.
pub const HEADER_AIRC_CAPABILITY_GRANT: &str = "airc.capability_grant";

/// The publisher's DELIVERY CLASS, stamped so a receiver can route on it
/// WITHOUT decoding the body — presence vs durable is a header question,
/// not a payload question.
///
/// Values are the lowercase `DeliveryClass` names: `durable`,
/// `ephemeral_latest`, `ephemeral_window`, `request_response`,
/// `stream_chunk`.
///
/// Why a header and not "read the frame and see": every hop that has to
/// deserialize a body to learn how to treat it pays the cost of the whole
/// payload to answer a question the envelope could have answered. A
/// citizen's working attention filter is a hop too — it should drop a
/// presence line by reading four bytes of header, not by parsing the
/// glyph and thought behind it. Same rule the routing headers already
/// follow (`airc.priority`, `airc.deadline`, body_hint).
///
/// The daemon decides local persistence from the typed IPC field. The routed
/// forwarder overwrites this header from that typed field before signing;
/// the receiving router bridge uses it to preserve the delivery contract.
/// Missing headers on legacy frames mean durable; unknown explicit values
/// fail ingress. Subscriber filtering can inspect this without a body decode.
pub const HEADER_AIRC_DELIVERY_CLASS: &str = "airc.delivery_class";

/// Coalesce key for an `ephemeral_latest` frame: the router keeps ONE latest
/// value per `(channel, key)`. Carried as a header so it survives every hop
/// unchanged — the daemon IPC publish, the signed routed forward, and the
/// receiving bridge — without a wire-schema change. Presence uses
/// `presence:<peer>:<client>` (airc#1341).
pub const HEADER_AIRC_COALESCE_KEY: &str = "airc.coalesce_key";

/// Addressed-peers header for typed addressing of broadcast events.
///
/// Carried as a comma-separated list of peer short IDs (first 8 hex chars).
/// Set by `PublishTarget::NameInRoom` at publish time when names resolve
/// to peers in the room roster. `is_addressed()` checks this header so
/// consumers can detect being addressed without parsing message body text.
pub const HEADER_AIRC_ADDRESSED_PEERS: &str = "airc.addressed_peers";

#[cfg(test)]
mod tests {
    use super::*;

    /// Card 1224aac2 slice 2: the substrate's body-encryption convention
    /// must STAY in the `airc.body.enc.*` namespace — adapters + audit
    /// surfaces look up by exact string, so a rename here would silently
    /// break renderer / rotation tooling without a compile error.
    #[test]
    fn body_encryption_header_names_are_stable() {
        assert_eq!(HEADER_AIRC_BODY_ENC_SCHEME, "airc.body.enc.scheme");
        assert_eq!(HEADER_AIRC_BODY_ENC_KEY_ID, "airc.body.enc.key_id");
        assert_eq!(HEADER_AIRC_BODY_ENC_AAD, "airc.body.enc.aad");
    }

    /// what this catches: the channel-name header is the CROSS-VERSION
    /// convergence key for the blind-room heal — a sender on build N
    /// stamps it, a receiver on build N+1 looks it up by exact string.
    /// A rename would silently disable the heal with no compile error.
    #[test]
    fn channel_name_header_is_stable_and_substrate_namespaced() {
        assert_eq!(HEADER_AIRC_CHANNEL_NAME, "airc.channel_name");
    }

    /// Card 1224aac2 slice 2: every encryption header lives under the
    /// substrate's `airc.*` namespace and never collides with the
    /// consumer-owned `forge.*` / `continuum.*` / `openclaw.*` /
    /// what this catches: the addressed-peers header is a cross-version
    /// convergence point — `is_addressed()` reads it by exact string.
    /// A rename would silently break addressing detection with no compile error.
    #[test]
    fn addressed_peers_header_is_stable_and_substrate_namespaced() {
        assert_eq!(HEADER_AIRC_ADDRESSED_PEERS, "airc.addressed_peers");
        assert!(
            HEADER_AIRC_ADDRESSED_PEERS.starts_with("airc."),
            "{HEADER_AIRC_ADDRESSED_PEERS:?} must be in the substrate-owned `airc.*` namespace"
        );
    }
}
