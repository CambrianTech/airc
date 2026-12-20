//! Card 1998f6cb — routed-ack: ordinary room messages must traverse
//! established LAN routes in BOTH directions, with truthful delivery
//! semantics.
//!
//! After #1156, inbound LAN frames reach the daemon's router (and
//! every subscribed scope). This file proves the OUTBOUND mirror: a
//! local `airc send` (IPC → `router.publish`) is offered to the route
//! layer and forwarded over the EXISTING lan-tcp connection to peer
//! daemons, whose inbound bridge publishes it for their scopes —
//! end-to-end over real TLS between in-process daemons (hermetic temp
//! homes, RAII teardown, no production daemon or route touched).
//!
//! Pinned here:
//!   1. THE acceptance test: a room send on machine A appears exactly
//!      once in machine B's subscribed scope transcript — and the
//!      reverse direction too.
//!   2. Loop prevention: B never forwards A's frame back to A (origin
//!      link check — observed before A's owner deduplicates wire arrivals,
//!      with a later B publication as an ordered forwarding barrier).
//!   3. Transitive mesh forwarding terminates: A—B—C line topology
//!      delivers A's message to C exactly once, with no echo storm.
//!   4. The ring-marked-but-unpersisted retry edge: the remote
//!      persists but REPORTS failure (ack-uncertainty window) → the
//!      forwarder retries with the SAME event identity → the remote
//!      dedups (`publish_if_new`) and acks `delivered` — exactly one
//!      visible copy, no false `Duplicate`-into-`Delivered` for a
//!      frame that never landed (#1156's poisoning fix is the other
//!      half of this contract).
//!   5. Backpressure is loud: a saturated per-peer forward queue emits
//!      `RoutedForwardQueueSaturated`; an unconfirmed forward (hollow
//!      peer that never acks) emits `RoutedForwardFailed`. Never
//!      silent.

mod common;

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use airc_core::{Body, EventId, PeerId};
use airc_diagnostics::{DiagnosticCode, MemoryDiagnosticSink};
use airc_lib::{
    Airc, InboundDeliveryVerdict, InboundFrameSink, PeerSpec, RoutedForwarder,
    RoutedForwarderConfig, RouterInboundBridge,
};
use airc_protocol::{Frame, PeerKeyRegistry, PeerKeypair};
use airc_relay::{RelayServer, RelayServerConfig};
use airc_store::{EventStore, SqliteEventStore};
use airc_transport::LanTcpAdapter;
use async_trait::async_trait;
use common::Machine;

const ROOM: &str = "routed-forward-room";

/// One simulated machine with the FULL production daemon wiring of
/// `run_daemon`: an inbound `RouterInboundBridge` and an outbound
/// `RoutedForwarder` installed on the daemon's router, sharing one
/// LAN-gateway handle (the in-process stand-in for the daemon's
/// listener/dialer handles).
struct LinkedMachine {
    machine: Machine,
    gateway: Airc,
    forwarder: RoutedForwarder,
}

async fn coordinator_store(machine: &Machine) -> Arc<dyn EventStore> {
    Arc::new(
        SqliteEventStore::open_path(&machine.wire_root().join("events.sqlite"))
            .await
            .expect("open machine coordinator store"),
    )
}

async fn boot_linked(config: RoutedForwarderConfig) -> LinkedMachine {
    let machine = Machine::boot().await;
    let gateway = boot_gateway(&machine, None).await;
    let forwarder = RoutedForwarder::install(&machine.daemon.router(), config);
    forwarder.add_link(gateway.clone()).await;
    LinkedMachine {
        machine,
        gateway,
        forwarder,
    }
}

/// Publish `count` durable events into `channel` on `machine`; their ids,
/// oldest first.
async fn seed_history(
    machine: &Machine,
    channel: airc_core::RoomId,
    from: PeerId,
    count: usize,
) -> Vec<EventId> {
    use airc_bus::envelope::{DeliveryClass, Envelope, Kind};
    let mut ids = Vec::with_capacity(count);
    for n in 0..count {
        let env = Envelope::new(
            channel,
            (from, airc_core::ClientId::new()),
            Kind::Message,
            DeliveryClass::Durable,
            bytes::Bytes::from(Body::text(format!("seeded history {n}")).to_payload()),
        );
        ids.push(env.event_id);
        machine
            .daemon
            .router()
            .publish(env)
            .await
            .expect("seed history");
        if n % 128 == 0 {
            tokio::task::yield_now().await;
        }
    }
    ids
}

/// More than one backfill page of history, so a first walk of it is truncated
/// and leaves a stretch below its first page.
async fn seed_more_than_a_page(
    machine: &Machine,
    channel: airc_core::RoomId,
    from: PeerId,
) -> Vec<EventId> {
    seed_history(
        machine,
        channel,
        from,
        airc_lib::backfill::BACKFILL_PAGE + 50,
    )
    .await
}

/// How many copies of each of `ids` `scope` holds in its current room.
async fn copies_of(scope: &Airc, ids: &[EventId]) -> Vec<usize> {
    let held = scope.page_recent(4_096).await.expect("page_recent");
    ids.iter()
        .map(|id| held.iter().filter(|event| event.event_id == *id).count())
        .collect()
}

/// Open a LAN-gateway handle on `machine` with the (optionally
/// wrapped) inbound bridge installed — exactly what `run_daemon` does
/// for its transport-owning handles.
async fn boot_gateway(
    machine: &Machine,
    wrap: Option<&dyn Fn(Arc<RouterInboundBridge>) -> Arc<dyn InboundFrameSink>>,
) -> Airc {
    let bridge = Arc::new(RouterInboundBridge::new(
        machine.daemon.router(),
        coordinator_store(machine).await,
    ));
    let gateway = Airc::open_with_wire_root_for_test(
        machine.wire_root().join("lan-gateway"),
        machine.wire_root().to_path_buf(),
    )
    .await
    .expect("open lan gateway handle");
    match wrap {
        Some(wrap) => gateway.set_inbound_frame_sink(wrap(bridge)),
        None => gateway.set_inbound_frame_sink(bridge),
    }
    gateway
}

/// Establish the LAN route `dialer → listener` (mutual trust + TLS),
/// mirroring what stored-endpoint route discovery produces. Returns
/// the listener's bound address.
async fn link(dialer: &Airc, listener: &Airc) -> SocketAddr {
    common::trust(dialer, listener).await;
    let addr = listener
        .listen_lan(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("listener binds");
    dialer
        .connect_lan(addr, listener.peer_id())
        .await
        .expect("dialer connects");
    addr
}

/// Poll a scope's transcript until `event_id` appears (10s budget),
/// then return how many copies are visible.
async fn wait_for_copies(scope: &Airc, event_id: EventId) -> usize {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let recent = scope.page_recent(64).await.expect("page_recent");
        let copies = recent.iter().filter(|e| e.event_id == event_id).count();
        if copies > 0 {
            return copies;
        }
        if tokio::time::Instant::now() >= deadline {
            return 0;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn clear_route_health(gateways: [&Airc; 2]) {
    for gateway in gateways {
        gateway
            .replace_transport_health([])
            .expect("clear route health");
    }
}

async fn close_hop(
    stop: tokio::sync::oneshot::Sender<()>,
    hop: tokio::task::JoinHandle<()>,
    disconnects: [(PeerId, &mut tokio::sync::mpsc::Receiver<PeerId>); 2],
) {
    stop.send(()).expect("close fixture hop");
    hop.await.expect("fixture hop stopped");
    tokio::time::timeout(Duration::from_secs(10), async {
        for (peer, events) in disconnects {
            assert_eq!(events.recv().await, Some(peer));
        }
    })
    .await
    .expect("both real TLS sessions observed disconnected");
}

fn copies_in(events: &[airc_core::TranscriptEvent], event_id: EventId) -> usize {
    events.iter().filter(|e| e.event_id == event_id).count()
}

/// Poll a forwarder until at least `n` forwards are ack-confirmed
/// delivered (10s budget). The confirmation is asynchronous with
/// remote visibility: the remote publishes (visible to its scopes)
/// BEFORE its ack travels back, so asserting the counter immediately
/// after observing visibility is a race the slower CI runners lose.
async fn wait_for_confirmed(forwarder: &RoutedForwarder, n: u64) -> u64 {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let confirmed = forwarder.confirmed_count();
        if confirmed >= n || tokio::time::Instant::now() >= deadline {
            return confirmed;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// THE acceptance test (the card): an ordinary room send on daemon A —
/// the routed IPC path, NOT the point-to-point `lan-send` verb —
/// appears in daemon B's subscribed scope transcript, and the reverse
/// direction works over the same single TLS connection.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn routed_room_send_traverses_lan_both_directions() {
    let a = boot_linked(RoutedForwarderConfig::default()).await;
    let b = boot_linked(RoutedForwarderConfig::default()).await;
    link(&a.gateway, &b.gateway).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b.machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");

    // A → B: the leg that was dead (daemon-originated ROUTED sends).
    let id_ab = op_a
        .say("ordinary room message, machine A to machine B")
        .await
        .expect("op-a says");
    assert_eq!(
        wait_for_copies(&op_b, id_ab).await,
        1,
        "machine A's room send must appear exactly once in machine B's \
         subscribed scope transcript"
    );

    // B → A over the SAME established connection (no re-dial: B never
    // dialed A; its only route is the connection A opened).
    let id_ba = op_b
        .say("and back again, machine B to machine A")
        .await
        .expect("op-b says");
    assert_eq!(
        wait_for_copies(&op_a, id_ba).await,
        1,
        "machine B's room send must traverse the same LAN connection back \
         to machine A's subscribed scope"
    );

    // Truthful semantics: each forwarder gets a delivered confirmation
    // (asynchronous with visibility — poll, don't race the ack leg).
    assert!(
        wait_for_confirmed(&a.forwarder, 1).await >= 1,
        "A→B must be ack-confirmed"
    );
    assert!(
        wait_for_confirmed(&b.forwarder, 1).await >= 1,
        "B→A must be ack-confirmed"
    );

    // Exactly-once at the source too (no echo doubled anything).
    let recent_a = op_a.page_recent(64).await.expect("page op-a");
    assert_eq!(copies_in(&recent_a, id_ab), 1);
    let recent_b = op_b.page_recent(64).await.expect("page op-b");
    assert_eq!(copies_in(&recent_b, id_ba), 1);

    // Profile updates use this SAME routed room path, preserving the scope
    // sender instead of the transport gateway's machine identity.
    let mut profile = airc_core::identity::Identity::new("Scope A reviewer");
    profile.status = "reviewing".into();
    op_a.set_local_identity_card(profile.clone())
        .await
        .expect("update profile");
    let published = op_a
        .page_recent(64)
        .await
        .unwrap()
        .into_iter()
        .rev()
        .find(|event| {
            event.kind == airc_core::TranscriptKind::IdentityPublished
                && event.peer_id == op_a.peer_id()
                && event
                    .body
                    .as_ref()
                    .and_then(|body| {
                        airc_core::identity::decode_peer_identity_card(event.peer_id, body)
                    })
                    .is_some_and(|card| card.identity == profile)
        })
        .expect("profile is in the publishing daemon transcript");
    assert_eq!(wait_for_copies(&op_b, published.event_id).await, 1);

    let victim_before = op_b.peer_identity_card(op_b.peer_id()).await.unwrap();
    let spoof = airc_core::identity::IdentityEvent::PeerIdentityCard(
        airc_core::identity::PeerIdentityCard {
            peer_id: op_b.peer_id(),
            identity: airc_core::identity::Identity::new("forged victim name"),
            emitted_at_ms: published.occurred_at_ms.saturating_add(1_000),
        },
    );
    let rejected = op_a
        .publish(
            airc_lib::PublishTarget::CurrentRoom,
            airc_protocol::FrameKind::Event,
            Body::Json(serde_json::to_value(spoof).unwrap()),
            airc_core::Headers::new(),
        )
        .await
        .unwrap();
    // The existing ordered link's following message is a processing barrier:
    // the remote identity observer has finished both preceding Event frames.
    let barrier = op_a.say("profile projection barrier").await.unwrap();
    assert_eq!(wait_for_copies(&op_b, barrier).await, 1);
    let remote = op_b.page_recent(64).await.unwrap();
    let card_event = remote
        .iter()
        .find(|event| event.event_id == published.event_id)
        .expect("remote retained updated profile");
    assert_eq!(
        card_event.kind,
        airc_core::TranscriptKind::IdentityPublished
    );
    assert_eq!(card_event.peer_id, op_a.peer_id());
    assert_eq!(
        op_b.peer_identity_card(op_a.peer_id())
            .await
            .unwrap()
            .expect("remote durable identity index")
            .identity,
        profile
    );
    assert_eq!(
        op_b.peer_identity_card(op_b.peer_id()).await.unwrap(),
        victim_before,
        "a peer cannot update another sender's identity card"
    );
    assert_eq!(
        remote
            .iter()
            .find(|event| event.event_id == rejected.event_id)
            .expect("spoof remains an auditable system event")
            .kind,
        airc_core::TranscriptKind::System
    );
}

/// The daemon's gateway is NOT IPC-attached and does not subscribe to the
/// project room. Both history and the hosted-room set must come from its real
/// owner bridge. Seed before installing the forwarder so live delivery cannot
/// disguise a broken backfill. The oldest card lies behind the former500 tail;
/// a later room's first page must arrive before this busy room's second page.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_backfill_recovers_history_and_quiet_reconnect_exactly_once() {
    use airc_bus::{DeliveryClass, Envelope, Kind};
    use airc_lib::CreateWorkCard;
    use airc_work::{Priority, RepoId};
    use futures::StreamExt;

    let source = Machine::boot().await;
    source.pin_identity("fixture:owner-backfill").await;
    let history_probe = Arc::new(HistoryReadProbe::default());
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&history_probe)),
        })
    };
    let source_gateway = boot_gateway(&source, Some(&wrap)).await;
    source_gateway
        .join("backfill-control")
        .await
        .expect("control");
    // Response dispatch must use the request room, not this different default.
    source_gateway
        .join("source-default")
        .await
        .expect("default");
    let publisher = source.attach("publisher").await;
    let room = publisher.join(ROOM).await.expect("project room");
    let card_id = publisher
        .create_work_card(CreateWorkCard::new(
            RepoId::new("fixture/backfill").expect("repo"),
            "created while the other machine was offline",
            Priority::P1,
        ))
        .await
        .expect("create source card");
    let created = source
        .daemon
        .router()
        .durable_tail(room.channel, 16)
        .await
        .expect("creation receipt")
        .into_iter()
        .find(|env| env.headers.get("forge.work.card_id") == Some(&card_id.to_string()))
        .expect("exact CardCreated receipt");
    let mut expected = vec![created.event_id];
    for n in 1..650 {
        let env = Envelope::new(
            room.channel,
            (publisher.peer_id(), airc_core::ClientId::new()),
            Kind::Message,
            DeliveryClass::Durable,
            bytes::Bytes::from(Body::text(format!("offline history {n}")).to_payload()),
        );
        expected.push(env.event_id);
        source
            .daemon
            .router()
            .publish(env)
            .await
            .expect("seed history");
        if n % 128 == 0 {
            tokio::task::yield_now().await;
        }
    }
    // This fixed name sorts after ROOM under the pinned mesh identity. Keep
    // separate scopes so the existing project/default-room controls remain.
    let quiet_publisher = source.attach("quiet-publisher").await;
    let quiet_room = quiet_publisher
        .join("quiet-backfill-marker-14")
        .await
        .expect("quiet source room");
    assert!(room.channel.0 < quiet_room.channel.0);
    let quiet_id = quiet_publisher
        .say("a quiet room must not wait for another room's old history")
        .await
        .expect("quiet marker persists before any connection");
    let first_page = source
        .daemon
        .router()
        .durable_tail(room.channel, airc_lib::backfill::BACKFILL_PAGE)
        .await
        .expect("initial source page");
    assert_eq!(first_page.len(), airc_lib::backfill::BACKFILL_PAGE);
    let second_page_before = first_page.first().expect("nonempty source page").cursor();
    let source_forwarder =
        RoutedForwarder::install(&source.daemon.router(), RoutedForwarderConfig::default());
    let source_recovery = MemoryDiagnosticSink::default();
    source_forwarder.set_diagnostic_sink(Arc::new(source_recovery.clone()));
    source_forwarder.add_link(source_gateway.clone()).await;

    let receiving = boot_linked(RoutedForwarderConfig::default()).await;
    let receiver_recovery = MemoryDiagnosticSink::default();
    receiving
        .forwarder
        .set_diagnostic_sink(Arc::new(receiver_recovery.clone()));
    receiving
        .machine
        .pin_identity("fixture:owner-backfill")
        .await;
    receiving
        .gateway
        .join("backfill-control")
        .await
        .expect("control");
    let reader = receiving.machine.attach("project-reader").await;
    reader.join(ROOM).await.expect("reader joins project only");
    let quiet_reader = receiving.machine.attach("quiet-reader").await;
    assert_eq!(
        quiet_reader
            .join("quiet-backfill-marker-14")
            .await
            .expect("quiet reader room")
            .channel,
        quiet_room.channel
    );
    for gateway in [&source_gateway, &receiving.gateway] {
        assert!(!gateway.is_daemon_attached(), "actual daemon-host shape");
        assert!(gateway
            .subscription_set()
            .await
            .expect("gateway subscriptions")
            .all()
            .all(|subscription| subscription.room_id != room.channel));
    }
    assert!(reader
        .work_board()
        .await
        .expect("empty board")
        .card(card_id)
        .is_none());
    let mut changes = reader.subscribe().await.expect("arm recovery observer");
    let mut pending: std::collections::HashSet<_> = expected.iter().copied().collect();
    let mut emitted = std::collections::HashMap::<EventId, usize>::new();
    let mut first_consumed = None;
    let mut last_consumed = None;
    common::trust(&receiving.gateway, &source_gateway).await;
    let source_addr = source_gateway
        .listen_lan(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("source listens");
    // One transparent TCP hop lets this same scenario close the real TLS
    // session without exposing test-only disconnect APIs on Airc. Dropping the
    // stop sender also closes the hop if an assertion fails.
    let proxy = Arc::new(
        tokio::net::TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("proxy listener"),
    );
    let proxy_addr = proxy.local_addr().expect("proxy address");
    let start_hop = || {
        let proxy = Arc::clone(&proxy);
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            tokio::select! {
                _ = stopped => {}
                _ = async {
                    let (mut incoming, _) = proxy.accept().await.expect("proxy accept");
                    let mut outgoing = tokio::net::TcpStream::connect(source_addr)
                        .await.expect("proxy upstream");
                    let _ = tokio::io::copy_bidirectional(&mut incoming, &mut outgoing).await;
                } => {}
            }
        });
        (stop, task)
    };
    let (stop, hop) = start_hop();
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    *history_probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: room.channel,
        before: Some(second_page_before),
        captured,
        released,
    });
    // Fresh/down route tables must become send-ready before either connection
    // callback dispatches recovery, including the accepted-session direction.
    clear_route_health([&source_gateway, &receiving.gateway]);
    receiving
        .gateway
        .connect_lan(proxy_addr, source_gateway.peer_id())
        .await
        .expect("initial authenticated session");
    // No room send wakes the forwarder: the connection itself starts recovery.
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("busy room reaches its exact second-page cursor")
        .expect("captured second page signal");
    assert_eq!(
        wait_for_copies(&quiet_reader, quiet_id).await,
        1,
        "later room recovers while the earlier room's second page is held"
    );
    {
        let reads = history_probe.reads.lock().expect("history read trace");
        let first = reads
            .iter()
            .position(|read| *read == (room.channel, None))
            .expect("busy room first page");
        let quiet = reads
            .iter()
            .position(|read| *read == (quiet_room.channel, None))
            .expect("quiet room first page");
        let second = reads
            .iter()
            .position(|read| *read == (room.channel, Some(second_page_before)))
            .expect("busy room second page");
        assert!(
            first < quiet && quiet < second,
            "request pages fairly, preserving the responder cursor: {reads:?}"
        );
    }
    // what this catches: coverage that lives only in the running pass. With the
    // second page held at the responder, the first page is ingested and the map
    // already in the transcript's store names the stretch still owed, exactly
    // at the responder's continuation; it is a row of the machine's own store,
    // which is what a restarted daemon opens.
    let mid_walk = receiving
        .gateway
        .backfill_coverage(source_gateway.peer_id(), room.channel)
        .await
        .expect("stored coverage while a page is held");
    assert!(mid_walk.head().is_some(), "the newest end is recorded");
    assert_eq!(
        mid_walk.holes().len(),
        1,
        "one stretch is owed: {mid_walk:?}"
    );
    assert_eq!(mid_walk.holes()[0].before, second_page_before);
    assert!(!mid_walk.holes()[0].dormant);
    let stored = coordinator_store(&receiving.machine)
        .await
        .get_scoped_state(
            &format!("backfill:{}", source_gateway.peer_id()),
            &room.channel.to_string(),
        )
        .await
        .expect("read the machine's transcript store")
        .expect("the map is a row beside the transcript, where a restart finds it");
    assert!(stored.version >= 1, "written after the first ingested page");
    assert!(reader
        .work_board()
        .await
        .expect("busy history remains incomplete while its second page is held")
        .card(card_id)
        .is_none());
    release.send(()).expect("release busy room's second page");
    // The oldest creation is first in the final ascending page. Seeing it
    // alone is not a barrier for the remaining frames in that page.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !pending.is_empty() {
            let event = changes
                .next()
                .await
                .expect("recovery observer remains open")
                .expect("recovery observer did not lag");
            *emitted.entry(event.event_id).or_default() += 1;
            if pending.remove(&event.event_id) {
                first_consumed.get_or_insert_with(|| Arc::clone(&event));
                last_consumed = Some(event);
            }
        }
    })
    .await
    .expect("all expected owner-history frames arrive before the final assertion");
    let first_consumed = first_consumed.expect("first delivered history event");
    let last_consumed = last_consumed.expect("last delivered history event");
    let consumer = "join-feed:fixture-reader";
    let other_consumer = "persona:fixture-reader";
    reader
        .save_runtime_cursor_for_event(consumer, &last_consumed)
        .await
        .expect("checkpoint consumed history");
    reader
        .save_runtime_cursor_for_event(other_consumer, &first_consumed)
        .await
        .expect("independent consumer remains at its own position");
    reader
        .save_runtime_cursor_for_event(consumer, &first_consumed)
        .await
        .expect("a late older acknowledgement succeeds without rewinding");
    let reopened_reader = receiving.machine.attach("project-reader").await;
    assert_eq!(
        reopened_reader.load_runtime_cursor(consumer).await.unwrap(),
        Some(last_consumed.cursor()),
        "a reopened consumer retains its durable full-tuple checkpoint"
    );
    assert_eq!(
        reopened_reader
            .load_runtime_cursor(other_consumer)
            .await
            .unwrap(),
        Some(first_consumed.cursor())
    );
    assert!(reader
        .work_board()
        .await
        .expect("recovered board")
        .card(card_id)
        .is_some());
    let received = receiving
        .machine
        .daemon
        .router()
        .durable_tail(room.channel, 1_000)
        .await
        .expect("received owner history");
    for event_id in &expected {
        assert_eq!(
            received
                .iter()
                .filter(|env| env.event_id == *event_id)
                .count(),
            1
        );
    }

    // Importing the forward history does not settle the reverse recovery.
    // Cutting that initial exchange can strand its reply behind the existing
    // request deadline and contaminate the reconnect assertion below. Observe
    // both owners, rather than sleeping or increasing the delivery timeout.
    tokio::time::timeout(Duration::from_secs(10), async {
        for (diagnostics, peer) in [
            (&source_recovery, receiving.gateway.peer_id()),
            (&receiver_recovery, source_gateway.peer_id()),
        ] {
            let peer = peer.to_string();
            while !diagnostics.events().iter().any(|event| {
                event.code == DiagnosticCode::RoutedBackfillSettled
                    && event.fields.get("peer") == Some(&peer)
            }) {
                tokio::task::yield_now().await;
            }
        }
    })
    .await
    .expect("both initial recovery owners settle before the first disconnect");
    // Every event of this history is newer than the first-contact floor, so the
    // walk reached its start: nothing is left to ask and nothing is unknown.
    let walked = receiving
        .gateway
        .backfill_coverage(source_gateway.peer_id(), room.channel)
        .await
        .expect("stored coverage after the walk");
    assert_eq!(walked.next_hole(), None, "no open stretch: {walked:?}");
    assert!(
        walked.holes().is_empty(),
        "walked to the start above the floor: fully held: {walked:?}"
    );

    let (source_gone, mut source_disconnects) = tokio::sync::mpsc::channel(2);
    source_gateway.set_disconnect_observer(Arc::new(move |peer| {
        let _ = source_gone.try_send(peer);
    }));
    let (receiver_gone, mut receiver_disconnects) = tokio::sync::mpsc::channel(2);
    receiving
        .gateway
        .set_disconnect_observer(Arc::new(move |peer| {
            let _ = receiver_gone.try_send(peer);
        }));
    close_hop(
        stop,
        hop,
        [
            (receiving.gateway.peer_id(), &mut source_disconnects),
            (source_gateway.peer_id(), &mut receiver_disconnects),
        ],
    )
    .await;

    let offline_card = publisher
        .create_work_card(CreateWorkCard::new(
            RepoId::new("fixture/backfill").expect("repo"),
            "created during the same peer's disconnection",
            Priority::P1,
        ))
        .await
        .expect("offline card persists at source");
    let offline_created = source
        .daemon
        .router()
        .durable_tail(room.channel, 16)
        .await
        .expect("offline creation receipt")
        .into_iter()
        .find(|env| env.headers.get("forge.work.card_id") == Some(&offline_card.to_string()))
        .expect("offline CardCreated")
        .event_id;
    let reverse_id = reader
        .say("also persisted on the disconnected receiver")
        .await
        .expect("reverse offline publication");
    assert!(reader
        .work_board()
        .await
        .expect("offline board")
        .card(offline_card)
        .is_none());
    assert_eq!(
        copies_in(
            &publisher.page_recent(16).await.expect("source tail"),
            reverse_id
        ),
        0
    );

    let (stop, hop) = start_hop();
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    *history_probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: room.channel,
        before: None,
        captured,
        released,
    });
    clear_route_health([&source_gateway, &receiving.gateway]);
    receiving
        .gateway
        .connect_lan(proxy_addr, source_gateway.peer_id())
        .await
        .expect("same peer reconnects immediately");
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("reconnect recovery captures its first page")
        .expect("captured page signal");
    // Finish the reverse-direction assertion before interrupting the held
    // forward page. Otherwise this second cut can discard an unrelated reply
    // whose existing request deadline (30s) exceeds this fixture's wait budget.
    assert_eq!(wait_for_copies(&publisher, reverse_id).await, 1);
    // Disconnect again while that recovery pass is active. Its captured tail
    // predates this later event, so only a retained follow-up pass can find it.
    close_hop(
        stop,
        hop,
        [
            (receiving.gateway.peer_id(), &mut source_disconnects),
            (source_gateway.peer_id(), &mut receiver_disconnects),
        ],
    )
    .await;
    let later = Envelope::new(
        room.channel,
        (publisher.peer_id(), airc_core::ClientId::new()),
        Kind::Message,
        DeliveryClass::Durable,
        bytes::Bytes::from(Body::text("persisted after the active page snapshot").to_payload()),
    );
    let later_id = later.event_id;
    // Exclude the live tap deterministically: a delayed tap drain must not
    // carry this control event and hide a lost pending recovery notification.
    source
        .daemon
        .router()
        .publish_if_new_from(later, Some(receiving.gateway.peer_id()))
        .await
        .expect("newer history without live forwarding to the receiver");
    let (stop, hop) = start_hop();
    source_gateway
        .replace_transport_health([])
        .expect("clear accepted route health");
    receiving
        .gateway
        .connect_lan(proxy_addr, source_gateway.peer_id())
        .await
        .expect("reconnect while previous pass is active");
    tokio::time::timeout(Duration::from_secs(10), async {
        while !source_gateway
            .transport_health()
            .expect("accepted route health")
            .iter()
            .any(|sample| {
                sample.kind == airc_lib::TransportKind::LanTcp && sample.candidate().healthy
            })
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("accepted sender installed before releasing its old response");
    release
        .send(())
        .expect("release captured page after reconnect");
    // Neither side publishes after reconnection. Both the accepted and dialed
    // session notification must recover what was persisted while disconnected.
    assert_eq!(wait_for_copies(&reader, offline_created).await, 1);
    assert_eq!(wait_for_copies(&reader, later_id).await, 1);
    assert_eq!(wait_for_copies(&publisher, reverse_id).await, 1);
    let mut fresh: std::collections::HashSet<_> = [offline_created, reverse_id, later_id]
        .into_iter()
        .collect();
    let mut newest_consumed = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fresh.is_empty() {
            let event = changes
                .next()
                .await
                .expect("consumer stream survives repeated reconnects")
                .expect("consumer stream did not lag");
            *emitted.entry(event.event_id).or_default() += 1;
            fresh.remove(&event.event_id);
            newest_consumed = Some(event);
        }
    })
    .await
    .expect("new offline events reach the actual consumer, not only storage");
    // later_id requires the pending pass, so this stream has also crossed
    // the earlier pass's replay of all 650 already-consumed history events.
    for event_id in expected
        .iter()
        .chain([offline_created, reverse_id, later_id].iter())
    {
        assert_eq!(
            emitted.get(event_id),
            Some(&1),
            "one live emission per event through repeated history replay: {event_id}"
        );
    }
    let newest_consumed = newest_consumed.expect("new history delivered");
    reader
        .save_runtime_cursor_for_event(consumer, &newest_consumed)
        .await
        .expect("advance only after consumption");
    assert_eq!(
        reopened_reader.load_runtime_cursor(consumer).await.unwrap(),
        Some(newest_consumed.cursor())
    );
    assert_eq!(
        reopened_reader
            .load_runtime_cursor(other_consumer)
            .await
            .unwrap(),
        Some(first_consumed.cursor()),
        "recovery does not advance a different reader's bookmark"
    );
    assert_eq!(
        history_probe.max_active.load(Ordering::SeqCst),
        1,
        "connection notifications coalesce, never overlap recovery reads"
    );
    assert!(reader
        .work_board()
        .await
        .expect("recovered offline board")
        .card(offline_card)
        .is_some());
    expected.extend([offline_created, reverse_id, later_id]);
    let recovered = receiving
        .machine
        .daemon
        .router()
        .durable_tail(room.channel, 1_000)
        .await
        .expect("final durable history");
    for event_id in expected {
        assert_eq!(
            recovered
                .iter()
                .filter(|env| env.event_id == event_id)
                .count(),
            1,
            "overlapping initial/reconnect pages retain one durable copy"
        );
    }
    assert_eq!(
        copies_in(
            &quiet_reader
                .page_recent(16)
                .await
                .expect("quiet final history"),
            quiet_id
        ),
        1,
        "overlapping reconnect passes retain the quiet marker exactly once"
    );
    stop.send(()).expect("close final fixture hop");
    hop.await.expect("final hop stopped");
}

/// Inject failure or hold a captured page only at the owner read boundary;
/// TLS, dispatch, correlation,
/// and reply room selection remain the actual production path.
struct ControlledHistory {
    inner: Arc<RouterInboundBridge>,
    fail_reads: bool,
    probe: Option<Arc<HistoryReadProbe>>,
}

struct HeldHistoryPage {
    channel: airc_core::RoomId,
    before: Option<airc_bus::Cursor>,
    captured: tokio::sync::oneshot::Sender<()>,
    released: tokio::sync::oneshot::Receiver<()>,
}

#[derive(Default)]
struct HistoryReadProbe {
    hold: std::sync::Mutex<Option<HeldHistoryPage>>,
    reads: std::sync::Mutex<Vec<(airc_core::RoomId, Option<airc_bus::Cursor>)>>,
    /// Rooms this owner reports itself no longer bound to.
    unbound: std::sync::Mutex<Vec<airc_core::RoomId>>,
    /// Events this owner's history holds as two days old: the daemon stamps
    /// with the wall clock, so history older than a first-contact floor is
    /// made here, where the owner's history is read.
    aged: std::sync::Mutex<std::collections::HashSet<EventId>>,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

#[async_trait]
impl InboundFrameSink for ControlledHistory {
    async fn deliver(&self, frame: &Frame) -> InboundDeliveryVerdict {
        self.inner.deliver(frame).await
    }

    async fn backfill_channels(&self) -> Result<Vec<airc_core::RoomId>, String> {
        let mut channels = self.inner.backfill_channels().await?;
        if let Some(probe) = &self.probe {
            let unbound = probe.unbound.lock().expect("unbound rooms");
            channels.retain(|channel| !unbound.contains(channel));
        }
        Ok(channels)
    }

    fn history_store(&self) -> Option<Arc<dyn EventStore>> {
        self.inner.history_store()
    }

    async fn backfill_page(
        &self,
        channel: airc_core::RoomId,
        before: Option<airc_bus::Cursor>,
        limit: usize,
    ) -> Result<Vec<Arc<airc_bus::Envelope>>, String> {
        if self.fail_reads {
            return Err("injected owner history read failure".to_string());
        }
        if let Some(probe) = &self.probe {
            let active = probe.active.fetch_add(1, Ordering::SeqCst) + 1;
            probe.max_active.fetch_max(active, Ordering::SeqCst);
            probe
                .reads
                .lock()
                .expect("history read trace")
                .push((channel, before));
        }
        let page = self.inner.backfill_page(channel, before, limit).await;
        if let Some(probe) = &self.probe {
            let hold = {
                let mut held = probe.hold.lock().expect("history gate");
                if held
                    .as_ref()
                    .is_some_and(|held| held.channel == channel && held.before == before)
                {
                    held.take()
                } else {
                    None
                }
            };
            if let Some(hold) = hold {
                let _ = hold.captured.send(());
                let _ = hold.released.await;
            }
            probe.active.fetch_sub(1, Ordering::SeqCst);
            let aged = probe.aged.lock().expect("aged history").clone();
            if !aged.is_empty() {
                return page.map(|page| {
                    page.into_iter()
                        .map(|env| {
                            if !aged.contains(&env.event_id) {
                                return env;
                            }
                            let mut old = (*env).clone();
                            old.occurred_at_ms -= 2 * airc_lib::backfill::BACKFILL_LOOKBACK_MS;
                            Arc::new(old)
                        })
                        .collect()
                });
            }
        }
        page
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn owner_backfill_read_failure_and_legacy_request_are_explicit_errors() {
    use airc_lib::backfill::{BackfillResponse, HEADER_AIRC_BACKFILL};

    let source = Machine::boot().await;
    source.pin_identity("fixture:backfill-error").await;
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: true,
            probe: None,
        })
    };
    let gateway = boot_gateway(&source, Some(&wrap)).await;
    let room = gateway.join("backfill-control").await.expect("source room");
    gateway
        .join("different-source-default")
        .await
        .expect("source default");
    let receiving = Machine::boot().await;
    receiving.pin_identity("fixture:backfill-error").await;
    let requester = boot_gateway(&receiving, None).await;
    requester
        .join("backfill-control")
        .await
        .expect("request room");
    link(&requester, &gateway).await;
    let error = requester
        .request_backfill(
            gateway.peer_id(),
            room.channel,
            Some(0),
            None,
            Duration::from_secs(5),
        )
        .await
        .expect_err("unavailable history cannot be empty success")
        .to_string();
    assert!(
        error.contains("injected owner history read failure"),
        "{error}"
    );

    let mut headers = airc_core::Headers::new();
    headers.insert(HEADER_AIRC_BACKFILL.into(), "request".into());
    let pending = requester
        .request(
            airc_core::MentionTarget::Peer(gateway.peer_id()),
            headers,
            Body::Json(serde_json::json!({
                "channel": room.channel, "since": null, "limit": 200, "since_ms": 0
            })),
            Duration::from_secs(5),
        )
        .await
        .expect("legacy request send");
    let reply = requester
        .await_reply(pending)
        .await
        .expect("legacy explicit reply");
    let Body::Json(value) = reply.body() else {
        panic!("JSON failure reply required");
    };
    assert!(value["error"]
        .as_str()
        .is_some_and(|error| error.contains("legacy")));
    assert!(serde_json::from_value::<BackfillResponse>(value.clone()).is_err());

    // An unshared dispatch room still gets an explicit owner-read refusal;
    // malformed bodies and missing reply addressing retain ordinary loud ingress.
    let local_only = requester.join("requester-only").await.expect("local room");
    let error = requester
        .request_backfill(
            gateway.peer_id(),
            local_only.channel,
            Some(0),
            None,
            Duration::from_secs(5),
        )
        .await
        .expect_err("unshared room must answer, not time out")
        .to_string();
    assert!(
        error.contains("injected owner history read failure"),
        "{error}"
    );
    let diag = MemoryDiagnosticSink::default();
    gateway.set_diagnostic_sink(Arc::new(diag.clone()));
    let mut malformed_ids = Vec::new();
    for (body, addressed) in [
        (Body::text("not a request body"), true),
        (
            Body::Json(serde_json::json!({
                "channel": local_only.channel, "since": null, "limit": 200,
                "since_ms": 0, "cursor_paging": true
            })),
            false,
        ),
    ] {
        let mut headers = airc_core::Headers::new();
        headers.insert(HEADER_AIRC_BACKFILL.into(), "request".into());
        if addressed {
            headers.insert(
                airc_protocol::HEADER_AIRC_REPLY_TO.into(),
                requester.peer_id().to_string(),
            );
            headers.insert(
                airc_protocol::HEADER_AIRC_CORRELATION_ID.into(),
                uuid::Uuid::new_v4().to_string(),
            );
        }
        malformed_ids.push(
            requester
                .send(body, headers)
                .await
                .expect("malformed control send"),
        );
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let events = diag.events();
            if malformed_ids.iter().all(|id| {
                events.iter().any(|event| {
                    event.code == DiagnosticCode::FrameUndeliverable
                        && event.fields.get("event_id") == Some(&id.to_string())
                })
            }) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("malformed backfill labels never silence unknown-channel diagnostics");
}

/// Observe actual wire arrivals, including frames the owner deduplicates.
/// A receipt follows owner delivery, so its forwarding offer has been queued.
struct ObservedInbound {
    inner: Arc<RouterInboundBridge>,
    received: tokio::sync::mpsc::UnboundedSender<EventId>,
}

#[async_trait]
impl InboundFrameSink for ObservedInbound {
    async fn deliver(&self, frame: &Frame) -> InboundDeliveryVerdict {
        let verdict = self.inner.deliver(frame).await;
        let _ = self.received.send(frame.envelope.event_id);
        verdict
    }

    async fn backfill_channels(&self) -> Result<Vec<airc_core::RoomId>, String> {
        self.inner.backfill_channels().await
    }

    fn history_store(&self) -> Option<Arc<dyn EventStore>> {
        self.inner.history_store()
    }

    async fn backfill_page(
        &self,
        channel: airc_core::RoomId,
        before: Option<airc_bus::Cursor>,
        limit: usize,
    ) -> Result<Vec<Arc<airc_bus::Envelope>>, String> {
        self.inner.backfill_page(channel, before, limit).await
    }
}

async fn observe_inbound(machine: &LinkedMachine) -> tokio::sync::mpsc::UnboundedReceiver<EventId> {
    let (received, rx) = tokio::sync::mpsc::unbounded_channel();
    machine
        .gateway
        .set_inbound_frame_sink(Arc::new(ObservedInbound {
            inner: Arc::new(RouterInboundBridge::new(
                machine.machine.daemon.router(),
                coordinator_store(&machine.machine).await,
            )),
            received,
        }));
    rx
}

/// Loop prevention: a frame B received FROM A must never return on the wire.
/// Observe the exact event before A's dedup can conceal an echo. A later B→A
/// publication drains the same ordered worker; no sleep or unrelated profile
/// traffic can decide the result.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn frame_received_from_a_peer_is_not_forwarded_back_to_it() {
    let a = boot_linked(RoutedForwarderConfig::default()).await;
    let b = boot_linked(RoutedForwarderConfig::default()).await;
    let mut received_a = observe_inbound(&a).await;
    let mut received_b = observe_inbound(&b).await;
    link(&a.gateway, &b.gateway).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b.machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");

    let event_id = op_a.say("must not boomerang").await.expect("op-a says");
    tokio::time::timeout(Duration::from_secs(10), async {
        while received_b
            .recv()
            .await
            .expect("B's wire observer stays open")
            != event_id
        {}
    })
    .await
    .expect("B completed owner delivery and offered the target for forwarding");
    assert_eq!(wait_for_copies(&op_b, event_id).await, 1);

    // B's forwarding tap and per-peer worker are FIFO. If the origin guard
    // were removed, the target's echo must precede this local publication.
    let barrier = op_b
        .say("origin check barrier")
        .await
        .expect("B publishes barrier");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let received = received_a
                .recv()
                .await
                .expect("A's wire observer stays open");
            assert_ne!(
                received, event_id,
                "B echoed A's exact event before owner dedup"
            );
            if received == barrier {
                break;
            }
        }
    })
    .await
    .expect("B's ordered forward worker reached the barrier");

    // Belt: A's transcript still holds exactly one copy.
    let recent_a = op_a.page_recent(64).await.expect("page op-a");
    assert_eq!(copies_in(&recent_a, event_id), 1);
}

/// Transitive mesh forwarding across a line topology A—B—C: A's
/// message reaches C (B re-forwards on first acceptance), exactly
/// once, and the flood terminates (duplicates are dead-ends, origin
/// links are excluded) — no echo storm back through A.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn transitive_forward_reaches_third_machine_exactly_once() {
    let a = boot_linked(RoutedForwarderConfig::default()).await;
    let b = boot_linked(RoutedForwarderConfig::default()).await;
    let c = boot_linked(RoutedForwarderConfig::default()).await;
    // A dials B; B dials C. A and C share no connection.
    link(&a.gateway, &b.gateway).await;
    link(&b.gateway, &c.gateway).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b.machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");
    let op_c = c.machine.attach("op-c").await;
    op_c.join(ROOM).await.expect("op-c joins");

    let event_id = op_a
        .say("one hop, two hops — exactly once everywhere")
        .await
        .expect("op-a says");

    assert_eq!(
        wait_for_copies(&op_b, event_id).await,
        1,
        "one hop: B's scope sees the message exactly once"
    );
    assert_eq!(
        wait_for_copies(&op_c, event_id).await,
        1,
        "two hops: C's scope sees the message exactly once (B re-forwarded \
         its first acceptance toward C, origin A excluded)"
    );

    // Termination: let any echo settle, then re-assert exactly-once
    // everywhere (C's only non-origin peer set is empty; a hypothetical
    // echo through the mesh dead-ends as Duplicate at every node).
    tokio::time::sleep(Duration::from_millis(500)).await;
    for (name, op) in [("A", &op_a), ("B", &op_b), ("C", &op_c)] {
        let recent = op.page_recent(64).await.expect("page_recent");
        assert_eq!(
            copies_in(&recent, event_id),
            1,
            "machine {name} must hold exactly one transcript copy after the flood settles"
        );
    }
}

/// The ring-marked-but-unpersisted retry edge (card body): the remote
/// ACCEPTS the frame into its router but its verdict reports failure
/// (the ack-uncertainty window — persisted-but-unconfirmed). The
/// forwarder must retry with the SAME event identity so the remote's
/// `publish_if_new` dedups the retry into a truthful `delivered`
/// (duplicate IS delivered) — exactly one visible copy. A forwarder
/// that mints fresh identity per retry double-delivers here.
struct PersistedButReportedFailed {
    inner: Arc<RouterInboundBridge>,
    marker: &'static str,
    injected: AtomicBool,
}

#[async_trait]
impl InboundFrameSink for PersistedButReportedFailed {
    async fn deliver(&self, frame: &Frame) -> InboundDeliveryVerdict {
        let verdict = self.inner.deliver(frame).await;
        let is_marked = frame
            .envelope
            .body
            .as_ref()
            .and_then(Body::as_text)
            .is_some_and(|text| text == self.marker);
        if is_marked && !self.injected.swap(true, Ordering::SeqCst) {
            // The frame IS in the router (verdict above ran) — but the
            // sender is told it failed, exactly the crash-window shape
            // where the persist landed and the confirmation did not.
            return InboundDeliveryVerdict::Failed(
                "injected: persisted but unconfirmed (ack-uncertainty window)".to_string(),
            );
        }
        verdict
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_persist_failure_then_retry_is_exactly_once_visible() {
    const MARKER: &str = "retry me without changing my identity";

    let a = boot_linked(RoutedForwarderConfig {
        ack_timeout: Duration::from_secs(5),
        max_attempts: 3,
        retry_backoff: Duration::from_millis(100),
        ..RoutedForwarderConfig::default()
    })
    .await;

    // Machine B with the flaky verdict wrapped around the REAL bridge.
    let b_machine = Machine::boot().await;
    let wrap = |bridge: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(PersistedButReportedFailed {
            inner: bridge,
            marker: MARKER,
            injected: AtomicBool::new(false),
        })
    };
    let b_gateway = boot_gateway(&b_machine, Some(&wrap)).await;
    let b_forwarder = RoutedForwarder::install(&b_machine.daemon.router(), Default::default());
    b_forwarder.add_link(b_gateway.clone()).await;

    link(&a.gateway, &b_gateway).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b_machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");

    let event_id = op_a.say(MARKER).await.expect("op-a says");

    // The retry (same event_id) must conclude delivered…
    assert_eq!(
        wait_for_confirmed(&a.forwarder, 1).await,
        1,
        "the retry of the same event identity must be ack-confirmed delivered \
         (the remote deduped it — duplicate IS delivered)"
    );

    // …and B's scope must see exactly ONE copy, despite two wire
    // arrivals of the event.
    assert_eq!(wait_for_copies(&op_b, event_id).await, 1);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let recent_b = op_b.page_recent(64).await.expect("page op-b");
    assert_eq!(
        copies_in(&recent_b, event_id),
        1,
        "retries must dedup by stable event identity — exactly once visible"
    );
}

/// A "hollow" peer: TLS-pinned listener that accepts the connection but
/// has NO ingest behind it — persists nothing, acks nothing. The
/// in-process stand-in for a half-open session (frames flush into the
/// kernel buffer, nothing ever answers). Returns the adapter alongside
/// the id — dropping it closes the listener, which would surface as an
/// OBSERVED disconnect instead of the silent no-ack this simulates.
async fn connect_hollow_peer(a: &LinkedMachine) -> (airc_core::PeerId, LanTcpAdapter) {
    let hollow_id = airc_core::PeerId::from_u128(0x710c_1998_f6cb);
    let hollow_kp = PeerKeypair::generate();
    let hollow_pubkey = hollow_kp.public_bytes();
    let gateway_spec: PeerSpec = a.gateway.peer_spec().parse().expect("gateway spec");
    let registry = PeerKeyRegistry::new();
    registry
        .enrol(hollow_id, 0, hollow_pubkey)
        .expect("enrol hollow self");
    registry
        .enrol(gateway_spec.peer_id, 0, gateway_spec.pubkey)
        .expect("enrol gateway");
    let hollow =
        LanTcpAdapter::new(hollow_id, hollow_kp, Arc::new(registry)).expect("hollow adapter");
    a.gateway
        .add_peer(PeerSpec {
            peer_id: hollow_id,
            pubkey: hollow_pubkey,
        })
        .await
        .expect("gateway trusts hollow");
    let hollow_addr = hollow
        .listen(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("hollow listens");
    a.gateway
        .connect_lan(hollow_addr, hollow_id)
        .await
        .expect("gateway dials hollow");
    (hollow_id, hollow)
}

/// Backpressure + failure loudness: a connected peer that NEVER acks
/// (hollow listener — accepts TLS, persists nothing, answers nothing).
/// With a 1-deep per-peer queue and a worker pinned on the ack wait,
/// a burst must overflow the queue (typed `RoutedForwardQueueSaturated`)
/// and every unconfirmed forward must end in a typed
/// `RoutedForwardFailed`. Nothing is silent, and local delivery is
/// untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn saturated_forward_queue_and_unconfirmed_forwards_are_loud() {
    let a = boot_linked(RoutedForwarderConfig {
        peer_queue_capacity: 1,
        ack_timeout: Duration::from_millis(800),
        max_attempts: 1,
        retry_backoff: Duration::from_millis(50),
        ..RoutedForwarderConfig::default()
    })
    .await;
    let diag = MemoryDiagnosticSink::default();
    a.forwarder.set_diagnostic_sink(Arc::new(diag.clone()));

    // Hollow peer: TLS-pinned listener with NO ingest behind it.
    let (_hollow_id, _hollow) = connect_hollow_peer(&a).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");

    // Burst: worker pins on item 1's ack wait, item 2 queues, the rest
    // overflow the 1-deep peer queue.
    for n in 0..5 {
        op_a.say(&format!("burst {n}"))
            .await
            .expect("local send must keep working while the route is dead");
    }

    // Saturation diagnostic is synchronous with the burst.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let events = diag.events();
        let saturated = events
            .iter()
            .any(|e| e.code == DiagnosticCode::RoutedForwardQueueSaturated);
        let failed = events
            .iter()
            .any(|e| e.code == DiagnosticCode::RoutedForwardFailed);
        if saturated && failed {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected RoutedForwardQueueSaturated + RoutedForwardFailed diagnostics; got {:?}",
            events
                .iter()
                .map(|e| (e.code, e.message.clone()))
                .collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Local transcript is intact: all 5 messages visible locally.
    let recent = op_a.page_recent(16).await.expect("page op-a");
    let burst_count = recent
        .iter()
        .filter(|e| {
            e.body
                .as_ref()
                .and_then(Body::as_text)
                .is_some_and(|t| t.starts_with("burst "))
        })
        .count();
    assert_eq!(
        burst_count, 5,
        "loud-drop is about the WIRE leg only — local delivery never degrades"
    );

    // And nothing was ever confirmed: the ack vocabulary stayed truthful.
    assert_eq!(a.forwarder.confirmed_count(), 0);
}

/// what this catches (#1306): the delivery ledger's healthy leg — a
/// real ack-confirmed forward must land in per-peer accounting with a
/// MEASURED round trip and no suspect verdict. This is the signal that
/// retires `state=healthy (not measured)` route health.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn delivery_ledger_records_measured_acks_for_a_live_peer() {
    let a = boot_linked(RoutedForwarderConfig::default()).await;
    let b = boot_linked(RoutedForwarderConfig::default()).await;
    link(&a.gateway, &b.gateway).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b.machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");

    let id = op_a.say("ledger proof").await.expect("op-a says");
    assert_eq!(wait_for_copies(&op_b, id).await, 1);
    assert!(wait_for_confirmed(&a.forwarder, 1).await >= 1);

    let ledger = a.forwarder.delivery_ledger();
    let stats = ledger
        .stats(b.gateway.peer_id())
        .expect("delivery stats recorded for the confirmed peer");
    assert!(stats.attempts >= 1, "the flushed frame was an attempt");
    assert!(stats.acked >= 1, "the delivered ack was recorded");
    assert!(
        stats.rtt_ema_ms.is_some(),
        "the send→ack round trip was MEASURED"
    );
    assert!(!stats.suspect(), "an acking peer is never suspect");
    let aggregate = ledger.aggregate().expect("aggregate after traffic");
    assert!(
        aggregate.success_ppm > 0 && !aggregate.all_suspect,
        "aggregate must reflect the confirmed delivery"
    );
}

/// what this catches (#1306): the half-open signature — a connected
/// peer whose flushed frames go unacked must earn the SUSPECT verdict
/// in the ledger. Route refresh reads exactly this to drop + re-dial
/// the session instead of trusting the connection map forever.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hollow_peer_earns_suspect_after_unacked_attempts() {
    let a = boot_linked(RoutedForwarderConfig {
        ack_timeout: Duration::from_millis(400),
        max_attempts: 2,
        retry_backoff: Duration::from_millis(50),
        ..RoutedForwarderConfig::default()
    })
    .await;
    let (hollow_id, _hollow) = connect_hollow_peer(&a).await;

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    op_a.say("into the void")
        .await
        .expect("local send keeps working while the peer is half-open");

    // 2 attempts × 400ms unacked waits → suspect. Poll: the forward
    // worker runs asynchronously to the send.
    let ledger = a.forwarder.delivery_ledger();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !ledger.is_suspect(hollow_id) {
        assert!(
            tokio::time::Instant::now() < deadline,
            "hollow peer must be marked suspect after unacked attempts; stats: {:?}",
            ledger.stats(hollow_id)
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let stats = ledger.stats(hollow_id).expect("stats for hollow peer");
    assert!(stats.attempts >= 2 && stats.acked == 0);
}

/// #1247 slice 3 — a room send traverses a RELAY, not LAN. This is the
/// cross-subnet path (#1243): A and B that cannot dial each other directly
/// both reach one relay, and a send on A appears in B's transcript via the
/// relay's fan-out. Loop termination is the SAME `publish_if_new` dedup the
/// LAN flood uses — exactly once at B, no echo doubling at the source even
/// though B re-floods the frame back through the relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn routed_room_send_traverses_relay() {
    let a = boot_linked(RoutedForwarderConfig::default()).await;
    let b = boot_linked(RoutedForwarderConfig::default()).await;

    // A and B never LAN-link (the cross-subnet case); their only shared
    // reachability is the relay. They still trust each other so B can
    // verify A's end-to-end-signed frame — the relay never re-signs.
    common::trust(&a.gateway, &b.gateway).await;

    // In-process relay that allowlists both gateways; each gateway pins the
    // relay's identity, then connects to it.
    let relay_peer = PeerId::from_u128(0x5e1a3);
    let relay_keypair = PeerKeypair::generate();
    let a_spec: PeerSpec = a.gateway.peer_spec().parse().expect("a gateway spec");
    let b_spec: PeerSpec = b.gateway.peer_spec().parse().expect("b gateway spec");
    let server_registry = Arc::new(PeerKeyRegistry::new());
    server_registry
        .enrol(a_spec.peer_id, 1, a_spec.pubkey)
        .expect("relay enrols gateway A");
    server_registry
        .enrol(b_spec.peer_id, 1, b_spec.pubkey)
        .expect("relay enrols gateway B");
    let server = RelayServer::start(RelayServerConfig {
        peer_id: relay_peer,
        keypair: relay_keypair.clone(),
        registry: server_registry,
        bind: "127.0.0.1:0".parse().unwrap(),
    })
    .await
    .expect("relay starts");
    let relay_addr = server.local_addr();

    for gw in [&a.gateway, &b.gateway] {
        gw.add_peer(PeerSpec {
            peer_id: relay_peer,
            pubkey: relay_keypair.public_bytes(),
        })
        .await
        .expect("gateway trusts relay");
        gw.connect_relay(relay_addr, relay_peer)
            .await
            .expect("gateway connects relay");
    }

    // Both gateways must be REGISTERED at the relay before A sends, or the
    // relay has no one to fan B's copy to (the round_trip registration
    // race). Poll the server's connected set.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let connected = server.connected_peers().await;
        if connected.contains(&a_spec.peer_id) && connected.contains(&b_spec.peer_id) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "relay never registered both gateways: {connected:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let op_a = a.machine.attach("op-a").await;
    op_a.join(ROOM).await.expect("op-a joins");
    let op_b = b.machine.attach("op-b").await;
    op_b.join(ROOM).await.expect("op-b joins");

    let id = op_a
        .say("room message A→B over the relay")
        .await
        .expect("op-a says");
    assert_eq!(
        wait_for_copies(&op_b, id).await,
        1,
        "A's room send must reach B exactly once via the relay"
    );
    // No echo doubling at the source despite B re-flooding back through the
    // relay — the publish_if_new dedup terminates it.
    let recent_a = op_a.page_recent(64).await.expect("page op-a");
    assert_eq!(
        copies_in(&recent_a, id),
        1,
        "exactly one copy at the source — the relay round-trip must not echo"
    );

    server.shutdown();
}

// what this catches: a peer whose transport is up but whose addressed session
// never forms costing a deadline per room, and its waiting owner pinning the
// forwarder (Codex's review of #1759). One bounded handshake, then the owner
// says it is suspended and never that it settled; dropping the last forwarder
// handle while it waits, route still up, releases everything the forwarder owned.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn connected_peer_without_a_handshake_suspends_its_owner_until_the_forwarder_drops() {
    let a = boot_linked(RoutedForwarderConfig {
        backfill_reply_within: Duration::from_millis(300),
        ..RoutedForwarderConfig::default()
    })
    .await;
    let diag = MemoryDiagnosticSink::default();
    let sink = Arc::new(diag.clone());
    let owned_by_forwarder = Arc::downgrade(&sink);
    a.forwarder.set_diagnostic_sink(sink);

    let (hollow_id, _hollow) = connect_hollow_peer(&a).await;
    let peer = hollow_id.to_string();
    let said = |code: DiagnosticCode| {
        diag.events()
            .iter()
            .any(|event| event.code == code && event.fields.get("peer") == Some(&peer))
    };
    tokio::time::timeout(Duration::from_secs(10), async {
        while !said(DiagnosticCode::RoutedBackfillSuspended) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the owner suspends after its one handshake");
    assert!(
        !said(DiagnosticCode::RoutedBackfillSettled),
        "a suspended owner has not settled"
    );

    let LinkedMachine {
        machine: _machine,
        gateway: _gateway,
        forwarder,
    } = a;
    drop(forwarder);
    tokio::time::timeout(Duration::from_secs(10), async {
        while owned_by_forwarder.upgrade().is_some() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the forwarder is released while its owner waits suspended");
}

// what this catches: a peer whose route and addressed session stay installed
// while it stops answering costing one reply deadline per room, or being asked
// again at once because the flags that failed still read ready (Codex's review
// of #1759 at 838f9625). The silent peer is asked one page, its owner suspends,
// and nothing more is read from it; a healthy peer's history arrives meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_costs_one_reply_deadline_and_a_healthy_peer_still_recovers() {
    let reply_within = Duration::from_secs(2);
    let silent = Machine::boot().await;
    silent.pin_identity("fixture:silent-peer").await;
    let history_probe = Arc::new(HistoryReadProbe::default());
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&history_probe)),
        })
    };
    let silent_gateway = boot_gateway(&silent, Some(&wrap)).await;
    silent_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let silent_publisher = silent.attach("publisher").await;
    let room = silent_publisher.join(ROOM).await.expect("project room");
    let silent_id = silent_publisher
        .say("history the silent peer serves only once it is heard from again")
        .await
        .expect("silent history");
    // No forwarder on the silent machine: it answers requests and starts no
    // pass of its own, so nothing sealed arrives from it until the test sends it.

    let healthy = Machine::boot().await;
    healthy.pin_identity("fixture:silent-peer").await;
    let healthy_gateway = boot_gateway(&healthy, None).await;
    healthy_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let healthy_publisher = healthy.attach("publisher").await;
    healthy_publisher.join(ROOM).await.expect("project room");
    let healthy_id = healthy_publisher
        .say("history a healthy peer serves while another is silent")
        .await
        .expect("healthy history");
    let healthy_forwarder =
        RoutedForwarder::install(&healthy.daemon.router(), RoutedForwarderConfig::default());
    healthy_forwarder.add_link(healthy_gateway.clone()).await;

    let receiving = boot_linked(RoutedForwarderConfig {
        backfill_reply_within: reply_within,
        ..RoutedForwarderConfig::default()
    })
    .await;
    let diag = MemoryDiagnosticSink::default();
    receiving
        .forwarder
        .set_diagnostic_sink(Arc::new(diag.clone()));
    receiving.machine.pin_identity("fixture:silent-peer").await;
    receiving
        .gateway
        .join("backfill-control")
        .await
        .expect("control");
    let reader = receiving.machine.attach("project-reader").await;
    reader.join(ROOM).await.expect("reader joins the project");

    // The silent peer accepts the session and holds its answer to the project
    // room's first page for the whole test.
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *history_probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: room.channel,
        before: None,
        captured,
        released,
    });
    link(&receiving.gateway, &silent_gateway).await;
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("the silent peer is asked the project room's first page")
        .expect("captured page signal");
    let silent_peer = silent_gateway.peer_id().to_string();
    let said = |code: DiagnosticCode| {
        diag.events()
            .iter()
            .any(|event| event.code == code && event.fields.get("peer") == Some(&silent_peer))
    };
    tokio::time::timeout(Duration::from_secs(15), async {
        while !said(DiagnosticCode::RoutedBackfillSuspended) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("one unanswered page suspends the silent peer's owner");
    let project_reads = || {
        history_probe
            .reads
            .lock()
            .expect("history read trace")
            .iter()
            .filter(|(channel, _)| *channel == room.channel)
            .count()
    };
    assert_eq!(project_reads(), 1, "the silent peer was asked once");

    // A healthy peer connecting now recovers its history through its own owner.
    // Its session install is evidence of IT, not of the silent peer.
    link(&receiving.gateway, &healthy_gateway).await;
    assert_eq!(wait_for_copies(&reader, healthy_id).await, 1);

    // Two more reply deadlines pass: the route and session to the silent peer
    // still read ready, and that is not evidence. It is not asked again.
    tokio::time::sleep(reply_within * 2).await;
    assert_eq!(
        project_reads(),
        1,
        "no retry against the flags that already failed"
    );
    assert!(
        !said(DiagnosticCode::RoutedBackfillSettled),
        "a suspended owner has not settled"
    );

    // The same peer is heard from again on the unchanged transport: one sealed
    // frame from it, no reconnect. Its owner resumes and the history arrives.
    drop(release);
    let _unanswered = silent_gateway
        .request(
            airc_core::MentionTarget::Peer(receiving.gateway.peer_id()),
            Default::default(),
            Body::text("the silent peer speaks"),
            Duration::from_secs(5),
        )
        .await
        .expect("the silent peer sends one sealed frame");
    assert_eq!(wait_for_copies(&reader, silent_id).await, 1);
    assert_eq!(
        project_reads(),
        2,
        "asked again only after it was heard from"
    );
}

// what this catches: a repair request overwritten by the page in flight when it
// was asked, or losing that page's continuation; a repeated request queued
// twice; a request reported stored before it is; and a request for a room this
// owner is not bound to, or a peer never walked, changing anything (Codex's
// conditions for the repair verb, #1759).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reopen_asked_during_a_delayed_page_is_applied_by_the_pass_owner_and_stored() {
    use airc_lib::backfill::BackfillReopen;
    let responder = Machine::boot().await;
    responder.pin_identity("fixture:reopen").await;
    let history_probe = Arc::new(HistoryReadProbe::default());
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&history_probe)),
        })
    };
    let responder_gateway = boot_gateway(&responder, Some(&wrap)).await;
    responder_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let publisher = responder.attach("publisher").await;
    let room = publisher.join(ROOM).await.expect("project room");
    // Two and a half pages, the oldest 250 events two days old in the
    // responder's history: below the first-contact floor, and more than a page
    // deep, so a walk that pages on past its floor is seen in the read count.
    let seeded = seed_history(
        &responder,
        room.channel,
        publisher.peer_id(),
        2 * airc_lib::backfill::BACKFILL_PAGE + 100,
    )
    .await;
    let old = seeded[..250].to_vec();
    history_probe
        .aged
        .lock()
        .expect("aged history")
        .extend(old.iter().copied());
    let said = publisher
        .say("history walked once, then asked for again")
        .await
        .expect("history");

    let receiving = boot_linked(RoutedForwarderConfig::default()).await;
    let diag = MemoryDiagnosticSink::default();
    receiving
        .forwarder
        .set_diagnostic_sink(Arc::new(diag.clone()));
    receiving.machine.pin_identity("fixture:reopen").await;
    receiving
        .gateway
        .join("backfill-control")
        .await
        .expect("control");
    let reader = receiving.machine.attach("project-reader").await;
    reader.join(ROOM).await.expect("reader joins the project");
    let peer = responder_gateway.peer_id();
    let peer_field = peer.to_string();
    let settled = || {
        diag.events()
            .iter()
            .filter(|event| {
                event.code == DiagnosticCode::RoutedBackfillSettled
                    && event.fields.get("peer") == Some(&peer_field)
            })
            .count()
    };
    let settles_past = |count: usize| async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            while settled() <= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pass owner settles");
    };
    link(&receiving.gateway, &responder_gateway).await;
    assert_eq!(wait_for_copies(&reader, said).await, 1);
    settles_past(0).await;
    let first = receiving
        .gateway
        .backfill_coverage(peer, room.channel)
        .await
        .expect("coverage after the first walk");
    assert!(
        first.holes().len() == 1 && first.holes()[0].dormant,
        "the first walk leaves below its floor unknown: {first:?}"
    );
    // The 12-16 shape: history older than the floor is withheld, every event of
    // it, and the walk stopped where it met the floor: the newest-end page and
    // the one page that crossed, not the two more that lie below.
    assert_eq!(
        copies_of(&reader, &old).await,
        vec![0; old.len()],
        "nothing older than the floor is brought by a first contact"
    );
    assert_eq!(
        copies_of(&reader, &seeded[250..]).await,
        vec![1; seeded.len() - 250],
        "everything at or above the floor is, once"
    );
    let reads_of_room = || {
        history_probe
            .reads
            .lock()
            .expect("history read trace")
            .iter()
            .filter(|(channel, _)| *channel == room.channel)
            .count()
    };
    // One pass is the newest-end page and the page that crosses the floor; a
    // second pass adds one newest-end page. Walking on to the start of the
    // history would be four reads in a single pass.
    assert!(
        (2..4).contains(&reads_of_room()),
        "a first contact stops at its floor, read {} pages",
        reads_of_room()
    );

    // Refused before anything changes: a room this owner is not bound to, and a
    // peer whose history was never walked.
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, airc_core::RoomId::from_u128(77), None)
            .await
            .expect("standing"),
        BackfillReopen::UnknownRoom
    );
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(PeerId::from_u128(78), room.channel, None)
            .await
            .expect("standing"),
        BackfillReopen::NoCoverage
    );

    // The pass this request starts has its newest-end page held at the responder.
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *history_probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: room.channel,
        before: None,
        captured,
        released,
    });
    let settled_before = settled();
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, Some(1))
            .await
            .expect("first request"),
        BackfillReopen::Queued { link: true }
    );
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("the reopened pass asks the newest end")
        .expect("captured page signal");
    // The owner stored the first request before asking the peer anything, so
    // repeating it is answered from the record: one open stretch, nothing queued.
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, Some(1))
            .await
            .expect("repeated request"),
        BackfillReopen::Reopened { holes: 1 }
    );
    // A deeper request while that page is delayed is not stored yet.
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("deeper request during the delayed page"),
        BackfillReopen::Queued { link: true }
    );
    release.send(()).expect("release the delayed page");
    settles_past(settled_before).await;

    // The delayed page's commit did not overwrite the deeper request: the map
    // in the machine's own store asks with no floor and has nothing left open.
    let walked = receiving
        .gateway
        .backfill_coverage(peer, room.channel)
        .await
        .expect("coverage after the reopened walk");
    assert_eq!(walked.next_hole(), None, "walked to the bottom: {walked:?}");
    assert!(
        walked.holes().iter().all(|hole| hole.floor_ms.is_none()),
        "no stretch is still bounded by the old floor: {walked:?}"
    );
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("request after it is stored"),
        BackfillReopen::Reopened { holes: 0 }
    );
    // Read across the whole room: the repair's 250 events are this node's
    // newest rows, so `said` is no longer among the latest few.
    assert_eq!(
        copies_of(&reader, &[said]).await,
        vec![1],
        "nothing delivered twice"
    );
    // The repair brought exactly what the floor withheld: every event on both
    // sides of the position the first walk stopped at, each once.
    assert_eq!(
        copies_of(&reader, &seeded).await,
        vec![1; seeded.len()],
        "every event of the history is held exactly once"
    );
}

// what this catches: a queued reopen for a room this owner has since left being
// rebuilt from its stored row and walked or rewritten anyway (Codex's review of
// #1759 at 527d1606: the row is history, the current bindings are the
// authority), while the other room's reopen in the same batch still proceeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_queued_reopen_for_a_room_since_unbound_is_neither_fetched_nor_rewritten() {
    use airc_lib::backfill::BackfillReopen;
    const LEFT: &str = "routed-forward-left-room";
    let responder = Machine::boot().await;
    responder.pin_identity("fixture:reopen-unbound").await;
    let responder_probe = Arc::new(HistoryReadProbe::default());
    let responder_wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&responder_probe)),
        })
    };
    let responder_gateway = boot_gateway(&responder, Some(&responder_wrap)).await;
    responder_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let publisher = responder.attach("publisher").await;
    let kept = publisher.join(ROOM).await.expect("kept room");
    let left_publisher = responder.attach("left-publisher").await;
    let left = left_publisher.join(LEFT).await.expect("left room");
    // Each room's oldest events are two days old in the responder's history, so
    // a first walk leaves a stretch below its floor for a reopen to ask about.
    let kept_seeded = seed_more_than_a_page(&responder, kept.channel, publisher.peer_id()).await;
    let left_seeded =
        seed_more_than_a_page(&responder, left.channel, left_publisher.peer_id()).await;
    responder_probe
        .aged
        .lock()
        .expect("aged history")
        .extend(kept_seeded[..30].iter().chain(&left_seeded[..30]).copied());
    let kept_said = publisher.say("kept room history").await.expect("history");
    let left_said = left_publisher
        .say("left room history")
        .await
        .expect("history");

    let machine = Machine::boot().await;
    machine.pin_identity("fixture:reopen-unbound").await;
    let bindings = Arc::new(HistoryReadProbe::default());
    let receiving_wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&bindings)),
        })
    };
    let gateway = boot_gateway(&machine, Some(&receiving_wrap)).await;
    let forwarder =
        RoutedForwarder::install(&machine.daemon.router(), RoutedForwarderConfig::default());
    forwarder.add_link(gateway.clone()).await;
    let diag = MemoryDiagnosticSink::default();
    forwarder.set_diagnostic_sink(Arc::new(diag.clone()));
    gateway.join("backfill-control").await.expect("control");
    let reader = machine.attach("project-reader").await;
    reader.join(ROOM).await.expect("reader joins the kept room");
    let left_reader = machine.attach("left-reader").await;
    left_reader
        .join(LEFT)
        .await
        .expect("reader joins the left room");

    let peer = responder_gateway.peer_id();
    let peer_field = peer.to_string();
    let settled = || {
        diag.events()
            .iter()
            .filter(|event| {
                event.code == DiagnosticCode::RoutedBackfillSettled
                    && event.fields.get("peer") == Some(&peer_field)
            })
            .count()
    };
    let settles_past = |count: usize| async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            while settled() <= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pass owner settles");
    };
    link(&gateway, &responder_gateway).await;
    assert_eq!(wait_for_copies(&reader, kept_said).await, 1);
    assert_eq!(wait_for_copies(&left_reader, left_said).await, 1);
    settles_past(0).await;

    // A pass for the kept room is held at its newest-end page; the left room's
    // reopen is queued behind it, and then this owner leaves that room.
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *responder_probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: kept.channel,
        before: None,
        captured,
        released,
    });
    let settled_before = settled();
    assert_eq!(
        forwarder
            .reopen_backfill(peer, kept.channel, None)
            .await
            .expect("kept room request"),
        BackfillReopen::Queued { link: true }
    );
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("the kept room's page is asked")
        .expect("captured page signal");
    assert_eq!(
        forwarder
            .reopen_backfill(peer, left.channel, None)
            .await
            .expect("left room request"),
        BackfillReopen::Queued { link: true }
    );
    bindings
        .unbound
        .lock()
        .expect("unbound rooms")
        .push(left.channel);
    let left_row = || async {
        coordinator_store(&machine)
            .await
            .get_scoped_state(&format!("backfill:{peer}"), &left.channel.to_string())
            .await
            .expect("read the machine's store")
            .expect("the left room was walked once")
    };
    let left_reads = || {
        responder_probe
            .reads
            .lock()
            .expect("history read trace")
            .iter()
            .filter(|(channel, _)| *channel == left.channel)
            .count()
    };
    let (row_before, reads_before) = (left_row().await, left_reads());
    release.send(()).expect("release the kept room's page");
    settles_past(settled_before).await;

    let row_after = left_row().await;
    assert_eq!(
        (row_after.version, &row_after.value_json),
        (row_before.version, &row_before.value_json),
        "the left room's record is not rewritten"
    );
    assert_eq!(left_reads(), reads_before, "the left room is not fetched");
    assert_eq!(
        forwarder
            .reopen_backfill(peer, left.channel, None)
            .await
            .expect("left room standing"),
        BackfillReopen::UnknownRoom
    );
    let kept_walked = gateway
        .backfill_coverage(peer, kept.channel)
        .await
        .expect("kept room coverage");
    assert!(
        kept_walked.next_hole().is_none()
            && kept_walked
                .holes()
                .iter()
                .all(|hole| hole.floor_ms.is_none()),
        "the kept room's reopen proceeded: {kept_walked:?}"
    );
}

// what this catches: a first contact whose newest-end page ignored the floor
// (Codex's review of #1759 at ce451da8: a room shorter than a page was fetched
// whole, old events included, and recorded no stretch), and a later newest-end
// page bringing the withheld events back in as "new". Two rooms shorter than a
// page: one mixed (100 two-day-old events, then 30 recent), one entirely old.
// First contact holds exactly the 30; a later pass, with new events above the
// head, still holds none of the old ones; each repair then brings its room's
// old events exactly once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_first_contact_shorter_than_a_page_stops_at_its_floor_and_later_passes_stay_above_it() {
    use airc_lib::backfill::BackfillReopen;
    const OLD: &str = "routed-forward-old-room";
    let responder = Machine::boot().await;
    responder.pin_identity("fixture:short-first-contact").await;
    let probe = Arc::new(HistoryReadProbe::default());
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&probe)),
        })
    };
    let responder_gateway = boot_gateway(&responder, Some(&wrap)).await;
    responder_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let publisher = responder.attach("publisher").await;
    let mixed = publisher.join(ROOM).await.expect("mixed room");
    let old_publisher = responder.attach("old-publisher").await;
    let old = old_publisher.join(OLD).await.expect("old room");
    let mixed_old = seed_history(&responder, mixed.channel, publisher.peer_id(), 100).await;
    let mixed_recent = seed_history(&responder, mixed.channel, publisher.peer_id(), 30).await;
    let all_old = seed_history(&responder, old.channel, old_publisher.peer_id(), 50).await;
    probe
        .aged
        .lock()
        .expect("aged history")
        .extend(mixed_old.iter().chain(&all_old).copied());

    let receiving = boot_linked(RoutedForwarderConfig::default()).await;
    let diag = MemoryDiagnosticSink::default();
    receiving
        .forwarder
        .set_diagnostic_sink(Arc::new(diag.clone()));
    receiving
        .machine
        .pin_identity("fixture:short-first-contact")
        .await;
    receiving
        .gateway
        .join("backfill-control")
        .await
        .expect("control");
    let reader = receiving.machine.attach("mixed-reader").await;
    reader
        .join(ROOM)
        .await
        .expect("reader joins the mixed room");
    let old_reader = receiving.machine.attach("old-reader").await;
    old_reader
        .join(OLD)
        .await
        .expect("reader joins the old room");
    let peer = responder_gateway.peer_id();
    let peer_field = peer.to_string();
    let settled = || {
        diag.events()
            .iter()
            .filter(|event| {
                event.code == DiagnosticCode::RoutedBackfillSettled
                    && event.fields.get("peer") == Some(&peer_field)
            })
            .count()
    };
    let settles_past = |count: usize| async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            while settled() <= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pass owner settles");
    };
    link(&receiving.gateway, &responder_gateway).await;
    assert_eq!(wait_for_copies(&reader, mixed_recent[29]).await, 1);
    settles_past(0).await;

    // First contact: the 30 recent events and nothing else, in either room.
    assert_eq!(copies_of(&reader, &mixed_recent).await, vec![1; 30]);
    assert_eq!(copies_of(&reader, &mixed_old).await, vec![0; 100]);
    assert_eq!(copies_of(&old_reader, &all_old).await, vec![0; 50]);
    let mixed_map = receiving
        .gateway
        .backfill_coverage(peer, mixed.channel)
        .await
        .expect("mixed room coverage");
    assert!(
        mixed_map.holes().len() == 1
            && mixed_map.holes()[0].dormant
            && mixed_map.holes()[0].after.is_none(),
        "held down to the floor, unknown below: {mixed_map:?}"
    );
    let old_map = receiving
        .gateway
        .backfill_coverage(peer, old.channel)
        .await
        .expect("old room coverage");
    assert!(
        old_map.holes().len() == 1
            && old_map.holes()[0].dormant
            && old_map
                .head()
                .is_some_and(|head| head.is_before(&old_map.holes()[0].before)),
        "nothing of an all-old room is held: {old_map:?}"
    );

    // New events above the head, then another pass (started by the old room's
    // repair): the mixed room's withheld events stay withheld.
    let newer = seed_history(&responder, mixed.channel, publisher.peer_id(), 5).await;
    // More than a page of new events above the all-old room's stretch: its
    // repair must ask that stretch from its own top, never from the newest end
    // (Codex's review at 8db791a1: count the raw reads, not the deduped rows).
    let old_newer = seed_history(&responder, old.channel, old_publisher.peer_id(), 250).await;
    let old_reads = || {
        probe
            .reads
            .lock()
            .expect("history read trace")
            .iter()
            .filter(|(channel, _)| *channel == old.channel)
            .count()
    };
    let old_reads_before = old_reads();
    let settled_before = settled();
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, old.channel, None)
            .await
            .expect("old room repair"),
        BackfillReopen::Queued { link: true }
    );
    settles_past(settled_before).await;
    // The newest-end page, one page for the gap it opened, one for the old
    // stretch. Asked from the newest end the old stretch alone is two more.
    assert!(
        old_reads() - old_reads_before <= 3,
        "the old room's repair read {} pages",
        old_reads() - old_reads_before
    );
    assert_eq!(copies_of(&old_reader, &old_newer).await, vec![1; 250]);
    assert_eq!(wait_for_copies(&reader, newer[4]).await, 1);
    assert_eq!(copies_of(&reader, &newer).await, vec![1; 5]);
    assert_eq!(copies_of(&reader, &mixed_recent).await, vec![1; 30]);
    assert_eq!(
        copies_of(&reader, &mixed_old).await,
        vec![0; 100],
        "a later pass brings nothing from below the floor"
    );
    assert_eq!(
        copies_of(&old_reader, &all_old).await,
        vec![1; 50],
        "the repair brought the old room, once"
    );
    let mixed_after = receiving
        .gateway
        .backfill_coverage(peer, mixed.channel)
        .await
        .expect("mixed room coverage");
    assert_eq!(
        mixed_after.holes(),
        mixed_map.holes(),
        "the mixed room's stretch and its floor are untouched by another room's repair"
    );

    // The mixed room's own repair brings exactly what was withheld.
    let settled_before = settled();
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, mixed.channel, None)
            .await
            .expect("mixed room repair"),
        BackfillReopen::Queued { link: true }
    );
    settles_past(settled_before).await;
    assert_eq!(copies_of(&reader, &mixed_old).await, vec![1; 100]);
    assert_eq!(copies_of(&reader, &mixed_recent).await, vec![1; 30]);
    assert_eq!(copies_of(&reader, &newer).await, vec![1; 5]);
    let done = receiving
        .gateway
        .backfill_coverage(peer, mixed.channel)
        .await
        .expect("mixed room coverage");
    assert!(done.holes().is_empty(), "fully held: {done:?}");
}

// what this catches: a repair that outlives the history it was granted on
// (Codex's ruling on #1759). An unlimited repair is stored, and while its first
// page is held the responder's history generation is replaced. The repair must
// not fetch the new history without a floor (a silent success), must not leave
// the record saying nothing is owed (a false exhaustion), and the caller must
// be told, once, that it has to ask again; asking again repairs the new history.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_repair_is_voided_when_the_history_is_replaced_under_it_and_says_so() {
    use airc_lib::backfill::BackfillReopen;
    let responder = Machine::boot().await;
    responder.pin_identity("fixture:replaced-history").await;
    let probe = Arc::new(HistoryReadProbe::default());
    let wrap = |inner: Arc<RouterInboundBridge>| -> Arc<dyn InboundFrameSink> {
        Arc::new(ControlledHistory {
            inner,
            fail_reads: false,
            probe: Some(Arc::clone(&probe)),
        })
    };
    let responder_gateway = boot_gateway(&responder, Some(&wrap)).await;
    responder_gateway
        .join("backfill-control")
        .await
        .expect("control");
    let publisher = responder.attach("publisher").await;
    let room = publisher.join(ROOM).await.expect("project room");
    let old = seed_history(&responder, room.channel, publisher.peer_id(), 100).await;
    let recent = seed_history(&responder, room.channel, publisher.peer_id(), 30).await;
    probe
        .aged
        .lock()
        .expect("aged history")
        .extend(old.iter().copied());

    let receiving = boot_linked(RoutedForwarderConfig::default()).await;
    let diag = MemoryDiagnosticSink::default();
    receiving
        .forwarder
        .set_diagnostic_sink(Arc::new(diag.clone()));
    receiving
        .machine
        .pin_identity("fixture:replaced-history")
        .await;
    receiving
        .gateway
        .join("backfill-control")
        .await
        .expect("control");
    let reader = receiving.machine.attach("project-reader").await;
    reader.join(ROOM).await.expect("reader joins the project");
    let peer = responder_gateway.peer_id();
    let peer_field = peer.to_string();
    let settled = || {
        diag.events()
            .iter()
            .filter(|event| {
                event.code == DiagnosticCode::RoutedBackfillSettled
                    && event.fields.get("peer") == Some(&peer_field)
            })
            .count()
    };
    let settles_past = |count: usize| async move {
        tokio::time::timeout(Duration::from_secs(15), async {
            while settled() <= count {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the pass owner settles");
    };
    link(&receiving.gateway, &responder_gateway).await;
    assert_eq!(wait_for_copies(&reader, recent[29]).await, 1);
    settles_past(0).await;
    assert_eq!(copies_of(&reader, &old).await, vec![0; 100]);

    // An unlimited repair: stored by the owner, its first page held.
    let (captured, captured_page) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel::<()>();
    *probe.hold.lock().expect("history gate") = Some(HeldHistoryPage {
        channel: room.channel,
        before: None,
        captured,
        released,
    });
    let settled_before = settled();
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("unlimited repair"),
        BackfillReopen::Queued { link: true }
    );
    tokio::time::timeout(Duration::from_secs(10), captured_page)
        .await
        .expect("the repair's pass asks the newest end")
        .expect("captured page signal");
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("stored repair"),
        BackfillReopen::Reopened { holes: 1 }
    );

    // The responder's history is replaced while that page is held.
    let responder_store = coordinator_store(&responder).await;
    let generation = responder_store
        .get_scoped_state("backfill", "history-generation")
        .await
        .expect("read the generation")
        .expect("the responder minted a generation");
    responder_store
        .set_scoped_state(airc_store::StoredScopedState {
            value_json: format!("\"{}\"", uuid::Uuid::from_u128(0xFEED)),
            version: generation.version + 1,
            ..generation
        })
        .await
        .expect("replace the generation");
    release.send(()).expect("release the held page");
    settles_past(settled_before).await;

    // Nothing below the floor came with it, and the record still owes it.
    assert_eq!(
        copies_of(&reader, &old).await,
        vec![0; 100],
        "the unlimited repair of the old history fetched nothing of the new one"
    );
    assert_eq!(copies_of(&reader, &recent).await, vec![1; 30]);
    let restarted = receiving
        .gateway
        .backfill_coverage(peer, room.channel)
        .await
        .expect("coverage of the new history");
    assert!(
        restarted.repair_void()
            && restarted.holes().len() == 1
            && restarted.holes()[0].dormant
            && restarted.holes()[0].floor_ms.is_some(),
        "a first contact of the new history, under the floor, repair void: {restarted:?}"
    );

    // Told once, with nothing applied; asking again repairs the new history.
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("told"),
        BackfillReopen::HistoryReplaced
    );
    assert_eq!(
        copies_of(&reader, &old).await,
        vec![0; 100],
        "being told applies nothing"
    );
    let settled_before = settled();
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("asked again"),
        BackfillReopen::Queued { link: true }
    );
    settles_past(settled_before).await;
    assert_eq!(copies_of(&reader, &old).await, vec![1; 100]);
    assert_eq!(copies_of(&reader, &recent).await, vec![1; 30]);
    let repaired = receiving
        .gateway
        .backfill_coverage(peer, room.channel)
        .await
        .expect("coverage after the new repair");
    assert!(
        !repaired.repair_void() && repaired.holes().is_empty(),
        "the new history is fully held: {repaired:?}"
    );
    assert_eq!(
        receiving
            .forwarder
            .reopen_backfill(peer, room.channel, None)
            .await
            .expect("standing"),
        BackfillReopen::Reopened { holes: 0 }
    );
}
