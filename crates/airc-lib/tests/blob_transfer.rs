//! A file between two peers over a real authenticated LAN session (card 92e6ba37).

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use airc_blobs::{Arrival, ContentHash};
use airc_lib::blob_transfer::{BlobFetchError, BlobRefusal, BlobShare, Fetched, BLOCK_BYTES};
use airc_lib::Airc;
use tempfile::TempDir;

/// Bytes no block boundary lines up with.
fn content(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 + i / 251) as u8).collect()
}

async fn pair(room: &str) -> (TempDir, Airc, TempDir, Airc) {
    let alice_home = TempDir::new().expect("alice home");
    let bob_home = TempDir::new().expect("bob home");
    let alice = Airc::open(alice_home.path()).await.expect("alice opens");
    let bob = Airc::open(bob_home.path()).await.expect("bob opens");
    alice
        .add_peer(bob.peer_spec().parse().expect("bob spec"))
        .await
        .expect("alice trusts bob");
    bob.add_peer(alice.peer_spec().parse().expect("alice spec"))
        .await
        .expect("bob trusts alice");
    alice.join(room).await.expect("alice joins");
    bob.join(room).await.expect("bob joins");
    let address = bob
        .listen_lan(SocketAddr::from(([127, 0, 0, 1], 0)))
        .await
        .expect("bob listens");
    alice
        .connect_lan(address, bob.peer_id())
        .await
        .expect("alice connects");
    (alice_home, alice, bob_home, bob)
}

// what this catches: a file that cannot cross by peer id alone (the 2026-12-10 scp by LAN
// address), a fetch that restarts from zero after it broke, and bytes that arrive different from
// the holder's file. Bob offers Alice a file of several blocks; her store already holds the part
// an earlier broken fetch left; the fetch starts at that byte and the blob equals the source.
#[test]
fn an_offered_file_is_fetched_by_peer_id_and_resumes_where_it_broke() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (alice_home, alice, bob_home, bob) = pair("blob-transfer-fetch").await;
        let bytes = content(2 * BLOCK_BYTES as usize + 1_234_567);
        let source = bob_home.path().join("model.gguf");
        std::fs::write(&source, &bytes).expect("source");
        let reference = BlobShare::open(bob.home())
            .expect("bob share")
            .offer(&source, alice.peer_id())
            .expect("offer");
        assert_eq!(reference.hash, ContentHash::from_bytes(&bytes));

        // what an earlier fetch that broke after 1,000,000 bytes left in her store
        let broke_at = 1_000_000usize;
        {
            let share = BlobShare::open(alice.home()).expect("alice share");
            let Arrival::Receiving(mut part) =
                share.store().receive(reference.clone()).expect("receive")
            else {
                panic!("test: alice holds nothing yet")
            };
            part.append(0, &bytes[..broke_at]).expect("the part before the break");
        }

        let mut served = bob.blob_served();
        let mut seen: Vec<Fetched> = Vec::new();
        let started = Instant::now();
        let fetched = alice
            .fetch_blob(
                bob.peer_id(),
                reference.hash.clone(),
                Duration::from_secs(20),
                |at| seen.push(at),
            )
            .await
            .expect("fetch");
        let seconds = started.elapsed().as_secs_f64();
        assert_eq!(fetched, reference);
        assert_eq!(seen.first().map(|at| at.held), Some(broke_at as u64));
        assert_eq!(seen.last().map(|at| at.held), Some(bytes.len() as u64));
        assert!(seen.windows(2).all(|pair| pair[0].held < pair[1].held));
        let moved = bytes.len() - broke_at;
        eprintln!(
            "blob fetch: {moved} bytes in {} blocks, {seconds:.2} s, {:.1} MiB/s (loopback, debug build)",
            seen.len() - 1,
            moved as f64 / 1_048_576.0 / seconds
        );

        // the holder's side of it, which is what ends `airc file send`: every block it served
        // her, in order, then her word that she holds the whole file
        let mut said = Vec::new();
        while let Ok(event) = served.try_recv() {
            assert_eq!((event.to, &event.hash), (alice.peer_id(), &reference.hash));
            said.push((event.through, event.received));
        }
        assert_eq!(said.last(), Some(&(bytes.len() as u64, true)));
        let blocks: Vec<u64> = said.iter().filter(|(_, got)| !got).map(|(at, _)| *at).collect();
        assert_eq!(blocks.len(), seen.len() - 1);
        assert!(blocks.windows(2).all(|pair| pair[0] < pair[1]));

        let out = alice_home.path().join("out.gguf");
        BlobShare::open(alice.home())
            .expect("alice share")
            .store()
            .export(&fetched, &out)
            .expect("export");
        assert_eq!(std::fs::read(&out).expect("out"), bytes);

        // held now: a second fetch asks for a description and moves nothing
        let mut again = 0usize;
        alice
            .fetch_blob(bob.peer_id(), reference.hash.clone(), Duration::from_secs(20), |_| again += 1)
            .await
            .expect("second fetch");
        assert_eq!(again, 0);
    });
}

// what this catches: the hash treated as a capability. A blob offered to one peer is refused,
// typed, to another enrolled peer who knows its hash; the asker stops at once on the refusal.
#[test]
fn a_blob_is_served_only_to_the_peer_it_was_offered_to() {
    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let (_alice_home, alice, bob_home, bob) = pair("blob-transfer-refusal").await;
        let source = bob_home.path().join("private.bin");
        std::fs::write(&source, content(4_096)).expect("source");
        let someone_else = airc_core::PeerId::from_u128(0x5eed);
        let reference = BlobShare::open(bob.home())
            .expect("bob share")
            .offer(&source, someone_else)
            .expect("offer");
        let refused = alice
            .fetch_blob(
                bob.peer_id(),
                reference.hash,
                Duration::from_secs(20),
                |_| {},
            )
            .await;
        assert!(
            matches!(
                refused,
                Err(BlobFetchError::Refused(BlobRefusal::NotOffered))
            ),
            "got {refused:?}"
        );
    });
}
