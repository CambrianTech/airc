//! `airc-lib` — consumer-facing AIRC API.
//!
//! This crate composes the lower-level substrate crates
//! (`airc-core`, `airc-protocol`, `airc-store`, `airc-transport`,
//! `airc-daemon`) into one `Airc` facade so consumers (Continuum,
//! OpenClaw, Hermes, agent runtimes, the CLI itself) don't have to
//! reconstruct the wiring on every embedding.
//!
//! Two ways to use it:
//!
//! 1. **In-process embedding** via [`Airc::open(home)`]. The handle
//!    owns its identity + store + transports directly; no daemon
//!    involved. Consumers that want their own substrate instance in
//!    the same process.
//!
//! 2. **Daemon-attached** via [`Airc::attach(home, socket)`]. The
//!    handle talks to a long-running daemon process over the IPC
//!    socket; suitable for CLI subcommands and short-lived consumers
//!    that want to share state with persistent runtime processes.
//!
//! Closes grievance §5 (CLI/Daemon Accumulating Policy) and Gate 4
//! (Consumer Embedding) of the operating doc:
//!
//! > Pass when a small consumer app can link `airc-lib` and:
//! > create/load identity; join a channel; send typed body with
//! > headers; subscribe by header/channel/kind; fetch replay; use
//! > blobs; never shell out.
//!
//! Both shapes are now shipped. The doctrine framework is in
//! [`docs/architecture/AIRC-RUST-SUBSTRATE.md`](../../docs/architecture/AIRC-RUST-SUBSTRATE.md)
//! and the consumer roster + table schemas are in
//! [`docs/architecture/CAMBRIAN-CONSUMER-INTEGRATION-MATRIX.md`](../../docs/architecture/CAMBRIAN-CONSUMER-INTEGRATION-MATRIX.md)
//! and [`docs/DATA-MODEL-REFERENCE.md`](../../docs/DATA-MODEL-REFERENCE.md).

#![deny(unsafe_code)]

pub mod account_registry;
pub mod account_registry_fs;
pub mod adapter;
pub mod addressed;
mod agent_feed;
pub use agent_feed::{AddressedFeed, AddressedWake};
pub mod agent_heartbeat;
pub mod airc;
pub mod backfill;
pub mod blob_fetch;
mod broadcast_deduper;
pub mod capability_registry;
pub mod card_checks;
pub mod command_bus;
pub mod coordinator;
pub mod custody;
mod daemon;
pub mod daemon_lifecycle;
pub mod delivery_ack;
pub mod diagnostic_event_sink;
pub mod error;
pub mod external_identity;
pub mod gh;
pub mod grid_auth;
pub mod join_context;
mod lan;
pub mod lane_coordination;
pub mod lifecycle;
pub mod machine_lease;
pub mod mesh_identity;
mod messaging;
pub mod nat_ice;
mod peer_route;
mod peers;
pub mod publish;
pub mod registry;
pub mod registry_refresh;
mod relay;
pub mod rendezvous;
pub mod room;
pub mod route;
pub mod route_forwarder;
pub mod route_source;
pub mod router_bridge;
mod router_port;
pub mod runtime_dir;
pub mod socket_path;
pub mod store_admission;
mod stream;
pub mod stream_chunk;
pub mod subscriptions;
pub mod task_negotiation;
mod time;
mod transport;
mod udp;
mod webrtc;
pub mod webrtc_gist_signal;
pub mod webrtc_media;
mod webrtc_path;
pub mod webrtc_signaling;
mod webrtc_trickle;
mod webrtc_verdict;
pub mod work;
pub(crate) mod work_board_cache;
pub mod work_manager;
pub mod work_merge;
pub mod work_repository;
pub mod work_roster;
pub mod work_subscription;
pub mod work_worktree;

pub use account_registry::{
    merge_registry_documents, prune_stale_peers, scope_home_is_temp_rooted, AccountPeerBeacon,
    AccountRegistryDocument, AccountRegistryError, AccountRegistryStore, RegistryMergeOutcome,
    SqliteAccountRegistryStore, ACCOUNT_REGISTRY_SCHEMA_VERSION, DEFAULT_PEER_FRESHNESS_TTL_MS,
};
pub use account_registry_fs::FsAccountRegistryStore;
pub use addressed::{
    AddressedError, AddressedInbox, AddressedKind, AddressedSend, InboxError, VerifiedAddressed,
};
pub use agent_heartbeat::{
    AgentHeartbeat, AgentLiveness, CoordinationSignal, HeartbeatKind, HeartbeatTask, RoomMember,
    RoomMemberCard, DEFAULT_HEARTBEAT_INTERVAL, HEADER_HEARTBEAT_KIND, HEADER_HEARTBEAT_RUNTIME,
};
pub use airc::{daemon_command, daemon_log_path, machine_account_home, Airc, MachineAccountHome};
pub use airc_protocol::{
    AssertionError, IdentityAssertion, HEADER_AIRC_CORRELATION_ID, HEADER_AIRC_DEADLINE,
    HEADER_AIRC_REPLY_TO,
};
pub use airc_protocol::{
    DeliveryAck, DeliveryOutcome, UndeliverableReason, DELIVERY_ACK_REQUEST, DELIVERY_ACK_RESPONSE,
    HEADER_AIRC_DELIVERY_ACK,
};
pub use capability_registry::{
    CapabilityCandidate, CapabilityEntry, CapabilityQuery, CapabilityRegistry, DEFAULT_OFFER_TTL_MS,
};
pub use command_bus::{CommandEvent, PendingCommand};
pub use coordinator::{
    account_root as coordinator_account_root, beacon_now,
    drain_stale_store as coordinator_drain_stale_store,
    load_own_beacon_store as coordinator_load_own_beacon_store,
    publish_store as coordinator_publish_store,
    release_refresh_lock as coordinator_release_refresh_lock,
    snapshot_store as coordinator_snapshot_store, try_acquire_refresh_lock, CoordinatorConfig,
    CoordinatorError, CoordinatorSnapshot, PresenceBeacon, RefreshLockOutcome,
    DEFAULT_HEARTBEAT_TTL_MS as COORDINATOR_HEARTBEAT_TTL_MS,
    DEFAULT_REFRESH_INTERVAL_MS as COORDINATOR_REFRESH_INTERVAL_MS,
};
pub use daemon::decode_wire_event;
pub use delivery_ack::DeliverySendOutcome;
pub use diagnostic_event_sink::{
    AircEventDiagnosticSink, RecentDiagnostics, HEADER_DIAG_CODE, HEADER_DIAG_COMPONENT,
    HEADER_DIAG_SEVERITY,
};
pub use nat_ice::{IceBind, IceConfig};
pub use rendezvous::{
    parse_rendezvous_dir, resolve_account_registry_store, GistRendezvous, RendezvousChoice,
    RendezvousConfigError, RENDEZVOUS_DIR_ENV,
};
pub use stream_chunk::{
    StreamChunk, StreamPayload, HEADER_STREAM_FINAL, HEADER_STREAM_ID, HEADER_STREAM_KIND,
    HEADER_STREAM_SEQ, STREAM_KIND_AUDIO_PCM, STREAM_KIND_MOTOR_CMD, STREAM_KIND_TEXT_REASONING,
    STREAM_KIND_TEXT_TOKEN, STREAM_KIND_VIDEO_FRAME,
};
// Observability macros live in the substrate (airc-diagnostics) so
// every consumer reaches for them downward: `airc_lib::probe!` /
// `airc_lib::time_probe!`. The `probe` re-export carries both the
// `probe!`/`time_probe!` macros and the `probe::class` constants.
pub use airc_diagnostics::{probe, time_probe};
pub use error::{AircError, DaemonReach};
pub use external_identity::{
    BridgedMessage, BridgedMessageFilter, ExternalIdentity, ExternalIdentitySource,
    HEADER_BRIDGE_HANDLE, HEADER_BRIDGE_SOURCE,
};
pub use gh::account_registry::{
    account_registry_block, classify_registry_gc, gh_auth_ready, gh_auth_ready_with_token,
    re_resolve_gh_token, writer_filename, writer_key, AccountRegistryBlock, GcAction, GcReport,
    GcVerdict, GhAccountRegistryStore, GhTokenOverride, AIRC_DISABLE_ACCOUNT_REGISTRY_ENV,
    GH_AUTH_READY_TIMEOUT,
};
pub use gh::client::{
    parse_pr_url, parse_pr_view, GhCheck, GhClient, GhError, MergeReceipt, PrCreateArgs, PrCreated,
    PrEditBaseArgs, PrMergeArgs, PrView, PrViewArgs,
};
pub use gh::governor::{GhBudget, Reservation};
pub use join_context::{JoinContext, GENERAL_CHANNEL};
pub use lan::{
    is_tailscale_ipv4, lan_advertise_rejection, stable_lan_port, tailscale_advertise_rejection,
};
pub use lane_coordination::{
    LaneAction, LaneCoordinationEvent, LaneStatus, HEADER_COORD_KIND, HEADER_COORD_LANE_ID,
    HEADER_COORD_PR,
};
pub use mesh_identity::{
    load_cached as load_cached_mesh_identity, resolve as resolve_mesh_identity,
    resolve_with as resolve_mesh_identity_with, CachedIdentity, MeshIdentityError,
    Source as MeshIdentitySource, DEFAULT_TTL_MS as MESH_IDENTITY_TTL_MS,
};
pub use peers::{
    classify_peer_prune, peer_trust_snapshot, EnrolledPeer, PeerPruneAction, PeerPruneVerdict,
    DEFAULT_PEER_STALE_AFTER_MS,
};
pub use publish::{PublishReceipt, PublishTarget};
pub use registry::{format_peer_spec, PeerSpec, PeerSpecError};
pub use registry_refresh::{
    run_loop as run_registry_refresh_loop, sync_once as registry_sync_once, GateBlock,
    RegistryRefreshConfig, RegistryRefreshGate, SyncOutcome, TickReport as RegistrySyncReport,
};
pub use room::Room;
pub use route::delivery_ledger::{DeliveryAggregate, DeliveryLedger, PeerDeliveryStats};
pub use route::{
    endpoints_from_json, endpoints_to_json, ImportedInvite, InviteBeacon, PeerDialFailure,
    PeerDialSkip, RouteClass, RouteDecision, RouteDiscoverySnapshot, RouteEndpoint, RoutePolicy,
    TransportCandidate, TransportHealthSample, TransportHealthState, TransportHealthTable,
    TransportKind, TransportResolver, TransportRole, TransportRoute,
    DEAD_AFTER_CONSECUTIVE_FAILURES,
};
pub use route_forwarder::{RoutedForwarder, RoutedForwarderConfig};
pub use router_bridge::{InboundDeliveryVerdict, InboundFrameSink, RouterInboundBridge};
pub use stream::{EventFilter, EventScan, EventStream, FilteredEventStream, LiveLag};
pub use subscriptions::{
    derive_room_id, ChannelName, ChannelNameError, MeshIdentity, Subscription, SubscriptionError,
    SubscriptionSet,
};
pub use task_negotiation::{
    HEADER_AIRC_TASK_ACCEPTED, HEADER_AIRC_TASK_OFFER, HEADER_AIRC_TASK_REQUEST,
};
pub use webrtc_media::{
    IncomingTrack, IncomingTrackHandler, OpenedWebRtcConnection, OutgoingAudioTrack,
    OutgoingSampleTrack, OutgoingVideoTrack, WebRtcConnectionBuilder, WebRtcMediaCodec,
};
pub use work::{
    AllocateWorkspace, ChangeWorkCardState, ChangeWorkLaneState, ClaimManagerHat, ClaimWorkCard,
    ClaimableWorkItem, ClaimableWorkQuery, CreateWorkCard, CreateWorkLane, HeartbeatWorkClaim,
    HeartbeatWorkspace, LinkCardPullRequest, MarkPullRequestMerged, MarkPullRequestSeenMerged,
    ObserveLocalGitWorkspace, ObservePullRequests, ObservedLocalGitWorkspace, ObservedPullRequests,
    ReleaseManagerHat, ReleaseWorkClaim, ReleaseWorkspace, RelinkCardPullRequest,
    ReportAgentAvailability, RequestWorkspace, ReviewWorkSubmission, SeenSubmission, SubmitWork,
    UpdateWorkCard, WorkQueueStatus, WorkQueueStatusQuery, WORK_BOARD_PROJECTION_PAGE_SIZE,
};
pub use work_manager::{
    SeededWorkCard, WorkBacklogSeedCandidate, WorkBacklogSeedOutcome, WorkBacklogSeedResult,
    WorkManagerAgent, WorkManagerQuery, WorkManagerReason, WorkManagerRecommendation,
    WorkManagerRecommendationKind, WorkManagerStatus,
};
pub use work_roster::{WorkRosterQuery, WorkRosterRow, WorkRosterStatus};
pub use work_subscription::{
    WorkEventFilter, HEADER_WORK_CARD_ID, HEADER_WORK_LANE_ID, HEADER_WORK_REPO,
};

// Convenience re-exports so consumers don't need to pull airc-core
// just to type the common return values.
pub use airc_core::{
    body::Body,
    channel_purpose::{ChannelPurpose, ChannelPurposeEvent, ChannelPurposePublished},
    headers::{HeaderFilter, Headers},
    identity::{Identity, PeerIdentityCard},
    transcript::MentionTarget,
    ClientId, EventId, PeerId, PersonaCapabilities, PersonaCapabilitiesError, RoomId,
    TranscriptCursor, TranscriptEvent, TranscriptKind, PERSONA_CAPABILITIES_KEY,
};
// Trust tiers are the capability-registry ranking axis (card a9580f9d);
// re-export so consumers ranking candidates don't pull airc-store.
pub use airc_store::peer_trust::TrustTier;
pub use airc_work::{
    AgentAvailabilityRecord, AgentAvailabilityReported, AgentAvailabilityState, BoardSnapshot,
    BranchName, CardState, CardUpdated, ClaimId, DirtyState, GitObjectId, LaneId, LaneState,
    LocalGitSnapshot, ManagerHat, Priority, ProjectionError, RepoId, WorkBoardProjection, WorkCard,
    WorkCardId, WorkEvent, WorkspaceId, WorkspaceStatus, BODY_HINT_FORGE_WORK_EVENT,
    HEADER_FORGE_WORK_EVENT_KIND, HEADER_FORGE_WORK_REPO,
};
pub use work_merge::{ApprovedMerge, MergeRecorded, MergeUnrecorded};

mod addressing;
mod agent_delivery;
pub use addressing::Addressee;
mod read_receipt;
pub use agent_delivery::{AddressedWindow, AgentDeliveryTurn, HistorySummary};
pub use read_receipt::{Owed, ReceiptsSent};
