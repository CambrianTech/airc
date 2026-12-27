//! Route discovery and health ingestion.
//!
//! Discovery reads substrate-owned state and turns it into route
//! health/endpoints. Consumers should not hand-edit route health just
//! to make normal local/LAN operation work.

use airc_core::PeerId;
use futures::stream::StreamExt;

use crate::error::AircError;
use crate::route::health::{TransportHealthSample, TransportHealthState};
use crate::route::invite::RouteEndpoint;
use crate::route::policy::{TransportKind, TransportRole};
use crate::Airc;

/// Card 625abe6d slice 1 — per-dial deadline. LAN/tailnet targets
/// complete a TCP+TLS handshake well inside this on any healthy
/// path; a SYN-dropping firewall otherwise pins the OS connect for
/// ~21s (Windows) to ~130s (Linux) PER endpoint, turning
/// `transport health` / `doctor` into a multi-minute hang — and a
/// poisoned registry document could plant tarpit endpoints
/// deliberately (#1120 sentinel blocking-2).
const PEER_DIAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Max peers dialed CONCURRENTLY in one route refresh. Per-peer dials
/// are independent, so the refresh wall-clock is `~max(single-peer
/// cost)` rather than the SUM of every unreachable peer's
/// `PEER_DIAL_TIMEOUT` — the serial sum hung `doctor --health` (and
/// any send-path refresh) for tens of seconds on a real account with
/// dozens of enrolled peers (41 on BIGMAMA: ~15 offline × 3s ≈ 45s).
/// Bounded so a large grid does not open hundreds of sockets at once.
const DIAL_CONCURRENCY: usize = 16;

/// One peer's route-dial result: the endpoints that failed to dial and
/// the endpoints skipped for being in backoff. Named so the concurrent
/// collection below doesn't trip clippy's `type_complexity` gate.
type PeerDialOutcome = (Vec<PeerDialFailure>, Vec<PeerDialSkip>);

/// Self-healing join (machine-vs-scope cert identity) — the PURE pin
/// decision: which identity a dial to `record_peer`'s stored endpoints
/// must expect in the TLS handshake.
///
/// A trust record can declare that its endpoints are HOSTED by a
/// different transport identity (`endpoints_peer_id` — the daemon whose
/// cert answers at the shared listener). Honor that mapping ONLY when
/// the declared host is itself enrolled: cert pinning stays strict — an
/// unknown identity is never dialed-for, so a poisoned mapping can at
/// worst redirect the pin to another already-trusted peer, never open a
/// door to a stranger. A self- or absent mapping pins the record's own
/// peer, exactly the pre-mapping behavior.
fn resolve_dial_pin(
    record_peer: PeerId,
    declared_host: Option<PeerId>,
    host_is_enrolled: bool,
) -> PeerId {
    match declared_host {
        Some(host) if host != record_peer && host_is_enrolled => host,
        Some(_) | None => record_peer,
    }
}

/// #10: is this enrolled peer a GHOST — no fresh contact within the freshness
/// TTL? A live peer's registry beacon refreshes `last_seen_ms` every cycle, so
/// a peer past the TTL is a dead container / abandoned scope whose stale
/// endpoint we should NOT keep dialing. Uses the same TTL as the registry's
/// liveness definition (one source of truth) and saturating-subs so a future
/// `last_seen` (clock skew, already clamped on import) reads as fresh, never
/// underflows.
fn is_ghost_peer(now_ms: u64, last_seen_ms: u64) -> bool {
    now_ms.saturating_sub(last_seen_ms) > crate::account_registry::DEFAULT_PEER_FRESHNESS_TTL_MS
}

/// #9: build the LEARNED dial candidates for a peer — its known-reachable
/// `learned_ip` paired with each STABLE port the peer already advertises (#8).
/// A peer that connected to us proved it's reachable at `learned_ip`, so even
/// if its PUBLISHED endpoint's IP went stale, `(learned_ip, advertised_port)`
/// is its real listener. Returns only NEW candidates (not already in
/// `existing`), de-duplicated, so a learned IP that already matches a stored
/// endpoint adds nothing.
fn learned_lan_candidates(
    existing: &[RouteEndpoint],
    learned_ip: std::net::IpAddr,
) -> Vec<RouteEndpoint> {
    let mut candidates = Vec::new();
    for endpoint in existing {
        // The peer's advertised port (LAN or Tailscale rung — same wildcard
        // listener under #8). `if let` (not `_ =>`) keeps the no-silent-fallback
        // gate's wildcard_enum_match_arm satisfied.
        if let RouteEndpoint::LanTcp { addr } | RouteEndpoint::TailscaleTcp { addr } = endpoint {
            let candidate = RouteEndpoint::LanTcp {
                addr: std::net::SocketAddr::from((learned_ip, addr.port())),
            };
            if !existing.contains(&candidate) && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// #1301 (caller side): pair every IP we know for a peer with the port its
/// transport host's IDENTITY derives — [`crate::lan::stable_lan_port`] —
/// because that is the one port knowable WITHOUT any advertisement.
///
/// Why this rung exists, measured live 2026-08-15 (BigMama -> M5): the peer
/// was enrolled, its Mac answered mDNS, its daemon was LISTENING on its
/// stable port — and every STORED endpoint for it carried a stale ephemeral
/// port from the pre-#1369 churn, so discovery dialed corpses and reported
/// "0 routes, 96 enrolled". The connection that finally worked was a human
/// running the derivation by hand: arp for the IP, `stable_lan_port(peer)`
/// for the port, `airc dial --expected-peer`. A user without a terminal
/// cannot do that, so the daemon must.
///
/// The port derives from the TRANSPORT HOST (the dial pin), not the record
/// peer: the listener binds the wire-owning scope's identity port, and a
/// record whose endpoints are answered by a declared host must derive from
/// that host (machine-vs-scope, same rule as the TLS pin).
///
/// Appended AFTER stored/learned candidates, not prepended: post-#1369 the
/// advertised port IS the stable port, so stored endpoints usually win and
/// this rung costs nothing. It pays exactly when the stored set is stale —
/// churn-era records, or a peer whose bind fell back — and failure-counted
/// eviction retires the corpses so this rung stops paying their timeouts.
fn identity_port_candidates(
    existing: &[RouteEndpoint],
    transport_host: PeerId,
) -> Vec<RouteEndpoint> {
    let derived = crate::lan::stable_lan_port(transport_host);
    let mut candidates = Vec::new();
    for endpoint in existing {
        // Same non-wildcard match discipline as `learned_lan_candidates`.
        if let RouteEndpoint::LanTcp { addr } | RouteEndpoint::TailscaleTcp { addr } = endpoint {
            let candidate = RouteEndpoint::LanTcp {
                addr: std::net::SocketAddr::from((addr.ip(), derived)),
            };
            if !existing.contains(&candidate) && !candidates.contains(&candidate) {
                candidates.push(candidate);
            }
        }
    }
    candidates
}

/// Card 625abe6d slice 1 — a stored peer endpoint that could not be
/// dialed during discovery. Surfaced on the snapshot (and printed by
/// `airc transport health`) instead of being swallowed: an offline
/// peer is normal, but the operator must be able to SEE that a dial
/// was attempted and why it failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDialFailure {
    pub peer_id: PeerId,
    pub endpoint: RouteEndpoint,
    pub error: String,
}

/// Card 7e3c9a1f — a stored peer endpoint that was NOT dialed this
/// refresh because it is still inside its dial-failure backoff window.
/// Distinct from [`PeerDialFailure`]: NO dial was attempted, so this must
/// NOT be reported as "a dial failed" (which would emit false
/// `PeerDialFailed` warnings every refresh and inflate the failure count).
/// Surfaced as its own channel so `airc transport health` can show "in
/// backoff" honestly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerDialSkip {
    pub peer_id: PeerId,
    pub endpoint: RouteEndpoint,
    /// Milliseconds of backoff remaining before this endpoint is dialed
    /// again. `0` when [`Self::dead`] (no timer applies — only a fresher
    /// advertisement revives a dead endpoint).
    pub remaining_ms: u64,
    /// Self-healing join — failure-counted eviction: `true` when the
    /// endpoint is DEAD (`DEAD_AFTER_CONSECUTIVE_FAILURES` consecutive
    /// failures, no fresher advertisement since) rather than in a timed
    /// backoff window. Surfaced distinctly so `transport health` never
    /// mislabels an eviction as a countdown.
    pub dead: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteDiscoverySnapshot {
    pub health: Vec<TransportHealthSample>,
    pub endpoints: Vec<RouteEndpoint>,
    pub connected_lan_peers: Vec<PeerId>,
    /// Peers reached over an open hole-punched WebRTC datachannel.
    pub datachannel_peers: Vec<PeerId>,
    /// Card 625abe6d slice 1: outbound dial attempts to stored peer
    /// endpoints that failed this refresh. Empty when every stored
    /// endpoint either connected or was already connected. A dial WAS
    /// attempted for each entry (≠ [`Self::peer_dial_skips`]).
    pub peer_dial_failures: Vec<PeerDialFailure>,
    /// Card 7e3c9a1f: endpoints SKIPPED this refresh because they are in
    /// dial-failure backoff — no dial was attempted. Surfaced (not
    /// silent) so the operator sees the backoff, but kept separate from
    /// `peer_dial_failures` so it is never miscounted/mislabelled as a
    /// failed dial.
    pub peer_dial_skips: Vec<PeerDialSkip>,
    /// #10: count of enrolled peers SKIPPED entirely this refresh because we
    /// haven't had fresh contact with them (no beacon within the freshness
    /// TTL) — dead Docker containers and abandoned self-scopes that linger in
    /// the trust store with stale endpoints. We don't dial them (each would
    /// burn a `PEER_DIAL_TIMEOUT` and bury live peers in failure noise), and a
    /// single count is surfaced rather than one skip per ghost (anti-spam).
    pub ghost_peers_skipped: usize,
    /// #1306: peers whose live connection was force-dropped this refresh
    /// because their flushed frames went unacked (the half-open purge —
    /// see [`crate::route::delivery_ledger::DeliveryLedger`]). Each is
    /// immediately eligible for re-dial in the SAME refresh pass.
    pub suspect_connections_dropped: Vec<PeerId>,
}

/// #1306: the lan-tcp health sample, derived from delivery accounting
/// when any exists. Pure — the decision is unit-tested independent of
/// forwarder/adapter machinery.
///
/// - `None` aggregate (no ledger, or no forward ever attempted): the
///   honest pre-traffic fallback — `Healthy`, rtt/success unmeasured.
/// - Some acks coming back: `Healthy`, with MEASURED rtt + success_ppm
///   (this is what retires `state=healthy (not measured)`).
/// - Every attempted peer currently suspect: `Degraded` — frames are
///   being flushed and nothing acks; the transport must stop being
///   advertised as usable-now even though sockets "exist".
pub(crate) fn lan_health_sample(
    aggregate: Option<super::delivery_ledger::DeliveryAggregate>,
) -> TransportHealthSample {
    let Some(aggregate) = aggregate else {
        return TransportHealthSample::healthy_direct(TransportKind::LanTcp);
    };
    TransportHealthSample {
        kind: TransportKind::LanTcp,
        role: TransportRole::Direct,
        state: if aggregate.all_suspect {
            TransportHealthState::Degraded
        } else {
            TransportHealthState::Healthy
        },
        rtt_ms: aggregate.best_rtt_ms,
        success_ppm: Some(aggregate.success_ppm),
    }
}

impl RouteDiscoverySnapshot {
    /// #1247 slice 4b — the relay self-election DECISION (pure, so the
    /// daemon's trigger is unit-tested independent of the loop).
    ///
    /// A node should promote itself to a relay when it knows peers exist
    /// but can reach NONE of them right now: no live relay route AND no
    /// directly-connected LAN peer. That's an isolated node that could be
    /// a meeting point for other isolated peers.
    ///
    /// The rule stays deliberately simple because slice 4a made
    /// reachability EMPIRICAL — a wrong "yes" is harmless (an unreachable
    /// self-elected relay accumulates no connections and its gist entry
    /// goes stale), so there's no need to predict our own reachability.
    /// `become_relay` is idempotent, so re-evaluating "yes" every refresh
    /// just re-advertises.
    pub fn should_self_elect_as_relay(&self, enrolled_peers: usize) -> bool {
        let has_live_relay = self.health.iter().any(|sample| {
            sample.kind == TransportKind::Relay && sample.state == TransportHealthState::Healthy
        });
        enrolled_peers > 0 && self.connected_lan_peers.is_empty() && !has_live_relay
    }
}

impl Airc {
    /// Refresh route health from substrate-owned discovery state.
    ///
    /// This does not invent Tailscale, relay, UDP, or WebRTC routes.
    /// Those adapters feed this table when their discovery/probes
    /// exist. Today it ingests:
    ///
    /// - local-fs: always healthy for the current local store/wire path
    /// - LAN-TCP: healthy when there is a bound LAN endpoint or an
    ///   active LAN peer connection
    ///
    /// Card 625abe6d slice 1: discovery also DIALS — every enrolled
    /// peer whose trust record carries endpoints gets an outbound
    /// connect attempt (cost order: LAN first, then tailscale) unless
    /// already connected. Outbound-only doctrine: this is the path by
    /// which a firewalled node reaches the mesh without ever opening
    /// an inbound port. Dial failures are recorded on the snapshot,
    /// never swallowed.
    pub async fn refresh_route_discovery(&self) -> Result<RouteDiscoverySnapshot, AircError> {
        // Card 7e3c9a1f: refresh this handle's in-memory verifier registry
        // from the trust store BEFORE dialing. The daemon's route-refresh
        // handle is opened ONCE at startup; peers that converge later (via
        // the account-registry gist import) land in the trust STORE but
        // not in this long-lived handle's `PeerKeyRegistry`. Dialing such a
        // peer then fails the TLS handshake — "server cert pubkey is not
        // enrolled" — so no connection forms and the RoutedForwarder has no
        // link to deliver room broadcasts over. (`lan-send` sidesteps this
        // by opening a fresh handle per call, which is why direct sends
        // worked while room broadcast did not.) This is the same refresh
        // the non-daemon send path already does in `send_frame_to_room`;
        // the registry is a shared `Arc`, so the live LAN adapter's
        // verifier sees the newly-enrolled pubkeys.
        self.sync_account_peer_registry().await?;

        // #1306: BEFORE trusting the connection map, drop sessions the
        // delivery ledger has proven half-open (flushed frames, no acks).
        // The dropped peers vanish from `connected`, so the dial pass
        // below re-dials them THIS refresh instead of skipping them as
        // "connected" forever — the half-open immortality bug.
        let suspect_connections_dropped = self.purge_suspect_connections().await;

        let (peer_dial_failures, peer_dial_skips, ghost_peers_skipped) =
            self.dial_stored_peer_endpoints().await?;

        let endpoints = self.route_endpoints()?;
        let lan_has_endpoint = endpoints
            .iter()
            .any(|endpoint| matches!(endpoint, RouteEndpoint::LanTcp { .. }));
        let connected_lan_peers = self.connected_lan_peers().await;
        if lan_has_endpoint || !connected_lan_peers.is_empty() {
            // #1306: MEASURED health when delivery accounting exists —
            // real rtt/success_ppm and Degraded when every attempted
            // peer is suspect. `healthy (not measured)` only as the
            // honest no-traffic fallback.
            self.upsert_transport_health(lan_health_sample(
                self.delivery_ledger()
                    .as_deref()
                    .and_then(super::delivery_ledger::DeliveryLedger::aggregate),
            ))?;
        }

        Ok(RouteDiscoverySnapshot {
            health: self.transport_health()?,
            endpoints,
            connected_lan_peers,
            datachannel_peers: self.datachannel_peers().await,
            peer_dial_failures,
            peer_dial_skips,
            ghost_peers_skipped,
            suspect_connections_dropped,
        })
    }

    /// #1306: force-drop every connected peer the delivery ledger marks
    /// SUSPECT (≥ [`super::delivery_ledger::SUSPECT_UNACKED_ATTEMPTS`]
    /// flushed-but-unacked frames). Emits one warn diagnostic per drop —
    /// this is the moment a silent half-open socket becomes a visible,
    /// self-healing event. No-op on handles without a ledger (non-daemon).
    async fn purge_suspect_connections(&self) -> Vec<PeerId> {
        let Some(ledger) = self.delivery_ledger() else {
            return Vec::new();
        };
        let adapter = self.inner.lan_tcp.lock().await.clone();
        let Some(adapter) = adapter else {
            return Vec::new();
        };
        let mut dropped = Vec::new();
        for peer in adapter.connected_peers().await {
            if !ledger.is_suspect(peer) {
                continue;
            }
            if adapter.drop_connection(peer).await {
                ledger.note_purged(peer);
                self.diag_sink().emit(
                    airc_diagnostics::DiagnosticEvent::warn(
                        airc_diagnostics::DiagnosticComponent::Transport,
                        airc_diagnostics::DiagnosticCode::SuspectConnectionDropped,
                        "live connection dropped: flushed frames went unacked — the \
                         session was presumed half-open and the peer will be re-dialed \
                         this refresh",
                    )
                    .with_field("peer", peer),
                );
                dropped.push(peer);
            }
        }
        dropped
    }

    /// Card 625abe6d slice 1 — outbound-dial every enrolled peer with
    /// stored endpoints. One successful connect per peer is enough
    /// (first endpoint to answer wins, in stored = cost order); a peer
    /// already connected over LAN is skipped entirely.
    ///
    /// Endpoint JSON that fails to decode is a hard error (version
    /// skew the operator must see), per the no-silent-fallback rule.
    /// CONNECTION failures are not errors — offline peers are a normal
    /// mesh state — but every failed attempt is returned for display.
    async fn dial_stored_peer_endpoints(
        &self,
    ) -> Result<(Vec<PeerDialFailure>, Vec<PeerDialSkip>, usize), AircError> {
        // Both registries: the machine-account wire root (where
        // account-registry import writes) FIRST, then the scope's own
        // store (where the CLI's `peer add --endpoint` writes).
        // Endpoints are MERGED per peer across both stores — #1120
        // sentinel blocking-1 proved that first-record-wins dedupe
        // lets an endpoint-LESS row from one store shadow the
        // endpoint-carrying row from the other (the import path
        // creates exactly that split), silently producing zero dials
        // on every real machine while single-store tests stay green.
        // Wire-root order first = fresh registry data dials before a
        // possibly-stale dev `--endpoint` override.
        let mut stored = Vec::new();
        if self.inner.wire_root != self.inner.home {
            stored.extend(
                airc_trust::load(&self.inner.wire_root)
                    .await
                    .map_err(|error| AircError::Transport(error.to_string()))?,
            );
        }
        stored.extend(
            airc_trust::load(&self.inner.home)
                .await
                .map_err(|error| AircError::Transport(error.to_string()))?,
        );

        let connected: std::collections::HashSet<PeerId> =
            self.connected_lan_peers().await.into_iter().collect();
        let lan = self.inner.lan_tcp.lock().await.clone();
        let mut failures = Vec::new();
        // Card 7e3c9a1f: endpoints skipped because they are in dial-failure
        // backoff — surfaced on the snapshot SEPARATELY from `failures` so a
        // skip is never mislabelled/counted as an attempted-and-failed dial.
        let mut skips = Vec::new();
        // Card 7e3c9a1f: one wall-clock read for the whole refresh drives
        // the dial-failure backoff (skip endpoints still inside their
        // quarantine window, stamp new failures, clear on success).
        let now_ms = crate::time::now_ms()?;

        // Merge endpoints per peer, preserving first-seen (wire-root)
        // order and dropping duplicates. A record whose endpoint JSON
        // this binary can't decode becomes a PER-PEER failure, not a
        // whole-refresh abort — one skewed record must not brick route
        // discovery for every other peer (the repo's version-skew
        // posture: tolerate what you don't understand, loudly).
        let mut order: Vec<PeerId> = Vec::new();
        let mut merged: std::collections::HashMap<PeerId, Vec<RouteEndpoint>> =
            std::collections::HashMap::new();
        // Self-healing join: the freshest endpoint-set stamp seen for
        // each peer across both stores — the failure-counted eviction's
        // revival signal (a fresher advertisement lifts a dead verdict).
        let mut advert_stamps: std::collections::HashMap<PeerId, u64> =
            std::collections::HashMap::new();
        // Self-healing join (#240): the freshest presence stamp seen for
        // each peer across both stores — proof-of-life that revives a DEAD
        // endpoint for a probe even when its endpoint set (and thus its
        // advert stamp) is unchanged. Same monotonic-max discipline as
        // `advert_stamps` (a stale store copy must never rewind it).
        let mut proof_of_life: std::collections::HashMap<PeerId, u64> =
            std::collections::HashMap::new();
        // Self-healing join (machine-vs-scope): each peer's declared
        // transport host — the identity whose TLS cert answers at its
        // stored endpoints. First-seen (wire-root) order wins, matching
        // the endpoint merge above; normalized on write, so any Some
        // here names a DIFFERENT peer than the record's own.
        let mut declared_hosts: std::collections::HashMap<PeerId, PeerId> =
            std::collections::HashMap::new();
        let mut ghost_peers_skipped = 0usize;
        let mut webrtc_candidates: std::collections::HashMap<
            PeerId,
            super::webrtc_dial::WebRtcCandidate,
        > = std::collections::HashMap::new();
        let proven = super::proven_reach::ProvenReach::from_ledger(
            &self
                .delivery_ledger()
                .map(|ledger| ledger.snapshot())
                .unwrap_or_default(),
        );
        for peer in stored {
            if peer.peer_id == self.inner.identity.peer_id
                || connected.contains(&peer.peer_id)
                || match &lan {
                    Some(adapter) => adapter.is_connected(peer.peer_id).await,
                    None => false,
                }
            {
                continue;
            }
            // #10: skip GHOSTS — enrolled peers we haven't had fresh contact
            // with (no beacon within the freshness TTL). A live peer's registry
            // beacon refreshes `last_seen_ms` every cycle, so this never skips a
            // reachable peer; but dead containers / abandoned self-scopes keep a
            // stale endpoint forever, and dialing each one burns a
            // PEER_DIAL_TIMEOUT and drowns the live peers in failure noise. A
            // connected peer is already skipped above; a freshly-enrolled peer
            // has `last_seen_ms` floored to `added_at_ms`, so fresh adds dial
            // normally. Same TTL as the registry's liveness definition (one
            // source of truth). An identity that ACKNOWLEDGED frames in this
            // daemon's life is never a ghost, whatever its beacon says: the
            // dial quarantine bounds the cost of re-dialing it
            // (`proven_reach` has the 44-hour partition this prevents).
            if is_ghost_peer(now_ms, peer.last_seen_ms) && !proven.proves(&peer) {
                ghost_peers_skipped += 1;
                continue;
            }
            // A fresh enrolled peer with no LAN session is a WebRTC candidate
            // whatever its stored endpoints say (it may have none: a node behind
            // a NAT advertises no dialable endpoint at all).
            let candidate = webrtc_candidates.entry(peer.peer_id).or_insert(
                super::webrtc_dial::WebRtcCandidate {
                    peer_id: peer.peer_id,
                    advert_stamp_ms: 0,
                },
            );
            candidate.advert_stamp_ms = candidate
                .advert_stamp_ms
                .max(peer.endpoints_advertised_at_ms);
            let Some(json) = peer.endpoints_json.as_deref() else {
                continue;
            };
            let endpoints = match crate::route::endpoints_from_json(json) {
                Ok(endpoints) => endpoints,
                Err(error) => {
                    failures.push(PeerDialFailure {
                        peer_id: peer.peer_id,
                        endpoint: RouteEndpoint::Relay {
                            url: "<undecodable record>".to_string(),
                        },
                        error: format!(
                            "endpoint JSON this binary cannot decode (version skew?): {error}"
                        ),
                    });
                    continue;
                }
            };
            let slot = merged.entry(peer.peer_id).or_insert_with(|| {
                order.push(peer.peer_id);
                Vec::new()
            });
            for endpoint in endpoints {
                if !slot.contains(&endpoint) {
                    slot.push(endpoint);
                }
            }
            let stamp = advert_stamps.entry(peer.peer_id).or_insert(0);
            *stamp = (*stamp).max(peer.endpoints_advertised_at_ms);
            let alive = proof_of_life.entry(peer.peer_id).or_insert(0);
            *alive = (*alive).max(peer.last_seen_ms);
            if let Some(host) = peer.endpoints_peer_id.filter(|host| *host != peer.peer_id) {
                declared_hosts.entry(peer.peer_id).or_insert(host);
            }
        }

        // #9: prepend each peer's LEARNED real IP (harvested from an
        // authenticated inbound — see `AircInner::learned_ips`) as a PREFERRED
        // candidate, paired with the peer's STABLE advertised port (#8). A peer
        // that connected to us proved it's reachable at that IP, so trying
        // (learned_ip, stable_port) FIRST recovers a peer whose published
        // endpoint went stale (moved networks / pre-#8 record) before paying
        // dial timeouts on the dead rungs. Skipped when the candidate already
        // matches a stored endpoint (no new info). No security change: the IP
        // came from an enrolled peer's authenticated handshake, and the dial
        // still pins to the expected peer_id.
        if let Ok(learned) = self.inner.learned_ips.lock() {
            for (peer_id, eps) in merged.iter_mut() {
                let Some(learned_ip) = learned.get(peer_id).copied() else {
                    continue;
                };
                // Preferred-first: the learned IP is known-reachable, so try it
                // before the (possibly stale) published rungs. `.rev()` keeps the
                // candidates' relative (port) order once all are front-inserted.
                for candidate in learned_lan_candidates(eps, learned_ip).into_iter().rev() {
                    eps.insert(0, candidate);
                }
            }
        }

        // Per-peer dial work in first-seen (wire-root) order. Each
        // peer's endpoints are walked in stored (cost) order, breaking
        // on the first connect — that INNER walk stays serial (the
        // cost-order + stop-on-success contract the stored_endpoint_dial
        // tests pin). What is now CONCURRENT is ACROSS peers: dialing
        // peer B must not wait on peer A's 3s timeout (see
        // DIAL_CONCURRENCY — the serial-sum hang this fixes).
        let dial_list: Vec<(PeerId, PeerId, Vec<RouteEndpoint>, u64, u64)> = order
            .into_iter()
            .filter_map(|peer_id| {
                merged.remove(&peer_id).map(|eps| {
                    let stamp = advert_stamps.get(&peer_id).copied().unwrap_or(0);
                    let alive = proof_of_life.get(&peer_id).copied().unwrap_or(0);
                    // Machine-vs-scope: cert-pin the record's declared
                    // transport host when it is enrolled (strict —
                    // resolve_dial_pin); an unenrolled declared host is
                    // LOUD and falls back to pinning the record's own
                    // peer, which will fail the handshake honestly
                    // rather than ever accepting an unknown identity.
                    let declared = declared_hosts.get(&peer_id).copied();
                    let host_enrolled = declared
                        .map(|host| self.inner.registry.has_peer(host))
                        .unwrap_or(false);
                    let pin = resolve_dial_pin(peer_id, declared, host_enrolled);
                    if let Some(host) = declared {
                        if !host_enrolled {
                            tracing::warn!(
                                record_peer = %peer_id,
                                declared_host = %host,
                                "trust record declares an UNENROLLED transport host for its \
                                 endpoints — pinning the record's own peer (strict); enrol \
                                 the host or refresh the registry"
                            );
                        }
                    }
                    // #1301 caller side: the identity-derived port rides as
                    // the LAST candidate for every known IP — the recovery
                    // rung when every stored endpoint is a churn-era corpse.
                    let mut eps = eps;
                    eps.extend(identity_port_candidates(&eps, pin));
                    (peer_id, pin, eps, stamp, alive)
                })
            })
            .collect();

        // Dial peers concurrently (bounded), then merge results in the
        // original peer order so operator display stays stable. `&self`
        // is shared immutably across the dials; connect_lan clones an
        // Arc adapter and every mutation (quarantine map, transport
        // health) sits behind its own brief lock, so concurrent dials to
        // distinct peers do not race.
        let mut dialed: Vec<(usize, PeerDialOutcome)> = futures::stream::iter(
            dial_list.into_iter().enumerate(),
        )
        .map(
            |(idx, (peer_id, pin, endpoints, advert_stamp_ms, proof_of_life_ms))| async move {
                (
                    idx,
                    self.dial_one_peer(
                        peer_id,
                        pin,
                        endpoints,
                        now_ms,
                        advert_stamp_ms,
                        proof_of_life_ms,
                    )
                    .await,
                )
            },
        )
        .buffer_unordered(DIAL_CONCURRENCY)
        .collect()
        .await;
        dialed.sort_by_key(|(idx, _)| *idx);
        for (_, (peer_failures, peer_skips)) in dialed {
            failures.extend(peer_failures);
            skips.extend(peer_skips);
        }
        // The WebRTC rung, after LAN had its chance: peers still unreached are
        // offered a hole-punched channel through the registry.
        let mut candidates: Vec<_> = webrtc_candidates.into_values().collect();
        candidates.sort_by_key(|candidate| candidate.peer_id.as_uuid());
        skips.extend(self.dial_webrtc_candidates(candidates, now_ms).await);
        Ok((failures, skips, ghost_peers_skipped))
    }

    /// Dial ONE peer's stored endpoints in cost order, breaking on the
    /// first connect. Returns this peer's dial failures + quarantine
    /// skips. Extracted from `dial_stored_peer_endpoints` so the
    /// per-peer dials run concurrently; the inner endpoint walk here
    /// stays serial because cost-order + stop-on-first-success is the
    /// pinned contract.
    ///
    /// `pin` is the identity the TLS handshake must present
    /// ([`resolve_dial_pin`]): the record's own peer, or its enrolled
    /// declared transport host (machine-vs-scope). Quarantine stays
    /// keyed by the RECORD's `(peer_id, addr)` — the record owns the
    /// endpoint entry regardless of which identity answers it.
    async fn dial_one_peer(
        &self,
        peer_id: PeerId,
        pin: PeerId,
        endpoints: Vec<RouteEndpoint>,
        now_ms: u64,
        advert_stamp_ms: u64,
        // Self-healing join (#240): the peer's presence freshness
        // (`StoredPeer::last_seen_ms`) — a DEAD endpoint is revived for one
        // probe when this proves the peer is alive since its last failure,
        // even with no fresher endpoint advertisement.
        proof_of_life_ms: u64,
    ) -> PeerDialOutcome {
        let mut failures = Vec::new();
        let mut skips = Vec::new();
        // Machine-vs-scope: when the record's endpoints are hosted by a
        // different (enrolled) identity that is ALREADY connected, the
        // route is up — dialing again would only trip the adapter's
        // already-connected guard. Same silent-skip semantics as the
        // connected-record check in the collection loop.
        if pin != peer_id && self.connected_lan_peers().await.contains(&pin) {
            return (failures, skips);
        }
        for endpoint in &endpoints {
            match endpoint {
                RouteEndpoint::LanTcp { addr } | RouteEndpoint::TailscaleTcp { addr } => {
                    let addr = *addr;
                    // Card 7e3c9a1f: skip endpoints still inside their dial-
                    // failure backoff window. A daemon that restarted on a new
                    // port leaves its old `addr` in every peer's trust store
                    // until the registry re-converges; without this skip each
                    // refresh re-pays PEER_DIAL_TIMEOUT on that corpse, starving
                    // the dial to the live endpoint. The freshest (most likely
                    // live) endpoint is listed first and is never quarantined
                    // unless it itself just failed, so this never blocks a
                    // genuinely reachable peer.
                    //
                    // The skip is SURFACED, not silent — but on the SEPARATE
                    // `peer_dial_skips` channel, NOT as a `PeerDialFailure`. No
                    // dial was attempted, so reporting it as a failure would emit
                    // false `PeerDialFailed` warnings every refresh and inflate
                    // `airc transport health`'s failure count. The operator still
                    // sees "in backoff" via the skips channel — honest, not a
                    // clean-list lie and not an over-report.
                    match self.dial_quarantine_gate(
                        peer_id,
                        addr,
                        now_ms,
                        advert_stamp_ms,
                        proof_of_life_ms,
                    ) {
                        super::dial_quarantine::DialGate::Dial => {}
                        super::dial_quarantine::DialGate::Backoff { remaining_ms } => {
                            skips.push(PeerDialSkip {
                                peer_id,
                                endpoint: endpoint.clone(),
                                remaining_ms,
                                dead: false,
                            });
                            continue;
                        }
                        // Self-healing join — failure-counted eviction:
                        // the endpoint is DEAD (kept on the record,
                        // never dialed) until a fresher advertisement
                        // arrives. This is what stops the 172.x ghost
                        // swarm from burning a 3s timeout per corpse
                        // per refresh, forever.
                        super::dial_quarantine::DialGate::Dead { .. } => {
                            skips.push(PeerDialSkip {
                                peer_id,
                                endpoint: endpoint.clone(),
                                remaining_ms: 0,
                                dead: true,
                            });
                            continue;
                        }
                    }
                    // #1120 sentinel blocking-2: connect_lan has no inner
                    // timeout, and a SYN-dropping firewall (the default posture
                    // of the NATs this card exists to cross) hangs the OS connect
                    // for ~21-130s per endpoint. Bound every dial; a timeout is a
                    // recorded failure like any other.
                    match tokio::time::timeout(PEER_DIAL_TIMEOUT, self.connect_lan(addr, pin)).await
                    {
                        Ok(Ok(())) => {
                            // Card 7e3c9a1f: a live connect lifts any prior
                            // quarantine so a flapped-but-recovered endpoint is
                            // immediately eligible again next refresh.
                            self.dial_quarantine_record_success(peer_id, addr);
                            break;
                        }
                        Ok(Err(error)) => {
                            let error_text = error.to_string();
                            // A concurrent dial (another record hosted by the
                            // same machine) may have connected the pinned
                            // identity while ours failed the adapter's
                            // already-connected guard — a live route is a
                            // success, not a failure.
                            if pin != peer_id && self.connected_lan_peers().await.contains(&pin) {
                                self.dial_quarantine_record_success(peer_id, addr);
                                break;
                            }
                            // Self-healing join — machine-vs-scope retry: the
                            // endpoint answered TLS with a DIFFERENT enrolled
                            // identity than the record pinned (live evidence:
                            // scopes send as scope peers while the daemon's
                            // listener presents the MACHINE identity, and a
                            // human fixed it every time by redialing with the
                            // machine id). Do what the human does, once, and
                            // only for an identity we already trust. (With a
                            // stored host mapping the pin was already correct;
                            // this is the fallback for records that predate
                            // the mapping.)
                            if self
                                .retry_dial_pinning_presented_identity(addr, pin, &error_text)
                                .await
                            {
                                // Healed: the endpoint is live and its real
                                // identity is connected. Clear this record's
                                // quarantine so the mapped endpoint is not
                                // failure-counted toward eviction.
                                self.dial_quarantine_record_success(peer_id, addr);
                                break;
                            }
                            // An identity-mismatch we could NOT heal (presented
                            // peer not enrolled/trusted) is TERMINAL — this stored
                            // endpoint now hosts a different peer and will fail
                            // identically forever. Evict on the first strike so the
                            // orphan isn't hammered for five cycles; a transient
                            // failure still counts normally.
                            if airc_transport::presented_peer_from_mismatch_error(&error_text)
                                .is_some()
                            {
                                self.dial_quarantine_record_terminal_failure(
                                    peer_id,
                                    addr,
                                    now_ms,
                                    advert_stamp_ms,
                                );
                            } else {
                                self.dial_quarantine_record_failure(
                                    peer_id,
                                    addr,
                                    now_ms,
                                    advert_stamp_ms,
                                );
                            }
                            failures.push(PeerDialFailure {
                                peer_id,
                                endpoint: endpoint.clone(),
                                error: error_text,
                            });
                        }
                        Err(_elapsed) => {
                            self.dial_quarantine_record_failure(
                                peer_id,
                                addr,
                                now_ms,
                                advert_stamp_ms,
                            );
                            failures.push(PeerDialFailure {
                                peer_id,
                                endpoint: endpoint.clone(),
                                error: format!(
                                    "dial timed out after {}s (endpoint unreachable or \
                                     firewall drops SYN)",
                                    PEER_DIAL_TIMEOUT.as_secs()
                                ),
                            });
                        }
                    }
                }
                // #1247 slice 2: a peer advertising a relay means "reach me
                // (and others) through it." Connect to the relay as a
                // cross-boundary route — direct LAN/tailscale endpoints are
                // listed first (cost order), so we reach here only after they
                // failed. `connect_relay` is idempotent, so a relay advertised
                // by several peers connects once; its identity is mTLS-pinned
                // (enrolled by the `sync_account_peer_registry` at the top of
                // refresh for a self-advertised relay). Same dial-failure
                // backoff as direct endpoints, keyed on the RELAY's identity so
                // a dead relay isn't re-dialed every refresh. A legacy
                // peer-id-less URL is not connectable — skipped here (surfaced
                // upstream as not-pinnable), never a silent dial to an
                // unauthenticated relay.
                RouteEndpoint::Relay { .. } => {
                    let Some((relay_peer, relay_addr)) = endpoint.connectable_relay() else {
                        continue;
                    };
                    // #267: when the advertised relay IS this node, the
                    // recorded port may belong to a PREVIOUS daemon
                    // incarnation — the OS-assigned relay bind drifts across
                    // restarts, and peers' imported cards republish on their
                    // own cadence, so the stale port survives in route
                    // records indefinitely (glass-boxed live: dialing our own
                    // dead :65280 while the live relay sat on :57958,
                    // "Connection refused" and 0 healthy routes). This node
                    // is the AUTHORITY on its own relay listener: substitute
                    // the live bound port instead of dialing — and then
                    // quarantining — a dead self-port.
                    let live_self_port = if relay_peer == self.inner.identity.peer_id {
                        self.inner
                            .relay_server
                            .lock()
                            .await
                            .as_ref()
                            .map(|server| server.local_addr().port())
                    } else {
                        None
                    };
                    let relay_addr = substitute_self_relay_port(relay_addr, live_self_port);
                    match self.dial_quarantine_gate(
                        relay_peer,
                        relay_addr,
                        now_ms,
                        advert_stamp_ms,
                        proof_of_life_ms,
                    ) {
                        super::dial_quarantine::DialGate::Dial => {}
                        super::dial_quarantine::DialGate::Backoff { remaining_ms } => {
                            skips.push(PeerDialSkip {
                                peer_id,
                                endpoint: endpoint.clone(),
                                remaining_ms,
                                dead: false,
                            });
                            continue;
                        }
                        super::dial_quarantine::DialGate::Dead { .. } => {
                            skips.push(PeerDialSkip {
                                peer_id,
                                endpoint: endpoint.clone(),
                                remaining_ms: 0,
                                dead: true,
                            });
                            continue;
                        }
                    }
                    match tokio::time::timeout(
                        PEER_DIAL_TIMEOUT,
                        self.connect_relay(relay_addr, relay_peer),
                    )
                    .await
                    {
                        Ok(Ok(())) => {
                            self.dial_quarantine_record_success(relay_peer, relay_addr);
                            // A relay route to this peer is established; stop
                            // walking this peer's remaining (lower-priority)
                            // endpoints.
                            break;
                        }
                        Ok(Err(error)) => {
                            // A relay host that re-installed comes back under a NEW
                            // identity, so its stored endpoint now presents a cert
                            // for a different peer — a TERMINAL mismatch that fails
                            // identically forever (glass-boxed: the M5↔bigmama
                            // "cert is for 71dcc50f, expected 2f0aed7f" orphan).
                            // Evict on the first strike; revival on a fresher advert
                            // still brings the relay's new endpoint in on its own.
                            let error_text = error.to_string();
                            if airc_transport::presented_peer_from_mismatch_error(&error_text)
                                .is_some()
                            {
                                self.dial_quarantine_record_terminal_failure(
                                    relay_peer,
                                    relay_addr,
                                    now_ms,
                                    advert_stamp_ms,
                                );
                            } else {
                                self.dial_quarantine_record_failure(
                                    relay_peer,
                                    relay_addr,
                                    now_ms,
                                    advert_stamp_ms,
                                );
                            }
                            failures.push(PeerDialFailure {
                                peer_id,
                                endpoint: endpoint.clone(),
                                error: format!("relay connect: {error_text}"),
                            });
                        }
                        Err(_elapsed) => {
                            self.dial_quarantine_record_failure(
                                relay_peer,
                                relay_addr,
                                now_ms,
                                advert_stamp_ms,
                            );
                            failures.push(PeerDialFailure {
                                peer_id,
                                endpoint: endpoint.clone(),
                                error: format!(
                                    "relay dial timed out after {}s (relay unreachable or \
                                     firewall drops SYN)",
                                    PEER_DIAL_TIMEOUT.as_secs()
                                ),
                            });
                        }
                    }
                }
                // WebRTC is dialed per PEER, not per endpoint, by
                // `dial_webrtc_candidates` (route/webrtc_dial.rs), so a peer with
                // no stored endpoint is still offered a channel. UDP and
                // Reticulum dialing land in later slices.
                // Variants enumerated, not wildcarded, per the production
                // no-silent-fallback clippy gate: a FUTURE endpoint variant
                // must force this match to be revisited, not silently fall
                // into "skip" (the wildcard slipped past #1120's review when
                // the merge-push CI run was hand-cancelled — caught by #1121).
                RouteEndpoint::Udp { .. }
                | RouteEndpoint::Reticulum { .. }
                | RouteEndpoint::WebRtcSignaling { .. } => continue,
            }
        }
        (failures, skips)
    }

    /// Self-healing join — refresh-on-failure (M5↔bigmama decay mode
    /// #1: a peer kept dialing a restarted daemon's DEAD port forever,
    /// never re-reading the rendezvous).
    ///
    /// When a route refresh recorded dial failures, re-read the
    /// rendezvous for FRESHER endpoints for the failed peers BEFORE the
    /// next blind retry of the dead ones:
    ///
    /// 1. record the failed peers' stored endpoint sets;
    /// 2. `refresh_account_registry(store)` — one rendezvous re-read;
    ///    the import replaces endpoints atomically + monotonically (a
    ///    staler advertisement is refused, so this can never make
    ///    things worse);
    /// 3. if any failed peer's stored endpoints CHANGED, run one more
    ///    route-discovery pass so the fresh endpoints are dialed NOW —
    ///    the just-failed endpoints sit in dial-failure backoff
    ///    ([`crate::route::dial_quarantine`]), so the extra pass dials
    ///    the fresh candidates, not the corpses.
    ///
    /// Bounded by construction: at most ONE rendezvous re-read and ONE
    /// extra dial pass per refresh cycle, and the extra pass fires only
    /// when the rendezvous actually produced a different endpoint set
    /// for a peer that just failed. Retry of the dead endpoints
    /// themselves stays governed by the quarantine backoff — this is
    /// "re-read instead of blind retry", not a retry loop.
    ///
    /// Returns `Ok(None)` when there was nothing to heal (no failures,
    /// no rendezvous document, or no fresher endpoint for any failed
    /// peer); `Ok(Some(snapshot))` with the post-heal discovery
    /// snapshot otherwise. Rendezvous errors propagate — the caller
    /// (daemon loop) logs and continues per the self-heal doctrine.
    pub async fn heal_failed_dials(
        &self,
        store: &dyn crate::account_registry::AccountRegistryStore,
        failures: &[PeerDialFailure],
    ) -> Result<Option<RouteDiscoverySnapshot>, AircError> {
        if failures.is_empty() {
            return Ok(None);
        }
        let failed_peers: std::collections::HashSet<PeerId> =
            failures.iter().map(|failure| failure.peer_id).collect();

        // Stored endpoint sets BEFORE the re-read — the registry import
        // writes to the wire root, so that's the record we watch.
        let endpoints_of = |peers: Vec<airc_trust::StoredPeer>| {
            peers
                .into_iter()
                .filter(|peer| failed_peers.contains(&peer.peer_id))
                .map(|peer| (peer.peer_id, peer.endpoints_json))
                .collect::<std::collections::HashMap<_, _>>()
        };
        let before = endpoints_of(
            airc_trust::load(&self.inner.wire_root)
                .await
                .map_err(|error| AircError::Transport(error.to_string()))?,
        );

        // ONE rendezvous re-read + import (atomic, monotonic — item 1).
        if self.refresh_account_registry(store).await?.is_none() {
            return Ok(None);
        }

        let after = endpoints_of(
            airc_trust::load(&self.inner.wire_root)
                .await
                .map_err(|error| AircError::Transport(error.to_string()))?,
        );
        let fresher_arrived = failed_peers
            .iter()
            .any(|peer_id| before.get(peer_id) != after.get(peer_id));
        if !fresher_arrived {
            // Nothing fresher on the rendezvous — do NOT blind-retry
            // the dead endpoints here; the quarantine backoff owns
            // their retry cadence.
            return Ok(None);
        }
        // Fresh endpoints exist for at least one failed peer: dial them
        // now through the one pinned dial path (cost order, quarantine
        // skips, stop-on-first-success), not a parallel dialer.
        Ok(Some(self.refresh_route_discovery().await?))
    }

    /// Snapshot the last known discovery state without mutating
    /// route health.
    pub async fn route_discovery_snapshot(&self) -> Result<RouteDiscoverySnapshot, AircError> {
        Ok(RouteDiscoverySnapshot {
            health: self.transport_health()?,
            endpoints: self.route_endpoints()?,
            connected_lan_peers: self.connected_lan_peers().await,
            datachannel_peers: self.datachannel_peers().await,
            peer_dial_failures: Vec::new(),
            peer_dial_skips: Vec::new(),
            ghost_peers_skipped: 0,
            suspect_connections_dropped: Vec::new(),
        })
    }

    /// Self-healing join — the machine-vs-scope identity retry (item 1
    /// of the restart-reconnect heal).
    ///
    /// A stored record can pin a SCOPE peer while the endpoint's TLS
    /// listener presents the MACHINE (daemon) identity — the dial then
    /// fails with the loud verifier mismatch naming the identity the
    /// cert actually resolved to. When that presented identity is
    /// ALREADY ENROLLED (strictness: an unknown identity is never
    /// accepted, never dialed-for), retry the dial exactly once pinned
    /// to it — the same recovery a human performs with the mismatch
    /// error in hand. Returns `true` iff the endpoint's real identity
    /// is connected after the retry.
    ///
    /// The durable scope→machine mapping (so first dials pin correctly
    /// without a failed handshake) is the account-registry
    /// `endpoints_peer_id` model; this retry is the fallback for
    /// records that predate the mapping or whose mapping is missing.
    async fn retry_dial_pinning_presented_identity(
        &self,
        addr: std::net::SocketAddr,
        pinned: PeerId,
        error_text: &str,
    ) -> bool {
        let Some(presented) = airc_transport::presented_peer_from_mismatch_error(error_text) else {
            return false;
        };
        if presented == pinned {
            return false;
        }
        if !self.inner.registry.has_peer(presented) {
            // Strict cert pinning: the mismatch names an identity this
            // scope does not trust — say so and stop. (The verifier can
            // only name enrolled peers, so this arm means the verifier
            // registry changed under us — still: never re-pin blind.)
            tracing::warn!(
                %addr,
                pinned = %pinned,
                presented = %presented,
                "dial identity mismatch names an UNENROLLED identity — not retrying \
                 (strict pinning; enrol the peer or fix the record)"
            );
            return false;
        }
        // Already connected to the presented identity (an earlier record
        // in this refresh healed the same endpoint): nothing to dial.
        if self.connected_lan_peers().await.contains(&presented) {
            tracing::warn!(
                %addr,
                pinned = %pinned,
                presented = %presented,
                "dial identity mismatch: endpoint is the already-connected machine \
                 identity — record pins a scope peer hosted there (machine-vs-scope)"
            );
            return true;
        }
        match tokio::time::timeout(PEER_DIAL_TIMEOUT, self.connect_lan(addr, presented)).await {
            Ok(Ok(())) => {
                self.dial_quarantine_record_success(presented, addr);
                tracing::warn!(
                    %addr,
                    pinned = %pinned,
                    presented = %presented,
                    "dial identity mismatch HEALED: retried once pinning the enrolled \
                     identity the cert presented (machine-vs-scope) — connected"
                );
                true
            }
            Ok(Err(retry_error)) => {
                tracing::warn!(
                    %addr,
                    pinned = %pinned,
                    presented = %presented,
                    error = %retry_error,
                    "dial identity mismatch retry failed"
                );
                false
            }
            Err(_elapsed) => {
                tracing::warn!(
                    %addr,
                    pinned = %pinned,
                    presented = %presented,
                    "dial identity mismatch retry timed out"
                );
                false
            }
        }
    }

    /// Card 7e3c9a1f + self-healing join: the dial verdict for
    /// `(peer_id, addr)` — timed backoff, failure-counted DEAD (until a
    /// fresher advertisement, per `current_advert_stamp_ms`), or dial.
    /// Keyed per-peer so a recycled container IP under a new peer is
    /// not shadow-banned by a dead peer's failure. Brief lock, never
    /// held across an await.
    pub(super) fn dial_quarantine_gate(
        &self,
        peer_id: PeerId,
        addr: std::net::SocketAddr,
        now_ms: u64,
        current_advert_stamp_ms: u64,
        proof_of_life_ms: u64,
    ) -> super::dial_quarantine::DialGate {
        let guard = self
            .inner
            .dial_quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.gate(
            &(peer_id, addr),
            now_ms,
            current_advert_stamp_ms,
            proof_of_life_ms,
        )
    }

    /// Card 7e3c9a1f: stamp a failed dial to `(peer_id, addr)` (starts /
    /// doubles the backoff, grows the eviction streak, and remembers the
    /// advertisement stamp the failure occurred under).
    pub(super) fn dial_quarantine_record_failure(
        &self,
        peer_id: PeerId,
        addr: std::net::SocketAddr,
        now_ms: u64,
        advert_stamp_ms: u64,
    ) {
        let mut guard = self
            .inner
            .dial_quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_failure((peer_id, addr), now_ms, advert_stamp_ms);
    }

    /// Terminal-failure eviction: a dial whose failure is DETERMINISTIC (an
    /// identity-mismatch verdict — the endpoint now hosts a different peer, so
    /// every dial will fail identically) evicts on the FIRST strike instead of
    /// counting five. Stops the "survivor stuck on the orphan" wedge where a
    /// re-installed peer's stale endpoint is hammered for ~5 refresh cycles.
    /// Revival (fresher advert / proof-of-life) is unchanged — the returning
    /// peer's new endpoint replaces the orphan on its own.
    fn dial_quarantine_record_terminal_failure(
        &self,
        peer_id: PeerId,
        addr: std::net::SocketAddr,
        now_ms: u64,
        advert_stamp_ms: u64,
    ) {
        let mut guard = self
            .inner
            .dial_quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_terminal_failure((peer_id, addr), now_ms, advert_stamp_ms);
    }

    /// Card 7e3c9a1f: clear any quarantine on `(peer_id, addr)` after a
    /// live connect.
    pub(super) fn dial_quarantine_record_success(
        &self,
        peer_id: PeerId,
        addr: std::net::SocketAddr,
    ) {
        let mut guard = self
            .inner
            .dial_quarantine
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.record_success(&(peer_id, addr));
    }

    /// Whether a live LAN session reaches `peer` right now.
    pub(super) async fn lan_session_live(&self, peer: PeerId) -> bool {
        self.connected_lan_peers().await.contains(&peer)
    }

    async fn connected_lan_peers(&self) -> Vec<PeerId> {
        let adapter = self.inner.lan_tcp.lock().await.clone();
        match adapter {
            Some(adapter) => adapter.connected_peers().await,
            None => Vec::new(),
        }
    }
}

/// #267: rewrite a self-relay dial target onto the LIVE listener port.
/// `live_self_port` is `Some` only when the relay endpoint pins THIS node's
/// peer id AND a relay server is currently bound — the one case where the
/// route record's port can be authoritatively overridden without any
/// network read. The IP is kept as recorded (it is this node's routable
/// address, which the live listener serves via its wildcard bind).
fn substitute_self_relay_port(
    recorded: std::net::SocketAddr,
    live_self_port: Option<u16>,
) -> std::net::SocketAddr {
    match live_self_port {
        Some(port) => std::net::SocketAddr::from((recorded.ip(), port)),
        None => recorded,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // what this catches (#267): a stale self-relay port in a route record must
    // be rewritten to the LIVE listener port before dialing — the exact bug
    // where every dial refused on a previous incarnation's OS-assigned port
    // and the node quarantined ITSELF. A foreign relay (live_self_port=None)
    // must dial exactly as recorded.
    #[test]
    fn self_relay_dials_the_live_port_never_a_dead_incarnation() {
        use std::net::{Ipv4Addr, SocketAddr};
        let recorded = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 249), 65280));
        assert_eq!(
            substitute_self_relay_port(recorded, Some(57958)),
            SocketAddr::from((Ipv4Addr::new(192, 168, 1, 249), 57958)),
            "self-relay: live port wins over the recorded one"
        );
        assert_eq!(
            substitute_self_relay_port(recorded, None),
            recorded,
            "foreign relay (or no live server): dial as recorded"
        );
    }

    /// what this catches: the by-hand dial that connected BigMama->M5 on
    /// 2026-08-15, encoded so no human ever runs it again. Every STORED
    /// endpoint carried a churn-era ephemeral port; the peer was listening on
    /// its identity-derived port at a known IP. The candidate set must
    /// therefore include (known_ip, stable_lan_port(transport_host)) — and
    /// derive from the TRANSPORT HOST, not the record peer, because the
    /// listener binds the wire-owning scope's identity (machine-vs-scope,
    /// same rule as the TLS pin).
    #[test]
    fn identity_port_candidates_pair_known_ips_with_the_derived_port() {
        let record_peer = PeerId::from_u128(0x2f0aed7f_3359_4dd5_9f9b_aaa0b07c6266);
        let host = PeerId::from_u128(0x7711fe60_a19f_4f41_9ab6_24c884757338);
        let stale = RouteEndpoint::LanTcp {
            addr: "192.168.1.249:65209".parse().unwrap(),
        };

        // Derives from the record peer when it is its own transport host…
        let own = identity_port_candidates(std::slice::from_ref(&stale), record_peer);
        assert_eq!(
            own,
            vec![RouteEndpoint::LanTcp {
                addr: std::net::SocketAddr::from((
                    "192.168.1.249".parse::<std::net::IpAddr>().unwrap(),
                    crate::lan::stable_lan_port(record_peer),
                )),
            }],
            "a stale stored port must still yield (same ip, identity-derived port)"
        );

        // …and from the DECLARED HOST when one answers the endpoints.
        let hosted = identity_port_candidates(std::slice::from_ref(&stale), host);
        assert_eq!(
            hosted[0],
            RouteEndpoint::LanTcp {
                addr: std::net::SocketAddr::from((
                    "192.168.1.249".parse::<std::net::IpAddr>().unwrap(),
                    crate::lan::stable_lan_port(host),
                )),
            },
            "the port must derive from the transport host that owns the listener"
        );

        // A stored endpoint ALREADY at the derived port adds nothing — the
        // rung is free exactly when #1369 has done its job.
        let current = RouteEndpoint::LanTcp {
            addr: std::net::SocketAddr::from((
                "192.168.1.249".parse::<std::net::IpAddr>().unwrap(),
                crate::lan::stable_lan_port(record_peer),
            )),
        };
        assert!(
            identity_port_candidates(std::slice::from_ref(&current), record_peer).is_empty(),
            "no duplicate candidate when the stored endpoint already carries the derived port"
        );
    }

    // what this catches (#9): the learn-live-address candidate builder. A peer
    // that connected to us teaches its real IP; we must produce
    // (learned_ip, advertised_port) as a NEW candidate so a peer whose
    // published IP went stale is still dialable — but add nothing when the
    // learned IP already matches a stored endpoint (no churn).
    #[test]
    fn learned_candidates_pair_learned_ip_with_advertised_ports() {
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        let stale = RouteEndpoint::LanTcp {
            addr: SocketAddr::from((Ipv4Addr::new(10, 0, 1, 16), 50000)),
        };
        let learned = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 232));

        // Stale published IP + a learned IP → one candidate on the same port.
        let cands = learned_lan_candidates(std::slice::from_ref(&stale), learned);
        assert_eq!(
            cands,
            vec![RouteEndpoint::LanTcp {
                addr: SocketAddr::from((Ipv4Addr::new(192, 168, 1, 232), 50000)),
            }],
            "learned IP must pair with the peer's advertised (stable) port"
        );

        // Learned IP already matches the stored endpoint → nothing to add.
        let already = RouteEndpoint::LanTcp {
            addr: SocketAddr::from((Ipv4Addr::new(192, 168, 1, 232), 50000)),
        };
        assert!(
            learned_lan_candidates(&[already], learned).is_empty(),
            "no new candidate when the learned IP already matches a stored endpoint"
        );
    }

    // what this catches (#10): the ghost boundary. A peer with fresh contact
    // (beacon within the TTL) must remain dialable; one past the TTL must be
    // classified a ghost and skipped — so the dialer stops burning timeouts on
    // dead containers/scopes. A flipped comparison or a future-skewed last_seen
    // underflow would regress here.
    #[test]
    fn ghost_classification_respects_freshness_ttl() {
        let ttl = crate::account_registry::DEFAULT_PEER_FRESHNESS_TTL_MS;
        let now = 10 * ttl; // comfortably past any boundary arithmetic
        assert!(!is_ghost_peer(now, now), "just-seen peer is live");
        assert!(
            !is_ghost_peer(now, now - ttl),
            "seen exactly at the TTL edge is still live (boundary is strictly greater)"
        );
        assert!(
            is_ghost_peer(now, now - ttl - 1),
            "seen past the TTL is a ghost"
        );
        assert!(
            !is_ghost_peer(now, now + 5_000),
            "a future last_seen (clamped on import; skew) must read fresh, never underflow"
        );
    }

    // what this catches (machine-vs-scope cert identity — the pin
    // decision): a record's declared transport host is honored ONLY
    // when it names a different peer AND that host is enrolled. Every
    // other shape — absent, self-mapping, unenrolled host — pins the
    // record's own peer, so strict pinning can never be redirected to
    // an identity this scope does not already trust.
    #[test]
    fn dial_pin_honors_only_an_enrolled_foreign_host_mapping() {
        let scope = PeerId::from_u128(0xce8b);
        let machine = PeerId::from_u128(0xe85a);
        // The mapping case: enrolled foreign host → pin the host.
        assert_eq!(resolve_dial_pin(scope, Some(machine), true), machine);
        // Strictness: an unenrolled declared host is never pinned.
        assert_eq!(resolve_dial_pin(scope, Some(machine), false), scope);
        // A self-mapping adds nothing.
        assert_eq!(resolve_dial_pin(scope, Some(scope), true), scope);
        // No mapping — the pre-mapping behavior.
        assert_eq!(resolve_dial_pin(scope, None, false), scope);
    }

    fn snapshot(
        health: Vec<TransportHealthSample>,
        connected_lan_peers: Vec<PeerId>,
    ) -> RouteDiscoverySnapshot {
        RouteDiscoverySnapshot {
            health,
            endpoints: Vec::new(),
            connected_lan_peers,
            datachannel_peers: Vec::new(),
            peer_dial_failures: Vec::new(),
            peer_dial_skips: Vec::new(),
            ghost_peers_skipped: 0,
            suspect_connections_dropped: Vec::new(),
        }
    }

    /// what this catches (#1247 slice 4b): a node that knows peers exist
    /// but can reach NONE of them (no relay, no LAN peer) self-elects as a
    /// relay — the isolated-node-becomes-a-meeting-point case.
    #[test]
    fn isolated_node_with_enrolled_peers_self_elects() {
        assert!(snapshot(Vec::new(), Vec::new()).should_self_elect_as_relay(2));
    }

    /// A directly-connected LAN peer means the node can already reach the
    /// mesh — no need to become a relay.
    #[test]
    fn a_connected_lan_peer_means_no_election() {
        assert!(!snapshot(Vec::new(), vec![PeerId::new()]).should_self_elect_as_relay(2));
    }

    /// A live relay route means the node already has a meeting point —
    /// don't elect a competing one.
    #[test]
    fn a_live_relay_means_no_election() {
        let health = vec![TransportHealthSample::healthy_direct(TransportKind::Relay)];
        assert!(!snapshot(health, Vec::new()).should_self_elect_as_relay(2));
    }

    /// Grid-of-one: no enrolled peers = no mesh to join = nothing to
    /// relay for. Never elect (else every fresh, peerless node spins up a
    /// pointless relay).
    #[test]
    fn grid_of_one_never_elects() {
        assert!(!snapshot(Vec::new(), Vec::new()).should_self_elect_as_relay(0));
    }

    /// what this catches (#1306): the health-sample decision. No
    /// delivery accounting keeps today's honest unmeasured fallback;
    /// any accounting yields MEASURED rtt/success (retiring
    /// `state=healthy (not measured)`); an all-suspect ledger — frames
    /// flushing, nothing acking — must degrade the transport even
    /// though sockets "exist".
    #[test]
    fn lan_health_sample_measures_and_degrades_from_delivery_truth() {
        use crate::route::delivery_ledger::DeliveryAggregate;

        let unmeasured = lan_health_sample(None);
        assert_eq!(unmeasured.state, TransportHealthState::Healthy);
        assert_eq!(unmeasured.rtt_ms, None);
        assert_eq!(unmeasured.success_ppm, None);

        let measured = lan_health_sample(Some(DeliveryAggregate {
            attempts: 4,
            acked: 3,
            success_ppm: 750_000,
            best_rtt_ms: Some(12),
            all_suspect: false,
        }));
        assert_eq!(measured.state, TransportHealthState::Healthy);
        assert_eq!(measured.rtt_ms, Some(12));
        assert_eq!(measured.success_ppm, Some(750_000));

        let half_open = lan_health_sample(Some(DeliveryAggregate {
            attempts: 3,
            acked: 0,
            success_ppm: 0,
            best_rtt_ms: None,
            all_suspect: true,
        }));
        assert_eq!(half_open.state, TransportHealthState::Degraded);
        assert_eq!(half_open.success_ppm, Some(0));
    }
}
