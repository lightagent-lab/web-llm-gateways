FROM mcr.microsoft.com/playwright:v1.62.1-noble
USER root
RUN apt-get update && apt-get install -y --no-install-recommends xvfb x11vnc novnc websockify tini && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY package.json ./
RUN npm install --omit=dev --ignore-scripts
COPY server.cjs protocol.cjs responses.cjs capture.cjs entrypoint.sh ./
RUN mkdir -p /data/profile && chown -R pwuser:pwuser /data /app && chmod +x /app/entrypoint.sh
USER pwuser
ENV DISPLAY=:99 HOST=0.0.0.0 PROFILE_DIR=/data/profile
ENTRYPOINT ["/usr/bin/tini","--","/app/entrypoint.sh"]
