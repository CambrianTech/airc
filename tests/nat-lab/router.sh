#!/bin/sh
# NAT_MODE=cone: MASQUERADE keeps a flow's mapping for every destination (endpoint-independent
# mapping, port-restricted filtering): the usual home router, punchable when both sides send.
# NAT_MODE=symmetric: --random-fully gives every destination its own mapping: not punchable.
set -eu
wan=$(ip -o -4 addr show | awk '/ 10\.99\./ {print $2}')
case "$NAT_MODE" in
  cone) iptables -t nat -A POSTROUTING -o "$wan" -j MASQUERADE ;;
  symmetric) iptables -t nat -A POSTROUTING -o "$wan" -j MASQUERADE --random-fully ;;
  *) echo "NAT_MODE must be cone or symmetric, got $NAT_MODE" >&2; exit 2 ;;
esac
# A home router's own firewall: unsolicited WAN traffic to the router itself is dropped before
# conntrack confirms it. Without this, a peer's early check is recorded as a flow, and the router
# then re-maps our own reply to a different public port (the clash breaks every punch).
iptables -A INPUT -i "$wan" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
iptables -A INPUT -i "$wan" -j DROP
iptables -A FORWARD -i "$wan" -m conntrack --ctstate ESTABLISHED,RELATED -j ACCEPT
iptables -A FORWARD -o "$wan" -j ACCEPT
iptables -A FORWARD -i "$wan" -j DROP
echo "router up: wan=$wan mode=$NAT_MODE"
exec sleep infinity
