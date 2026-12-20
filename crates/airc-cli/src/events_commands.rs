//! `airc events ...` handlers.

use std::path::Path;

use airc_bus::DurableSink;
use airc_lib::{Body, EventFilter, HeaderFilter, TranscriptEvent, TranscriptKind};
use serde::Serialize;

use crate::events_cli::{CliTranscriptKind, EventsAction};

/// `airc events <action>`.
pub async fn run(home: &Path, action: EventsAction) -> Result<(), Box<dyn std::error::Error>> {
    match action {
        EventsAction::Contains { event_id, json } => run_contains(home, event_id, json).await,
        EventsAction::Backfill {
            peer,
            room,
            since_ms,
            json,
        } => run_backfill(home, peer, &room, since_ms, json).await,
        EventsAction::List {
            kind,
            header,
            header_prefix,
            limit,
            json,
        } => run_list(home, kind, header, header_prefix, limit, json).await,
    }
}

/// The daemon's adapter from its IPC surface to the routed forwarder's
/// recovery owner.
pub struct ForwarderRepair(pub airc_lib::RoutedForwarder);

#[async_trait::async_trait]
impl airc_daemon::BackfillRepair for ForwarderRepair {
    async fn reopen(
        &self,
        request: airc_ipc::ReopenBackfillRequest,
    ) -> Result<airc_ipc::ReopenBackfillResponse, String> {
        use airc_ipc::ReopenBackfillResponse as Standing;
        use airc_lib::backfill::BackfillReopen;
        let standing = self
            .0
            .reopen_backfill(request.peer_id, request.channel, request.since_ms)
            .await
            .map_err(|error| error.to_string())?;
        Ok(match standing {
            BackfillReopen::Reopened { holes } => Standing::Reopened {
                holes: holes as u64,
            },
            BackfillReopen::Queued { link } => Standing::Queued { link },
            BackfillReopen::NoCoverage => Standing::NoCoverage,
            BackfillReopen::UnknownRoom => Standing::UnknownRoom,
            BackfillReopen::NoHistory => Standing::NoHistory,
            BackfillReopen::HistoryReplaced => Standing::HistoryReplaced,
        })
    }
}

/// Hand a reopen request to the daemon. Nothing is fetched here.
async fn run_backfill(
    home: &Path,
    peer: uuid::Uuid,
    room: &str,
    since_ms: Option<u64>,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let airc = crate::commands::attached_airc(home).await?;
    let channel = airc
        .room_by_name_or_channel(room, "backfill")
        .await?
        .channel;
    let standing = airc_ipc::DaemonClient::new(crate::cli::default_socket_path_in(home))
        .reopen_backfill(airc_ipc::ReopenBackfillRequest {
            peer_id: airc_core::PeerId::from_uuid(peer),
            channel,
            since_ms,
        })
        .await?;
    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "schema_version": 1,
                "peer": peer,
                "channel": channel,
                "since_ms": since_ms,
                "result": standing,
            })
        );
        return Ok(());
    }
    use airc_ipc::ReopenBackfillResponse as Standing;
    match standing {
        Standing::Reopened { holes } => {
            println!("backfill of {room} from {peer}: stored; {holes} stretch(es) still to walk")
        }
        Standing::Queued { link: true } => println!(
            "backfill of {room} from {peer}: queued with the peer's recovery owner, not yet stored (a daemon restart before then loses it); repeat until it answers stored"
        ),
        Standing::Queued { link: false } => println!(
            "backfill of {room} from {peer}: queued, NOT stored; there is no route to the peer now and a daemon restart before one exists loses this request: repeat it until it answers stored"
        ),
        Standing::NoCoverage => {
            println!("backfill of {room} from {peer}: nothing recorded for that peer and room")
        }
        Standing::UnknownRoom => {
            println!("backfill of {room} from {peer}: the daemon is not bound to that room")
        }
        Standing::NoHistory => {
            println!("backfill of {room} from {peer}: the daemon has no recovery owner")
        }
        Standing::HistoryReplaced => println!(
            "backfill of {room} from {peer}: NOT applied; the peer replaced its history since the last repair of this room, which was voided with it. The record restarted as a first contact of the new history: repeat this command to repair that one"
        ),
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct EventsListJson<'a> {
    count: usize,
    events: &'a [TranscriptEvent],
}

pub async fn run_contains(
    home: &Path,
    event_id: uuid::Uuid,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let database = airc_lib::machine_account_home(home).join("events.sqlite");
    let store = airc_store::SqliteDurableSink::open_read_only_path(&database).await?;
    let present = store
        .contains(airc_core::EventId::from_uuid(event_id))
        .await?;
    if as_json {
        println!(
            "{}",
            serde_json::json!({
                "schema_version": 1,
                "event_id": event_id,
                "database": database,
                "present": present,
            })
        );
    } else {
        println!(
            "event {event_id}: present={present} ({})",
            database.display()
        );
    }
    Ok(())
}

pub async fn run_list(
    home: &Path,
    kinds: Vec<CliTranscriptKind>,
    exact_headers: Vec<String>,
    prefix_headers: Vec<String>,
    limit: usize,
    as_json: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let airc = crate::commands::attached_airc(home).await?;
    let filter = EventFilter {
        kinds: kinds.into_iter().map(TranscriptKind::from).collect(),
        headers_filter: parse_header_filters(exact_headers, prefix_headers)?,
        ..EventFilter::default()
    };
    let events = airc.page_recent_subscribed_filtered(filter, limit).await?;
    if as_json {
        print_events_json(&events)?;
    } else {
        print_events(&events);
    }
    Ok(())
}

fn print_events_json(events: &[TranscriptEvent]) -> Result<(), serde_json::Error> {
    println!(
        "{}",
        serde_json::to_string_pretty(&EventsListJson {
            count: events.len(),
            events,
        })?
    );
    Ok(())
}

fn print_events(events: &[TranscriptEvent]) {
    if events.is_empty() {
        println!("(no matching events)");
        return;
    }

    println!("events: {}", events.len());
    for event in events {
        let body = event
            .body
            .as_ref()
            .map(format_body)
            .unwrap_or_else(|| "<empty body>".to_string());
        println!(
            "{event_id}  {kind:?}  room={room}  peer={peer}  lamport={lamport}  body={body}",
            event_id = event.event_id,
            kind = event.kind,
            room = event.room_id,
            peer = event.peer_id,
            lamport = event.lamport,
        );
    }
}

fn format_body(body: &Body) -> String {
    if let Some(text) = body.as_text() {
        return text.to_string();
    }
    match body {
        Body::Json(value) => value.to_string(),
        Body::Binary(bytes) => format!("<binary {} bytes>", bytes.len()),
    }
}

fn parse_header_filters(
    exact: Vec<String>,
    prefix: Vec<String>,
) -> Result<HeaderFilter, Box<dyn std::error::Error>> {
    let mut filters = Vec::new();
    for item in exact {
        let (key, value) = split_header_filter(&item)?;
        filters.push(HeaderFilter::Exact { key, value });
    }
    for item in prefix {
        let (key, value_prefix) = split_header_filter(&item)?;
        filters.push(HeaderFilter::Prefix { key, value_prefix });
    }
    Ok(match filters.len() {
        0 => HeaderFilter::Any,
        1 => filters.remove(0),
        _ => HeaderFilter::All(filters),
    })
}

fn split_header_filter(input: &str) -> Result<(String, String), Box<dyn std::error::Error>> {
    let (key, value) = input
        .split_once('=')
        .ok_or_else(|| format!("header filter {input:?} must be KEY=VALUE"))?;
    let key = key.trim();
    if key.is_empty() {
        return Err(format!("header filter {input:?} has empty key").into());
    }
    Ok((key.to_string(), value.to_string()))
}

impl From<CliTranscriptKind> for TranscriptKind {
    fn from(value: CliTranscriptKind) -> Self {
        match value {
            CliTranscriptKind::Message => Self::Message,
            CliTranscriptKind::Attachment => Self::Attachment,
            CliTranscriptKind::Receipt => Self::Receipt,
            CliTranscriptKind::Presence => Self::Presence,
            CliTranscriptKind::SessionControl => Self::SessionControl,
            CliTranscriptKind::System => Self::System,
        }
    }
}
