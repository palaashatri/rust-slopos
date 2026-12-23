#!/usr/bin/env bash
# dock-keyboard.sh — live check that the Dock works from the keyboard alone.
#
#   scripts/qa/dock-keyboard.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-shell and two slopos-calculator windows on Xvfb + Openbox and
# sends only key presses (xdotool key; the pointer is parked in a corner):
#   - Ctrl+F3 shows a name label above the focused tile;
#   - Up opens that tile's window previews;
#   - Right then Return raises the second window (the lower one);
#   - Ctrl+F3 then Escape leaves and removes the label;
#   - Ctrl+F3, Menu opens the Dock's context menu, and Escape closes it.
# Captures are kept in OUT_DIR. Needs Xvfb, openbox, xdotool, xprop,
# ImageMagick (import, convert, compare).
set -u
if [ "$#" -lt 1 ]; then echo "usage: dock-keyboard.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
# The shell owns names on the session bus, so it gets one of its own.
if [ -z "${SLOPOS_DOCK_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_DOCK_RUNTIME_IN_BUS=1 dbus-run-session -- bash "$0" "$BIN_DIR" "$OUT"
fi
for bin in slopos-shell slopos-calculator; do
  [ -x "$BIN_DIR/$bin" ] || { echo "dock-keyboard: $BIN_DIR/$bin is not built" >&2; exit 2; }
done
for tool in Xvfb openbox dbus-run-session xdotool xprop import convert compare; do
  command -v "$tool" >/dev/null || { echo "dock-keyboard: $tool is required (NOT_RUN)" >&2; exit 2; }
done
WORK="$(mktemp -d)"
export HOME="$WORK/home" XDG_CONFIG_HOME="$WORK/home/.config" XDG_DATA_HOME="$WORK/home/.local/share"
export XDG_RUNTIME_DIR="$WORK/run" LC_ALL=C.UTF-8
mkdir -p "$HOME" "$XDG_RUNTIME_DIR"
chmod 700 "$XDG_RUNTIME_DIR"
FAILED=0
XVFB= PIDS=""
cleanup() {
  for pid in $PIDS; do kill "$pid" 2>/dev/null; done
  [ -n "$XVFB" ] && kill "$XVFB" 2>/dev/null
  wait 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT
trap 'exit 130' INT TERM
check() { if [ "$2" -eq 0 ]; then echo "PASS $1"; else echo "FAIL $1"; FAILED=1; fi; }
. "$(dirname "$0")/xvfb-lib.sh"
start_xvfb "$WORK/xvfb.log" || exit 2
openbox >"$WORK/openbox.log" 2>&1 & PIDS="$PIDS $!"
sleep 1
RUST_LOG=debug "$BIN_DIR/slopos-shell" >"$WORK/dock.log" 2>&1 & DOCK=$!; PIDS="$PIDS $DOCK"
sleep 2
"$BIN_DIR/slopos-calculator" >"$WORK/calc1.log" 2>&1 & PIDS="$PIDS $!"
sleep 1
"$BIN_DIR/slopos-calculator" >"$WORK/calc2.log" 2>&1 & PIDS="$PIDS $!"
sleep 2

dock=$(xdotool search --onlyvisible --class slopos-dock 2>/dev/null | head -n 1)
check "the Dock is on screen" "$([ -n "$dock" ]; echo $?)"
[ -n "$dock" ] || { cat "$WORK/dock.log"; exit 1; }
eval "$(xdotool getwindowgeometry --shell "$dock")"
DOCK_X=$X DOCK_Y=$Y DOCK_W=$WIDTH
calcs=$(xdotool search --onlyvisible --class slopos-calculator 2>/dev/null)
[ "$(echo "$calcs" | wc -w)" -eq 2 ]
check "two Calculator windows are open" $?
stack=$(xprop -root _NET_CLIENT_LIST_STACKING | grep -o '0x[0-9a-f]*')
lower=""; upper=""
for id in $stack; do
  case " $(printf '%d ' $calcs) " in *" $((id)) "*) [ -z "$lower" ] && lower=$((id)) || upper=$((id));; esac
done
xdotool windowactivate --sync "$upper" 2>/dev/null
sleep 0.5
xdotool mousemove 2 2          # the pointer stays out of the way
sleep 0.5

AREA="$((DOCK_W + 600))x400+$((DOCK_X - 300))+$((DOCK_Y - 420))"
# A failed capture or comparison stops the run: it must never read as "no
# difference" or "a difference" and let a check pass on a missing image.
grab() {
  import -window root -crop "$AREA" +repage "$1" && [ -s "$1" ] \
    || { echo "FAIL capture of $1 failed"; exit 1; }
}
differs() {
  local out
  out=$(compare -metric AE "$1" "$2" null: 2>&1)
  case $? in 0|1) ;; *) echo "FAIL compare $1 $2 errored: $out" >&2; exit 1;; esac
  out=${out%% *}
  case "$out" in ''|*[!0-9]*) echo "FAIL compare gave no number: $out" >&2; exit 1;; esac
  printf '%s' "$out"
}
grab "$WORK/base.png"

xdotool key ctrl+F3
sleep 1
grab "$WORK/label.png"
n=$(differs "$WORK/base.png" "$WORK/label.png") || exit 1
[ "$n" -gt 100 ]
check "Ctrl+F3 shows a label above the Dock ($n pixels differ)" $?
[ -n "$OUT" ] && import -window root "$OUT/dock-keyboard-label.png"

xdotool key Up
sleep 1
grab "$WORK/previews.png"
n2=$(differs "$WORK/label.png" "$WORK/previews.png") || exit 1
[ "$n2" -gt 1000 ]
check "Up opens the window previews ($n2 more pixels differ)" $?
[ -n "$OUT" ] && import -window root "$OUT/dock-keyboard-previews.png"

xdotool key Right
sleep 0.5
[ -n "$OUT" ] && import -window root "$OUT/dock-keyboard-second.png"
xdotool key Return
sleep 1
active=$(xdotool getactivewindow 2>/dev/null)
[ "$((active))" -eq "$lower" ]
check "Right, Return raises the second window (active $active, wanted $lower)" $?
grab "$WORK/after.png"
n3=$(differs "$WORK/base.png" "$WORK/after.png") || exit 1
[ "$n3" -lt 200 ]
check "the label and previews are gone after Return ($n3 pixels differ)" $?

xdotool key ctrl+F3
sleep 1
xdotool key Escape
sleep 1
grab "$WORK/escaped.png"
n4=$(differs "$WORK/base.png" "$WORK/escaped.png") || exit 1
[ "$n4" -lt 200 ]
check "Ctrl+F3 then Escape leaves and removes the label ($n4 pixels differ)" $?

xdotool key ctrl+F3
sleep 1
xdotool key Menu
sleep 1
grab "$WORK/menu.png"
n5=$(differs "$WORK/base.png" "$WORK/menu.png") || exit 1
[ "$n5" -gt 200 ]
check "the Menu key opens the context menu ($n5 pixels differ)" $?
[ -n "$OUT" ] && import -window root "$OUT/dock-keyboard-menu.png"
xdotool key Escape
sleep 1
grab "$WORK/menu-closed.png"
n6=$(differs "$WORK/base.png" "$WORK/menu-closed.png") || exit 1
[ "$n6" -lt 200 ]
check "Escape closes the menu ($n6 pixels differ)" $?

kill -0 "$DOCK" 2>/dev/null
check "the Dock is still running" $?
grep -q panicked "$WORK/dock.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
