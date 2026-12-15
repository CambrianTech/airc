#!/bin/sh
# Two homes, two NATs, one airc account: prove a message crosses only by the hole-punched datachannel.
#   tests/nat-lab/run.sh cone        both homes behind punchable NATs: delivery must be ACKED over a datachannel
#   tests/nat-lab/run.sh symmetric   home B behind a symmetric NAT: both sides must report ICE failed and
#                                    nothing may be acked (no false delivery)
# Needs the Linux airc binary in the docker volume airc-lab-target (see README.md). The mode is exported for
# every compose call: compose recreates a router whose environment differs, and a router recreated without it
# silently comes back as cone (measured 2026-12-15: two "symmetric" runs were cone-to-cone).
set -eu
cd "$(dirname "$0")"
case "${1:-}" in
  cone) export NAT_MODE_A=cone NAT_MODE_B=cone ;;
  symmetric) export NAT_MODE_A=cone NAT_MODE_B=symmetric ;;
  *) echo "usage: $0 cone|symmetric" >&2; exit 2 ;;
esac
mode_of() { docker logs "airc-nat-lab-router_$1-1" 2>&1 | sed -n 's/.*mode=\([a-z]*\).*/\1/p' | tail -1; }
node_log() { docker compose exec -T "node_$1" sh -c 'cat /root/.airc/airc-daemon.log'; }

docker compose --profile peers down -v >/dev/null 2>&1 || true
docker compose up -d --build router_a router_b stun >/dev/null
docker compose --profile peers up -d --build node_a node_b >/dev/null
[ "$(mode_of a)" = "$NAT_MODE_A" ] && [ "$(mode_of b)" = "$NAT_MODE_B" ] || { echo "FAIL: routers are $(mode_of a)/$(mode_of b), wanted $NAT_MODE_A/$NAT_MODE_B" >&2; exit 1; }
start=$(date +%s)

# Wait for the handshake's verdict: a punched channel carries a message and its ack back, or ICE fails.
while :; do
  elapsed=$(( $(date +%s) - start ))
  if node_log a | grep -q 'webrtc ICE failed' && node_log b | grep -q 'webrtc ICE failed'; then verdict=failed; break; fi
  receipt=$(docker compose exec -T node_a airc msg "nat-lab $1 probe at ${elapsed}s" 2>&1)
  if echo "$receipt" | grep -q 'datachannel'; then verdict=open; break; fi
  # The handshake is bounded by the registry cadence (offer pickup up to 120 s) plus ICE's own failure bound.
  [ "$elapsed" -lt 420 ] || { echo "FAIL: no verdict after ${elapsed}s"; exit 1; }
  sleep 10
done
sleep 5
delivery=$(docker compose exec -T node_a airc transport health 2>&1 | grep 'delivery truth')
echo "verdict=$verdict after ${elapsed}s"; echo "receipt: ${receipt:-}"; echo "$delivery"
case "$1:$verdict" in
  cone:open) echo "$delivery" | grep -q 'acked)' && echo PASS && exit 0 ;;
  symmetric:failed) echo "$delivery" | grep -q 'ledger EMPTY' && echo PASS && exit 0 ;;
esac
echo FAIL; exit 1
