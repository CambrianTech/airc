//! Typed operational diagnostics for AIRC.
//!
//! Diagnostics are not protocol output. Substrate code emits
//! [`DiagnosticEvent`] values through a [`DiagnosticSink`]; terminal
//! hosts can render them to stderr, and integrations can route them to
//! ORM/event projections without parsing CLI text.
//!
//! Measurements are a separate channel: see [`probe!`] / [`time_probe!`]
//! in the [`probe`] module — the macro-based, sink-free path you reach
//! for to interrogate the running substrate.

pub mod probe;
pub mod timing;

use std::collections::BTreeMap;
use std::io::Write;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticComponent {
    Daemon,
    Monitor,
    Replay,
    Subscriber,
    Transport,
    WebRtc,
    Work,
    Persistence,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticCode {
    ConnectionError,
    /// IPC listener failure with its accept stage and original OS error.
    IpcAcceptFailed,
    /// Startup descriptor capacity, including restricted hard limits.
    DaemonFileCapacity,
    /// A legacy `auto_vacuum=0` event store rebuilt once, before the daemon served it: the
    /// file's size before and after and how long the rebuild held it.
    StoreCompacted,
    /// The vacuum mode of an event store could not be read before serving: whether the file is
    /// legacy or incremental is UNKNOWN, so nothing was compacted and nothing is claimed about
    /// it (Fable on #1724 item 3 — "not compacted" never rides under StoreCompacted).
    StoreVacuumModeUnreadable,
    FrameVerificationFailed,
    StoreAppendFailed,
    /// The owner writer retains this batch and retries; its durable ring
    /// entries remain pinned and the bounded queue applies backpressure.
    WriteBehindBatchFailed,
    /// A previously failed batch committed and its ring entries were unpinned.
    WriteBehindBatchRecovered,
    TrustRefreshFailed,
    AccountRegistryPublishFailed,
    AccountRegistryRefreshFailed,
    /// The gh governor refused registry calls (its budget is spent). Reported when the
    /// refusal starts and then at doubling counts while it persists, never per retry
    /// (card e4e99c73: one refusal had logged ~6.5k lines in one burst on IntelMac).
    AccountRegistryRateLimited,
    /// A governor refusal run ended: the next registry call was admitted.
    AccountRegistryRateLimitCleared,
    /// Card d793c242: the account-registry gh transport was
    /// intentionally suppressed — `AIRC_DISABLE_ACCOUNT_REGISTRY` is
    /// set, or the scope home is temp-rooted (hermetic test daemon).
    /// LOUD by doctrine: every suppressed tick says why.
    AccountRegistryHermeticSkip,
    /// Card d793c242: reader-merge dropped beacons whose scope_home is
    /// temp-rooted (phantom hermetic-test peers in polluted documents).
    /// Carries the count, not the dump.
    AccountRegistryTempBeaconsIgnored,
    /// Reader-merge pruned peers whose freshest beacon is older than the
    /// freshness TTL — dead daemons whose only surviving gist beacon is
    /// days old. Enrolling them would dial dead routes (the stale-route
    /// orphan path). Carries the count, not the dump.
    AccountRegistryStaleBeaconsPruned,
    WireLostEmitFailed,
    /// airc #1523 follow-up: a room of a channel-set attach dropped a live
    /// push (the client fell behind) and was re-subscribed from its own
    /// resume point. One event per re-subscription with the room, how
    /// many times this stream has re-subscribed it, and the pacing delay
    /// applied, so a slow client that keeps lagging reads as a churn in
    /// the log instead of as unexplained daemon CPU.
    AttachSetRoomLagged,
    MalformedReplayFrameSkipped,
    UnverifiableReplayFrameSkipped,
    ReplayFramesSkipped,
    WebRtcOfferAnswerFailed,
    WorkspaceLeaseViolation,
    /// Card 625abe6d slice 2: the daemon's periodic route-discovery
    /// refresh failed as a whole (substrate handle could not open, or
    /// the refresh itself errored). The loop retries next interval.
    RouteRefreshFailed,
    /// Card 625abe6d slice 2: one stored peer endpoint did not answer
    /// an outbound route-discovery dial. Offline peers are normal mesh
    /// weather — but every failed dial attempt must be visible.
    PeerDialFailed,
    /// A node's router forwarded a public port to a WebRTC connection's host candidate over UPnP
    /// (`router_port.rs`), announced to the peer as a reflexive candidate.
    RouterPortOpened,
    /// No router port was opened for a host candidate; the field `reason` names the typed refusal
    /// (no gateway answered, the gateway refused, or its external address is not public).
    RouterPortRefused,
    /// A WebRTC connection reached Connected; the fields `local` and `remote` name the candidate
    /// pair ICE selected, type and address (`webrtc_path.rs`).
    WebRtcConnectionOpened,
    /// A connected WebRTC path reported Disconnected; it may recover, and ICE reports Failed if
    /// it does not (`webrtc_path.rs`).
    WebRtcConnectionDisconnected,
    /// A connected WebRTC path reached Failed or Closed; its channel was removed so the pair can
    /// offer again (`webrtc_path.rs`).
    WebRtcConnectionLost,
    /// Card 39d37629: an accepted inbound frame could not be routed /
    /// persisted into a bound room transcript (unknown channel, store
    /// append failure, decode failure, verification failure, or no
    /// attached subscriber). Every such frame MUST emit this — silent
    /// drops between transport accept and transcript persistence are
    /// the bug class this code makes impossible.
    FrameUndeliverable,
    /// Self-healing join (the "blind room" half of the M5↔bigmama
    /// repro): an inbound frame arrived for a channel NO scope on this
    /// machine had bound, but the account registry's cached document
    /// KNOWS the channel — the bridge re-published the registry's
    /// subscribing beacons into the coordinator store, restoring the
    /// binding so the frame (and every one after it) surfaces instead
    /// of being durably stored and never shown. Warn severity: the
    /// heal worked, but something (drained beacons / a wiped store)
    /// lost the binding and the operator should know.
    UnknownChannelRebound,
    /// Self-healing join (the other half of the M5↔bigmama blind
    /// room): an inbound frame was addressed to a channel UUID NO
    /// scope here binds, but the frame carries the human channel NAME
    /// (`HEADER_AIRC_CHANNEL_NAME`) and that name derives — under THIS
    /// machine's mesh identity — to a channel a local scope DOES bind.
    /// The sender's identity resolution diverged (gh unreachable →
    /// `local:<host>:<user>` fallback), so its room UUID forked from
    /// ours; the bridge re-converged by name and delivered the frame
    /// into the locally bound room. Warn severity: delivery healed,
    /// but the sending machine's identity is split from the account
    /// identity and the operator should fix its gh auth.
    ChannelNameReconverged,
    /// Card 39d37629: a delivery-ack response could not be written
    /// back to the requesting sender (no live connection, dead
    /// socket). The frame's own fate was already decided and logged;
    /// this only means the SENDER sees an ack timeout instead of the
    /// typed outcome.
    DeliveryAckSendFailed,
    /// Card 1998f6cb: a locally published durable event could not be
    /// enqueued toward a routed LAN peer because the bounded forward
    /// queue for that peer was full. The event is delivered locally
    /// (router transcript intact) but will NOT reach that peer's
    /// machine — loud, counted, never silent.
    RoutedForwardQueueSaturated,
    /// Card 1998f6cb: a routed forward to a LAN peer ended NOT
    /// confirmed delivered after all retry attempts (remote persist
    /// failure, no ack within timeout, route lost mid-forward, or the
    /// remote reports the channel unbound). The local transcript is
    /// intact; the remote machine did not confirm visibility.
    RoutedForwardFailed,
    /// The recovery owner has settled its active pass and all queued reruns.
    /// This is a lifetime boundary, not proof that every history read succeeded.
    RoutedBackfillSettled,
    /// The recovery owner for a peer has no session that can carry a pass and
    /// waits for one; every room of that peer waits with it.
    RoutedBackfillSuspended,
    /// #1306: a live LAN session was force-dropped by route refresh
    /// because frames flushed to it went unacked past the suspect
    /// threshold — the half-open-socket purge. The peer is re-dialed
    /// in the same refresh pass; this event is the visible trace of a
    /// failure that was previously silent ("connected" forever, zero
    /// delivery).
    SuspectConnectionDropped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEvent {
    pub severity: DiagnosticSeverity,
    pub component: DiagnosticComponent,
    pub code: DiagnosticCode,
    pub message: String,
    pub fields: BTreeMap<String, String>,
    pub occurred_at_ms: u64,
}

impl DiagnosticEvent {
    pub fn new(
        severity: DiagnosticSeverity,
        component: DiagnosticComponent,
        code: DiagnosticCode,
        message: impl Into<String>,
    ) -> Self {
        Self {
            severity,
            component,
            code,
            message: message.into(),
            fields: BTreeMap::new(),
            occurred_at_ms: now_ms(),
        }
    }

    pub fn warn(
        component: DiagnosticComponent,
        code: DiagnosticCode,
        message: impl Into<String>,
    ) -> Self {
        Self::new(DiagnosticSeverity::Warn, component, code, message)
    }

    pub fn error(
        component: DiagnosticComponent,
        code: DiagnosticCode,
        message: impl Into<String>,
    ) -> Self {
        Self::new(DiagnosticSeverity::Error, component, code, message)
    }

    pub fn with_field(mut self, key: impl Into<String>, value: impl ToString) -> Self {
        self.fields.insert(key.into(), value.to_string());
        self
    }
}

pub trait DiagnosticSink: Send + Sync {
    fn emit(&self, event: DiagnosticEvent);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct NoopDiagnosticSink;

impl DiagnosticSink for NoopDiagnosticSink {
    fn emit(&self, _event: DiagnosticEvent) {}
}

#[derive(Debug, Default, Clone, Copy)]
pub struct StderrJsonDiagnosticSink;

impl DiagnosticSink for StderrJsonDiagnosticSink {
    fn emit(&self, event: DiagnosticEvent) {
        let mut stderr = std::io::stderr().lock();
        let _ = serde_json::to_writer(&mut stderr, &event);
        let _ = stderr.write_all(b"\n");
    }
}

#[derive(Debug, Default, Clone)]
pub struct MemoryDiagnosticSink {
    events: Arc<Mutex<Vec<DiagnosticEvent>>>,
}

impl MemoryDiagnosticSink {
    pub fn events(&self) -> Vec<DiagnosticEvent> {
        match self.events.lock() {
            Ok(events) => events.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }
}

impl DiagnosticSink for MemoryDiagnosticSink {
    fn emit(&self, event: DiagnosticEvent) {
        match self.events.lock() {
            Ok(mut events) => events.push(event),
            Err(poisoned) => poisoned.into_inner().push(event),
        }
    }
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        DiagnosticCode, DiagnosticComponent, DiagnosticEvent, DiagnosticSeverity, DiagnosticSink,
        MemoryDiagnosticSink,
    };

    #[test]
    fn memory_sink_captures_typed_events() {
        let sink = MemoryDiagnosticSink::default();
        sink.emit(
            DiagnosticEvent::warn(
                DiagnosticComponent::Replay,
                DiagnosticCode::UnverifiableReplayFrameSkipped,
                "skipped unverifiable frame",
            )
            .with_field("peer_id", "peer-1"),
        );

        let events = sink.events();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].severity, DiagnosticSeverity::Warn);
        assert_eq!(events[0].component, DiagnosticComponent::Replay);
        assert_eq!(
            events[0].code,
            DiagnosticCode::UnverifiableReplayFrameSkipped
        );
        assert_eq!(events[0].fields.get("peer_id"), Some(&"peer-1".to_string()));
    }

    #[test]
    fn event_serializes_as_stable_snake_case_json() {
        let event = DiagnosticEvent::error(
            DiagnosticComponent::Daemon,
            DiagnosticCode::ConnectionError,
            "connection failed",
        )
        .with_field("socket", "daemon.sock");

        let value = serde_json::to_value(event).expect("diagnostic json");
        assert_eq!(value["severity"], "error");
        assert_eq!(value["component"], "daemon");
        assert_eq!(value["code"], "connection_error");
        assert_eq!(value["fields"]["socket"], "daemon.sock");
    }
}
