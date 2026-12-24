//! A directed send names a peer in one room. A host ACK, a heartbeat and a
//! read receipt each answer different questions. Never retry or redirect a
//! published message on the strength of a diagnostic.
use super::{ROOM_AUDIENCE_WINDOW, ROOM_AUDIENCE_WITHIN};
use airc_core::{EventId, PeerId, RoomId};
use airc_ipc::DaemonClient;
use airc_lib::Airc;
use futures::{stream, StreamExt};
use std::path::{Path, PathBuf};

async fn observed(airc: &Airc, room: RoomId, peer: PeerId) -> Option<bool> {
    let agents = airc
        .active_agents_in(Some(room), ROOM_AUDIENCE_WITHIN, ROOM_AUDIENCE_WINDOW)
        .await
        .ok()?;
    Some(agents.iter().any(|agent| agent.peer == peer))
}

async fn audience(airc: &Airc, room: RoomId, peer: PeerId) -> Option<String> {
    match observed(airc, room, peer).await {
        Some(true) => return None,
        None => return Some("Room presence unknown.".into()),
        Some(false) => {}
    }
    let mut hint =
        "No recent heartbeat for this peer in the selected room. Verify the room and session."
            .to_owned();
    if let Ok(rooms) = airc.subscriptions().await {
        let mut elsewhere = stream::iter(rooms.into_iter().filter(|r| r.room_id != room))
            .map(|r| async move {
                (observed(airc, r.room_id, peer).await == Some(true)).then(|| r.name.to_string())
            })
            .buffer_unordered(4)
            .filter_map(futures::future::ready)
            .collect::<Vec<_>>()
            .await;
        elsewhere.sort();
        if !elsewhere.is_empty() {
            hint.push_str(&format!(" Same peer seen in {}.", elsewhere.join(", ")));
        }
    }
    Some(hint)
}

async fn host_for(airc: &Airc, home: &Path, peer: PeerId) -> (Option<PeerId>, Vec<String>) {
    let mut failures = Vec::new();
    // Match whois precedence. An unlisted session may still speak over the mesh.
    for root in std::iter::once(airc.wire_root()).chain((home != airc.wire_root()).then_some(home))
    {
        let trust = match airc_trust::TrustStore::open(root).await {
            Ok(store) => store,
            Err(error) => {
                failures.push(format!(
                    "Cannot open trust store at {}: {error}",
                    root.display()
                ));
                continue;
            }
        };
        match trust.peer(peer).await {
            Ok(Some(record)) => return (Some(record.endpoints_peer_id.unwrap_or(peer)), failures),
            Ok(None) => {}
            Err(error) => failures.push(format!("Cannot read peer at {}: {error}", root.display())),
        }
    }
    (None, failures)
}

pub(super) async fn report(
    airc: &Airc,
    home: &Path,
    socket: PathBuf,
    peer: PeerId,
    name: &str,
    room: RoomId,
    event: EventId,
) {
    let daemon = DaemonClient::new(socket);
    let (alias, (host, failures), snapshot, hint) = tokio::join!(
        airc.peer_alias(peer),
        host_for(airc, home, peer),
        daemon.delivery_stats(),
        audience(airc, room, peer)
    );
    let recipient = match alias {
        Ok(Some(alias)) => format!("{alias} ({peer})"),
        Ok(None) => peer.to_string(),
        Err(error) => {
            eprintln!("WARNING: name lookup failed: {error}");
            peer.to_string()
        }
    };
    println!("Queued locally for {recipient} in {name} ({room}). Event {event}. Awaiting a read receipt.");
    if let Some(detail) = hint {
        println!("WARNING: {detail}");
    }
    for error in &failures {
        eprintln!("WARNING: {error}");
    }
    if let Err(error) = &snapshot {
        eprintln!("WARNING: daemon delivery snapshot unavailable: {error}");
    }
    match (host, snapshot) {
        (Some(host), Ok(stats)) => {
            if let Some(reason) = crate::doctor::route_warning(&stats, host) {
                println!(
                    "WARNING: {reason}. Treat delivery as unconfirmed. Check airc doctor --health."
                );
            } else if !stats.peers.iter().any(|p| p.peer_id == host) {
                println!("No transport evidence for host {host}.");
            }
        }
        (None, _) if failures.is_empty() => {
            println!("No verified host mapping for this peer. Transport unknown.")
        }
        _ => println!("Transport unknown."),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn failed_home_lookup_is_distinct_from_missing_peer() {
        let dir = tempfile::tempdir().unwrap();
        let a = Airc::open_with_wire_root_for_test(
            dir.path().join("client/.airc"),
            dir.path().join("wire"),
        )
        .await
        .unwrap();
        let peer = PeerId::from_u128(123);
        let missing = host_for(&a, a.wire_root(), peer).await;
        assert_eq!(missing, (None, vec![]));
        let bad = dir.path().join("not-a-directory");
        std::fs::write(&bad, b"file").unwrap();
        let (host, errors) = host_for(&a, &bad, peer).await;
        assert!(host.is_none());
        assert_eq!(errors.len(), 1);
        assert!(errors[0].contains("not-a-directory"));
    }

    // The same machine can host two scopes. Seeing one of them in general
    // says nothing about the other, or about a DM sent in continuum.
    #[tokio::test]
    async fn presence_is_specific_to_the_addressed_room_and_peer() {
        let dir = tempfile::tempdir().unwrap();
        let a = Airc::open_with_wire_root_for_test(
            dir.path().join("client/.airc"),
            dir.path().join("wire"),
        )
        .await
        .unwrap();
        a.join("general").await.unwrap();
        a.subscribe_room("continuum").await.unwrap();
        a.emit_agent_heartbeat(airc_lib::HeartbeatKind::Alive, "test", None)
            .await
            .unwrap();
        let rooms = a.subscriptions().await.unwrap();
        let id = |name: &str| {
            rooms
                .iter()
                .find(|s| s.name.as_str() == name)
                .unwrap()
                .room_id
        };
        assert!(audience(&a, id("general"), a.peer_id()).await.is_none());
        let hint = audience(&a, id("continuum"), a.peer_id()).await.unwrap();
        assert!(hint.contains("general"), "{hint}");
        let other = audience(&a, id("continuum"), PeerId::from_u128(123))
            .await
            .unwrap();
        assert!(!other.contains("general"), "{other}");
        assert_eq!(a.current_room().await.unwrap().channel, id("general"));
    }
}
