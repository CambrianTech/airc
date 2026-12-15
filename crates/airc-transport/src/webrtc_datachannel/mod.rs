//! WebRTC datachannel transport adapter.
//!
//! WebRTC signaling travels as signed AIRC events using
//! `airc_protocol::WebRtcSignal`. Once the selected signaling route
//! has established a datachannel, this adapter carries realtime AIRC
//! event frames over that channel. Audio/video media is out of scope.

mod adapter;
mod error;
mod runtime;

pub use adapter::WebRtcDataChannelAdapter;
pub use error::WebRtcDataChannelError;
pub use runtime::airc_webrtc_runtime;

#[cfg(test)]
mod tests;
