FROM rust:1-alpine AS builder

RUN apk add --no-cache musl-dev

WORKDIR /build
COPY Cargo.toml Cargo.lock ./
COPY src ./src
RUN cargo build --release --locked

FROM debian:bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        chromium \
        curl \
        fonts-noto-cjk \
        fonts-liberation \
        novnc \
        websockify \
        x11vnc \
        xvfb \
    && rm -rf /var/lib/apt/lists/*

RUN useradd --create-home --shell /bin/bash doubao \
    && mkdir -p /opt/doubao-profile /opt/doubao-gateway \
    && chown -R doubao:doubao /opt/doubao-profile /opt/doubao-gateway

WORKDIR /opt/doubao-gateway
COPY --from=builder /build/target/release/doubao-gateway-rs /usr/local/bin/doubao-gateway-rs
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod 0755 /usr/local/bin/doubao-gateway-rs /usr/local/bin/docker-entrypoint.sh

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
  CMD-SHELL curl -fsS ${GATEWAY_KEY:+-H "Authorization: Bearer $GATEWAY_KEY"} http://127.0.0.1:${DOUBAO_GATEWAY_PORT:-8787}/health || exit 1

EXPOSE 8787 9222 6080
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
