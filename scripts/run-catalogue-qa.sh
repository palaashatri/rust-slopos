#!/usr/bin/env bash
# SLOPOS-I Software window QA.
# Runs the native Software crate's tests (signed catalogue, SHA-256 and ELF
# checks, path-traversal defence, transactions) and opens the window under
# Xvfb. Needs Xvfb, xdpyinfo and xdotool, and a release build of
# slopos-software (the script builds one when it is missing).
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"

TMP="$(mktemp -d /tmp/slopos-software-qa.XXXXXX)"
export HOME="$TMP/home"
mkdir -p "$HOME/.local/share/slopos-i/applications" "$HOME/.local/share/applications"

XVFB_PID=""
SOFTWARE_PID=""
cleanup() {
  set +e
  for pid in "$SOFTWARE_PID" "$XVFB_PID"; do
    if [[ -n "$pid" ]]; then
      kill -TERM "$pid" 2>/dev/null || true
      wait "$pid" 2>/dev/null || true
    fi
  done
  rm -rf "$TMP"
}
trap cleanup EXIT

echo "=== [1/3] Software crate tests ==="
cargo test -p slopos-software --locked

echo "=== [2/3] Building the Software binary ==="
test -x target/release/slopos-software || cargo build --release --locked -p slopos-software

echo "=== [3/3] Opening the Software window in Xvfb ==="
DISPLAY="${SLOPOS_SOFTWARE_DISPLAY:-:92}"
export DISPLAY
Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp >/tmp/software-xvfb.log 2>&1 &
XVFB_PID=$!
for _ in $(seq 1 40); do
  if xdpyinfo -display "$DISPLAY" >/dev/null 2>&1; then break; fi
  sleep 0.1
done
xdpyinfo -display "$DISPLAY" >/dev/null 2>&1

./target/release/slopos-software >/tmp/software-ui.log 2>&1 &
SOFTWARE_PID=$!
for _ in $(seq 1 40); do
  if xdotool search --onlyvisible --pid "$SOFTWARE_PID" >/dev/null 2>&1; then break; fi
  sleep 0.25
done
test -n "$(xdotool search --onlyvisible --pid "$SOFTWARE_PID" | tail -n 1)"
kill -0 "$SOFTWARE_PID"

echo "CATALOGUE_QA_STATUS_0"
echo "SLOPOS-I Software QA: PASS"
