FROM node:20-bookworm-slim

ENV DEBIAN_FRONTEND=noninteractive \
    PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1 \
    NODE_ENV=production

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
COPY package.json ./
RUN npm install --omit=dev --no-audit --no-fund
COPY gateway.cjs ./
COPY docker-entrypoint.sh /usr/local/bin/docker-entrypoint.sh
RUN chmod 0755 /usr/local/bin/docker-entrypoint.sh

EXPOSE 8787 9222 6080
ENTRYPOINT ["/usr/local/bin/docker-entrypoint.sh"]
