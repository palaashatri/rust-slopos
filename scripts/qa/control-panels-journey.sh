#!/usr/bin/env bash
# control-panels-journey.sh — walk every Control Panels category on Xvfb + Openbox.
#
#   scripts/qa/control-panels-journey.sh BIN_DIR [OUT_DIR]
#
# Starts slopos-control-panels in a throwaway home with no system services,
# then moves down the category list with the keyboard and captures each
# panel. Each panel must paint differently from the one before it and the app
# must stay up; the captures (one per panel) are kept in OUT_DIR for review,
# where every panel is expected to show real state or an "Unavailable" reason.
# A session bus with NetworkManager, PulseAudio, BlueZ or logind is NOT
# provided, so live provider values are NOT covered.
# Needs Xvfb, openbox, xdotool, ImageMagick (import, compare).
set -u
if [ "$#" -lt 1 ]; then echo "usage: control-panels-journey.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-control-panels"
[ -x "$BIN" ] || { echo "control-panels-journey: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import compare; do
  command -v "$tool" >/dev/null || { echo "control-panels-journey: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_PANELS_RUNTIME_DISPLAY:-:97}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
FAILED=0
XVFB= OPENBOX= APP=
cleanup() {
  [ -n "$APP" ] && kill "$APP" 2>/dev/null
  [ -n "$OPENBOX" ] && kill "$OPENBOX" 2>/dev/null
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
differs() {
  local pixels
  pixels=$(compare -metric AE "$1" "$2" null: 2>&1 | grep -o '^[0-9]*')
  [ "${pixels:-0}" -gt 100 ]
}
Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
"$BIN" >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-control-panels 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "Control Panels opens" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 3
names=(network sound display bluetooth date-time desktop appearance keyboard-mouse power printers dock)
prev="$WORK/0.png"
import -window "$win" "$prev"
[ -n "$OUT" ] && cp "$prev" "$OUT/panels-${names[0]}.png"
xdotool mousemove --window "$win" 60 30 click 1
sleep 0.5
for index in $(seq 1 $((${#names[@]} - 1))); do
  xdotool key Down
  sleep 1
  shot="$WORK/$index.png"
  import -window "$win" "$shot"
  [ -n "$OUT" ] && cp "$shot" "$OUT/panels-${names[$index]}.png"
  differs "$prev" "$shot"
  check "Down moves to the ${names[$index]} panel and repaints" $?
  prev="$shot"
done
kill -0 "$APP" 2>/dev/null
check "the app is still running after all panels" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
