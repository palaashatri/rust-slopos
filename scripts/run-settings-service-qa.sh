#!/bin/bash
# Control Panels QA: the native Control Panels crate's tests (they use fake
# service providers, so a panel never shows invented state), then the window
# opened under Xvfb. There is no delegation to external utilities any more:
# Sound, Network, Bluetooth, Display, Power and Input are native panels.
set -euo pipefail

export SLOPOS_QA_NO_WELCOME=1
TMP="$(mktemp -d /tmp/slopos-control-panels-qa.XXXXXX)"
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}" RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$TMP/home"
mkdir -p "$HOME"

XVFB_PID=""
PANELS_PID=""
cleanup() {
  set +e
  for pid in "$PANELS_PID" "$XVFB_PID"; do
    if [[ -n "$pid" ]]; then
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

echo "[1/3] Control Panels crate tests"
cargo test -p slopos-control-panels --locked

echo "[2/3] Building the Control Panels binary"
cargo build --release --locked -p slopos-control-panels

echo "[3/3] Opening Control Panels in Xvfb"
export DISPLAY=:99
Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp >/tmp/slopos-control-panels-xvfb.log 2>&1 &
XVFB_PID=$!
for _ in $(seq 1 40); do
  if xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then break; fi
  sleep 0.1
done
xdpyinfo -display "$DISPLAY" >/dev/null 2>&1

./target/release/slopos-control-panels >/tmp/slopos-control-panels.log 2>&1 &
PANELS_PID=$!
for _ in $(seq 1 40); do
  if xdotool search --onlyvisible --pid "$PANELS_PID" >/dev/null 2>&1; then break; fi
  sleep 0.25
done
test -n "$(xdotool search --onlyvisible --pid "$PANELS_PID" | tail -n 1)"
kill -0 "$PANELS_PID"

echo "SETTINGS_SERVICE_QA_STATUS_0"
echo "SLOPOS-I Control Panels QA: PASS"
