//! Where a mesh send goes, resolved once: the room (a named room, or the current one; never the
//! recovery room, which `airc sos` owns), and, for an addressed send, the peer in it, named by its id
//! or by its name in that room (Joel, 2026-12-01: a name is how people and agents address each
//! other; the id stays what the wire carries).

use std::collections::{BTreeSet, HashSet};
use std::path::Path;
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

/// Who is present in a room: every peer whose presence (live state) the room holds within this
/// horizon. One horizon for breaking a name's tie by room and for the @mention audience check, so the
/// two never disagree about who is here.
pub(crate) const ROOM_AUDIENCE_WITHIN: Duration = Duration::from_secs(48 * 60 * 60);
/// Kept for the roster call's signature; presence is live state, so it bounds nothing.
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
        let name = match text.strip_prefix('@') {
            Some(name) => name,
            None => text,
        };
        if name.is_empty() || name.chars().any(char::is_whitespace) {
            return Err(format!(
                "`{text}` is neither a peer id nor a name (a name is one word, as `airc whois` shows it)"
            ));
        }
        Ok(Self::Name(name.to_string()))
    }
}

/// Why a name addresses nobody: it must name exactly one peer, or one peer present in the room.
#[derive(Debug, PartialEq, Eq)]
pub enum RecipientRefusal {
    /// No peer whose identity card this node holds has the name.
    NoneNamed {
        name: String,
        room: String,
        present: Vec<String>,
    },
    /// Several peers have it, and the room does not tell them apart (none or several are present).
    Ambiguous {
        name: String,
        room: String,
        peers: Vec<PeerId>,
    },
    /// One peer's card has it, but that peer is not in the room while peers with no published name
    /// are: the name may be one of theirs, so the one card proves nothing (the M5, 2026-12-22: the
    /// agent Cormac ran a nameless scope, and three `--to Cormac` went to an old persona card).
    Unproven {
        name: String,
        room: String,
        card: PeerId,
        nameless: Vec<PeerId>,
    },
}

impl std::fmt::Display for RecipientRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoneNamed {
                name,
                room,
                present,
            } => {
                write!(f, "no peer this node knows is named {name}")?;
                if !present.is_empty() {
                    write!(f, " (present in #{room}: {})", present.join(", "))?;
                }
                write!(f, "; `airc whois <peer id>` shows a peer's name")
            }
            Self::Ambiguous { name, room, peers } => {
                let ids: Vec<String> = peers.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "{} peers are named {name} and #{room} does not tell them apart: {}; address one by its id: `--to <peer id>`",
                    peers.len(),
                    ids.join(", ")
                )
            }
            Self::Unproven {
                name,
                room,
                card,
                nameless,
            } => {
                let ids: Vec<String> = nameless.iter().map(ToString::to_string).collect();
                write!(
                    f,
                    "the one card named {name} is {card}, which is not in #{room}, and #{room} holds peers with no published name ({}): {name} may be one of them; address the peer by its id (`--to <peer id>`), and a nameless peer publishes its name with `airc identity set --name <name>`",
                    ids.join(", ")
                )
            }
        }
    }
}

impl std::error::Error for RecipientRefusal {}

/// One peer this node holds an identity card for, by its published name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KnownName {
    pub peer: PeerId,
    pub name: String,
}

/// The peer `handle` names: an id as given; a name resolved against every identity card this node
/// holds (the peer trust store's peers), with the room's presence breaking a tie.
pub(crate) async fn mesh_recipient(
    home: &Path,
    airc: &Airc,
    handle: PeerHandle,
    room: &Room,
) -> Result<PeerId, Box<dyn std::error::Error>> {
    let name = match handle {
        PeerHandle::Id(peer) => return Ok(peer),
        PeerHandle::Name(name) => name,
    };
    let mut known = Vec::new();
    for peer in airc_lib::peer_trust_snapshot(home).await? {
        if let Some(card) = airc.peer_identity_card(peer.peer_id).await? {
            // A blank-only name is no name: it can never match, and its peer counts as nameless.
            let name = card.identity.name.trim();
            if !name.is_empty() {
                known.push(KnownName {
                    peer: peer.peer_id,
                    name: name.to_string(),
                });
            }
        }
    }
    let present = airc
        .room_roster_in(
            Some(room.channel),
            ROOM_AUDIENCE_WITHIN,
            ROOM_AUDIENCE_WINDOW,
        )
        .await?;
    Ok(resolve(&name, &known, &present, &room.name)?)
}

/// The one peer named `name` (any case): the only one with it, or, when several have it, the only
/// one of those present in the room. Two sessions of one peer are one peer.
fn resolve(
    name: &str,
    known: &[KnownName],
    present: &[RoomMember],
    room: &str,
) -> Result<PeerId, RecipientRefusal> {
    let folded = name.to_lowercase();
    let mut named: Vec<PeerId> = Vec::new();
    for entry in known {
        if entry.name.to_lowercase() == folded && !named.contains(&entry.peer) {
            named.push(entry.peer);
        }
    }
    // Keyed once: a room of hundreds is read in one pass, never rescanned per peer.
    let here_ids: HashSet<PeerId> = present.iter().map(|member| member.peer_id).collect();
    let carded: HashSet<PeerId> = known.iter().map(|entry| entry.peer).collect();
    let here = |peer: &PeerId| here_ids.contains(peer);
    match named.as_slice() {
        [] => Err(RecipientRefusal::NoneNamed {
            name: name.to_string(),
            room: room.to_string(),
            present: present
                .iter()
                .filter_map(|member| member.display_name.clone())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect(),
        }),
        [one] if here(one) => Ok(*one),
        [one] => {
            // Absent, and the room has peers whose names this node cannot read: the name is unproven.
            let mut seen: HashSet<PeerId> = HashSet::new();
            let nameless: Vec<PeerId> = present
                .iter()
                .map(|member| member.peer_id)
                .filter(|peer| !carded.contains(peer) && seen.insert(*peer))
                .collect();
            if nameless.is_empty() {
                Ok(*one)
            } else {
                Err(RecipientRefusal::Unproven {
                    name: name.to_string(),
                    room: room.to_string(),
                    card: *one,
                    nameless,
                })
            }
        }
        several => match several
            .iter()
            .filter(|peer| here(peer))
            .collect::<Vec<_>>()
            .as_slice()
        {
            [one] => Ok(**one),
            _ => Err(RecipientRefusal::Ambiguous {
                name: name.to_string(),
                room: room.to_string(),
                peers: several.to_vec(),
            }),
        },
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

    fn known(peer: PeerId, name: &str) -> KnownName {
        KnownName {
            peer,
            name: name.to_string(),
        }
    }

    // what this catches: a name that sends to someone other than the one peer it names (a guess
    // between two Codexes, or a misread uuid: the M5, 2026-12-01, a reply to Codex went to Atlas); a
    // name that fails because its peer is not beating in the room right now (live on the M5
    // 2026-12-01, 919b45ba: `--to codex` refused while Codex's card was held, since the room's
    // presence held only two peers); and two sessions of one peer read as two.
    #[test]
    fn a_name_is_resolved_from_identity_cards_and_the_room_only_breaks_a_tie() {
        let codex = PeerId::from_uuid(uuid::Uuid::new_v4());
        let atlas = PeerId::from_uuid(uuid::Uuid::new_v4());
        let cards = vec![
            known(codex, "Codex"),
            known(codex, "Codex"),
            known(atlas, "Atlas"),
        ];
        assert_eq!(
            resolve("codex", &cards, &[], "general"),
            Ok(codex),
            "one card with the name resolves, any case, present or not"
        );
        assert_eq!(
            resolve("Benchy", &cards, &[member(atlas, Some("Atlas"))], "general"),
            Err(RecipientRefusal::NoneNamed {
                name: "Benchy".into(),
                room: "general".into(),
                present: vec!["Atlas".into()],
            })
        );
        let other = PeerId::from_uuid(uuid::Uuid::new_v4());
        let mut two = cards.clone();
        two.push(known(other, "CODEX"));
        assert_eq!(
            resolve("Codex", &two, &[member(other, Some("CODEX"))], "general"),
            Ok(other),
            "of two Codexes, the one present in the room"
        );
        match resolve("Codex", &two, &[], "general") {
            Err(RecipientRefusal::Ambiguous { peers, .. }) => {
                assert_eq!(peers.len(), 2);
                assert!(peers.contains(&codex) && peers.contains(&other));
            }
            other => panic!("two Codexes, neither present, is ambiguous, got {other:?}"),
        }
    }

    // what this catches (the M5, 2026-12-22): a name resolved to the one card that has it while that
    // peer is absent and a nameless peer is present. The agent Cormac ran an unnamed scope, the only
    // card named Cormac was an old persona's, and three sends went there unread. Absent with no
    // nameless peer present still resolves (Codex's card held, 919b45ba), as does a present one.
    #[test]
    fn a_lone_absent_card_is_unproven_while_a_nameless_peer_is_present() {
        let persona = PeerId::from_uuid(uuid::Uuid::new_v4());
        let agent = PeerId::from_uuid(uuid::Uuid::new_v4());
        let atlas = PeerId::from_uuid(uuid::Uuid::new_v4());
        let cards = vec![known(persona, "Cormac"), known(atlas, "Atlas")];
        let room = [member(atlas, Some("Atlas")), member(agent, None)];
        assert_eq!(
            resolve("Cormac", &cards, &room, "continuum"),
            Err(RecipientRefusal::Unproven {
                name: "Cormac".into(),
                room: "continuum".into(),
                card: persona,
                nameless: vec![agent],
            })
        );
        assert_eq!(
            resolve("Cormac", &cards, &room[..1], "continuum"),
            Ok(persona),
            "no nameless peer present"
        );
        let with_persona = [member(persona, Some("Cormac")), member(agent, None)];
        assert_eq!(
            resolve("Cormac", &cards, &with_persona, "continuum"),
            Ok(persona),
            "the card's peer is present"
        );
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
