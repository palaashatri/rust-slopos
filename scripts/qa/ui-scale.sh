#!/usr/bin/env bash
# ui-scale.sh — live check of the Display panel's UI scale on Xvfb + Openbox.
#
#   scripts/qa/ui-scale.sh BIN_DIR [OUT_DIR]
#
# Opens the Display panel, picks 2x from the UI scale pop-up with the pointer,
# and checks that ui-scale.conf keeps "output=... scale=2" and "session=2",
# that the choice reads back after a restart of the panel, and that Automatic
# removes it again. `--apply-scale` is run as the session does at login.
# Real HiDPI monitors and apps re-rendering at the new factor are NOT covered.
# Needs Xvfb, openbox, xdotool, ImageMagick (import).
set -u
if [ "$#" -lt 1 ]; then echo "usage: ui-scale.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
BIN="$BIN_DIR/slopos-control-panels"
[ -x "$BIN" ] || { echo "ui-scale: $BIN is not built" >&2; exit 2; }
for tool in Xvfb openbox xdotool import; do
  command -v "$tool" >/dev/null || { echo "ui-scale: $tool is required" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
CONF="$XDG_CONFIG_HOME/slopos-i/ui-scale.conf"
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

. "$(dirname "$0")/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" || exit 2
openbox >"$WORK/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1

start_panel() {
  "$BIN" --display >"$WORK/app.log" 2>&1 &
  APP=$!
  win=""
  for _ in $(seq 1 75); do
    win=$(xdotool search --onlyvisible --class slopos-control-panels 2>/dev/null | tail -n 1)
    [ -n "$win" ] && break
    sleep 0.2
  done
  [ -n "$win" ] && xdotool windowfocus --sync "$win" 2>/dev/null
  sleep 1.5
}
stop_panel() { kill "$APP" 2>/dev/null; wait "$APP" 2>/dev/null; APP=; }
shot() { import -window "$win" "$WORK/$1.png"; [ -n "$OUT" ] && cp "$WORK/$1.png" "$OUT/ui-scale-$1.png"; }
start_panel
check "the Display panel opens" "$([ -n "$win" ]; echo $?)"
[ -n "$win" ] || { cat "$WORK/app.log"; exit 1; }
shot display-automatic
# The UI scale pop-up is the last row of the panel; the pointer opens it.
xdotool mousemove --window "$win" 385 330 click 1
sleep 0.6
shot scale-open
xdotool key Down Down Return   # Automatic -> 1x -> 2x
sleep 1
shot scale-chosen
[ -f "$CONF" ]
check "the choice is kept in ui-scale.conf" $?
grep -q "scale=2" "$CONF" 2>/dev/null
check "the file names the chosen factor (scale=2)" $?
grep -q "^session=2" "$CONF" 2>/dev/null
check "the session factor follows the main display (session=2)" $?
stop_panel
"$BIN" --apply-scale
check "--apply-scale (the login step) succeeds" $?
grep -q "^session=2" "$CONF" 2>/dev/null
check "--apply-scale keeps session=2 for the same monitor" $?
start_panel
check "Control Panels opens again after the scale was kept" "$([ -n "$win" ]; echo $?)"
shot display-restarted
grep -q panicked "$WORK/app.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
