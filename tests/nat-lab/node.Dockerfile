# An airc node in one home: the Linux airc binary comes from the shared build volume at /opt/airc.
FROM debian:bookworm-slim
RUN apt-get update && apt-get install -y --no-install-recommends iproute2 git ca-certificates iputils-ping && rm -rf /var/lib/apt/lists/*
COPY node.sh /node.sh
CMD ["sh", "/node.sh"]
