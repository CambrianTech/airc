//! The adapter's one listener: where it is bound, and accepting peers on it.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::connection::handle_server_connection;
use super::inner::Inner;
use super::{LanTcpAdapter, LanTcpError};

impl LanTcpAdapter {
    /// Where this adapter accepts peers, or `None` while nothing is bound.
    pub async fn bound_addr(&self) -> Option<SocketAddr> {
        *self.inner.bound.lock().await
    }

    /// Bind a TCP listener and accept incoming connections. The returned address is the one
    /// actually bound (the OS assigns the port when `bind_addr.port() == 0`).
    ///
    /// Returns once the listener is bound, not once a peer has connected: callers await delivery
    /// via `subscribe`.
    pub async fn listen(&self, bind_addr: SocketAddr) -> Result<SocketAddr, LanTcpError> {
        // Held across the bind, so a failed bind leaves nothing recorded and a retry can follow.
        let mut bound = self.inner.bound.lock().await;
        if bound.is_some() {
            return Err(LanTcpError::AlreadyListening);
        }
        let listener = TcpListener::bind(bind_addr).await?;
        let actual = listener.local_addr()?;
        *bound = Some(actual);
        drop(bound);

        let inner = self.inner.clone();
        tokio::spawn(async move {
            accept_peers(&listener, &inner).await;
            // The socket failed: nothing accepts here any more, so the next caller may bind again.
            *inner.bound.lock().await = None;
        });
        Ok(actual)
    }
}

/// Accept until the listening socket fails; each peer gets its own connection task.
async fn accept_peers(listener: &TcpListener, inner: &Arc<Inner>) {
    while let Ok((tcp_stream, peer_addr)) = listener.accept().await {
        let inner = inner.clone();
        let acceptor = TlsAcceptor::from(inner.server_config.clone());
        tokio::spawn(async move {
            // A rejected handshake (an unenrolled client certificate) was already refused by the
            // pinned verifier. The source address teaches an authenticated peer's real IP (#9).
            if let Ok(tls_stream) = acceptor.accept(tcp_stream).await {
                let _ = handle_server_connection(inner, tls_stream, peer_addr).await;
            }
        });
    }
}
