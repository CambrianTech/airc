//! The gist contract: the account's gists as a rendezvous, never a runtime transport. They
//! carry signed connection metadata so peers can move onto admitted live routes (local-fs,
//! LAN/Tailscale TCP, relay, Reticulum, UDP, WebRTC); never sustained chat or event frames.

mod client;
mod error;
#[cfg(any(test, feature = "test-fixtures"))]
mod memory;
pub mod parts;

pub use client::{DescribedGist, GistClient, GistComment, GistRead};
pub use error::GistError;
#[cfg(any(test, feature = "test-fixtures"))]
pub use memory::{MemoryGists, WriteRefusal};
