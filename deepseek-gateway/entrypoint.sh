#!/bin/bash
set -euo pipefail
: "${GATEWAY_KEY:?GATEWAY_KEY required}"
Xvfb :99 -screen 0 1280x900x24 -nolisten tcp &
XVFB=$!
trap 'kill $(jobs -pr) 2>/dev/null || true' EXIT
for i in {1..30}; do
  [ -S /tmp/.X11-unix/X99 ] && break
  sleep 0.2
done
# VNC is only reachable from the container's loopback; web UI is host-loopback published.
x11vnc -display :99 -localhost -rfbport 5900 -forever -shared -nopw &
websockify --web /usr/share/novnc 0.0.0.0:6080 localhost:5900 &
node /app/server.cjs &
wait -n
exit 1
