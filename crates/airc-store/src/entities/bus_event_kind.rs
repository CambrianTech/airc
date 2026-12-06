//! Typed `Kind` for the `bus_events` table.
//!
//! A SeaORM ActiveEnum backed by TEXT so it is stored identically to the old
//! snake_case strings — no data migration needed, only a compile-time type
//! change that makes routing errors catchable at build rather than runtime.

use sea_orm::entity::prelude::*;

/// The kind of an `airc_bus::Envelope` row in `bus_events`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, EnumIter, DeriveActiveEnum,
)]
#[sea_orm(rs_type = "String", db_type = "Text")]
pub enum BusEventKind {
    #[sea_orm(string_value = "message")]
    Message,

    #[sea_orm(string_value = "event")]
    Event,

    #[sea_orm(string_value = "command")]
    Command,

    #[sea_orm(string_value = "command_result")]
    CommandResult,

    #[sea_orm(string_value = "signal")]
    Signal,

    #[sea_orm(string_value = "stream_chunk")]
    StreamChunk,

    #[sea_orm(string_value = "control")]
    Control,
}

impl BusEventKind {
    /// All valid kind values for exhaustive iteration.
    pub const ALL: [Self; 7] = [
        Self::Message,
        Self::Event,
        Self::Command,
        Self::CommandResult,
        Self::Signal,
        Self::StreamChunk,
        Self::Control,
    ];

    /// Convert to the matching `airc_bus::Kind` variant.
    pub fn to_kind(self) -> airc_bus::Kind {
        match self {
            BusEventKind::Message => airc_bus::Kind::Message,
            BusEventKind::Event => airc_bus::Kind::Event,
            BusEventKind::Command => airc_bus::Kind::Command,
            BusEventKind::CommandResult => airc_bus::Kind::CommandResult,
            BusEventKind::Signal => airc_bus::Kind::Signal,
            BusEventKind::StreamChunk => airc_bus::Kind::StreamChunk,
            BusEventKind::Control => airc_bus::Kind::Control,
        }
    }

    /// Construct from an `airc_bus::Kind` variant.
    pub fn from_kind(kind: &airc_bus::Kind) -> Self {
        match kind {
            airc_bus::Kind::Message => BusEventKind::Message,
            airc_bus::Kind::Event => BusEventKind::Event,
            airc_bus::Kind::Command => BusEventKind::Command,
            airc_bus::Kind::CommandResult => BusEventKind::CommandResult,
            airc_bus::Kind::Signal => BusEventKind::Signal,
            airc_bus::Kind::StreamChunk => BusEventKind::StreamChunk,
            airc_bus::Kind::Control => BusEventKind::Control,
            // Unknown kinds are stored as `control` in the ORM — the tag is
            // preserved on the wire path (codec.rs kind_to_fb transmute) but
            // lost in persistent storage where ActiveEnum requires fixed strings.
            airc_bus::Kind::Unknown(_) => BusEventKind::Control,
        }
    }

    /// Convert from an `airc_bus::Kind` to the matching text.
    pub fn as_str(&self) -> &'static str {
        match self {
            BusEventKind::Message => "message",
            BusEventKind::Event => "event",
            BusEventKind::Command => "command",
            BusEventKind::CommandResult => "command_result",
            BusEventKind::Signal => "signal",
            BusEventKind::StreamChunk => "stream_chunk",
            BusEventKind::Control => "control",
        }
    }

    /// Parse from the snake_case text representation.
    pub fn from_str(s: &str) -> Result<Self, &'static str> {
        Ok(match s {
            "message" => BusEventKind::Message,
            "event" => BusEventKind::Event,
            "command" => BusEventKind::Command,
            "command_result" => BusEventKind::CommandResult,
            "signal" => BusEventKind::Signal,
            "stream_chunk" => BusEventKind::StreamChunk,
            "control" => BusEventKind::Control,
            _ => return Err("unknown kind text"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_variants_have_text() {
        for variant in BusEventKind::ALL {
            let text = variant.as_str();
            assert!(BusEventKind::from_str(text).is_ok(), "text '{text}' should parse back");
        }
    }

    #[test]
    fn from_kind_matches_all_kinds() {
        let kinds = [
            airc_bus::Kind::Message,
            airc_bus::Kind::Event,
            airc_bus::Kind::Command,
            airc_bus::Kind::CommandResult,
            airc_bus::Kind::Signal,
            airc_bus::Kind::StreamChunk,
            airc_bus::Kind::Control,
        ];
        for kind in &kinds {
            let bus = BusEventKind::from_kind(kind);
            assert_eq!(bus.to_kind(), *kind, "round-trip through BusEventKind should preserve the original Kind");
        }
    }

    #[test]
    fn to_kind_from_text_round_trip() {
        let kinds = [
            airc_bus::Kind::Message,
            airc_bus::Kind::Event,
            airc_bus::Kind::Command,
            airc_bus::Kind::CommandResult,
            airc_bus::Kind::Signal,
            airc_bus::Kind::StreamChunk,
            airc_bus::Kind::Control,
        ];
        for kind in &kinds {
            let text = match kind {
                airc_bus::Kind::Message => "message",
                airc_bus::Kind::Event => "event",
                airc_bus::Kind::Command => "command",
                airc_bus::Kind::CommandResult => "command_result",
                airc_bus::Kind::Signal => "signal",
                airc_bus::Kind::StreamChunk => "stream_chunk",
                airc_bus::Kind::Control => "control",
                // Unknown kinds don't have a fixed text mapping in the ORM;
                // skip them for this round-trip test (they're handled separately).
                airc_bus::Kind::Unknown(_) => continue,
            };
            let parsed = BusEventKind::from_str(text).unwrap();
                        assert_eq!(parsed.to_kind(), *kind);
        }
    }

    #[test]
    fn unknown_text_returns_error() {
        assert!(BusEventKind::from_str("nonexistent").is_err());
    }
}
