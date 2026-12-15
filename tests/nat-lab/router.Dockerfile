# A home router: forwards its LAN to the WAN through Linux NAT (conntrack MASQUERADE).
FROM alpine:3.20
RUN apk add --no-cache iptables iproute2 tcpdump conntrack-tools
COPY router.sh /router.sh
CMD ["sh", "/router.sh"]
