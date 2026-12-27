# NAT lab

Two homes in two cities on one machine: each airc node sits on its own LAN behind its own Linux NAT
router (with a home router's firewall), the routers and a STUN server share a WAN, and the LANs cannot
reach each other. A shared folder (`AIRC_RENDEZVOUS_DIR`) plays the account gist: it carries only the
connection setup, so a message can cross only through the hole punched in both NATs.

Build the Linux binary into the volume once (and after every change you want to test):

    docker run --rm -v "$PWD":/src:ro -v airc-lab-cargo:/usr/local/cargo/registry \
      -v airc-lab-target:/target -e CARGO_TARGET_DIR=/target -w /src rust:1-bookworm \
      sh -c 'cargo build --release -p airc-cli && cp /target/release/airc /target/airc-linux'

Then `tests/nat-lab/run.sh cone` (delivery acked over the datachannel) and `tests/nat-lab/run.sh symmetric`
(both sides report ICE failed, nothing acked). Each run takes 2-4 minutes: the offer is picked up on the
peer's normal registry cadence.
