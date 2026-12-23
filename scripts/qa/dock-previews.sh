#!/usr/bin/env bash
# dock-previews.sh — live check of the Dock's window previews.
#
#   scripts/qa/dock-previews.sh BIN_DIR [OUT_DIR]
#
# Runs slopos-shell and two slopos-calculator windows on Xvfb + Openbox, then
# drives the pointer as a person would:
#   - resting on the calculator tile opens a popover above it;
#   - leaving everything closes it, and crossing from the tile into the
#     popover keeps it open;
#   - clicking the second thumbnail brings the lower window forward.
# The window pictures and titles are in the captures kept in OUT_DIR for
# review. Needs Xvfb, openbox, xdotool, xprop, ImageMagick (import, convert).
set -u
if [ "$#" -lt 1 ]; then echo "usage: dock-previews.sh BIN_DIR [OUT_DIR]" >&2; exit 2; fi
BIN_DIR="$(cd "$1" && pwd)"
OUT="${2:-}"
[ -n "$OUT" ] && mkdir -p "$OUT" && OUT="$(cd "$OUT" && pwd)"
# The shell owns names on the session bus, so it gets one of its own.
if [ -z "${SLOPOS_DOCK_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_DOCK_RUNTIME_IN_BUS=1 dbus-run-session -- bash "$0" "$BIN_DIR" "$OUT"
fi
for bin in slopos-shell slopos-calculator; do
  [ -x "$BIN_DIR/$bin" ] || { echo "dock-previews: $BIN_DIR/$bin is not built" >&2; exit 2; }
done
for tool in Xvfb openbox dbus-run-session xdotool xprop import convert; do
  command -v "$tool" >/dev/null || { echo "dock-previews: $tool is required" >&2; exit 2; }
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
eval "$(xdotool getwindowgeometry --shell "$dock")"   # X Y WIDTH HEIGHT
DOCK_X=$X DOCK_Y=$Y DOCK_W=$WIDTH
calcs=$(xdotool search --onlyvisible --class slopos-calculator 2>/dev/null)
[ "$(echo "$calcs" | wc -w)" -eq 2 ]
check "two Calculator windows are open" $?
# Stacking order, bottom-most first: the lower window is the second thumbnail.
stack=$(xprop -root _NET_CLIENT_LIST_STACKING | grep -o '0x[0-9a-f]*')
lower=""; upper=""
for id in $stack; do
  case " $(printf '%d ' $calcs) " in *" $((id)) "*) [ -z "$lower" ] && lower=$((id)) || upper=$((id));; esac
done
xdotool windowactivate --sync "$upper" 2>/dev/null
sleep 0.5

AREA="$((DOCK_W + 600))x400+$((DOCK_X - 300))+$((DOCK_Y - 420))"
grab() { import -window root -crop "$AREA" +repage "$1"; }
changed() { # changed BEFORE AFTER -> prints the box that differs, as WxH+X+Y
  convert "$1" "$2" -compose difference -composite -threshold 0 -trim -format '%w %h %X %Y' info: 2>/dev/null
}
xdotool mousemove 5 5
sleep 1
grab "$WORK/base.png"
box=""
# Find the calculator tile: the first position along the Dock where resting
# opens a popover. Pinned tiles without windows open nothing.
for x in $(seq $((DOCK_X + 20)) 20 $((DOCK_X + DOCK_W - 10))); do
  xdotool mousemove "$x" $((DOCK_Y + 30))
  sleep 1
  grab "$WORK/open.png"
  box=$(changed "$WORK/base.png" "$WORK/open.png")
  set -- $box
  if [ "${1:-0}" -gt 150 ]; then tile_x=$x; break; fi
  box=""
done
[ -n "$box" ]
check "resting on the Calculator tile opens the previews (changed box: ${box:-nothing})" $?
[ -n "$box" ] || { cat "$WORK/dock.log"; exit 1; }
[ -n "$OUT" ] && import -window root "$OUT/dock-previews-open.png"
# The popover box, in screen coordinates (the crop starts at DOCK_X-300,
# DOCK_Y-420). Its black frame matches the black root, so it is not in the
# changed box; two windows give a 380x150 popover that ends 4 px above the Dock.
set -- $box
px=$(( ${3#+} + DOCK_X - 300 - 1 )); bottom=$(( ${4#+} + $2 + DOCK_Y - 420 ))
py=$(( DOCK_Y - 4 - 150 ))
[ "$bottom" -lt "$DOCK_Y" ]
check "the previews sit above the Dock (they end at $bottom, the Dock starts at $DOCK_Y)" $?

# Crossing from the tile into the popover keeps it open.
xdotool mousemove "$tile_x" $((py + 75))
xdotool mousemove_relative 1 0
sleep 1.2
grab "$WORK/crossed.png"
box2=$(changed "$WORK/base.png" "$WORK/crossed.png")
set -- $box2
[ "${1:-0}" -gt 150 ]
check "moving from the tile into the previews keeps them open" $?

# Leaving closes them.
xdotool mousemove 5 5
sleep 1.2
grab "$WORK/closed.png"
pixels=$(compare -metric AE "$WORK/base.png" "$WORK/closed.png" null: 2>&1 | grep -o '^[0-9]*')
[ "${pixels:-1}" -lt 200 ]
check "moving away closes the previews (${pixels:-?} pixels differ)" $?

# Reopen and click the second thumbnail: the lower window comes forward.
xdotool mousemove "$tile_x" $((DOCK_Y + 30))
sleep 1
second_x=$((px + 10 + 176 + 8 + 88)); thumb_y=$((py + 10 + 55))
xdotool mousemove "$second_x" "$thumb_y"
xdotool mousemove_relative 1 0   # a hand always moves a little after arriving
sleep 0.5
[ -n "$OUT" ] && import -window root "$OUT/dock-previews-before-click.png"
xdotool click 1
sleep 1
active=$(xdotool getactivewindow 2>/dev/null)
[ "$((active))" -eq "$lower" ]
check "clicking the second thumbnail brings the lower window forward (active $active, wanted $lower)" $?
# Middle click on a thumbnail closes that window.
xdotool mousemove 5 5
sleep 1
xdotool mousemove "$tile_x" $((DOCK_Y + 30))
sleep 1
xdotool mousemove "$second_x" "$thumb_y"
xdotool mousemove_relative 1 0   # a hand always moves a little after arriving
sleep 0.5
xdotool click 2
sleep 1.5
left=$(xdotool search --onlyvisible --class slopos-calculator 2>/dev/null | wc -w)
[ "$left" -eq 1 ]
check "a middle click on a thumbnail closes its window ($left Calculator left)" $?
kill -0 "$DOCK" 2>/dev/null
check "the Dock is still running" $?
grep -q panicked "$WORK/dock.log"
[ $? -ne 0 ]
check "no panic in the log" $?
exit "$FAILED"
