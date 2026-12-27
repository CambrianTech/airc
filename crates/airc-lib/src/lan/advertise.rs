//! The addresses this node advertises for its one LAN listener: bound once, then kept in step with the
//! networks the machine is on.

use std::net::{Ipv4Addr, SocketAddr};

use super::{
    admissible_advertise_ip, lan_advertise_rejection, stable_lan_port,
    tailscale_advertise_rejection,
};
use crate::error::AircError;
use crate::route::{RouteEndpoint, TransportHealthSample, TransportKind};
use crate::Airc;

impl Airc {
    /// Bind ONE all-interfaces LAN listener and advertise it under every
    /// dialable address this host owns (its LAN IP and/or its Tailscale
    /// IP). The adapter supports a single bound listener, so we bind
    /// `0.0.0.0:0` once — a wildcard socket accepts on EVERY interface,
    /// meaning the same port is reachable via the `192.168.x` LAN address
    /// AND the `100.x` Tailscale address. We then publish BOTH endpoints.
    ///
    /// This realizes the connection ladder (lowest common denominator
    /// first): a same-subnet peer dials the LAN address directly — no
    /// Tailscale hop — and only a cross-network / firewalled peer falls
    /// through to the `100.x` address that traverses NAT. The dialer
    /// already tries endpoints in `RouteEndpointKind` order (LanTcp before
    /// TailscaleTcp) and breaks on first success, so advertising both is
    /// all that's needed for "Tailscale only if we leave the LAN".
    ///
    /// Returns the endpoints actually advertised (for the caller to log).
    /// Unlike [`Airc::listen_lan`], this never advertises the wildcard
    /// `0.0.0.0` bind address — peers receive only dialable specific IPs.
    pub async fn listen_lan_advertising(
        &self,
        lan_ip: Option<Ipv4Addr>,
        tailscale_ip: Option<Ipv4Addr>,
    ) -> Result<Vec<RouteEndpoint>, AircError> {
        let port = self.bind_listener(Ipv4Addr::UNSPECIFIED).await?;
        self.advertise(Some(port), lan_ip, tailscale_ip).await?;
        self.lan_rungs()
    }

    /// Exercise advertisement and stable-port behavior without exposing a
    /// test executable to the LAN. Advertised addresses remain caller supplied;
    /// only the actual listener is constrained to loopback.
    #[doc(hidden)]
    pub async fn listen_lan_advertising_for_test(
        &self,
        lan_ip: Option<Ipv4Addr>,
        tailscale_ip: Option<Ipv4Addr>,
    ) -> Result<Vec<RouteEndpoint>, AircError> {
        let port = self.bind_listener(Ipv4Addr::LOCALHOST).await?;
        self.advertise(Some(port), lan_ip, tailscale_ip).await?;
        self.lan_rungs()
    }

    /// Put what this node advertises in step with the networks the machine is on now (it roamed, its
    /// DHCP lease or router changed, Tailscale was toggled). A moved address keeps the bound port: the
    /// wildcard listener accepts on every interface, and rebinding would sever live connections. With
    /// no listener (none was ever bound, or its socket failed) one is bound if there is an address to
    /// reach it at, and otherwise nothing is advertised.
    ///
    /// Returns whether the advertised set changed, so the caller republishes its card only then.
    pub async fn refresh_advertised_endpoints(
        &self,
        lan_ip: Option<Ipv4Addr>,
        tailscale_ip: Option<Ipv4Addr>,
    ) -> Result<bool, AircError> {
        self.refresh_advertised_on(Ipv4Addr::UNSPECIFIED, lan_ip, tailscale_ip)
            .await
    }

    pub(super) async fn refresh_advertised_on(
        &self,
        bind_ip: Ipv4Addr,
        lan_ip: Option<Ipv4Addr>,
        tailscale_ip: Option<Ipv4Addr>,
    ) -> Result<bool, AircError> {
        // Asked of the listener itself: a machine between networks advertises nothing while still bound.
        let bound = self.lan_adapter().await?.bound_addr().await;
        let port = match bound {
            Some(addr) => Some(addr.port()),
            None if lan_ip.or(tailscale_ip).is_some() => Some(self.bind_listener(bind_ip).await?),
            None => None,
        };
        self.advertise(port, lan_ip, tailscale_ip).await
    }

    /// Bind this node's one listener and return its port: the one derived from its identity, so the
    /// addresses peers hold for it survive a restart (#8).
    async fn bind_listener(&self, bind_ip: Ipv4Addr) -> Result<u16, AircError> {
        let adapter = self.lan_adapter().await?;
        self.ensure_lan_subscriber().await?;
        let preferred = stable_lan_port(self.inner.identity.peer_id);
        let actual = self
            .bind_preferred_or_ephemeral(&adapter, bind_ip, preferred)
            .await?;
        self.upsert_transport_health(TransportHealthSample::healthy_direct(TransportKind::LanTcp))?;
        Ok(actual.port())
    }

    /// Make the LAN and Tailscale rungs exactly what `port` and the two addresses allow, whatever was
    /// advertised before: a rung with no port, no address, or an address that must never be advertised
    /// (a bridge, a known peer's own) is withdrawn. Returns whether either moved.
    async fn advertise(
        &self,
        port: Option<u16>,
        lan_ip: Option<Ipv4Addr>,
        tailscale_ip: Option<Ipv4Addr>,
    ) -> Result<bool, AircError> {
        let before = self.lan_rungs()?;
        let known = self.known_other_peer_addrs().await?;
        let dialable = |rung, ip, rejection: fn(Ipv4Addr) -> Option<&'static str>| {
            let port = port?;
            let ip = admissible_advertise_ip(rung, ip, port, &known, rejection)?;
            Some(SocketAddr::from((ip, port)))
        };
        match dialable("LAN", lan_ip, lan_advertise_rejection) {
            Some(addr) => self.upsert_route_endpoint(RouteEndpoint::LanTcp { addr })?,
            None => self.inner.route_endpoints.remove_lan(),
        }
        match dialable("Tailscale", tailscale_ip, tailscale_advertise_rejection) {
            Some(addr) => self.upsert_route_endpoint(RouteEndpoint::TailscaleTcp { addr })?,
            None => self.inner.route_endpoints.remove_tailscale(),
        }
        Ok(self.lan_rungs()? != before)
    }

    /// The advertised endpoints this module owns, in the order peers dial them.
    fn lan_rungs(&self) -> Result<Vec<RouteEndpoint>, AircError> {
        let mut rungs = self.route_endpoints()?;
        rungs.retain(|endpoint| {
            matches!(
                endpoint,
                RouteEndpoint::LanTcp { .. } | RouteEndpoint::TailscaleTcp { .. }
            )
        });
        Ok(rungs)
    }
}
