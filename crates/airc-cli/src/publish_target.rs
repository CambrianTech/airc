//! Where a mesh send goes, resolved once: the room (a named room, or the current one; never the
//! recovery room, which `airc sos` owns), and, for an addressed send, the peer in it, named by its id
//! or by its name in that room (Joel, 2026-12-01: a name is how people and agents address each
//! other; the id stays what the wire carries).

use std::collections::BTreeSet;
use std::str::FromStr;
use std::time::Duration;

use airc_core::PeerId;
use airc_lib::{Airc, PublishTarget, Room, RoomMember};

use crate::commands::reject_recovery_room;

/// The room `name` names, or the current room, validated as a mesh send target.
pub(crate) async fn mesh_publish_room(
    airc: &Airc,
    name: Option<&str>,
) -> Result<Room, Box<dyn std::error::Error>> {
    let room = match name {
        Some(name) => airc.room_by_name_or_channel(name, "publish to").await?,
        None => airc.current_room().await?,
    };
    reject_recovery_room(Some(&room.name))?;
    Ok(room)
}

/// Resolve once and pin the validated target, including legacy defaults and IDs.
pub(crate) async fn mesh_publish_target(
    airc: &Airc,
    name: Option<&str>,
) -> Result<PublishTarget, Box<dyn std::error::Error>> {
    let room = mesh_publish_room(airc, name).await?;
    Ok(PublishTarget::RoomByName(room.channel.to_string()))
}

/// Who is a room's audience: every peer seen in it within this horizon. Generous on purpose: a peer
/// that reads the room between heartbeats still counts. One horizon for addressing a peer by name and
/// for the @mention audience check, so the two never disagree about who is here.
pub(crate) const ROOM_AUDIENCE_WITHIN: Duration = Duration::from_secs(48 * 60 * 60);
/// Presence events scanned for a room's audience.
pub(crate) const ROOM_AUDIENCE_WINDOW: usize = 4096;

/// A peer as `--to` names it: its id, or its name (an optional leading `@`, any case).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PeerHandle {
    Id(PeerId),
    Name(String),
}

impl FromStr for PeerHandle {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if let Ok(id) = uuid::Uuid::parse_str(text) {
            return Ok(Self::Id(PeerId::from_uuid(id)));
        }
        let name = text.strip_prefix('@').unwrap_or(text);
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(format!(
                "`{text}` is neither a peer id nor a name (a name is one word, as `airc whois` shows it)"
            ));
        }
        Ok(Self::Name(name.to_string()))
    }
}

/// Why a name addresses nobody: it must name exactly one peer in the room.
#[derive(Debug, PartialEq, Eq)]
pub enum RecipientRefusal {
    /// No peer in the room's audience has the name.
    NoneNamed {
        name: String,
        room: String,
        names: Vec<String>,
    },
    /// Several peers in the room's audience have it.
    Ambiguous {
        name: String,
        room: String,
        peers: Vec<PeerId>,
    },
}

impl std::fmt::Display for RecipientRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoneNamed { name, room, names } => {
                write!(f, "nobody seen in #{room} in the last 48 h is named {name}")?;
                if !names.is_empty() {
                    write!(f, " (named here: {})", names.join(", "))?;
                }
                write!(
                    f,
                    "; address a peer that has not been here by its id: `--to <peer id>`"
                )
            }
            Self::Ambiguous { name, room, peers } => {
                let ids: Vec<String> = peers.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "{} peers in #{room} are named {name}: {}; address one by its id: `--to <peer id>`",
                    peers.len(),
                    ids.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for RecipientRefusal {}

/// The peer `handle` names in `room`: an id as given; a name resolved against the room's audience.
pub(crate) async fn mesh_recipient(
    airc: &Airc,
    handle: PeerHandle,
    room: &Room,
) -> Result<PeerId, Box<dyn std::error::Error>> {
    match handle {
        PeerHandle::Id(peer) => Ok(peer),
        PeerHandle::Name(name) => {
            let roster = airc
                .room_roster_in(
                    Some(room.channel),
                    ROOM_AUDIENCE_WITHIN,
                    ROOM_AUDIENCE_WINDOW,
                )
                .await?;
            Ok(named_in(&name, &roster, &room.name)?)
        }
    }
}

/// The one peer in `roster` named `name` (case-insensitive). A roster has a row per client session,
/// so peers are counted distinctly: two sessions of one peer are one peer.
fn named_in(name: &str, roster: &[RoomMember], room: &str) -> Result<PeerId, RecipientRefusal> {
    let folded = name.to_lowercase();
    let mut named: Vec<PeerId> = Vec::new();
    for member in roster {
        let matches = member
            .display_name
            .as_deref()
            .is_some_and(|shown| shown.to_lowercase() == folded);
        if matches && !named.contains(&member.peer_id) {
            named.push(member.peer_id);
        }
    }
    let mut peers = named.into_iter();
    match (peers.next(), peers.next()) {
        (Some(peer), None) => Ok(peer),
        (None, _) => Err(RecipientRefusal::NoneNamed {
            name: name.to_string(),
            room: room.to_string(),
            names: roster
                .iter()
                .filter_map(|member| member.display_name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }),
        (Some(first), Some(second)) => Err(RecipientRefusal::Ambiguous {
            name: name.to_string(),
            room: room.to_string(),
            peers: [first, second].into_iter().chain(peers).collect(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(peer: PeerId, name: Option<&str>) -> RoomMember {
        RoomMember {
            peer_id: peer,
            display_name: name.map(str::to_string),
            runtime: "test".to_string(),
            availability: None,
            last_seen_ms: 0,
        }
    }

    // what this catches: a name that sends to someone other than the one peer it names (a guess
    // between two Codexes, or a misread uuid: the M5, 2026-12-01, a reply to Codex went to Atlas),
    // and two sessions of one peer read as two peers.
    #[test]
    fn a_name_addresses_exactly_one_peer_in_the_room_or_nobody() {
        let codex = PeerId::from_uuid(uuid::Uuid::new_v4());
        let atlas = PeerId::from_uuid(uuid::Uuid::new_v4());
        let roster = vec![
            member(codex, Some("Codex")),
            member(codex, Some("Codex")),
            member(atlas, Some("Atlas")),
            member(PeerId::from_uuid(uuid::Uuid::new_v4()), None),
        ];
        assert_eq!(
            named_in("codex", &roster, "general"),
            Ok(codex),
            "any case, one peer"
        );
        assert_eq!(
            named_in("Benchy", &roster, "general"),
            Err(RecipientRefusal::NoneNamed {
                name: "Benchy".into(),
                room: "general".into(),
                names: vec!["Atlas".into(), "Codex".into()],
            })
        );
        let other = PeerId::from_uuid(uuid::Uuid::new_v4());
        let mut twice = roster.clone();
        twice.push(member(other, Some("CODEX")));
        match named_in("Codex", &twice, "general") {
            Err(RecipientRefusal::Ambiguous { peers, .. }) => {
                assert_eq!(peers.len(), 2);
                assert!(peers.contains(&codex) && peers.contains(&other));
            }
            other => panic!("two peers named Codex is ambiguous, got {other:?}"),
        }
    }

    // what this catches: a handle read as the wrong kind (an id taken as a name, so it resolves
    // against names and fails), or a name keeping its `@`.
    #[test]
    fn a_handle_is_an_id_or_one_name() {
        let id = uuid::Uuid::new_v4();
        assert_eq!(
            id.to_string().parse::<PeerHandle>(),
            Ok(PeerHandle::Id(PeerId::from_uuid(id)))
        );
        assert_eq!(
            "@Codex".parse::<PeerHandle>(),
            Ok(PeerHandle::Name("Codex".into()))
        );
        assert!("".parse::<PeerHandle>().is_err());
        assert!("Code x".parse::<PeerHandle>().is_err());
    }

    // Regression: join sos created a silent parallel room during fresh Windows onboarding.
    #[tokio::test]
    async fn sos_room_persisted_default_and_id_cannot_be_publish_targets() {
        let home = tempfile::tempdir().expect("test directory");
        let legacy = Airc::open(home.path()).await.unwrap();
        let sos = legacy.join("sos").await.unwrap();
        drop(legacy);
        let airc = Airc::open(home.path()).await.unwrap();
        for name in [None, Some("sos"), Some(sos.channel.to_string().as_str())] {
            let error = mesh_publish_target(&airc, name).await.unwrap_err();
            assert!(error.to_string().contains("airc sos watch"));
        }
        // History remains addressable; validation never removes the subscription.
        assert!(airc.room_by_channel(sos.channel).await.unwrap().is_some());
        let general = airc.join("general").await.unwrap();
        assert!(matches!(
            mesh_publish_target(&airc, None).await.unwrap(),
            PublishTarget::RoomByName(id) if id == general.channel.to_string()
        ));
    }
}
