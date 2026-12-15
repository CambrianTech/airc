//! The one WebRTC runtime airc gives every peer connection: tokio, with datagram sockets that
//! read past an ICMP report instead of ending.
//!
//! A UDP read has no connection to reset. "Connection reset" on one only reports an ICMP
//! port-unreachable for an EARLIER send (Windows delivers it as WSAECONNRESET; Linux as
//! ECONNREFUSED on a connected socket). webrtc 0.20.0-alpha.1's driver returns on any read error
//! (peer_connection/driver.rs, "TODO: better handling on socket recv error #777"), so the first
//! check sent to a vanished peer stopped the connection's event loop and its timers: ICE never
//! reported Failed and a handshake waiting on that verdict waited forever. Measured on Windows CI
//! (#1734): Connecting at 0.9 ms, no further state in 120 s; macOS reports Failed at 30 s.

use std::fmt;
use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use webrtc::runtime::{AsyncUdpSocket, JoinHandle, Runtime, TokioRuntime};

/// The runtime to build every airc peer connection with.
pub fn airc_webrtc_runtime() -> Arc<dyn Runtime> {
    Arc::new(DatagramRuntime {
        inner: Arc::new(TokioRuntime),
    })
}

/// A runtime whose UDP sockets are [`DatagramSocket`]s; everything else is the inner runtime's.
struct DatagramRuntime {
    inner: Arc<dyn Runtime>,
}

impl fmt::Debug for DatagramRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatagramRuntime")
            .field("inner", &self.inner)
            .finish()
    }
}

impl Runtime for DatagramRuntime {
    fn spawn(&self, future: Pin<Box<dyn Future<Output = ()> + Send>>) -> JoinHandle {
        self.inner.spawn(future)
    }

    fn wrap_udp_socket(&self, socket: std::net::UdpSocket) -> io::Result<Arc<dyn AsyncUdpSocket>> {
        Ok(Arc::new(DatagramSocket {
            inner: self.inner.wrap_udp_socket(socket)?,
        }))
    }
}

/// A UDP socket whose read reports only datagrams and real socket failures.
struct DatagramSocket {
    inner: Arc<dyn AsyncUdpSocket>,
}

impl fmt::Debug for DatagramSocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DatagramSocket")
            .field("inner", &self.inner)
            .finish()
    }
}

/// An ICMP report about an earlier send, surfaced on a later read; never a failure of this socket.
fn is_icmp_report(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused
    )
}

impl AsyncUdpSocket for DatagramSocket {
    fn send_to<'a>(
        &'a self,
        buf: &'a [u8],
        target: SocketAddr,
    ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'a>> {
        self.inner.send_to(buf, target)
    }

    fn recv_from<'a>(
        &'a self,
        buf: &'a mut [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<(usize, SocketAddr)>> + Send + 'a>> {
        Box::pin(async move {
            loop {
                match self.inner.recv_from(buf).await {
                    Err(error) if is_icmp_report(&error) => continue,
                    other => return other,
                }
            }
        })
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.inner.local_addr()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;

    #[derive(Debug)]
    struct Scripted {
        reads: Mutex<VecDeque<io::Result<(usize, SocketAddr)>>>,
    }

    impl AsyncUdpSocket for Scripted {
        fn send_to<'a>(
            &'a self,
            buf: &'a [u8],
            _target: SocketAddr,
        ) -> Pin<Box<dyn Future<Output = io::Result<usize>> + Send + 'a>> {
            let sent = buf.len();
            Box::pin(async move { Ok(sent) })
        }

        fn recv_from<'a>(
            &'a self,
            _buf: &'a mut [u8],
        ) -> Pin<Box<dyn Future<Output = io::Result<(usize, SocketAddr)>> + Send + 'a>> {
            let next = self
                .reads
                .lock()
                .expect("script lock")
                .pop_front()
                .expect("a scripted read");
            Box::pin(async move { next })
        }

        fn local_addr(&self) -> io::Result<SocketAddr> {
            Ok(SocketAddr::from(([127, 0, 0, 1], 0)))
        }
    }

    fn socket(reads: Vec<io::Result<(usize, SocketAddr)>>) -> DatagramSocket {
        DatagramSocket {
            inner: Arc::new(Scripted {
                reads: Mutex::new(reads.into()),
            }),
        }
    }

    // what this catches: the Windows hang in #1734. An ICMP report (WSAECONNRESET) on a read must
    // not end the socket's reads, or the webrtc driver returns and ICE never reports Failed.
    #[tokio::test]
    async fn a_read_skips_icmp_reports_and_returns_the_next_datagram() {
        let from = SocketAddr::from(([10, 0, 0, 1], 4242));
        let datagram = socket(vec![
            Err(io::Error::from(io::ErrorKind::ConnectionReset)),
            Err(io::Error::from(io::ErrorKind::ConnectionRefused)),
            Ok((7, from)),
        ]);
        let mut buf = [0u8; 16];
        assert_eq!(
            datagram.recv_from(&mut buf).await.expect("datagram"),
            (7, from)
        );
    }

    // what this catches: hiding a real socket failure behind the ICMP rule.
    #[tokio::test]
    async fn a_real_socket_failure_still_ends_the_read() {
        let datagram = socket(vec![Err(io::Error::from(io::ErrorKind::PermissionDenied))]);
        let mut buf = [0u8; 16];
        let error = datagram.recv_from(&mut buf).await.expect_err("failure");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
    }
}
