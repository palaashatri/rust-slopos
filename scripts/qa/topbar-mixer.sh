#!/bin/bash
# topbar-mixer.sh — runtime check of the top bar's Volume Mixer popover.
# Runs the top bar on Xvfb + Openbox inside a session bus, with the pactl fixture
# on the path. A click on the sound item must open the popover, and a press
# outside it must close it. The sound item's x and width are read from the bar's own
# log ("sound item at x=N width=W", written when the bar paints), and the popover's
# geometry from "mixer popover at x=N y=N width=W height=N", written when it opens.
# An optional x argument overrides the item position; its width is then unknown, so
# the click lands 4px in. Needs dbus-run-session, xdotool and ImageMagick.
set -u
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT="$ROOT/.work/qa-runtime/topbar-mixer"
BIN="$ROOT/target/debug"
# $1 is an optional numeric x override. The shared journey runner passes the
# build directory and an output directory as well, so anything non-numeric is
# not an override and is ignored (the binaries come from $ROOT/target/debug).
OVERRIDE="${1:-}"
if [ -n "$OVERRIDE" ] && ! [[ "$OVERRIDE" =~ ^[0-9]+$ ]]; then
  OVERRIDE=""
fi
SOUND_X="$OVERRIDE"
DISPLAY_NUMBER=:64
if [ -z "${INSIDE_BUS:-}" ]; then
  mkdir -p "$OUT"
  exec env INSIDE_BUS=1 dbus-run-session -- bash "$0" "$SOUND_X"
fi
BAR= OPENBOX= XVFB=
# However the script ends, including a signal, reap what it started so the
# display number is free for the next run.
cleanup() { kill $BAR $OPENBOX $XVFB 2>/dev/null; wait $BAR $OPENBOX $XVFB 2>/dev/null; }
trap cleanup EXIT
trap 'exit 130' INT TERM
rm -rf "$OUT/home" && mkdir -p "$OUT/home/.config" "$OUT/fake-pactl/state"
rm -f "$OUT/fake-pactl/state/calls"
cp "$ROOT/scripts/qa/fake-pactl/pactl" "$OUT/fake-pactl/pactl"
printf 85 > "$OUT/fake-pactl/state/output_volume"; printf 60 > "$OUT/fake-pactl/state/input_volume"
printf 0 > "$OUT/fake-pactl/state/output_mute"; printf 0 > "$OUT/fake-pactl/state/input_mute"
printf sink.one > "$OUT/fake-pactl/state/default_output"; printf source.one > "$OUT/fake-pactl/state/default_input"
printf 100 > "$OUT/fake-pactl/state/stream_volume"; printf no > "$OUT/fake-pactl/state/stream_mute"
export HOME="$OUT/home" XDG_CONFIG_HOME="$OUT/home/.config" XDG_DATA_HOME="$OUT/home/.local/share"
rm -rf "$OUT/late-bin" && mkdir -p "$OUT/late-bin"
export DISPLAY="$DISPLAY_NUMBER" PATH="$OUT/late-bin:$PATH" FAKE_PACTL_STATE="$OUT/fake-pactl/state"
Xvfb "$DISPLAY_NUMBER" -screen 0 1280x800x24 -noreset >"$OUT/xvfb.log" 2>&1 &
XVFB=$!
sleep 1
openbox >"$OUT/openbox.log" 2>&1 &
OPENBOX=$!
sleep 1
# The bar's PATH holds no host pactl. The fixture needs sleep and cat, so links to just
# those are on the PATH too.
rm -rf "$OUT/tools" && mkdir -p "$OUT/tools"
ln -s "$(command -v sleep)" "$OUT/tools/sleep"
ln -s "$(command -v cat)" "$OUT/tools/cat"
# Without the desktop, so that the screen under a closed popover is the empty root.
env PATH="$OUT/late-bin:$OUT/tools" RUST_LOG=info SLOPOS_NO_DESKTOP=1 \
  "$BIN/slopos-shell" >"$OUT/topbar.log" 2>&1 &
BAR=$!
sleep 3
import -window root "$OUT/topbar-0-bar.png"
FAILED=0
# The bar started before the sound server existed, so nothing has reached it. The
# server is installed now; the first opening of the mixer asks for a new connection.
if [ -e "$OUT/fake-pactl/state/calls" ]; then echo "FAIL the sound server was reached before the mixer opened"; FAILED=1; fi
cp "$OUT/fake-pactl/pactl" "$OUT/late-bin/pactl"
sound_geometry() { # "x width" of the sound item, from the bar's latest log line
  if [ -n "$OVERRIDE" ]; then echo "$OVERRIDE 0"; return; fi
  grep -o 'sound item at x=[0-9-]* width=[0-9]*' "$OUT/topbar.log" 2>/dev/null | tail -n 1 |
    sed 's/^sound item at x=\([0-9-]*\) width=\([0-9]*\)$/\1 \2/'
}
click_sound() { # click the middle of the item at its latest logged position
  local x w
  read -r x w < <(sound_geometry) || true
  [ -n "${x:-}" ] || return 1
  if [ "${w:-0}" -gt 0 ]; then x=$((x + w / 2)); else x=$((x + 4)); fi
  xdotool mousemove "$x" 12; sleep 0.2; xdotool click 1; sleep 1.2
}
popover_count() { grep -c 'mixer popover at' "$OUT/topbar.log" 2>/dev/null || true; }
if [ -z "$SOUND_X" ]; then
  read -r SOUND_X _ < <(sound_geometry) || true
fi
if [ -z "$SOUND_X" ]; then
  echo "usage: topbar-mixer.sh [SOUND_X]   (the bar logged no 'sound item at x=' line in $OUT/topbar.log)" >&2
  kill $BAR $OPENBOX $XVFB 2>/dev/null
  exit 2
fi
before=$(popover_count)
click_sound
# If the bar did not open the popover, the item may have moved since the bar last
# painted (the network text changed). Retry at its latest logged position. Retry only
# when no popover was logged: a second click on the item would close an open one.
if [ "$(popover_count)" = "$before" ]; then
  click_sound
fi
import -window root "$OUT/topbar-1-popover.png"
# The popover's rectangle, as the bar logged it when it opened, and an interior point.
read -r PX PY PW PH < <(grep -o 'mixer popover at x=[0-9-]* y=[0-9-]* width=[0-9]* height=[0-9]*' "$OUT/topbar.log" 2>/dev/null | tail -n 1 |
  sed 's/.*x=\([0-9-]*\) y=\([0-9-]*\) width=\([0-9]*\) height=\([0-9]*\)/\1 \2 \3 \4/') || true
IX=$(( ${PX:-0} + ${PW:-0} / 2 )); IY=$(( ${PY:-0} + ${PH:-0} / 2 ))
xdotool mousemove 600 500; sleep 0.2; xdotool click 1; sleep 0.8
import -window root "$OUT/topbar-2-closed.png"
kill $BAR $OPENBOX $XVFB 2>/dev/null
sleep 1
# Pixel checks at the popover's interior point: its body (#DDDDDD) when open, black once closed.
pixel() { convert "$1" -crop 1x1+$IX+$IY txt:- | tail -1 | grep -o '#[0-9A-F]*' | head -1; }
opened=$(pixel "$OUT/topbar-1-popover.png")
closed=$(pixel "$OUT/topbar-2-closed.png")
if [ "$opened" = "#DDDDDD" ]; then echo "PASS popover open: pixel $opened"; else echo "FAIL popover open: pixel $opened (expected #DDDDDD)"; FAILED=1; fi
if [ "$closed" = "#000000" ]; then echo "PASS popover closed by a press outside: pixel $closed"; else echo "FAIL popover closed: pixel $closed (expected #000000)"; FAILED=1; fi
# The reconnect must bring up the whole connection: the event stream (subscribe), which the
# watcher needs to keep the controls live, and a snapshot the bar could read. The bar logs
# the second only when that snapshot succeeds; a failed one logs a warning instead.
if grep -qx subscribe "$OUT/fake-pactl/state/calls" 2>/dev/null && grep -q 'reconnected to the sound server$' "$OUT/topbar.log" 2>/dev/null; then echo "PASS the mixer's opening reconnected to the sound server with its event stream"; else echo "FAIL the mixer's opening did not reconnect with its event stream and a readable snapshot"; FAILED=1; fi
exit $FAILED
