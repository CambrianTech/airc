//! Integration: full WebRTC orchestration over the owner-core daemon.
//!
//! This is the Continuum split made concrete: **airc is the control /
//! signaling plane, WebRTC is the media plane** (airc is not the SFU).
//! Two scopes on one machine attach to the one owner daemon. Bob runs
//! the responder via [`Airc::accept_webrtc_offers`]; Alice calls
//! [`Airc::open_webrtc_to(bob)`], whose offer/answer handshake travels
//! over the daemon (the signaling plane). Media tracks then flow
//! peer-to-peer over the DataChannel, while avatar **control** events
//! ride the daemon — both coexisting in one avatar session.
//!
//! Uses the same gather-complete pattern as the `webrtc_datachannel`
//! adapter tests, and the `send_frame_to_for_test` doc-hidden alias
//! from #955.

mod common;

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use airc_core::PeerId;
use airc_lib::{
    Airc, Body, Headers, IncomingTrack, MentionTarget, OpenedWebRtcConnection, OutgoingAudioTrack,
    OutgoingVideoTrack, PeerSpec,
};
use airc_protocol::FrameKind;
use bytes::Bytes;
use common::Machine;
use futures::stream::StreamExt;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use rtc_media::Sample;
use webrtc::media_stream::Track;

/// Payload types of Opus and VP8 in the library's default codec table.
const AUDIO_PT: u8 = 111;
const VIDEO_PT: u8 = 96;

static CRYPTO_INIT: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

fn ensure_crypto_provider() {
    let mut guard = CRYPTO_INIT.lock().unwrap();
    if !*guard {
        let _ = rustls::crypto::ring::default_provider().install_default();
        *guard = true;
    }
}

struct PairedAircFixture {
    // Keeps the in-process daemon alive for the test's duration.
    _machine: Machine,
    alice: Airc,
    bob: Airc,
    alice_spec: PeerSpec,
    bob_spec: PeerSpec,
}

async fn paired_airc(room: &str) -> PairedAircFixture {
    let machine = Machine::boot().await;
    let alice = machine.attach("alice").await;
    let bob = machine.attach("bob").await;
    // Hermetic ICE: loopback bind, no STUN — CI must not depend on (or
    // wait for) public STUN round-trips. Production default is the
    // NAT-capable IceConfig::from_env().
    alice.set_ice_config(airc_lib::IceConfig::loopback_only());
    bob.set_ice_config(airc_lib::IceConfig::loopback_only());

    let alice_spec: PeerSpec = alice.peer_spec().parse().expect("alice peer spec");
    let bob_spec: PeerSpec = bob.peer_spec().parse().expect("bob peer spec");
    common::trust(&alice, &bob).await;

    alice.join(room).await.expect("alice joins room");
    bob.join(room).await.expect("bob joins room");

    PairedAircFixture {
        _machine: machine,
        alice,
        bob,
        alice_spec,
        bob_spec,
    }
}

async fn write_fixture_media_samples(opened: &OpenedWebRtcConnection) {
    let audio_ssrcs = opened.outgoing_audio[0].ssrcs().await;
    let audio_ssrc = audio_ssrcs
        .first()
        .copied()
        .expect("outgoing audio track has an ssrc");
    opened.outgoing_audio[0]
        .write_sample(
            audio_ssrc,
            AUDIO_PT,
            &Sample {
                data: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                duration: Duration::from_millis(20),
                ..Default::default()
            },
            &[],
        )
        .await
        .expect("alice writes audio sample");

    let video_ssrcs = opened.outgoing_video[0].ssrcs().await;
    let video_ssrc = video_ssrcs
        .first()
        .copied()
        .expect("outgoing video track has an ssrc");
    opened.outgoing_video[0]
        .write_sample(
            video_ssrc,
            VIDEO_PT,
            &Sample {
                data: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x01, 0x00, 0x01, 0x00,
                ]),
                duration: Duration::from_millis(33),
                ..Default::default()
            },
            &[],
        )
        .await
        .expect("alice writes video sample");
}

async fn collect_track_kinds(
    track_rx: std::sync::mpsc::Receiver<(PeerId, IncomingTrack)>,
    expected_peer: PeerId,
) -> Vec<RtpCodecKind> {
    let tracks = tokio::time::timeout(Duration::from_secs(10), async move {
        let mut tracks = Vec::new();
        loop {
            if let Ok(track) = track_rx.try_recv() {
                tracks.push(track);
                if tracks.len() == 2 {
                    return tracks;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("bob receives inbound media tracks");

    let mut kinds = Vec::new();
    for (remote_peer, track) in tracks {
        assert_eq!(remote_peer, expected_peer);
        assert!(
            !track.label().await.is_empty(),
            "remote track should expose a label"
        );
        kinds.push(track.kind().await);
    }
    kinds.sort_by_key(|kind| match kind {
        RtpCodecKind::Unspecified => 0,
        RtpCodecKind::Audio => 1,
        RtpCodecKind::Video => 2,
    });
    kinds
}

async fn wait_for_webrtc_channel(airc: Airc, peer_id: PeerId) {
    tokio::time::timeout(Duration::from_secs(20), async move {
        loop {
            if airc.has_webrtc_channel(peer_id).await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("webrtc adapter registered within 20s");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_builder_negotiates_outgoing_media_tracks() {
    ensure_crypto_provider();

    let fixture = paired_airc("webrtc-media-test").await;

    let (track_tx, track_rx) = std::sync::mpsc::channel();
    fixture
        .bob
        .set_incoming_track_handler(move |peer_id, track| {
            let _ = track_tx.send((peer_id, track));
        })
        .await
        .expect("handler registered");

    fixture
        .bob
        .accept_webrtc_offers()
        .await
        .expect("bob spawns webrtc responder");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let opened = fixture
        .alice
        .webrtc_connection(fixture.bob_spec.peer_id)
        .with_audio_track(OutgoingAudioTrack::new("avatar-voice", "avatar-stream"))
        .with_video_track(OutgoingVideoTrack::new("avatar-video", "avatar-stream"))
        .open()
        .await
        .expect("alice opens media webrtc to bob");
    assert_eq!(opened.outgoing_audio.len(), 1);
    assert_eq!(opened.outgoing_video.len(), 1);
    write_fixture_media_samples(&opened).await;

    let kinds = collect_track_kinds(track_rx, fixture.alice_spec.peer_id).await;
    assert_eq!(kinds, vec![RtpCodecKind::Audio, RtpCodecKind::Video]);

    let registered = fixture
        .bob
        .incoming_tracks_for_peer(fixture.alice_spec.peer_id)
        .await;
    assert_eq!(registered.len(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_session_carries_media_tracks_and_control_events() {
    ensure_crypto_provider();

    let fixture = paired_airc("continuum-avatar-session-fixture").await;
    let (track_tx, track_rx) = std::sync::mpsc::channel();
    fixture
        .bob
        .set_incoming_track_handler(move |peer_id, track| {
            let _ = track_tx.send((peer_id, track));
        })
        .await
        .expect("handler registered");
    fixture
        .bob
        .accept_webrtc_offers()
        .await
        .expect("bob spawns webrtc responder");
    tokio::time::sleep(Duration::from_millis(100)).await;

    let opened = fixture
        .alice
        .webrtc_connection(fixture.bob_spec.peer_id)
        .with_audio_track(OutgoingAudioTrack::new("avatar-voice", "avatar-stream"))
        .with_video_track(OutgoingVideoTrack::new("avatar-video", "avatar-stream"))
        .open()
        .await
        .expect("alice opens avatar webrtc session");
    wait_for_webrtc_channel(fixture.bob.clone(), fixture.alice_spec.peer_id).await;
    write_fixture_media_samples(&opened).await;
    let kinds = collect_track_kinds(track_rx, fixture.alice_spec.peer_id).await;
    assert_eq!(kinds, vec![RtpCodecKind::Audio, RtpCodecKind::Video]);

    // Media rode the DataChannel (P2P, above). The avatar CONTROL event
    // rides the daemon — airc is the control plane, not the SFU — and
    // Bob receives it on his daemon subscription alongside the media.
    let bob_handle = fixture.bob.clone();
    let bob_peer_id = fixture.bob.peer_id();
    let alice_peer_id = fixture.alice.peer_id();
    let receiver = tokio::spawn(async move {
        let mut stream = bob_handle.subscribe().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
                Ok(Some(Ok(event))) => {
                    if event.peer_id == bob_peer_id || event.peer_id != alice_peer_id {
                        continue;
                    }
                    if event
                        .headers
                        .get("continuum.activity")
                        .is_some_and(|activity| activity == "avatar-room-fixture")
                    {
                        return Some(event);
                    }
                }
                Ok(Some(Err(_))) => continue,
                Ok(None) => return None,
                Err(_) => continue,
            }
        }
        None
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut headers = Headers::new();
    headers.insert(
        "airc.command_kind".into(),
        "continuum.avatar.control".into(),
    );
    headers.insert("continuum.activity".into(), "avatar-room-fixture".into());
    fixture
        .alice
        .send_frame_to_for_test(
            FrameKind::Event,
            MentionTarget::Peer(fixture.bob_spec.peer_id),
            Body::text("avatar control ready"),
            headers,
        )
        .await
        .expect("alice sends control event over webrtc route");

    let event = receiver
        .await
        .expect("receiver task joined")
        .expect("bob received control event within deadline");
    assert_eq!(
        event.body.as_ref().and_then(Body::as_text),
        Some("avatar control ready")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn webrtc_orchestration_round_trip_over_mesh_signaling() {
    ensure_crypto_provider();

    let fixture = paired_airc("webrtc-orchestration-test").await;

    // Bob runs the responder before Alice initiates so the offer
    // handshake doesn't race the accept loop.
    fixture
        .bob
        .accept_webrtc_offers()
        .await
        .expect("bob spawns webrtc responder");

    // Brief settle so Bob's subscriber attaches.
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Alice initiates. Drives offer → gather → send → receive answer →
    // connected → DataChannel open → adapter registered.
    fixture
        .alice
        .open_webrtc_to(fixture.bob_spec.peer_id)
        .await
        .expect("alice opens webrtc to bob");

    // Wait until Bob has the adapter registered too — the accept loop
    // runs in a spawned task and completes asynchronously.
    wait_for_webrtc_channel(fixture.bob.clone(), fixture.alice_spec.peer_id).await;

    // The DataChannel is open (media plane ready). A control event from
    // Alice to Bob rides the daemon control plane; Bob receives it.
    let bob_handle = fixture.bob.clone();
    let bob_peer_id = fixture.bob.peer_id();
    let alice_peer_id = fixture.alice.peer_id();
    let receiver = tokio::spawn(async move {
        let mut stream = bob_handle.subscribe().await.unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            match tokio::time::timeout(Duration::from_millis(500), stream.next()).await {
                Ok(Some(Ok(event))) => {
                    if event.peer_id == bob_peer_id {
                        continue;
                    }
                    if event.peer_id != alice_peer_id {
                        continue;
                    }
                    if let Some(text) = event.body.as_ref().and_then(Body::as_text) {
                        if text == "webrtc-control-ping" {
                            return Some(event);
                        }
                    }
                }
                Ok(Some(Err(_))) => continue,
                Ok(None) => return None,
                Err(_) => continue,
            }
        }
        None
    });

    tokio::time::sleep(Duration::from_millis(50)).await;

    let mut headers = Headers::new();
    headers.insert("airc.command_kind".into(), "test.webrtc.control".into());
    fixture
        .alice
        .send_frame_to_for_test(
            FrameKind::Event,
            MentionTarget::Peer(fixture.bob_spec.peer_id),
            Body::text("webrtc-control-ping"),
            headers,
        )
        .await
        .expect("alice sends event over webrtc route");

    let event = receiver
        .await
        .expect("receiver task joined")
        .expect("bob received webrtc-routed event within deadline");
    assert_eq!(
        event.body.as_ref().and_then(Body::as_text),
        Some("webrtc-control-ping")
    );
}

// what this catches: production ICE bound the wildcard `0.0.0.0` and announced it as its host
// candidate, so no peer could dial a host candidate and no router port was ever opened; only
// STUN-reflexive candidates remained, and nothing crossed a symmetric NAT (the M5 at a factory
// network, 2026-12-16). With the production bind and no STUN at all, two peers on this host
// must connect on host candidates alone. Fails on the wildcard bind.
#[ignore = "binds this host's real IPv4 address and may ask its router for a port; run with --ignored"]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_candidates_carry_the_route_source_address_and_connect_without_stun() {
    ensure_crypto_provider();
    let fixture = paired_airc("webrtc-route-source-test").await;
    let production_bind_no_stun = airc_lib::IceConfig::from_parts(Some(""), None);
    assert_eq!(production_bind_no_stun.bind, airc_lib::IceBind::RouteSource);
    fixture
        .alice
        .set_ice_config(production_bind_no_stun.clone());
    fixture.bob.set_ice_config(production_bind_no_stun);
    fixture
        .bob
        .accept_webrtc_offers()
        .await
        .expect("bob spawns webrtc responder");
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture
        .alice
        .open_webrtc_to(fixture.bob_spec.peer_id)
        .await
        .expect("host candidates on the route-source interface connect with no STUN");
    wait_for_webrtc_channel(fixture.bob.clone(), fixture.alice_spec.peer_id).await;
}
