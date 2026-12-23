#!/bin/bash
# dock-autohide.sh — runtime check of the Dock's auto-hide under Xvfb + Openbox.
# Starts the Dock with auto-hide on, moves the pointer onto and off its edge, and
# checks the window's height and reserved strut at each step against the expected
# values. The last steps turn auto-hide off from the Dock's right-click menu (Down,
# Return) and check that the choice is saved. Exits nonzero on any mismatch.
# Needs Xvfb, openbox, xdotool, xwininfo, xprop, wmctrl and ImageMagick's import,
# convert and display. Build the workspace first.
# SLOPOS_BIN_DIR names the directory with the built binaries (default: target/debug),
# as in scripts/smoke-session.sh.
set -u
# The shell owns names on the session bus, so it gets one of its own.
if [ -z "${SLOPOS_DOCK_RUNTIME_IN_BUS:-}" ]; then
  exec env SLOPOS_DOCK_RUNTIME_IN_BUS=1 dbus-run-session -- bash "$0" "$@"
fi
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/.work/qa-runtime/dock-autohide"
BIN_DIR="$(cd "${SLOPOS_BIN_DIR:-$ROOT/target/debug}" 2>/dev/null && pwd)" || {
  echo "FAIL: no binary directory at ${SLOPOS_BIN_DIR:-$ROOT/target/debug}" >&2
  exit 2
}
test -x "$BIN_DIR/slopos-shell" || { echo "FAIL: build $BIN_DIR/slopos-shell first" >&2; exit 2; }
DISPLAY_NUMBER=:61
DOCK= OPENBOX= XVFB= COVER=
# However the script ends, including a signal, reap what it started so the
# display number is free for the next run.
cleanup() { kill $DOCK $OPENBOX $XVFB $COVER 2>/dev/null; wait $DOCK $OPENBOX $XVFB $COVER 2>/dev/null; }
trap cleanup EXIT
trap 'exit 130' INT TERM
rm -rf "$OUT" && mkdir -p "$OUT/home/.config"
export HOME="$OUT/home" XDG_CONFIG_HOME="$OUT/home/.config" XDG_DATA_HOME="$OUT/home/.local/share"
export DISPLAY="$DISPLAY_NUMBER"
FAILED=0
# wait_until SECONDS COMMAND...: runs COMMAND every 0.2 s until it succeeds, and fails once
# SECONDS have passed, so a display, window manager or Dock that never appears cannot hang
# the check.
wait_until() {
  local end=$((SECONDS + $1)); shift
  until "$@" 2>/dev/null; do
    [ "$SECONDS" -ge "$end" ] && return 1
    sleep 0.2
  done
}
x_ready() { xdotool getdisplaygeometry >/dev/null 2>&1; }
# Openbox publishes its check window on the root once it has started.
wm_ready() { xprop -root _NET_SUPPORTING_WM_CHECK 2>/dev/null | grep -q 'window id'; }
dock_window() { WID=$(timeout 5 xdotool search --class '^slopos-dock$' | head -1); [ -n "$WID" ]; }
# dock_placed: the Dock window is mapped by the window manager and sits at its hidden place on
# the bottom edge (y 796 on the 800-pixel screen). The window exists before Openbox maps it, and
# a window that maps under a pointer already resting on its strip gets no motion event, so the
# checks wait for this, not for the window to exist.
DOCK_HIDDEN_Y=796
dock_placed() {
  dock_window || return 1
  xwininfo -id "$WID" 2>/dev/null | grep -q 'Map State: IsViewable' || return 1
  [ "$(xwininfo -id "$WID" 2>/dev/null | awk '/Absolute upper-left Y/{print $4}')" = "$DOCK_HIDDEN_Y" ]
}
Xvfb "$DISPLAY_NUMBER" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
wait_until 10 x_ready || { echo "FAIL: the X display did not start"; exit 1; }
openbox >"$OUT/openbox.log" 2>&1 &
OPENBOX=$!
wait_until 10 wm_ready || { echo "FAIL: Openbox did not start"; exit 1; }
"$BIN_DIR/slopos-shell" --autohide on || { kill $XVFB $OPENBOX; exit 1; }
echo "config: $(tr '\n' ' ' < "$XDG_CONFIG_HOME/slopos-i/dock.conf")"
RUST_LOG=debug "$BIN_DIR/slopos-shell" >"$OUT/dock.log" 2>&1 &
DOCK=$!
# The pointer starts away from the strip, so the Dock never maps under a resting pointer.
xdotool mousemove 640 400
if ! wait_until 10 dock_placed; then
  echo "FAIL: the Dock was not mapped and placed on the bottom edge within 10 s"
  # Say what was seen, so a slow start, a wrong place and a crash can be told apart.
  if kill -0 "$DOCK" 2>/dev/null; then echo "diag: the Dock process is running"; else echo "diag: the Dock process has exited"; fi
  if dock_window; then
    echo "diag: the Dock window exists; state and place:"
    xwininfo -id "$WID" 2>&1 | grep -E 'Map State|Absolute upper-left|Width|Height' | sed 's/^/diag:   /'
  else
    echo "diag: no window with the class slopos-dock exists"
  fi
  echo "diag: last lines of the Dock log:"
  tail -n 20 "$OUT/dock.log" 2>&1 | sed 's/^/diag:   /'
  kill $DOCK $OPENBOX $XVFB 2>/dev/null
  exit 1
fi
# check LABEL HEIGHT STRUT_BOTTOM: the window's height, the bottom of its strut, and
# the strut's horizontal span, which must be the window's root-relative span.
check() {
  local height bottom ax width span
  height=$(xwininfo -id "$WID" | awk '/Height:/{print $2}')
  bottom=$(xprop -id "$WID" _NET_WM_STRUT_PARTIAL | sed 's/.*= //' | awk -F', ' '{print $4}')
  ax=$(xwininfo -id "$WID" | awk '/Absolute upper-left X/{print $4}')
  width=$(xwininfo -id "$WID" | awk '/Width:/{print $2}')
  span=$(xprop -id "$WID" _NET_WM_STRUT_PARTIAL | sed 's/.*= //' | awk -F', ' '{print $11"-"$12}')
  if [ "$height" = "$2" ] && [ "$bottom" = "$3" ] && [ "$span" = "$ax-$((ax + width - 1))" ]; then
    echo "PASS $1: height $height, strut bottom $bottom, span $span"
  else
    echo "FAIL $1: height $height (expected $2), strut bottom $bottom (expected $3), span $span (window $ax + $width)"
    FAILED=1
  fi
}
# span_of: the strut's horizontal span, which must follow the Dock wherever it is placed.
span_of() { xprop -id "$WID" _NET_WM_STRUT_PARTIAL | sed 's/.*= //' | awk -F', ' '{print $11"-"$12}'; }
check "1 start, hidden" 4 0
xdotool mousemove 640 799; sleep 0.6
check "2 pointer on the edge" 66 66
xdotool mousemove 640 400; sleep 1.2
check "3 pointer away, hidden again" 4 0
xdotool mousemove 640 799; sleep 0.3; xdotool mousemove 640 760; sleep 0.3
check "4 pointer inside the revealed Dock" 66 66
xdotool mousemove 640 400; sleep 1.2
check "5 pointer away again" 4 0
# Occlusion: the pointer rests on the revealed Dock, then a fullscreen window covers
# the screen under it. The window takes the pointer, so the Dock must count it as a
# leave (its own crossing filter cannot see the pointer over the Dock) and hide.
convert -size 1280x800 xc:'#400020' "$OUT/cover.png"
xdotool mousemove 640 799; sleep 0.6
check "5a revealed under the pointer" 66 66
span_before=$(span_of)
display -title SLOPOS-QA-COVER "$OUT/cover.png" >/dev/null 2>&1 &
COVER=$!
sleep 1.5
wmctrl -r SLOPOS-QA-COVER -b add,fullscreen; sleep 0.6
xdotool mousemove 640 700; sleep 1.2
check "5b a fullscreen window covers the revealed Dock" 4 0
# The cover's window adds a tile, so the Dock moves; the strut must have moved with it.
if [ "$(span_of)" != "$span_before" ]; then echo "PASS 5b the strut moved with the Dock: $span_before -> $(span_of)"; else echo "FAIL 5b the Dock did not move under the cover (span $span_before)"; FAILED=1; fi
kill $COVER 2>/dev/null; wait $COVER 2>/dev/null; sleep 0.8
xdotool mousemove 640 400; sleep 1.2
xdotool mousemove 640 799; sleep 0.4; xdotool click 3; sleep 0.6
xdotool key Down; sleep 0.2; xdotool key Return; sleep 1.2
check "6 menu chose auto-hide off" 66 66
if grep -q 'autohide = false' "$XDG_CONFIG_HOME/slopos-i/dock.conf"; then
  echo "PASS saved preference: autohide = false"
else
  echo "FAIL saved preference: $(tr '\n' ' ' < "$XDG_CONFIG_HOME/slopos-i/dock.conf")"
  FAILED=1
fi
xdotool mousemove 640 400; sleep 1.5
check "7 auto-hide off stays shown" 66 66
# Shown, so the strut is live: a window that adds a tile makes the Dock widen and move,
# and the strut must follow the new root-relative span, then return when it closes.
span_shown=$(span_of)
convert -size 300x200 xc:'#303030' "$OUT/tile.png"
display -title SLOPOS-QA-TILE "$OUT/tile.png" >/dev/null 2>&1 &
TILE=$!
sleep 1.5
check "8 a window adds a tile while the Dock is shown" 66 66
if [ "$(span_of)" != "$span_shown" ]; then echo "PASS 8 the strut moved with the Dock: $span_shown -> $(span_of)"; else echo "FAIL 8 the Dock did not move (span $span_shown)"; FAILED=1; fi
kill $TILE 2>/dev/null; wait $TILE 2>/dev/null; sleep 1.5
check "9 the tile closed; the Dock is back where it was" 66 66
if [ "$(span_of)" = "$span_shown" ]; then echo "PASS 9 the span returned to $span_shown"; else echo "FAIL 9 span $(span_of), expected $span_shown"; FAILED=1; fi
import -window root "$OUT/dock-autohide-off.png"
kill $DOCK $OPENBOX $XVFB 2>/dev/null
sleep 1
echo "dock log (auto-hide decisions):"
grep "auto-hide" "$OUT/dock.log" | sed 's/^\[[^]]*\] //'
exit $FAILED
