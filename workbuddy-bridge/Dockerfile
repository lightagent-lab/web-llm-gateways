FROM node:22-bookworm-slim

RUN apt-get update \
    && apt-get install -y --no-install-recommends python3 ca-certificates \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /app
COPY server.py /app/server.py
# 第三方 CLI 产物需自行放入构建目录，仓库中已通过 .gitignore 排除。
COPY codebuddy-headless.js /app/codebuddy-headless.js
COPY product.json /app/product.json
COPY config.cloud.json /etc/workbuddy-bridge/config.json

ENV HOME=/home/workbuddy \
    USER=workbuddy \
    PYTHONUNBUFFERED=1

CMD ["python3", "-u", "/app/server.py", "--config", "/etc/workbuddy-bridge/config.json"]
