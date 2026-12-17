use std::sync::Arc;
use std::time::Duration;

use airc_core::{headers::Headers, transcript::MentionTarget, Body, ClientId, EventId, PeerId};
use airc_protocol::{ChannelId, Envelope, Frame, FrameKind, Signature, Subscription};
use futures::StreamExt;
use tokio::sync::mpsc;
use webrtc::data_channel::DataChannel;
use webrtc::peer_connection::{
    PeerConnection, PeerConnectionEventHandler, RTCIceGatheringState, RTCPeerConnectionState,
};
use webrtc::runtime::{channel, Sender};

use crate::transport::Transport;
use crate::webrtc_datachannel::{peer_connection_builder, WebRtcDataChannelAdapter};

struct OffererHandler {
    gather_complete_tx: Sender<()>,
    connected_tx: Sender<()>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for OffererHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected_tx.try_send(());
        }
    }
}

struct AnswererHandler {
    gather_complete_tx: Sender<()>,
    connected_tx: Sender<()>,
    adapter_tx: mpsc::Sender<WebRtcDataChannelAdapter>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for AnswererHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if state == RTCPeerConnectionState::Connected {
            let _ = self.connected_tx.try_send(());
        }
    }

    async fn on_data_channel(&self, channel: Arc<dyn DataChannel>) {
        let adapter = WebRtcDataChannelAdapter::new(channel);
        let _ = self.adapter_tx.send(adapter).await;
    }
}

fn event_frame(lamport: u64, body: &str) -> Frame {
    Frame {
        kind: FrameKind::Event,
        envelope: Envelope {
            event_id: EventId::from_u128(lamport as u128),
            sender: PeerId::from_u128(0xa1),
            sender_client: ClientId::from_u128(0xc1),
            channel: ChannelId::from_u128(0xc0ffee),
            target: MentionTarget::All,
            lamport,
            occurred_at_ms: 1_700_000_000_000 + lamport,
            reply_to: None,
            headers: Headers::new(),
            body: Some(Body::text(body)),
            media: Vec::new(),
            signature: Signature::Unsigned,
        },
    }
}

fn durable_frame() -> Frame {
    let mut frame = event_frame(99, "durable");
    frame.kind = FrameKind::Message;
    frame
}

async fn wait_open(adapter: &WebRtcDataChannelAdapter) {
    tokio::time::timeout(Duration::from_secs(10), adapter.opened())
        .await
        .expect("webrtc datachannel did not open within 10s")
        .expect("webrtc datachannel closed before opening");
}

async fn established_adapters() -> (
    WebRtcDataChannelAdapter,
    WebRtcDataChannelAdapter,
    Arc<dyn webrtc::peer_connection::PeerConnection>,
    Arc<dyn webrtc::peer_connection::PeerConnection>,
) {
    let (offerer_gather_tx, mut offerer_gather_rx) = channel::<()>(1);
    let (offerer_connected_tx, mut offerer_connected_rx) = channel::<()>(1);
    let (answerer_gather_tx, mut answerer_gather_rx) = channel::<()>(1);
    let (answerer_connected_tx, mut answerer_connected_rx) = channel::<()>(1);
    let (answer_adapter_tx, mut answer_adapter_rx) = mpsc::channel(1);

    let offerer_pc = Arc::new(
        peer_connection_builder()
            .with_handler(Arc::new(OffererHandler {
                gather_complete_tx: offerer_gather_tx,
                connected_tx: offerer_connected_tx,
            }))
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .expect("offerer peer connection"),
    );

    let offerer_channel = offerer_pc
        .create_data_channel("airc", None)
        .await
        .expect("offerer datachannel");
    let offerer_adapter = WebRtcDataChannelAdapter::new(offerer_channel);

    let offer = offerer_pc.create_offer(None).await.expect("offer");
    offerer_pc
        .set_local_description(offer)
        .await
        .expect("set offer local description");
    let _ = tokio::time::timeout(Duration::from_secs(5), offerer_gather_rx.recv()).await;
    let offer_sdp = offerer_pc
        .local_description()
        .await
        .expect("offerer local description");

    let answerer_pc = Arc::new(
        peer_connection_builder()
            .with_handler(Arc::new(AnswererHandler {
                gather_complete_tx: answerer_gather_tx,
                connected_tx: answerer_connected_tx,
                adapter_tx: answer_adapter_tx,
            }))
            .with_udp_addrs(vec!["127.0.0.1:0"])
            .build()
            .await
            .expect("answerer peer connection"),
    );

    answerer_pc
        .set_remote_description(offer_sdp)
        .await
        .expect("answerer remote offer");
    let answer = answerer_pc.create_answer(None).await.expect("answer");
    answerer_pc
        .set_local_description(answer)
        .await
        .expect("answerer local description");
    let _ = tokio::time::timeout(Duration::from_secs(5), answerer_gather_rx.recv()).await;
    let answer_sdp = answerer_pc
        .local_description()
        .await
        .expect("answerer local description");

    offerer_pc
        .set_remote_description(answer_sdp)
        .await
        .expect("offerer remote answer");

    tokio::time::timeout(Duration::from_secs(15), offerer_connected_rx.recv())
        .await
        .expect("offerer connected timeout")
        .expect("offerer connected channel");
    tokio::time::timeout(Duration::from_secs(5), answerer_connected_rx.recv())
        .await
        .expect("answerer connected timeout")
        .expect("answerer connected channel");

    let answerer_adapter = tokio::time::timeout(Duration::from_secs(5), answer_adapter_rx.recv())
        .await
        .expect("answerer adapter timeout")
        .expect("answerer adapter");

    wait_open(&offerer_adapter).await;
    wait_open(&answerer_adapter).await;

    (offerer_adapter, answerer_adapter, offerer_pc, answerer_pc)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_rtc_datachannel_adapter_carries_airc_event_frames() {
    let (offerer_adapter, answerer_adapter, offerer_pc, answerer_pc) = established_adapters().await;
    let mut answerer_stream = answerer_adapter
        .subscribe(Subscription::default())
        .await
        .expect("subscribe answerer");

    let frame = event_frame(1, "hello through webrtc datachannel");
    offerer_adapter
        .send(frame.clone())
        .await
        .expect("send frame");

    let received = tokio::time::timeout(Duration::from_secs(5), answerer_stream.next())
        .await
        .expect("receive timeout")
        .expect("stream item")
        .expect("frame result");

    assert_eq!(received, frame);

    offerer_pc.close().await.expect("close offerer");
    answerer_pc.close().await.expect("close answerer");
}

// what this catches: the punched channel carrying delivery. A durable frame (room messages, delivery acks)
// and a frame larger than one SCTP message both cross intact and in order, cut into pieces and reassembled;
// before this the adapter refused every durable kind, so a cross-network channel opened and carried nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn web_rtc_datachannel_carries_durable_and_oversized_frames_in_order() {
    let (offerer_adapter, answerer_adapter, offerer_pc, answerer_pc) = established_adapters().await;
    let mut answerer_stream = answerer_adapter
        .subscribe(Subscription::default())
        .await
        .expect("subscribe answerer");

    let durable = durable_frame();
    let large = event_frame(2, &"x".repeat(100 * 1024));
    let after = event_frame(3, "after the large one");
    for frame in [&durable, &large, &after] {
        offerer_adapter
            .send(frame.clone())
            .await
            .expect("send frame");
    }
    for expected in [&durable, &large, &after] {
        let received = tokio::time::timeout(Duration::from_secs(5), answerer_stream.next())
            .await
            .expect("receive timeout")
            .expect("stream item")
            .expect("frame result");
        assert_eq!(&received, expected);
    }

    offerer_pc.close().await.expect("close offerer");
    answerer_pc.close().await.expect("close answerer");
}

struct StateProbe {
    gather_complete_tx: Sender<()>,
    states: mpsc::UnboundedSender<RTCPeerConnectionState>,
}

#[async_trait::async_trait]
impl PeerConnectionEventHandler for StateProbe {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            let _ = self.gather_complete_tx.try_send(());
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        let _ = self.states.send(state);
    }
}

// what this catches: a handshake that waits on ICE's verdict (no timer of ours) hanging forever when the
// peer is unreachable. The answerer vanishes right after answering; the offerer must still be told Failed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreachable_peer_ends_in_a_failed_connection_state() {
    let (offerer_gather_tx, mut offerer_gather_rx) = channel::<()>(1);
    let (states_tx, mut states_rx) = mpsc::unbounded_channel();
    let offerer_pc = peer_connection_builder()
        .with_handler(Arc::new(StateProbe {
            gather_complete_tx: offerer_gather_tx,
            states: states_tx,
        }))
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await
        .expect("offerer peer connection");
    let _channel = offerer_pc
        .create_data_channel("airc", None)
        .await
        .expect("offerer datachannel");
    let offer = offerer_pc.create_offer(None).await.expect("offer");
    offerer_pc
        .set_local_description(offer)
        .await
        .expect("offer local description");
    let _ = tokio::time::timeout(Duration::from_secs(5), offerer_gather_rx.recv()).await;
    let offer_sdp = offerer_pc.local_description().await.expect("offer sdp");

    let (answerer_gather_tx, mut answerer_gather_rx) = channel::<()>(1);
    let (answerer_states_tx, _answerer_states_rx) = mpsc::unbounded_channel();
    let answerer_pc = peer_connection_builder()
        .with_handler(Arc::new(StateProbe {
            gather_complete_tx: answerer_gather_tx,
            states: answerer_states_tx,
        }))
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await
        .expect("answerer peer connection");
    answerer_pc
        .set_remote_description(offer_sdp)
        .await
        .expect("answerer remote offer");
    let answer = answerer_pc.create_answer(None).await.expect("answer");
    answerer_pc
        .set_local_description(answer)
        .await
        .expect("answer local description");
    let _ = tokio::time::timeout(Duration::from_secs(5), answerer_gather_rx.recv()).await;
    let answer_sdp = answerer_pc.local_description().await.expect("answer sdp");
    bounded("answerer close", answerer_pc.close())
        .await
        .expect("answerer vanishes");

    let started = std::time::Instant::now();
    bounded(
        "offerer set_remote_description",
        offerer_pc.set_remote_description(answer_sdp),
    )
    .await
    .expect("offerer remote answer");
    let verdict = tokio::time::timeout(Duration::from_secs(120), async {
        while let Some(state) = states_rx.recv().await {
            eprintln!("offerer state {state} at {:?}", started.elapsed());
            if matches!(
                state,
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Connected
            ) {
                return Some(state);
            }
        }
        None
    })
    .await
    .expect("no ICE verdict within 120 s");
    assert_eq!(verdict, Some(RTCPeerConnectionState::Failed));
    bounded("offerer close", offerer_pc.close())
        .await
        .expect("close offerer");
}

/// A test step that must finish: on Windows CI this test once ran 25 min with no output, so each
/// unbounded await names itself when it hangs instead of the job being cancelled silently.
async fn bounded<T>(step: &str, future: impl std::future::Future<Output = T>) -> T {
    eprintln!("step {step}: start");
    let started = std::time::Instant::now();
    match tokio::time::timeout(Duration::from_secs(60), future).await {
        Ok(value) => {
            eprintln!("step {step}: done in {:?}", started.elapsed());
            value
        }
        Err(_) => panic!("step {step} did not finish within 60 s"),
    }
}

// what this catches: a handshake that ends in an error drops its connection, and the connection's event
// loop must end with it. On webrtc 0.20.0-alpha.1 each dropped connection left its loop running and
// spinning: the airc daemon reached 480% CPU ten minutes after start with no peer connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_connection_ends_its_event_loop() {
    let (gather_tx, _gather_rx) = channel::<()>(1);
    let (states_tx, _states_rx) = mpsc::unbounded_channel();
    let handler = Arc::new(StateProbe {
        gather_complete_tx: gather_tx,
        states: states_tx,
    });
    let held_by_the_loop = Arc::downgrade(&handler);
    let connection = peer_connection_builder()
        .with_handler(handler)
        .with_udp_addrs(vec!["127.0.0.1:0"])
        .build()
        .await
        .expect("peer connection");
    let channel = connection
        .create_data_channel("airc", None)
        .await
        .expect("datachannel");
    let offer = connection.create_offer(None).await.expect("offer");
    connection
        .set_local_description(offer)
        .await
        .expect("offer local description");
    drop(channel);
    drop(connection);

    tokio::time::timeout(Duration::from_secs(15), async {
        while held_by_the_loop.strong_count() > 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the event loop outlived its connection");
}
