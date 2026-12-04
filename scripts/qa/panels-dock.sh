#!/usr/bin/env bash
# panels-dock.sh — live check that the Dock panel saves the Dock's configuration.
#
#   scripts/qa/panels-dock.sh BIN_DIR [OUT_DIR]
#
# Opens slopos-control-panels on its Dock panel (--dock) on Xvfb + Openbox in
# a throwaway home, clicks "Hide the Dock automatically" and reads
# $XDG_CONFIG_HOME/slopos-i/dock.conf, the file the Dock itself reads; then
# clicks again and checks the file turns the setting off. Needs Xvfb, openbox,
# xdotool, ImageMagick import.
set -u
if [ "$#" -lt 1 ]; then echo "usage: panels-dock.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-control-panels"
[ -x "$BIN" ] || { echo "panels-dock: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import; do
  command -v "$tool" >/dev/null || { echo "panels-dock: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export DISPLAY="${SLOPOS_PANELS_DOCK_DISPLAY:-:88}"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
CONF="$XDG_CONFIG_HOME/slopos-i/dock.conf"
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
Xvfb "$DISPLAY" -screen 0 1280x800x24 -nolisten tcp -noreset >"$WORK/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
"$BIN" --dock >"$WORK/app.log" 2>&1 &
APP=$!
win=""
for _ in $(seq 1 75); do
  win=$(xdotool search --onlyvisible --class slopos-control-panels 2>/dev/null | tail -n 1)
  [ -n "$win" ] && break
  sleep 0.2
done
check "Control Panels opens on the Dock panel" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
xdotool windowfocus --sync "$win" 2>/dev/null
sleep 3
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-before.png"
[ ! -e "$CONF" ] || ! grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF"
check "auto-hide starts off (no dock.conf, or it says off)" $?
xdotool mousemove --window "$win" 172 142 click 1
sleep 1.5
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-on.png"
grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF" 2>/dev/null
check "ticking the box saves autohide to dock.conf: $(tr '\n' ' ' <"$CONF" 2>/dev/null)" $?
xdotool mousemove --window "$win" 172 142 click 1
sleep 1.5
[ -n "$OUT" ] && import -window "$win" "$OUT/panels-dock-off.png"
[ -e "$CONF" ] && ! grep -q 'autohide *= *\(true\|yes\|1\|on\)' "$CONF"
check "clearing the box turns it off in dock.conf: $(tr '\n' ' ' <"$CONF" 2>/dev/null)" $?
kill -0 "$APP" 2>/dev/null
check "the app is still running" $?
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
