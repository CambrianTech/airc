# A host on one LAN: routes through its router and asks STUN what address the WAN sees.
FROM alpine:3.20
RUN apk add --no-cache iproute2 coturn
