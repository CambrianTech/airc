//! `airc events ...` handlers.

use std::path::Path;

use airc_bus::DurableSink;
use airc_lib::{
    Addressed, Body, EventFilter, HeaderFilter, KindSet, Kinds, Rooms, TranscriptEvent,
    TranscriptKind,
};
use serde::Serialize;

use crate::events_cli::CliTranscriptKind;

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
    let kinds = match KindSet::new(kinds.into_iter().map(TranscriptKind::from).collect()) {
        Some(kinds) => Kinds::Only(kinds),
        None => Kinds::Every,
    };
    let filter = EventFilter::new(Rooms::Every, kinds, Addressed::Anyone)
        .with_headers(parse_header_filters(exact_headers, prefix_headers)?);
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
