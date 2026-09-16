#!/usr/bin/env bash
set -euo pipefail

PROFILE_DIR="${DOUBAO_PROFILE_DIR:-/opt/doubao-profile}"
DISPLAY_NUM="${DISPLAY_NUM:-99}"
DISPLAY=":${DISPLAY_NUM}"
export DISPLAY

mkdir -p "$PROFILE_DIR"
chown -R doubao:doubao "$PROFILE_DIR"

if [[ -f "/tmp/.X${DISPLAY_NUM}-lock" ]]; then
  OLD_PID=$(tr -d " " < "/tmp/.X${DISPLAY_NUM}-lock")
  if ! kill -0 "$OLD_PID" 2>/dev/null; then
    rm -f "/tmp/.X${DISPLAY_NUM}-lock" "/tmp/.X11-unix/X${DISPLAY_NUM}"
  fi
fi
Xvfb "$DISPLAY" -screen 0 1440x900x24 -ac +extension RANDR >/var/log/xvfb.log 2>&1 &
XVFB_PID=$!

cleanup() {
  kill "$XVFB_PID" 2>/dev/null || true
  [[ -n "${CHROME_PID:-}" ]] && kill "$CHROME_PID" 2>/dev/null || true
}
trap cleanup EXIT INT TERM

sleep 1

x11vnc -display "$DISPLAY" -rfbport 5900 -localhost -forever -nopw \
  -shared >/var/log/x11vnc.log 2>&1 &
websockify --web=/usr/share/novnc 6080 127.0.0.1:5900 \
  >/var/log/novnc.log 2>&1 &

runuser -u doubao -- env DISPLAY="$DISPLAY" \
  chromium \
  --user-data-dir="$PROFILE_DIR" \
  --remote-debugging-address=127.0.0.1 \
  --remote-debugging-port=9222 \
  --no-first-run \
  --no-default-browser-check \
  --disable-dev-shm-usage \
  --disable-session-crashed-bubble \
  --no-sandbox \
  --disable-setuid-sandbox \
  --window-size=1440,900 \
  "${DOUBAO_START_URL:-https://www.doubao.com/}" \
  >/var/log/chromium.log 2>&1 &
CHROME_PID=$!

for _ in $(seq 1 60); do
  if curl -fsS http://127.0.0.1:9222/json/version >/dev/null 2>&1; then
    break
  fi
  sleep 1
done

exec runuser -u doubao -- env \
  DOUBAO_CDP_URL="${DOUBAO_CDP_URL:-http://127.0.0.1:9222}" \
  DOUBAO_GATEWAY_HOST="${DOUBAO_GATEWAY_HOST:-0.0.0.0}" \
  DOUBAO_GATEWAY_PORT="${DOUBAO_GATEWAY_PORT:-8787}" \
  DOUBAO_MODEL_ID="${DOUBAO_MODEL_ID:-doubao-web}" \
  node /opt/doubao-gateway/gateway.cjs
