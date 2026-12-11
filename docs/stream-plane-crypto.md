# Stream-plane crypto: sign the handle, not the frame

**Status:** design / spec (not yet built). Motivated by a profiled latency finding
(see `crates/airc-lib/tests/lan_latency_bench.rs` + `airc-diagnostics::timing`).

## The problem

airc wraps every transport in `SignedTransport`, which applies a **per-frame
Ed25519 signature** (`sign_envelope`). Measured cost: **~113µs per frame** (sign),
plus a matching inbound `verify` on the receiver.

For the **control plane** (commands, presence, lifecycle — discrete, low-rate)
this is correct and cheap *enough*: it provides **end-to-end authenticity that
survives relay hops**. A relay forwards a frame but cannot forge a peer's
signature; point-to-point TLS alone cannot give that (the relay terminates TLS).
So the app-level signature is doing real work on relayed control traffic — keep it.

For the **data/stream plane** (WebRTC media, UDP packet streams, high-rate
DataChannels) per-frame Ed25519 is a throughput killer. At media rates (tens of
frames/sec/track × many tracks × many peers) 113µs/frame of asymmetric crypto
dominates and does not scale.

## The model: two planes, keyed off `FrameKind` / `RouteClass`

| Plane | Traffic | Per-frame auth | Why |
|---|---|---|---|
| **Control** | commands, presence, lifecycle (`Message`/`Control` at command rate) | per-frame **Ed25519** | end-to-end authenticity across relays; rate is low |
| **Stream** | WebRTC media, UDP streams, high-rate DataChannels | **symmetric AEAD** under a once-signed session key | per-frame asymmetric crypto doesn't scale to packet rates |

The discriminator already exists: `FrameKind` → `RouteClass` (`route_class_for_frame`).
The signing policy in `SignedTransport` (or a policy layer above it) should branch
on it: **per-frame sign for control classes, session-key for stream classes.**

## Stream plane: sign the handle once, reuse the symmetric key

This is the standard pattern (DTLS-SRTP, QUIC, WireGuard, Noise):

1. **At stream/channel establishment**, run ONE Ed25519-authenticated handshake
   that establishes a shared **symmetric** key (X25519 ECDH → HKDF, authenticated
   by each peer's Ed25519 identity key — the same identities airc already pins).
2. **Per packet**, seal/authenticate with the symmetric key via **AEAD
   (ChaCha20-Poly1305)** — ~tens of ns/packet vs 113µs.

The **reuse** is the session key: pay the asymmetric cost ONCE at the handle, reuse
the symmetric key for every frame. The symmetric tag *is* the proof the packet came
from the authenticated session — identity is not re-proven per packet.

## airc-specific wiring

- **WebRTC media tracks** are already DTLS-SRTP session-keyed by the `webrtc`
  crate. Do NOT layer per-frame app-Ed25519 on media. Instead: at SDP-offer time,
  do ONE Ed25519 binding of the **DTLS fingerprint → airc peer identity** (sign the
  handle), then let SRTP do per-packet auth. This binds the media session to the
  pinned peer identity without per-frame asymmetric cost.
- **DataChannel + UDP envelopes** today go through `SignedTransport` (per-frame).
  Split by class: keep per-frame Ed25519 for the **control** DataChannel; for
  **stream** channels, Ed25519 the channel-open to derive a symmetric key, then
  AEAD per frame.
- **UDP** (`crates/airc-transport/src/udp`) is explicitly "wrapped with
  `SignedTransport`" today — for any stream-rate UDP use, route it through the
  session-key path instead.

## Secondary levers (control plane, only if ever needed)

- **Ed25519 batch verification** — verifying N signatures together is ~2× faster
  than N individual verifies; useful for inbound bursts.
- **Merkle-root signing** — one signature amortized over a burst of frames.

Both are secondary to the two-plane split; the split is the architectural fix.

## Build sequence

1. **[done, #1261]** Per-stream **session-key** primitive (`airc_protocol::session`
   `StreamSession`: X25519+HKDF directional keys, ChaCha20-Poly1305 seal/open,
   replay window) + the Ed25519-authenticated X25519 **handshake**
   (`airc_protocol::handshake`). The crypto core, adversarially reviewed.
2. **[done]** Crypto-mode policy keyed off **`TransportKind`** (not RouteClass —
   the session lives on the connection-oriented transport, and a control-class
   frame can ride UDP). `route::policy::crypto_mode(TransportKind)`: only the
   packet-rate stream transports (`Udp`, `WebRtcDataChannel`) → `SessionAead`;
   every other transport → `PerFrameSign` (exhaustive match, so a new transport
   must explicitly choose — never a silent downgrade). Default unchanged.
3. **[next — the heavy integration]** Session lifecycle in the transport
   (see "Session lifecycle" below): per-peer session store, handshake-over-the-
   transport orchestration, and `SignedTransport`/a session layer dispatching on
   `crypto_mode`.
4. Bind WebRTC DTLS fingerprint → peer identity at SDP-offer (one signature).
5. Route stream-rate DataChannel/UDP through the session-key path.
6. Extend `lan_latency_bench` with a stream-rate (per-packet) measurement to prove
   the per-frame cost drops from ~113µs to ~tens of ns.

## Session lifecycle (slice 3 integration — the heavy part)

The crypto core + policy are in place; wiring them into the live transport is the
remaining work, and it is a **coordinated wire-lane change** (it touches frame
dispatch + connection lifecycle). Design:

- **Per-peer session store.** A `DashMap<PeerId, StreamSession>` (or per
  `(PeerId, TransportKind)`) holds the live session. Absent = not yet handshaked.
- **Handshake over the transport.** On first stream-class frame to a peer with no
  session, run the `handshake` exchange as two control frames (`HandshakeInit` /
  `HandshakeResp` ride the existing per-frame-signed control plane — they ARE the
  "sign the handle"), then install the resulting `StreamSession`. Queue or briefly
  block the triggering frame until the session is up; surface handshake failure
  loudly (no silent plaintext fallback — `[[no-fallbacks-ever]]`).
- **Dispatch on `crypto_mode`.** A session-aware transport layer (above or beside
  `SignedTransport`) consults `crypto_mode(transport_kind)`: `PerFrameSign` →
  today's `SignedTransport` path unchanged; `SessionAead` → `session.seal` on
  send, `session.open` on receive, with the routing headers as the AEAD `aad`.
- **Rekey.** On `SessionError::CounterExhausted` (or a time/byte budget), re-run
  the handshake and swap the session. Counter exhaustion is astronomically far;
  the budget is the practical trigger.
- **Ordering vs the replay window.** UDP reorders — the 64-wide window already
  tolerates it; out-of-window reorder is dropped (acceptable for a stream).

This stays in the airc transport/wire lane; coordinate before landing.

## Non-goals

- Do **not** drop the per-frame Ed25519 on the control plane — it is the relay
  end-to-end authenticity guarantee.
- Do not micro-optimize per-frame Ed25519 as the primary fix; the architectural
  split is the fix.

## The stream channel: one carrier for files, audio, video and inference

**Status:** design, 2026-12-10 (card 6daa53cb). Joel: "use the same thing we're gonna stream video
with, ring buffers ... even parallel ideally"; "We need it for audio, video and inference."

**What it replaces.** Bulk bytes ride the control plane today. Measured on PR #1727 (a file fetched
as one addressed command per block): a 1,048,576 B block is 13,185,348 B on the wire (CBOR integer
array for the payload, again for its ciphertext, then the adapters' `serde_json::to_vec(&frame)`),
with a per-frame Ed25519 signature, and moves at 0.4 MiB/s on loopback in a debug build. LAN TCP, UDP
and the WebRTC data channel adapters all frame as JSON, so no route is exempt.

**Where it sits.** `docs/architecture/AIRC-EVENT-SERVER.md` already owns the generic envelope
(`airc_bus::Envelope`: opaque payload, `kind` and `delivery` class), its binary codec (`airc-wire`,
FlatBuffers, payload zero-copy), the per-channel hot ring (§3.2) and latest-wins coalescing (§3.4).
None of that is rebuilt here. The stream channel is the carrier under §3.7, "the daemon is the
single grid client": how an owner hands bytes to another owner at stream rate. A lane's block is
opaque to it: an `airc-wire` envelope for a typed event, or a raw block of a blob. A lane class is
the carrier's guarantee for a delivery class, never a second vocabulary: `Durable`,
`RequestResponse` and `StreamChunk` ride `Ordered`; `EphemeralLatest` and `EphemeralWindow` ride
`Latest`. That chapter measured the same tax on local IPC (a 1,048,576 B payload is a 1,998,878 B
frame as a CBOR integer sequence, 1,048,606 B as a byte string, and the byte string is refused by
installed readers): the control plane's encoding is card 6daa53cb's other half, and it needs
capability negotiation; the channel needs none, because a peer without it never opens one.

**The layers** (Joel, 2026-12-10: "Networking, abstractions, support for standards, buffering,
high throughput udp, tcp, etc done right, ideally at the correct layer so as to be correctly
modular"). Five, each owning one thing and knowing only the layer below it:

| # | Layer | Owns | Never does | Where |
|---|---|---|---|---|
| 5 | Consumer | what the bytes mean: a file, a token stream, a pose, a call | open a socket, pick a route, retry | `airc file`, continuum |
| 4 | Envelope | the typed event and its opaque payload | transport or crypto | `airc-bus`, `airc-wire` (built) |
| 3 | Lane | a stream's guarantee end to end: order, the resume point, backpressure to the producer, which carriers hold it now | I/O, clocks, loss recovery on a datagram path | `airc_protocol::stream_lane` (built: `Ordered`) |
| 2 | Channel security | who the peer is and that a block is theirs: keys from the peer session, one AEAD per block | framing policy, reliability | `airc_protocol::stream_channel` (built) |
| 1 | Carrier | moving bytes between two sockets on one path: its handshake, congestion control, loss recovery, pacing, NAT traversal | know a lane, a peer identity or a payload | `airc-stream` (the pump; adapters below) |

A carrier is one of two shapes and says which: a **reliable byte stream** or a **datagram path**.
Each adapter is a standard protocol used whole, never a private reimplementation of one:

| Carrier | Standard | Shape | For |
|---|---|---|---|
| TCP | the kernel's | stream | bulk on a LAN or tailnet. Measured above: the lane at 1.1-1.3x of a raw copy |
| QUIC | RFC 9000 streams, RFC 9221 datagrams, RFC 9002 congestion control (`quinn` on `rustls`) | both | every UDP path: lossy or long links, NAT, many lanes with no head-of-line blocking between them, connection migration when an address changes |
| WebRTC | ICE, DTLS-SRTP, SCTP data channels, RTP media | both, plus media tracks | anything a browser or a human's client joins: the call's audio and video, and a data channel where QUIC cannot reach |
| Relay | the existing relay route | stream | the bounded last resort when no direct path exists |

Two rules keep the layers honest. **Reliability over UDP is the carrier's, never the lane's:** the
lane does not retransmit, pace or estimate a round trip; it asks a stream carrier for a stream
(a QUIC stream per `Ordered` lane) and a datagram carrier for datagrams (`Latest` blocks), and a
hand-written UDP reliability scheme is refused at review. What the lane adds above any carrier is
what no carrier has: the resume point that outlives a connection, striping across several carriers,
and a producer held by the receiving consumer's pace. **Encryption is counted once:** a block is
sealed by the channel (end to end between the two identities, so a relay carries what it cannot
read); TCP on a LAN adds none. QUIC's own TLS is hop security the standard requires, and is where
the post-quantum key exchange enters first (`rustls` hybrid ML-KEM; today airc's X25519 session is
not post-quantum).

Buffering has one owner per layer and no layer hides a queue: the producer's ring (lane, sender),
the carrier's send buffer (the kernel's or QUIC's, sized by its congestion window), the reassembly
window (lane, receiver). Each is bounded and published, so a stall is attributable to one of three.

**What a byte costs on the way** (Joel, 2026-12-10: "avoid extra copies, serialization,
conversions of all kind... enums as headers, not parsed at body level"). The body is ciphertext to
everything between the two consumers, so nothing can parse it and nothing tries: every routing
decision reads the 26-byte header (lane, class and end as flag bits, position, length), fixed
binary, no text. Counted in the code as of the file consumer:

| Side | Touches of a payload byte | |
|---|---|---|
| Receive | carrier -> frame buffer (the read), opened in place, written from that same buffer | no copy of ours; the buffer is reused for the next block |
| Send | source -> ring (the read), ring -> frame buffer (one copy), sealed in place, written | ONE copy of ours: the ring keeps what is unconfirmed so another carrier can repeat it |

Still owed, named so they are not forgotten: the send-side copy goes when a block is read from
the source straight into its frame and a re-readable source (a file, a KV block) is re-read on
carrier loss instead of kept in a ring; a block held out of order behind a slower stripe is copied
once (striping, C3); the three control asks of a file transfer are JSON on the addressed session
(three a file, not per block) and their kind is a string header, which the binary envelope work
(card 6daa53cb) replaces with an enum.

**Not built and not measured:** the QUIC carrier, the WebRTC data-channel carrier, striping. The
existing `UdpAdapter` stays what it says it is (interrupt-style events); stream traffic does not go
through it.

**The object.** A `Channel` is opened between two peers and holds `Lane`s. A lane is one stream of
blocks with a declared class; a consumer writes blocks into a lane and reads blocks out of one, and
never sees a route, a socket or a retry.

| Lane class | Guarantee | Consumers |
|---|---|---|
| `Ordered` | every byte, in order, resumable from a byte offset | a file, a gene, a model, a mind's KV, an inference token stream |
| `Latest` | newest wins; a block past its deadline is dropped, never queued | avatar pose and animation, gaze, live telemetry |

**The live call is the first test** (Joel, 2026-12-10: "live to live chats between ais at low
latency, even across computers, live video avatars: seeing, hearing, speaking, learning, animated,
embodied, and together or add any number of humans"). Its audio and video do NOT ride this
channel: airc already owns them as WebRTC media tracks (`airc-lib/src/webrtc_media.rs`, Opus and
VP8 under SRTP with the browser-compatible jitter and congestion control a human participant needs;
`docs/architecture/WEBRTC-MEDIA-TRACKS-PLAN.md`, whose "next consumer proof" is this call). What
the call takes from the stream channel is everything beside the media: each mind's tokens as she
speaks (`Ordered`), her avatar's pose and animation (`Latest`), and the bulk a call sets up or
moves (a voice, a gene, her KV when she moves nodes). One peer connection's lifecycle carries all
three; nothing media-shaped is rebuilt here.

**The frame.** Binary, fixed header, no serde: `lane: u32, sequence: u64, offset: u64, flags: u8,
length: u32`, then the AEAD ciphertext of the block. The header is the AEAD's associated data.
No JSON, no CBOR, no per-frame signature: the proof a frame is the peer's is the session key.

**The key.** The addressed session a peer pair already holds (`SessionManager`, one
Ed25519-authenticated X25519 handshake, built and proven over LAN) is the handle that was signed
once. A channel derives its own directional keys from it with HKDF over the channel id, so opening a
channel costs no new handshake and a control-plane frame can never be replayed as a stream frame. The nonce is
the header's `(lane, sequence)`: one sender numbers a lane's blocks across every carrier, a re-sent
block is the same sealed bytes or a new sequence, and a channel id is never reused, so no pair
repeats under a key. A header's length is bounded (`MAX_BLOCK_BYTES`) before a carrier takes room
for the block. Built: `airc_protocol::stream_channel` (frame, keys, in-place seal and open).

**The ring.** Each lane's sender owns a fixed ring of preallocated blocks. A producer writes into
the ring and goes on; nothing awaits a reply per block. `Ordered` lanes advance on the receiver's
credit (a cumulative offset and a window, said as state, latest wins), and a full ring is the
producer's backpressure. `Latest` lanes overwrite their oldest block. The receiver's ring feeds its
consumer the same way; a file consumer writes at the block's offset and keeps a contiguous
watermark. That watermark is durable state of its own, never the part file's length: a late block
written past a gap extends the file, and a crash then would resume past the gap (Astra's review,
2026-12-10). The receiver holds blocks past a gap in its ring and writes only at the watermark, so
the part's length stays the resume point `airc_blobs::transfer` already stores; a ring that fills
behind a gap is the sender's credit running out, which re-sends the gap.

**Carriers, in parallel.** A channel rides one or more carriers at once: LAN TCP connections of its
own (never the control connection, so a file cannot starve a message), UDP, a WebRTC data channel
(unordered and unreliable for `Latest`), and the relay as the bounded last resort. `Ordered` blocks
carry their offset, so they stripe across carriers and land in any order; a carrier that dies only
shrinks the stripe. How many carriers and how large a block follow each carrier's measured rate,
never a constant.

**What a consumer is.** A file is `Ordered` blocks of a content hash, offered to one peer (the
store half, the offer marker and the `airc file` verbs of #1727 stay; its per-block ask/answer is
deleted). A live call is one `Latest` lane per track. Inference between nodes is an `Ordered` lane
of tokens out and, for a mind moving between nodes, her KV blocks.

**Validator first.** A loopback bench that runs in seconds on any machine: bytes per second and CPU
per byte for an `Ordered` lane against a raw TCP copy of the same bytes (the bound) and against
today's 0.4 MiB/s; p50/p99 block latency and drop count for a `Latest` lane at a 60 Hz pose rate. Each slice below lands with its number.

**Measured, C1** (M5, loopback TCP, release build, 512 MiB, 2026-12-10 21:17Z,
`cargo test --release -p airc-stream -- --nocapture`; one lane on one carrier, sender and receiver
each on a core):

| | MiB/s |
|---|---:|
| Raw `tokio::io::copy` of the same bytes (the bound) | 4,000-4,500 |
| The lane, AES-256-GCM, 256 KiB-1 MiB blocks | 3,400-4,000 (1.1-1.3x of raw) |
| The lane, ChaCha20-Poly1305 (ring) | 1,624 |
| The lane, ChaCha20-Poly1305 (pure Rust, the crate the session uses) | 607 |
| AES-256-GCM alone, one core | 6,000-6,500 |
| ChaCha20-Poly1305 (ring) alone, one core | 1,940 |
| #1727's first fetch, one addressed command a block (debug build; deleted) | 0.4 |
| `airc file fetch` on the channel, two real peers, 19 MiB past a resume point (debug build, 22:51Z) | 23.0 |

The lane runs at its cipher's single-core rate until the copy is the bound, so the cipher is a
typed choice made when a channel opens (`ChannelCipher`), by what the two hosts measure, and the
block size follows the same table: 64 KiB loses a quarter, 4 MiB a fifth. Not yet measured: two
machines, and a host without AES instructions.

| Slice | Lands | Done when |
|---|---|---|
| C1 | BUILT: the binary frame and channel keys (`airc_protocol::stream_channel`), the `Ordered` lane (`stream_lane`), its pump over any byte stream (`airc-stream`); then the channel opened over the addressed session with a TCP carrier of its own, and the file consumer on it | the #1727 two-peer test passes on the channel; loopback within 2x of a raw TCP copy |
| C2 | the ring and the credit window | a slow consumer holds the producer at the ring's size, measured; no per-block await |
| C3 | several carriers, striped | throughput rises with carriers on a link that has room; a killed carrier loses no byte |
| C4 | the QUIC carrier: an `Ordered` lane on a QUIC stream, `Latest` lanes on QUIC datagrams (and the WebRTC data channel), beside the call's media tracks | two minds on two machines in one call: pose at 60 Hz within the AR latency contract's LAN budget, tokens and media sharing one peer connection |
| C5 | the relay carrier | a transfer survives a route change mid-file with no caller involved |
