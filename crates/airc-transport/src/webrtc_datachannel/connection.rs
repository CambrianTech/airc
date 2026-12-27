//! Where every airc peer connection starts.

use std::net::ToSocketAddrs;
use std::sync::Arc;

use webrtc::peer_connection::PeerConnectionBuilder;
use webrtc::runtime::TokioRuntime;

/// A builder for a connection that ends when its last owner drops it.
///
/// webrtc stops a dropped connection's event loop only when that loop runs on the shared reactor
/// thread; on the general runtime a connection dropped without `close()` (every handshake that
/// returns an error or is cancelled) leaves its loop and sockets running for good. Event handlers
/// run on that thread, so a handler must not block or `close()` its own connection.
pub fn peer_connection_builder<A: ToSocketAddrs>() -> PeerConnectionBuilder<A> {
    PeerConnectionBuilder::new()
        .with_runtime(Arc::new(TokioRuntime))
        .with_dedicated_reactor_thread(true)
}
