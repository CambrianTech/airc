//! Cross-network rendezvous: two nodes with NO mesh route complete the WebRTC
//! handshake through the account registry alone, then a frame crosses the
//! DataChannel they opened.
//!
//! The registry is an in-memory [`AccountRegistryStore`] shared by both nodes
//! (one document per writer, merged on refresh, the shape the gist and
//! shared-folder doors share). Nothing else connects the two handles: they
//! have separate homes, no LAN listener, no daemon, no relay. The only way an
//! offer reaches the responder, and the answer the offerer, is the signed
//! signal each node stamps on its own beacon.

mod common;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use airc_lib::{
    AccountPeerBeacon, AccountRegistryDocument, AccountRegistryError, AccountRegistryStore, Airc,
    Body, Headers, MentionTarget, MeshIdentity,
};
use airc_protocol::FrameKind;
use airc_store::SqliteEventStore;
use futures::StreamExt;
use tempfile::TempDir;

const IDENTITY: &str = "rendezvous-test-account";

static CRYPTO_INIT: LazyLock<Mutex<bool>> = LazyLock::new(|| Mutex::new(false));

fn ensure_crypto_provider() {
    let mut guard = CRYPTO_INIT.lock().unwrap();
    if !*guard {
        let _ = rustls::crypto::ring::default_provider().install_default();
        *guard = true;
    }
}

/// One shared registry, one writer slot per node.
#[derive(Clone, Default)]
struct SharedRegistry {
    documents: Arc<Mutex<HashMap<&'static str, AccountRegistryDocument>>>,
}

struct WriterStore {
    shared: SharedRegistry,
    writer: &'static str,
}

#[async_trait::async_trait]
impl AccountRegistryStore for WriterStore {
    async fn publish(
        &self,
        document: &AccountRegistryDocument,
    ) -> Result<(), AccountRegistryError> {
        self.shared
            .documents
            .lock()
            .unwrap()
            .insert(self.writer, document.clone());
        Ok(())
    }

    /// Union of every writer's beacons, the freshest per peer.
    async fn refresh(
        &self,
        mesh_identity: &MeshIdentity,
    ) -> Result<Option<AccountRegistryDocument>, AccountRegistryError> {
        let documents = self.shared.documents.lock().unwrap();
        let mut freshest: HashMap<airc_core::PeerId, AccountPeerBeacon> = HashMap::new();
        for document in documents.values() {
            for beacon in &document.peers {
                let newer = freshest
                    .get(&beacon.peer_id())
                    .map(|held| beacon.presence.heartbeat_at_ms >= held.presence.heartbeat_at_ms)
                    .unwrap_or(true);
                if newer {
                    freshest.insert(beacon.peer_id(), beacon.clone());
                }
            }
        }
        if freshest.is_empty() {
            return Ok(None);
        }
        Ok(Some(AccountRegistryDocument::new(
            mesh_identity.clone(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            Vec::new(),
            freshest.into_values().collect(),
        )))
    }

    async fn account_login(&self) -> Result<Option<String>, AccountRegistryError> {
        Ok(None)
    }
}

async fn standalone(dir: &TempDir, name: &str) -> Airc {
    let home = dir.path().join(name).join(".airc");
    std::fs::create_dir_all(&home).unwrap();
    let airc = Airc::open(&home).await.expect("open scope");
    let store = SqliteEventStore::open_path(&home.join("events.sqlite"))
        .await
        .expect("open scope store");
    common::pin_identity(&store, IDENTITY).await;
    airc.set_ice_config(airc_lib::IceConfig::loopback_only());
    airc.join("rendezvous-room").await.expect("join room");
    airc
}

/// Run the registry loop's tick for both nodes, fast, until aborted.
fn spawn_registry_pump(alice: &Airc, bob: &Airc) -> tokio::task::JoinHandle<()> {
    let nodes = [(alice.clone(), "alice"), (bob.clone(), "bob")];
    let shared = SharedRegistry::default();
    tokio::spawn(async move {
        loop {
            for (airc, writer) in &nodes {
                let store = WriterStore {
                    shared: shared.clone(),
                    writer,
                };
                let _ = airc.publish_account_registry(&store).await;
                let _ = airc.refresh_account_registry(&store).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
}

/// what this catches: the route-refresh pass never offering a channel to an
/// enrolled, fresh peer that no LAN session reaches (the `WebRtcSignaling => continue`
/// arm), or both sides offering at once. Neither node is told to open anything:
/// both just run route discovery on a tick, and exactly the lower peer id offers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_discovery_offers_a_channel_from_the_lower_peer_id_only() {
    ensure_crypto_provider();
    let dir = TempDir::new().unwrap();
    let alice = standalone(&dir, "alice").await;
    let bob = standalone(&dir, "bob").await;
    let pump = spawn_registry_pump(&alice, &bob);
    alice.accept_webrtc_offers().await.expect("alice responder");
    bob.accept_webrtc_offers().await.expect("bob responder");

    // Every dial failure either side records, so a timeout says why the channel never opened
    // (CI #1734 Ubuntu timed out with no cause in the log; it opens in ~1.5 s on macOS and Linux).
    let failures = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let refresh = {
        let nodes = [(alice.clone(), "alice"), (bob.clone(), "bob")];
        let failures = failures.clone();
        tokio::spawn(async move {
            loop {
                for (airc, name) in &nodes {
                    match airc.refresh_route_discovery().await {
                        Ok(snapshot) => {
                            for failure in snapshot.peer_dial_failures {
                                failures
                                    .lock()
                                    .unwrap()
                                    .push(format!("{name}: {failure:?}"));
                            }
                        }
                        Err(error) => failures
                            .lock()
                            .unwrap()
                            .push(format!("{name}: discovery error {error}")),
                    }
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
    };
    let (alice_id, bob_id) = (alice.peer_id(), bob.peer_id());
    tokio::time::timeout(Duration::from_secs(60), async {
        while !(alice.has_webrtc_channel(bob_id).await && bob.has_webrtc_channel(alice_id).await) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "discovery alone did not open the channel on both sides within 60 s; dial failures: {:?}",
            failures.lock().unwrap()
        )
    });
    refresh.abort();
    pump.abort();
}

/// what this catches: the cross-network chicken-and-egg. With no mesh route the
/// offer could only travel in the registry, so a handshake that completes here
/// proves the signed-signal carrier alone suffices (offer, answer, channel
/// open, a frame across), and that the registry loop's outbox drains once open.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn handshake_completes_through_the_registry_alone_and_a_frame_crosses() {
    ensure_crypto_provider();
    let dir = TempDir::new().unwrap();
    let alice = standalone(&dir, "alice").await;
    let bob = standalone(&dir, "bob").await;
    let (alice_id, bob_id) = (alice.peer_id(), bob.peer_id());
    assert!(
        alice.peers().await.expect("alice peers").is_empty(),
        "the nodes must start with no enrolment and no route to each other"
    );

    let pump = spawn_registry_pump(&alice, &bob);

    // Each side learns the other's key from a first registry round, as in the field.
    tokio::time::timeout(Duration::from_secs(20), async {
        while alice.peers().await.map(|p| p.len()).unwrap_or(0) == 0
            || bob.peers().await.map(|p| p.len()).unwrap_or(0) == 0
        {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("both nodes enrol each other through the registry");

    bob.accept_webrtc_offers().await.expect("bob responder");
    tokio::time::timeout(Duration::from_secs(60), alice.open_webrtc_to(bob_id))
        .await
        .expect("handshake finishes within 60s")
        .expect("alice opens a channel to bob through the registry");

    assert!(alice.has_webrtc_channel(bob_id).await);
    tokio::time::timeout(Duration::from_secs(20), async {
        while !bob.has_webrtc_channel(alice_id).await {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("bob registers its side of the channel");

    // A frame crosses the DataChannel (no other route exists).
    let mut stream = bob.subscribe().await.expect("bob subscribes");
    let mut headers = Headers::new();
    headers.insert("continuum.activity".into(), "gist-rendezvous".into());
    alice
        .send_frame_to_for_test(
            FrameKind::Event,
            MentionTarget::Peer(bob_id),
            Body::text("across the punched hole"),
            headers,
        )
        .await
        .expect("alice sends over the datachannel");
    let received = tokio::time::timeout(Duration::from_secs(20), async {
        while let Some(item) = stream.next().await {
            if let Ok(event) = item {
                if event.peer_id == alice_id
                    && event.body.as_ref().and_then(Body::as_text)
                        == Some("across the punched hole")
                {
                    return true;
                }
            }
        }
        false
    })
    .await
    .expect("frame arrives within 20s");
    assert!(received);

    // The setup messages are spent: the registry loop leaves its fast cadence.
    tokio::time::timeout(Duration::from_secs(10), async {
        while alice.webrtc_handshake_pending() || bob.webrtc_handshake_pending() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("no handshake stays pending after the channel opens");
    pump.abort();
}

/// what this catches: offering to an enrolled, fresh peer whose beacon does not declare that it
/// answers registry offers (an older airc): the offer cannot be answered, waits its whole deadline
/// and holds the registry loop at its fast cadence. Bob here strips the declaration from his
/// published beacon, as an older node's would lack it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn route_discovery_does_not_offer_to_a_peer_that_did_not_declare_it_answers() {
    ensure_crypto_provider();
    let dir = TempDir::new().unwrap();
    let alice = standalone(&dir, "alice").await;
    let bob = standalone(&dir, "bob").await;
    let (alice_id, bob_id) = (alice.peer_id(), bob.peer_id());
    let (lower, higher) = if alice_id.as_uuid() < bob_id.as_uuid() {
        (alice, bob)
    } else {
        (bob, alice)
    };
    let shared = SharedRegistry::default();
    let lower_store = WriterStore {
        shared: shared.clone(),
        writer: "lower",
    };
    let higher_store = WriterStore {
        shared: shared.clone(),
        writer: "higher",
    };
    higher.accept_webrtc_offers().await.expect("responder");
    let higher_id = higher.peer_id();
    let lower_id = lower.peer_id();
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let _ = lower.publish_account_registry(&lower_store).await;
            let _ = higher.publish_account_registry(&higher_store).await;
            // The higher node's beacon as an older airc would publish it.
            if let Some(document) = shared.documents.lock().unwrap().get_mut("higher") {
                for beacon in &mut document.peers {
                    beacon.webrtc_rendezvous = Default::default();
                }
            }
            let _ = lower.refresh_account_registry(&lower_store).await;
            let _ = higher.refresh_account_registry(&higher_store).await;
            if lower.peers().await.map(|p| p.len()).unwrap_or(0) > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("the lower node enrols the higher one");
    for _ in 0..10 {
        let _ = lower.refresh_route_discovery().await;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        !lower.webrtc_handshake_pending(),
        "an offer was posted to a peer that never declared it answers"
    );
    assert!(!lower.has_webrtc_channel(higher_id).await);
    assert!(!higher.has_webrtc_channel(lower_id).await);
}
