#!/bin/sh
# Route through this home's router, join the lab account (same git email on both nodes = one account,
# as gh login is on real machines), then join the room and stay up.
set -eu
# A home node routes through its NAT router; the public node (no ROUTER) sits on the WAN directly.
if [ -n "${ROUTER:-}" ]; then ip route replace default via "$ROUTER"; fi
git config --global user.email "nat-lab@airc.test"
ln -sf /opt/airc/airc-linux /usr/local/bin/airc
cd /root
airc join --ensure
airc join nat-lab
echo "node up: $(airc whois 2>&1 | head -3 | tr '\n' ' ')"
exec sleep infinity
